//! The daemon: reads the curves, moves the fans, and takes changes from the
//! control socket.

use std::{
    collections::BTreeSet,
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};

use crate::{
    api::{Command, CpuState, CurveNumbers, FanState, State},
    config::{Config, CurveConfig, FanConfig, OutputConfig},
    control::Control,
    curve::Curve,
    fan::{FanRange, Fans, Mode},
    file::{ConfigFile, Part},
    sensor,
};

/// Changes are saved once none has come for this long.
const SAVE_AFTER: Duration = Duration::from_secs(1);

pub struct Daemon {
    file: ConfigFile,
    mode: Mode,
    /// What the fans follow now: the file with the changes from the socket.
    config: Config,
    /// The file without them, which a reset brings back.
    default: Config,
    hardware: Hardware,
    full_speed: bool,
    sleep_clock: SleepClock,
    failure: Option<String>,
    /// What changed over the socket and isn't in the file yet, and when the
    /// last change came, unless saving it failed.
    unsaved: BTreeSet<Part>,
    changed: Option<Instant>,
    notice: Option<String>,
}

/// What a config opens.
struct Hardware {
    /// In the config's order; empty when the fans stay at full speed and a
    /// sensor is missing.
    curves: Vec<Curve>,
    zones: Vec<Zone>,
    fans: Fans,
}

impl Hardware {
    fn open(config: &Config, mode: Mode, full_speed: bool) -> Result<Self> {
        let curves: Result<Vec<Curve>> = config.curves.iter().map(Curve::open).collect();
        let curves = match curves {
            Err(err) if full_speed => {
                eprintln!("Warning: cannot follow the curves: {err:#}");
                Vec::new()
            }
            curves => curves?,
        };
        let mut fans = match &config.pwm {
            Some(pwm) => Fans::open_pwm(&sensor::chip_dir(&pwm.chip)?, pwm, mode)?,
            None => Fans::open_smc(&sensor::smc_dir()?, &config.fans, mode)?,
        };
        let zones = zones(config);
        fans.add_cards(&config.cards, zones.len() - config.cards.len());
        Ok(Self {
            curves,
            zones,
            fans,
        })
    }
}

impl Daemon {
    pub fn open(path: PathBuf, mode: Mode, full_speed: bool) -> Result<Self> {
        let mut file = ConfigFile::new(path);
        let config = file.load()?;
        Ok(Self {
            hardware: Hardware::open(&config, mode, full_speed)?,
            file,
            mode,
            default: config.clone(),
            config,
            full_speed,
            sleep_clock: SleepClock::new(),
            failure: None,
            unsaved: BTreeSet::new(),
            changed: None,
            notice: None,
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// One step: reads the sensors and moves the fans.
    pub fn update(&mut self, now: Instant) -> Result<()> {
        if self.file.changed() {
            self.reload();
        }
        if let Some(slept) = self.sleep_clock.slept() {
            println!(
                "Woke up after {}s of sleep; taking the fans back",
                slept.as_secs()
            );
            self.hardware.curves.iter_mut().for_each(Curve::reset);
            let zones = self.hardware.zones.iter_mut();
            zones.for_each(|z| z.control.reset());
            self.hardware.fans.reclaim()?;
        }

        // What each curve asks for; None when a sensor of it failed.
        let mut failed = None;
        let stale_after = Duration::from_secs_f64(self.config.stale_after);
        let mut wanted = Vec::with_capacity(self.hardware.curves.len());
        for curve in &mut self.hardware.curves {
            wanted.push(match curve.update(now, stale_after) {
                Ok(percent) => Some(percent),
                Err(err) => {
                    failed = failed.or(Some(err));
                    None
                }
            });
        }
        if let Some(err) = &failed {
            if self.failure.as_ref() != Some(err) {
                eprintln!("Sensor failed, its fans at full speed: {err}");
            }
        } else if self.failure.is_some() {
            println!("Sensors work again");
        }
        self.failure = failed;

        for zone in &mut self.hardware.zones {
            if self.full_speed {
                zone.hold_full(now, None);
            } else {
                zone.update(now, &wanted);
            }
        }
        let percents: Vec<f64> = self.hardware.zones.iter().map(|z| z.percent).collect();
        self.hardware.fans.set(&percents, now)?;

        if self
            .changed
            .is_some_and(|at| now.duration_since(at) >= SAVE_AFTER)
        {
            self.save();
        }
        Ok(())
    }

    /// Takes over what was edited in the file by hand. A file that doesn't work
    /// changes nothing, so the fans go on with the last one that did.
    fn reload(&mut self) {
        // Into the edited file, so that neither side's changes are lost.
        self.save();
        let adopted = match self.file.load() {
            // As after a save of our own.
            Ok(config) if config == self.config => Ok(()),
            Ok(config) => self.adopt(config),
            Err(err) => Err(err),
        };
        self.notice = adopted.err().map(|err| {
            eprintln!("Going on with the last config: {err:#}");
            format!("{err:#}")
        });
    }

    fn adopt(&mut self, config: Config) -> Result<()> {
        let next = match Hardware::open(&config, self.mode, self.full_speed) {
            Ok(next) => next,
            Err(err) => {
                // It may have taken the fans before it failed, and let go.
                self.hardware.fans.reclaim()?;
                return Err(err);
            }
        };
        println!("Following the edited {}", self.file.path().display());
        let last = std::mem::replace(&mut self.hardware, next);
        last.fans.hand_over(&self.hardware.fans);
        self.default = config.clone();
        self.config = config;
        self.unsaved.clear();
        Ok(())
    }

    /// Runs a command from the socket. The fans move with the next update.
    pub fn apply(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Fan { name, min, max } => {
                let range = FanRange {
                    min: tidy(min),
                    max: tidy(max),
                };
                self.set_fan(name, Some(range))
            }
            Command::ResetFan(name) => {
                let range = fan_range(&self.default, &name);
                self.set_fan(name, range)
            }
            Command::Curve {
                name,
                low,
                high,
                average,
                hysteresis,
                exponent,
            } => {
                let now = curve(&self.config, &name)?.clone();
                self.set_curve(CurveConfig {
                    low: low.map_or(now.low, tidy),
                    high: high.map_or(now.high, tidy),
                    average: average.map_or(now.average, tidy),
                    hysteresis: hysteresis.map_or(now.hysteresis, tidy),
                    exponent: exponent.map_or(now.exponent, tidy),
                    ..now
                })
            }
            Command::ResetCurve(name) => {
                let default = curve(&self.default, &name)?.clone();
                self.set_curve(default)
            }
            Command::FullSpeed(on) => {
                ensure!(
                    on || !self.hardware.curves.is_empty(),
                    "the temperatures cannot be read, so the fans stay at full speed"
                );
                self.full_speed = on;
                println!(
                    "Full speed turned {} over the socket",
                    if on { "on" } else { "off" }
                );
                Ok(())
            }
        }
    }

    /// Writes changes that wait for it, e.g. before the daemon stops.
    pub fn save(&mut self) {
        self.changed = None;
        // A dry run changes nothing, its config file included.
        if self.unsaved.is_empty() || self.mode == Mode::DryRun {
            return;
        }
        match self.file.save(&self.unsaved, &self.config) {
            Ok(()) => {
                self.unsaved.clear();
                self.notice = None;
            }
            Err(err) => {
                eprintln!("Changes are lost when t2fanrd stops: {err:#}");
                self.notice = Some(format!("{err:#}"));
            }
        }
    }

    /// The state for the socket's clients, with what keeps the processor busy.
    pub fn state(&self, cpu: Option<CpuState>) -> State {
        let Hardware {
            curves,
            zones,
            fans,
        } = &self.hardware;
        let fan_states = fans
            .fans
            .iter()
            .map(|fan| {
                let zone = &zones[fan.zone];
                let name = |&i: &usize| curves.get(i).map(|c| c.name().to_owned());
                let default = fan_range(&self.default, &fan.name).unwrap_or(fan.limits);
                FanState {
                    name: fan.name.clone(),
                    unit: fan.unit(),
                    rpm: fan.rpm(),
                    percent: zone.percent,
                    min: fan.range.min,
                    max: fan.range.max,
                    default_min: default.min,
                    default_max: default.max,
                    limit_min: fan.limits.min,
                    limit_max: fan.limits.max,
                    lowest: fan.lowest(),
                    follows: zone.curves.iter().filter_map(name).collect(),
                    led_by: zone.led_by.as_ref().and_then(name),
                    stuck: fan.stuck,
                }
            })
            .collect();
        State {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            config: self.file.path().display().to_string(),
            full_speed: self.full_speed,
            notice: self.notice.clone(),
            fans: fan_states,
            curves: curves
                .iter()
                .zip(&self.default.curves)
                .map(|(curve, default)| curve.state(CurveNumbers::from(default)))
                .collect(),
            cpu,
        }
    }

    /// Prints one line of temperatures and speeds.
    pub fn trace(&self) {
        let mut line = String::new();
        for c in &self.hardware.curves {
            line += &format!("{} {:.1}C {:3.0}%  ", c.name(), c.temp, c.percent);
        }
        for (i, zone) in self.hardware.zones.iter().enumerate() {
            line += &format!("| want {:3.0}% set {:5.1}% |", zone.demand, zone.percent);
            for f in self.hardware.fans.fans.iter().filter(|f| f.zone == i) {
                let rpm = f.rpm().map_or_else(|| "?".to_owned(), |r| r.to_string());
                line += &format!(" {} {rpm}/{} ", f.name, f.target);
            }
        }
        println!("{line}");
    }

    /// Gives a fan this range; None is the SMC's.
    fn set_fan(&mut self, name: String, range: Option<FanRange>) -> Result<()> {
        let fans = &mut self.hardware.fans.fans;
        let fan = fans.iter_mut().find(|f| f.name == name);
        let fan = fan.with_context(|| format!("no fan {name}"))?;
        fan.set_range(range.unwrap_or(fan.limits))?;
        let FanRange { min, max } = fan.range;
        if !self.config.set_fan_range(&name, min, max) {
            let name = name.clone();
            self.config.fans.push(FanConfig { name, min, max });
        }
        if range.is_none() {
            self.config.fans.retain(|f| f.name != name);
        }
        self.unsaved.insert(Part::Fan(name));
        self.changed = Some(Instant::now());
        Ok(())
    }

    /// Gives the curve with this name these numbers.
    fn set_curve(&mut self, config: CurveConfig) -> Result<()> {
        config.check()?;
        let curves = &mut self.config.curves;
        let i = curves.iter().position(|c| c.name == config.name);
        let i = i.with_context(|| format!("no curve {}", config.name))?;
        if let Some(curve) = self.hardware.curves.get_mut(i) {
            curve.retune(&config);
        }
        self.unsaved.insert(Part::Curve(config.name.clone()));
        self.changed = Some(Instant::now());
        curves[i] = config;
        Ok(())
    }
}

/// Whoever sends a number may have computed it, like 1.7000000000000002, and
/// the file is for people.
fn tidy(number: f64) -> f64 {
    (number * 100.0).round() / 100.0
}

fn curve<'a>(config: &'a Config, name: &str) -> Result<&'a CurveConfig> {
    let curve = config.curves.iter().find(|c| c.name == name);
    curve.with_context(|| format!("no curve {name}"))
}

/// The range the config gives a fan, if it does.
fn fan_range(config: &Config, name: &str) -> Option<FanRange> {
    let (min, max) = config.fan_range(name)?;
    Some(FanRange { min, max })
}

/// Fans that move together: the curves they follow, by index, and the speed
/// those lead to.
struct Zone {
    curves: Vec<usize>,
    control: Control,
    /// The hottest curve's speed, and that curve unless all are cool.
    demand: f64,
    led_by: Option<usize>,
    /// The speed the fans get.
    percent: f64,
}

impl Zone {
    fn new(curves: Vec<usize>, output: OutputConfig) -> Self {
        Self {
            curves,
            control: Control::new(output),
            demand: 0.0,
            led_by: None,
            percent: 0.0,
        }
    }

    /// Follows what each curve asks for. A failed curve means full speed.
    fn update(&mut self, now: Instant, wanted: &[Option<f64>]) {
        if let Some(&failed) = self.curves.iter().find(|&&i| wanted[i].is_none()) {
            self.hold_full(now, Some(failed));
            return;
        }
        self.demand = 0.0;
        self.led_by = None;
        for &i in &self.curves {
            let percent = wanted[i].unwrap_or(100.0);
            if percent > self.demand {
                self.demand = percent;
                self.led_by = Some(i);
            }
        }
        self.percent = self.control.update(now, self.demand);
    }

    /// Goes to full speed, for a curve or because the user wants it.
    fn hold_full(&mut self, now: Instant, led_by: Option<usize>) {
        self.demand = 100.0;
        self.led_by = led_by;
        self.percent = 100.0;
        self.control.hold(now, 100.0);
    }
}

/// One zone with every curve for a T2's fans or one for each fan of a PC, and
/// then one for each graphics card.
fn zones(config: &Config) -> Vec<Zone> {
    let all = 0..config.curves.len();
    let named = |names: &[String]| -> Vec<usize> {
        let followed = |&i: &usize| names.contains(&config.curves[i].name);
        all.clone().filter(followed).collect()
    };
    let mut followed: Vec<Vec<usize>> = match &config.pwm {
        None => vec![all.clone().collect()],
        Some(pwm) => pwm.fans.iter().map(|fan| named(&fan.curves)).collect(),
    };
    followed.extend(config.cards.iter().map(|card| named(&card.curves)));
    followed
        .into_iter()
        .map(|curves| Zone::new(curves, config.output))
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zone_names_the_curve_that_leads_or_failed() {
        let now = Instant::now();
        let mut zone = Zone::new(vec![0, 2], OutputConfig::default());
        zone.update(now, &[Some(20.0), Some(90.0), Some(40.0)]);
        assert_eq!((zone.percent, zone.led_by), (40.0, Some(2)));
        zone.update(now, &[Some(0.0), None, Some(0.0)]);
        assert_eq!((zone.demand, zone.led_by), (0.0, None));
        zone.update(now, &[None, Some(0.0), Some(0.0)]);
        assert_eq!((zone.percent, zone.led_by), (100.0, Some(0)));
    }

    #[test]
    fn a_graphics_card_gets_a_zone_after_the_other_fans() {
        const CURVES: &str = r#"
            [[curve]]
            name = "cpu"
            sensors = ["k10temp:Tctl"]
            low = 60
            high = 90
            [[curve]]
            name = "gpu"
            sensors = ["nvidia:gpu0"]
            low = 60
            high = 85
            [[gpu]]
            name = "gpu"
            curves = ["gpu"]
        "#;
        const PWM: &str = r#"
            [pwm]
            chip = "nct6687"
            [[pwm.fan]]
            name = "cpu"
            channel = 1
            curves = ["cpu"]
        "#;
        let followed = |text: &str| -> Vec<Vec<usize>> {
            let config = Config::parse(text).unwrap();
            zones(&config).into_iter().map(|z| z.curves).collect()
        };
        assert_eq!(followed(CURVES), [vec![0, 1], vec![1]]);
        assert_eq!(followed(&format!("{CURVES}{PWM}")), [vec![0], vec![1]]);
    }
}
