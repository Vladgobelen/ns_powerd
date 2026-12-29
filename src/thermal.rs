//! Чтение датчика температуры пакета CPU (`x86_pkg_temp`) по открытому дескриптору без переоткрытий.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};

pub const TEMP_TARGET_MAX_MC: i32 = 60_000;
pub const TEMP_TARGET_MIN_MC: i32 = 50_000;

pub struct PkgTempSensor {
    file: File,
    pub path_display: String,
}

impl PkgTempSensor {
    pub fn open() -> io::Result<Self> {
        for entry in fs::read_dir("/sys/class/thermal")?.flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().starts_with("thermal_zone") {
                continue;
            }
            let dir = entry.path();
            if let Ok(t) = fs::read_to_string(dir.join("type")) {
                if t.trim() == "x86_pkg_temp" {
                    let temp_path = dir.join("temp");
                    let file = File::open(&temp_path)?;
                    return Ok(Self {
                        file,
                        path_display: temp_path.display().to_string(),
                    });
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Не найден датчик x86_pkg_temp",
        ))
    }

    pub fn read_mc(&mut self) -> Option<i32> {
        self.file.seek(SeekFrom::Start(0)).ok()?;
        let mut buf = [0u8; 32];
        let n = self.file.read(&mut buf).ok()?;
        std::str::from_utf8(&buf[..n]).ok()?.trim().parse::<i32>().ok()
    }
}
