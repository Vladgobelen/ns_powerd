//! Автообнаружение физических клавиатур, мышей и тачпадов в `/dev/input/event*` и чтение событий активности (100% safe Rust).

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use nix::fcntl::OFlag;
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;

const KEY_Q: usize = 16;
const BTN_LEFT: usize = 0x110;
const BTN_TOUCH: usize = 0x14a;
const REL_X: usize = 0x00;
const REL_Y: usize = 0x01;
const ABS_X: usize = 0x00;
const ABS_Y: usize = 0x01;

fn parse_cap_bit(cap_str: &str, bit: usize) -> bool {
    let words: Vec<u64> = cap_str
        .split_whitespace()
        .filter_map(|w| u64::from_str_radix(w, 16).ok())
        .collect();
    if words.is_empty() {
        return false;
    }
    let word_idx = bit / 64;
    let bit_in_word = bit % 64;
    let Some(&word) = words.iter().rev().nth(word_idx) else {
        return false;
    };
    (word & (1u64 << bit_in_word)) != 0
}

fn read_cap(event_name: &str, cap_file: &str) -> String {
    let path = format!("/sys/class/input/{event_name}/device/capabilities/{cap_file}");
    fs::read_to_string(path).unwrap_or_default()
}

fn read_sysfs(event_name: &str, rel_path: &str) -> String {
    let path = format!("/sys/class/input/{event_name}/device/{rel_path}");
    fs::read_to_string(path).unwrap_or_default()
}

fn is_human_input_device(event_name: &str) -> bool {
    let bustype = read_sysfs(event_name, "id/bustype").trim().to_string();
    if bustype == "0006" {
        return false;
    }

    let name = read_sysfs(event_name, "name").trim().to_string();
    let low_name = name.to_ascii_lowercase();
    if low_name.contains("accelerometer")
        || low_name.contains("nskbd")
        || low_name.contains("uinput")
    {
        return false;
    }

    let ev_cap = read_cap(event_name, "ev");
    if ev_cap.is_empty() {
        return false;
    }

    let has_key = parse_cap_bit(&ev_cap, EV_KEY as usize);
    let key_cap = if has_key {
        read_cap(event_name, "key")
    } else {
        String::new()
    };

    if has_key && (parse_cap_bit(&key_cap, KEY_Q) || parse_cap_bit(&key_cap, BTN_LEFT)) {
        return true;
    }

    if parse_cap_bit(&ev_cap, EV_REL as usize) {
        let rel_cap = read_cap(event_name, "rel");
        if parse_cap_bit(&rel_cap, REL_X) && parse_cap_bit(&rel_cap, REL_Y) {
            return true;
        }
    }

    if has_key && parse_cap_bit(&key_cap, BTN_TOUCH) && parse_cap_bit(&ev_cap, EV_ABS as usize) {
        let abs_cap = read_cap(event_name, "abs");
        if parse_cap_bit(&abs_cap, ABS_X) && parse_cap_bit(&abs_cap, ABS_Y) {
            return true;
        }
    }

    false
}

pub struct InputWatcher {
    devices: Vec<(PathBuf, File)>,
    inotify: Option<Inotify>,
}

impl InputWatcher {
    pub fn new() -> Self {
        let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC).ok();
        if let Some(ref ino) = inotify {
            let _ = ino.add_watch(
                Path::new("/dev/input"),
                AddWatchFlags::IN_CREATE | AddWatchFlags::IN_ATTRIB | AddWatchFlags::IN_DELETE,
            );
        }
        let mut watcher = Self {
            devices: Vec::new(),
            inotify,
        };
        watcher.rescan();
        watcher
    }

    pub fn rescan(&mut self) {
        self.devices.clear();
        let Ok(entries) = fs::read_dir("/dev/input") else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| n.starts_with("event"))
                    .unwrap_or(false)
            })
            .collect();
        paths.sort();

        let flags = (OFlag::O_NONBLOCK | OFlag::O_CLOEXEC).bits();
        for path in paths {
            let Some(ev_name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !is_human_input_device(ev_name) {
                continue;
            }
            if let Ok(file) = OpenOptions::new().read(true).custom_flags(flags).open(&path) {
                self.devices.push((path, file));
            }
        }
    }

    pub fn inotify_fd(&self) -> Option<BorrowedFd<'_>> {
        self.inotify.as_ref().map(|i| i.as_fd())
    }

    pub fn device_fds(&self) -> Vec<BorrowedFd<'_>> {
        self.devices.iter().map(|(_, f)| f.as_fd()).collect()
    }

    pub fn handle_inotify(&mut self) {
        if let Some(ref ino) = self.inotify {
            if ino.read_events().is_ok() {
                self.rescan();
            }
        }
    }

    pub fn drain_activity(&mut self) -> bool {
        let mut had_activity = false;
        let mut need_rescan = false;
        let mut buf = [0u8; 24 * 32];

        for (_, file) in &mut self.devices {
            loop {
                match file.read(&mut buf) {
                    Ok(0) => {
                        need_rescan = true;
                        break;
                    }
                    Ok(n) => {
                        for chunk in buf[..n].chunks_exact(24) {
                            let ev_type = u16::from_ne_bytes([chunk[16], chunk[17]]);
                            if matches!(ev_type, EV_KEY | EV_REL | EV_ABS) && ev_type != EV_SYN {
                                had_activity = true;
                            }
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        need_rescan = true;
                        break;
                    }
                }
            }
        }

        if need_rescan {
            self.rescan();
        }
        had_activity
    }
}
