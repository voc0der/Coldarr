use std::fs;

use jiff::SignedDuration;
use serde_json::json;

use super::fakes::{finished, unfinished};
use super::*;
use crate::config::{RemovalConfig, RemovalMode, SeedingConfig, TrackerOverride};
use crate::diskusage;
use crate::logging::capture;
use crate::scheduler::{Schedule, Unit};
use crate::testserver::Server as Fake;
use crate::time::Time;
use crate::webui::scheduler::Task;

const MOVE: &str = "Move these downloads";
const REMOVE: &str = "Remove these now";

/// A download with this much of its disk left to fetch, enough for the plan to notice.
fn fetching(folder: &str) -> serde_json::Value {
    let left = diskusage::stat(folder).unwrap().total_bytes / 100;
    unfinished("fetching", "Still.Fetching", "manual", folder, left)
}

/// Something qBittorrent is moving that's none of Coldarr's business.
fn moving_elsewhere(qbit: &Qbit, site: &Site) {
    let mut other = finished("zzz", "Elsewhere", "other", &site.at("elsewhere"));
    other["state"] = json!("moving");
    qbit.add(other);
}

/// What a download's folder and category are now.
fn place(qbit: &Qbit, hash: &str) -> (String, String) {
    let torrent = qbit.torrent(hash);
    let field = |name: &str| torrent[name].as_str().unwrap_or_default().to_string();
    (field("save_path"), field("category"))
}

/// What qBittorrent was asked to do, in order.
fn asked(qbit: &Qbit) -> Vec<String> {
    let requests = qbit
        .server
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST");
    requests
        .map(|r| r.path.rsplit('/').next().unwrap().to_string())
        .collect()
}

/// The dry run lists what's ready. Move moves it, really, one at a time - and only once each
/// has landed does it get the seed label.
#[test]
fn downloads_are_planned_then_moved() {
    let (setup, qbit, radarr) = Setup::downloads();
    let (ssd, seed) = (setup.at("ssd"), setup.at("seed"));
    qbit.add(finished("a1", "Linux.ISO", "manual", &ssd));
    qbit.add(finished("b1", "Movie.2020", "movies", &ssd));
    // Seeds the same files as the one before.
    qbit.add(finished("b2", "Movie.2020", "manual", &ssd));
    qbit.add(finished("c1", "Not.Imported", "movies", &ssd));
    radarr.state().imported.insert("b1".into());
    let site = setup.sign_in();
    let page = site.page("/downloads");
    assert_has(&page, &["Linux.ISO", "+1 cross-seed", MOVE, "Held back"]);
    assert_has(
        &page,
        &[
            "Radarr hasn&#39;t imported it yet",
            "move 2 download(s)",
            "7 days ago",
        ],
    );
    assert!(asked(&qbit).is_empty());

    let response = site.post("/downloads/apply", &[]);
    assert_eq!(
        (response.status, location(&response)),
        (StatusCode::SEE_OTHER, "/downloads")
    );
    site.wait_for_downloads();
    for hash in ["a1", "b1", "b2"] {
        assert_eq!(place(&qbit, hash), (seed.clone(), "seed".into()), "{hash}");
    }
    assert_eq!(place(&qbit, "c1"), (ssd.clone(), "movies".into()));
    assert!(fs::exists(format!("{seed}/Linux.ISO/data.bin")).unwrap());
    assert!(!fs::exists(format!("{ssd}/Movie.2020")).unwrap());
    // Those that share files go in one request.
    let want = [
        "setLocation",
        "createCategory",
        "setCategory",
        "setLocation",
        "setCategory",
    ];
    assert_eq!(asked(&qbit), want);

    let page = site.page("/downloads");
    assert_has(
        &page,
        &[
            "Last run",
            "2 moved, 0 failed",
            "Recent activity",
            "Linux.ISO",
        ],
    );
    assert_has(&page, &["Nothing to move"]);
    let response = site.get("/downloads/apply/status/partial");
    assert_eq!(response.headers["hx-refresh"], "true");

    // Clicking again, there's nothing left to do.
    assert_eq!(location(&site.post("/downloads/apply", &[])), "/downloads");
    assert_eq!(asked(&qbit).len(), want.len());
}

/// One already on seed storage without the label - say Coldarr stopped between moving it and
/// that - only gets the label.
#[test]
fn a_download_can_need_only_its_label() {
    let (setup, qbit, _radarr) = Setup::downloads();
    let seed = setup.at("seed");
    qbit.add(finished("a1", "Parked.ISO", "manual", &seed));
    let site = setup.sign_in();
    assert_has(&site.page("/downloads"), &["Relabel only", MOVE]);
    site.post("/downloads/apply", &[]);
    site.wait_for_downloads();
    assert_eq!(place(&qbit, "a1"), (seed, "seed".into()));
    let status = text(&site.get("/downloads/apply/status/partial"));
    assert_has(
        &status,
        &["Relabeled 1 of 1 download(s) already on seed storage."],
    );
}

#[test]
fn nothing_starts_while_a_run_is_going() {
    let (setup, qbit, _radarr) = Setup::downloads();
    qbit.add(finished("a1", "Linux.ISO", "manual", &setup.at("ssd")));
    qbit.add(finished("a2", "Parked.ISO", "manual", &setup.at("seed")));
    qbit.state().stuck = true;
    let site = setup.sign_in();
    site.post("/downloads/apply", &[]);
    while asked(&qbit).is_empty() {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    let page = site.page("/downloads");
    assert_has(
        &page,
        &["<h2>Moving</h2>", "every 2s", "one move at a time</span>"],
    );
    let note = "Once the moves are done, 1 download(s) already on seed storage get the seed label.";
    assert_has(&page, &[note]);
    assert_lacks(&page, &[MOVE, "This is a dry run"]);
    let response = site.get("/downloads/apply/status/partial");
    assert!(!response.headers.contains_key("hx-refresh"));
    assert_eq!(location(&site.post("/downloads/apply", &[])), "/downloads");
    site.configure(|config| config.torrents.removal.mode = RemovalMode::Remove);
    let page = remove(&site, Some(""));
    assert_has(
        &page,
        &["an apply is running, and removals wait until it&#39;s finished"],
    );
    let now = Time::now();
    for task in [Task::RunTorrentPlan, Task::ExpireSeeds, Task::RunPlan] {
        site.server.run_scheduled(task, now);
        assert!(site.server.timing(task).last_ran.is_zero(), "{task:?}");
    }
    assert_eq!(asked(&qbit), ["setLocation"]);

    // It lands after all, and the run goes on.
    let seed = site.at("seed");
    for torrent in &mut qbit.state().torrents {
        if torrent["hash"] == "a1" {
            fs::rename(site.at("ssd/Linux.ISO"), site.at("seed/Linux.ISO")).unwrap();
            torrent["content_path"] = json!(site.at("seed/Linux.ISO"));
            torrent["save_path"] = json!(seed);
            torrent["state"] = json!("stalledUP");
        }
    }
    site.wait_for_downloads();
    assert_eq!(place(&qbit, "a2"), (seed, "seed".into()));
}

type Break = fn(&Site, &Qbit, &Radarr);

/// Whatever keeps a plan from being carried out safely stops Move before qBittorrent is
/// asked for anything, and the page says what it was.
#[test]
fn a_refused_plan_says_why() {
    // What the page says, and what applying says where that differs.
    let cases: [(&str, &str, Break); 8] = [
        (
            "qBittorrent is still moving or checking 1 download(s) (Elsewhere)",
            "refusing to apply: ",
            |site, qbit, _| {
                moving_elsewhere(qbit, site);
            },
        ),
        ("parsing history", "", |site, _, _| site.break_history()),
        (
            "GET /api/v3/queue: unexpected status 500",
            "",
            |_, _, radarr| {
                radarr.fail("/api/v3/queue");
            },
        ),
        ("checking radarr for in-flight moves", "", |_, _, radarr| {
            radarr.fail("/api/v3/command")
        }),
        ("storage unavailable", "", |site, _, _| {
            let unplugged = site.at("unplugged");
            site.configure(|config| config.tiers[1].paths.push(unplugged));
        }),
        ("qBittorrent&#39;s downloads", "listing ", |site, _, _| {
            let gone = connection(&Fake::unreachable());
            site.server.connections.set("qbittorrent", gone).unwrap();
        }),
        (
            "ownload tiering needs qBittorrent connected",
            "d",
            |site, _, _| {
                site.server.connections.delete("qbittorrent").unwrap();
            },
        ),
        (
            "ownload tiering needs qBittorrent connected",
            "d",
            |site, _, _| {
                site.configure(|config| config.tiers.clear());
            },
        ),
    ];
    for (want, applying, break_it) in cases {
        let (setup, qbit, radarr) = Setup::downloads();
        qbit.add(finished("a1", "Linux.ISO", "manual", &setup.at("ssd")));
        let site = setup.sign_in();
        break_it(&site, &qbit, &radarr);
        let page = site.page("/downloads");
        let shown = if applying == "listing " {
            "in-flight moves"
        } else {
            want
        };
        assert_has(&page, &[shown]);
        assert_lacks(&page, &[MOVE]);
        let page = site.submit("/downloads/apply", &[]);
        assert_has(&page, &[&format!("{applying}{want}")]);
        assert_lacks(&page, &[MOVE]);
        assert!(asked(&qbit).is_empty(), "{want}");
        assert!(site.server.runs.lock().unwrap().downloads.is_none());
    }
}

#[test]
fn an_apply_needs_the_mover_lock() {
    let (setup, qbit, _radarr) = Setup::downloads();
    qbit.add(finished("a1", "Linux.ISO", "manual", &setup.at("ssd")));
    let site = setup.sign_in();
    let _lock = site.hold_lock();
    let page = site.submit("/downloads/apply", &[]);
    assert_has(&page, &["another apply is already running"]);
    assert!(asked(&qbit).is_empty());
}

/// Moves on one side can be filling a disk the other measures.
#[test]
fn the_library_waits_for_downloads_too() {
    let (setup, qbit, _radarr) = Setup::downloads();
    let site = setup.sign_in();
    moving_elsewhere(&qbit, &site);
    assert_has(&site.page("/plan"), &["qBittorrent is still moving"]);
}

/// Beside what's ready, the page accounts for the rest.
#[test]
fn the_page_accounts_for_what_isnt_moving() {
    let (mut setup, qbit, _radarr) = Setup::downloads();
    setup.config.torrents.settle_days = 1;
    let (ssd, seed) = (setup.at("ssd"), setup.at("seed"));
    let now = Time::now();
    let add = |hash: &str, folder: &str, hours_ago: i64| {
        let mut torrent = finished(hash, &format!("{hash}.ISO"), "manual", folder);
        let at = now.minus(SignedDuration::from_hours(hours_ago));
        torrent["completion_on"] = json!(at.timestamp().as_second());
        torrent["auto_tmm"] = json!(folder == seed);
        // qBittorrent doesn't always know when, only for how long it's been seeding.
        if hours_ago == 0 {
            torrent["completion_on"] = json!(0);
        }
        qbit.add(torrent);
    };
    for (hash, folder, hours_ago) in [
        ("later", &ssd, 2),
        ("next", &ssd, 20),
        ("settled", &ssd, 30),
        ("undated", &ssd, 0),
        ("parked", &seed, 40),
    ] {
        add(hash, folder, hours_ago);
    }
    qbit.add(fetching(&ssd));

    let page = setup.sign_in().page("/downloads");
    let next = now
        .plus(SignedDuration::from_hours(4))
        .format_local("%Y-%m-%d %H:%M");
    assert_has(
        &page,
        &[&format!("The next one finishes settling at {next}.")],
    );
    assert_has(
        &page,
        &[
            "30 hours ago",
            r#"<td class="muted">-</td>"#,
            "move 2 download(s)",
        ],
    );
    assert_has(&page, &["Held back", "on seed storage</span>"]);
    assert_has(
        &page,
        &["not relabeled yet: Automatic Torrent Management is on"],
    );
    for (count, label) in [
        (1, "downloading or busy"),
        (2, "settling"),
        (2, "ready to move"),
        (0, "held back"),
        (1, "on seed storage"),
    ] {
        assert_has(
            &page,
            &[&format!("{count}</div><div class=\"label\">{label}")],
        );
    }
    // What's still to be written counts, on both folders of the same disk.
    let (_, usage) = page.split_once("Projected usage").unwrap();
    assert_has(usage, &[&ssd, &seed, "Warnings", "is held back on"]);
}

fn hourly() -> Schedule {
    Schedule {
        enabled: true,
        unit: Unit::Hourly,
        every: 1,
        ..Schedule::default()
    }
}

#[test]
fn a_scheduled_move_says_what_it_did() {
    let (mut setup, qbit, _radarr) = Setup::downloads();
    setup.config.notifications.verbose = true;
    setup.config.scheduler.run_torrent_plan = hourly();
    let apprise = setup.apprise();
    let site = setup.sign_in();
    let ssd = site.at("ssd");
    const TITLE: &str = "Scheduled downloads move finished";

    let now = Time::now();
    site.server.tick(now);
    let nothing = "Scheduled downloads move: nothing to move";
    apprise.notes()[0].check("info", nothing, &[]);
    assert_eq!(site.server.timing(Task::RunTorrentPlan).last_ran, now);

    qbit.add(finished("a1", "Linux.ISO", "manual", &ssd));
    site.server.tick(now.plus(SignedDuration::from_hours(2)));
    let notes = apprise.wait_for(3);
    notes[1].check("success", TITLE, &["moved 1, failed 0"]);
    notes[2].check("success", "Moved Linux.ISO", &["to seed", &site.at("seed")]);

    // What a plan warns of is passed on, whether anything moves or not.
    qbit.add(fetching(&ssd));
    site.server.run_scheduled(Task::RunTorrentPlan, now);
    let held_back = format!("is held back on {ssd}");
    apprise.wait_for(4)[3].check("warning", nothing, &[&held_back]);

    // Now qBittorrent refuses both a move and a label. The two folders share a disk, so
    // there's a warning about each.
    qbit.add(finished("b1", "Other.ISO", "manual", &ssd));
    qbit.add(finished("b2", "Parked.ISO", "manual", &site.at("seed")));
    qbit.state().fail_moves = true;
    qbit.state().fail_labels = true;
    site.server.run_scheduled(Task::RunTorrentPlan, now);
    let notes = apprise.wait_for(8);
    let failed = "Relabeled 0 of 1 download(s) already on seed storage. Failed: giving Parked.ISO";
    let warned = "2 warning(s), see the Downloads page";
    notes[4].check("warning", TITLE, &["moved 0, failed 1", failed, warned]);
    notes[5].check(
        "failure",
        "Failed to move Other.ISO",
        &["Cannot make save path"],
    );
    for note in &notes[6..] {
        note.check("warning", "Downloads warning", &["is held back on"]);
    }
    let page = site.page("/downloads");
    assert_has(&page, &["0 moved, 1 failed", "Failed: giving Parked.ISO"]);
}

/// Whatever stops the scheduled move is either gone by the next tick, so this one's skipped,
/// or needs someone to look, so it's notified and counts as the run.
#[test]
fn a_scheduled_move_is_skipped_or_reported() {
    const FAILED: &str = "Scheduled downloads move failed";
    let cases: [(Option<(&str, &str)>, Break); 6] = [
        (None, |site, qbit, _| moving_elsewhere(qbit, site)),
        (None, |_, _, radarr| radarr.fail("/api/v3/command")),
        (Some((FAILED, "parsing history")), |site, _, _| {
            site.break_history()
        }),
        (Some((FAILED, "reading radarr's queue")), |_, _, radarr| {
            radarr.fail("/api/v3/queue")
        }),
        (
            Some((FAILED, "needs qBittorrent connected")),
            |site, _, _| {
                site.server.connections.delete("qbittorrent").unwrap();
            },
        ),
        (
            Some(("Scheduled downloads move refused", "storage unavailable")),
            |site, _, _| {
                fs::remove_dir(site.at("seed")).unwrap();
            },
        ),
    ];
    for (reported, break_it) in cases {
        let (setup, qbit, radarr) = Setup::downloads();
        qbit.add(finished("a1", "Linux.ISO", "manual", &setup.at("ssd")));
        let apprise = setup.apprise();
        let site = setup.sign_in();
        break_it(&site, &qbit, &radarr);
        check_scheduled(&site, &apprise, Task::RunTorrentPlan, reported);
        assert!(asked(&qbit).is_empty(), "{reported:?}");
    }

    let (setup, qbit, _radarr) = Setup::downloads();
    qbit.add(finished("a1", "Linux.ISO", "manual", &setup.at("ssd")));
    let apprise = setup.apprise();
    let site = setup.sign_in();
    let _lock = site.hold_lock();
    check_scheduled(&site, &apprise, Task::RunTorrentPlan, None);
    assert!(asked(&qbit).is_empty());
}

/// Runs a scheduled task that should fail with this title and reason, or be skipped.
#[track_caller]
fn check_scheduled(site: &Site, apprise: &Apprise, task: Task, reported: Option<(&str, &str)>) {
    let now = Time::now();
    site.server.run_scheduled(task, now);
    let (notes, ran) = (apprise.notes(), site.server.timing(task).last_ran);
    match reported {
        None => assert!(notes.is_empty() && ran.is_zero(), "{notes:?}"),
        Some((title, why)) => {
            assert_eq!((notes.len(), ran), (1, now), "{notes:?}");
            notes[0].check("failure", title, &[why]);
        }
    }
}

impl Setup {
    /// Two downloads that seeded for longer than their tracker asks, and one that hasn't:
    /// its tracker is stricter.
    fn done_seeding(mode: RemovalMode) -> (Setup, Qbit, Radarr) {
        let (mut setup, qbit, radarr) = Setup::downloads();
        let strict = TrackerOverride {
            host: "strict.example.org".into(),
            min_seed_days: 30,
        };
        setup.config.torrents.seeding = SeedingConfig {
            min_seed_days: 1,
            grace_days: Some(0),
            overrides: vec![strict],
        };
        setup.config.torrents.removal = RemovalConfig {
            mode,
            ..RemovalConfig::default()
        };
        let seed = setup.at("seed");
        for (hash, name, tracker) in [
            ("a1", "Old.ISO", "tracker.example.org"),
            ("b1", "Other.ISO", "tracker.example.org"),
            ("c1", "Strict.ISO", "strict.example.org"),
        ] {
            qbit.add_seed(finished(hash, name, "seed", &seed), tracker);
        }
        (setup, qbit, radarr)
    }
}

impl Qbit {
    fn add_seed(&self, torrent: serde_json::Value, tracker: &str) {
        let hash = torrent["hash"].as_str().unwrap().to_string();
        self.add(torrent);
        self.state().trackers.insert(hash, vec![tracker.into()]);
    }

    fn has(&self, hash: &str) -> bool {
        !self.torrent(hash).is_null()
    }
}

impl Setup {
    /// Signs in, with the downloads' trackers known.
    fn scanned(self) -> Site {
        let site = self.sign_in();
        site.scan_trackers();
        site
    }
}

impl Site {
    fn scan_trackers(&self) {
        self.server.refresh_now(Task::ScanTrackers).unwrap();
    }
}

/// What a Downloads page's removal form sends: exactly the list it shows.
fn shown(page: &str) -> Option<String> {
    let (_, list) = page.split_once(r#"name="removals" value=""#)?;
    Some(list.split_once('"').unwrap().0.to_string())
}

/// Confirms a removal, and reads the page that comes after. It's a redirect, as reloading
/// an answer would submit it again.
fn remove(site: &Site, list: Option<&str>) -> String {
    let form = list.map(|list| ("removals", list));
    let response = site.post("/downloads/remove", form.as_slice());
    assert_eq!(
        (response.status, location(&response)),
        (StatusCode::SEE_OTHER, "/downloads")
    );
    site.page("/downloads")
}

/// Removes what the page shows right now, like a click.
fn remove_now(site: &Site) -> String {
    remove(site, shown(&site.page("/downloads")).as_deref())
}

#[test]
fn removal_is_off_until_its_turned_on() {
    let (setup, qbit, _radarr) = Setup::done_seeding(RemovalMode::Off);
    let site = setup.scanned();
    let page = site.page("/downloads");
    assert_has(
        &page,
        &["2 download(s) have met their seeding requirement. Removal is off"],
    );
    assert_lacks(&page, &[REMOVE]);

    site.configure(|config| config.torrents.removal.mode = RemovalMode::Report);
    let page = site.page("/downloads");
    assert_has(
        &page,
        &[
            "Report only: these would be removed",
            "Old.ISO",
            "Other.ISO",
        ],
    );
    assert_lacks(&page, &[REMOVE, "<td>Strict.ISO"]);
    // Making up the request doesn't help.
    assert_has(
        &remove(&site, Some("a1:delete b1:delete")),
        &["removal isn&#39;t set to remove"],
    );
    assert!(qbit.has("a1") && qbit.has("b1"));
}

#[test]
fn finished_seeds_are_removed_with_their_files() {
    let (mut setup, qbit, _radarr) = Setup::done_seeding(RemovalMode::Remove);
    setup.config.torrents.removal.max_per_run = 1;
    let apprise = setup.apprise();
    let site = setup.scanned();
    assert_has(
        &site.page("/downloads"),
        &[REMOVE, "1 more wait for later runs"],
    );

    let page = remove_now(&site);
    assert_has(&page, &["Removed 1 download(s), freeing"]);
    let capped = "One run removes at most 1, so 1 more done seeding wait for the next run.";
    assert_has(
        &page,
        &[capped, REMOVE, "Recent activity", ">removed</span>"],
    );
    let gone: Vec<_> = [("a1", "Old.ISO"), ("b1", "Other.ISO")]
        .into_iter()
        .filter(|(hash, _)| !qbit.has(hash))
        .collect();
    assert_eq!(gone.len(), 1);
    assert!(!fs::exists(site.at(&format!("seed/{}", gone[0].1))).unwrap());
    // A removal is always notified, verbose or not.
    let notes = apprise.notes();
    assert_eq!(notes.len(), 1);
    let wanted = [
        "removed 1 download(s)",
        gone[0].1,
        "1 more wait for the next run",
    ];
    notes[0].check("success", "Finished seeds removed", &wanted);

    // Reloading only looks: nothing more goes, and the result isn't said again.
    assert_lacks(&site.page("/downloads"), &["Removed 1 download(s)"]);
    assert_eq!(qbit.state().torrents.len(), 2);
}

/// Files another download still needs stay, and so does that download.
#[test]
fn shared_files_outlive_a_removal() {
    let (setup, qbit, _radarr) = Setup::done_seeding(RemovalMode::Remove);
    let mut cross_seed = finished("a2", "Cross.Seed", "seed", &setup.at("seed"));
    cross_seed["content_path"] = json!(setup.at("seed/Old.ISO"));
    qbit.add_seed(cross_seed, "strict.example.org");
    let site = setup.scanned();
    assert_has(&remove_now(&site), &["Removed 2 download(s)"]);
    assert!(qbit.has("a2") && !qbit.has("a1"));
    assert!(fs::exists(site.at("seed/Old.ISO/data.bin")).unwrap());
    let logged = "webui: removed Old.ISO from qBittorrent (files kept for Cross.Seed)";
    assert!(capture::contains(logged));
}

/// A click removes the list its page showed, or nothing at all.
#[test]
fn a_list_that_changed_removes_nothing() {
    type Change = fn(&Site, &Qbit);
    let nothing: Change = |_, _| {};
    let cross_seed: Change = |site, qbit| {
        // It isn't done, and keeps the files it shares with Old.ISO.
        let mut torrent = finished("a2", "Cross.Seed", "seed", &site.at("seed"));
        torrent["content_path"] = json!(site.at("seed/Old.ISO"));
        qbit.add_seed(torrent, "strict.example.org");
        site.scan_trackers();
    };
    let cases: [(Change, Change); 4] = [
        // Another has finished seeding.
        (nothing, |site, qbit| {
            let torrent = finished("d1", "New.ISO", "seed", &site.at("seed"));
            qbit.add_seed(torrent, "tracker.example.org");
            site.scan_trackers();
        }),
        // One was removed in qBittorrent.
        (nothing, |_, qbit| qbit.forget("b1")),
        // Files the page said would stay would now be deleted.
        (cross_seed, |_, qbit| qbit.forget("a2")),
        // The page is from before it sent its list.
        (nothing, nothing),
    ];
    for (case, (before, after)) in cases.into_iter().enumerate() {
        let (setup, qbit, _radarr) = Setup::done_seeding(RemovalMode::Remove);
        let site = setup.scanned();
        before(&site, &qbit);
        let list = shown(&site.page("/downloads")).unwrap();
        after(&site, &qbit);
        let page = remove(&site, (case != 3).then_some(&*list));
        let refused = "refusing to remove anything: the list has changed since the page was loaded";
        assert_has(&page, &[refused]);
        assert!(qbit.has("a1") && fs::exists(site.at("seed/Old.ISO/data.bin")).unwrap());

        // The list as it is now does remove.
        let page = remove(&site, shown(&page).as_deref());
        assert_has(&page, &["Removed "]);
        assert_lacks(&page, &["refusing"]);
        assert!(!qbit.has("a1"));
    }
}

/// Each guard refuses before anything is removed, by hand and on a schedule - which waits
/// for what clears up by itself, and reports what doesn't.
#[test]
fn removal_is_as_careful_as_an_apply() {
    const FAILED: &str = "Removing finished seeds failed";
    let cases: [(&str, Option<&str>, Break); 8] = [
        (
            "refusing to remove anything: qBittorrent is still moving",
            None,
            |site, qbit, _| {
                moving_elsewhere(qbit, site);
            },
        ),
        (
            "checking qBittorrent for in-flight moves",
            None,
            |site, _, _| {
                let gone = connection(&Fake::unreachable());
                site.server.connections.set("qbittorrent", gone).unwrap();
            },
        ),
        // Something could be mid-import, or share its folder with the library.
        (
            "GET /api/v3/queue: unexpected status 500",
            Some(FAILED),
            |_, _, radarr| {
                radarr.fail("/api/v3/queue");
            },
        ),
        (
            "needed to be sure no download shares a folder with it",
            Some(FAILED),
            |_, _, radarr| {
                radarr.fail("/api/v3/movie");
            },
        ),
        ("parsing history", Some(FAILED), |site, _, _| {
            site.break_history()
        }),
        ("storage unavailable", Some(FAILED), |site, _, _| {
            let unplugged = site.at("unplugged");
            site.configure(|config| config.tiers[0].paths = vec![unplugged]);
        }),
        ("needs qBittorrent connected", Some(FAILED), |site, _, _| {
            site.server.connections.delete("qbittorrent").unwrap();
        }),
        ("another apply is already running", None, |_, _, _| {}),
    ];
    for (why, failed, break_it) in cases {
        let (setup, qbit, radarr) = Setup::done_seeding(RemovalMode::Remove);
        let apprise = setup.apprise();
        let site = setup.scanned();
        let list = shown(&site.page("/downloads")).unwrap();
        break_it(&site, &qbit, &radarr);
        let _lock = why.starts_with("another").then(|| site.hold_lock());

        assert_has(&remove(&site, Some(&list)), &[why]);
        check_scheduled(
            &site,
            &apprise,
            Task::ExpireSeeds,
            failed.map(|title| (title, why)),
        );
        assert!(qbit.has("a1") && qbit.has("b1"), "{why}");
        for name in ["Old.ISO", "Other.ISO"] {
            assert!(
                fs::exists(site.at(&format!("seed/{name}/data.bin"))).unwrap(),
                "{why}"
            );
        }
    }
}

/// A removal qBittorrent agrees to and then doesn't do is a failure, and isn't recorded.
#[test]
fn a_removal_is_checked() {
    let (mut setup, qbit, _radarr) = Setup::done_seeding(RemovalMode::Remove);
    setup.config.notifications.verbose = true;
    let site = setup.scanned();
    qbit.state().drop_deletes = true;
    let page = remove_now(&site);
    assert_has(
        &page,
        &[
            "Removed 0 download(s)",
            "2 couldn&#39;t be removed",
            "qBittorrent still lists",
        ],
    );
    assert_lacks(&page, &[">removed</span>"]);

    let apprise = Apprise::new();
    let there = connection(&apprise.server.url);
    site.server.connections.set("apprise", there).unwrap();
    site.server.run_scheduled(Task::ExpireSeeds, Time::now());
    let notes = apprise.notes();
    assert_eq!(notes.len(), 3);
    let title = "Scheduled removal of finished seeds";
    notes[0].check("warning", title, &["removed 0 download(s)", "failed 2"]);
    notes[1].check(
        "failure",
        "Failed to remove a download",
        &["qBittorrent still lists"],
    );
}

#[test]
fn whats_done_but_not_imported_stays() {
    let (setup, qbit, _radarr) = Setup::done_seeding(RemovalMode::Remove);
    let torrent = finished("m1", "Not.Imported", "movies", &setup.at("seed"));
    qbit.add_seed(torrent, "tracker.example.org");
    let site = setup.scanned();
    let kept = "done seeding, but Radarr hasn&#39;t imported it yet";
    assert_has(&site.page("/downloads"), &["Done, but kept", kept]);
    assert_has(&remove_now(&site), &["Removed 2 download(s)"]);
    assert!(qbit.has("m1"));
}

#[test]
fn seeds_expire_on_a_schedule() {
    for (mode, title, wanted) in [
        (
            RemovalMode::Off,
            "Finished seeds: removal is off",
            "Nothing was checked",
        ),
        (
            RemovalMode::Report,
            "Finished seeds (report only)",
            "2 download(s) would be removed",
        ),
        (
            RemovalMode::Remove,
            "Scheduled removal of finished seeds",
            "removed 2 download(s)",
        ),
    ] {
        let removes = mode == RemovalMode::Remove;
        let level = if removes { "success" } else { "info" };
        let (setup, qbit, _radarr) = Setup::done_seeding(mode);
        let apprise = setup.apprise();
        // The task finds out about trackers for itself.
        let site = setup.sign_in();
        let now = Time::now();
        site.server.run_scheduled(Task::ExpireSeeds, now);
        let notes = apprise.notes();
        assert_eq!(notes.len(), 1);
        notes[0].check(level, title, &[wanted]);
        assert_eq!(qbit.has("a1"), !removes);
        assert_eq!(site.server.timing(Task::ExpireSeeds).last_ran, now);
    }
}

#[test]
fn an_empty_report_is_still_sent() {
    let (setup, qbit, _radarr) = Setup::done_seeding(RemovalMode::Report);
    qbit.state().torrents.clear();
    let apprise = setup.apprise();
    let site = setup.sign_in();
    site.server.run_scheduled(Task::ExpireSeeds, Time::now());
    let wanted =
        ["0 download(s) would be removed, freeing 0.0 GB - report only, nothing was removed"];
    apprise.notes()[0].check("info", "Finished seeds (report only)", &wanted);
}

/// Trackers already being scanned, or that can't be, don't hold up the rest: what's known
/// will do.
#[test]
fn seeds_expire_without_a_new_scan() {
    let (setup, qbit, _radarr) = Setup::done_seeding(RemovalMode::Remove);
    let site = setup.scanned();
    let scanned = site.server.timing(Task::ScanTrackers).last_ran;
    let _scanning = site.server.busy.trackers.lock().unwrap();
    site.server.run_scheduled(Task::ExpireSeeds, Time::now());
    assert!(!qbit.has("a1"));
    assert_eq!(site.server.timing(Task::ScanTrackers).last_ran, scanned);
}

/// A report that couldn't check everything it goes by is a failure, not an empty list.
#[test]
fn a_report_that_cant_be_made_says_so() {
    for path in ["/api/v3/queue", "/api/v3/movie"] {
        let (setup, _qbit, radarr) = Setup::done_seeding(RemovalMode::Report);
        let apprise = setup.apprise();
        let site = setup.scanned();
        radarr.fail(path);
        let failed = Some(("Checking finished seeds failed", path));
        check_scheduled(&site, &apprise, Task::ExpireSeeds, failed);
    }
}

/// With both due at once, the scan goes first: what it finds decides what's done.
#[test]
fn trackers_are_scanned_before_seeds_expire() {
    let (mut setup, qbit, _radarr) = Setup::done_seeding(RemovalMode::Remove);
    setup.config.scheduler.scan_trackers = hourly();
    setup.config.scheduler.expire_seeds = hourly();
    let apprise = setup.apprise();
    let site = setup.sign_in();
    site.server.tick(Time::now());
    let notes = apprise.notes();
    assert_eq!(notes.len(), 2);
    let scanned = ["3 download(s) looked up, 2 tracker(s) known"];
    notes[0].check("success", "Tracker scan finished", &scanned);
    notes[1].check(
        "success",
        "Scheduled removal of finished seeds",
        &["removed 2 download(s)"],
    );
    assert!(!qbit.has("a1") && qbit.has("c1"));
}
