//! The whole fake environment as fixture.yaml describes it: the drives Coldarr's
//! tiers live on, and the library and downloads the fake services report.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use serde::de::{DeserializeOwned, Deserializer, Error as _};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
pub struct Fixture {
    pub versions: Versions,
    #[serde(default)]
    pub simulation: Simulation,
    pub drives: Vec<DriveSpec>,
    #[serde(default)]
    pub movies: Vec<ItemSpec>,
    #[serde(default)]
    pub series: Vec<ItemSpec>,
    #[serde(default)]
    pub orphans: Vec<OrphanSpec>,
    #[serde(default)]
    pub downloads: Vec<DownloadSpec>,
}

#[derive(Clone, Deserialize)]
pub struct Versions {
    pub radarr: String,
    pub sonarr: String,
    pub jellyfin: String,
    pub qbittorrent: String,
}

/// Which of the two library managers something belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum App {
    Radarr,
    Sonarr,
}

impl App {
    pub fn name(self) -> &'static str {
        match self {
            App::Radarr => "radarr",
            App::Sonarr => "sonarr",
        }
    }
}

/// How long a fake library or download move takes. Real moves take minutes to
/// hours; these are compressed so an apply finishes in about a minute but still
/// spends long enough "moving" to be captured mid-run.
#[derive(Clone, Copy, Deserialize)]
#[serde(default)]
pub struct Simulation {
    /// Simulated bytes per second.
    #[serde(deserialize_with = "size")]
    pub move_throughput: u64,
    pub min_move_seconds: f64,
    pub max_move_seconds: f64,
}

impl Default for Simulation {
    fn default() -> Simulation {
        Simulation {
            move_throughput: 4 << 30,
            min_move_seconds: 3.0,
            max_move_seconds: 3.0,
        }
    }
}

#[derive(Deserialize)]
pub struct DriveSpec {
    pub name: String,
    pub mount: PathBuf,
    #[serde(deserialize_with = "size")]
    pub size: u64,
    pub used_percent: f64,
}

/// One movie or series.
#[derive(Clone, Deserialize)]
pub struct ItemSpec {
    pub title: String,
    pub year: u16,
    pub root: PathBuf,
    #[serde(default, deserialize_with = "size")]
    pub size: u64,
    #[serde(default)]
    pub added_days_ago: f64,
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default = "yes")]
    pub monitored: bool,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Radarr's movie status (released, inCinemas, announced, tba) or Sonarr's
    /// series status (continuing, ended, upcoming).
    pub status: Option<String>,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub cutoff_unmet: bool,
    #[serde(default)]
    pub downloading: bool,
    /// Series only.
    #[serde(default = "one")]
    pub seasons: u64,
    /// Series only.
    pub last_aired_days_ago: Option<f64>,
    /// Seeds a history record for an item already on a cold tier, as if Coldarr
    /// moved it there that long ago.
    pub moved_days_ago: Option<f64>,
}

#[derive(Deserialize)]
pub struct OrphanSpec {
    pub path: PathBuf,
    #[serde(deserialize_with = "size")]
    pub size: u64,
}

/// A torrent. Repeating its name and root creates a cross-seed of the same
/// files, with a distinct hash.
#[derive(Clone, Deserialize)]
pub struct DownloadSpec {
    pub name: String,
    pub root: PathBuf,
    #[serde(deserialize_with = "size")]
    pub size: u64,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "default_state")]
    pub state: String,
    /// Left out while it's still downloading.
    pub completed_days_ago: Option<f64>,
    #[serde(default)]
    pub seeded_days: f64,
    #[serde(default = "default_trackers")]
    pub trackers: Vec<String>,
    pub imported_by: Option<App>,
    #[serde(default)]
    pub imported: bool,
    #[serde(default)]
    pub queued: bool,
    #[serde(default)]
    pub auto_tmm: bool,
    #[serde(default)]
    pub missing: bool,
}

/// The slice of Coldarr's own tier config the gallery needs: which directories
/// to create on each drive, and which tiers a seeded history record moved an
/// item between.
#[derive(Deserialize)]
pub struct Tier {
    pub name: String,
    #[serde(default)]
    pub domain: String,
    pub role: String,
    pub paths: Vec<PathBuf>,
}

impl Fixture {
    pub fn load(path: &Path) -> Result<Fixture> {
        let fixture: Fixture = read(path)?;
        ensure!(!fixture.drives.is_empty(), "{}: no drives", path.display());
        for drive in &fixture.drives {
            ensure!(
                !drive.name.is_empty() && drive.mount.is_absolute() && drive.size > 0,
                "{}: drive {:?} needs a name, an absolute mount and a size",
                path.display(),
                drive.name
            );
        }
        Ok(fixture)
    }
}

pub fn load_tiers(path: &Path) -> Result<Vec<Tier>> {
    #[derive(Deserialize)]
    struct Config {
        tiers: Vec<Tier>,
    }
    Ok(read::<Config>(path)?.tiers)
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_saphyr::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

fn size<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let text = String::deserialize(d)?;
    parse_size(&text)
        .ok_or_else(|| D::Error::custom(format!("{text:?} is not a size (e.g. 58.4GiB, 16TB)")))
}

/// Parses "58.4GiB", "16TB", "900MB" or a plain byte count. Decimal units (GB,
/// TB) are what drives are sold in, so a "16TB" drive shows up in Coldarr as the
/// 14901.2 GB a real one does; binary units (GiB, TiB) are what Coldarr displays,
/// so "58.4GiB" shows as "58.4 GB".
fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let end = text
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(end);
    let scale = match unit {
        "" | "B" => 1.0,
        "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        "PB" => 1e15,
        "KiB" => 1024.0,
        "MiB" => f64::from(1 << 20),
        "GiB" => f64::from(1 << 30),
        "TiB" => 1024.0 * f64::from(1 << 30),
        "PiB" => 1024.0 * 1024.0 * f64::from(1 << 30),
        _ => return None,
    };
    let number: f64 = number.trim().parse().ok()?;
    (number >= 0.0).then_some((number * scale) as u64)
}

fn default_profile() -> String {
    "HD-1080p".into()
}

fn default_state() -> String {
    "stalledUP".into()
}

fn default_trackers() -> Vec<String> {
    vec!["tracker.example.org".into()]
}

fn yes() -> bool {
    true
}

fn one() -> u64 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        for (text, bytes) in [
            ("16TB", 16_000_000_000_000),
            ("900 MB", 900_000_000),
            ("36.8GiB", 39_513_699_123),
            ("1TiB", 1 << 40),
            (" 4096 ", 4096),
            ("12B", 12),
        ] {
            assert_eq!(parse_size(text), Some(bytes), "{text}");
        }
        for text in ["", "GiB", "-1GB", "5 parsecs", "1.2.3GB", "4gb"] {
            assert_eq!(parse_size(text), None, "{text:?}");
        }
    }

    #[test]
    fn the_gallerys_own_files_load() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        let fixture = Fixture::load(&here.join("fixture.yaml")).unwrap();
        assert!(!fixture.movies.is_empty() && !fixture.series.is_empty());
        assert!(!fixture.downloads.is_empty() && !fixture.orphans.is_empty());
        let tiers = load_tiers(&here.join("coldarr.yaml")).unwrap();
        assert!(tiers.iter().any(|t| t.domain == "downloads"));
    }
}
