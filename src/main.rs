//! Fan daemon for T2 Macs and PCs. Each curve watches the hottest of its
//! sensors; a fan follows the hottest of its curves, speeds up at once and
//! slows down gently. See README.md and t2fanrd.toml.

mod config;
mod control;
mod curve;
mod fan;
mod sensor;

use std::{
    fs::File,
    io::Write,
    os::{
        fd::AsRawFd,
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixDatagram},
        },
    },
    path::PathBuf,
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use clap::Parser;
use signal_hook::consts::{SIGINT, SIGTERM};

use crate::{
    config::{Config, OutputConfig},
    control::Control,
    curve::Curve,
    fan::{Fans, Mode},
};

const PID_FILE: &str = "/run/t2fand.pid";
const TRACE_EVERY: Duration = Duration::from_secs(1);

#[derive(Parser)]
#[command(version, about = "Fan daemon for T2 Macs and PCs")]
struct Cli {
    /// Config file.
    #[arg(long, default_value = "/etc/t2fanrd.toml")]
    config: PathBuf,
    /// Compute and print fan speeds without touching the fans.
    #[arg(long)]
    dry_run: bool,
    /// Print temperatures and fan speeds every second.
    #[arg(long)]
    trace: bool,
    /// Print every sensor a curve can use, then exit.
    #[arg(long)]
    list_sensors: bool,
    /// Hold every fan at full speed instead of following the curves.
    #[arg(long)]
    full_speed: bool,
}

fn main() -> ExitCode {
    match run(&Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> Result<()> {
    if cli.list_sensors {
        for (name, temp) in sensor::list()? {
            let temp = temp.map_or_else(|| "?".to_owned(), |t| format!("{t:.1} C"));
            println!("{name:<24} {temp:>8}");
        }
        return Ok(());
    }

    let config = Config::load(&cli.config)?;
    let need_curves = !cli.full_speed || cli.trace || cli.dry_run;
    let mut curves = if need_curves {
        config
            .curves
            .iter()
            .map(Curve::open)
            .collect::<Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    let mut zones = zones(&config);

    let mode = if cli.dry_run {
        Mode::DryRun
    } else {
        Mode::Control
    };
    let _lock = if mode == Mode::DryRun {
        None
    } else {
        Some(lock()?)
    };
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM] {
        signal_hook::flag::register(signal, stop.clone()).context("cannot handle signals")?;
    }

    let mut fans = match &config.pwm {
        Some(pwm) => Fans::open_pwm(&sensor::chip_dir(&pwm.chip)?, pwm, mode)?,
        None => Fans::open_smc(&sensor::smc_dir()?, mode)?,
    };
    let interval = Duration::from_secs_f64(config.interval);
    let stale_after = Duration::from_secs_f64(config.stale_after);
    let mut sleep_clock = SleepClock::new();
    let mut failure: Option<String> = None;
    let mut traced: Option<Instant> = None;
    let mut notified = false;

    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if let Some(slept) = sleep_clock.slept() {
            println!(
                "Woke up after {}s of sleep; taking the fans back",
                slept.as_secs()
            );
            curves.iter_mut().for_each(Curve::reset);
            zones.iter_mut().for_each(|z| z.control.reset());
            fans.reclaim()?;
        }

        // What each curve asks for; None when a sensor of it failed.
        let mut failed = None;
        let mut wanted = Vec::with_capacity(curves.len());
        for curve in &mut curves {
            wanted.push(match curve.update(now, stale_after) {
                Ok(percent) => Some(percent),
                Err(err) => {
                    failed = failed.or(Some(err));
                    None
                }
            });
        }
        if let Some(err) = &failed {
            if failure.as_ref() != Some(err) {
                eprintln!("Sensor failed, its fans at full speed: {err}");
            }
        } else if failure.is_some() {
            println!("Sensors work again");
        }
        failure = failed;

        let percents: Vec<f64> = if cli.full_speed {
            vec![100.0; zones.len()]
        } else {
            zones.iter_mut().map(|z| z.update(now, &wanted)).collect()
        };
        fans.set(&percents, now)?;
        if mode == Mode::Control && !notified {
            notify_ready();
            notified = true;
        }

        if (cli.trace || cli.dry_run) && traced.is_none_or(|t| now.duration_since(t) >= TRACE_EVERY)
        {
            traced = Some(now);
            trace(&curves, &zones, &percents, &fans);
        }
        std::thread::sleep(interval.saturating_sub(now.elapsed()));
    }
    if mode == Mode::Control {
        println!("Stopping; the firmware controls the fans again");
    }
    Ok(())
}

/// Fans that move together: the curves they follow, by index, and the speed
/// those lead to.
struct Zone {
    curves: Vec<usize>,
    control: Control,
    /// The hottest curve's speed, for the trace.
    demand: f64,
}

impl Zone {
    fn new(curves: Vec<usize>, output: OutputConfig) -> Self {
        Self {
            curves,
            control: Control::new(output),
            demand: 0.0,
        }
    }

    /// The speed in percent, from what each curve asks for. A failed curve
    /// means full speed.
    fn update(&mut self, now: Instant, wanted: &[Option<f64>]) -> f64 {
        let hottest = self
            .curves
            .iter()
            .try_fold(0.0_f64, |hottest, &i| Some(hottest.max(wanted[i]?)));
        if let Some(demand) = hottest {
            self.demand = demand;
            self.control.update(now, demand)
        } else {
            self.demand = 100.0;
            self.control.hold(now, 100.0);
            100.0
        }
    }
}

/// One zone with every curve for a T2's fans, and one for each fan of a PC.
fn zones(config: &Config) -> Vec<Zone> {
    let all = 0..config.curves.len();
    let followed: Vec<Vec<usize>> = match &config.pwm {
        None => vec![all.collect()],
        Some(pwm) => pwm
            .fans
            .iter()
            .map(|fan| {
                all.clone()
                    .filter(|&i| fan.curves.contains(&config.curves[i].name))
                    .collect()
            })
            .collect(),
    };
    followed
        .into_iter()
        .map(|curves| Zone::new(curves, config.output))
        .collect()
}

fn trace(curves: &[Curve], zones: &[Zone], percents: &[f64], fans: &Fans) {
    let mut line = String::new();
    for c in curves {
        line += &format!("{} {:.1}C {:3.0}%  ", c.name(), c.temp, c.percent);
    }
    for (i, (zone, percent)) in zones.iter().zip(percents).enumerate() {
        line += &format!("| want {:3.0}% set {percent:5.1}% |", zone.demand);
        for f in fans.fans.iter().filter(|f| f.zone == i) {
            let rpm = f.rpm().map_or_else(|| "?".to_owned(), |r| r.to_string());
            line += &format!(" {} {rpm}/{} ", f.name, f.target);
        }
    }
    println!("{line}");
}

/// Tells systemd (`Type=notify`) that the daemon has opened its sensors and
/// taken over the fans. No-op when `NOTIFY_SOCKET` is unset.
fn notify_ready() {
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return;
    }
    let Ok(socket) = UnixDatagram::unbound() else {
        return;
    };
    let sent = if let Some(abstract_name) = bytes.strip_prefix(b"@") {
        SocketAddr::from_abstract_name(abstract_name)
            .and_then(|addr| socket.send_to_addr(b"READY=1", &addr))
    } else {
        socket.send_to(b"READY=1", &path)
    };
    if let Err(err) = sent {
        eprintln!("Warning: cannot notify systemd: {err}");
    }
}

/// Holds the PID file locked so only one daemon drives the fans.
fn lock() -> Result<File> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        bail!("t2fanrd must run as root (or use --dry-run)");
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(PID_FILE)
        .with_context(|| format!("cannot open {PID_FILE}"))?;
    // SAFETY: the descriptor stays open for the call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("t2fanrd is already running");
    }
    file.set_len(0)?;
    write!(file, "{}", std::process::id())?;
    Ok(file)
}

/// Notices system sleep: the boot clock counts it and the monotonic clock
/// doesn't, so their difference grows by the time slept.
struct SleepClock {
    gap: Duration,
}

impl SleepClock {
    fn new() -> Self {
        Self { gap: Self::gap() }
    }

    fn gap() -> Duration {
        let read = |clock| {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: ts is a valid timespec for the call to fill in.
            unsafe { libc::clock_gettime(clock, &raw mut ts) };
            Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
        };
        read(libc::CLOCK_BOOTTIME).saturating_sub(read(libc::CLOCK_MONOTONIC))
    }

    fn slept(&mut self) -> Option<Duration> {
        let gap = Self::gap();
        let slept = gap.saturating_sub(self.gap);
        self.gap = gap;
        (slept >= Duration::from_secs(1)).then_some(slept)
    }
}
