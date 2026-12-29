//! Temperature sensors, found by chip and label so that the hwmonN numbers,
//! which change between boots, don't matter. The T2's SMC sensors are exposed
//! as `macsmc_hwmon` on Linux 7.3+ and on the `APP0001` ACPI device under the
//! legacy `applesmc` driver; the chip name `smc` matches whichever is present.
//! NVIDIA's graphics cards have no hwmon chip and are found as `nvidia:gpu0`.

use std::{
    fs::File,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
};

use anyhow::{anyhow, bail, Context, Result};

use crate::nvidia::{self, Card};

const ACPI_DEVICES: &str = "/sys/bus/acpi/devices";
const HWMON_CLASS: &str = "/sys/class/hwmon";
const MACSMC_HWMON: &str = "macsmc_hwmon";
const SMC_CHIP: &str = "smc";

pub struct Sensor {
    pub name: String,
    source: Source,
}

enum Source {
    File(File),
    Card(Card),
}

impl Sensor {
    /// Opens `chip:label`, where label is the sensor's label, its file name
    /// (`temp1`), or a 4-character SMC key (`Th1H`) inside a `macsmc_hwmon`
    /// label like `Right Fin Stack Temperature (Th1H)`. A graphics card may
    /// show up later, so opening it always works.
    pub fn open(spec: &str) -> Result<Self> {
        Self::open_in(spec, Path::new(ACPI_DEVICES), Path::new(HWMON_CLASS))
    }

    fn open_in(spec: &str, acpi_devices: &Path, hwmon_root: &Path) -> Result<Self> {
        let Some((chip, label)) = spec.split_once(':') else {
            bail!("sensor {spec}: expected chip:label");
        };
        if chip == nvidia::CHIP {
            let card = Card::named(label);
            let card = card.with_context(|| format!("sensor {spec}: expected {chip}:gpu0"))?;
            return Ok(Self {
                name: spec.to_owned(),
                source: Source::Card(card),
            });
        }
        let dir = resolve_chip(chip, acpi_devices, hwmon_root)?
            .with_context(|| format!("sensor {spec}: no chip {chip}"))?;
        let input = find_temp(&dir, label)
            .with_context(|| format!("sensor {spec}: chip {chip} has no {label}"))?;
        let file =
            File::open(&input).with_context(|| format!("cannot open {}", input.display()))?;
        read_file(&file).with_context(|| format!("cannot read {}", input.display()))?;
        Ok(Self {
            name: spec.to_owned(),
            source: Source::File(file),
        })
    }

    /// The temperature in degrees Celsius.
    pub fn read(&mut self) -> Result<f64> {
        match &mut self.source {
            Source::File(file) => read_file(file),
            Source::Card(card) => card.temp(),
        }
    }
}

fn read_file(file: &File) -> Result<f64> {
    let mut buf = [0u8; 16];
    let n = file.read_at(&mut buf, 0)?;
    std::str::from_utf8(&buf[..n])
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .map(|milli| milli as f64 / 1000.0)
        .ok_or_else(|| anyhow!("not a temperature"))
}

/// Every sensor a curve can use, as `chip:label`, and its temperature.
pub fn list() -> Result<Vec<(String, Option<f64>)>> {
    let mut found = list_in(Path::new(ACPI_DEVICES), Path::new(HWMON_CLASS))?;
    found.extend(nvidia::temps());
    Ok(found)
}

fn list_in(acpi_devices: &Path, hwmon_root: &Path) -> Result<Vec<(String, Option<f64>)>> {
    let mut found = Vec::new();
    for (chip, dir) in chips(acpi_devices, hwmon_root)? {
        for (label, _, input) in temps(&dir) {
            let temp = std::fs::read_to_string(input)
                .ok()
                .and_then(|t| t.trim().parse::<f64>().ok())
                .map(|milli| milli / 1000.0);
            found.push((format!("{chip}:{label}"), temp));
        }
    }
    Ok(found)
}

/// The T2's SMC directory, which has the fans and the SMC sensors.
pub fn smc_dir() -> Result<PathBuf> {
    find_smc_dir(Path::new(ACPI_DEVICES), Path::new(HWMON_CLASS))
}

/// The directory of the hwmon chip with this name.
pub fn chip_dir(chip: &str) -> Result<PathBuf> {
    hwmon_chips(Path::new(HWMON_CLASS))?
        .into_iter()
        .find(|(name, _)| name == chip)
        .map(|(_, dir)| dir)
        .with_context(|| format!("no hwmon chip {chip}; is its driver loaded?"))
}

fn find_smc_dir(acpi_devices: &Path, hwmon_root: &Path) -> Result<PathBuf> {
    let macsmc = hwmon_chips(hwmon_root).ok().and_then(|found| {
        found
            .into_iter()
            .find(|(name, dir)| name == MACSMC_HWMON && dir.join("fan1_input").exists())
            .map(|(_, dir)| dir)
    });
    macsmc
        .or_else(|| legacy_smc_dir(acpi_devices))
        .context("no T2 SMC (macsmc_hwmon or APP0001) with fans found")
}

fn legacy_smc_dir(acpi_devices: &Path) -> Option<PathBuf> {
    std::fs::read_dir(acpi_devices)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("APP0001"))
                && p.join("fan1_input").exists()
        })
}

fn resolve_chip(chip: &str, acpi_devices: &Path, hwmon_root: &Path) -> Result<Option<PathBuf>> {
    if chip == SMC_CHIP {
        if let Some(dir) = legacy_smc_dir(acpi_devices) {
            return Ok(Some(dir));
        }
        return Ok(hwmon_chips(hwmon_root)?
            .into_iter()
            .find(|(name, _)| name == MACSMC_HWMON)
            .map(|(_, dir)| dir));
    }
    Ok(hwmon_chips(hwmon_root)?
        .into_iter()
        .find(|(name, _)| name == chip)
        .map(|(_, dir)| dir))
}

/// Chip names and their directories: the legacy SMC if present, then every
/// named hwmon chip.
fn chips(acpi_devices: &Path, hwmon_root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut found = Vec::new();
    if let Some(dir) = legacy_smc_dir(acpi_devices) {
        found.push((SMC_CHIP.to_owned(), dir));
    }
    found.extend(hwmon_chips(hwmon_root)?);
    Ok(found)
}

fn hwmon_chips(hwmon_root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(hwmon_root)
        .with_context(|| format!("cannot list {}", hwmon_root.display()))?
    {
        let dir = entry?.path();
        if let Ok(name) = std::fs::read_to_string(dir.join("name")) {
            found.push((name.trim().to_owned(), dir));
        }
    }
    found.sort_by(|(_, a), (_, b)| a.cmp(b));
    Ok(found)
}

fn find_temp(dir: &Path, wanted: &str) -> Option<PathBuf> {
    let mut entries = temps(dir);
    let idx = entries
        .iter()
        .position(|(label, stem, _)| label == wanted || stem == wanted)
        .or_else(|| {
            entries
                .iter()
                .position(|(label, _, _)| smc_key(label) == Some(wanted))
        })?;
    Some(entries.swap_remove(idx).2)
}

/// Extracts the 4-character SMC key from a `macsmc_hwmon` label such as
/// `Right Fin Stack Temperature (Th1H)`.
fn smc_key(label: &str) -> Option<&str> {
    let (_, key) = label.strip_suffix(')')?.rsplit_once(" (")?;
    (key.len() == 4 && key.is_ascii()).then_some(key)
}

/// The temperature inputs of a chip: label (or file name), file name, path.
fn temps(dir: &Path) -> Vec<(String, String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut temps: Vec<_> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let file = e.file_name().into_string().ok()?;
            let stem = file.strip_suffix("_input")?;
            stem.starts_with("temp").then_some(())?;
            let label = std::fs::read_to_string(dir.join(format!("{stem}_label")))
                .map_or_else(|_| stem.to_owned(), |l| l.trim().to_owned());
            Some((label, stem.to_owned(), e.path()))
        })
        .collect();
    temps.sort_by_key(|(_, stem, _)| stem[4..].parse::<u32>().unwrap_or(u32::MAX));
    temps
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
            let path = std::env::temp_dir()
                .join(format!("t2fanrd-sensor-{tag}-{}-{id}", std::process::id()));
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

    #[test]
    fn extracts_smc_key_from_macsmc_hwmon_labels() {
        assert_eq!(smc_key("Right Fin Stack Temperature (Th1H)"), Some("Th1H"));
        assert_eq!(
            smc_key("Drive 0 OOBv3 Absolute Raw Temperature A (TH0a)"),
            Some("TH0a")
        );
        assert_eq!(smc_key("Package id 0"), None);
        assert_eq!(smc_key("Too Long (ABCDE)"), None);
    }

    #[test]
    fn resolves_macsmc_hwmon_sensors_by_smc_key_and_full_label() {
        let root = TempDir::new("macsmc");
        let acpi = root.path().join("acpi");
        let hwmon = root.path().join("hwmon");
        let smc = hwmon.join("hwmon3");
        fs::create_dir_all(&acpi).expect("create acpi");
        fs::create_dir_all(&smc).expect("create hwmon3");
        fs::write(smc.join("name"), "macsmc_hwmon\n").expect("write name");
        fs::write(smc.join("fan1_input"), "2000\n").expect("write fan1_input");
        fs::write(
            smc.join("temp27_label"),
            "Right Fin Stack Temperature (Th1H)\n",
        )
        .expect("write label");
        fs::write(smc.join("temp27_input"), "48100\n").expect("write input");

        assert_eq!(find_smc_dir(&acpi, &hwmon).expect("find smc"), smc);

        let mut by_smc = Sensor::open_in("smc:Th1H", &acpi, &hwmon).expect("open smc:Th1H");
        assert!((by_smc.read().expect("read") - 48.1).abs() < 1e-9);

        let mut by_full = Sensor::open_in(
            "macsmc_hwmon:Right Fin Stack Temperature (Th1H)",
            &acpi,
            &hwmon,
        )
        .expect("open full label");
        assert!((by_full.read().expect("read") - 48.1).abs() < 1e-9);

        let mut by_stem = Sensor::open_in("macsmc_hwmon:temp27", &acpi, &hwmon).expect("open stem");
        assert!((by_stem.read().expect("read") - 48.1).abs() < 1e-9);

        let listed = list_in(&acpi, &hwmon).expect("list sensors");
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].0,
            "macsmc_hwmon:Right Fin Stack Temperature (Th1H)"
        );
    }

    #[test]
    fn resolves_legacy_applesmc_sensors() {
        let root = TempDir::new("applesmc");
        let acpi = root.path().join("acpi");
        let hwmon = root.path().join("hwmon");
        let smc = acpi.join("APP0001:00");
        fs::create_dir_all(&smc).expect("create APP0001");
        fs::create_dir_all(&hwmon).expect("create hwmon");
        fs::write(smc.join("fan1_input"), "2000\n").expect("write fan1_input");
        fs::write(smc.join("temp1_label"), "Th1H\n").expect("write label");
        fs::write(smc.join("temp1_input"), "51500\n").expect("write input");

        assert_eq!(find_smc_dir(&acpi, &hwmon).expect("find smc"), smc);
        let mut sensor = Sensor::open_in("smc:Th1H", &acpi, &hwmon).expect("open smc:Th1H");
        assert!((sensor.read().expect("read") - 51.5).abs() < 1e-9);
    }

    #[test]
    fn a_graphics_card_can_be_named_before_it_is_there() {
        let none = Path::new("/none");
        assert!(Sensor::open_in("nvidia:gpu0", none, none).is_ok());
        for wrong in ["nvidia:gpu", "nvidia:temp1", "nvidia:gpu-1"] {
            assert!(Sensor::open_in(wrong, none, none).is_err(), "{wrong}");
        }
    }
}
