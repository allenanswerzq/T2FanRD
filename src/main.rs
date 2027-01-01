//! Fan daemon for T2 Macs and PCs. Each curve watches the hottest of its
//! sensors; a fan follows the hottest of its curves, speeds up at once and
//! slows down gently. See README.md and t2fanrd.toml.

mod api;
mod config;
mod control;
mod cpu;
mod curve;
mod daemon;
mod fan;
mod file;
mod nvidia;
mod sensor;
mod socket;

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
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use signal_hook::consts::{SIGINT, SIGTERM};

use crate::{
    config::Config,
    cpu::CpuMeter,
    daemon::Daemon,
    fan::Mode,
    socket::{Served, Server},
};

/// The config when there is none in the home.
const SYSTEM_CONFIG: &str = "/etc/t2fanrd.toml";
const PID_FILE: &str = "/run/t2fand.pid";
/// How often the trace is printed and the socket's clients get the state.
const REPORT_EVERY: Duration = Duration::from_secs(1);

#[derive(Parser)]
#[command(version, about = "Fan daemon for T2 Macs and PCs")]
struct Cli {
    /// Config file [default: ~/.config/t2fanrd/config.toml if there is one,
    /// else /etc/t2fanrd.toml].
    #[arg(long)]
    config: Option<PathBuf>,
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
    /// The control socket: opened by the daemon, used by ctl. Overrides the
    /// config's.
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Watch or change the running daemon.
    ///
    /// Without a command, sends stdin to the daemon and prints what it sends:
    /// its state every second and an answer to each command, as JSON lines.
    Ctl {
        /// One command, like '{"full_speed":true}'; prints only an error.
        command: Option<String>,
    },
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
    if let Some(Action::Ctl { command }) = &cli.action {
        let path = cli.socket.as_deref();
        return ctl(
            path.unwrap_or(Path::new(socket::DEFAULT_PATH)),
            command.as_deref(),
        );
    }
    if cli.list_sensors {
        for (name, temp) in sensor::list()? {
            let temp = temp.map_or_else(|| "?".to_owned(), |t| format!("{t:.1} C"));
            println!("{name:<24} {temp:>8}");
        }
        return Ok(());
    }
    drive(cli)
}

fn ctl(path: &Path, command: Option<&str>) -> Result<()> {
    match command {
        Some(text) => {
            let command = serde_json::from_str(text).context("not a command")?;
            socket::send(path, &command)
        }
        None => socket::relay(path),
    }
}

/// Runs the daemon until a signal stops it.
fn drive(cli: &Cli) -> Result<()> {
    let path = cli.config.clone().unwrap_or_else(default_config);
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

    let mut notified = false;
    if mode == Mode::Control && !path.exists() {
        println!(
            "Waiting for {}; the firmware controls the fans",
            path.display()
        );
        notify_ready();
        notified = true;
        while !stop.load(Ordering::Relaxed) && !path.exists() {
            std::thread::sleep(REPORT_EVERY);
        }
    }
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    let mut daemon = Daemon::open(path, mode, cli.full_speed)?;
    let mut server = open_socket(cli, daemon.config(), mode)?;
    let mut cpu = CpuMeter::new(Path::new("/proc"));
    let mut reported: Option<Instant> = None;
    let mut news = false;

    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        daemon.update(now)?;
        if mode == Mode::Control && !notified {
            notify_ready();
            notified = true;
        }

        let due = reported.is_none_or(|t| now.duration_since(t) >= REPORT_EVERY);
        if due {
            reported = Some(now);
            if cli.trace || cli.dry_run {
                daemon.trace();
            }
        }
        match server.as_mut().filter(|s| s.has_clients()) {
            Some(server) if due || news => server.publish(daemon.state(cpu.measure(now))),
            Some(_) => {}
            None => cpu.rest(),
        }

        let interval = Duration::from_secs_f64(daemon.config().interval);
        let served = server
            .as_mut()
            .map(|s| s.serve(now + interval, &mut |command| daemon.apply(command)));
        match served {
            Some(Ok(served)) => news = served == Served::News,
            Some(Err(err)) => {
                eprintln!("Closing the control socket: {err:#}");
                server = None;
            }
            None => std::thread::sleep(interval.saturating_sub(now.elapsed())),
        }
    }
    daemon.save();
    if mode == Mode::Control {
        println!("Stopping; the firmware controls the fans again");
    }
    Ok(())
}

/// The user's own config, else the system's.
fn default_config() -> PathBuf {
    let folder = std::env::var_os("XDG_CONFIG_HOME").map_or_else(
        || std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")),
        |folder| Some(PathBuf::from(folder)),
    );
    folder
        .map(|folder| folder.join("t2fanrd/config.toml"))
        .filter(|config| config.exists())
        .unwrap_or_else(|| PathBuf::from(SYSTEM_CONFIG))
}

/// Opens the socket the config or the command line asks for. A daemon that
/// drives fans goes on without it.
fn open_socket(cli: &Cli, config: &Config, mode: Mode) -> Result<Option<Server>> {
    let configured = config.socket.as_ref().filter(|_| mode == Mode::Control);
    let Some(path) = cli
        .socket
        .as_deref()
        .or(configured.map(|s| s.path.as_path()))
    else {
        return Ok(None);
    };
    let group = configured.and_then(|s| s.group.as_deref());
    match Server::bind(path, group) {
        Ok(server) => Ok(Some(server)),
        Err(err) if mode == Mode::Control => {
            eprintln!("Warning: no control socket: {err:#}");
            Ok(None)
        }
        Err(err) => Err(err),
    }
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
