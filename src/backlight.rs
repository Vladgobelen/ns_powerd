//! Управление яркостью подсветки `/sys/class/backlight` (шаг 5% и выключение/восстановление по IPC).

use std::fs;
use std::path::PathBuf;

pub const BRIGHTNESS_FALLBACK_PCT: u64 = 60;

pub fn snap_pct_5(pct: i64) -> u64 {
    let snapped = ((pct + 2) / 5) * 5;
    snapped.clamp(5, 100) as u64
}

pub struct Backlight {
    brightness_path: PathBuf,
    max_brightness: u64,
    saved_raw: Option<u64>,
    last_pct: u64,
}

impl Backlight {
    pub fn detect() -> Option<Self> {
        let mut best: Option<(u64, PathBuf)> = None;
        for entry in fs::read_dir("/sys/class/backlight").ok()?.flatten() {
            let dir = entry.path();
            let max_str = fs::read_to_string(dir.join("max_brightness")).ok()?;
            let max_val = max_str.trim().parse::<u64>().ok()?;
            if max_val > 0 {
                let b_path = dir.join("brightness");
                if fs::OpenOptions::new().write(true).open(&b_path).is_ok() {
                    if best.as_ref().map(|(m, _)| max_val > *m).unwrap_or(true) {
                        best = Some((max_val, b_path));
                    }
                }
            }
        }

        let (max_val, b_path) = best?;
        let cur_raw = fs::read_to_string(&b_path)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or((max_val * BRIGHTNESS_FALLBACK_PCT) / 100);
        let raw_pct = ((cur_raw * 100 + max_val / 2) / max_val) as i64;
        let pct = snap_pct_5(raw_pct);
        Some(Self {
            brightness_path: b_path,
            max_brightness: max_val,
            saved_raw: None,
            last_pct: pct,
        })
    }

    fn read_raw(&self) -> Option<u64> {
        fs::read_to_string(&self.brightness_path)
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    }

    pub fn current_pct(&mut self) -> u64 {
        if let Some(raw) = self.read_raw() {
            if raw > 0 {
                let raw_pct = ((raw * 100 + self.max_brightness / 2) / self.max_brightness) as i64;
                let pct = snap_pct_5(raw_pct);
                self.last_pct = pct;
                return pct;
            }
        }
        self.last_pct
    }

    pub fn set_pct(&mut self, pct: u64) -> u64 {
        let clamped = snap_pct_5(pct as i64);
        self.last_pct = clamped;
        let raw = ((self.max_brightness * clamped + 50) / 100).max(1);
        self.saved_raw = Some(raw);
        let _ = fs::write(&self.brightness_path, format!("{raw}\n"));
        clamped
    }

    pub fn turn_off(&mut self) {
        if let Some(cur) = self.read_raw() {
            if cur > 0 {
                self.saved_raw = Some(cur);
            }
        }
        let _ = fs::write(&self.brightness_path, "0\n");
    }

    pub fn restore(&mut self) {
        let fallback = (self.max_brightness * BRIGHTNESS_FALLBACK_PCT) / 100;
        let target = self.saved_raw.take().unwrap_or(fallback).max(1);
        let _ = fs::write(&self.brightness_path, format!("{target}\n"));
        let raw_pct = ((target * 100 + self.max_brightness / 2) / self.max_brightness) as i64;
        self.last_pct = snap_pct_5(raw_pct);
    }
}
