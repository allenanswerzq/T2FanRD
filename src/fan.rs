//! The fans. On a T2 Mac, mainline `macsmc_hwmon` (Linux 7.3+, which writes
//! RPMs in `min..=max` to `fanN_target` and `0` to return a fan to SMC auto
//! control) and legacy `applesmc` (`fanN_manual` + `fanN_output`). On a PC, a
//! hwmon chip's `pwmN` and `pwmN_enable`. On an NVIDIA graphics card, its driver's
//! library. The SMC, the BIOS or the card takes the fans back after sleep, so the
//! daemon checks that it still has them and reclaims them.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};

use crate::{
    api::Unit,
    config::{CardConfig, FanConfig, PwmConfig},
    nvidia::CardFans,
};

const CHECK_EVERY: Duration = Duration::from_secs(5);
const STALL_AFTER: Duration = Duration::from_secs(10);
/// Drivers read their chip about once a second, so a speed file may still
/// show the old speed this long after a write.
const SETTLE: Duration = Duration::from_secs(2);
const MACSMC_FAN_CONTROL: &str = "/sys/module/macsmc_hwmon/parameters/fan_control";
/// The nct6687 driver's watchdog: seconds until it gives the fans back.
const PWM_WATCHDOG: &str = "fan_control_watchdog";
/// Full power in a `pwmN` file.
const PWM_MAX: f64 = 255.0;
const PERCENT: FanRange = FanRange {
    min: 0.0,
    max: 100.0,
};

/// The speeds of a fan at 0% and at 100% of its curves, in its own unit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FanRange {
    pub min: f64,
    pub max: f64,
}

/// Whether [`Fans`] drives the hardware or only computes targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Control,
    DryRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    /// Legacy `applesmc`: `fanN_manual` (0/1) and `fanN_output` (RPM).
    AppleSmc,
    /// Mainline `macsmc_hwmon`: `fanN_target` (RPM in min..=max, or 0 for auto).
    MacSmcHwmon,
    /// A PC's hwmon chip: `pwmN` (0..=255) and `pwmN_enable` (1 is manual, 2
    /// is the BIOS's own curve).
    Pwm,
}

impl Backend {
    /// The file that takes a fan's speed.
    fn speed(self) -> &'static str {
        match self {
            Self::AppleSmc => "_output",
            Self::MacSmcHwmon => "_target",
            Self::Pwm => "",
        }
    }

    /// The file and value that take a fan over. On `macsmc_hwmon`, writing 0
    /// clears the driver's cached manual_enabled flag, so the next speed
    /// enables manual mode in the SMC again (its resume hook skips FS!-based
    /// Macs).
    fn take(self) -> (&'static str, u32) {
        match self {
            Self::AppleSmc => ("_manual", 1),
            Self::MacSmcHwmon => ("_target", 0),
            Self::Pwm => ("_enable", 1),
        }
    }

    /// The file and value that hand a fan back.
    fn release(self) -> (&'static str, u32) {
        match self {
            Self::AppleSmc => ("_manual", 0),
            Self::MacSmcHwmon => ("_target", 0),
            Self::Pwm => ("_enable", 2),
        }
    }

    /// The unit of a fan's range, and what one of it is in the speed file.
    fn unit(self) -> (Unit, f64) {
        match self {
            Self::AppleSmc | Self::MacSmcHwmon => (Unit::Rpm, 1.0),
            Self::Pwm => (Unit::Percent, PWM_MAX / 100.0),
        }
    }
}

/// What turns a fan.
enum Driver {
    Files(Files),
    Card(CardFans),
}

/// A fan's files in a hwmon chip's directory.
struct Files {
    backend: Backend,
    dir: PathBuf,
    /// The prefix of its control files: `fanN` on a Mac, `pwmN` on a PC.
    control: String,
    rpm: PathBuf,
}

impl Files {
    fn path(&self, suffix: &str) -> PathBuf {
        self.dir.join(format!("{}{suffix}", self.control))
    }

    fn read(&self, suffix: &str) -> Result<u32> {
        read_number(&self.path(suffix))
    }

    fn write(&self, (suffix, value): (&str, u32)) -> Result<()> {
        write_number(&self.path(suffix), value)
    }
}

pub struct Fan {
    pub name: String,
    /// Which of the speeds given to [`Fans::set`] this fan gets.
    pub zone: usize,
    driver: Driver,
    /// The speeds it moves between, and how far they may be changed: RPM on a
    /// Mac, percent of full power on a PC and a graphics card.
    pub range: FanRange,
    pub limits: FanRange,
    /// What it is set to: RPM on a Mac, 0..=255 on a PC, percent on a graphics
    /// card.
    pub target: u32,
    written: Option<u32>,
    written_at: Option<Instant>,
    slow_since: Option<Instant>,
    /// It should turn and hasn't for a while.
    pub stuck: bool,
    /// Why a graphics card doesn't take its speed.
    trouble: Option<String>,
}

impl Fan {
    fn new(name: &str, zone: usize, driver: Driver, range: FanRange, limits: FanRange) -> Self {
        Self {
            name: name.to_owned(),
            zone,
            driver,
            range,
            limits,
            target: 0,
            written: None,
            written_at: None,
            slow_since: None,
            stuck: false,
            trouble: None,
        }
    }

    /// The speed the fan reports.
    pub fn rpm(&self) -> Option<u32> {
        match &self.driver {
            Driver::Files(files) => read_number(&files.rpm).ok(),
            Driver::Card(card) => card.rpm(),
        }
    }

    /// The unit of its range.
    pub fn unit(&self) -> Unit {
        match &self.driver {
            Driver::Files(files) => files.backend.unit().0,
            Driver::Card(_) => Unit::Percent,
        }
    }

    /// The lowest speed a graphics card's fans can be set to. At 0 the card runs
    /// them itself.
    pub fn lowest(&self) -> Option<f64> {
        match &self.driver {
            Driver::Files(_) => None,
            Driver::Card(card) => Some(card.lowest().into()),
        }
    }

    /// Whether both are the same piece of hardware.
    fn is_same(&self, other: &Self) -> bool {
        match (&self.driver, &other.driver) {
            (Driver::Files(a), Driver::Files(b)) => a.path("") == b.path(""),
            (Driver::Card(a), Driver::Card(b)) => a.is_same(b),
            _ => false,
        }
    }

    /// Changes the speeds it moves between.
    pub fn set_range(&mut self, range: FanRange) -> Result<()> {
        let limits = self.limits;
        ensure!(
            limits.min <= range.min && range.min < range.max && range.max <= limits.max,
            "fan {}: need {} <= min < max <= {}",
            self.name,
            limits.min,
            limits.max
        );
        self.range = range;
        Ok(())
    }

    fn target_for(&self, percent: f64) -> u32 {
        let FanRange { min, max } = self.range;
        let speed = min + (max - min) * percent.clamp(0.0, 100.0) / 100.0;
        let scale = match &self.driver {
            Driver::Files(files) => files.backend.unit().1,
            Driver::Card(_) => 1.0,
        };
        (speed * scale).round() as u32
    }

    /// Takes the fan over from the firmware. A graphics card gives it up with the
    /// first speed it gets.
    fn take(&mut self) -> Result<()> {
        self.written = None;
        match &self.driver {
            Driver::Files(files) => files.write(files.backend.take()),
            Driver::Card(_) => Ok(()),
        }
    }

    /// Hands the fan back.
    fn release(&mut self) -> Result<()> {
        match &mut self.driver {
            Driver::Files(files) => files.write(files.backend.release()),
            Driver::Card(card) => card.stop(),
        }
    }

    /// Moves the fan to its target, and now and then checks on it.
    fn drive(&mut self, check: bool, now: Instant) -> Result<()> {
        if check {
            self.check(now)?;
        }
        if self.written != Some(self.target) {
            match &mut self.driver {
                Driver::Files(files) => files.write((files.backend.speed(), self.target))?,
                Driver::Card(card) => card.set(self.target)?,
            }
            self.written = Some(self.target);
            self.written_at = Some(now);
        }
        Ok(())
    }

    /// Takes the fan back if the SMC, the BIOS, or anyone else changed it, and
    /// warns once about a fan that doesn't turn.
    fn check(&mut self, now: Instant) -> Result<()> {
        let settled = self
            .written_at
            .is_none_or(|at| now.duration_since(at) >= SETTLE);
        let (taken, moved) = match &mut self.driver {
            Driver::Files(files) => {
                let taken = match files.backend {
                    Backend::AppleSmc => files.read("_manual")? != 1,
                    Backend::Pwm => files.read("_enable")? != 1,
                    Backend::MacSmcHwmon => false,
                };
                let moved = settled
                    && self.written.is_some()
                    && files.read(files.backend.speed()).ok() != self.written;
                if taken || (moved && files.backend == Backend::MacSmcHwmon) {
                    files.write(files.backend.take())?;
                }
                (taken, moved)
            }
            Driver::Card(card) => {
                let set = self.written.is_some_and(|speed| speed > 0);
                (set && !card.is_held()?, false)
            }
        };
        if taken {
            eprintln!("{}: the firmware has the fan, taking it back", self.name);
        } else if moved {
            eprintln!(
                "{}: target speed changed elsewhere, setting it again",
                self.name
            );
        }
        if taken || moved {
            self.written = None;
        }

        let rpm = self.rpm();
        let turning = match self.unit() {
            Unit::Rpm => f64::from(rpm.unwrap_or(0)) >= self.limits.min / 2.0,
            // Its RPM range isn't known, and it may rest at 0.
            Unit::Percent => rpm != Some(0) || self.target == 0,
        };
        let rpm = rpm.unwrap_or(0);
        if turning {
            self.slow_since = None;
            self.stuck = false;
        } else if !self.stuck
            && now.duration_since(*self.slow_since.get_or_insert(now)) >= STALL_AFTER
        {
            eprintln!(
                "{}: only {rpm} RPM for {}s; is it stuck?",
                self.name,
                STALL_AFTER.as_secs()
            );
            self.stuck = true;
        }
        Ok(())
    }
}

/// The driver's own watchdog: unless the daemon renews it in time, the driver
/// gives the fans back to the BIOS. Covers a daemon that was killed or hangs.
struct Lease {
    file: PathBuf,
    seconds: u32,
    renewed: Instant,
}

impl Lease {
    fn start(file: PathBuf, seconds: u32) -> Result<Self> {
        write_number(&file, seconds)?;
        Ok(Self {
            file,
            seconds,
            renewed: Instant::now(),
        })
    }

    fn renew(&mut self, now: Instant) -> Result<()> {
        if now.duration_since(self.renewed) >= Duration::from_secs(u64::from(self.seconds)) / 4 {
            write_number(&self.file, self.seconds)?;
            self.renewed = now;
        }
        Ok(())
    }
}

pub struct Fans {
    pub fans: Vec<Fan>,
    mode: Mode,
    lease: Option<Lease>,
    /// The SMC reports a new manual state with a delay, so the first check
    /// after taking the fans waits a full `CHECK_EVERY`.
    checked: Instant,
}

impl Fans {
    /// Finds the fans in the SMC directory, all in zone 0, with the speeds from
    /// the config or else the SMC's; in
    /// [`Mode::Control`], takes them over.
    pub fn open_smc(smc: &Path, config: &[FanConfig], mode: Mode) -> Result<Self> {
        Self::open_smc_with_param(smc, config, mode, Path::new(MACSMC_FAN_CONTROL))
    }

    fn open_smc_with_param(
        smc: &Path,
        config: &[FanConfig],
        mode: Mode,
        fan_control: &Path,
    ) -> Result<Self> {
        let mut fans = Vec::new();
        for entry in std::fs::read_dir(smc)? {
            let file = entry?.file_name();
            let Some(input) = file.to_str().filter(|n| n.starts_with("fan")) else {
                continue;
            };
            let Some(name) = input.strip_suffix("_input") else {
                continue;
            };
            let read = |suffix: &str| read_number(&smc.join(format!("{name}{suffix}")));
            let range = FanRange {
                min: f64::from(read("_min")?),
                max: f64::from(read("_max")?),
            };
            ensure!(
                range.min < range.max,
                "{}: min {} is not below max {}",
                name,
                range.min,
                range.max
            );
            let driver = Driver::Files(Files {
                backend: detect_backend(smc, name)?,
                dir: smc.to_owned(),
                control: name.to_owned(),
                rpm: smc.join(input),
            });
            fans.push(Fan::new(name, 0, driver, range, range));
        }
        ensure!(!fans.is_empty(), "no fans in {}", smc.display());
        for c in config {
            let fan = fans.iter_mut().find(|f| f.name == c.name);
            let fan = fan.with_context(|| format!("no fan {} in {}", c.name, smc.display()))?;
            fan.set_range(FanRange {
                min: c.min,
                max: c.max,
            })?;
        }
        fans.sort_by(|a, b| a.name.cmp(&b.name));

        let gated = |fan: &Fan| matches!(&fan.driver, Driver::Files(f) if f.backend == Backend::MacSmcHwmon);
        if mode == Mode::Control && fans.iter().any(gated) {
            enable_macsmc_fan_control(fan_control)?;
        }
        Self::take_over(fans, mode, None)
    }

    /// The PC fans of the config, each in a zone of its own, in its order; in
    /// [`Mode::Control`], takes them over.
    pub fn open_pwm(chip: &Path, config: &PwmConfig, mode: Mode) -> Result<Self> {
        let mut fans = Vec::new();
        for (zone, c) in config.fans.iter().enumerate() {
            let files = Files {
                backend: Backend::Pwm,
                dir: chip.to_owned(),
                control: format!("pwm{}", c.channel),
                rpm: chip.join(format!("fan{}_input", c.channel)),
            };
            for suffix in ["", "_enable"] {
                files
                    .read(suffix)
                    .with_context(|| format!("fan {}: channel {}", c.name, c.channel))?;
            }
            let range = FanRange {
                min: c.min,
                max: c.max,
            };
            fans.push(Fan::new(
                &c.name,
                zone,
                Driver::Files(files),
                range,
                PERCENT,
            ));
        }

        let watchdog = chip.join(PWM_WATCHDOG);
        let lease = if mode == Mode::DryRun {
            None
        } else if watchdog.exists() {
            Some(Lease::start(watchdog, config.lease)?)
        } else {
            eprintln!(
                "Warning: {} has no {PWM_WATCHDOG}; if t2fanrd is killed, the fans keep their speed",
                config.chip
            );
            None
        };
        Self::take_over(fans, mode, lease)
    }

    fn take_over(fans: Vec<Fan>, mode: Mode, lease: Option<Lease>) -> Result<Self> {
        // Before the first write, so an error hands back what was taken.
        let mut fans = Self {
            fans,
            mode,
            lease,
            checked: Instant::now(),
        };
        if mode == Mode::Control {
            fans.fans.iter_mut().try_for_each(Fan::take)?;
        }
        Ok(fans)
    }

    /// Adds the fans of the config's graphics cards, each card in a zone of its
    /// own from this one on. A card that isn't there yet can still show up.
    pub fn add_cards(&mut self, config: &[CardConfig], first_zone: usize) {
        for (zone, c) in (first_zone..).zip(config) {
            let range = FanRange {
                min: c.min,
                max: c.max,
            };
            let driver = Driver::Card(CardFans::new(c.card));
            self.fans
                .push(Fan::new(&c.name, zone, driver, range, PERCENT));
        }
    }

    /// Sets every fan to its zone's percent of its own range, writing only
    /// changes.
    pub fn set(&mut self, percents: &[f64], now: Instant) -> Result<()> {
        if let Some(lease) = &mut self.lease {
            lease.renew(now)?;
        }
        let check = self.mode == Mode::Control
            && self
                .checked
                .checked_add(CHECK_EVERY)
                .is_some_and(|due| now >= due);
        if check {
            self.checked = now;
        }
        for fan in &mut self.fans {
            fan.target = fan.target_for(percents[fan.zone]);
            let result = match (self.mode, &mut fan.driver) {
                (Mode::Control, _) => fan.drive(check, now),
                // Its speed can be read only once it was reached.
                (Mode::DryRun, Driver::Card(card)) => card.reach(),
                (Mode::DryRun, Driver::Files(_)) => Ok(()),
            };
            let Err(err) = result else {
                fan.trouble = None;
                continue;
            };
            if matches!(fan.driver, Driver::Files(_)) {
                return Err(err);
            }
            // The other fans go on without a graphics card, which looks after
            // itself.
            fan.written = None;
            let trouble = format!("{err:#}");
            if fan.trouble.as_ref() != Some(&trouble) {
                eprintln!("{}: cannot set the fans: {trouble}", fan.name);
                fan.trouble = Some(trouble);
            }
        }
        Ok(())
    }

    /// Leaves the fans to the ones that replace these and have already taken
    /// them. Only a fan they don't have goes back to the firmware.
    pub fn hand_over(mut self, next: &Self) {
        self.fans
            .retain(|fan| next.fans.iter().all(|n| !n.is_same(fan)));
        self.lease = None;
    }

    /// Takes every fan back at once, e.g. after the machine woke up.
    pub fn reclaim(&mut self) -> Result<()> {
        self.checked = Instant::now();
        if self.mode == Mode::Control {
            self.fans.iter_mut().try_for_each(Fan::take)?;
        }
        Ok(())
    }
}

impl Drop for Fans {
    /// Hands the fans back to the firmware on a normal stop, an error or a
    /// panic.
    fn drop(&mut self) {
        if self.mode == Mode::DryRun {
            return;
        }
        let mut released = true;
        for fan in &mut self.fans {
            if let Err(err) = fan.release() {
                eprintln!("{}: {err:#}", fan.name);
                released = false;
            }
        }
        // A fan that didn't go back leaves the watchdog on, to try again.
        if let Some(lease) = self.lease.as_ref().filter(|_| released) {
            if let Err(err) = write_number(&lease.file, 0) {
                eprintln!("{err:#}");
            }
        }
    }
}

fn read_number(path: &Path) -> Result<u32> {
    std::fs::read_to_string(path)
        .with_context(|| format!("cannot read {}", path.display()))?
        .trim()
        .parse()
        .with_context(|| format!("{} is not a number", path.display()))
}

fn write_number(path: &Path, value: u32) -> Result<()> {
    std::fs::write(path, value.to_string())
        .with_context(|| format!("cannot write {}", path.display()))
}

fn detect_backend(smc: &Path, fan: &str) -> Result<Backend> {
    let has = |suffix: &str| smc.join(format!("{fan}{suffix}")).exists();
    if has("_manual") {
        Ok(Backend::AppleSmc)
    } else if has("_target") {
        Ok(Backend::MacSmcHwmon)
    } else {
        bail!(
            "{}: neither {fan}_manual nor {fan}_target found",
            smc.display()
        );
    }
}

fn enable_macsmc_fan_control(path: &Path) -> Result<()> {
    let value = match std::fs::read_to_string(path) {
        Ok(value) => value,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("cannot read {}", path.display())),
    };
    if matches!(value.trim(), "Y" | "y" | "1") {
        return Ok(());
    }
    std::fs::write(path, "1").with_context(|| {
        format!(
            concat!(
                "cannot enable macsmc_hwmon fan control via {} ",
                "(set `options macsmc_hwmon fan_control=1` in /etc/modprobe.d/)"
            ),
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::config::PwmFanConfig;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("t2fanrd-fan-{tag}-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).expect("create test temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_fan_basics(dir: &Path) {
        fs::write(dir.join("fan1_input"), "2000\n").expect("write input");
        fs::write(dir.join("fan1_min"), "1250\n").expect("write min");
        fs::write(dir.join("fan1_max"), "6336\n").expect("write max");
    }

    #[test]
    fn macsmc_hwmon_enables_fan_control_sets_target_reclaims_and_releases() {
        let root = TempDir::new("macsmc");
        let dir = root.path().join("hwmon3");
        let param = root.path().join("fan_control");
        fs::create_dir_all(&dir).expect("create hwmon3");
        write_fan_basics(&dir);
        fs::write(dir.join("fan1_target"), "2000\n").expect("write target");
        fs::write(&param, "N\n").expect("write fan_control");

        {
            let mut fans = Fans::open_smc_with_param(&dir, &[], Mode::Control, &param)
                .expect("open macsmc fans");
            let t0 = Instant::now();
            assert_eq!(fs::read_to_string(&param).expect("read param"), "1");
            assert_eq!(
                fs::read_to_string(dir.join("fan1_target")).expect("read target"),
                "0"
            );

            fans.set(&[100.0], t0).expect("set full speed");
            assert_eq!(
                fs::read_to_string(dir.join("fan1_target")).expect("read target"),
                "6336"
            );

            // Simulate the SMC changing the target while the daemon runs.
            fs::write(dir.join("fan1_target"), "1800").expect("simulate smc");
            fans.set(&[100.0], t0 + CHECK_EVERY)
                .expect("reclaim after drift");
            assert_eq!(
                fs::read_to_string(dir.join("fan1_target")).expect("read target"),
                "6336"
            );

            fans.reclaim().expect("reclaim after sleep");
            assert_eq!(
                fs::read_to_string(dir.join("fan1_target")).expect("read target"),
                "0"
            );
            fans.set(&[50.0], t0 + CHECK_EVERY + Duration::from_secs(1))
                .expect("set 50%");
            assert_eq!(
                fs::read_to_string(dir.join("fan1_target")).expect("read target"),
                "3793"
            );
        }
        assert_eq!(
            fs::read_to_string(dir.join("fan1_target")).expect("read target"),
            "0"
        );
    }

    #[test]
    fn macsmc_hwmon_dry_run_writes_nothing() {
        let root = TempDir::new("macsmc-dry");
        let dir = root.path().join("hwmon3");
        let param = root.path().join("fan_control");
        fs::create_dir_all(&dir).expect("create hwmon3");
        write_fan_basics(&dir);
        fs::write(dir.join("fan1_target"), "2000\n").expect("write target");
        fs::write(&param, "N\n").expect("write fan_control");

        let t0 = Instant::now();
        {
            let mut fans =
                Fans::open_smc_with_param(&dir, &[], Mode::DryRun, &param).expect("open dry run");
            fans.set(&[100.0], t0).expect("dry run set");
            fans.reclaim().expect("dry run reclaim");
        }
        assert_eq!(fs::read_to_string(&param).expect("read param"), "N\n");
        assert_eq!(
            fs::read_to_string(dir.join("fan1_target")).expect("read target"),
            "2000\n"
        );
    }

    fn read(dir: &Path, file: &str) -> String {
        fs::read_to_string(dir.join(file)).expect("read test file")
    }

    fn pwm_chip(root: &TempDir) -> (PathBuf, PwmConfig) {
        let dir = root.path().join("hwmon8");
        fs::create_dir_all(&dir).expect("create hwmon8");
        for (file, value) in [
            ("fan1_input", "1000"),
            ("pwm1", "76"),
            ("pwm1_enable", "2"),
            ("fan3_input", "5900"),
            ("pwm3", "113"),
            ("pwm3_enable", "2"),
            (PWM_WATCHDOG, "0"),
        ] {
            fs::write(dir.join(file), value).expect("write test file");
        }
        let fan = |name: &str, channel, min, max| PwmFanConfig {
            name: name.to_owned(),
            channel,
            min,
            max,
            curves: Vec::new(),
        };
        let config = PwmConfig {
            chip: "nct6687".to_owned(),
            lease: 20,
            fans: vec![fan("cpu", 1, 20.0, 100.0), fan("small", 3, 0.0, 60.0)],
        };
        (dir, config)
    }

    #[test]
    fn pwm_drives_each_fan_by_its_zone_and_gives_them_back() {
        let root = TempDir::new("pwm");
        let (dir, config) = pwm_chip(&root);
        {
            let mut fans = Fans::open_pwm(&dir, &config, Mode::Control).expect("open pwm fans");
            assert_eq!(read(&dir, PWM_WATCHDOG), "20");
            assert_eq!(read(&dir, "pwm1_enable"), "1");

            let t0 = Instant::now();
            fans.set(&[0.0, 100.0], t0).expect("set");
            assert_eq!(read(&dir, "pwm1"), "51");
            assert_eq!(read(&dir, "pwm3"), "153");

            // The watchdog ran out while the daemon hung.
            fs::write(dir.join("pwm1_enable"), "2").expect("simulate the BIOS");
            fs::write(dir.join("pwm1"), "76").expect("simulate the BIOS");
            fs::write(dir.join(PWM_WATCHDOG), "0").expect("simulate the BIOS");
            fans.set(&[0.0, 100.0], t0 + CHECK_EVERY + Duration::from_secs(1))
                .expect("take the fan back");
            assert_eq!(read(&dir, "pwm1_enable"), "1");
            assert_eq!(read(&dir, "pwm1"), "51");
            assert_eq!(read(&dir, PWM_WATCHDOG), "20");
        }
        assert_eq!(read(&dir, "pwm1_enable"), "2");
        assert_eq!(read(&dir, "pwm3_enable"), "2");
        assert_eq!(read(&dir, PWM_WATCHDOG), "0");
    }

    #[test]
    fn hand_over_gives_back_only_the_fans_that_are_gone() {
        let root = TempDir::new("pwm-next");
        let (dir, mut config) = pwm_chip(&root);
        let first = Fans::open_pwm(&dir, &config, Mode::Control).expect("open pwm fans");
        config.fans.remove(1);
        let next = Fans::open_pwm(&dir, &config, Mode::Control).expect("open one of them");
        first.hand_over(&next);
        assert_eq!(read(&dir, "pwm1_enable"), "1");
        assert_eq!(read(&dir, "pwm3_enable"), "2");
        assert_eq!(read(&dir, PWM_WATCHDOG), "20");
        drop(next);
        assert_eq!(read(&dir, "pwm1_enable"), "2");
        assert_eq!(read(&dir, PWM_WATCHDOG), "0");
    }

    #[test]
    fn smc_fans_take_the_speeds_from_the_config() {
        let root = TempDir::new("macsmc-range");
        let dir = root.path().join("hwmon3");
        fs::create_dir_all(&dir).expect("create hwmon3");
        write_fan_basics(&dir);
        fs::write(dir.join("fan1_target"), "0\n").expect("write target");
        let open = |name: &str, min, max| {
            let fan = FanConfig {
                name: name.to_owned(),
                min,
                max,
            };
            Fans::open_smc_with_param(&dir, &[fan], Mode::DryRun, Path::new("/none"))
        };
        let fans = open("fan1", 1600.0, 5000.0).expect("open with a range");
        assert_eq!(fans.fans[0].target_for(0.0), 1600);
        assert_eq!(fans.fans[0].limits.max, 6336.0);
        assert!(open("fan1", 900.0, 5000.0).is_err());
        assert!(open("fan2", 1600.0, 5000.0).is_err());
    }

    #[test]
    fn pwm_dry_run_writes_nothing() {
        let root = TempDir::new("pwm-dry");
        let (dir, config) = pwm_chip(&root);
        let mut fans = Fans::open_pwm(&dir, &config, Mode::DryRun).expect("open dry run");
        fans.set(&[50.0, 50.0], Instant::now())
            .expect("dry run set");
        assert_eq!(fans.fans[0].target, 153);
        drop(fans);
        assert_eq!(read(&dir, "pwm1"), "76");
        assert_eq!(read(&dir, "pwm1_enable"), "2");
        assert_eq!(read(&dir, PWM_WATCHDOG), "0");
    }

    #[test]
    fn applesmc_sets_manual_and_output_and_releases_on_drop() {
        let root = TempDir::new("applesmc");
        let dir = root.path().join("APP0001:00");
        let param = root.path().join("unused_fan_control");
        fs::create_dir_all(&dir).expect("create APP0001");
        write_fan_basics(&dir);
        fs::write(dir.join("fan1_manual"), "0\n").expect("write manual");
        fs::write(dir.join("fan1_output"), "2000\n").expect("write output");

        let t0 = Instant::now();
        {
            let mut fans =
                Fans::open_smc_with_param(&dir, &[], Mode::Control, &param).expect("open applesmc");
            assert_eq!(
                fs::read_to_string(dir.join("fan1_manual")).expect("read manual"),
                "1"
            );
            fans.set(&[100.0], t0).expect("set full speed");
            assert_eq!(
                fs::read_to_string(dir.join("fan1_output")).expect("read output"),
                "6336"
            );
        }
        assert_eq!(
            fs::read_to_string(dir.join("fan1_manual")).expect("read manual"),
            "0"
        );
    }
}
