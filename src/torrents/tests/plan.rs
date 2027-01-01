use std::collections::BTreeMap;

use super::*;
use crate::diskusage::{Usage, UsageMap, percent_used};
use crate::mover::Entry as _;

fn ready(hash: &str, name: &str, save_path: &str, size: i64, finished_days_ago: i64) -> Download {
    let torrent = Torrent {
        save_path: save_path.into(),
        content_path: format!("{save_path}/{name}"),
        size,
        completed_on: now().minus(days(finished_days_ago)),
        ..settled(hash, name, "")
    };
    Download {
        group: torrent.content_path.clone(),
        torrent,
        place: Some(Place {
            tier: downloads_tier("ssd", TierRole::Hot, &["/downloads"]),
            path: "/downloads".into(),
        }),
        state: State::Ready,
        reason: String::new(),
        imported_by: Vec::new(),
        settled_at: Time::ZERO,
        relabel: false,
        disable_auto_tmm: false,
        seeding: Seeding::default(),
        imports: Imports::default(),
        pending_imports: Vec::new(),
    }
}

fn used(used: u64) -> Usage {
    Usage {
        total_bytes: 1000,
        used_bytes: used,
        free_bytes: 1000 - used,
        used_percent: percent_used(used, 1000 - used),
        ..Usage::default()
    }
}

#[derive(Default)]
struct Given {
    downloads: Vec<Download>,
    usage: Vec<(&'static str, u64)>,
    volumes: Vec<(&'static str, u64)>,
    unseen: Vec<&'static str>,
    leave: Vec<&'static str>,
    files: FakeFiles,
}

impl Given {
    fn plan(&self) -> Plan {
        let set = |list: &[&str]| {
            list.iter()
                .map(|s| s.to_string())
                .collect::<HashSet<String>>()
        };
        let usage: UsageMap = self
            .usage
            .iter()
            .map(|(p, u)| (p.to_string(), used(*u)))
            .collect();
        let volume_of: BTreeMap<String, u64> = self
            .volumes
            .iter()
            .map(|(p, v)| (p.to_string(), *v))
            .collect();
        let seed = Tier {
            target_used_percent: 80.0,
            max_used_percent: 90.0,
            ..downloads_tier("seed", TierRole::Cold, &["/seed1/", "/seed2"])
        };
        let library = Tier {
            domain: TierDomain::Library,
            target_used_percent: 99.0,
            max_used_percent: 100.0,
            ..downloads_tier("library", TierRole::Cold, &["/library"])
        };
        build_plan(&PlanInput {
            client: "qBittorrent",
            downloads: &self.downloads,
            tiers: &[
                downloads_tier("ssd", TierRole::Hot, &["/downloads"]),
                seed,
                library,
            ],
            usage: &usage,
            volume_of: &volume_of,
            unseen: &set(&self.unseen),
            leave: &set(&self.leave),
            files: &self.files,
        })
    }
}

fn moves(plan: &Plan) -> Vec<(&str, &str)> {
    let entries = plan.entries.iter();
    entries
        .map(|e| (e.name.as_str(), e.to_path.as_str()))
        .collect()
}

#[test]
fn oldest_first_onto_the_fullest_seed_path_under_target() {
    let waiting = Download {
        state: State::Waiting,
        ..ready("w", "Waiting", "/downloads", 10, 9)
    };
    let plan = Given {
        downloads: vec![
            ready("n", "Newer", "/downloads", 10, 4),
            ready("o", "Older", "/downloads", 10, 9),
            ready("b", "Older.Bigger", "/downloads", 20, 9), // equal times: bigger first
            waiting,
        ],
        // The fuller seed path is preferred while under target, and a library cold
        // tier is never a destination.
        usage: vec![
            ("/downloads", 500),
            ("/seed1/", 700),
            ("/seed2", 100),
            ("/library", 0),
        ],
        ..Given::default()
    }
    .plan();

    let want = [
        ("Older.Bigger", "/seed1"),
        ("Older", "/seed1"),
        ("Newer", "/seed1"),
    ];
    assert_eq!(moves(&plan), want);
    let first = &plan.entries[0];
    assert_eq!(first.location, "/seed1");
    assert_eq!(first.new_content_path, "/seed1/Older.Bigger");
    assert_eq!(first.from_path, "/downloads");
    assert_eq!(
        (first.from_tier.as_str(), first.to_tier.as_str()),
        ("ssd", "seed")
    );
    assert_eq!(first.max_used_percent, 90.0);
    assert_eq!(plan.final_usage["/seed1"].used_bytes, 740);
    assert_eq!(plan.final_usage["/downloads"].used_bytes, 460);
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
}

/// Two paths on the same drive are one lot of free space, so a move into either
/// fills both.
#[test]
fn seed_paths_on_one_drive_share_its_room() {
    let plan = Given {
        downloads: vec![
            ready("a", "First", "/downloads", 150, 9),
            ready("b", "Second", "/downloads", 150, 4),
        ],
        usage: vec![("/downloads", 500), ("/seed1/", 700), ("/seed2", 700)],
        volumes: vec![("/downloads", 1), ("/seed1/", 2), ("/seed2", 2)],
        ..Given::default()
    }
    .plan();
    assert_eq!(plan.entries.len(), 1, "the drive has room for one");
    assert_eq!(plan.entries[0].name, "First");
    assert_eq!(plan.final_usage["/seed1"].used_bytes, 850);
    assert_eq!(plan.final_usage["/seed2"].used_bytes, 850);
    assert_eq!(plan.warnings.len(), 1);
}

#[test]
fn falls_back_to_max_and_warns_when_nothing_fits() {
    let plan = Given {
        downloads: vec![
            ready("a", "Fits.Under.Max", "/downloads", 50, 5),
            ready("b", "Too.Big", "/downloads", 200, 4),
        ],
        usage: vec![("/seed2", 820)],
        ..Given::default()
    }
    .plan();
    assert_eq!(moves(&plan), [("Fits.Under.Max", "/seed2")]);
    assert_eq!(
        plan.warnings,
        ["no seed storage has room for Too.Big (0.00 GB)"]
    );
}

/// A download in a category folder lands in the same folder on seed storage, and one
/// whose landing spot is already taken goes to the next seed path - or nowhere, with
/// a warning, if every spot is taken.
#[test]
fn keeps_subfolders_and_never_lands_on_something_else() {
    let plan = Given {
        downloads: vec![
            ready("c", "Show.S01", "/downloads/tv", 10, 5),
            ready("t", "Taken", "/downloads", 10, 5),
            ready("x", "Blocked", "/downloads", 10, 5),
        ],
        usage: vec![("/seed1", 500), ("/seed2", 100)],
        files: FakeFiles::with(&[
            ("/seed1/Taken", 1),
            ("/seed1/Blocked", 1),
            ("/seed2/Blocked", 1),
        ]),
        ..Given::default()
    }
    .plan();
    assert_eq!(moves(&plan), [("Show.S01", "/seed1"), ("Taken", "/seed2")]);
    assert_eq!(plan.entries[0].location, "/seed1/tv");
    assert_eq!(plan.entries[0].new_content_path, "/seed1/tv/Show.S01");
    assert_eq!(plan.warnings.len(), 1);
    assert!(
        plan.warnings[0].contains("already exists at /seed2/Blocked"),
        "{:?}",
        plan.warnings
    );

    // A disk error looking is treated like an existing file: no move.
    let plan = Given {
        downloads: vec![ready("a", "A", "/downloads", 10, 5)],
        usage: vec![("/seed2", 100)],
        files: FakeFiles {
            exists_error: Some("io".into()),
            ..FakeFiles::default()
        },
        ..Given::default()
    }
    .plan();
    assert!(plan.entries.is_empty());
}

#[test]
fn cross_seeds_move_as_one() {
    let a = ready("a", "Album", "/downloads", 100, 5);
    let b = Download {
        disable_auto_tmm: true,
        ..ready("b", "Album", "/downloads", 120, 6)
    };
    let plan = Given {
        downloads: vec![a.clone(), b],
        usage: vec![("/seed2", 0)],
        ..Given::default()
    }
    .plan();
    assert_eq!(plan.entries.len(), 1);
    let e = &plan.entries[0];
    assert_eq!(e.hashes, ["a", "b"]);
    assert_eq!(e.disable_auto_tmm, ["b"]);
    assert_eq!(e.completed_at, a.torrent.completed_on, "the later finish");
    // How it describes itself to the move engine, with the larger size.
    assert_eq!(
        (e.title(), e.size_bytes(), e.destination()),
        ("Album", 120, "/seed2")
    );
    assert_eq!(
        (e.phase(), crate::mover::Entry::max_used_percent(e)),
        (0, 90.0)
    );
}

#[test]
fn warnings_relabels_and_unseen_paths() {
    let mut odd = ready("o", "Odd", "/downloads", 10, 5);
    odd.torrent.content_path = "/elsewhere/Odd".into();
    let mut bare = ready("s", "Same", "/downloads", 10, 5);
    bare.torrent.content_path = "/downloads".into();
    bare.group = "/downloads".into();
    let mut parked = Download {
        state: State::Parked,
        relabel: true,
        disable_auto_tmm: true,
        ..ready("p", "Parked", "/seed1", 10, 5)
    };
    parked.torrent.category = "movies".into();
    let plan = Given {
        downloads: vec![ready("l", "Linked", "/downloads", 10, 5), odd, bare, parked],
        usage: vec![("/seed1", 0), ("/seed2", 0)],
        unseen: vec!["/seed1"],
        files: FakeFiles {
            linked: HashSet::from(["/downloads/Linked".to_string()]),
            ..FakeFiles::default()
        },
        ..Given::default()
    }
    .plan();
    assert_eq!(
        moves(&plan),
        [("Linked", "/seed2")],
        "never to the unseen /seed1"
    );
    let warnings = plan.warnings.join("\n");
    for want in [
        "Linked has hard links",
        "Odd: its content (/elsewhere/Odd) isn't inside its save path",
        "Same: its content (/downloads) isn't inside its save path",
    ] {
        assert!(warnings.contains(want), "{warnings}");
    }
    let relabel = Relabel {
        name: "Parked".into(),
        hash: "p".into(),
        category: "movies".into(),
        label: "movies".into(),
        content_path: "/seed1/Parked".into(),
        disable_auto_tmm: true,
    };
    assert_eq!(plan.relabels, [relabel]);
}

/// With removal on, a download done seeding isn't copied to seed storage only to be
/// deleted - unless a cross-seed sharing its files still has to move, which takes it
/// along.
#[test]
fn leaves_what_is_about_to_be_removed() {
    let plan = Given {
        downloads: vec![
            ready("d", "Done", "/downloads", 10, 30),
            ready("p1", "Pair", "/downloads", 10, 30),
            ready("p2", "Pair", "/downloads", 10, 30),
            ready("k", "Keep", "/downloads", 10, 30),
        ],
        usage: vec![("/seed2", 0)],
        leave: vec!["d", "p1"],
        ..Given::default()
    }
    .plan();
    assert_eq!(moves(&plan), [("Keep", "/seed2"), ("Pair", "/seed2")]);
    assert_eq!(plan.entries[1].hashes, ["p1", "p2"]);
    assert_eq!(plan.warnings.len(), 1);
    assert!(plan.warnings[0].starts_with("1 download(s) on the download drive are done seeding"));
}

mod removals {
    use super::*;

    /// A download on seed storage that has seeded this long and met its requirement.
    fn done(hash: &str, name: &str, content_path: &str, seeded_days: i64) -> Download {
        let mut d = Download {
            place: Some(Place {
                tier: downloads_tier("seed", TierRole::Cold, &["/seed"]),
                path: "/seed".into(),
            }),
            state: State::Parked,
            seeding: seeded(seeded_days, true, "default: 14 days"),
            imports: Imports::Confirmed,
            ..ready(hash, name, "/seed", 100, 30)
        };
        d.torrent.content_path = content_path.into();
        d
    }

    fn seeded(count: i64, met: bool, rule: &str) -> Seeding {
        Seeding::Known {
            seeded: days(count),
            required: Some(days(if met { count } else { count + 1 })),
            rule: rule.into(),
        }
    }

    /// One whose seeding isn't done.
    fn not_done(hash: &str, name: &str, content_path: &str) -> Download {
        Download {
            seeding: seeded(3, false, "default: 14 days"),
            ..done(hash, name, content_path, 3)
        }
    }

    fn names(removals: &[Removal]) -> Vec<String> {
        removals.iter().map(|r| r.names.join("+")).collect()
    }

    #[test]
    fn only_finished_cleared_downloads_go() {
        let with = |change: fn(&mut Download), mut d: Download| {
            change(&mut d);
            d
        };
        let library = ["/data/media/In.Library/".to_string(), String::new()];
        let plan = plan_removals(
            &[
                done("a", "Done", "/seed/Done", 30),
                not_done("b", "Still.Seeding", "/seed/Still.Seeding"),
                with(
                    |d| d.seeding = Seeding::Unknown("its trackers haven't been scanned yet"),
                    done("u", "Unscanned", "/seed/Unscanned", 30),
                ),
                with(
                    |d| d.state = State::Active,
                    done("c", "Busy", "/seed/Busy", 30),
                ),
                with(
                    |d| d.state = State::Ignored,
                    done("d", "Transfer", "/seed/Transfer", 30),
                ),
                with(
                    |d| d.place = None,
                    done("e", "Elsewhere", "/elsewhere/E", 30),
                ),
                with(
                    |d| {
                        d.state = State::Waiting;
                        d.imports = Imports::Missing("Radarr hasn't imported it yet".into());
                    },
                    done("f", "Unimported", "/downloads/Unimported", 30),
                ),
                done("g", "In.Library", "/data/media/In.Library", 30),
                done("h", "Around.Library", "/data", 30),
                with(
                    |d| d.state = State::Ready,
                    done("i", "On.Hot", "/downloads/On.Hot", 30),
                ),
                with(
                    |d| d.imports = Imports::NotChecked,
                    done("j", "Unchecked", "/seed/U", 30),
                ),
            ],
            &library,
            25,
        );

        assert_eq!(
            names(&plan.removals),
            ["Done", "On.Hot"],
            "from either drive"
        );
        assert_eq!(plan.removals[0].kept_for, None, "its files go too");
        assert_eq!(plan.removals[0].tier_name, "seed");
        let held: Vec<(&str, &str)> = plan
            .held
            .iter()
            .map(|h| (h.name.as_str(), h.reason.as_str()))
            .collect();
        let in_library =
            "done seeding, but it shares a folder with a library item at /data/media/In.Library/";
        assert_eq!(
            held,
            [
                (
                    "Unimported",
                    "done seeding, but Radarr hasn't imported it yet"
                ),
                ("In.Library", in_library),
                ("Around.Library", in_library),
                (
                    "Unchecked",
                    "done seeding, but its import hasn't been checked"
                ),
            ]
        );
    }

    /// Files a download still needs are never deleted - cross-seeds that are all done
    /// go together, files and all, while a done one sharing with one that isn't leaves
    /// only qBittorrent.
    #[test]
    fn shared_files_stay_while_something_needs_them() {
        let transfer = Download {
            state: State::Ignored,
            ..done("c2", "With.Transfer", "/seed/With.Transfer", 30)
        };
        let plan = plan_removals(
            &[
                done("a1", "Both", "/seed/Both", 40),
                Download {
                    seeding: seeded(20, true, "tracker.example.org: 20 days"),
                    ..done("a2", "Both", "/seed/Both", 20)
                },
                done("b1", "Mixed", "/seed/Mixed", 30),
                not_done("b2", "Mixed", "/seed/Mixed"),
                done("c1", "With.Transfer", "/seed/With.Transfer", 30),
                transfer,
                done("d1", "Pack", "/seed/Pack", 30),
                not_done("d2", "Episode", "/seed/Pack/ep1.mkv"),
                done("e1", "Pack.REPACK", "/seed/Pack.REPACK", 30),
            ],
            &[],
            25,
        );
        let find = |name: &str| plan.removals.iter().find(|r| r.name == name).unwrap();

        let both = find("Both");
        assert_eq!(both.hashes, ["a1", "a2"]);
        assert_eq!(both.kept_for, None);
        // Counted by the one that seeded least, along with the rule that one met.
        assert_eq!(
            (both.seeded, both.rule.as_str()),
            (days(20), "tracker.example.org: 20 days")
        );
        let mixed = find("Mixed");
        assert_eq!(mixed.hashes, ["b1"]);
        assert_eq!(mixed.kept_for.as_deref(), Some("Mixed"));
        assert_eq!(find("With.Transfer").hashes, ["c1"]);
        assert_eq!(
            find("With.Transfer").kept_for.as_deref(),
            Some("With.Transfer")
        );
        assert_eq!(
            find("Pack").kept_for.as_deref(),
            Some("Episode"),
            "it's inside the folder"
        );
        assert_eq!(find("Pack.REPACK").kept_for, None, "only starts the same");
    }

    /// qBittorrent has no content path for a download whose metadata it never got.
    /// With nothing to say which files are its own, it's never removed - and an empty
    /// path matches no library item.
    #[test]
    fn no_content_path_no_removal() {
        let plan = plan_removals(
            &[done("a", "Magnet", "", 30)],
            &["/data/media/Movie A".into()],
            25,
        );
        assert_eq!(plan, RemovalPlan::default());
    }

    #[test]
    fn each_run_is_capped() {
        let plan = plan_removals(
            &[
                done("a", "Oldest", "/seed/Oldest", 90),
                done("p1", "Pair", "/seed/Pair", 50),
                done("p2", "Pair", "/seed/Pair", 50),
                done("b", "Newer", "/seed/Newer", 20),
            ],
            &[],
            2,
        );
        // The longest-seeded first, skipping what doesn't fit the cap.
        assert_eq!(names(&plan.removals), ["Oldest", "Newer"]);
        assert_eq!(names(&plan.deferred), ["Pair+Pair"]);
    }

    #[test]
    fn downloads_are_clustered_by_shared_files() {
        let downloads = [
            done("1", "", "/dl/Show", 1),
            done("2", "", "/dl/Show.S01", 1),
            done("3", "", "/dl/Show/ep.mkv", 1),
            done("4", "", "", 1),
            done("5", "", "/dl/Show/", 1), // 1's path with a trailing slash
        ];
        let clusters: Vec<Vec<&str>> = groups::sharing(&downloads)
            .into_iter()
            .map(|c| c.into_iter().map(|d| d.torrent.hash.as_str()).collect())
            .collect();
        assert_eq!(clusters, [vec!["1", "5", "3"], vec!["2"]]);
    }
}
