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
use nix::sys::time::TimeSpec;
use nix::sys::timerfd::{ClockId, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};

use backlight::Backlight;
use cpufreq::CpuFreq;
use input::{is_manual_inhibit, is_mpv_running, open_input_devices, wait_events};
use ipc::{handle_socket_clients, ControlSocket, SOCK_FILE};
use thermal::{PkgTempSensor, TEMP_HIGH_MC, TEMP_LOW_MC};

const LOCK_FILE: &str = "/run/ns_powerd.lock";
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const TEMP_POLL_INTERVAL: TimeSpec = TimeSpec::new(3, 0);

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

fn arm_periodic_timer(tfd: &TimerFd) {
    let _ = tfd.set(
        Expiration::IntervalDelayed(TimeSpec::new(0, 1_000_000), TEMP_POLL_INTERVAL),
        TimerSetTimeFlags::empty(),
    );
}

fn disarm_timer(tfd: &TimerFd) {
    let _ = tfd.unset();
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

    let tfd = TimerFd::new(
        ClockId::CLOCK_MONOTONIC,
        TimerFlags::TFD_NONBLOCK | TimerFlags::TFD_CLOEXEC,
    )
    .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    arm_periodic_timer(&tfd);

    let mut last_activity = Instant::now();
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
    for dev in &input_devs {
        println!(
            "[init]   [{}] {} -> {} (вкл={})",
            dev.kind, dev.event_name, dev.dev_name, dev.enabled
        );
    }

    while RUNNING.load(Ordering::SeqCst) {
        let (input_source, sock_ready, timer_ready) =
            wait_events(&mut input_devs, &sock.listener, tfd.as_fd());

        if sock_ready {
            let was_sleep = in_sleep;
            handle_socket_clients(
                &sock.listener,
                &mut backlight,
                &cpufreq,
                &mut input_devs,
                last_temp_c,
                &mut in_sleep,
                &mut last_activity,
            );
            if was_sleep && !in_sleep {
                arm_periodic_timer(&tfd);
            }
            cpufreq.apply_effective(in_sleep, temp_throttled);
        }

        if timer_ready {
            let _ = tfd.wait();
            if !in_sleep {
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
        }

        if let Some(src) = input_source {
            last_activity = Instant::now();
            if in_sleep {
                println!("[sleep] выход из сна по событию от {src}");
                in_sleep = false;
                arm_periodic_timer(&tfd);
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
                disarm_timer(&tfd);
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
