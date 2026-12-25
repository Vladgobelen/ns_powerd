//! Мониторинг устройств ввода `/dev/input/event*` и блокировок сна (`mpv`, ручной режим).

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::Path;

use nix::poll::{poll, PollFd, PollFlags, PollTimeout};

const INHIBIT_FILE: &str = "/tmp/ns_powerd_inhibit";

pub fn open_input_devices() -> Vec<OwnedFd> {
    let mut fds = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/input") else {
        return fds;
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("event") {
            continue;
        }

        let sys_dev = entry.path().join("device");
        let dev_name = fs::read_to_string(sys_dev.join("name"))
            .unwrap_or_default()
            .trim()
            .to_string();

        if dev_name.contains("Accelerometer") {
            continue;
        }

        let caps_dir = sys_dev.join("capabilities");
        let key_cap = fs::read_to_string(caps_dir.join("key")).unwrap_or_default();
        let rel_cap = fs::read_to_string(caps_dir.join("rel")).unwrap_or_default();
        let abs_cap = fs::read_to_string(caps_dir.join("abs")).unwrap_or_default();

        let has_keys = key_cap.trim().chars().any(|c| c != '0' && c != ' ');
        let has_rel = rel_cap.trim().chars().any(|c| c != '0' && c != ' ');
        let has_abs = abs_cap.trim().chars().any(|c| c != '0' && c != ' ');

        if !(has_keys || has_rel || has_abs) {
            continue;
        }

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
                fds.push(owned);
            }
        }
    }
    fds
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

/// Ожидание событий ввода или сокета. Если `timeout_ms < 0` — ждём без таймаута (в глубоком сне).
pub fn wait_events(fds: &mut Vec<OwnedFd>, sock: &UnixListener, timeout_ms: i32) -> (bool, bool) {
    let mut pfds: Vec<PollFd<'_>> = Vec::with_capacity(fds.len() + 1);
    for fd in fds.iter() {
        pfds.push(PollFd::new(fd.as_fd(), PollFlags::POLLIN));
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
        Err(_) => return (false, false),
    };
    if ret <= 0 {
        return (false, false);
    }

    let got_sock = pfds[sock_idx]
        .revents()
        .map(|r| r.contains(PollFlags::POLLIN))
        .unwrap_or(false);

    let mut got_input = false;
    let mut dead_indices = Vec::new();
    let mut discard = [0u8; 512];

    for (i, pfd) in pfds.iter().enumerate().take(sock_idx) {
        if let Some(rev) = pfd.revents() {
            if rev.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
                dead_indices.push(i);
                continue;
            }
            if rev.contains(PollFlags::POLLIN) {
                got_input = true;
                let mut f = match fds[i].try_clone() {
                    Ok(c) => File::from(c),
                    Err(_) => continue,
                };
                while let Ok(n) = f.read(&mut discard) {
                    if n == 0 {
                        break;
                    }
                }
            }
        }
    }

    drop(pfds);
    for idx in dead_indices.into_iter().rev() {
        fds.remove(idx);
    }

    (got_input, got_sock)
}
