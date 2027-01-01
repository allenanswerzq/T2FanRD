//! What keeps the processor busy, by program. It reads /proc only while a client
//! of the control socket is there to see it.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};

use crate::api::{CpuState, ProgramState};

/// Two readings closer together than this say too little.
const MEASURE_EVERY: Duration = Duration::from_millis(900);
/// Heat follows the work by a few seconds, and the list should hold still long
/// enough to be read, so a program's share moves over about this long.
const SETTLE: f64 = 2.0;
/// How many programs the state names, and the smallest share that counts.
const MOST_PROGRAMS: usize = 8;
const LEAST_PERCENT: f64 = 0.1;
/// The kernel cuts the name of a process to this many bytes.
const SHORT_NAME: usize = 15;
/// A kernel thread, in the flags of /proc/PID/stat.
const KERNEL_THREAD: u64 = 0x0020_0000;

pub struct CpuMeter {
    proc: PathBuf,
    last: Option<Reading>,
    usage: Option<Usage>,
}

/// The clock ticks counted until one moment.
struct Reading {
    at: Instant,
    /// Of all cores together, and what of it they weren't idle.
    total: u64,
    busy: u64,
    processes: HashMap<u32, Process>,
}

struct Process {
    /// When it started; with the PID, this tells it from a later one.
    started: u64,
    ticks: u64,
    short_name: String,
    program: String,
}

/// Percent of all cores together.
struct Usage {
    percent: f64,
    programs: HashMap<String, Share>,
}

#[derive(Default)]
struct Share {
    percent: f64,
    processes: usize,
}

impl CpuMeter {
    pub fn new(proc: &Path) -> Self {
        Self {
            proc: proc.to_owned(),
            last: None,
            usage: None,
        }
    }

    /// Nobody is watching, so the next measurement starts over.
    pub fn rest(&mut self) {
        self.last = None;
        self.usage = None;
    }

    /// What the programs use now. None until there are two readings to compare.
    pub fn measure(&mut self, now: Instant) -> Option<CpuState> {
        let due = |last: &Reading| now.duration_since(last.at) >= MEASURE_EVERY;
        if self.last.as_ref().is_none_or(due) {
            match self.read(now) {
                Ok(reading) => {
                    if let Some(last) = &self.last {
                        update(&mut self.usage, last, &reading);
                    }
                    self.last = Some(reading);
                }
                Err(_) => self.rest(),
            }
        }
        self.usage.as_ref().map(Usage::state)
    }

    fn read(&self, now: Instant) -> Result<Reading> {
        let (total, busy) = cores(&fs::read_to_string(self.proc.join("stat"))?)?;
        let known = self.last.as_ref().map(|last| &last.processes);
        let mut processes = HashMap::with_capacity(known.map_or(0, HashMap::len) + 16);
        for entry in fs::read_dir(&self.proc)? {
            let entry = entry?;
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            let dir = entry.path();
            // One that has just ended has nothing left to read. A name can be any
            // bytes.
            let Ok(stat) = fs::read(dir.join("stat")) else {
                continue;
            };
            let Some(stat) = Stat::parse(&String::from_utf8_lossy(&stat)) else {
                continue;
            };
            let same = known.and_then(|known| known.get(&pid)).filter(|before| {
                before.started == stat.started && before.short_name == stat.short_name
            });
            let program = same.map_or_else(|| program(&dir, &stat), |p| p.program.clone());
            processes.insert(
                pid,
                Process {
                    started: stat.started,
                    ticks: stat.ticks,
                    short_name: stat.short_name,
                    program,
                },
            );
        }
        Ok(Reading {
            at: now,
            total,
            busy,
            processes,
        })
    }
}

/// Moves the shares towards what was used between two readings.
fn update(usage: &mut Option<Usage>, last: &Reading, now: &Reading) {
    let total = now.total.saturating_sub(last.total);
    if total == 0 {
        return;
    }
    let percent = |ticks: u64| (ticks as f64 / total as f64 * 100.0).min(100.0);
    let mut used: HashMap<&str, (u64, usize)> = HashMap::new();
    for (pid, process) in &now.processes {
        let before = last.processes.get(pid);
        let before = before.filter(|before| before.started == process.started);
        let ticks = process.ticks.saturating_sub(before.map_or(0, |p| p.ticks));
        let program = used.entry(&process.program).or_default();
        program.0 += ticks;
        program.1 += 1;
    }

    let busy = percent(now.busy.saturating_sub(last.busy));
    // The first measurement counts as it is.
    let weight = match usage {
        Some(_) => 1.0 - (-now.at.duration_since(last.at).as_secs_f64() / SETTLE).exp(),
        None => 1.0,
    };
    let usage = usage.get_or_insert_with(|| Usage {
        percent: 0.0,
        programs: HashMap::new(),
    });
    usage.percent += (busy - usage.percent) * weight;
    for (program, (_, processes)) in &used {
        let share = usage.programs.entry((*program).to_owned()).or_default();
        share.processes = *processes;
    }
    usage.programs.retain(|program, share| {
        let ticks = used.get(program.as_str()).map(|(ticks, _)| *ticks);
        share.percent += (percent(ticks.unwrap_or(0)) - share.percent) * weight;
        ticks.is_some() || share.percent >= LEAST_PERCENT
    });
}

impl Usage {
    fn state(&self) -> CpuState {
        let tidy = |percent: f64| (percent * 10.0).round() / 10.0;
        let mut programs: Vec<ProgramState> = self
            .programs
            .iter()
            .filter(|(_, share)| share.percent >= LEAST_PERCENT)
            .map(|(name, share)| ProgramState {
                name: name.clone(),
                processes: share.processes,
                percent: tidy(share.percent),
            })
            .collect();
        programs.sort_by(|a, b| {
            let order = b.percent.total_cmp(&a.percent);
            order.then_with(|| a.name.cmp(&b.name))
        });
        programs.truncate(MOST_PROGRAMS);
        CpuState {
            percent: tidy(self.percent),
            programs,
        }
    }
}

/// The ticks of all cores together since the boot, and the busy ones of them.
fn cores(stat: &str) -> Result<(u64, u64)> {
    let line = stat.lines().next().and_then(|l| l.strip_prefix("cpu "));
    let ticks: Vec<u64> = line
        .context("no cpu line in /proc/stat")?
        .split_ascii_whitespace()
        // User, nice, system, idle, iowait, irq, softirq and steal; the guests'
        // after them are in user and nice already.
        .take(8)
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    let total = ticks.iter().sum();
    let idle: u64 = ticks.iter().skip(3).take(2).sum();
    Ok((total, total - idle))
}

/// What /proc/PID/stat says about a process.
#[derive(Debug, PartialEq)]
struct Stat {
    short_name: String,
    kernel: bool,
    ticks: u64,
    started: u64,
}

impl Stat {
    fn parse(stat: &str) -> Option<Self> {
        // The name can have spaces and parentheses of its own.
        let (_, rest) = stat.split_once('(')?;
        let (name, rest) = rest.rsplit_once(") ")?;
        let fields: Vec<&str> = rest.split_ascii_whitespace().collect();
        // The state, the third field of the line, comes first here.
        let number = |field: usize| fields.get(field - 3)?.parse::<u64>().ok();
        Some(Self {
            short_name: name.to_owned(),
            kernel: number(9)? & KERNEL_THREAD != 0,
            ticks: number(14)? + number(15)?,
            started: number(22)?,
        })
    }
}

/// The name people know the program of a process by.
fn program(dir: &Path, stat: &Stat) -> String {
    if stat.kernel {
        // Like kworker/3:1-events; what it works on changes all the time.
        let name = stat.short_name.split('/').next();
        return name.unwrap_or_default().to_owned();
    }
    let file = fs::read_link(dir.join("exe")).ok();
    let file = file.and_then(|f| Some(f.file_name()?.to_string_lossy().into_owned()));
    let arguments = fs::read(dir.join("cmdline")).unwrap_or_default();
    let arguments: Vec<String> = arguments
        .split(|&b| b == 0)
        .take(3)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    name(&stat.short_name, file.as_deref(), &arguments)
}

fn name(short_name: &str, file: Option<&str>, arguments: &[String]) -> String {
    let base = |path: &str| path.rsplit('/').next().unwrap_or_default().to_owned();
    let mut name = short_name.to_owned();
    if short_name.len() >= SHORT_NAME {
        // The whole name is that of its file, or of the script it runs.
        let whole = file.map(str::to_owned).into_iter();
        let whole = whole.chain(arguments.iter().take(2).map(|a| base(a)));
        name = whole
            .into_iter()
            .find(|whole| whole.starts_with(short_name))
            .unwrap_or(name);
    }
    // Some name their processes by what each does, like "tmux: server",
    // "Isolated Web Co" of Firefox, and Node's "MainThread".
    if name.contains(' ') || name.ends_with("MainThread") {
        name = file.map_or(name, str::to_owned);
    }
    if runs_scripts(&name) {
        name = script(arguments).map_or(name, base);
    }
    // Nix puts a wrapper in front of a program and renames the program itself.
    let wrapped = name
        .strip_prefix('.')
        .and_then(|n| n.strip_suffix("-wrapped"));
    wrapped.map(str::to_owned).unwrap_or(name)
}

fn runs_scripts(name: &str) -> bool {
    let plain = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    matches!(
        plain,
        "python" | "node" | "bun" | "deno" | "ruby" | "perl" | "bash" | "sh" | "dash" | "zsh"
    )
}

/// The script among the arguments of a program that runs scripts, unless an
/// option comes first.
fn script(arguments: &[String]) -> Option<&str> {
    let first = arguments.get(1)?.as_str();
    let script = if first == "-m" {
        arguments.get(2)?.as_str()
    } else {
        first
    };
    (!script.is_empty() && !script.starts_with('-')).then_some(script)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(short_name: &str, file: &str, arguments: &[&str]) -> String {
        let arguments: Vec<String> = arguments.iter().map(|&a| a.to_owned()).collect();
        name(short_name, (!file.is_empty()).then_some(file), &arguments)
    }

    #[test]
    fn names_a_program_as_people_know_it() {
        assert_eq!(
            named("rustc", "rustc", &["/usr/bin/rustc", "--crate-name"]),
            "rustc"
        );
        // Cut short by the kernel, or wrapped by Nix.
        assert_eq!(
            named(
                "systemd-resolve",
                "systemd-resolved",
                &["/usr/lib/systemd/systemd-resolved"]
            ),
            "systemd-resolved"
        );
        assert_eq!(
            named(".zed-editor-wra", ".zed-editor-wrapped", &["zed"]),
            "zed-editor"
        );
        assert_eq!(
            named(
                ".fava-wrapped",
                "python3.13",
                &["/nix/python3.13", "/nix/bin/.fava-wrapped"]
            ),
            "fava"
        );
        assert_eq!(
            named(
                "omarchy-stay-aw",
                "bash",
                &["/bin/bash", "/usr/bin/omarchy-stay-awake"]
            ),
            "omarchy-stay-awake"
        );
        // What a process does isn't its name.
        assert_eq!(named("tmux: server", "tmux", &["tmux", "a"]), "tmux");
        assert_eq!(
            named("Isolated Web Co", "firefox", &["/usr/lib/firefox/firefox"]),
            "firefox"
        );
        // Scripts go by their own name.
        assert_eq!(
            named("python3", "python3.14", &["python3", "/home/me/train.py"]),
            "train.py"
        );
        assert_eq!(
            named("python3", "python3.14", &["python3", "-m", "http.server"]),
            "http.server"
        );
        assert_eq!(
            named("MainThread", "node", &["node", "server.js"]),
            "server.js"
        );
        assert_eq!(
            named("python3", "python3.14", &["python3", "-c", "secret()"]),
            "python3"
        );
        assert_eq!(named("bash", "bash", &["bash", ""]), "bash");
        // Another user's, as a daemon without root sees it.
        assert_eq!(named("tmux: server", "", &["tmux"]), "tmux: server");
    }

    #[test]
    fn reads_a_process_whose_name_has_parentheses() {
        let stat = "7 (a) b (c) S 1 7 7 0 -1 4194560 9 9 0 0 120 30 5 5 20 0 1 0 4711 1 1";
        let stat = Stat::parse(stat).expect("parse");
        assert_eq!((stat.short_name.as_str(), stat.kernel), ("a) b (c", false));
        assert_eq!((stat.ticks, stat.started), (150, 4711));
        assert_eq!(Stat::parse("7 (gone"), None);
    }

    /// A /proc with the cores' ticks and processes of (pid, name, started, ticks).
    fn write(proc: &Path, busy: u64, idle: u64, processes: &[(u32, &str, u64, u64)]) {
        let _ = fs::remove_dir_all(proc);
        fs::create_dir_all(proc).expect("create");
        let stat = format!("cpu  {busy} 0 0 {idle} 0 0 0 0 0 0\ncpu0 1 1 1 1\n");
        fs::write(proc.join("stat"), stat).expect("write");
        for (pid, name, started, ticks) in processes {
            let dir = proc.join(pid.to_string());
            fs::create_dir(&dir).expect("create");
            let flags = if name.contains('/') { KERNEL_THREAD } else { 0 };
            let stat = format!(
                "{pid} ({name}) R 1 1 1 0 -1 {flags} 0 0 0 0 {ticks} 0 0 0 20 0 1 0 {started} 0"
            );
            fs::write(dir.join("stat"), stat).expect("write");
        }
    }

    #[test]
    fn measures_what_each_program_used_between_two_readings() {
        let proc = std::env::temp_dir().join(format!("t2fanrd-proc-{}", std::process::id()));
        let start = Instant::now();
        let at = |seconds: f64| start + Duration::from_secs_f64(seconds);
        let mut meter = CpuMeter::new(&proc);
        let shares = |state: &CpuState| -> Vec<(String, usize, f64)> {
            let programs = state.programs.iter();
            programs
                .map(|p| (p.name.clone(), p.processes, p.percent))
                .collect()
        };

        // What was used before anyone watched doesn't count.
        write(
            &proc,
            9000,
            1000,
            &[(1, "browser", 5, 8000), (2, "kworker/0:1", 1, 10)],
        );
        assert_eq!(meter.measure(at(0.0)), None);
        // Too soon to say.
        assert_eq!(meter.measure(at(0.2)), None);

        // Two compilers that started since count whole, and as one program.
        let busy = [
            (1, "browser", 5, 8040),
            (2, "kworker/0:1", 1, 12),
            (3, "rustc", 90, 300),
            (4, "rustc", 91, 260),
        ];
        write(&proc, 9700, 1100, &busy);
        let state = meter.measure(at(1.0)).expect("two readings");
        assert_eq!(state.percent, 87.5);
        assert_eq!(
            shares(&state),
            [
                ("rustc".to_owned(), 2, 70.0),
                ("browser".to_owned(), 1, 5.0),
                ("kworker".to_owned(), 1, 0.3)
            ]
        );

        // They end, and their share fades. Their PID goes to another program,
        // whose older ticks aren't taken for its own.
        write(
            &proc,
            9700,
            1900,
            &[(1, "browser", 5, 8040), (3, "ls", 200, 0)],
        );
        let state = meter.measure(at(2.0)).expect("usage");
        assert!(
            (38.0..47.0).contains(&state.programs[0].percent),
            "{state:?}"
        );
        assert_eq!(state.programs[0].name, "rustc");
        write(&proc, 9700, 9900, &[(1, "browser", 5, 8040)]);
        let state = meter.measure(at(40.0)).expect("usage");
        assert_eq!((state.percent, state.programs), (0.0, vec![]));

        meter.rest();
        assert_eq!(meter.measure(at(41.0)), None);
        fs::remove_dir_all(&proc).expect("remove");
    }
}
