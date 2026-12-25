//! Автоопределение физических клавиатур, мышей и тачпадов `/dev/input/event*`
//! по битовым маскам ядра и фильтрация реальных событий ввода.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::Path;

use nix::poll::{poll, PollFd, PollFlags, PollTimeout};

const INHIBIT_FILE: &str = "/tmp/ns_powerd_inhibit";
const IGNORED_FILE: &str = "/tmp/ns_powerd_ignored_devices";

// Коды событий из <linux/input-event-codes.h>
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;

const KEY_Q: usize = 16;
const KEY_ENTER: usize = 28;
const KEY_A: usize = 30;

const REL_X: usize = 0x00;
const REL_Y: usize = 0x01;

const ABS_X: usize = 0x00;
const ABS_Y: usize = 0x01;

const BTN_LEFT: usize = 0x110;
const BTN_TOUCH: usize = 0x14a;

pub struct InputDevice {
    pub fd: OwnedFd,
    pub event_name: String,
    pub dev_name: String,
    pub kind: &'static str,
    pub enabled: bool,
}

fn parse_cap_bits(raw: &str) -> Vec<u64> {
    let mut words: Vec<u64> = raw
        .split_whitespace()
        .filter_map(|w| u64::from_str_radix(w, 16).ok())
        .collect();
    words.reverse();
    words
}

fn has_bit(words_le: &[u64], code: usize) -> bool {
    let idx = code / 64;
    let bit = code % 64;
    words_le
        .get(idx)
        .map(|w| (w >> bit) & 1 == 1)
        .unwrap_or(false)
}

fn classify_device(sys_dev: &Path, dev_name: &str) -> Option<&'static str> {
    // Виртуальные устройства (uinput / nskbd) не имеют физического пути phys
    let phys = fs::read_to_string(sys_dev.join("phys")).unwrap_or_default();
    if phys.trim().is_empty() {
        return None;
    }

    if dev_name.contains("Accelerometer") {
        return None;
    }

    let caps_dir = sys_dev.join("capabilities");
    let key_bits = parse_cap_bits(&fs::read_to_string(caps_dir.join("key")).unwrap_or_default());
    let rel_bits = parse_cap_bits(&fs::read_to_string(caps_dir.join("rel")).unwrap_or_default());
    let abs_bits = parse_cap_bits(&fs::read_to_string(caps_dir.join("abs")).unwrap_or_default());

    let is_keyboard =
        has_bit(&key_bits, KEY_Q) && has_bit(&key_bits, KEY_A) && has_bit(&key_bits, KEY_ENTER);

    let is_mouse =
        has_bit(&rel_bits, REL_X) && has_bit(&rel_bits, REL_Y) && has_bit(&key_bits, BTN_LEFT);

    let is_touchpad = has_bit(&abs_bits, ABS_X)
        && has_bit(&abs_bits, ABS_Y)
        && (has_bit(&key_bits, BTN_TOUCH) || has_bit(&key_bits, BTN_LEFT));

    if is_keyboard {
        Some("keyboard")
    } else if is_mouse {
        Some("mouse")
    } else if is_touchpad {
        Some("touchpad")
    } else {
        None
    }
}

pub fn load_ignored_names() -> HashSet<String> {
    let Ok(content) = fs::read_to_string(IGNORED_FILE) else {
        return HashSet::new();
    };
    content
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

pub fn save_ignored_names(devices: &[InputDevice]) {
    let mut lines = Vec::new();
    for d in devices {
        if !d.enabled {
            lines.push(d.dev_name.clone());
        }
    }
    lines.sort();
    lines.dedup();
    if lines.is_empty() {
        let _ = fs::remove_file(IGNORED_FILE);
    } else {
        let _ = fs::write(IGNORED_FILE, lines.join("\n") + "\n");
    }
}

pub fn set_device_enabled(devices: &mut [InputDevice], name: &str, enabled: bool) {
    for d in devices.iter_mut() {
        if d.dev_name == name {
            d.enabled = enabled;
        }
    }
    save_ignored_names(devices);
}

pub fn open_input_devices() -> Vec<InputDevice> {
    let ignored = load_ignored_names();
    let mut devices = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/input") else {
        return devices;
    };

    let mut list: Vec<_> = entries.flatten().collect();
    list.sort_by_key(|e| e.file_name());

    for entry in list {
        let name = entry.file_name();
        let name_str = name.to_string_lossy().to_string();
        if !name_str.starts_with("event") {
            continue;
        }

        let sys_dev = entry.path().join("device");
        let dev_name = fs::read_to_string(sys_dev.join("name"))
            .unwrap_or_default()
            .trim()
            .to_string();

        let Some(kind) = classify_device(&sys_dev, &dev_name) else {
            continue;
        };

        let dev_path = format!("/dev/input/{name_str}");
        if let Ok(file) = OpenOptions::new().read(true).open(&dev_path) {
            let owned: OwnedFd = file.into();
            if nix::fcntl::fcntl(
                &owned,
                nix::fcntl::FcntlArg::F_SETFL(
                    nix::fcntl::OFlag::O_NONBLOCK | nix::fcntl::OFlag::O_CLOEXEC,
                ),
            )
            .is_ok()
            {
                let enabled = !ignored.contains(&dev_name);
                devices.push(InputDevice {
                    fd: owned,
                    event_name: name_str,
                    dev_name,
                    kind,
                    enabled,
                });
            }
        }
    }
    devices
}

pub fn is_mpv_running() -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    let mut comm = [0u8; 16];
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(mut f) = File::open(entry.path().join("comm")) {
            if let Ok(n) = f.read(&mut comm) {
                if comm[..n].starts_with(b"mpv") {
                    return true;
                }
            }
        }
    }
    false
}

pub fn is_manual_inhibit() -> bool {
    Path::new(INHIBIT_FILE).exists()
}

pub fn set_manual_inhibit(enabled: bool) {
    if enabled {
        let _ = fs::write(INHIBIT_FILE, "1\n");
    } else {
        let _ = fs::remove_file(INHIBIT_FILE);
    }
}

/// Проверка буфера прочитанных `struct input_event` (24 байта на 64-bit Linux).
fn buffer_has_user_input(buf: &[u8]) -> bool {
    const EVENT_SIZE: usize = 24;
    for chunk in buf.chunks_exact(EVENT_SIZE) {
        let ev_type = u16::from_ne_bytes([chunk[16], chunk[17]]);
        if ev_type == EV_KEY || ev_type == EV_REL || ev_type == EV_ABS {
            return true;
        }
    }
    false
}

/// Ожидание событий ввода или сокета. Возвращает `(описание_активного_устройства, сокет_готов)`.
pub fn wait_events(
    devices: &mut Vec<InputDevice>,
    sock: &UnixListener,
    timeout_ms: i32,
) -> (Option<String>, bool) {
    let mut pfds: Vec<PollFd<'_>> = Vec::with_capacity(devices.len() + 1);
    for dev in devices.iter() {
        pfds.push(PollFd::new(dev.fd.as_fd(), PollFlags::POLLIN));
    }
    let sock_idx = pfds.len();
    pfds.push(PollFd::new(sock.as_fd(), PollFlags::POLLIN));

    let timeout = if timeout_ms < 0 {
        PollTimeout::NONE
    } else {
        PollTimeout::try_from(timeout_ms).unwrap_or(PollTimeout::ZERO)
    };
    let ret = match poll(&mut pfds, timeout) {
        Ok(n) => n,
        Err(_) => return (None, false),
    };
    if ret <= 0 {
        return (None, false);
    }

    let got_sock = pfds[sock_idx]
        .revents()
        .map(|r| r.contains(PollFlags::POLLIN))
        .unwrap_or(false);

    let mut active_dev: Option<String> = None;
    let mut dead_indices = Vec::new();
    let mut buf = [0u8; 24 * 32];

    for (i, pfd) in pfds.iter().enumerate().take(sock_idx) {
        if let Some(rev) = pfd.revents() {
            if rev.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
                dead_indices.push(i);
                continue;
            }
            if rev.contains(PollFlags::POLLIN) {
                let mut f = match devices[i].fd.try_clone() {
                    Ok(c) => File::from(c),
                    Err(_) => continue,
                };
                while let Ok(n) = f.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if devices[i].enabled
                        && active_dev.is_none()
                        && buffer_has_user_input(&buf[..n])
                    {
                        active_dev = Some(format!(
                            "{} ({})",
                            devices[i].event_name, devices[i].dev_name
                        ));
                    }
                }
            }
        }
    }

    drop(pfds);
    for idx in dead_indices.into_iter().rev() {
        devices.remove(idx);
    }

    (active_dev, got_sock)
}
