use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use anyhow::{Error, anyhow};

use super::Engine;
use crate::errors;
use crate::medialibrary::{MediaLibrary, MovedItem};
use crate::mover::{MoveReporter, RunEntry};
use crate::paths;
use crate::planner::MoveEntry;

/// One apply run's work with the media server, done item by item as each move lands rather than once
/// the run is over. It is the mover's [`MoveReporter`]: when a move is confirmed landed,
/// it reports the paths to the server, then in the background waits for it to index
/// the item at its new path and refreshes it, while the next move runs. If Coldarr stops
/// part way through a run, only items still waiting on the server miss that.
pub struct FollowUp {
    library: Arc<dyn MediaLibrary>,
    /// Each follow-up started, by landed path.
    running: Mutex<HashMap<String, JoinHandle<anyhow::Result<()>>>>,
}

impl FollowUp {
    /// Blocks until every follow-up started so far has finished, and returns their
    /// results by landed path.
    fn wait(&self) -> HashMap<String, anyhow::Result<()>> {
        let running = std::mem::take(&mut *self.running.lock().unwrap());
        let finish = |(path, thread): (String, JoinHandle<_>)| {
            let stopped = |_| Err(anyhow!("the follow-up of {path} stopped unexpectedly"));
            let result = thread.join().unwrap_or_else(stopped);
            (path, result)
        };
        running.into_iter().map(finish).collect()
    }
}

impl MoveReporter for FollowUp {
    /// A failed report is returned, which leaves the item for
    /// [`Engine::finish_follow_up`] to report and follow up after the run; a
    /// successful one starts the item's follow-up.
    fn report_moved(&self, old_path: &str, new_path: &str) -> anyhow::Result<()> {
        let items = [MovedItem {
            title: paths::base(new_path),
            old_path: old_path.to_string(),
            new_path: new_path.to_string(),
        }];
        self.library.report_moved(&items)?;
        let library = self.library.clone();
        let follow_up = thread::spawn(move || library.resolve_and_refresh(&items));
        self.running
            .lock()
            .unwrap()
            .insert(paths::clean(new_path), follow_up);
        Ok(())
    }
}

impl Engine {
    /// The follow-up of one apply run, to hand to [`Engine::arr_mover`] and
    /// [`Engine::finish_follow_up`]. `None` when no media server is connected.
    pub fn start_follow_up(&self) -> Option<Arc<FollowUp>> {
        let library = self.media_library()?.clone();
        Some(Arc::new(FollowUp {
            library,
            running: Mutex::default(),
        }))
    }

    /// Finishes the media server's side of a completed apply run. Does nothing when none is
    /// connected.
    ///
    /// Most of it is already done: `follow_up` has been seeing to each moved item as its
    /// move landed. This waits for the last of those, then does the same in
    /// one batch for any moved item that never got a follow-up - its report to the server
    /// failed, or no follow-up was passed.
    ///
    /// Per-item targeting is the point: Jellyfin runs a whole-library scan in its "Default"
    /// refresh mode, which only fills in artwork it thinks is missing and so cannot
    /// displace image records still pointing into the tier an item just left. The scan survives only as the fallback for
    /// items whose new path couldn't be resolved - better than nothing, but it is not the
    /// fix.
    pub fn finish_follow_up<'a>(
        &self,
        moved: impl IntoIterator<Item = &'a RunEntry<MoveEntry>>,
        follow_up: Option<&FollowUp>,
    ) -> anyhow::Result<()> {
        let Some(library) = self.media_library() else {
            return Ok(());
        };
        let mut followed_up = follow_up.map(FollowUp::wait).unwrap_or_default();

        let mut items = Vec::new();
        let mut unreported = Vec::new();
        let mut unresolved = Vec::new();
        let mut failures: Vec<Error> = Vec::new();
        for m in moved {
            let item = &m.entry.item;
            // A confirmed move always records where it landed; anything else can't be
            // targeted by path and only the library scan can help.
            let Some(landed_path) = &m.landed_path else {
                unresolved.push(item.title.as_str());
                continue;
            };
            if let Some(result) = followed_up.remove(&paths::clean(landed_path)) {
                failures.extend(result.err());
                continue;
            }
            let moved = MovedItem {
                title: item.title.clone(),
                old_path: item.path.clone(),
                new_path: landed_path.clone(),
            };
            if !m.reported {
                unreported.push(moved.clone());
            }
            items.push(moved);
        }

        // Strictly the items the run couldn't report as they landed - the server wasn't
        // configured when the move ran, or the report failed. Reporting the rest a second
        // time would restart Jellyfin's debounce on paths it already has queued, pushing
        // back the very rescans this is waiting on.
        if !unreported.is_empty() {
            // Discarded deliberately, not overlooked: resolving below is what actually
            // establishes the item exists, so a missed hint costs only a head start, and
            // the client has already logged the failing request itself. Surfacing it here
            // would turn a run that then refreshed everything fine into a reported
            // failure.
            let _ = library.report_moved(&unreported);
        }

        failures.extend(library.resolve_and_refresh(&items).err());
        if !unresolved.is_empty() {
            failures.push(anyhow!(
                "no landed path recorded for {}",
                unresolved.join(", ")
            ));
        }
        let Err(failure) = errors::join(failures) else {
            return Ok(());
        };
        Err(match library.refresh_library() {
            Ok(()) => anyhow!("{failure:#}; fell back to a whole-library scan"),
            Err(err) => {
                anyhow!("{failure:#}; whole-library fallback scan also failed: {err:#}")
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jellyfin;

    #[test]
    fn a_follow_up_that_panics_is_a_failed_one() {
        let panics = thread::spawn(|| panic!("on purpose"));
        let follow_up = FollowUp {
            library: Arc::new(jellyfin::Client::new("http://localhost", "key")),
            running: Mutex::new([("/cold/A".to_string(), panics)].into()),
        };
        let results = follow_up.wait();
        let err = results["/cold/A"].as_ref().unwrap_err();
        assert!(err.to_string().contains("/cold/A stopped unexpectedly"));
    }
}
