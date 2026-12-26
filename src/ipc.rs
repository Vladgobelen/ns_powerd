//! Управляющий Unix-сокет `/run/ns_powerd.sock` и обработка команд виджета яркости.

use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

use crate::backlight::{snap_pct_5, Backlight, BRIGHTNESS_FALLBACK_PCT};
use crate::cpufreq::CpuFreq;
use crate::input::{
    is_manual_inhibit, is_mpv_running, set_device_enabled, set_manual_inhibit, InputDevice,
};

pub const SOCK_FILE: &str = "/run/ns_powerd.sock";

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

fn extract_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':')?;
    let val_str = rest[colon + 1..].trim_start();
    let inner = val_str.strip_prefix('"')?;
    let mut out = String::new();
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn encode_devices_json(devices: &[InputDevice]) -> String {
    let mut items = Vec::new();
    let mut seen_names = Vec::new();
    for d in devices {
        if seen_names.contains(&d.dev_name) {
            continue;
        }
        seen_names.push(d.dev_name.clone());
        let esc_name = escape_json_str(&d.dev_name);
        let kind = d.kind;
        let en = d.enabled;
        items.push(format!(
            "{{\"name\":\"{esc_name}\",\"kind\":\"{kind}\",\"enabled\":{en}}}"
        ));
    }
    format!("[{}]", items.join(","))
}

pub fn handle_socket_clients(
    listener: &UnixListener,
    backlight: &mut Option<Backlight>,
    cpufreq: &CpuFreq,
    devices: &mut Vec<InputDevice>,
    last_temp_c: Option<i32>,
    in_sleep: &mut bool,
    last_activity: &mut Instant,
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

        let is_status = req.contains("\"status\"");

        if req.contains("\"set_brightness\"") {
            if let Some(pct) = extract_i64_field(req, "pct") {
                *last_activity = Instant::now();
                *in_sleep = false;
                if let Some(ref mut bl) = backlight {
                    bl.set_pct(snap_pct_5(pct));
                }
            }
        } else if req.contains("\"step_brightness\"") {
            if let Some(delta) = extract_i64_field(req, "delta") {
                *last_activity = Instant::now();
                *in_sleep = false;
                if let Some(ref mut bl) = backlight {
                    let cur = snap_pct_5(bl.current_pct() as i64) as i64;
                    let step = if delta >= 0 { 5 } else { -5 };
                    bl.set_pct(snap_pct_5(cur + step));
                }
            }
        } else if req.contains("\"set_inhibit\"") {
            if let Some(en) = extract_bool_field(req, "enabled") {
                set_manual_inhibit(en);
                if en {
                    *last_activity = Instant::now();
                }
            }
        } else if req.contains("\"set_device\"") {
            if let (Some(name), Some(en)) = (
                extract_string_field(req, "name"),
                extract_bool_field(req, "enabled"),
            ) {
                set_device_enabled(devices, &name, en);
            }
        }

        let b_pct = backlight
            .as_mut()
            .map(|b| b.current_pct())
            .unwrap_or(BRIGHTNESS_FALLBACK_PCT);
        let manual_inh = is_manual_inhibit();
        let mpv_inh = if is_status { is_mpv_running() } else { false };
        let temp_json = match last_temp_c {
            Some(t) => t.to_string(),
            None => "null".to_string(),
        };
        let freq_mhz = cpufreq.current_limit_khz / 1000;
        let pid = std::process::id();
        let devs_json = if is_status {
            encode_devices_json(devices)
        } else {
            "[]".to_string()
        };

        let resp = format!(
            "{{\"brightness\":{b_pct},\"inhibit\":{manual_inh},\"mpv\":{mpv_inh},\"temp_c\":{temp_json},\"freq_mhz\":{freq_mhz},\"pid\":{pid},\"devices\":{devs_json}}}\n"
        );
        let _ = stream.write_all(resp.as_bytes());
    }
}
