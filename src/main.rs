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

use backlight::Backlight;
use cpufreq::CpuFreq;
use input::{drain_all_inputs, is_manual_inhibit, is_mpv_running, open_input_devices, InputDevice};
use ipc::{handle_socket_clients, ControlSocket, SOCK_FILE};
use thermal::{PkgTempSensor, TEMP_HIGH_MC, TEMP_LOW_MC};

const LOCK_FILE: &str = "/run/ns_powerd.lock";
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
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

fn wait_for_events(
    devices: &mut Vec<InputDevice>,
    sock: &std::os::unix::net::UnixListener,
    watch_inputs: bool,
    timeout: PollTimeout,
) -> (Option<String>, bool) {
    let mut pfds: Vec<PollFd<'_>> = Vec::with_capacity(devices.len() + 1);
    let dev_count = if watch_inputs {
        for dev in devices.iter() {
            pfds.push(PollFd::new(dev.fd.as_fd(), PollFlags::POLLIN));
        }
        devices.len()
    } else {
        0
    };

    let sock_idx = pfds.len();
    pfds.push(PollFd::new(sock.as_fd(), PollFlags::POLLIN));

    let t0 = Instant::now();
    let ret = match poll(&mut pfds, timeout) {
        Ok(n) => n,
        Err(_) => {
            std::thread::sleep(Duration::from_millis(100));
            return (None, false);
        }
    };
    if ret <= 0 {
        return (None, false);
    }

    let got_sock = pfds[sock_idx]
        .revents()
        .map(|r| r.contains(PollFlags::POLLIN))
        .unwrap_or(false);

    let mut active_dev = None;
    let mut any_dev_event = false;
    if watch_inputs {
        for (i, pfd) in pfds.iter().enumerate().take(dev_count) {
            if let Some(rev) = pfd.revents() {
                if !rev.is_empty() {
                    any_dev_event = true;
                    if rev.contains(PollFlags::POLLIN) && devices[i].enabled && active_dev.is_none()
                    {
                        active_dev =
                            Some(format!("{} ({})", devices[i].event_name, devices[i].dev_name));
                    }
                }
            }
        }
    }
    drop(pfds);

    if any_dev_event {
        let drained = drain_all_inputs(devices);
        if active_dev.is_none() {
            active_dev = drained;
        }
    }

    if !got_sock && active_dev.is_none() && t0.elapsed() < Duration::from_millis(20) {
        std::thread::sleep(Duration::from_millis(100));
    }

    (active_dev, got_sock)
}

fn main() -> io::Result<()> {
    let _lock = InstanceLock::acquire()?;
    let sock = ControlSocket::bind()?;
    ctrlc::set_handler(|| {
        RUNNING.store(false, Ordering::SeqCst);
    })
    .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;

    let mut input_devs = open_input_devices();
    if input_devs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Не найдено ни одной физической клавиатуры или мыши (нужны права root)",
        ));
    }

    let mut temp_sensor = PkgTempSensor::open()?;
    let mut backlight = Backlight::detect();
    let mut cpufreq = CpuFreq::detect();

    let mut last_activity = Instant::now();
    let mut last_temp_check = Instant::now() - TEMP_CHECK_INTERVAL;
    let mut last_temp_c: Option<i32> = None;
    let mut in_sleep = false;
    let mut temp_throttled = false;

    cpufreq.apply_effective(in_sleep, temp_throttled);
    println!(
        "[init] ns_powerd запущен (PID {}, устройств ввода: {}, сокет: {}, датчик: {})",
        std::process::id(),
        input_devs.len(),
        SOCK_FILE,
        temp_sensor.path_display
    );

    while RUNNING.load(Ordering::SeqCst) {
        let timeout = if in_sleep {
            PollTimeout::NONE
        } else {
            let elapsed = last_temp_check.elapsed();
            if elapsed >= TEMP_CHECK_INTERVAL {
                PollTimeout::from(200u16)
            } else {
                let rem_ms = (TEMP_CHECK_INTERVAL - elapsed).as_millis().max(200) as u16;
                PollTimeout::from(rem_ms)
            }
        };

        let (mut input_source, sock_ready) =
            wait_for_events(&mut input_devs, &sock.listener, in_sleep, timeout);

        if sock_ready {
            handle_socket_clients(
                &sock.listener,
                &mut backlight,
                &cpufreq,
                &mut input_devs,
                last_temp_c,
                &mut in_sleep,
                &mut last_activity,
            );
            cpufreq.apply_effective(in_sleep, temp_throttled);
        }

        if !in_sleep && last_temp_check.elapsed() >= TEMP_CHECK_INTERVAL {
            last_temp_check = Instant::now();
            if input_source.is_none() {
                input_source = drain_all_inputs(&mut input_devs);
            }
            if let Some(temp_mc) = temp_sensor.read_mc() {
                last_temp_c = Some((temp_mc + 500) / 1000);
                if !temp_throttled && temp_mc >= TEMP_HIGH_MC {
                    temp_throttled = true;
                    cpufreq.apply_effective(in_sleep, temp_throttled);
                } else if temp_throttled && temp_mc < TEMP_LOW_MC {
                    temp_throttled = false;
                    cpufreq.apply_effective(in_sleep, temp_throttled);
                }
            }
        }

        if let Some(src) = input_source {
            last_activity = Instant::now();
            if in_sleep {
                println!("[sleep] выход из сна по событию от {src}");
                in_sleep = false;
                last_temp_check = Instant::now() - TEMP_CHECK_INTERVAL;
                if let Some(ref mut bl) = backlight {
                    bl.restore();
                }
                cpufreq.apply_effective(in_sleep, temp_throttled);
            }
        } else if !in_sleep && last_activity.elapsed() >= IDLE_TIMEOUT {
            if is_manual_inhibit() || is_mpv_running() {
                last_activity = Instant::now();
            } else {
                println!(
                    "[sleep] переход в сон после {}с простоя",
                    IDLE_TIMEOUT.as_secs()
                );
                in_sleep = true;
                let _ = drain_all_inputs(&mut input_devs);
                if let Some(ref mut bl) = backlight {
                    bl.turn_off();
                }
                cpufreq.apply_effective(in_sleep, temp_throttled);
            }
        }
    }

    if in_sleep {
        if let Some(ref mut bl) = backlight {
            bl.restore();
        }
    }
    Ok(())
}
