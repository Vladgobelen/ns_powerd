//! Ограничение максимальной частоты CPU через `/sys/devices/system/cpu/cpu*/cpufreq`.

use std::fs;
use std::path::PathBuf;

pub const FREQ_SLEEP_KHZ: u64 = 800_000;
pub const FREQ_THROTTLE_KHZ: u64 = 1_100_000;
pub const FREQ_NORMAL_KHZ: u64 = 3_000_000;
const FREQ_MAX_KHZ: u64 = 4_000_000;

pub struct CpuFreq {
    max_files: Vec<PathBuf>,
    pub current_limit_khz: u64,
}

impl CpuFreq {
    pub fn detect() -> Self {
        let mut max_files = Vec::new();
        if let Ok(entries) = fs::read_dir("/sys/devices/system/cpu") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let s = name.to_string_lossy();
                if s.starts_with("cpu") && s[3..].chars().all(|c| c.is_ascii_digit()) {
                    let p = entry.path().join("cpufreq/scaling_max_freq");
                    if p.exists() {
                        max_files.push(p);
                    }
                }
            }
        }
        max_files.sort();
        Self {
            max_files,
            current_limit_khz: 0,
        }
    }

    pub fn set_max_khz(&mut self, khz: u64) {
        if self.current_limit_khz == khz {
            return;
        }
        let payload = format!("{khz}\n");
        for p in &self.max_files {
            let _ = fs::write(p, &payload);
        }
        self.current_limit_khz = khz;
    }

    pub fn apply_effective(&mut self, in_sleep: bool, temp_throttled: bool) {
        let target = if in_sleep {
            FREQ_SLEEP_KHZ
        } else if temp_throttled {
            FREQ_THROTTLE_KHZ
        } else {
            FREQ_NORMAL_KHZ
        };
        self.set_max_khz(target);
    }
}

impl Drop for CpuFreq {
    fn drop(&mut self) {
        let payload = format!("{FREQ_MAX_KHZ}\n");
        for p in &self.max_files {
            let _ = fs::write(p, &payload);
        }
    }
}
