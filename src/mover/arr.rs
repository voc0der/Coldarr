use std::sync::Arc;

use anyhow::{Error, anyhow};

use super::{Entry, Executor, Landing, RequestError};
use crate::arrapi::{ItemSize, RadarrClient, SonarrClient, StatusError};
use crate::history;
use crate::logf;
use crate::model::ArrApp;
use crate::paths;
use crate::planner::MoveEntry;
use crate::time::Time;

/// Told where an item landed the moment its move is confirmed, so a downstream
/// consumer of the library (in practice Jellyfin) can begin re-indexing it while
/// the rest of the run is still moving. The mover depends on this narrow trait
/// rather than on the jellyfin module directly: telling a consumer where media
/// went is a courtesy to something downstream, not part of executing a plan, and
/// nothing here should be able to fail a move.
pub trait MoveReporter: Send + Sync {
    /// Names the folder the item vacated and the folder it now occupies, both as
    /// the owning Arr app reports them. An error is advisory - the item is simply
    /// left for the caller to report again at the end of the run (see
    /// [`super::RunEntry::reported`]).
    fn report_moved(&self, old_path: &str, new_path: &str) -> anyhow::Result<()>;
}

/// Carries out library moves through Radarr/Sonarr's bulk-move APIs.
pub struct ArrMover {
    pub radarr: Option<Arc<RadarrClient>>,
    pub sonarr: Option<Arc<SonarrClient>>,
    pub history: Arc<history::Store>,
    /// When set, is handed each item's new location as soon as that move is
    /// confirmed landed. `None` disables mid-run reporting entirely, which is not
    /// a failure: every move still ends up reported by whatever runs after the
    /// plan finishes.
    pub reporter: Option<Arc<dyn MoveReporter>>,
}

impl Entry for MoveEntry {
    fn title(&self) -> &str {
        &self.item.title
    }

    fn size_bytes(&self) -> i64 {
        self.item.size_bytes
    }

    fn destination(&self) -> &str {
        &self.to_path
    }

    fn phase(&self) -> usize {
        self.phase
    }

    fn max_used_percent(&self) -> f64 {
        self.max_used_percent
    }
}

fn not_connected(app: ArrApp) -> Error {
    anyhow!("{app} isn't connected")
}

impl Executor<MoveEntry> for ArrMover {
    fn request(&self, entry: &MoveEntry) -> Result<(), RequestError> {
        let ids = [entry.item.id];
        let sent = match entry.item.arr_app {
            ArrApp::Radarr => self
                .radarr
                .as_ref()
                .map(|c| c.move_movies(&ids, &entry.to_path)),
            ArrApp::Sonarr => self
                .sonarr
                .as_ref()
                .map(|c| c.move_series(&ids, &entry.to_path)),
        };
        match sent {
            None => Err(RequestError::Rejected(not_connected(entry.item.arr_app))),
            Some(Ok(())) => Ok(()),
            // A concrete non-2xx response means Arr rejected the command, so no
            // transfer from it is running. Transport and response-decoding
            // failures are ambiguous: Arr may have accepted the move before the
            // response was lost.
            Some(Err(err)) if err.is::<StatusError>() => Err(RequestError::Rejected(err)),
            Some(Err(err)) => Err(RequestError::Unknown(err)),
        }
    }

    /// Asks Radarr/Sonarr to rescan the item's folder - forcing it to recompute
    /// the item's location/size from the real filesystem rather than a
    /// possibly-stale cached value - and checks whether it now considers the item
    /// fully landed: its path under the destination, AND its freshly-rescanned
    /// size actually matching what was planned (see [`size_landed`]). Checking
    /// the path alone isn't enough: Radarr/Sonarr can update an item's recorded
    /// path before the underlying file transfer is completely finished, so a
    /// path-only check can say "landed" while the file is still short.
    fn confirm_landed(&self, entry: &MoveEntry) -> Landing {
        match self.landed_at(entry) {
            Ok(path) => Landing::Landed(path),
            Err(err) => Landing::Unconfirmed(err),
        }
    }

    /// Reports the move downstream, then records it in the history - the cooldown
    /// ledger.
    fn landed(&self, entry: &MoveEntry, landed_path: &str) -> (bool, anyhow::Result<()>) {
        let reported = self.report_moved(entry, landed_path);
        let recorded = self.history.append(history::Record {
            arr_app: entry.item.arr_app,
            item_id: entry.item.id,
            title: entry.item.title.clone(),
            from_tier: entry.from_tier.clone(),
            from_path: entry.from_path.clone(),
            to_tier: entry.to_tier.clone(),
            to_path: entry.to_path.clone(),
            size_bytes: entry.item.size_bytes,
            moved_at: Time::now(),
        });
        let recorded = recorded.map_err(|err| err.context("moved, but recording history failed"));
        (reported, recorded)
    }
}

impl ArrMover {
    /// The item's own folder path as Radarr/Sonarr now reports it, which is the
    /// only authoritative source for where the item actually ended up - see
    /// [`super::RunEntry::landed_path`].
    fn landed_at(&self, entry: &MoveEntry) -> anyhow::Result<String> {
        let id = entry.item.id;
        let app = entry.item.arr_app;
        let (name, size) = match app {
            ArrApp::Radarr => {
                let radarr = self.radarr.as_ref().ok_or_else(|| not_connected(app))?;
                radarr
                    .rescan_movie(id)
                    .map_err(|err| err.context("rescanning movie"))?;
                ("Radarr", radarr.movie_size(id))
            }
            ArrApp::Sonarr => {
                let sonarr = self.sonarr.as_ref().ok_or_else(|| not_connected(app))?;
                sonarr
                    .rescan_series(id)
                    .map_err(|err| err.context("rescanning series"))?;
                ("Sonarr", sonarr.series_size(id))
            }
        };
        let size =
            size.map_err(|err| err.context(format!("reading item from {name} after rescan")))?;
        let Some(ItemSize { path, size_bytes }) = size else {
            anyhow::bail!("{name} no longer reports the item");
        };
        anyhow::ensure!(
            paths::inside(&entry.to_path, &path).is_some(),
            "{name} reports path {path:?}, expected it under {:?}",
            entry.to_path
        );
        anyhow::ensure!(
            size_landed(size_bytes, entry.item.size_bytes),
            "{name} reports {size_bytes} bytes, expected approximately {}",
            entry.item.size_bytes
        );
        Ok(path)
    }

    /// Hands this item's old and new folders to the reporter inline with the move
    /// that just landed, rather than leaving every item in the run to be reported
    /// in one batch at the end, and returns whether that succeeded.
    ///
    /// Timing is the whole point. A consumer's indexing work is slow and starts
    /// late - Jellyfin sits on a reported path for a minute before touching it,
    /// then re-validates the entire containing library root - so a batch
    /// delivered after the last move means all of that begins from a standstill,
    /// with nothing left to overlap it. Delivered here it runs against the
    /// remaining moves, which take minutes to hours apiece.
    ///
    /// Synchronous, not handed to a thread: this is one small POST to a service
    /// the run is going to poll anyway, bounded by that client's own timeout,
    /// which is nothing beside the transfer it follows. Waiting for it is also
    /// what makes the result trustworthy enough to record, so the end-of-run pass
    /// can pick up precisely the items still needing a report instead of
    /// re-reporting everything and resetting their debounce.
    ///
    /// Never fatal, and deliberately not reflected in the entry's status: a
    /// consumer being unreachable says nothing about whether the media moved,
    /// which Radarr/Sonarr already confirmed.
    fn report_moved(&self, entry: &MoveEntry, landed_path: &str) -> bool {
        let Some(reporter) = &self.reporter else {
            return false;
        };
        let reported = reporter.report_moved(&entry.item.path, landed_path);
        if let Err(err) = &reported {
            logf!(
                "mover: reporting {:?} moved to {landed_path} failed, leaving it for the end of the run: {err:#}",
                entry.item.title
            );
        }
        reported.is_ok()
    }
}

/// Whether `got_bytes` - Radarr/Sonarr's freshly-rescanned, real read of the file
/// on disk - is close enough to `want_bytes` (the item's expected size from the
/// plan) to trust the transfer is actually finished, rather than a partial file
/// that merely happens to already sit at the right path. A plain move never
/// legitimately shrinks a file, so anything meaningfully short means it's still
/// copying; a small tolerance absorbs harmless slack (e.g. a filesystem
/// block-size rounding difference between how Coldarr and Radarr/Sonarr each
/// compute "size on disk"), not genuine incompleteness.
///
/// With no usable expected size to compare against, it trusts the rescanned path
/// alone rather than blocking forever on a check that can never be satisfied.
pub fn size_landed(got_bytes: i64, want_bytes: i64) -> bool {
    want_bytes <= 0 || i128::from(got_bytes) >= i128::from(want_bytes) * 99 / 100
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::diskusage::Usage;
    use crate::logging::capture;
    use crate::model::{MediaItem, MediaType};
    use crate::mover::{MoveStatus, Options, RunSnapshot, run};
    use crate::testserver::{Reply, Request, Server};

    const GB: i64 = 1 << 30;

    fn options() -> Options {
        Options {
            settle_check_interval: Duration::from_millis(1),
            settle_stable_checks: 1,
            settle_max_wait: Duration::from_secs(10),
            stat: Arc::new(|_| {
                Ok(Usage {
                    total_bytes: 1 << 40,
                    free_bytes: 1 << 40,
                    ..Usage::default()
                })
            }),
            ..Options::default()
        }
    }

    fn entry(app: ArrApp, id: i64, title: &str) -> MoveEntry {
        MoveEntry {
            item: MediaItem {
                arr_app: app,
                id,
                media_type: MediaType::Movie,
                title: title.into(),
                path: format!("/hot/{title}"),
                size_bytes: GB,
                ..MediaItem::default()
            },
            from_tier: "hot".into(),
            from_role: crate::model::TierRole::Hot,
            from_path: "/hot".into(),
            to_tier: "cold".into(),
            to_path: "/cold".into(),
            phase: 0,
            max_used_percent: 95.0,
            score: 0.0,
            reasons: Vec::new(),
        }
    }

    /// An Arr app whose items sit in /cold once a move has been asked for. `look`
    /// answers first, where it returns something.
    fn arr(look: impl Fn(&Request) -> Option<Reply> + Send + Sync + 'static) -> Server {
        Server::new(move |r| {
            if let Some(reply) = look(r) {
                return reply;
            }
            let id = r.path.rsplit('/').next().unwrap().to_string();
            match r.path.as_str() {
                "/api/v3/movie/editor" | "/api/v3/series/editor" => Reply::ok(""),
                p if p.starts_with("/api/v3/command") => {
                    Reply::json(&json!({"id": 1, "status": "completed"}))
                }
                p if p.starts_with("/api/v3/movie/") => Reply::json(
                    &json!({"id": 1, "path": format!("/cold/Movie {id}"), "sizeOnDisk": GB}),
                ),
                // A series.
                _ => Reply::json(&json!({
                    "id": 1, "path": format!("/cold/Show {id}"), "statistics": {"sizeOnDisk": GB},
                })),
            }
        })
    }

    struct Setup {
        dir: tempfile::TempDir,
        mover: ArrMover,
    }

    fn setup(server: &Server) -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let history = format!("{}/state/history.json", dir.path().display());
        Setup {
            mover: ArrMover {
                radarr: Some(Arc::new(RadarrClient::new(&server.url, "key"))),
                sonarr: Some(Arc::new(SonarrClient::new(&server.url, "key"))),
                history: Arc::new(history::Store::load(&history).unwrap()),
                reporter: None,
            },
            dir,
        }
    }

    fn apply(mover: ArrMover, entries: &[MoveEntry]) -> RunSnapshot<MoveEntry> {
        run(mover, entries, &BTreeMap::new(), options()).wait()
    }

    #[test]
    fn moves_through_the_owning_app_and_records_it() {
        let server = arr(|_| None);
        let setup = setup(&server);
        let history = Arc::clone(&setup.mover.history);
        let entries = [entry(ArrApp::Radarr, 5, "A"), entry(ArrApp::Sonarr, 7, "B")];
        let done = apply(setup.mover, &entries);
        assert_eq!(done.moved().count(), 2, "{done:?}");
        let landed: Vec<_> = done
            .entries
            .iter()
            .map(|e| e.landed_path.as_deref())
            .collect();
        assert_eq!(landed, [Some("/cold/Movie 5"), Some("/cold/Show 7")]);
        assert!(done.entries.iter().all(|e| !e.reported));

        assert_eq!(
            server.requests_to("/api/v3/movie/editor")[0].json(),
            json!({"movieIds": [5], "rootFolderPath": "/cold", "moveFiles": true})
        );
        assert_eq!(
            server.requests_to("/api/v3/series/editor")[0].json(),
            json!({"seriesIds": [7], "rootFolderPath": "/cold", "moveFiles": true})
        );
        let recorded = history.all();
        assert_eq!(recorded.len(), 2);
        let series = recorded
            .iter()
            .find(|r| r.arr_app == ArrApp::Sonarr)
            .unwrap();
        assert_eq!(
            (series.item_id, series.title.as_str(), series.size_bytes),
            (7, "B", GB)
        );
        assert_eq!(
            (series.from_tier.as_str(), series.from_path.as_str()),
            ("hot", "/hot")
        );
        assert_eq!(
            (series.to_tier.as_str(), series.to_path.as_str()),
            ("cold", "/cold")
        );
    }

    /// Checking the path alone isn't enough: here Radarr already reports the item
    /// at its destination while the file is still far short of its size.
    #[test]
    fn a_short_file_at_the_right_path_has_not_landed() {
        let sizes = Mutex::new(vec![GB, 10, 10]);
        let server = arr(move |r| {
            (r.path == "/api/v3/movie/1").then(|| {
                let mut sizes = sizes.lock().unwrap();
                let size = if sizes.len() > 1 {
                    sizes.pop().unwrap()
                } else {
                    sizes[0]
                };
                Reply::json(&json!({"id": 1, "path": "/cold/A", "sizeOnDisk": size}))
            })
        });
        let done = apply(setup(&server).mover, &[entry(ArrApp::Radarr, 1, "A")]);
        assert_eq!(done.moved().count(), 1);
        assert_eq!(server.requests_to("/api/v3/movie/1").len(), 3);
    }

    #[test]
    fn landed_sizes_allow_a_little_slack() {
        assert!(size_landed(1000, 1000) && size_landed(990, 1000) && size_landed(2000, 1000));
        assert!(!size_landed(989, 1000));
        assert!(
            size_landed(0, 0) && size_landed(0, -1),
            "no size to compare with"
        );
        assert!(size_landed(i64::MAX, i64::MAX) && !size_landed(1, i64::MAX));
    }

    /// When a landing can never be confirmed, the failure an operator reads says
    /// why the last confirmation attempt failed, not just that time ran out.
    #[test]
    fn a_timeout_names_the_last_confirmation_failure() {
        let error = |path: &'static str, reply: fn() -> Reply| {
            move |r: &Request| (r.path == path).then(reply)
        };
        type Look = Box<dyn Fn(&Request) -> Option<Reply> + Send + Sync>;
        let cases: [(ArrApp, Look, &str); 6] = [
            (
                ArrApp::Radarr,
                Box::new(error("/api/v3/command", || Reply::status(503, "busy"))),
                "rescanning movie: ",
            ),
            (
                ArrApp::Sonarr,
                Box::new(error("/api/v3/command", || Reply::status(503, "busy"))),
                "rescanning series: ",
            ),
            (
                ArrApp::Radarr,
                Box::new(error("/api/v3/movie/1", || Reply::status(500, "boom"))),
                "reading item from Radarr after rescan: ",
            ),
            (
                ArrApp::Sonarr,
                Box::new(error("/api/v3/series/1", Reply::not_found)),
                "Sonarr no longer reports the item",
            ),
            (
                ArrApp::Radarr,
                Box::new(error("/api/v3/movie/1", || {
                    Reply::json(&json!({"id": 1, "path": "/hot/A", "sizeOnDisk": GB}))
                })),
                r#"Radarr reports path "/hot/A", expected it under "/cold""#,
            ),
            (
                ArrApp::Radarr,
                Box::new(error("/api/v3/movie/1", || {
                    Reply::json(&json!({"id": 1, "path": "/cold/A", "sizeOnDisk": 3}))
                })),
                "Radarr reports 3 bytes, expected approximately 1073741824",
            ),
        ];
        for (app, look, reason) in cases {
            let server = arr(look);
            let setup = setup(&server);
            let history = Arc::clone(&setup.mover.history);
            let options = Options {
                settle_max_wait: Duration::from_millis(100),
                ..options()
            };
            let entries = [entry(app, 1, "A")];
            let done = run(setup.mover, &entries, &BTreeMap::new(), options).wait();
            let error = &done.entries[0].error;
            let expected =
                format!("could not be confirmed within 100ms: last confirmation failed: {reason}");
            assert!(error.contains(&expected), "{error}");
            assert_eq!(done.entries[0].landed_path, None);
            assert_eq!(history.all(), [], "an unconfirmed move is not recorded");
        }
    }

    /// Only a refusal proves nothing is being written, so only that lets the next
    /// move to the same volume start.
    #[test]
    fn a_refusal_and_a_lost_answer_are_different() {
        let editor = "/api/v3/movie/editor";
        let refuse = |r: &Request| {
            (r.path == "/api/v3/movie/editor" && r.text().contains("[1]"))
                .then(|| Reply::status(500, "move rejected"))
        };
        let server = arr(refuse);
        let entries = [entry(ArrApp::Radarr, 1, "A"), entry(ArrApp::Radarr, 2, "B")];
        let done = apply(setup(&server).mover, &entries);
        assert!(
            done.entries[0].error.contains("unexpected status 500"),
            "{done:?}"
        );
        assert_eq!(done.entries[1].status, MoveStatus::Done);

        let server = arr(move |r| {
            (r.path == editor).then(|| Reply {
                cut_short: 5,
                ..Reply::ok("the answer nobody gets")
            })
        });
        let done = apply(setup(&server).mover, &entries);
        assert_eq!(done.failed().count(), 2);
        assert!(
            done.entries[1].error.contains("may still be running"),
            "{done:?}"
        );
        assert_eq!(server.requests_to(editor).len(), 1);
    }

    #[test]
    fn an_app_that_is_not_connected_moves_nothing() {
        let server = arr(|_| None);
        for app in [ArrApp::Radarr, ArrApp::Sonarr] {
            let mut mover = setup(&server).mover;
            mover.radarr = None;
            mover.sonarr = None;
            let expected = format!("{app} isn't connected");
            let landing = mover.confirm_landed(&entry(app, 1, "A"));
            assert!(matches!(landing, Landing::Unconfirmed(err) if err.to_string() == expected));
            let done = apply(mover, &[entry(app, 1, "A")]);
            assert_eq!(done.entries[0].error, expected);
        }
        assert_eq!(server.requests().len(), 0);
    }

    /// Phase 0 is confirmed at its destination but cannot be recorded, so it is
    /// shown failed. Its capacity change is nevertheless real, and phase 1 must be
    /// allowed to run.
    #[test]
    fn a_history_failure_does_not_block_the_next_phase() {
        let server = arr(|_| None);
        let setup = setup(&server);
        // A file where the history's folder would go.
        std::fs::write(setup.dir.path().join("state"), "").unwrap();
        let mut second = entry(ArrApp::Radarr, 2, "B");
        second.phase = 1;
        let done = apply(setup.mover, &[entry(ArrApp::Radarr, 1, "A"), second]);
        for e in &done.entries {
            assert_eq!(e.status, MoveStatus::Failed);
            assert!(
                e.error.starts_with("moved, but recording history failed: "),
                "{}",
                e.error
            );
            assert!(e.landed_path.is_some());
        }
        assert_eq!(server.requests_to("/api/v3/movie/editor").len(), 2);
    }

    struct Reporter {
        reports: Mutex<Vec<(String, String, usize)>>,
        server: Server,
        fail: bool,
    }

    impl MoveReporter for Reporter {
        fn report_moved(&self, old_path: &str, new_path: &str) -> anyhow::Result<()> {
            let moves = self.server.requests_to("/api/v3/movie/editor").len();
            let report = (old_path.to_string(), new_path.to_string(), moves);
            self.reports.lock().unwrap().push(report);
            anyhow::ensure!(!self.fail, "reporter-unreachable-{}", moves);
            Ok(())
        }
    }

    /// What matters is not merely that every move gets reported, but that each
    /// one is handed over while there are still moves left for that work to
    /// overlap: the first item's report comes before the second one's move is
    /// even asked for.
    #[test]
    fn each_move_is_reported_as_it_lands() {
        for fail in [false, true] {
            let server = arr(|_| None);
            let mut mover = setup(&server).mover;
            let reporter = Arc::new(Reporter {
                reports: Mutex::default(),
                server,
                fail,
            });
            let as_dyn: Arc<dyn MoveReporter> = Arc::<Reporter>::clone(&reporter);
            mover.reporter = Some(as_dyn);
            let entries = [entry(ArrApp::Radarr, 1, "A"), entry(ArrApp::Radarr, 2, "B")];
            let done = apply(mover, &entries);
            // A consumer being unreachable says nothing about whether the media
            // moved - but the entry must not claim to have been reported.
            assert_eq!(done.moved().count(), 2);
            assert!(done.entries.iter().all(|e| e.reported != fail));
            assert_eq!(
                *reporter.reports.lock().unwrap(),
                [
                    ("/hot/A".into(), "/cold/Movie 1".into(), 1),
                    ("/hot/B".into(), "/cold/Movie 2".into(), 2),
                ]
            );
        }
        assert!(capture::contains(
            "\"B\" moved to /cold/Movie 2 failed, leaving it for the end of the run: reporter-unreachable-2"
        ));
    }
}
