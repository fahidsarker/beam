//! Where ipclip keeps its files, and the settings in `config.toml`.

use std::fmt;
use std::fs::{self, DirBuilder};
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use toml_edit::{Array, DocumentMut, Item, Value};

use crate::{net, util};

/// The folder that holds everything ipclip stores.
#[derive(Clone, Debug)]
pub struct Home {
    dir: PathBuf,
    /// Set when the folder is not the usual one, so two copies can run on one Mac.
    custom: bool,
}

impl Home {
    /// Uses `dir`, or `~/.config/ipclip`, and creates it readable only by its owner.
    pub fn open(dir: Option<PathBuf>) -> Result<Self> {
        let user = std::env::home_dir().context("can't find your home folder")?;
        let usual = user.join(".config/ipclip");
        let dir = std::path::absolute(dir.unwrap_or_else(|| usual.clone()))?;
        if !dir.exists() {
            if let Some(parent) = dir.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("can't create {}", parent.display()))?;
            }
            DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&dir)
                .with_context(|| format!("can't create {}", dir.display()))?;
        }
        let custom = dir != usual;
        Ok(Self { dir, custom })
    }

    pub fn dir(&self) -> &PathBuf {
        &self.dir
    }

    pub fn is_custom(&self) -> bool {
        self.custom
    }

    pub fn config(&self) -> PathBuf {
        self.dir.join("config.toml")
    }

    pub fn database(&self) -> PathBuf {
        self.dir.join("ipclip.db")
    }

    pub fn device_key(&self) -> PathBuf {
        self.dir.join("device.key")
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.join("ipclip.sock")
    }

    /// Holds the content of larger items.
    pub fn cache(&self) -> PathBuf {
        self.dir.join("cache")
    }

    pub fn log(&self) -> PathBuf {
        self.dir.join("ipclip.log")
    }
}

/// A number of bytes, written like `100MB`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Size(pub u64);

const UNITS: [(&str, u64); 4] = [
    ("GB", 1_000_000_000),
    ("MB", 1_000_000),
    ("KB", 1_000),
    ("B", 1),
];

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (unit, bytes) = UNITS
            .into_iter()
            .find(|(_, bytes)| self.0 >= *bytes && self.0.is_multiple_of(*bytes))
            .unwrap_or(("B", 1));
        write!(f, "{}{unit}", self.0 / bytes)
    }
}

impl FromStr for Size {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let upper = text.trim().to_ascii_uppercase();
        UNITS
            .into_iter()
            .find_map(|(unit, bytes)| {
                let number: u64 = upper.strip_suffix(unit)?.trim().parse().ok()?;
                number.checked_mul(bytes).map(Size)
            })
            .ok_or_else(|| anyhow!("\"{text}\" is not a size. Write it like 100MB or 1GB"))
    }
}

impl TryFrom<String> for Size {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Self> {
        text.parse()
    }
}

impl From<Size> for String {
    fn from(size: Size) -> Self {
        size.to_string()
    }
}

/// Which items are kept for a peer that can't be reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheMode {
    All,
    Latest,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub name: String,
    pub port: u16,
    pub listen: IpAddr,
    pub addresses: Vec<String>,
    pub encryption: bool,
    pub max_item_size: Size,
    pub cache_size: Size,
    pub cache_mode: CacheMode,
    pub max_concurrent_peers: usize,
    pub retry_delays_seconds: Vec<u64>,
    pub denied_retry_minutes: u64,
    pub min_free_space: Size,
    pub min_battery_percent: u8,
    pub poll_interval_ms: u64,
    pub replay_interval_ms: u64,
    pub replay_pause_seconds: u64,
    pub history_days: u32,
    pub unsent_days: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            name: suggested_name(),
            port: net::DEFAULT_PORT,
            listen: Ipv4Addr::UNSPECIFIED.into(),
            addresses: Vec::new(),
            encryption: true,
            max_item_size: Size(100_000_000),
            cache_size: Size(250_000_000),
            cache_mode: CacheMode::All,
            max_concurrent_peers: 5,
            retry_delays_seconds: vec![2, 5, 15, 30, 60],
            denied_retry_minutes: 60,
            min_free_space: Size(1_000_000_000),
            min_battery_percent: 20,
            poll_interval_ms: 400,
            replay_interval_ms: 1000,
            replay_pause_seconds: 10,
            history_days: 30,
            unsent_days: 7,
        }
    }
}

impl Config {
    /// Reads the settings, writing a commented file with the defaults on first use.
    pub fn load(home: &Home) -> Result<Self> {
        if !home.config().exists() {
            util::write_private(&home.config(), template(&Self::default()).as_bytes())?;
        }
        Self::parse(&read(home)?).with_context(|| {
            format!(
                "there's a problem in {}. Fix it there and try again",
                home.config().display()
            )
        })
    }

    fn parse(text: &str) -> Result<Self> {
        let config: Self = toml_edit::de::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        check_name(&self.name)?;
        ensure!(self.port != 0, "port must be between 1 and 65535");
        for address in &self.addresses {
            net::normalize(address, self.port)?;
        }
        ensure!(self.max_item_size.0 > 0, "max_item_size can't be 0");
        ensure!(
            self.max_item_size.0 <= self.cache_size.0 / 2,
            "max_item_size ({}) can't be more than half of cache_size ({}), because the cache has \
             to hold the item on the clipboard and the next one. Raise cache_size first, or choose \
             a smaller limit",
            self.max_item_size,
            self.cache_size
        );
        ensure!(
            (1..=100).contains(&self.max_concurrent_peers),
            "max_concurrent_peers must be between 1 and 100"
        );
        ensure!(
            (100..=10_000).contains(&self.poll_interval_ms),
            "poll_interval_ms must be between 100 and 10000"
        );
        let delays = &self.retry_delays_seconds;
        ensure!(
            delays.len() <= 20 && delays.iter().all(|delay| (1..=86_400).contains(delay)),
            "retry_delays_seconds can hold up to 20 numbers between 1 and 86400"
        );
        ensure!(
            (1..=1440).contains(&self.denied_retry_minutes),
            "denied_retry_minutes must be between 1 and 1440"
        );
        ensure!(
            self.min_battery_percent <= 100,
            "min_battery_percent must be between 0 and 100"
        );
        ensure!(
            self.replay_interval_ms <= 60_000,
            "replay_interval_ms can't be more than 60000"
        );
        ensure!(
            self.replay_pause_seconds <= 3600,
            "replay_pause_seconds can't be more than 3600"
        );
        ensure!(
            (1..=3650).contains(&self.history_days) && (1..=3650).contains(&self.unsent_days),
            "history_days and unsent_days must be between 1 and 3650"
        );
        Ok(())
    }

    /// Every setting with its current value, in file order.
    pub fn entries(&self) -> Result<Vec<(String, String)>> {
        let document = toml_edit::ser::to_document(self)?;
        Ok(document
            .iter()
            .map(|(key, item)| (key.to_owned(), show(item)))
            .collect())
    }

    /// Changes one setting in the file, keeping the user's comments and layout.
    pub fn set(home: &Home, key: &str, value: &str) -> Result<()> {
        let current = toml_edit::ser::to_document(&Self::load(home)?)?;
        let Some(old) = current.get(key).and_then(Item::as_value) else {
            let known: Vec<_> = current.iter().map(|(key, _)| key).collect();
            bail!(
                "there's no setting called \"{key}\". Settings: {}",
                known.join(", ")
            );
        };
        let mut new = match old {
            Value::Boolean(_) => match value {
                "true" | "on" | "yes" => true.into(),
                "false" | "off" | "no" => false.into(),
                _ => bail!("{key} must be on or off"),
            },
            Value::Integer(_) => value
                .parse::<i64>()
                .map_err(|_| anyhow!("{key} must be a whole number"))?
                .into(),
            Value::Array(_) => value
                .split([',', ' '])
                .filter(|part| !part.is_empty())
                .map(|part| match part.parse::<i64>() {
                    Ok(number) => number.into(),
                    Err(_) => Value::from(part),
                })
                .collect::<Array>()
                .into(),
            _ => Value::from(value),
        };
        let mut document: DocumentMut = read(home)?.parse()?;
        if let Some(existing) = document.get(key).and_then(Item::as_value) {
            *new.decor_mut() = existing.decor().clone();
        }
        document[key] = Item::Value(new);
        let text = document.to_string();
        Self::parse(&text).with_context(|| format!("{key} was not changed"))?;
        util::write_private(&home.config(), text.as_bytes())
    }
}

fn read(home: &Home) -> Result<String> {
    fs::read_to_string(home.config())
        .with_context(|| format!("can't read {}", home.config().display()))
}

fn show(item: &Item) -> String {
    match item.as_value() {
        Some(Value::String(text)) => text.value().clone(),
        Some(Value::Array(list)) => {
            let parts: Vec<_> = list
                .iter()
                .map(|part| match part.as_str() {
                    Some(text) => text.to_owned(),
                    None => part.to_string().trim().to_owned(),
                })
                .collect();
            parts.join(", ")
        }
        _ => item.to_string().trim().to_owned(),
    }
}

/// Names are used in commands, so they stay easy to type.
pub fn check_name(name: &str) -> Result<()> {
    let valid = (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    ensure!(
        valid,
        "\"{name}\" can't be used as a name. Use up to 32 lowercase letters, digits and dashes, \
         like work-mac"
    );
    Ok(())
}

fn suggested_name() -> String {
    let host = hostname::get().unwrap_or_default();
    let host = host.to_string_lossy().to_lowercase();
    let host = host.split('.').next().unwrap_or_default();
    let words: Vec<_> = host
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let mut name = words.join("-");
    name.truncate(32);
    let name = name.trim_end_matches('-');
    if name.is_empty() { "my-mac" } else { name }.to_owned()
}

fn template(config: &Config) -> String {
    format!(
        r#"# ipclip settings. Change them here or with `ipclip config set <name> <value>`,
# then run `ipclip restart`.

# This device's name, suggested to other devices when pairing.
name = "{name}"

# Port to listen on, and the network address to listen on (0.0.0.0 means all).
port = {port}
listen = "{listen}"

# Addresses other devices should use to reach this one, in order.
# Leave empty to detect them: local network first, then Tailscale.
addresses = []

# Ask other devices to encrypt what they send here.
encryption = {encryption}

# The largest item to send or receive, and the most space the cache may use. The cache must be at
# least twice as large as the largest item.
max_item_size = "{max_item_size}"
cache_size = "{cache_size}"

# What to keep for a device that can't be reached: "all" items, or only the "latest".
cache_mode = "{cache_mode}"

# How many devices to send to at the same time.
max_concurrent_peers = {max_concurrent_peers}

# When to try again after failing to reach a device. After the last one, ipclip waits until the
# device is back or something new is copied.
retry_delays_seconds = {retry_delays_seconds:?}

# When to try again after a device declined an item, if it doesn't say sooner that it is ready.
denied_retry_minutes = {denied_retry_minutes}

# Decline items that would leave less free space than this, or while the battery is below this
# level and not charging.
min_free_space = "{min_free_space}"
min_battery_percent = {min_battery_percent}

# How often to check the clipboard for changes.
poll_interval_ms = {poll_interval_ms}

# When several items arrive at once: the time between them, and how long to wait after you copy
# something yourself.
replay_interval_ms = {replay_interval_ms}
replay_pause_seconds = {replay_pause_seconds}

# How long to keep the list of synced items, and items that could not be sent.
history_days = {history_days}
unsent_days = {unsent_days}
"#,
        name = config.name,
        port = config.port,
        listen = config.listen,
        encryption = config.encryption,
        max_item_size = config.max_item_size,
        cache_size = config.cache_size,
        cache_mode = match config.cache_mode {
            CacheMode::All => "all",
            CacheMode::Latest => "latest",
        },
        max_concurrent_peers = config.max_concurrent_peers,
        retry_delays_seconds = config.retry_delays_seconds,
        denied_retry_minutes = config.denied_retry_minutes,
        min_free_space = config.min_free_space,
        min_battery_percent = config.min_battery_percent,
        poll_interval_ms = config.poll_interval_ms,
        replay_interval_ms = config.replay_interval_ms,
        replay_pause_seconds = config.replay_pause_seconds,
        history_days = config.history_days,
        unsent_days = config.unsent_days,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> (tempfile::TempDir, Home) {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::open(Some(temp.path().join("home"))).unwrap();
        (temp, home)
    }

    #[test]
    fn first_use_writes_the_defaults_privately() {
        use std::os::unix::fs::PermissionsExt;
        let (_temp, home) = home();
        assert_eq!(Config::load(&home).unwrap(), Config::default());
        let mode = |path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(home.dir().clone()), 0o700);
        assert_eq!(mode(home.config()), 0o600);
    }

    #[test]
    fn set_keeps_comments_and_other_settings() {
        let (_temp, home) = home();
        let text = "# mine\nport = 7000 # chosen by me\nname = \"a\"\n";
        util::write_private(&home.config(), text.as_bytes()).unwrap();
        Config::set(&home, "port", "7001").unwrap();
        Config::set(&home, "encryption", "off").unwrap();
        Config::set(&home, "addresses", "10.0.0.2, mac.local:9000").unwrap();
        let written = fs::read_to_string(home.config()).unwrap();
        assert!(written.starts_with("# mine\nport = 7001 # chosen by me\nname = \"a\"\n"));
        let config = Config::load(&home).unwrap();
        assert!(!config.encryption);
        assert_eq!(config.addresses, ["10.0.0.2", "mac.local:9000"]);
        Config::set(&home, "retry_delays_seconds", "1 2").unwrap();
        Config::set(&home, "cache_mode", "latest").unwrap();
        let config = Config::load(&home).unwrap();
        assert_eq!(config.retry_delays_seconds, [1, 2]);
        assert_eq!(config.cache_mode, CacheMode::Latest);
        let entries = config.entries().unwrap();
        assert!(entries.contains(&("retry_delays_seconds".into(), "1, 2".into())));
    }

    #[test]
    fn invalid_settings_are_refused_and_leave_the_file_alone() {
        let (_temp, home) = home();
        Config::load(&home).unwrap();
        let before = fs::read_to_string(home.config()).unwrap();
        for (key, value) in [
            ("port", "0"),
            ("port", "70000"),
            ("port", "abc"),
            ("name", "Work Mac"),
            ("name", ""),
            ("encryption", "maybe"),
            ("max_item_size", "lots"),
            ("listen", "somewhere"),
            ("addresses", "7568"),
            ("cache_mode", "some"),
            ("retry_delays_seconds", "0"),
            ("retry_delays_seconds", "soon"),
            ("min_battery_percent", "101"),
            ("unsent_days", "0"),
            ("prot", "7000"),
        ] {
            assert!(Config::set(&home, key, value).is_err(), "{key} = {value}");
        }
        assert_eq!(fs::read_to_string(home.config()).unwrap(), before);
    }

    #[test]
    fn an_item_limit_too_large_for_the_cache_is_explained() {
        let (_temp, home) = home();
        for size in ["300MB", "126MB"] {
            let error = Config::set(&home, "max_item_size", size).unwrap_err();
            let error = format!("{error:#}");
            assert!(
                error.contains("more than half of cache_size (250MB)"),
                "{error}"
            );
        }
        Config::set(&home, "max_item_size", "125MB").unwrap();
        Config::set(&home, "cache_size", "1GB").unwrap();
        Config::set(&home, "max_item_size", "300MB").unwrap();
    }

    #[test]
    fn sizes_round_trip() {
        for text in ["100MB", "1GB", "1500KB", "17B"] {
            assert_eq!(text.parse::<Size>().unwrap().to_string(), text);
        }
        assert_eq!("2 gb".parse::<Size>().unwrap().0, 2_000_000_000);
        assert!("99999999999999999GB".parse::<Size>().is_err());
    }
}
