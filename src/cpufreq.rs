//! Плавное адаптивное ограничение максимальной частоты CPU и чтение текущей частоты ядер.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

use crate::thermal::{TEMP_TARGET_MAX_MC, TEMP_TARGET_MIN_MC};

pub const FREQ_SLEEP_KHZ: u64 = 800_000;
pub const FREQ_MIN_NORMAL_KHZ: u64 = 1_100_000;
pub const FREQ_MAX_NORMAL_KHZ: u64 = 3_000_000;
pub const FREQ_STEP_KHZ: u64 = 100_000;
const FREQ_RESTORE_ON_EXIT_KHZ: u64 = 4_000_000;

pub struct CpuFreq {
    max_files: Vec<PathBuf>,
    cur_files: Vec<File>,
    pub current_limit_khz: u64,
    pub active_target_khz: u64,
}

impl CpuFreq {
    pub fn detect() -> Self {
        let mut cpu_dirs = Vec::new();
        if let Ok(entries) = fs::read_dir("/sys/devices/system/cpu") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let s = name.to_string_lossy();
                if s.starts_with("cpu") && !s[3..].is_empty() && s[3..].chars().all(|c| c.is_ascii_digit()) {
                    cpu_dirs.push(entry.path());
                }
            }
        }
        cpu_dirs.sort();

        let mut max_files = Vec::new();
        let mut cur_files = Vec::new();

        for dir in cpu_dirs {
            let max_p = dir.join("cpufreq/scaling_max_freq");
            if max_p.exists() {
                max_files.push(max_p);
            }

            let cur_p = dir.join("cpufreq/scaling_cur_freq");
            let alt_p = dir.join("cpufreq/cpuinfo_cur_freq");
            if let Ok(f) = File::open(&cur_p).or_else(|_| File::open(&alt_p)) {
                cur_files.push(f);
            }
        }

        Self {
            max_files,
            cur_files,
            current_limit_khz: 0,
            active_target_khz: FREQ_MAX_NORMAL_KHZ,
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

    /// Скорректировать целевую частоту с шагом 100 МГц для удержания 50–60°C.
    pub fn adjust_by_temp(&mut self, temp_mc: i32, in_sleep: bool) {
        if temp_mc >= TEMP_TARGET_MAX_MC {
            self.active_target_khz = self
                .active_target_khz
                .saturating_sub(FREQ_STEP_KHZ)
                .max(FREQ_MIN_NORMAL_KHZ);
        } else if temp_mc < TEMP_TARGET_MIN_MC {
            self.active_target_khz = self
                .active_target_khz
                .saturating_add(FREQ_STEP_KHZ)
                .min(FREQ_MAX_NORMAL_KHZ);
        }
        self.apply_effective(in_sleep);
    }

    pub fn apply_effective(&mut self, in_sleep: bool) {
        let target = if in_sleep {
            FREQ_SLEEP_KHZ
        } else {
            self.active_target_khz
        };
        self.set_max_khz(target);
    }

    /// Прочитать реальную текущую частоту CPU в МГц (максимальную среди активных ядер).
    pub fn read_current_mhz(&mut self) -> Option<u64> {
        let mut max_khz = 0u64;
        let mut buf = [0u8; 32];

        for file in &mut self.cur_files {
            if file.seek(SeekFrom::Start(0)).is_err() {
                continue;
            }
            if let Ok(n) = file.read(&mut buf) {
                if let Ok(s) = std::str::from_utf8(&buf[..n]) {
                    if let Ok(khz) = s.trim().parse::<u64>() {
                        if khz > max_khz {
                            max_khz = khz;
                        }
                    }
                }
            }
        }

        if max_khz > 0 {
            return Some((max_khz + 500) / 1000);
        }

        // Фолбэк через /proc/cpuinfo, если драйвер cpufreq недоступен
        let content = fs::read_to_string("/proc/cpuinfo").ok()?;
        let mut max_mhz = 0.0f64;
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("cpu MHz") {
                if let Some((_, val)) = rest.split_once(':') {
                    if let Ok(mhz) = val.trim().parse::<f64>() {
                        if mhz > max_mhz {
                            max_mhz = mhz;
                        }
                    }
                }
            }
        }

        if max_mhz > 0.0 {
            Some(max_mhz.round() as u64)
        } else {
            None
        }
    }
}

impl Drop for CpuFreq {
    fn drop(&mut self) {
        let payload = format!("{FREQ_RESTORE_ON_EXIT_KHZ}\n");
        for p in &self.max_files {
            let _ = fs::write(p, &payload);
        }
    }
}
