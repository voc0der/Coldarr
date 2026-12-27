use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use anyhow::{Error, anyhow};

use super::Engine;
use crate::errors;
use crate::jellyfin::{self, AddedDates, MovedItem};
use crate::mover::{MoveReporter, RunEntry};
use crate::paths;
use crate::planner::{MoveEntry, Plan};

/// One apply run's Jellyfin work, done item by item as each move lands rather than once
/// the run is over. It holds the date added of everything the plan moves, taken before
/// the first move, and is the mover's [`MoveReporter`]: when a move is confirmed landed,
/// it reports the paths to Jellyfin, then in the background waits for Jellyfin to index
/// the item at its new path, puts the item's dates back and refreshes it, while the next
/// move runs. If Coldarr stops part way through a run, only items still waiting on
/// Jellyfin miss that.
pub struct JellyfinFollowUp {
    jellyfin: Arc<jellyfin::Client>,
    added: HashMap<String, AddedDates>,
    /// Each follow-up started, by landed path.
    running: Mutex<HashMap<String, JoinHandle<anyhow::Result<()>>>>,
}

impl JellyfinFollowUp {
    /// The dates recorded for the folder an item moved from.
    fn dates_for(&self, old_path: &str) -> AddedDates {
        self.added
            .get(&paths::clean(old_path))
            .cloned()
            .unwrap_or_default()
    }

    /// Blocks until every follow-up started so far has finished, and returns their
    /// results by landed path.
    fn wait(&self) -> HashMap<String, anyhow::Result<()>> {
        let running = std::mem::take(&mut *self.running.lock().unwrap());
        let finish = |(path, thread): (String, JoinHandle<_>)| {
            let stopped = |_| {
                Err(anyhow!(
                    "the Jellyfin follow-up of {path} stopped unexpectedly"
                ))
            };
            let result = thread.join().unwrap_or_else(stopped);
            (path, result)
        };
        running.into_iter().map(finish).collect()
    }
}

impl MoveReporter for JellyfinFollowUp {
    /// A failed report is returned, which leaves the item for
    /// [`Engine::notify_jellyfin_moved`] to report and follow up after the run; a
    /// successful one starts the item's follow-up.
    fn report_moved(&self, old_path: &str, new_path: &str) -> anyhow::Result<()> {
        let items = [MovedItem {
            title: paths::base(new_path),
            old_path: old_path.to_string(),
            new_path: new_path.to_string(),
            added_dates: self.dates_for(old_path),
        }];
        self.jellyfin.report_moved(&items)?;
        let jellyfin = self.jellyfin.clone();
        let follow_up = thread::spawn(move || jellyfin.resolve_and_refresh(&items));
        self.running
            .lock()
            .unwrap()
            .insert(paths::clean(new_path), follow_up);
        Ok(())
    }
}

impl Engine {
    /// Records the date Jellyfin shows as added for every movie and episode the plan is
    /// about to move, and returns the follow-up to hand to [`Engine::arr_mover`] and
    /// [`Engine::notify_jellyfin_moved`]. `None` when Jellyfin isn't configured.
    ///
    /// Call it before the run starts. Jellyfin deletes each old item, and the old date
    /// with it, as soon as it rescans the folder that item's move vacated.
    ///
    /// An error means some dates couldn't be read, and those items will show up under
    /// Recently Added again. That's no reason to hold the run back, so the follow-up
    /// comes back with whatever was read, for callers to log the error.
    pub fn start_jellyfin_follow_up(
        &self,
        plan: &Plan,
    ) -> (Option<Arc<JellyfinFollowUp>>, anyhow::Result<()>) {
        let Some(jellyfin) = &self.jellyfin else {
            return (None, Ok(()));
        };
        let (added, result) = if plan.entries.is_empty() {
            (HashMap::new(), Ok(()))
        } else {
            let folders = plan.entries.iter().map(|entry| entry.item.path.as_str());
            jellyfin.snapshot_added_dates(&folders.collect::<Vec<_>>())
        };
        let follow_up = JellyfinFollowUp {
            jellyfin: jellyfin.clone(),
            added,
            running: Mutex::default(),
        };
        (Some(Arc::new(follow_up)), result)
    }

    /// Finishes the Jellyfin side of a completed apply run. Does nothing when Jellyfin
    /// isn't configured.
    ///
    /// Most of it is already done: `follow_up` has been putting back each moved item's
    /// date added and refreshing its artwork as each move landed. This waits for the last
    /// of those, then does the same in one batch for any moved item that never got a
    /// follow-up - its report to Jellyfin failed, or no follow-up was passed.
    ///
    /// Per-item targeting is the point: a whole-library scan runs in Jellyfin's "Default"
    /// refresh mode, which only fills in artwork it thinks is missing and so cannot
    /// displace image records still pointing into the tier an item just left (see
    /// [`jellyfin::Client::refresh_item`]). The scan survives only as the fallback for
    /// items whose new path couldn't be resolved - better than nothing, but it is not the
    /// fix.
    pub fn notify_jellyfin_moved<'a>(
        &self,
        moved: impl IntoIterator<Item = &'a RunEntry<MoveEntry>>,
        follow_up: Option<&JellyfinFollowUp>,
    ) -> anyhow::Result<()> {
        let Some(jellyfin) = &self.jellyfin else {
            return Ok(());
        };
        let mut followed_up = follow_up.map(JellyfinFollowUp::wait).unwrap_or_default();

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
                added_dates: follow_up
                    .map(|f| f.dates_for(&item.path))
                    .unwrap_or_default(),
            };
            if !m.reported {
                unreported.push(moved.clone());
            }
            items.push(moved);
        }

        // Strictly the items the run couldn't report as they landed - Jellyfin wasn't
        // configured when the move ran, or the report failed. Reporting the rest a second
        // time would restart Jellyfin's debounce on paths it already has queued, pushing
        // back the very rescans this is waiting on.
        if !unreported.is_empty() {
            // Discarded deliberately, not overlooked: resolving below is what actually
            // establishes the item exists, so a missed hint costs only a head start, and
            // the client has already logged the failing request itself. Surfacing it here
            // would turn a run that then refreshed everything fine into a reported
            // failure.
            let _ = jellyfin.report_moved(&unreported);
        }

        failures.extend(jellyfin.resolve_and_refresh(&items).err());
        if !unresolved.is_empty() {
            failures.push(anyhow!(
                "no landed path recorded for {}",
                unresolved.join(", ")
            ));
        }
        let Err(failure) = errors::join(failures) else {
            return Ok(());
        };
        Err(match jellyfin.refresh_library() {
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

    #[test]
    fn a_follow_up_that_panics_is_a_failed_one() {
        let panics = thread::spawn(|| panic!("on purpose"));
        let follow_up = JellyfinFollowUp {
            jellyfin: Arc::new(jellyfin::Client::new("http://localhost", "key")),
            added: HashMap::new(),
            running: Mutex::new([("/cold/A".to_string(), panics)].into()),
        };
        let results = follow_up.wait();
        let err = results["/cold/A"].as_ref().unwrap_err();
        assert!(err.to_string().contains("/cold/A stopped unexpectedly"));
    }
}
