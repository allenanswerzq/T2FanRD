//! The T2's fans. Supports both mainline `macsmc_hwmon` (Linux 7.3+, which
//! writes RPMs in `min..=max` to `fanN_target` and `0` to return a fan to SMC
//! auto control) and legacy `applesmc` (`fanN_manual` + `fanN_output`). The
//! SMC takes the fans back after sleep, so the daemon checks that it still has
//! them and reclaims them.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};

const CHECK_EVERY: Duration = Duration::from_secs(5);
const STALL_AFTER: Duration = Duration::from_secs(10);
const MACSMC_FAN_CONTROL: &str = "/sys/module/macsmc_hwmon/parameters/fan_control";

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
}

pub struct Fan {
    pub name: String,
    base: PathBuf,
    min: u32,
    max: u32,
    pub target: u32,
    written: Option<u32>,
    slow_since: Option<Instant>,
    stall_reported: bool,
}

impl Fan {
    fn path(&self, suffix: &str) -> PathBuf {
        self.base.with_file_name(format!("{}{suffix}", self.name))
    }

    fn read(&self, suffix: &str) -> Result<u32> {
        let path = self.path(suffix);
        std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read {}", path.display()))?
            .trim()
            .parse()
            .with_context(|| format!("{} is not a number", path.display()))
    }

    fn write(&self, suffix: &str, value: u32) -> Result<()> {
        let path = self.path(suffix);
        std::fs::write(&path, value.to_string())
            .with_context(|| format!("cannot write {}", path.display()))
    }

    /// The speed the fan reports.
    pub fn rpm(&self) -> Option<u32> {
        self.read("_input").ok()
    }

    fn rpm_for(&self, percent: f64) -> u32 {
        let percent = percent.clamp(0.0, 100.0);
        let rpm = self.min + (f64::from(self.max - self.min) * percent / 100.0).round() as u32;
        rpm.clamp(self.min, self.max)
    }

    /// Takes the fan back if the SMC or anyone else changed it, and warns
    /// once about a fan that doesn't turn.
    fn check(&mut self, backend: Backend, now: Instant) -> Result<()> {
        match backend {
            Backend::AppleSmc => {
                if self.read("_manual")? != 1 {
                    eprintln!("{}: the SMC has the fan, taking it back", self.name);
                    self.write("_manual", 1)?;
                    self.written = None;
                } else if self.written.is_some() && self.read("_output").ok() != self.written {
                    eprintln!(
                        "{}: target speed changed elsewhere, setting it again",
                        self.name
                    );
                    self.written = None;
                }
            }
            Backend::MacSmcHwmon => {
                if self.written.is_some() && self.read("_target").ok() != self.written {
                    eprintln!(
                        "{}: target speed changed elsewhere, taking it back",
                        self.name
                    );
                    // Clearing macsmc_hwmon's cached manual_enabled flag forces
                    // the next target write to re-enable manual mode in the SMC.
                    self.write("_target", 0)?;
                    self.written = None;
                }
            }
        }

        let rpm = self.rpm().unwrap_or(0);
        if rpm >= self.min / 2 {
            self.slow_since = None;
            self.stall_reported = false;
        } else if !self.stall_reported
            && now.duration_since(*self.slow_since.get_or_insert(now)) >= STALL_AFTER
        {
            eprintln!(
                "{}: only {rpm} RPM for {}s; is it stuck?",
                self.name,
                STALL_AFTER.as_secs()
            );
            self.stall_reported = true;
        }
        Ok(())
    }
}

pub struct Fans {
    pub fans: Vec<Fan>,
    backend: Backend,
    mode: Mode,
    /// The SMC reports a new manual state with a delay, so the first check
    /// after taking the fans waits a full `CHECK_EVERY`.
    checked: Instant,
}

impl Fans {
    /// Finds the fans in the SMC directory; in [`Mode::Control`], takes them over.
    pub fn open(smc: &Path, mode: Mode) -> Result<Self> {
        Self::open_with_param(smc, mode, Path::new(MACSMC_FAN_CONTROL))
    }

    fn open_with_param(smc: &Path, mode: Mode, fan_control: &Path) -> Result<Self> {
        let mut fans = Vec::new();
        for entry in std::fs::read_dir(smc)? {
            let file = entry?.file_name();
            let Some(name) = file
                .to_str()
                .and_then(|n| n.strip_suffix("_input"))
                .filter(|n| n.starts_with("fan"))
            else {
                continue;
            };
            let mut fan = Fan {
                base: smc.join(name),
                name: name.to_owned(),
                min: 0,
                max: 0,
                target: 0,
                written: None,
                slow_since: None,
                stall_reported: false,
            };
            fan.min = fan.read("_min")?;
            fan.max = fan.read("_max")?;
            ensure!(
                fan.min < fan.max,
                "{}: min {} is not below max {}",
                name,
                fan.min,
                fan.max
            );
            fans.push(fan);
        }
        ensure!(!fans.is_empty(), "no fans in {}", smc.display());
        fans.sort_by(|a, b| a.name.cmp(&b.name));
        let backend = detect_backend(smc, &fans[0])?;

        if mode == Mode::Control && backend == Backend::MacSmcHwmon {
            enable_macsmc_fan_control(fan_control)?;
            // Reset any stale manual_enabled state in macsmc_hwmon and verify
            // that fanN_target accepts writes before entering the control loop.
            for fan in &fans {
                fan.write("_target", 0)?;
            }
        }

        let fans = Self {
            fans,
            backend,
            mode,
            checked: Instant::now(),
        };
        if mode == Mode::Control && backend == Backend::AppleSmc {
            for fan in &fans.fans {
                fan.write("_manual", 1)?;
            }
        }
        Ok(fans)
    }

    /// Sets every fan to `percent` of its own RPM range, writing only changes.
    pub fn set(&mut self, percent: f64, now: Instant) -> Result<()> {
        let check = self.mode == Mode::Control
            && self
                .checked
                .checked_add(CHECK_EVERY)
                .is_some_and(|due| now >= due);
        if check {
            self.checked = now;
        }
        let target_suffix = match self.backend {
            Backend::AppleSmc => "_output",
            Backend::MacSmcHwmon => "_target",
        };
        for fan in &mut self.fans {
            fan.target = fan.rpm_for(percent);
            if self.mode == Mode::DryRun {
                continue;
            }
            if check {
                fan.check(self.backend, now)?;
            }
            if fan.written != Some(fan.target) {
                fan.write(target_suffix, fan.target)?;
                fan.written = Some(fan.target);
            }
        }
        Ok(())
    }

    /// Takes every fan back at once, e.g. after the machine woke up.
    pub fn reclaim(&mut self) -> Result<()> {
        self.checked = Instant::now();
        if self.mode == Mode::Control {
            for fan in &mut self.fans {
                match self.backend {
                    Backend::AppleSmc => fan.write("_manual", 1)?,
                    // Writing 0 clears macsmc_hwmon's cached manual_enabled
                    // flag so the following set() re-enables manual mode in
                    // the SMC (macsmc_hwmon's resume hook skips FS!-based Macs).
                    Backend::MacSmcHwmon => fan.write("_target", 0)?,
                }
                fan.written = None;
            }
        }
        Ok(())
    }
}

impl Drop for Fans {
    /// Hands the fans back to the SMC on a normal stop, an error or a panic.
    fn drop(&mut self) {
        if self.mode == Mode::Control {
            let suffix = match self.backend {
                Backend::AppleSmc => "_manual",
                Backend::MacSmcHwmon => "_target",
            };
            for fan in &self.fans {
                if let Err(err) = fan.write(suffix, 0) {
                    eprintln!("{}: {err:#}", fan.name);
                }
            }
        }
    }
}

fn detect_backend(smc: &Path, first: &Fan) -> Result<Backend> {
    if first.path("_manual").exists() {
        Ok(Backend::AppleSmc)
    } else if first.path("_target").exists() {
        Ok(Backend::MacSmcHwmon)
    } else {
        bail!(
            "{}: neither {}_manual nor {}_target found",
            smc.display(),
            first.name,
            first.name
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
            let mut fans =
                Fans::open_with_param(&dir, Mode::Control, &param).expect("open macsmc fans");
            let t0 = Instant::now();
            assert_eq!(fs::read_to_string(&param).expect("read param"), "1");
            assert_eq!(
                fs::read_to_string(dir.join("fan1_target")).expect("read target"),
                "0"
            );

            fans.set(100.0, t0).expect("set full speed");
            assert_eq!(
                fs::read_to_string(dir.join("fan1_target")).expect("read target"),
                "6336"
            );

            // Simulate the SMC changing the target while the daemon runs.
            fs::write(dir.join("fan1_target"), "1800").expect("simulate smc");
            fans.set(100.0, t0 + CHECK_EVERY)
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
            fans.set(50.0, t0 + CHECK_EVERY + Duration::from_secs(1))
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
            let mut fans = Fans::open_with_param(&dir, Mode::DryRun, &param).expect("open dry run");
            fans.set(100.0, t0).expect("dry run set");
            fans.reclaim().expect("dry run reclaim");
        }
        assert_eq!(fs::read_to_string(&param).expect("read param"), "N\n");
        assert_eq!(
            fs::read_to_string(dir.join("fan1_target")).expect("read target"),
            "2000\n"
        );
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
                Fans::open_with_param(&dir, Mode::Control, &param).expect("open applesmc");
            assert_eq!(
                fs::read_to_string(dir.join("fan1_manual")).expect("read manual"),
                "1"
            );
            fans.set(100.0, t0).expect("set full speed");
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
