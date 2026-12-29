//! NVIDIA graphics cards: their temperature and their fans, through the library
//! that comes with the driver (NVML). The driver may load after the daemon
//! starts, or not at all, so a card that cannot be reached is an error for the
//! moment and is tried again. Meanwhile it runs its fans itself.

use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};

use anyhow::{anyhow, Result};
use nvml_wrapper::{
    enum_wrappers::device::TemperatureSensor, enums::device::FanControlPolicy, Device, Nvml,
};

/// The chip its sensors are listed under.
pub const CHIP: &str = "nvidia";
const TRY_EVERY: Duration = Duration::from_secs(10);
/// The lowest speed NVIDIA's cards usually take, until this one says so itself.
const USUAL_LOWEST: u32 = 30;

/// A card, opened when it is first used.
pub struct Card {
    /// Counted from 0, as nvidia-smi does.
    index: u32,
    device: Option<Device<'static>>,
    tried: Option<Instant>,
    error: String,
}

impl Card {
    pub fn new(index: u32) -> Self {
        Self {
            index,
            device: None,
            tried: None,
            error: String::new(),
        }
    }

    /// The card a sensor label like gpu0 names.
    pub fn named(label: &str) -> Option<Self> {
        let index = label.strip_prefix("gpu")?.parse().ok()?;
        Some(Self::new(index))
    }

    /// The temperature in degrees Celsius.
    pub fn temp(&mut self) -> Result<f64> {
        Ok(self.device()?.temperature(TemperatureSensor::Gpu)?.into())
    }

    fn device(&mut self) -> Result<&mut Device<'static>> {
        let due = self.tried.is_none_or(|at| at.elapsed() >= TRY_EVERY);
        if self.device.is_none() && due {
            self.tried = Some(Instant::now());
            match library().and_then(|nvml| Ok(nvml.device_by_index(self.index)?)) {
                Ok(device) => self.device = Some(device),
                // Its text already has its cause.
                Err(err) => self.error = err.to_string(),
            }
        }
        self.device
            .as_mut()
            .ok_or_else(|| anyhow!("{}", self.error))
    }
}

/// Every card's sensor, as a curve names it, and its temperature.
pub fn temps() -> Vec<(String, Option<f64>)> {
    let count = library().and_then(|nvml| Ok(nvml.device_count()?));
    (0..count.unwrap_or(0))
        .map(|index| (format!("{CHIP}:gpu{index}"), Card::new(index).temp().ok()))
        .collect()
}

/// The driver's library, which stays loaded.
fn library() -> Result<&'static Nvml> {
    static LIBRARY: OnceLock<Nvml> = OnceLock::new();
    if let Some(nvml) = LIBRARY.get() {
        return Ok(nvml);
    }
    let nvml = Nvml::init()?;
    Ok(LIBRARY.get_or_init(|| nvml))
}

/// The fans of a card, which all get the same speed, in percent of full power.
pub struct CardFans {
    card: Card,
    known: Option<Known>,
    /// They have a speed from here, instead of the card's own.
    held: bool,
}

/// What a card says about its fans.
#[derive(Clone, Copy)]
struct Known {
    count: u32,
    lowest: u32,
    highest: u32,
}

impl CardFans {
    pub fn new(index: u32) -> Self {
        Self {
            card: Card::new(index),
            known: None,
            held: false,
        }
    }

    pub fn is_same(&self, other: &Self) -> bool {
        self.card.index == other.card.index
    }

    /// The lowest speed the fans can be set to.
    pub fn lowest(&self) -> u32 {
        self.known.map_or(USUAL_LOWEST, |known| known.lowest)
    }

    /// The speed the slowest fan reports.
    pub fn rpm(&self) -> Option<u32> {
        let device = self.card.device.as_ref()?;
        (0..self.known?.count)
            .filter_map(|fan| device.fan_speed_rpm(fan).ok())
            .min()
    }

    pub fn reach(&mut self) -> Result<()> {
        self.open().map(|_| ())
    }

    /// Sets a speed. 0 gives the fans back to the card, which stops them while
    /// it is cool; nobody else can.
    pub fn set(&mut self, percent: u32) -> Result<()> {
        if percent == 0 {
            return self.release();
        }
        // Before the first fan, so that they all go back if the next one fails.
        self.held = true;
        let (device, known) = self.open()?;
        let percent = percent.clamp(known.lowest, known.highest);
        for fan in 0..known.count {
            device.set_fan_speed(fan, percent)?;
        }
        Ok(())
    }

    /// Whether the fans still have the speed from here. A card that can't tell
    /// counts as holding it.
    pub fn is_held(&mut self) -> Result<bool> {
        let (device, known) = self.open()?;
        Ok((0..known.count).all(|fan| {
            device
                .fan_control_policy(fan)
                .map_or(true, |policy| policy == FanControlPolicy::Manual)
        }))
    }

    /// Gives the fans back to the card if they have a speed from here.
    pub fn stop(&mut self) -> Result<()> {
        if self.held {
            self.release()?;
        }
        Ok(())
    }

    fn release(&mut self) -> Result<()> {
        let (device, known) = self.open()?;
        let mut result = Ok(());
        for fan in 0..known.count {
            result = result.and(device.set_default_fan_speed(fan));
        }
        result?;
        self.held = false;
        Ok(())
    }

    fn open(&mut self) -> Result<(&mut Device<'static>, Known)> {
        let device = self.card.device()?;
        let known = match self.known {
            Some(known) => known,
            None => {
                let (lowest, highest) = device.min_max_fan_speed()?;
                *self.known.insert(Known {
                    count: device.num_fans()?,
                    lowest,
                    highest,
                })
            }
        };
        Ok((device, known))
    }
}
