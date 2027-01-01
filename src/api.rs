//! The messages on the control socket: one JSON object per line each way.

use serde::{Deserialize, Serialize};

/// What a client asks for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// The speeds of a fan at 0% and at 100% of its curves, in its own unit.
    Fan {
        name: String,
        min: f64,
        max: f64,
    },
    /// The numbers of a curve, as in the config file. One that is left out
    /// stays as it is.
    Curve {
        name: String,
        low: Option<f64>,
        high: Option<f64>,
        average: Option<f64>,
        hysteresis: Option<f64>,
        exponent: Option<f64>,
    },
    /// Back to what the config file said before any change over the socket:
    /// when the daemon started, or after the last edit made by hand.
    ResetFan(String),
    ResetCurve(String),
    /// Every fan at 100% of its range until it is turned off again or the
    /// daemon stops.
    FullSpeed(bool),
}

/// What the daemon sends: its state on its own, and one answer per command.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Message {
    State(State),
    Done(bool),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub version: String,
    /// The config file, where changes are saved.
    pub config: String,
    pub full_speed: bool,
    /// Something the user should know, like changes that cannot be saved.
    pub notice: Option<String>,
    pub fans: Vec<FanState>,
    pub curves: Vec<CurveState>,
    /// What keeps the processor busy. None in the first second a client is there.
    pub cpu: Option<CpuState>,
}

/// The unit of a fan's range: percent of full power on a PC, RPM on a Mac.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    Percent,
    Rpm,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FanState {
    pub name: String,
    pub unit: Unit,
    /// What the fan reports.
    pub rpm: Option<u32>,
    /// Where it is between min and max, in percent.
    pub percent: f64,
    pub min: f64,
    pub max: f64,
    /// What a reset brings back.
    pub default_min: f64,
    pub default_max: f64,
    pub limit_min: f64,
    pub limit_max: f64,
    /// The lowest speed of a graphics card's fans when they are set at all. At
    /// 0 the card runs them itself.
    pub lowest: Option<f64>,
    /// The curves it follows, and the one that sets its speed now, if any
    /// asks for more than min.
    pub follows: Vec<String>,
    pub led_by: Option<String>,
    /// It should turn and doesn't.
    pub stuck: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CurveState {
    pub name: String,
    pub sensors: Vec<SensorState>,
    /// The temperature the curve works with: averaged, and held while it
    /// falls. None before the first reading.
    pub temp: Option<f64>,
    /// The speed it asks for.
    pub percent: f64,
    /// Its numbers, as in the config file.
    pub now: CurveNumbers,
    /// What a reset brings back.
    pub default: CurveNumbers,
    /// Why its temperature cannot be read.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CurveNumbers {
    pub low: f64,
    pub high: f64,
    pub average: f64,
    pub hysteresis: f64,
    pub exponent: f64,
}

/// How busy the processor is, in percent of all its cores together, and the
/// programs that use the most of it, over the last few seconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CpuState {
    pub percent: f64,
    pub programs: Vec<ProgramState>,
}

/// The processes of one program together.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgramState {
    pub name: String,
    pub processes: usize,
    pub percent: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SensorState {
    pub name: String,
    pub temp: Option<f64>,
}
