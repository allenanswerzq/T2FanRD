//! The config file: read, watched for edits made by hand, and changed in place
//! when a change comes over the control socket. Only the numbers that changed
//! are written; everything else in it stays as it is, comments too.

use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{bail, ensure, Context, Result};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, TableLike, Value};

use crate::config::{Config, FanConfig};

/// Something in the config that can change over the control socket.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Part {
    Curve(String),
    Fan(String),
}

pub struct ConfigFile {
    path: PathBuf,
    seen: Option<Stamp>,
}

/// Tells one version of the file from the next.
#[derive(PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
}

impl ConfigFile {
    pub fn new(path: PathBuf) -> Self {
        Self { path, seen: None }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&mut self) -> Result<Config> {
        // Before reading, so a write that comes in between counts as a change.
        self.seen = self.stamp();
        let text = as_owner(&self.path, || Ok(fs::read_to_string(&self.path)?))
            .with_context(|| format!("cannot read {}", self.path.display()))?;
        Config::parse(&text).with_context(|| format!("{} is invalid", self.path.display()))
    }

    /// Whether it was written since it was last loaded. A missing file isn't a
    /// change: editors and git replace it in two steps.
    pub fn changed(&self) -> bool {
        let now = self.stamp();
        now.is_some() && now != self.seen
    }

    /// Writes what these parts are in the config.
    pub fn save(&self, parts: &BTreeSet<Part>, config: &Config) -> Result<()> {
        as_owner(&self.path, || {
            // The links on the way stay links.
            let file = fs::canonicalize(&self.path)?;
            let old = fs::read_to_string(&file)?;
            let new = edit(&old, parts, config)?;
            if new == old {
                return Ok(());
            }
            replace(&file, &new)
        })
        .with_context(|| format!("cannot save to {}", self.path.display()))
    }

    fn stamp(&self) -> Option<Stamp> {
        let found = fs::metadata(&self.path).ok()?;
        Some(Stamp {
            device: found.dev(),
            inode: found.ino(),
            size: found.size(),
            modified: (found.mtime(), found.mtime_nsec()),
        })
    }
}

/// Runs with the rights of the path's owner, so that root reads and writes no
/// more through a config file in someone's home than they could themselves.
fn as_owner<T>(path: &Path, run: impl FnOnce() -> Result<T>) -> Result<T> {
    /// Root again, also after a panic.
    struct Root;
    impl Drop for Root {
        fn drop(&mut self) {
            // SAFETY: neither call has preconditions.
            let back = unsafe { libc::seteuid(0) == 0 && libc::setegid(0) == 0 };
            assert!(back, "root can always become root again");
        }
    }

    // The owner of a link counts, since they choose where it leads.
    let owner = fs::symlink_metadata(path)?;
    // SAFETY: geteuid has no preconditions.
    if owner.uid() == 0 || unsafe { libc::geteuid() } != 0 {
        return run();
    }
    let _root = Root;
    // SAFETY: neither call has preconditions. They change every thread, and only
    // this one opens files.
    let became = unsafe { libc::setegid(owner.gid()) == 0 && libc::seteuid(owner.uid()) == 0 };
    ensure!(became, "cannot act as its owner");
    run()
}

/// Replaces the file in one step, so a power cut leaves the old or the new one.
fn replace(file: &Path, text: &str) -> Result<()> {
    let permissions = fs::metadata(file)?.permissions();
    // Root could write it all the same, like a file in the Nix store.
    if permissions.mode() & 0o200 == 0 {
        bail!("the file is read-only");
    }
    let name = file.file_name().context("not a file")?.to_string_lossy();
    let new = file.with_file_name(format!(".{name}.new"));
    fs::write(&new, text)?;
    fs::set_permissions(&new, permissions)?;
    fs::File::open(&new)?.sync_all()?;
    fs::rename(&new, file)?;
    Ok(())
}

/// The file's text with these parts as they are in the config.
fn edit(text: &str, parts: &BTreeSet<Part>, config: &Config) -> Result<String> {
    let old = Config::parse(text)?;
    let mut doc: DocumentMut = text.parse()?;
    for part in parts {
        match part {
            Part::Curve(name) => {
                let find =
                    |config: &Config| config.curves.iter().find(|c| c.name == *name).cloned();
                // One that was taken out of the file by hand stays out.
                if let (Some(old), Some(new)) = (find(&old), find(config)) {
                    let table = named(doc.get_mut("curve"), name)?;
                    put(table, "low", old.low, new.low);
                    put(table, "high", old.high, new.high);
                    put(table, "average", old.average, new.average);
                    put(table, "hysteresis", old.hysteresis, new.hysteresis);
                    put(table, "exponent", old.exponent, new.exponent);
                }
            }
            Part::Fan(name) => match (old.fan_range(name), config.fan_range(name)) {
                (Some(old), Some(new)) => {
                    let list = if config.cards.iter().any(|c| c.name == *name) {
                        doc.get_mut("gpu")
                    } else if config.pwm.is_some() {
                        doc["pwm"].get_mut("fan")
                    } else {
                        doc.get_mut("fan")
                    };
                    let table = named(list, name)?;
                    put(table, "min", old.0, new.0);
                    put(table, "max", old.1, new.1);
                }
                // Only a Mac's fan is in the file because of its range alone.
                (None, Some(_)) => {
                    if let Some(new) = config.fans.iter().find(|f| f.name == *name) {
                        add_fan(&mut doc, new)?;
                    }
                }
                (Some(_), None) => remove_fan(&mut doc, name),
                (None, None) => {}
            },
        }
    }
    let new = doc.to_string();
    Config::parse(&new).context("the change doesn't fit the file")?;
    Ok(new)
}

/// The table with this name in a list like `[[curve]]` or `curve = [{ … }]`.
fn named<'a>(list: Option<&'a mut Item>, name: &str) -> Result<&'a mut dyn TableLike> {
    let found = match list {
        Some(Item::ArrayOfTables(tables)) => tables
            .iter_mut()
            .map(|table| table as &mut dyn TableLike)
            .find(|table| is_named(*table, name)),
        Some(Item::Value(Value::Array(values))) => values
            .iter_mut()
            .filter_map(Value::as_inline_table_mut)
            .map(|table| table as &mut dyn TableLike)
            .find(|table| is_named(*table, name)),
        _ => None,
    };
    found.with_context(|| format!("no {name} in the file"))
}

fn is_named(table: &dyn TableLike, name: &str) -> bool {
    table.get("name").and_then(Item::as_str) == Some(name)
}

/// Writes a number that changed, and leaves the comment behind it.
fn put(table: &mut dyn TableLike, key: &str, old: f64, new: f64) {
    if old == new {
        return;
    }
    let mut value = Value::from(new);
    match table.get_mut(key).and_then(Item::as_value_mut) {
        Some(written) => {
            // A whole number stays one.
            if written.is_integer() && new.fract() == 0.0 {
                value = Value::from(new as i64);
            }
            *value.decor_mut() = written.decor().clone();
            *written = value;
        }
        None => {
            table.insert(key, Item::Value(value));
        }
    }
}

fn add_fan(doc: &mut DocumentMut, fan: &FanConfig) -> Result<()> {
    let mut table = Table::new();
    table.insert("name", toml_edit::value(&fan.name));
    table.insert("min", toml_edit::value(fan.min));
    table.insert("max", toml_edit::value(fan.max));
    table.decor_mut().set_prefix("\n");
    doc.entry("fan")
        .or_insert_with(|| Item::ArrayOfTables(ArrayOfTables::new()))
        .as_array_of_tables_mut()
        .context("fan must be a list of [[fan]] tables")?
        .push(table);
    Ok(())
}

fn remove_fan(doc: &mut DocumentMut, name: &str) {
    if let Some(fans) = doc.get_mut("fan").and_then(Item::as_array_of_tables_mut) {
        fans.retain(|table| !is_named(table, name));
        if fans.is_empty() {
            doc.remove("fan");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PC: &str = r#"# The PC's curves.
interval = 0.5

# The cores.
[[curve]]
name = "cpu"
sensors = ["k10temp:Tccd1"]
low = 80 # quiet up to here
high = 95.0

[[curve]]
name = "ssd"
sensors = ["nvme:Composite"]
low = 65.0
high = 78.0
exponent = 2.0

[pwm]
chip = "nct6687"

# The two case fans.
[[pwm.fan]]
name = "case"
channel = 4
min = 25.0 # 860 RPM
curves = ["cpu", "ssd"]

[[gpu]]
name = "gpu" # both fans
curves = ["cpu"]
"#;

    const MAC: &str = r#"[[curve]]
name = "cpu"
sensors = ["coretemp:Package id 0"]
low = 85.0
high = 97.0

[socket]
group = "wheel"
"#;

    fn curve(name: &str) -> Part {
        Part::Curve(name.to_owned())
    }

    fn fan(name: &str) -> Part {
        Part::Fan(name.to_owned())
    }

    #[test]
    fn edit_changes_only_the_numbers_that_changed() {
        let mut config = Config::parse(PC).unwrap();
        assert_eq!(edit(PC, &[curve("cpu")].into(), &config).unwrap(), PC);

        config.curves[0].low = 78.0;
        config.curves[0].exponent = 1.8;
        config.curves[1].exponent = 2.5;
        assert!(config.set_fan_range("case", 30.0, 100.0));
        assert!(config.set_fan_range("gpu", 0.0, 80.0));
        let parts = [curve("cpu"), curve("ssd"), fan("case"), fan("gpu")].into();
        let wanted = PC
            .replace("low = 80 #", "low = 78 #")
            .replace("high = 95.0\n", "high = 95.0\nexponent = 1.8\n")
            .replace("exponent = 2.0", "exponent = 2.5")
            .replace("min = 25.0 #", "min = 30.0 #")
            .replace("curves = [\"cpu\"]\n", "curves = [\"cpu\"]\nmax = 80.0\n");
        let edited = edit(PC, &parts, &config).unwrap();
        assert_eq!(edited, wanted);
        assert_eq!(Config::parse(&edited).unwrap(), config);

        // What didn't change over the socket keeps an edit made by hand.
        let by_hand = PC.replace("high = 78.0", "high = 80.0");
        let edited = edit(&by_hand, &[curve("cpu")].into(), &config).unwrap();
        assert!(edited.contains("low = 78 #") && edited.contains("high = 80.0"));
        assert!(edited.contains("exponent = 2.0"));
    }

    #[test]
    fn edit_adds_and_removes_the_range_of_a_mac_fan() {
        let mut config = Config::parse(MAC).unwrap();
        config.fans.push(FanConfig {
            name: "fan1".to_owned(),
            min: 1600.0,
            max: 5000.0,
        });
        let added = edit(MAC, &[fan("fan1")].into(), &config).unwrap();
        let wanted = format!("{MAC}\n[[fan]]\nname = \"fan1\"\nmin = 1600.0\nmax = 5000.0\n");
        assert_eq!(added, wanted);
        assert_eq!(Config::parse(&added).unwrap(), config);

        config.fans.clear();
        assert_eq!(edit(&added, &[fan("fan1")].into(), &config).unwrap(), MAC);
    }

    #[test]
    fn save_keeps_links_and_refuses_a_read_only_file() {
        let dir = std::env::temp_dir().join(format!("t2fanrd-file-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (real, link) = (dir.join("real.toml"), dir.join("config.toml"));
        fs::write(&real, PC).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let mut file = ConfigFile::new(link.clone());
        assert!(file.changed());
        let mut config = file.load().unwrap();
        assert!(!file.changed());
        config.curves[1].low = 60.0;
        file.save(&[curve("ssd")].into(), &config).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(file.changed());
        assert_eq!(file.load().unwrap(), config);

        fs::set_permissions(&real, fs::Permissions::from_mode(0o444)).unwrap();
        config.curves[1].low = 55.0;
        let err = file.save(&[curve("ssd")].into(), &config).unwrap_err();
        assert!(format!("{err:#}").contains("read-only"), "{err:#}");
        fs::remove_dir_all(&dir).unwrap();
    }
}
