//! The movies, series and downloads the fake services share, and the moves that
//! really carry their files from one drive to another.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use jiff::Timestamp;
use serde::Serialize;

use crate::drive::Drive;
use crate::fixture::{App, DownloadSpec, Fixture, ItemSpec, OrphanSpec, Simulation, Tier};

const EPISODES_PER_SEASON: u64 = 8;
const MOVE_TICK: Duration = Duration::from_millis(250);

pub struct Library {
    drives: Vec<Arc<Drive>>,
    simulation: Simulation,
    /// A tag's ID is its place here, counting from 1.
    pub tags: Vec<String>,
    /// A quality profile's ID is its place here, counting from 1.
    pub profiles: Vec<String>,
    /// Coldarr's tier paths: the only folders a move may target, as Radarr/Sonarr
    /// only move into root folders they know.
    pub root_folders: Vec<PathBuf>,
    /// Where downloads may move: seed storage, and the same category folders on it
    /// that they have now.
    pub seed_folders: Vec<PathBuf>,
    state: Mutex<State>,
}

/// What changes while the gallery runs.
pub struct State {
    pub items: Vec<Item>,
    pub commands: Vec<Command>,
    pub downloads: Vec<Download>,
}

/// One movie or series, as Radarr/Sonarr (and Jellyfin) see it.
pub struct Item {
    pub app: App,
    pub id: usize,
    pub spec: ItemSpec,
    pub added: Timestamp,
    pub last_aired: Option<Timestamp>,
    pub moved: Option<Timestamp>,
}

/// What Radarr/Sonarr is doing or has done.
pub struct Command {
    pub app: App,
    pub id: usize,
    pub name: String,
    pub status: &'static str,
    pub message: Option<String>,
}

pub struct Download {
    pub spec: DownloadSpec,
    pub hash: String,
    /// In seconds since 1970, and 0 while it's still downloading.
    pub completed_on: i64,
}

/// A media file, by its path inside its item's or download's folder.
pub struct MediaFile {
    pub path: String,
    pub size: u64,
}

/// One line of Coldarr's own move history.
#[derive(Serialize)]
pub struct Moved {
    arr_app: App,
    item_id: usize,
    title: String,
    from_tier: String,
    from_path: PathBuf,
    to_tier: String,
    to_path: PathBuf,
    size_bytes: u64,
    moved_at: String,
}

impl Item {
    pub fn path(&self) -> PathBuf {
        let ItemSpec {
            title, year, root, ..
        } = &self.spec;
        root.join(format!("{title} ({year})"))
    }

    pub fn has_file(&self) -> bool {
        self.spec.size > 0
    }

    pub fn status(&self) -> &str {
        self.spec.status.as_deref().unwrap_or(match self.app {
            App::Radarr => "released",
            App::Sonarr => "ended",
        })
    }

    pub fn slug(&self) -> String {
        let title = self.spec.title.to_lowercase();
        let words = title.split(|c: char| !c.is_ascii_alphanumeric());
        let mut slug = String::new();
        for word in words.filter(|w| !w.is_empty()) {
            slug += word;
            slug += "-";
        }
        slug + &self.spec.year.to_string()
    }

    /// The files in its folder, named the way Radarr/Sonarr do. Their sizes add
    /// up to exactly the item's.
    pub fn files(&self) -> Vec<MediaFile> {
        if !self.has_file() {
            return Vec::new();
        }
        let ItemSpec {
            title,
            year,
            size,
            seasons,
            ..
        } = &self.spec;
        let quality = match self.spec.profile.as_str() {
            "Ultra-HD" => "Remux-2160p",
            "HD-1080p" => "Bluray-1080p",
            "HD-720p" => "Bluray-720p",
            "SD" => "DVD",
            _ => "WEBDL-1080p",
        };
        if self.app == App::Radarr {
            let path = format!("{title} ({year}) [{quality}].mkv");
            return vec![MediaFile { path, size: *size }];
        }
        let each = size / (seasons * EPISODES_PER_SEASON);
        let mut files = Vec::new();
        for season in 1..=*seasons {
            for episode in 1..=EPISODES_PER_SEASON {
                files.push(MediaFile {
                    path: format!(
                        "Season {season:02}/{title} - S{season:02}E{episode:02} [{quality}].mkv"
                    ),
                    size: each,
                });
            }
        }
        if let Some(last) = files.last_mut() {
            last.size += size - each * seasons * EPISODES_PER_SEASON;
        }
        files
    }
}

impl Download {
    pub fn path(&self) -> PathBuf {
        self.spec.root.join(&self.spec.name)
    }

    pub fn files(&self) -> Vec<MediaFile> {
        vec![MediaFile {
            path: "content.mkv".into(),
            size: self.spec.size,
        }]
    }
}

impl State {
    pub fn items(&self, app: App) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(move |item| item.app == app)
    }

    pub fn add_command(&mut self, app: App, name: &str, status: &'static str) -> &Command {
        self.commands.push(Command {
            app,
            id: self.commands.len() + 1,
            name: name.into(),
            status,
            message: None,
        });
        &self.commands[self.commands.len() - 1]
    }
}

impl Library {
    pub fn new(
        fixture: &Fixture,
        tiers: &[Tier],
        drives: Vec<Arc<Drive>>,
        now: Timestamp,
    ) -> Result<Library> {
        let mut library = Library {
            drives,
            simulation: fixture.simulation,
            tags: Vec::new(),
            profiles: Vec::new(),
            root_folders: Vec::new(),
            seed_folders: Vec::new(),
            state: Mutex::new(State {
                items: Vec::new(),
                commands: Vec::new(),
                downloads: Vec::new(),
            }),
        };

        for tier in tiers {
            for path in &tier.paths {
                library
                    .drive_of(path)
                    .with_context(|| format!("tier {}", tier.name))?;
                library.root_folders.push(path.clone());
                if tier.domain == "downloads" && tier.role == "cold" {
                    library.seed_folders.push(path.clone());
                }
            }
        }

        let (mut tags, mut profiles) = (BTreeSet::new(), BTreeSet::new());
        for (app, specs) in [
            (App::Radarr, &fixture.movies),
            (App::Sonarr, &fixture.series),
        ] {
            for (index, spec) in specs.iter().enumerate() {
                let title = &spec.title;
                ensure!(
                    !title.is_empty() && spec.year > 0 && spec.seasons > 0,
                    "{} item {} ({title:?}) needs a title, a year and at least one season",
                    app.name(),
                    index + 1
                );
                library
                    .drive_of(&spec.root)
                    .with_context(|| format!("{title:?}"))?;
                tags.extend(spec.tags.iter().cloned());
                profiles.insert(spec.profile.clone());
                let ago = |days: Option<f64>| days.map(|days| days_ago(now, days)).transpose();
                let item = Item {
                    app,
                    id: index + 1,
                    spec: spec.clone(),
                    added: days_ago(now, spec.added_days_ago)?,
                    last_aired: ago(spec.last_aired_days_ago)?,
                    moved: ago(spec.moved_days_ago)?,
                };
                library.state().items.push(item);
            }
        }
        library.tags = tags.into_iter().collect();
        library.profiles = profiles.into_iter().collect();

        for (index, spec) in fixture.downloads.iter().enumerate() {
            library.add_download(index + 1, spec, now)?;
        }
        Ok(library)
    }

    fn add_download(&mut self, number: usize, spec: &DownloadSpec, now: Timestamp) -> Result<()> {
        ensure!(
            Path::new(&spec.name).file_name() == Some(spec.name.as_ref()) && spec.size > 0,
            "download {number} needs a plain name and a positive size"
        );
        self.drive_of(&spec.root)
            .with_context(|| format!("download {number}"))?;
        let seed_roots = self.seed_folders.clone();
        for root in &self.root_folders {
            if let Ok(category) = spec.root.strip_prefix(root)
                && category != Path::new("")
            {
                let folders = seed_roots.iter().map(|seed| seed.join(category));
                self.seed_folders.extend(folders);
            }
        }
        let completed_on = match spec.completed_days_ago {
            Some(days) => days_ago(now, days)?.as_second(),
            None => 0,
        };
        self.state().downloads.push(Download {
            spec: spec.clone(),
            hash: format!("{number:040x}"),
            completed_on,
        });
        Ok(())
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn drive_of(&self, path: &Path) -> Result<&Arc<Drive>> {
        self.drives
            .iter()
            .filter(|drive| path.starts_with(&drive.mountpoint))
            .max_by_key(|drive| drive.mountpoint.components().count())
            .with_context(|| format!("{} is not on any fixture drive", path.display()))
    }

    pub fn create_root_folders(&self) -> Result<()> {
        for path in &self.root_folders {
            fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
        }
        Ok(())
    }

    /// Writes every item's and download's files, and the orphan folders, through
    /// the mounted drives.
    pub fn seed(&self, orphans: &[OrphanSpec]) -> Result<()> {
        let state = self.state();
        for item in &state.items {
            create_files(&item.path(), &item.files())?;
        }
        for download in state.downloads.iter().filter(|d| !d.spec.missing) {
            create_files(&download.path(), &download.files())?;
        }
        for OrphanSpec { path, size } in orphans {
            self.drive_of(path).context("orphan")?;
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let file = MediaFile {
                path: format!("{name}.mkv"),
                size: *size,
            };
            create_files(path, &[file])?;
        }
        Ok(())
    }

    /// Queues a move the way Radarr/Sonarr's bulk editor does: this returns at
    /// once, and a command tracks the copy until it lands. They keep reporting the
    /// old path until then.
    pub fn start_move(self: &Arc<Self>, app: App, name: &str, id: usize, root: &Path) {
        let mut state = self.state();
        let Some(at) = state
            .items
            .iter()
            .position(|item| item.app == app && item.id == id)
        else {
            return;
        };
        let command = state.add_command(app, name, "started").id - 1;
        let item = &state.items[at];
        let (from, files) = (item.path(), item.files());

        let (library, root) = (self.clone(), root.to_path_buf());
        thread::spawn(move || {
            let moved = library.relocate(&from, &root, &files);
            let app = app.name();
            let mut state = library.state();
            match moved {
                Ok(()) => {
                    let (from, to) = (from.display(), root.display());
                    eprintln!("gallery: {app}: moved {from} to {to}");
                    state.items[at].spec.root = root;
                    state.commands[command].status = "completed";
                }
                Err(e) => {
                    eprintln!("gallery: {app}: {e:#}");
                    state.commands[command].status = "failed";
                    state.commands[command].message = Some(format!("{e:#}"));
                }
            }
        });
    }

    /// Moves a folder to `root` as a move between devices does: the files there
    /// grow over the simulated transfer time, then the source is deleted.
    pub fn relocate(&self, from: &Path, root: &Path, files: &[MediaFile]) -> Result<()> {
        let to = root.join(from.file_name().unwrap_or_default());
        if from == to {
            return Ok(());
        }
        let context = || format!("moving {} to {}", from.display(), to.display());
        if Arc::ptr_eq(self.drive_of(from)?, self.drive_of(&to)?) {
            return fs::rename(from, &to).with_context(context);
        }

        let size: u64 = files.iter().map(|file| file.size).sum();
        let seconds = (size as f64 / self.simulation.move_throughput as f64)
            .min(self.simulation.max_move_seconds)
            .max(self.simulation.min_move_seconds);
        let steps = ((seconds / MOVE_TICK.as_secs_f64()) as u64).max(1);

        let empty = |file: &MediaFile| MediaFile {
            path: file.path.clone(),
            size: 0,
        };
        create_files(&to, &files.iter().map(empty).collect::<Vec<_>>())?;
        for step in 1..=steps {
            thread::sleep(MOVE_TICK);
            for file in files {
                OpenOptions::new()
                    .write(true)
                    .open(to.join(&file.path))
                    .and_then(|copy| copy.set_len(file.size * step / steps))
                    .with_context(context)?;
            }
        }
        fs::remove_dir_all(from).with_context(context)
    }

    /// Coldarr's history, with every item that says when it was moved recorded as
    /// moved from the hot tier onto the tier it sits on now.
    pub fn history(&self, tiers: &[Tier]) -> Result<Vec<Moved>> {
        let tier_of = |root: &Path| tiers.iter().find(|t| t.paths.iter().any(|p| p == root));
        let state = self.state();
        let mut items: Vec<(Timestamp, &Item)> = state
            .items
            .iter()
            .filter_map(|item| Some((item.moved?, item)))
            .collect();
        items.sort_by_key(|(moved, _)| *moved);

        let mut history = Vec::new();
        for (moved, item) in items {
            let ItemSpec {
                title, root, size, ..
            } = &item.spec;
            let Some(to) = tier_of(root).filter(|tier| tier.role == "cold") else {
                bail!("{title:?} was moved, but {} is not cold", root.display());
            };
            // Whichever hot path its app's still-hot items use.
            let (from, from_path) = state
                .items(item.app)
                .find_map(|other| {
                    let tier = tier_of(&other.spec.root).filter(|tier| tier.role == "hot")?;
                    Some((tier, &other.spec.root))
                })
                .with_context(|| format!("{title:?} was moved, but nothing is still hot"))?;
            history.push(Moved {
                arr_app: item.app,
                item_id: item.id,
                title: title.clone(),
                from_tier: from.name.clone(),
                from_path: from_path.clone(),
                to_tier: to.name.clone(),
                to_path: root.clone(),
                size_bytes: *size,
                moved_at: moved.to_string(),
            });
        }
        Ok(history)
    }
}

fn days_ago(now: Timestamp, days: f64) -> Result<Timestamp> {
    let second = now.as_second() - (days * 86400.0) as i64;
    // To the minute.
    Ok(Timestamp::from_second(second - second.rem_euclid(60))?)
}

/// Creates a folder with `files` in it, none of them with any content.
fn create_files(folder: &Path, files: &[MediaFile]) -> Result<()> {
    fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;
    for file in files {
        let path = folder.join(&file.path);
        path.parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| File::create(&path)?.set_len(file.size))
            .with_context(|| format!("creating {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A hot and a cold drive for the library, and an SSD and seed storage for
    /// downloads. They're plain folders under `base`, not mounted.
    pub fn library(base: &Path, contents: &str) -> (Arc<Library>, Vec<Tier>) {
        let fixture = "
versions: {radarr: '6', sonarr: '4', jellyfin: '10', qbittorrent: v5}
simulation: {min_move_seconds: 0.25, max_move_seconds: 0.25}
drives:
  - {name: hot, mount: BASE/hot, size: 1TB, used_percent: 50}
  - {name: cold, mount: BASE/cold, size: 1TB, used_percent: 50}
  - {name: ssd, mount: BASE/downloads, size: 1TB, used_percent: 50}
  - {name: seed, mount: BASE/seed, size: 1TB, used_percent: 50}
";
        let tiers = "
- {name: Hot, role: hot, paths: [BASE/hot/movies, BASE/hot/tv]}
- {name: Cold, role: cold, paths: [BASE/cold/movies, BASE/cold/tv]}
- {name: SSD, domain: downloads, role: hot, paths: [BASE/downloads]}
- {name: Seed, domain: downloads, role: cold, paths: [BASE/seed]}
";
        let base = base.to_str().unwrap();
        let fixture = (fixture.to_string() + contents).replace("BASE", base);
        let fixture: Fixture = serde_saphyr::from_str(&fixture).unwrap();
        let tiers: Vec<Tier> = serde_saphyr::from_str(&tiers.replace("BASE", base)).unwrap();
        let drives = fixture.drives.iter().map(Drive::new).collect();
        let library = Library::new(&fixture, &tiers, drives, Timestamp::now()).unwrap();
        library.create_root_folders().unwrap();
        library.seed(&fixture.orphans).unwrap();
        (Arc::new(library), tiers)
    }

    /// Waits for something a move brings about.
    pub fn wait(library: &Library, done: impl Fn(&State) -> bool) {
        for _ in 0..1000 {
            if done(&library.state()) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("the move did not finish");
    }

    #[test]
    fn items_are_named_the_way_the_apps_do() {
        let base = tempfile::tempdir().unwrap();
        let (library, _) = library(
            base.path(),
            "
movies:
  - {title: Up the Clock Tower!, year: 1923, root: BASE/hot/movies, size: 1001, profile: Ultra-HD}
  - {title: Announced, year: 2030, root: BASE/hot/movies, status: announced}
series:
  - {title: 'Rex Orion, Space Marshal', year: 1954, root: BASE/hot/tv, size: 1001, seasons: 2}
",
        );
        let state = library.state();
        let [film, announced, show] = &state.items[..] else {
            panic!("three items");
        };
        assert_eq!(film.slug(), "up-the-clock-tower-1923");
        assert_eq!(film.status(), "released");
        assert_eq!(film.files().len(), 1);
        let path = film.path().join(&film.files()[0].path);
        assert!(path.ends_with(
            "hot/movies/Up the Clock Tower! (1923)/Up the Clock Tower! (1923) [Remux-2160p].mkv"
        ));
        assert_eq!(fs::metadata(path).unwrap().len(), 1001);

        assert_eq!(announced.status(), "announced");
        assert!(!announced.has_file() && announced.path().is_dir());

        assert_eq!(show.slug(), "rex-orion-space-marshal-1954");
        assert_eq!(show.status(), "ended");
        let files = show.files();
        assert_eq!(files.len(), 16);
        assert_eq!(files.iter().map(|f| f.size).sum::<u64>(), 1001);
        assert_eq!(
            files[8].path,
            "Season 02/Rex Orion, Space Marshal - S02E01 [Bluray-1080p].mkv"
        );
        assert_eq!(library.profiles, ["HD-1080p", "Ultra-HD"]);
    }

    #[test]
    fn history_says_which_tiers_an_item_moved_between() {
        let base = tempfile::tempdir().unwrap();
        let (library, tiers) = library(
            base.path(),
            "
movies:
  - {title: Hedgerow, year: 2008, root: BASE/hot/movies, size: 5}
  - {title: Contraband, year: 1953, root: BASE/cold/movies, size: 6, moved_days_ago: 3}
  - {title: Pier 12, year: 1949, root: BASE/cold/movies, size: 7, moved_days_ago: 9}
",
        );
        let history = library.history(&tiers).unwrap();
        let titles: Vec<_> = history.iter().map(|m| m.title.as_str()).collect();
        assert_eq!(titles, ["Pier 12", "Contraband"], "oldest first");
        let record = serde_json::to_value(&history[0]).unwrap();
        assert_eq!(record["arr_app"], "radarr");
        assert_eq!(record["item_id"], 3);
        assert_eq!(record["from_tier"], "Hot");
        assert_eq!(record["to_tier"], "Cold");
        assert_eq!(record["size_bytes"], 7);
        assert!(record["moved_at"].as_str().unwrap().ends_with(":00Z"));

        library.state().items[0].spec.root = base.path().join("cold/movies");
        assert!(library.history(&tiers).is_err(), "nothing is hot");
        library.state().items[1].spec.root = base.path().join("hot/movies");
        assert!(library.history(&tiers).is_err(), "it isn't on cold");
    }

    #[test]
    fn a_move_on_one_drive_is_a_rename() {
        let base = tempfile::tempdir().unwrap();
        let (library, _) = library(base.path(), "");
        let from = base.path().join("hot/movies/Hedgerow (2008)");
        fs::create_dir(&from).unwrap();
        fs::write(from.join("extra.nfo"), "x").unwrap();
        library
            .relocate(&from, &base.path().join("hot/tv"), &[])
            .unwrap();
        assert!(!from.exists());
        assert!(
            base.path()
                .join("hot/tv/Hedgerow (2008)/extra.nfo")
                .is_file()
        );
    }
}
