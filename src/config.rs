//! The config file: how often to update, how the fans move, and the curves
//! that turn temperatures into fan speed.

use std::path::PathBuf;

use anyhow::{anyhow, ensure, Result};
use serde::Deserialize;

use crate::socket;

/// The temperatures a curve may use, in degrees Celsius.
const TEMPS: std::ops::RangeInclusive<f64> = 0.0..=150.0;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Seconds between updates.
    #[serde(default = "default_interval")]
    pub interval: f64,
    /// Seconds without a good reading before a sensor counts as failed and
    /// the fans go to full speed.
    #[serde(default = "default_stale_after")]
    pub stale_after: f64,
    #[serde(default)]
    pub output: OutputConfig,
    #[serde(rename = "curve")]
    pub curves: Vec<CurveConfig>,
    /// How fast a Mac's fans turn, where that isn't what the SMC says.
    #[serde(default, rename = "fan")]
    pub fans: Vec<FanConfig>,
    /// A PC's fans. Without it, the T2's fans all follow every curve.
    pub pwm: Option<PwmConfig>,
    /// The fans of NVIDIA graphics cards.
    #[serde(default, rename = "gpu")]
    pub cards: Vec<CardConfig>,
    /// Lets programs watch and change the fans. Without it there is no socket.
    pub socket: Option<SocketConfig>,
}

/// The control socket for `t2fanrd ctl` and programs like Fanview.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SocketConfig {
    #[serde(default = "default_socket")]
    pub path: PathBuf,
    /// The group whose members may use it, next to root.
    pub group: Option<String>,
}

/// The speeds of a Mac's fan at 0% and at 100% of the curves, in RPM.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FanConfig {
    /// The SMC's name for it, like fan1.
    pub name: String,
    pub min: f64,
    pub max: f64,
}

/// Fans on a PC mainboard, driven through a hwmon chip's pwmN files.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PwmConfig {
    /// The chip's hwmon name, like nct6687.
    pub chip: String,
    /// Seconds after which the driver gives the fans back to the BIOS when
    /// the daemon stops answering, if the driver has a watchdog.
    #[serde(default = "default_lease")]
    pub lease: u32,
    #[serde(rename = "fan")]
    pub fans: Vec<PwmFanConfig>,
}

/// One fan header: it follows the hottest of its own curves.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PwmFanConfig {
    pub name: String,
    /// The N of pwmN and fanN_input.
    pub channel: u8,
    /// Percent of full power at 0% and at 100% of the curves.
    #[serde(default)]
    pub min: f64,
    #[serde(default = "default_max")]
    pub max: f64,
    /// Names of the curves it follows.
    pub curves: Vec<String>,
}

/// All fans of an NVIDIA graphics card, which follow the hottest of their own
/// curves.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardConfig {
    pub name: String,
    /// Which card, counted from 0 as nvidia-smi does.
    #[serde(default)]
    pub card: u32,
    /// Percent of full power at 0% and at 100% of the curves. At 0 the card runs
    /// the fans itself.
    #[serde(default)]
    pub min: f64,
    #[serde(default = "default_max")]
    pub max: f64,
    /// Names of the curves they follow.
    pub curves: Vec<String>,
}

/// How the fan speed follows the hottest curve, in percent of each fan's
/// RPM range. Same model as fan2go's `direct` control algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputConfig {
    /// Low-pass time constant in seconds; 0 follows the curves directly.
    pub smoothing: f64,
    /// Changes smaller than this many percent are not written.
    pub deadband: f64,
    /// Percent per second the fans may speed up; 0 means at once.
    pub ramp_up: f64,
    /// Percent per second the fans may slow down; 0 means at once.
    pub ramp_down: f64,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            smoothing: 0.0,
            deadband: 1.0,
            ramp_up: 0.0,
            ramp_down: 3.0,
        }
    }
}

/// One temperature source and the speed it asks for: 0% at `low` and below,
/// 100% at `high` and above, shaped by `((temp - low) / (high - low))^exponent`
/// between (linear when `exponent = 1.0`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurveConfig {
    pub name: String,
    /// `chip:label`, as `t2fanrd --list-sensors` prints them. The curve uses
    /// the hottest one.
    pub sensors: Vec<String>,
    pub low: f64,
    pub high: f64,
    /// Time constant in seconds of the moving average; 0 uses each reading.
    #[serde(default)]
    pub average: f64,
    /// Degrees a temperature must fall before the curve follows it down.
    #[serde(default)]
    pub hysteresis: f64,
    /// Curve shape exponent: 1.0 is linear; > 1.0 stays quiet near `low` and
    /// ramps sharply near `high`.
    #[serde(default = "default_exponent")]
    pub exponent: f64,
}

impl CurveConfig {
    pub fn check(&self) -> Result<()> {
        let name = &self.name;
        ensure!(!self.sensors.is_empty(), "curve {name} has no sensors");
        ensure!(
            TEMPS.contains(&self.low) && self.low < self.high && TEMPS.contains(&self.high),
            "curve {name}: need {} <= low < high <= {}",
            TEMPS.start(),
            TEMPS.end()
        );
        ensure!(
            [self.average, self.hysteresis]
                .iter()
                .all(|v| v.is_finite() && *v >= 0.0),
            "curve {name}: average and hysteresis must not be negative"
        );
        ensure!(
            self.exponent.is_finite() && self.exponent > 0.0,
            "curve {name}: exponent must be finite and above 0"
        );
        Ok(())
    }
}

fn default_interval() -> f64 {
    0.5
}

fn default_stale_after() -> f64 {
    5.0
}

fn default_exponent() -> f64 {
    1.0
}

fn default_lease() -> u32 {
    15
}

fn default_max() -> f64 {
    100.0
}

fn default_socket() -> PathBuf {
    PathBuf::from(socket::DEFAULT_PATH)
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text).map_err(|err| {
            let before = err.span().and_then(|at| text.get(..at.start));
            let line = before.unwrap_or_default().matches('\n').count() + 1;
            anyhow!("line {line}: {}", err.message())
        })?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            0.0 < self.interval && self.interval <= 60.0,
            "interval must be above 0 and at most 60 seconds"
        );
        ensure!(
            self.interval <= self.stale_after && self.stale_after <= 3600.0,
            "stale_after must be at least interval and at most an hour"
        );
        let o = self.output;
        ensure!(
            [o.smoothing, o.deadband, o.ramp_up, o.ramp_down]
                .iter()
                .all(|v| *v >= 0.0),
            "output values must not be negative"
        );
        ensure!(!self.curves.is_empty(), "add at least one [[curve]]");
        for (i, curve) in self.curves.iter().enumerate() {
            curve.check()?;
            ensure!(
                self.curves[..i].iter().all(|c| c.name != curve.name),
                "two curves are named {}",
                curve.name
            );
        }
        ensure!(
            self.fans.is_empty() || self.pwm.is_none(),
            "[[fan]] is for a Mac; a PC has [[pwm.fan]]"
        );
        let names: Vec<&str> = self.fan_ranges().map(|(name, ..)| name).collect();
        for (i, name) in names.iter().enumerate() {
            ensure!(!names[..i].contains(name), "two fans are named {name}");
        }
        if let Some(pwm) = &self.pwm {
            self.validate_pwm(pwm)?;
        }
        for (i, card) in self.cards.iter().enumerate() {
            ensure!(
                self.cards[..i].iter().all(|c| c.card != card.card),
                "fan {}: card {} is already used",
                card.name,
                card.card
            );
            self.validate_fan(&card.name, card.min, card.max, &card.curves)?;
        }
        Ok(())
    }

    /// The name, min and max of every fan in the file.
    fn fan_ranges(&self) -> impl Iterator<Item = (&str, f64, f64)> {
        let board = self.pwm.iter().flat_map(|pwm| &pwm.fans);
        self.fans
            .iter()
            .map(|f| (f.name.as_str(), f.min, f.max))
            .chain(board.map(|f| (f.name.as_str(), f.min, f.max)))
            .chain(self.cards.iter().map(|f| (f.name.as_str(), f.min, f.max)))
    }

    /// The min and max the file gives a fan, if it does.
    pub fn fan_range(&self, name: &str) -> Option<(f64, f64)> {
        self.fan_ranges()
            .find(|(found, ..)| *found == name)
            .map(|(_, min, max)| (min, max))
    }

    /// Changes the min and max of a fan. False when the file doesn't have it.
    pub fn set_fan_range(&mut self, name: &str, min: f64, max: f64) -> bool {
        let board = self.pwm.iter_mut().flat_map(|pwm| &mut pwm.fans);
        let found = self
            .fans
            .iter_mut()
            .map(|f| (&f.name, &mut f.min, &mut f.max))
            .chain(board.map(|f| (&f.name, &mut f.min, &mut f.max)))
            .chain(
                self.cards
                    .iter_mut()
                    .map(|f| (&f.name, &mut f.min, &mut f.max)),
            )
            .find(|(found, ..)| *found == name);
        let Some((_, old_min, old_max)) = found else {
            return false;
        };
        (*old_min, *old_max) = (min, max);
        true
    }

    /// A fan whose range is in percent, and which follows curves by name.
    fn validate_fan(&self, name: &str, min: f64, max: f64, curves: &[String]) -> Result<()> {
        ensure!(
            0.0 <= min && min < max && max <= 100.0,
            "fan {name}: need 0 <= min < max <= 100"
        );
        ensure!(!curves.is_empty(), "fan {name} follows no curve");
        for curve in curves {
            ensure!(
                self.curves.iter().any(|c| c.name == *curve),
                "fan {name}: no curve named {curve}"
            );
        }
        Ok(())
    }

    fn validate_pwm(&self, pwm: &PwmConfig) -> Result<()> {
        ensure!(!pwm.fans.is_empty(), "add at least one [[pwm.fan]]");
        // The range the nct6687 driver's watchdog takes.
        ensure!(
            (1..=300).contains(&pwm.lease),
            "pwm.lease must be 1 to 300 seconds"
        );
        ensure!(
            f64::from(pwm.lease) >= self.interval * 4.0,
            "pwm.lease must be at least 4 intervals"
        );
        for (i, f) in pwm.fans.iter().enumerate() {
            ensure!(f.channel >= 1, "fan {}: channels start at 1", f.name);
            ensure!(
                pwm.fans[..i].iter().all(|o| o.channel != f.channel),
                "fan {}: channel {} is already used",
                f.name,
                f.channel
            );
            self.validate_fan(&f.name, f.min, f.max, &f.curves)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn curve_exponent_defaults_to_linear() {
        let cfg = Config::parse(
            r#"
            [[curve]]
            name = "cpu"
            sensors = ["coretemp:Package id 0"]
            low = 70.0
            high = 95.0
            "#,
        )
        .unwrap();
        assert_eq!(cfg.curves[0].exponent, 1.0);
    }

    #[test]
    fn curve_exponent_accepts_positive_and_rejects_non_positive() {
        let cfg = Config::parse(
            r#"
            [[curve]]
            name = "heatsink"
            sensors = ["smc:Th2H"]
            low = 58.0
            high = 70.0
            exponent = 2.2
            "#,
        )
        .unwrap();
        assert_eq!(cfg.curves[0].exponent, 2.2);

        for bad in ["0.0", "-1.5", "nan", "inf"] {
            let err = Config::parse(&format!(
                r#"
                [[curve]]
                name = "heatsink"
                sensors = ["smc:Th2H"]
                low = 58.0
                high = 70.0
                exponent = {bad}
                "#
            ))
            .unwrap_err();
            assert!(
                err.to_string().contains("exponent"),
                "unexpected error: {err}"
            );
        }
    }

    fn parse_fan(fan: &str) -> anyhow::Result<Config> {
        Config::parse(&format!(
            r#"
            [[curve]]
            name = "cpu"
            sensors = ["k10temp:Tccd1"]
            low = 65.0
            high = 90.0

            [pwm]
            chip = "nct6687"

            [[pwm.fan]]
            {fan}
            "#
        ))
    }

    #[test]
    fn errors_name_the_line() {
        let err = Config::parse("interval = 0.5\ncolour = 'red'\n").unwrap_err();
        assert!(err.to_string().starts_with("line 2: "), "{err}");
    }

    #[test]
    fn pwm_fan_follows_named_curves() {
        let cfg = parse_fan("name = 'cpu'\nchannel = 1\nmin = 22\ncurves = ['cpu']").unwrap();
        let pwm = cfg.pwm.unwrap();
        assert_eq!(pwm.lease, 15);
        assert_eq!((pwm.fans[0].min, pwm.fans[0].max), (22.0, 100.0));
    }

    #[test]
    fn pwm_fan_rejects_unknown_curves_and_bad_ranges() {
        for (fan, want) in [
            ("channel = 1\ncurves = ['gpu']", "no curve named gpu"),
            ("channel = 1\ncurves = []", "follows no curve"),
            ("channel = 0\ncurves = ['cpu']", "start at 1"),
            (
                "channel = 1\nmin = 60\nmax = 40\ncurves = ['cpu']",
                "min < max",
            ),
        ] {
            let err = parse_fan(&format!("name = 'a'\n{fan}"))
                .unwrap_err()
                .to_string();
            assert!(err.contains(want), "expected {want:?}, got: {err}");
        }
    }

    #[test]
    fn a_card_has_all_its_fans_under_one_name() {
        let parse = |card: &str| {
            Config::parse(&format!(
                r#"
                [[curve]]
                name = "gpu"
                sensors = ["nvidia:gpu0"]
                low = 60
                high = 85

                [[gpu]]
                name = "gpu"
                {card}
                "#
            ))
        };
        let mut cfg = parse("curves = ['gpu']").unwrap();
        assert_eq!(cfg.cards[0].card, 0);
        assert_eq!(cfg.fan_range("gpu"), Some((0.0, 100.0)));
        assert!(cfg.set_fan_range("gpu", 30.0, 80.0));
        assert_eq!(cfg.fan_range("gpu"), Some((30.0, 80.0)));
        assert!(!cfg.set_fan_range("cpu", 30.0, 80.0));

        for (card, want) in [
            ("curves = ['cpu']", "no curve named cpu"),
            ("curves = ['gpu']\nmax = 120", "max <= 100"),
            (
                "curves = ['gpu']\n[[gpu]]\nname = 'gpu'\ncard = 1\ncurves = ['gpu']",
                "two fans are named gpu",
            ),
            (
                "curves = ['gpu']\n[[gpu]]\nname = 'other'\ncurves = ['gpu']",
                "card 0 is already used",
            ),
        ] {
            let err = parse(card).unwrap_err().to_string();
            assert!(err.contains(want), "expected {want:?}, got: {err}");
        }
    }
}
