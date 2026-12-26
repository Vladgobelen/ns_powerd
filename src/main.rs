#![forbid(unsafe_code)]

mod backlight;
mod cpufreq;
mod input;
mod ipc;
mod thermal;

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nix::fcntl::{Flock, FlockArg};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};

use backlight::{Backlight, BRIGHTNESS_FALLBACK_PCT};
use cpufreq::CpuFreq;
use input::InputWatcher;
use ipc::{handle_socket_clients, ControlSocket, IdleController, SOCK_FILE};
use thermal::{PkgTempSensor, TEMP_HIGH_MC, TEMP_LOW_MC};

const LOCK_FILE: &str = "/run/ns_powerd.lock";
const TEMP_CHECK_INTERVAL: Duration = Duration::from_secs(5);

static RUNNING: AtomicBool = AtomicBool::new(true);

struct InstanceLock {
    _lock: Flock<File>,
}

impl InstanceLock {
    fn acquire() -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(LOCK_FILE)?;

        let mut lock = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|_| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Другой экземпляр ns_powerd уже запущен",
            )
        })?;

        let _ = lock.set_len(0);
        let _ = writeln!(lock, "{}", std::process::id());
        Ok(Self { _lock: lock })
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(LOCK_FILE);
    }
}

fn main() -> io::Result<()> {
    let _lock = InstanceLock::acquire()?;
    let sock = ControlSocket::bind()?;
    ctrlc::set_handler(|| {
        RUNNING.store(false, Ordering::SeqCst);
    })
    .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;

    let mut temp_sensor = PkgTempSensor::open()?;
    let mut backlight = Backlight::detect();
    let mut cpufreq = CpuFreq::detect();
    let mut input_watcher = InputWatcher::new();

    let init_pct = backlight
        .as_mut()
        .map(|b| b.current_pct())
        .unwrap_or(BRIGHTNESS_FALLBACK_PCT);
    let mut idle_ctrl = IdleController::new(init_pct);

    let mut last_temp_check = Instant::now() - TEMP_CHECK_INTERVAL;
    let mut last_temp_c: Option<i32> = None;
    let mut temp_throttled = false;
    let mut screen_off = false;

    cpufreq.apply_effective(false, temp_throttled);
    println!(
        "[init] ns_powerd запущен (PID {}, backlight: {}, сокет: {}, датчик: {})",
        std::process::id(),
        backlight.is_some(),
        SOCK_FILE,
        temp_sensor.path_display
    );

    while RUNNING.load(Ordering::SeqCst) {
        let temp_rem_ms = TEMP_CHECK_INTERVAL
            .saturating_sub(last_temp_check.elapsed())
            .as_millis()
            .clamp(50, 5000) as u16;
        let poll_ms = temp_rem_ms.min(idle_ctrl.next_poll_ms());

        let (sock_ready, ino_ready, input_ready) = {
            let mut pfds = Vec::with_capacity(16);
            pfds.push(PollFd::new(sock.listener.as_fd(), PollFlags::POLLIN));

            let ino_idx = if let Some(fd) = input_watcher.inotify_fd() {
                let idx = pfds.len();
                pfds.push(PollFd::new(fd, PollFlags::POLLIN));
                Some(idx)
            } else {
                None
            };

            let dev_start = pfds.len();
            for fd in input_watcher.device_fds() {
                pfds.push(PollFd::new(fd, PollFlags::POLLIN));
            }

            match poll(&mut pfds, PollTimeout::from(poll_ms)) {
                Ok(0) => (false, false, false),
                Ok(_) => {
                    let s_r = pfds[0]
                        .revents()
                        .map(|r| r.contains(PollFlags::POLLIN))
                        .unwrap_or(false);
                    let i_r = ino_idx
                        .and_then(|idx| pfds.get(idx))
                        .and_then(|fd| fd.revents())
                        .map(|r| r.contains(PollFlags::POLLIN))
                        .unwrap_or(false);
                    let d_r = pfds.iter().skip(dev_start).any(|fd| {
                        fd.revents()
                            .map(|r| r.intersects(PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR))
                            .unwrap_or(false)
                    });
                    (s_r, i_r, d_r)
                }
                Err(nix::errno::Errno::EINTR) => continue,
                Err(_) => (false, false, false),
            }
        };

        let prev_screen_off = screen_off;

        if ino_ready {
            input_watcher.handle_inotify();
        }

        if input_ready && input_watcher.drain_activity() {
            idle_ctrl.notify_activity(&mut backlight, &mut screen_off);
        }

        if sock_ready {
            handle_socket_clients(
                &sock.listener,
                &mut backlight,
                &cpufreq,
                last_temp_c,
                &mut screen_off,
                &mut idle_ctrl,
            );
        }

        idle_ctrl.step(&mut backlight, &mut screen_off);

        if screen_off != prev_screen_off || sock_ready {
            cpufreq.apply_effective(screen_off, temp_throttled);
        }

        if last_temp_check.elapsed() >= TEMP_CHECK_INTERVAL {
            last_temp_check = Instant::now();
            if let Some(temp_mc) = temp_sensor.read_mc() {
                last_temp_c = Some((temp_mc + 500) / 1000);
                if !temp_throttled && temp_mc >= TEMP_HIGH_MC {
                    temp_throttled = true;
                    cpufreq.apply_effective(screen_off, temp_throttled);
                } else if temp_throttled && temp_mc < TEMP_LOW_MC {
                    temp_throttled = false;
                    cpufreq.apply_effective(screen_off, temp_throttled);
                }
            }
        }
    }

    if screen_off {
        if let Some(ref mut bl) = backlight {
            bl.restore();
        }
    }
    Ok(())
}
