//! Управляющий Unix-сокет `/run/ns_powerd.sock`: управление яркостью, таймаутом сна и телеметрия CPU.

use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

use crate::backlight::{snap_pct_5, Backlight, BRIGHTNESS_FALLBACK_PCT};
use crate::cpufreq::CpuFreq;

pub const SOCK_FILE: &str = "/run/ns_powerd.sock";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DimPhase {
    Idle,
    Dimming,
    Dimmed,
    Restoring,
}

pub struct IdleController {
    pub timeout_sec: u64,
    pub inhibit: bool,
    pub phase: DimPhase,
    pub last_activity: Instant,
    pub saved_pct: u64,
    pub target_pct: u64,
    pub anim_step: u32,
}

impl IdleController {
    pub fn new(initial_pct: u64) -> Self {
        let base = if initial_pct > 5 {
            initial_pct
        } else {
            BRIGHTNESS_FALLBACK_PCT
        };
        Self {
            timeout_sec: 60,
            inhibit: false,
            phase: DimPhase::Idle,
            last_activity: Instant::now(),
            saved_pct: base,
            target_pct: base,
            anim_step: 0,
        }
    }

    pub fn notify_activity(&mut self, backlight: &mut Option<Backlight>, screen_off: &mut bool) {
        self.last_activity = Instant::now();
        if matches!(self.phase, DimPhase::Dimmed | DimPhase::Dimming) {
            if *screen_off {
                *screen_off = false;
                if let Some(ref mut bl) = backlight {
                    bl.set_pct(5);
                }
            }
            let cur = backlight
                .as_mut()
                .map(|b| b.current_pct())
                .unwrap_or(5);
            self.target_pct = snap_pct_5(if self.saved_pct > 5 {
                self.saved_pct as i64
            } else {
                BRIGHTNESS_FALLBACK_PCT as i64
            });
            if cur >= self.target_pct {
                self.phase = DimPhase::Idle;
                self.anim_step = 0;
            } else {
                self.phase = DimPhase::Restoring;
                self.anim_step = 0;
            }
        }
    }

    pub fn on_manual_brightness(&mut self, new_pct: u64) {
        self.last_activity = Instant::now();
        if new_pct > 5 {
            self.saved_pct = new_pct;
        }
        self.phase = DimPhase::Idle;
        self.anim_step = 0;
    }

    pub fn step(&mut self, backlight: &mut Option<Backlight>, screen_off: &mut bool) {
        if self.inhibit {
            self.last_activity = Instant::now();
            if matches!(self.phase, DimPhase::Dimmed | DimPhase::Dimming) {
                self.notify_activity(backlight, screen_off);
            }
            return;
        }

        match self.phase {
            DimPhase::Idle => {
                let timeout = Duration::from_secs(self.timeout_sec.max(1));
                if self.last_activity.elapsed() >= timeout {
                    let cur = backlight
                        .as_mut()
                        .map(|b| b.current_pct())
                        .unwrap_or(BRIGHTNESS_FALLBACK_PCT);
                    self.saved_pct = if cur > 5 { cur } else { BRIGHTNESS_FALLBACK_PCT };
                    self.phase = DimPhase::Dimming;
                    self.anim_step = 0;
                }
            }
            DimPhase::Dimming => {
                self.anim_step += 1;
                let cur = backlight.as_mut().map(|b| b.current_pct()).unwrap_or(5);
                if cur <= 5 || self.anim_step > 20 {
                    *screen_off = true;
                    if let Some(ref mut bl) = backlight {
                        bl.turn_off();
                    }
                    self.phase = DimPhase::Dimmed;
                    return;
                }
                let next = snap_pct_5(cur as i64 - 5);
                if let Some(ref mut bl) = backlight {
                    bl.set_pct(next);
                }
            }
            DimPhase::Dimmed => {}
            DimPhase::Restoring => {
                self.anim_step += 1;
                let cur = backlight
                    .as_mut()
                    .map(|b| b.current_pct())
                    .unwrap_or(self.target_pct);
                if cur >= self.target_pct || self.anim_step > 20 {
                    self.phase = DimPhase::Idle;
                    self.last_activity = Instant::now();
                    return;
                }
                let next = snap_pct_5((cur as i64 + 5).min(self.target_pct as i64));
                if let Some(ref mut bl) = backlight {
                    bl.set_pct(next);
                }
                if next >= self.target_pct || self.anim_step >= 20 {
                    self.phase = DimPhase::Idle;
                    self.last_activity = Instant::now();
                }
            }
        }
    }

    pub fn next_poll_ms(&self) -> u16 {
        match self.phase {
            DimPhase::Dimming | DimPhase::Restoring => 40,
            DimPhase::Dimmed => 5000,
            DimPhase::Idle => {
                if self.inhibit {
                    return 5000;
                }
                let timeout = Duration::from_secs(self.timeout_sec.max(1));
                let rem = timeout.saturating_sub(self.last_activity.elapsed());
                rem.as_millis().clamp(50, 5000) as u16
            }
        }
    }
}

pub struct ControlSocket {
    pub listener: UnixListener,
}

impl ControlSocket {
    pub fn bind() -> io::Result<Self> {
        let _ = fs::remove_file(SOCK_FILE);
        let listener = UnixListener::bind(SOCK_FILE)?;
        listener.set_nonblocking(true)?;
        fs::set_permissions(SOCK_FILE, fs::Permissions::from_mode(0o666))?;
        Ok(Self { listener })
    }
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        let _ = fs::remove_file(SOCK_FILE);
    }
}

fn extract_i64_field(json: &str, key: &str) -> Option<i64> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':')?;
    let val_str = rest[colon + 1..].trim_start();
    let num_len = val_str
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b'-')
        .count();
    if num_len == 0 {
        return None;
    }
    val_str[..num_len].parse::<i64>().ok()
}

fn extract_bool_field(json: &str, key: &str) -> Option<bool> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':')?;
    let val_str = rest[colon + 1..].trim_start();
    if val_str.starts_with("true") {
        Some(true)
    } else if val_str.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

pub fn handle_socket_clients(
    listener: &UnixListener,
    backlight: &mut Option<Backlight>,
    cpufreq: &mut CpuFreq,
    last_temp_c: Option<i32>,
    screen_off: &mut bool,
    idle_ctrl: &mut IdleController,
) {
    loop {
        let mut stream: UnixStream = match listener.accept() {
            Ok((s, _)) => s,
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(ref e)
                if e.kind() == io::ErrorKind::Interrupted
                    || e.kind() == io::ErrorKind::ConnectionAborted =>
            {
                continue
            }
            Err(_) => break,
        };

        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));

        let mut line = String::new();
        {
            let mut reader = BufReader::new(&stream);
            if reader.read_line(&mut line).is_err() {
                continue;
            }
        }
        let req = line.trim();
        if req.is_empty() {
            continue;
        }

        if req.contains("\"set_brightness\"") {
            if let Some(pct) = extract_i64_field(req, "pct") {
                *screen_off = false;
                let snapped = snap_pct_5(pct);
                if let Some(ref mut bl) = backlight {
                    bl.set_pct(snapped);
                }
                idle_ctrl.on_manual_brightness(snapped);
            }
        } else if req.contains("\"step_brightness\"") {
            if let Some(delta) = extract_i64_field(req, "delta") {
                *screen_off = false;
                if let Some(ref mut bl) = backlight {
                    let cur = snap_pct_5(bl.current_pct() as i64) as i64;
                    let step = if delta >= 0 { 5 } else { -5 };
                    let next = snap_pct_5(cur + step);
                    bl.set_pct(next);
                    idle_ctrl.on_manual_brightness(next);
                }
            }
        } else if req.contains("\"set_idle_config\"") {
            if let Some(sec) = extract_i64_field(req, "timeout_sec") {
                idle_ctrl.timeout_sec = sec.max(1) as u64;
            }
            if let Some(inh) = extract_bool_field(req, "inhibit") {
                idle_ctrl.inhibit = inh;
                if inh {
                    idle_ctrl.notify_activity(backlight, screen_off);
                }
            }
        } else if req.contains("\"set_screen_off\"") {
            if let Some(off) = extract_bool_field(req, "off") {
                if off && !*screen_off {
                    *screen_off = true;
                    if let Some(ref mut bl) = backlight {
                        bl.turn_off();
                    }
                } else if !off && *screen_off {
                    *screen_off = false;
                    if let Some(ref mut bl) = backlight {
                        bl.restore();
                    }
                }
            }
        }

        let b_pct = if *screen_off {
            0
        } else {
            backlight
                .as_mut()
                .map(|b| b.current_pct())
                .unwrap_or(BRIGHTNESS_FALLBACK_PCT)
        };
        let temp_json = match last_temp_c {
            Some(t) => t.to_string(),
            None => "null".to_string(),
        };
        let freq_mhz = cpufreq
            .read_current_mhz()
            .unwrap_or(cpufreq.current_limit_khz / 1000);
        let pid = std::process::id();
        let off_flag = *screen_off;

        let resp = format!(
            "{{\"brightness\":{b_pct},\"screen_off\":{off_flag},\"temp_c\":{temp_json},\"freq_mhz\":{freq_mhz},\"pid\":{pid}}}\n"
        );
        let _ = stream.write_all(resp.as_bytes());
    }
}
