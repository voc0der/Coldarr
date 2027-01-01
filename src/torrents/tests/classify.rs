use super::*;

/// A world where every path exists and Radarr and Sonarr are connected.
struct World {
    torrents: Vec<Torrent>,
    config: TorrentsConfig,
    queued: HashMap<String, String>,
    imports: HashMap<ImportKey, ImportResult>,
    connected: HashSet<&'static str>,
    trackers: trackercache::Snapshot,
    exists: fn(&str) -> anyhow::Result<bool>,
}

fn rule(label: &str, action: LabelAction, imported_by: &str) -> LabelRule {
    LabelRule {
        label: label.into(),
        action,
        imported_by: imported_by.into(),
    }
}

fn key(app: &str, hash: &str) -> ImportKey {
    ImportKey {
        app: app.into(),
        hash: hash.into(),
    }
}

fn world(torrents: Vec<Torrent>) -> World {
    World {
        torrents,
        config: TorrentsConfig {
            settle_days: 3,
            seed_label: "seed".into(),
            labels: vec![
                rule("movies", LabelAction::Move, "radarr"),
                rule("tv", LabelAction::Move, "sonarr"),
                rule("manual", LabelAction::Move, ""),
                rule("transfer", LabelAction::Ignore, ""),
            ],
            ..TorrentsConfig::default()
        },
        queued: HashMap::new(),
        imports: HashMap::new(),
        connected: HashSet::from(["radarr", "sonarr"]),
        trackers: trackercache::Snapshot::default(),
        exists: |_| Ok(true),
    }
}

impl World {
    fn classify(&self) -> Vec<Download> {
        let library = Tier {
            name: "library".into(),
            role: TierRole::Hot,
            paths: vec!["/media".into()],
            ..Tier::default()
        };
        super::super::classify(&Input {
            torrents: &self.torrents,
            tiers: &[
                library,
                downloads_tier("ssd", TierRole::Hot, &["/downloads"]),
                downloads_tier("seed", TierRole::Cold, &["/seed"]),
            ],
            config: &self.config,
            queued: &self.queued,
            imports: &self.imports,
            connected: &self.connected,
            trackers: &self.trackers,
            exists: &self.exists,
            now: now(),
        })
    }
}

fn find<'a>(downloads: &'a [Download], hash: &str) -> &'a Download {
    downloads.iter().find(|d| d.torrent.hash == hash).unwrap()
}

/// Checks the state of the one download a changed world has, and that its reason
/// contains `reason` - or is empty when that is.
#[track_caller]
fn check(category: &str, change: impl FnOnce(&mut World), state: State, reason: &str) {
    let mut world = world(vec![settled("abc", "X", category)]);
    change(&mut world);
    let got = &world.classify()[0];
    assert_eq!(got.state, state, "{}", got.reason);
    assert!(
        got.reason.contains(reason),
        "{:?} doesn't contain {reason:?}",
        got.reason
    );
    assert_eq!(got.reason.is_empty(), reason.is_empty(), "{:?}", got.reason);
}

/// The same, changing only the torrent.
#[track_caller]
fn check_torrent(change: impl FnOnce(&mut Torrent), state: State, reason: &str) {
    check("manual", |w| change(&mut w.torrents[0]), state, reason);
}

#[test]
fn a_settled_download_is_ready() {
    check("manual", |_| {}, State::Ready, "");
    check_torrent(|t| t.state = qbit::state("stoppedUP"), State::Ready, "");
    check_torrent(
        |t| {
            (t.save_path, t.content_path) =
                ("/downloads/manual".into(), "/downloads/manual/X".into())
        },
        State::Ready,
        "",
    );
    // The seed label is managed without a rule.
    check("seed", |_| {}, State::Ready, "");
}

#[test]
fn only_downloads_tiers_count() {
    for path in ["/elsewhere", "/media", ""] {
        check_torrent(
            |t| t.save_path = path.into(),
            State::Ignored,
            "not in a downloads tier",
        );
    }
}

#[test]
fn labels_decide_what_is_managed() {
    check("", |_| {}, State::Ignored, "no category or tag");
    check("books", |_| {}, State::Ignored, r#"no rule for "books""#);
    // An ignore rule wins over any move rule.
    check_torrent(
        |t| t.tags = vec!["transfer".into()],
        State::Ignored,
        r#"labeled "transfer""#,
    );
    // A move tag manages an unmapped category.
    check(
        "books",
        |w| w.torrents[0].tags = vec!["manual".into()],
        State::Ready,
        "",
    );
    // An action from a newer version does nothing.
    let newer = |w: &mut World| w.config.labels[2].action = LabelAction::Other("shred".into());
    check("manual", newer, State::Ignored, r#"no rule for "manual""#);
}

/// Reasons name the client, and go by where it keeps labels.
#[test]
fn every_client_has_its_own_labels() {
    let client = |client, label: &str| {
        let (category, tags) = match client {
            DownloadClient::Transmission => (String::new(), vec![label.to_string(), "hd".into()]),
            _ => (label.to_string(), vec!["hd".into()]),
        };
        let parked = Torrent {
            category,
            tags,
            save_path: "/seed".into(),
            ..settled("abc", "X", "")
        };
        let mut world = world(vec![parked]);
        world.config.client = client;
        world.classify().remove(0)
    };
    for with in DownloadClient::ALL {
        assert_eq!(client(with, "seed").state, State::Parked);
        assert!(!client(with, "seed").relabel, "{with:?} has the label");
        assert!(client(with, "manual").relabel, "{with:?} needs it");
    }

    for (with, reason) in [
        (DownloadClient::Deluge, "no label"),
        (DownloadClient::Transmission, "no label"),
        (DownloadClient::Qbittorrent, "no category or tag"),
    ] {
        check("", |w| w.config.client = with, State::Ignored, reason);
    }
    let moving = |w: &mut World| {
        w.config.client = DownloadClient::Deluge;
        w.torrents[0].state = qbit::state("moving");
    };
    check("manual", moving, State::Active, "Deluge is moving it");
}

#[test]
fn a_busy_download_is_left_alone() {
    let in_state = |state: &str, reason: &str| {
        check_torrent(|t| t.state = qbit::state(state), State::Active, reason);
    };
    in_state("moving", "qBittorrent is moving it");
    in_state("checkingUP", "checking");
    in_state("allocating", "allocating");
    in_state("missingFiles", "missingFiles");
    in_state("hibernatingUP", r#"doesn't recognize ("hibernatingUP")"#);
    let downloading = |t: &mut Torrent| {
        (t.state, t.progress, t.amount_left) = (qbit::state("downloading"), 0.4, 100);
    };
    check_torrent(downloading, State::Active, "downloading, 40% done");
    let queued = |w: &mut World| {
        w.queued.insert("ABC".into(), "radarr".into());
    };
    check("movies", queued, State::Active, "still in Radarr's queue");
}

#[test]
fn a_finished_download_settles_first() {
    check_torrent(
        |t| t.completed_on = now().minus(days(1)),
        State::Waiting,
        "",
    );
    // Time seeding stands in for an unknown completion time.
    let seeding_only = |t: &mut Torrent| {
        (t.completed_on, t.seeding_time) = (Time::ZERO, Some(Duration::from_secs(3600)));
    };
    check_torrent(seeding_only, State::Waiting, "");
    let no_clock = |t: &mut Torrent| (t.completed_on, t.seeding_time) = (Time::ZERO, None);
    check_torrent(no_clock, State::Held, "doesn't say when it finished");
}

#[test]
fn an_import_must_be_confirmed() {
    let radarr = |result: ImportResult| {
        move |w: &mut World| {
            w.imports.insert(key("radarr", "ABC"), result);
        }
    };
    check(
        "movies",
        |_| {},
        State::Held,
        "not yet checked whether Radarr imported it",
    );
    check("movies", radarr(ImportResult::Imported), State::Ready, "");
    let not_imported = radarr(ImportResult::NotImported);
    check(
        "movies",
        not_imported,
        State::Held,
        "Radarr hasn't imported it yet",
    );
    let failed = radarr(ImportResult::Failed("boom".into()));
    let reason = "couldn't ask Radarr whether it imported this download: boom";
    check("movies", failed, State::Held, reason);
    check(
        "movies",
        |w| w.connected.clear(),
        State::Held,
        "Radarr isn't connected",
    );
    let two_importers = |w: &mut World| {
        w.torrents[0].tags = vec!["tv".into()];
        w.imports
            .insert(key("radarr", "ABC"), ImportResult::Imported);
    };
    check(
        "movies",
        two_importers,
        State::Held,
        "whether Sonarr imported it",
    );
}

#[test]
fn an_app_is_named_the_way_its_users_know_it() {
    let labeled = |app: &'static str| {
        move |w: &mut World| w.config.labels.push(rule("music", LabelAction::Move, app))
    };
    check(
        "music",
        labeled("lidarr"),
        State::Held,
        "Lidarr isn't connected",
    );
    check(
        "music",
        labeled("readarr"),
        State::Held,
        "readarr isn't connected",
    );
}

#[test]
fn automatic_torrent_management_holds_unless_allowed() {
    check_torrent(
        |t| t.auto_tmm = true,
        State::Held,
        "Automatic Torrent Management is on",
    );
    let allowed = |w: &mut World| {
        w.torrents[0].auto_tmm = true;
        w.config.allow_disabling_auto_tmm = true;
    };
    check("manual", allowed, State::Ready, "");
}

#[test]
fn coldarr_must_see_it() {
    let reason = "Coldarr can't see it at /downloads/X - is /downloads mounted into Coldarr";
    check("manual", |w| w.exists = |_| Ok(false), State::Held, reason);
    let failing = |w: &mut World| w.exists = |_| Err(anyhow!("permission denied"));
    check(
        "manual",
        failing,
        State::Held,
        "checking /downloads/X: permission denied",
    );
}

#[test]
fn import_checks_round_trip() {
    let mut world = world(vec![
        settled("ccc", "A Show", "tv"),
        settled("bbb", "B Movie", "movies"),
        settled("aaa", "C Movie", "movies"),
        settled("ddd", "ISO", "manual"),
    ]);
    let first = world.classify();
    // By app, then hash, upper-cased, whatever order the downloads were in.
    let keys = import_checks_needed(&first);
    assert_eq!(
        keys,
        [
            key("radarr", "AAA"),
            key("radarr", "BBB"),
            key("sonarr", "CCC")
        ]
    );
    assert_eq!(find(&first, "ddd").state, State::Ready, "no app imports it");

    world.imports = keys
        .into_iter()
        .map(|key| (key, ImportResult::Imported))
        .collect();
    let second = world.classify();
    assert!(import_checks_needed(&second).is_empty());
    assert!(second.iter().all(|d| d.state == State::Ready));
}

/// A download that's done seeding is a removal candidate even before it has
/// settled, so its imports are checked then - and one that's also due to move isn't
/// checked twice.
#[test]
fn done_seeding_checks_imports_once() {
    let mut just_finished = settled("a", "Movie A", "movies");
    just_finished.completed_on = now().minus(days(2)); // settles after 3
    let mut world = world(vec![just_finished, settled("b", "Movie B", "movies")]);
    world.config.seeding.min_seed_days = 1;
    world.config.seeding.grace_days = Some(0);
    world.trackers = tracker_hosts(&[("a", &["other.net"]), ("b", &["other.net"])]);

    let got = world.classify();
    let a = find(&got, "a");
    assert_eq!(a.state, State::Waiting);
    assert!(
        a.seeding.met() && matches!(a.imports, Imports::Missing(_)),
        "{a:?}"
    );
    let b = find(&got, "b");
    assert_eq!(
        (b.state, b.pending_imports.len()),
        (State::Held, 1),
        "{b:?}"
    );
    assert_eq!(import_checks_needed(&got).len(), 2);

    world
        .imports
        .insert(key("radarr", "A"), ImportResult::Imported);
    let got = world.classify();
    assert_eq!(
        find(&got, "a").imports,
        Imports::Confirmed,
        "while still settling"
    );
}

#[test]
fn finds_downloads_to_relabel() {
    let on_seed = |hash: &str, category: &str| Torrent {
        save_path: "/seed".into(),
        content_path: format!("/seed/X-{hash}"),
        ..settled(hash, &format!("X-{hash}"), category)
    };
    let auto_tmm = Torrent {
        auto_tmm: true,
        ..on_seed("d", "manual")
    };
    let got = world(vec![
        on_seed("a", "seed"),
        on_seed("b", "manual"),
        on_seed("c", "movies"),
        auto_tmm,
    ])
    .classify();

    assert!(got.iter().all(|d| d.state == State::Parked));
    assert!(!find(&got, "a").relabel, "it has the seed label already");
    assert!(find(&got, "b").relabel);
    let c = find(&got, "c");
    assert!(
        !c.relabel && c.reason.contains("not relabeled yet: not yet checked"),
        "{}",
        c.reason
    );
    // With Automatic Torrent Management on, the category change would move it.
    let d = find(&got, "d");
    assert!(
        !d.relabel && d.reason.contains("Automatic Torrent Management"),
        "{}",
        d.reason
    );
    assert_eq!(import_checks_needed(&got), [key("radarr", "C")]);
}

/// Downloads sharing a content path move together or not at all, and a download
/// nested inside another's folder can't be moved safely either way.
#[test]
fn cross_seeds_are_held_together() {
    let waiting = Torrent {
        completed_on: now().minus(days(0)),
        ..settled("d", "Film", "manual")
    };
    let nested = Torrent {
        save_path: "/downloads/Pack".into(),
        content_path: "/downloads/Pack/Episode.mkv".into(),
        ..settled("h", "Episode", "manual")
    };
    let downloading = Torrent {
        state: qbit::state("downloading"),
        progress: 0.5,
        ..settled("k", "Doc", "manual")
    };
    let got = world(vec![
        settled("a", "Show.S01", "manual"),
        settled("b", "Show.S01", "manual"),
        settled("c", "Film", "manual"),
        waiting,
        settled("e", "Album", "manual"),
        settled("f", "Album", "transfer"),
        settled("g", "Pack", "manual"),
        nested,
        settled("i", "Pack.REPACK", "manual"), // shares a name prefix, not files
        settled("j", "Doc", "manual"),
        downloading,
    ])
    .classify();

    for hash in ["a", "b", "i"] {
        let d = find(&got, hash);
        assert_eq!(d.state, State::Ready, "{hash}: {}", d.reason);
    }
    for (hash, reason) in [
        ("c", "cross-seeded with Film, which is still settling"),
        (
            "e",
            r#"cross-seeded with Album, which is left alone (labeled "transfer""#,
        ),
        ("g", "Episode, which sits inside its folder"),
        ("h", "Pack, whose folder holds them"),
        ("j", "cross-seeded with Doc, which is downloading, 50% done"),
    ] {
        let d = find(&got, hash);
        assert_eq!(d.state, State::Held, "{hash}");
        assert!(d.reason.contains(reason), "{hash}: {}", d.reason);
    }
}

/// A twin on the other drive is described by where it is, a held one by why.
#[test]
fn a_cross_seed_can_be_blocked_by_a_held_or_parked_twin() {
    let mut parked = settled("b", "Film", "seed");
    parked.save_path = "/seed".into();
    let got = world(vec![settled("a", "Film", "manual"), parked]).classify();
    let reason = &find(&got, "a").reason;
    assert!(
        reason.contains("which is already on seed storage"),
        "{reason}"
    );

    let got = world(vec![
        settled("a", "Film", "manual"),
        settled("b", "Film", "movies"),
    ])
    .classify();
    let reason = &find(&got, "a").reason;
    assert!(
        reason.contains("which is not yet checked whether Radarr"),
        "{reason}"
    );
}

#[test]
fn sorted_by_name_ignoring_case_then_by_hash() {
    let got = world(vec![
        settled("1", "beta", "manual"),
        settled("3", "alpha", "manual"),
        settled("2", "Alpha", "manual"),
    ])
    .classify();
    let hashes: Vec<&str> = got.iter().map(|d| d.torrent.hash.as_str()).collect();
    assert_eq!(hashes, ["2", "3", "1"]);
}

#[test]
fn the_deepest_tier_path_wins() {
    let tiers = [
        downloads_tier("outer", TierRole::Hot, &["/data"]),
        downloads_tier("inner", TierRole::Cold, &["/data/seed/"]),
    ];
    let place = locate("/data/seed/movies", &tiers).unwrap();
    assert_eq!(
        (place.tier.name.as_str(), place.path.as_str()),
        ("inner", "/data/seed")
    );
    assert_eq!(locate("/database", &tiers), None, "only starts the same");
    assert_eq!(locate("", &tiers), None);
}
