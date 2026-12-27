//! Re-checking moved items' sizes, to catch transfers left half-done by a crash.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, bail};
use askama::Template;

use super::filters;
use super::history::PAGE_SIZE;
use crate::arrapi::ItemSize;
use crate::engine::Engine;
use crate::fsutil::each_file;
use crate::history::Record;
use crate::model::ArrApp;
use crate::parallel;

/// A check of some records, running in the background or finished.
pub(super) struct Verify {
    /// A quick check trusts the size Radarr/Sonarr has in its own database: one request,
    /// but only as fresh as their last look at the file. A complete one has them rescan the
    /// folder first, then adds up the media files on disk itself rather than trusting any
    /// cached value: slower, but exactly what's physically there right now.
    complete: bool,
    state: Mutex<State>,
}

struct State {
    done: bool,
    entries: Vec<Entry>,
}

/// One record's check. A record only holds the tier paths a move used, not the item's own
/// folder, so the only reliable way to find its current size is to ask the app that owns it,
/// by the ID it's recorded with - not to guess a folder name from the title.
#[derive(Clone)]
struct Entry {
    record: Record,
    outcome: Outcome,
}

#[derive(Clone)]
enum Outcome {
    Checking,
    Failed(String),
    /// It's no longer in Radarr/Sonarr, so there's nothing to compare.
    Gone,
    Measured(Measured),
}

#[derive(Clone)]
struct Measured {
    /// What the verdict goes by: the size Radarr/Sonarr has on record in a quick check, or
    /// the bytes found on disk in a complete one.
    size: i64,
    /// A complete check also has Radarr/Sonarr's own size, freshly rescanned, so it shows
    /// when what they believe isn't what's there.
    arr_size: Option<i64>,
    /// Something to say about a check that worked all the same.
    note: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Verdict {
    Match,
    Grew,
    Shrank,
}

/// How far apart sizes may be and still match: about what the pages' one decimal of GB can
/// show, so that a few bytes don't look alarming, while a real mismatch still does.
const TOLERANCE_BYTES: i64 = 64 << 20;

impl Verdict {
    fn of(size: i64, recorded: i64) -> Verdict {
        if size.abs_diff(recorded) <= TOLERANCE_BYTES.unsigned_abs() {
            Verdict::Match
        } else if size > recorded {
            Verdict::Grew
        } else {
            Verdict::Shrank
        }
    }
}

impl Entry {
    fn verdict(&self) -> Option<Verdict> {
        match &self.outcome {
            Outcome::Measured(measured) => Some(Verdict::of(measured.size, self.record.size_bytes)),
            _ => None,
        }
    }

    fn note(&self) -> String {
        let (note, about) = match &self.outcome {
            Outcome::Gone => {
                return format!(
                    "no longer found in {} - may have been deleted or replaced since",
                    self.record.arr_app
                );
            }
            Outcome::Measured(measured) => (measured.note.as_deref(), self.verdict()),
            _ => (None, None),
        };
        let about = match about {
            Some(Verdict::Grew) => Some(
                "larger than when moved - codec upgrades are risky in cold storage, worth a look",
            ),
            Some(Verdict::Shrank) => Some(
                "smaller than when moved - often just a re-compress or trimmed season, but also how a crash-interrupted transfer looks",
            ),
            _ => None,
        };
        let notes: Vec<&str> = note.into_iter().chain(about).collect();
        notes.join(" - ")
    }
}

impl Verify {
    /// Starts checking every record at once. Unlike moves, there's no need to take turns
    /// per volume: these are light lookups, and disk reads at most.
    pub fn start(engine: Arc<Engine>, records: Vec<Record>, complete: bool) -> Arc<Verify> {
        let entry = |record: &Record| Entry {
            record: record.clone(),
            outcome: Outcome::Checking,
        };
        let entries: Vec<Entry> = records.iter().map(entry).collect();
        let verify = Arc::new(Verify {
            complete,
            state: Mutex::new(State {
                done: false,
                entries,
            }),
        });

        let end = End(verify.clone());
        std::thread::spawn(move || {
            let records: Vec<(usize, Record)> = records.into_iter().enumerate().collect();
            parallel::map(&records, PAGE_SIZE, |(index, record)| {
                let outcome = check(&engine, record, end.0.complete);
                let outcome = outcome.unwrap_or_else(|err| Outcome::Failed(format!("{err:#}")));
                end.0.state.lock().unwrap().entries[*index].outcome = outcome;
            });
        });
        verify
    }

    pub fn done(&self) -> bool {
        self.state.lock().unwrap().done
    }

    pub fn status(&self) -> Status {
        let state = self.state.lock().unwrap();
        let count = |verdicts: &[Verdict]| {
            let verdicts = |entry: &&Entry| entry.verdict().is_some_and(|v| verdicts.contains(&v));
            state.entries.iter().filter(verdicts).count()
        };
        Status {
            running: !state.done,
            complete: self.complete,
            matched: count(&[Verdict::Match]),
            mismatched: count(&[Verdict::Grew, Verdict::Shrank]),
            entries: state.entries.clone(),
        }
    }
}

/// Finishes the check however its thread ends.
struct End(Arc<Verify>);

impl Drop for End {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().done = true;
    }
}

fn check(engine: &Engine, record: &Record, complete: bool) -> anyhow::Result<Outcome> {
    type Ask<'a, T> = Box<dyn Fn() -> anyhow::Result<T> + 'a>;
    let id = record.item_id;
    let (look, rescan): (Ask<Option<ItemSize>>, Ask<()>) =
        match (record.arr_app, &engine.radarr, &engine.sonarr) {
            (ArrApp::Radarr, Some(radarr), _) => (
                Box::new(move || radarr.movie_size(id)),
                Box::new(move || radarr.rescan_movie(id)),
            ),
            (ArrApp::Sonarr, _, Some(sonarr)) => (
                Box::new(move || sonarr.series_size(id)),
                Box::new(move || sonarr.rescan_series(id)),
            ),
            (app, ..) => bail!("{app} is not configured"),
        };
    let Some(mut item) = look()? else {
        return Ok(Outcome::Gone);
    };
    if !complete {
        let measured = Measured {
            size: item.size_bytes,
            arr_size: None,
            note: None,
        };
        return Ok(Outcome::Measured(measured));
    }

    // Best effort: what's on disk is authoritative whether this works, fails or times out.
    let note = match rescan() {
        Err(err) => Some(format!(
            "rescan request failed ({err:#}) - checked the files on disk anyway"
        )),
        Ok(()) => {
            item = look().ok().flatten().unwrap_or(item);
            None
        }
    };
    let size = media_size(&item.path).with_context(|| format!("walking {}", item.path))?;
    Ok(Outcome::Measured(Measured {
        size,
        arr_size: Some(item.size_bytes),
        note,
    }))
}

/// The extensions Radarr and Sonarr recognize as a media file (see MediaFileExtensions.cs in
/// their source). Their sizes only ever count these, never the posters, .nfo files and
/// subtitles in the same folder, so counting the same ones keeps the comparison fair.
#[rustfmt::skip]
const MEDIA_EXTENSIONS: [&str; 47] = [
    "webm", "m4v", "3gp", "nsv", "ty", "strm", "rm", "rmvb", "m3u", "ifo", "mov", "qt",
    "divx", "xvid", "bivx", "nrg", "pva", "wmv", "asf", "asx", "ogm", "ogv", "m2v", "avi",
    "bin", "dat", "dvr-ms", "mpg", "mpeg", "mp4", "avc", "vp3", "svq3", "nuv", "viv", "dv",
    "fli", "flv", "wpl", "img", "iso", "vob", "mkv", "mk3d", "ts", "wtv",
    "m2ts",
];

/// The size of every media file in a folder: what an item really takes up, whatever
/// Radarr/Sonarr's database says.
fn media_size(folder: &str) -> anyhow::Result<i64> {
    let mut total = 0;
    each_file(Path::new(folder), &mut |path, info| {
        let extension = path.extension().unwrap_or_default().to_ascii_lowercase();
        if MEDIA_EXTENSIONS.iter().any(|&known| extension == known) {
            total += i64::try_from(info.len()).unwrap_or(i64::MAX);
        }
        true
    })?;
    Ok(total)
}

/// A check as its page shows it, polling for updates while it runs.
#[derive(Template)]
#[template(path = "partials/verify_status.html")]
pub(super) struct Status {
    running: bool,
    complete: bool,
    matched: usize,
    mismatched: usize,
    entries: Vec<Entry>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_differences_still_match() {
        let recorded = 10 << 30;
        for (size, want) in [
            (recorded, Verdict::Match),
            (recorded + TOLERANCE_BYTES, Verdict::Match),
            (recorded - TOLERANCE_BYTES, Verdict::Match),
            (recorded + TOLERANCE_BYTES + 1, Verdict::Grew),
            (recorded - TOLERANCE_BYTES - 1, Verdict::Shrank),
        ] {
            assert_eq!(Verdict::of(size, recorded), want, "{size}");
        }
    }

    /// A file that's there but can't be looked at would quietly make the total too small,
    /// and the item look like it shrank.
    #[test]
    fn an_unreadable_folder_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Movie A");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("Movie A.mkv"), "x").unwrap();
        assert_eq!(media_size(folder.to_str().unwrap()).unwrap(), 1);

        let allow = |mode| {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        // Listable, but nothing in it can be opened.
        allow(0o400);
        // Root can look anyway.
        let root = std::fs::metadata(folder.join("Movie A.mkv")).is_ok();
        assert!(root || media_size(folder.to_str().unwrap()).is_err());
        allow(0o700);
    }
}
