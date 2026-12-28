//! Where beam keeps its files, and the settings file.

use std::fmt;
use std::fs::{self, DirBuilder};
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use toml_edit::{Array, DocumentMut, Item, RawString, Value};

use crate::{net, util, words};

/// The folder that holds everything beam stores, and the settings file, which can be elsewhere.
#[derive(Clone, Debug)]
pub struct Home {
    dir: PathBuf,
    /// Set when the folder is not the usual one, so two copies can run on one computer.
    custom: bool,
    config: PathBuf,
}

impl Home {
    /// Uses `dir`, or `~/.config/beam`, and creates it readable only by its owner.
    pub fn open(dir: Option<PathBuf>) -> Result<Self> {
        let home = Self::at(dir)?;
        if !home.dir.exists() {
            create_private(&home.dir)?;
        }
        Ok(home)
    }

    /// The same, but creates nothing.
    pub fn at(dir: Option<PathBuf>) -> Result<Self> {
        let usual = user_folder()?.join(".config/beam");
        let dir = std::path::absolute(dir.unwrap_or_else(|| usual.clone()))?;
        Ok(Self {
            custom: dir != usual,
            config: dir.join(CONFIG),
            dir,
        })
    }

    /// Uses another settings file than the one in the home folder.
    pub fn with_config(self, file: &Path) -> Result<Self> {
        let config = std::path::absolute(file)?;
        ensure!(
            !config.is_dir(),
            "{} is a folder. Name a file for the settings, like {}",
            config.display(),
            config.join(CONFIG).display()
        );
        Ok(Self { config, ..self })
    }

    pub fn dir(&self) -> &PathBuf {
        &self.dir
    }

    pub fn is_custom(&self) -> bool {
        self.custom
    }

    /// The settings file.
    pub fn config(&self) -> &Path {
        &self.config
    }

    /// Whether the settings are in the home folder, under their usual name.
    pub fn has_usual_config(&self) -> bool {
        self.config == self.dir.join(CONFIG)
    }

    pub fn database(&self) -> PathBuf {
        self.dir.join("beam.db")
    }

    pub fn device_key(&self) -> PathBuf {
        self.dir.join("device.key")
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.join("beam.sock")
    }

    /// Holds the content of larger items.
    pub fn content(&self) -> PathBuf {
        self.dir.join("content")
    }

    pub fn log(&self) -> PathBuf {
        self.dir.join("beam.log")
    }
}

const CONFIG: &str = "config.toml";

/// Creates a folder that only its owner can read.
fn create_private(folder: &Path) -> Result<()> {
    let create = || {
        if let Some(parent) = folder.parent() {
            fs::create_dir_all(parent)?;
        }
        DirBuilder::new().mode(0o700).recursive(true).create(folder)
    };
    create().with_context(|| format!("can't create {}", folder.display()))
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

/// A folder that one peer may use, under a name. Written like `laptop/images:/Users/me/Pictures:ro`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Mount {
    /// What the peer is called here.
    pub peer: String,
    pub name: String,
    pub folder: PathBuf,
    /// Whether peers may change what is in it.
    pub writable: bool,
}

const READ_ONLY: &str = ":ro";
/// The default. Only needed for a folder whose own name ends in `:ro` or `:rw`.
const WRITABLE: &str = ":rw";

impl Mount {
    /// Reads what comes after the peer, like `images:/Users/me/Pictures:ro`.
    pub fn parse(peer: &str, text: &str) -> Result<Self> {
        check_name(peer)?;
        let example = || {
            format!(
                "\"{text}\" is not a folder with a name. Write it like images:/path/to/folder, or with \
                 :ro at the end"
            )
        };
        let (name, folder) = text.split_once(':').with_context(example)?;
        check_name(name)?;
        let (folder, writable) = match folder.strip_suffix(READ_ONLY) {
            Some(folder) => (folder, false),
            None => (folder.strip_suffix(WRITABLE).unwrap_or(folder), true),
        };
        ensure!(!folder.is_empty(), example());
        // The shell leaves a `~` alone if it isn't at the start.
        let folder = match folder.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                user_folder()?.join(rest.trim_start_matches('/'))
            }
            _ => folder.into(),
        };
        Ok(Self {
            peer: peer.into(),
            name: name.into(),
            folder,
            writable,
        })
    }

    pub fn is(&self, peer: &str, name: &str) -> bool {
        (&*self.peer, &*self.name) == (peer, name)
    }
}

impl FromStr for Mount {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let names = text.split(':').next().unwrap_or_default();
        let Some((peer, _)) = names.split_once('/') else {
            bail!(
                "\"{text}\" doesn't say which peer it is for. Put the peer's name in front, like \
                 laptop/images:/path/to/folder:ro, with one entry for each peer"
            );
        };
        Self::parse(peer, &text[peer.len() + 1..])
    }
}

impl TryFrom<String> for Mount {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Self> {
        text.parse()
    }
}

impl From<Mount> for String {
    fn from(mount: Mount) -> Self {
        let folder = mount.folder.display().to_string();
        let ending = if !mount.writable {
            READ_ONLY
        } else if folder.ends_with(READ_ONLY) || folder.ends_with(WRITABLE) {
            WRITABLE
        } else {
            ""
        };
        format!("{}/{}:{folder}{ending}", mount.peer, mount.name)
    }
}

/// The user's own folder, like `/Users/me`.
pub fn user_folder() -> Result<PathBuf> {
    std::env::home_dir().context("can't find your home folder")
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub name: String,
    pub port: u16,
    pub listen: IpAddr,
    pub addresses: Vec<String>,
    pub public_urls: Vec<String>,
    pub encryption: bool,
    pub mounts: Vec<Mount>,
    pub max_item_size: Size,
    pub max_concurrent_peers: usize,
    pub retry_delays_seconds: Vec<u64>,
    pub denied_retry_minutes: u64,
    pub min_free_space: Size,
    pub min_battery_percent: u8,
    pub poll_interval_ms: u64,
    pub replay_interval_ms: u64,
    pub replay_pause_seconds: u64,
    pub unsent_days: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            name: suggested_name(),
            port: net::DEFAULT_PORT,
            listen: Ipv4Addr::UNSPECIFIED.into(),
            addresses: Vec::new(),
            public_urls: Vec::new(),
            encryption: true,
            mounts: Vec::new(),
            max_item_size: Size(100_000_000),
            max_concurrent_peers: 5,
            retry_delays_seconds: vec![2, 5, 15, 30, 60],
            denied_retry_minutes: 60,
            min_free_space: Size(1_000_000_000),
            min_battery_percent: 20,
            poll_interval_ms: 400,
            replay_interval_ms: 1000,
            replay_pause_seconds: 10,
            unsent_days: 7,
        }
    }
}

impl Config {
    /// Reads the settings, writing a commented file with the defaults on first use.
    pub fn load(home: &Home) -> Result<Self> {
        if !home.config().exists() {
            if let Some(folder) = home.config().parent().filter(|folder| !folder.exists()) {
                create_private(folder)?;
            }
            let text = template(&Self::default());
            if home.config().is_symlink() {
                util::write_private(home.config(), text.as_bytes())?;
            } else {
                util::create_private(home.config(), text.as_bytes())?;
            }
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
        for url in &self.public_urls {
            ensure!(
                net::is_url(&net::normalize(url, self.port)?),
                "\"{url}\" is not a URL. Write it like https://beam.example.com"
            );
        }
        for (n, mount) in self.mounts.iter().enumerate() {
            let Mount { peer, name, .. } = mount;
            ensure!(
                !self.mounts[..n].iter().any(|other| other.is(peer, name)),
                "there are two shared folders called {name} for {peer}"
            );
            ensure!(
                mount.folder.is_absolute(),
                "the shared folder {peer}/{name} needs its whole path, like /path/to/folder"
            );
        }
        ensure!(self.max_item_size.0 > 0, "max_item_size can't be 0");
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
            (1..=3650).contains(&self.unsent_days),
            "unsent_days must be between 1 and 3650"
        );
        Ok(())
    }

    /// How long a copy is kept for a peer that can't get it, unless there is a history.
    pub fn retry_window(&self) -> Duration {
        Duration::from_secs(self.retry_delays_seconds.iter().sum())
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
        ensure!(
            key != MOUNTS,
            "shared folders are changed with `beam share <name>:<folder> --to <peer>` and `beam \
             share remove <name> --from <peer>`"
        );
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
        write(home, key, &document)
    }

    /// Adds mounts, or replaces those with the same peer and name.
    pub fn add_mounts(home: &Home, added: &[Mount]) -> Result<()> {
        Self::change_mounts(home, |mounts, list| {
            for mount in added {
                let text = String::from(mount.clone());
                let is_same = |old: &Mount| old.is(&mount.peer, &mount.name);
                match mounts.iter().position(is_same) {
                    Some(n) => drop(list.replace(n, text)),
                    None => append(list, text),
                }
            }
        })
    }

    pub fn remove_mounts(home: &Home, is_removed: impl Fn(&Mount) -> bool) -> Result<()> {
        Self::change_mounts(home, |mounts, list| {
            for n in (0..mounts.len()).rev().filter(|n| is_removed(&mounts[*n])) {
                remove(list, n);
            }
        })
    }

    /// Fails if there are mounts for this name. They are left from another device then, because no peer
    /// has the name, and whoever gets it would get them too.
    pub fn check_no_mounts_left(home: &Home, name: &str) -> Result<()> {
        let mounts = Self::load(home)?.mounts;
        let left = mounts.iter().filter(|mount| mount.peer == name);
        let left: Vec<_> = left.map(|mount| &*mount.name).collect();
        ensure!(
            left.is_empty(),
            "there are still shared folders for another device called {name}. Remove them first \
             with: beam share remove {} --from {name}",
            left.join(" ")
        );
        Ok(())
    }

    /// Gives the mounts of a peer to its new name.
    pub fn rename_mounts(home: &Home, peer: &str, new: &str) -> Result<()> {
        Self::change_mounts(home, |mounts, list| {
            for (n, _) in mounts.iter().enumerate().filter(|(_, m)| m.peer == peer) {
                // The rest stays as the user wrote it.
                let text = list.get(n).and_then(Value::as_str);
                let rest = text.and_then(|text| text.strip_prefix(peer));
                let renamed = format!("{new}{}", rest.unwrap_or_default());
                list.replace(n, renamed);
            }
        })
    }

    /// `change` gets the mounts, and the list in the file, which has the same order. The file is only
    /// written if that changes something.
    fn change_mounts(home: &Home, change: impl FnOnce(&[Mount], &mut Array)) -> Result<()> {
        let mounts = Self::load(home)?.mounts;
        let mut document: DocumentMut = read(home)?.parse()?;
        let list = document
            .entry(MOUNTS)
            .or_insert(Item::Value(Array::new().into()));
        let list = list.as_array_mut().context("mounts is not a list")?;
        let before = list.to_string();
        change(&mounts, list);
        if list.to_string() == before {
            return Ok(());
        }
        write(home, MOUNTS, &document)
    }
}

const MOUNTS: &str = "mounts";

/// Saves changed settings, unless they are not valid any more.
fn write(home: &Home, key: &str, document: &DocumentMut) -> Result<()> {
    let text = document.to_string();
    Config::parse(&text).with_context(|| format!("{key} was not changed"))?;
    util::write_private(home.config(), text.as_bytes())
}

fn raw(text: Option<&RawString>) -> &str {
    text.and_then(RawString::as_str).unwrap_or_default()
}

/// Adds an entry to a list. If the list has one entry per line, the new one gets its own line too.
fn append(list: &mut Array, text: String) {
    let last = list.len().checked_sub(1).and_then(|n| list.get_mut(n));
    let (mut indent, mut end) = ("    ".to_owned(), String::new());
    if let Some(last) = last {
        if let Some((_, spaces)) = raw(last.decor().prefix()).rsplit_once('\n') {
            indent = spaces.to_owned();
        }
        end = raw(last.decor().suffix()).to_owned();
        last.decor_mut().set_suffix("");
    }
    // Comments that belong to the last entry stay behind it.
    end += raw(Some(list.trailing()));
    let Some((_, closing)) = end.rsplit_once('\n') else {
        return list.push(text);
    };
    let mut new = Value::from(text);
    new.decor_mut()
        .set_prefix(format!("{}\n{indent}", end.trim_end()));
    list.push_formatted(new);
    list.set_trailing(format!("\n{closing}"));
    list.set_trailing_comma(true);
}

/// Removes an entry from a list, with the comments before and behind it.
fn remove(list: &mut Array, n: usize) {
    let removed = list.remove(n);
    // What is on the line of the entry before this one.
    let before = raw(removed.decor().prefix())
        .split('\n')
        .next()
        .unwrap_or_default();
    let next = list
        .get(n)
        .map(|next| raw(next.decor().prefix()).to_owned());
    let after = next.unwrap_or_else(|| {
        let suffix = raw(removed.decor().suffix());
        format!("{suffix}{}", raw(Some(list.trailing())))
    });
    let is_comment = before.contains('#');
    let space = match after.split_once('\n') {
        Some((_, rest)) => format!("{}\n{rest}", before.trim_end()),
        None if is_comment => format!("{before}\n"),
        None if n < list.len() => before.to_owned(),
        None => String::new(),
    };
    match list.get_mut(n) {
        Some(next) => next.decor_mut().set_prefix(space),
        None => list.set_trailing(space),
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
    if name.is_empty() {
        words::DEFAULT_NAME
    } else {
        name
    }
    .to_owned()
}

fn template(config: &Config) -> String {
    format!(
        r#"# beam settings. Change them here or with `beam config set <name> <value>`,
# then run `beam restart`.

# This device's name, suggested to other devices when pairing.
name = "{name}"

# Port to listen on, and the network address to listen on (0.0.0.0 means all).
port = {port}
listen = "{listen}"

# Addresses other devices should use to reach this one, in order.
# Leave empty to detect them: local network first, then Tailscale.
addresses = []

# URLs at which a tunnel or proxy that you run makes this device reachable from anywhere, like
# "https://beam.example.com". Other devices try them after the addresses above.
public_urls = []

# Ask other devices to encrypt what they send here.
encryption = {encryption}

# Folders that peers can use, like "laptop/images:/path/to/folder:ro", with one entry for each peer.
# Without :ro, the peer can also change what is in the folder. `beam share` changes this list, and
# chooses the peers that have access.
mounts = []

# The largest item to sync, or to receive on the clipboard. Files sent into a folder have no limit.
max_item_size = "{max_item_size}"

# How many devices to send to at the same time.
max_concurrent_peers = {max_concurrent_peers}

# When to try again after failing to send a copy. After the last one it is dropped, unless
# `beam clip history` is on: then the device gets it once it is back.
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

# With `beam clip history` on, how long to keep copies for a device that is away.
unsent_days = {unsent_days}
"#,
        name = config.name,
        port = config.port,
        listen = config.listen,
        encryption = config.encryption,
        max_item_size = config.max_item_size,
        max_concurrent_peers = config.max_concurrent_peers,
        retry_delays_seconds = config.retry_delays_seconds,
        denied_retry_minutes = config.denied_retry_minutes,
        min_free_space = config.min_free_space,
        min_battery_percent = config.min_battery_percent,
        poll_interval_ms = config.poll_interval_ms,
        replay_interval_ms = config.replay_interval_ms,
        replay_pause_seconds = config.replay_pause_seconds,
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
        assert_eq!(mode(home.config().to_owned()), 0o600);
    }

    #[test]
    fn set_keeps_comments_and_other_settings() {
        let (_temp, home) = home();
        let text = "# mine\nport = 7000 # chosen by me\nname = \"a\"\n";
        util::write_private(home.config(), text.as_bytes()).unwrap();
        Config::set(&home, "port", "7001").unwrap();
        Config::set(&home, "encryption", "off").unwrap();
        Config::set(&home, "addresses", "10.0.0.2, mac.local:9000").unwrap();
        let written = fs::read_to_string(home.config()).unwrap();
        assert!(written.starts_with("# mine\nport = 7001 # chosen by me\nname = \"a\"\n"));
        let config = Config::load(&home).unwrap();
        assert!(!config.encryption);
        assert_eq!(config.addresses, ["10.0.0.2", "mac.local:9000"]);
        Config::set(&home, "retry_delays_seconds", "1 2").unwrap();
        Config::set(&home, "public_urls", "https://beam.example.com").unwrap();
        let config = Config::load(&home).unwrap();
        assert_eq!(config.retry_delays_seconds, [1, 2]);
        assert_eq!(config.public_urls, ["https://beam.example.com"]);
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
            ("public_urls", "10.0.0.2"),
            ("public_urls", "https://example.com/beam"),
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
    fn the_settings_can_be_in_another_file() {
        let (temp, home) = home();
        let file = temp.path().join("new/folder/beam.toml");
        let other = home.clone().with_config(&file).unwrap();
        assert!(home.has_usual_config() && !other.has_usual_config());
        Config::set(&other, "port", "7001").unwrap();
        assert!(file.exists() && !home.config().exists());
        assert_eq!(Config::load(&other).unwrap().port, 7001);

        let relative = home.clone().with_config(Path::new("beam.toml")).unwrap();
        assert!(relative.config().is_absolute());
        let error = home.clone().with_config(temp.path()).unwrap_err();
        assert!(error.to_string().contains("is a folder"), "{error}");
    }

    #[test]
    fn mounts_are_read_and_written_the_same_way() {
        for (text, folder, writable) in [
            ("images:/a", "/a", true),
            ("images:/a:ro", "/a", false),
            ("images:/My Files: new:ro", "/My Files: new", false),
            ("images:/a:ro:ro", "/a:ro", false),
            ("images:/a:ro:rw", "/a:ro", true),
            ("images:/a:rw:rw", "/a:rw", true),
        ] {
            let mount = Mount::parse("laptop", text).unwrap();
            assert!(mount.is("laptop", "images"));
            assert_eq!(
                (mount.folder.to_str(), mount.writable),
                (Some(folder), writable)
            );
            // In the settings, the peer is in front.
            let entry = format!("laptop/{text}");
            assert_eq!(entry.parse::<Mount>().unwrap(), mount);
            assert_eq!(String::from(mount), entry);
        }
        let parse = |text| Mount::parse("b", text);
        assert_eq!(parse("a:/x:rw").unwrap(), parse("a:/x").unwrap());
        let user = user_folder().unwrap();
        for (text, folder) in [
            ("a:~", user.clone()),
            ("a:~/x:ro", user.join("x")),
            ("a:~x", "~x".into()),
        ] {
            assert_eq!(parse(text).unwrap().folder, folder);
        }
        for bad in [
            "",
            "images",
            "images:",
            "images::ro",
            ":/a",
            "My Files:/a",
            "a/b:/c",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
            assert!(format!("b/{bad}").parse::<Mount>().is_err(), "{bad}");
        }
        for bad in ["images:/a", "/images:/a", "My Mac/images:/a", "b/a"] {
            assert!(bad.parse::<Mount>().is_err(), "{bad}");
        }
    }

    /// Runs `change` with these settings, and returns the changed ones.
    fn changed(home: &Home, before: &str, change: impl FnOnce(&Home) -> Result<()>) -> String {
        util::write_private(home.config(), before.as_bytes()).unwrap();
        change(home).unwrap();
        fs::read_to_string(home.config()).unwrap()
    }

    #[test]
    fn changing_mounts_keeps_comments_and_layout() {
        let (_temp, home) = home();
        let add = |before: &str, added: &[&str]| {
            let added: Vec<Mount> = added.iter().map(|text| text.parse().unwrap()).collect();
            changed(&home, before, |home| Config::add_mounts(home, &added))
        };
        let remove = |before: &str, removed: &[&str]| {
            let is_removed = |mount: &Mount| removed.contains(&&*mount.name);
            changed(&home, before, |home| {
                Config::remove_mounts(home, is_removed)
            })
        };
        let old = "port = 7000 # mine\n";
        assert_eq!(
            add(old, &["p/a:/x"]),
            format!("{old}mounts = [\"p/a:/x\"]\n")
        );
        assert_eq!(remove(old, &["a"]), old);
        let line = "mounts = [\"p/a:/x\", \"p/b:/y\"] # two\nport = 7000\n";
        let replaced = add(line, &["p/a:/z:ro", "p/c:/c"]);
        assert!(
            replaced.starts_with("mounts = [\"p/a:/z:ro\", \"p/b:/y\", \"p/c:/c\"] # two\nport")
        );
        // Another peer has its own one with that name.
        let added = add(line, &["q/a:/z"]);
        assert!(added.starts_with("mounts = [\"p/a:/x\", \"p/b:/y\", \"q/a:/z\"] # two\n"));
        assert!(remove(line, &["a"]).starts_with("mounts = [\"p/b:/y\"] # two\n"));
        assert!(remove(line, &["b"]).starts_with("mounts = [\"p/a:/x\"] # two\n"));
        assert!(remove(line, &["a", "b"]).starts_with("mounts = [] # two\n"));

        for comma in [",", ""] {
            let lines = format!(
                "mounts = [\n  # photos\n  \"p/a:/x\", # of a\n  # films\n  \"p/b:/y\"{comma} # of b\n]\n"
            );
            assert_eq!(
                add(&lines, &["p/c:/c"]),
                "mounts = [\n  # photos\n  \"p/a:/x\", # of a\n  # films\n  \"p/b:/y\", # of b\n  \"p/c:/c\",\n]\n"
            );
            let expected = format!("mounts = [\n  # photos\n  \"p/a:/x\"{comma} # of a\n]\n");
            assert_eq!(remove(&lines, &["b"]), expected);
            let expected = format!("mounts = [\n  # films\n  \"p/b:/y\"{comma} # of b\n]\n");
            assert_eq!(remove(&lines, &["a"]), expected);
        }
    }

    #[test]
    fn renaming_a_peer_keeps_its_mounts() {
        let (_temp, home) = home();
        let rename = |before: &str, peer: &str, new: &str| {
            changed(&home, before, |home| Config::rename_mounts(home, peer, new))
        };
        let before = "mounts = [\n  \"p/a:~/x:ro\", # of p\n  \"pp/a:/y\",\n  \"p/b:/p/z\",\n]\n";
        assert_eq!(
            rename(before, "p", "q"),
            "mounts = [\n  \"q/a:~/x:ro\", # of p\n  \"pp/a:/y\",\n  \"q/b:/p/z\",\n]\n"
        );
        assert_eq!(rename(before, "nobody", "q"), before);
        assert_eq!(rename("port = 7000\n", "p", "q"), "port = 7000\n");
        assert_eq!(rename(before, "p", "p"), before);
        Config::check_no_mounts_left(&home, "q").unwrap();
        let error = Config::check_no_mounts_left(&home, "p").unwrap_err();
        let hint = "beam share remove a b --from p";
        assert!(error.to_string().contains(hint), "{error}");
    }

    #[test]
    fn mounts_with_mistakes_are_refused() {
        let (_temp, home) = home();
        for (list, problem) in [
            (
                r#"["b/a:/x", "b/a:/y"]"#,
                "two shared folders called a for b",
            ),
            (r#"["b/a:x"]"#, "whole path"),
            (r#"["b/A:/x"]"#, "can't be used as a name"),
            (r#"["B/a:/x"]"#, "can't be used as a name"),
            (r#"["b/x"]"#, "is not a folder with a name"),
            // How they were written before each one was for one peer.
            (r#"["a:/x/y:ro"]"#, "\"a:/x/y:ro\" doesn't say which peer"),
            (r#"["a:/x"]"#, "like laptop/images:/path/to/folder:ro"),
        ] {
            fs::write(home.config(), format!("mounts = {list}\n")).unwrap();
            let error = format!("{:#}", Config::load(&home).unwrap_err());
            assert!(error.contains(problem), "{error}");
        }
        // Its disk may be unplugged. Two peers can have the same name for different folders.
        let list = "mounts = [\"b/a:/no/such/folder\", \"c/a:/x\"]\n";
        fs::write(home.config(), list).unwrap();
        assert_eq!(Config::load(&home).unwrap().mounts.len(), 2);
        let error = Config::set(&home, "mounts", "a:/x").unwrap_err();
        assert!(error.to_string().contains("beam share"), "{error}");
    }

    #[test]
    fn a_link_to_the_settings_is_kept() {
        let (temp, home) = home();
        for (link, target) in [("a.toml", "exists.toml"), ("b.toml", "missing.toml")] {
            let [link, file] = [link, target].map(|name| temp.path().join(name));
            if target == "exists.toml" {
                fs::write(&file, "port = 7000\n").unwrap();
            }
            // Relative to the folder of the link, like dotfile managers make them.
            std::os::unix::fs::symlink(target, &link).unwrap();
            let home = home.clone().with_config(&link).unwrap();
            Config::set(&home, "port", "7001").unwrap();
            assert!(link.symlink_metadata().unwrap().is_symlink(), "{target}");
            let written = fs::read_to_string(&file).unwrap();
            assert!(written.contains("port = 7001"), "{target}");
        }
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
