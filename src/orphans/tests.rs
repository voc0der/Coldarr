use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::testserver::{Reply, Server};
use crate::{jellyfin, plex, qbit};

/// A tier path to scan, and somewhere to keep the results.
struct Fixture {
    root: TempDir,
    _state: TempDir,
    store: Store,
}

impl Fixture {
    fn new() -> Fixture {
        let state = tempfile::tempdir().unwrap();
        Fixture {
            root: tempfile::tempdir().unwrap(),
            store: Store::load(state.path().join("orphans.json").to_str().unwrap()).unwrap(),
            _state: state,
        }
    }

    fn at(&self, name: &str) -> String {
        paths::join(self.root.path().to_str().unwrap(), name)
    }

    fn folder(&self, name: &str) {
        fs::create_dir_all(self.at(name)).unwrap();
    }

    fn file(&self, name: &str, size: usize) {
        self.folder(&paths::dir(name));
        fs::write(self.at(name), vec![0; size]).unwrap();
    }

    fn library(&self) -> Tier {
        Tier {
            name: "library".into(),
            role: TierRole::Cold,
            paths: vec![self.at("")],
            ..Tier::default()
        }
    }

    fn downloads(&self) -> Tier {
        Tier {
            name: "ssd".into(),
            domain: TierDomain::Downloads,
            role: TierRole::Hot,
            paths: vec![format!("{}/", self.at(""))],
            allow_deletes: true,
            ..Tier::default()
        }
    }

    /// Scans, and checks what it found, relative to the tier path.
    #[track_caller]
    fn finds(&self, sources: &Sources, tier: Tier, want: &[&str]) {
        self.store.refresh(sources, &[tier]).unwrap();
        let snapshot = self.store.get();
        let found: Vec<&str> = snapshot
            .candidates
            .iter()
            .map(|c| c.path.as_str())
            .collect();
        let want: Vec<String> = want.iter().map(|name| self.at(name)).collect();
        assert_eq!(found, want);
    }

    #[track_caller]
    fn fails(&self, sources: &Sources, tier: Tier, want: &str) {
        let before = self.store.get();
        let err = format!("{:#}", self.store.refresh(sources, &[tier]).unwrap_err());
        assert!(err.contains(want), "{err}");
        assert_eq!(self.store.get(), before, "a failed scan changes nothing");
    }
}

/// Cuts a folder's permissions until dropped, so it can be cleaned up.
struct Locked(PathBuf);

impl Locked {
    fn new(path: &str, mode: u32) -> Locked {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        Locked(path.into())
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o750));
    }
}

/// Permission bits don't restrict root.
fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

/// Radarr or Sonarr, knowing only these paths.
fn arr(paths: &[String]) -> Server {
    let items: Vec<Value> = paths
        .iter()
        .enumerate()
        .map(|(i, path)| json!({ "id": i + 1, "title": "Item", "path": path }))
        .collect();
    Server::new(move |request| match request.path.as_str() {
        "/api/v3/movie" | "/api/v3/series" => Reply::json(&json!(items)),
        "/api/v3/queue" => Reply::ok(r#"{"records": []}"#),
        _ => Reply::ok("[]"),
    })
}

fn jellyfin_with(path: String) -> Server {
    Server::new(move |request| match request.path.as_str() {
        "/Users" => Reply::ok(r#"[{"Id": "u1"}]"#),
        _ => Reply::json(&json!({ "Items": [{ "Id": "j1", "Path": path }] })),
    })
}

/// A download in qBittorrent, and the files it lists.
#[derive(Clone)]
struct Download {
    save_path: String,
    content_path: String,
    files: Option<&'static [&'static str]>,
}

struct FakeQbit {
    server: Server,
    downloads: Arc<Mutex<Vec<Download>>>,
}

impl FakeQbit {
    /// Holds `(save path, content path)` pairs.
    fn new(downloads: &[(String, String)]) -> FakeQbit {
        let downloads = downloads.iter().map(|(save_path, content_path)| Download {
            save_path: save_path.clone(),
            content_path: content_path.clone(),
            files: None,
        });
        let downloads: Arc<Mutex<Vec<Download>>> = Arc::new(Mutex::new(downloads.collect()));
        let held = downloads.clone();
        let server = Server::new(move |request| {
            let held = held.lock().unwrap();
            if request.path == "/api/v2/torrents/files" {
                let index: usize = request.query("hash").parse().unwrap();
                return match held[index].files {
                    None => Reply::not_found(),
                    Some([]) => Reply::status(500, "boom"),
                    Some(files) => {
                        let files = files.iter().map(|name| json!({ "name": name }));
                        Reply::json(&files.collect())
                    }
                };
            }
            let list = held.iter().enumerate().map(|(i, d)| {
                json!({
                    "hash": i.to_string(), "name": "Download",
                    "save_path": d.save_path, "content_path": d.content_path,
                })
            });
            Reply::json(&list.collect())
        });
        FakeQbit { server, downloads }
    }

    fn sources(&self) -> Sources {
        sources_at(&self.server.url)
    }
}

fn sources_at(url: &str) -> Sources {
    Sources {
        downloaders: vec![Arc::new(qbit::Client::new(url, qbit::Auth::default()))],
        ..Sources::default()
    }
}

/// A known item's own folder (from any service - Jellyfin items count as known even
/// if Radarr/Sonarr never heard of them) is never descended into or flagged, an
/// unrelated folder next to it is reported exactly once at its own root (not per file
/// inside it), and organizational folders above a known item are still walked through
/// to find orphans elsewhere under them.
#[test]
fn prunes_known_items_and_finds_orphans() {
    let f = Fixture::new();
    f.file("Movies/Known Movie/movie.mkv", 100);
    f.file("Movies/Orphaned Movie/movie.mkv", 55);
    f.file("TV/Known Show/Season 01/ep1.mkv", 10);
    f.file("TV/Known Show/Season 02/ep1.mkv", 10);
    f.file("TV/Orphaned Show/Season 01/ep1.mkv", 77);
    f.file("HomeVideos/Vacation 2020/video.mp4", 5);
    f.folder("Music/Artist A");
    f.file("loose.txt", 1);

    let radarr = arr(&[f.at("Movies/Known Movie")]);
    let sonarr = arr(&[f.at("TV/Known Show/")]);
    let lidarr_path = f.at("Music/Artist A") + "/";
    let lidarr = Server::new(move |_| Reply::json(&json!([{ "path": lidarr_path }])));
    let jellyfin = jellyfin_with(f.at("HomeVideos/Vacation 2020"));
    let sources = Sources {
        radarr: Some(Arc::new(RadarrClient::new(&radarr.url, "key"))),
        sonarr: Some(Arc::new(SonarrClient::new(&sonarr.url, "key"))),
        lidarr: Some(Arc::new(LidarrClient::new(&lidarr.url, "key"))),
        media_libraries: vec![Arc::new(jellyfin::Client::new(&jellyfin.url, "key"))],
        ..Sources::default()
    };
    f.finds(
        &sources,
        f.library(),
        &["Movies/Orphaned Movie", "TV/Orphaned Show"],
    );

    let snapshot = f.store.get();
    let movie = Candidate {
        path: f.at("Movies/Orphaned Movie"),
        tier_name: "library".into(),
        tier_role: TierRole::Cold,
        size_bytes: 55,
        ..Candidate::default()
    };
    assert_eq!(snapshot.candidates[0], movie);
    assert_eq!(
        snapshot.candidates[1].size_bytes, 77,
        "not the known show's"
    );
    assert!(!snapshot.scanned_at.is_zero());
    assert_eq!(snapshot.tier_writable, BTreeMap::from([(f.at(""), true)]));
}

/// In a download folder every entry is judged against qBittorrent - folders and loose
/// files alike - while what qBittorrent accounts for, however it lays it out, never
/// is.
#[test]
fn judges_every_entry_in_download_folders() {
    let f = Fixture::new();
    f.folder("Multi.File");
    f.file("Single.mkv", 10);
    f.file("Partial.mkv.!qB", 20); // incomplete, renamed by qBittorrent
    f.folder("movies/Categorized");
    f.file("movies/Old.Leftover.mkv", 30); // removed without its files
    f.file("loose/a.mkv", 1); // a "Don't create subfolder" download
    f.folder("loose/extras"); // whose files include extras/
    f.file("loose/stray", 40); // beside a stray file
    f.file("Gone.Folder/x.mkv", 50);
    symlink("/nowhere", f.at("dangling")).unwrap();

    let top = f.at("");
    let qbit = FakeQbit::new(&[
        (top.clone(), f.at("Multi.File")),
        (top.clone(), f.at("Single.mkv")),
        (top.clone(), f.at("Partial.mkv")),
        (f.at("movies"), f.at("movies/Categorized")),
        (f.at("loose"), f.at("loose")),
        (top.clone(), String::new()), // no metadata yet: no content path
        (top.clone(), top),           // removed since it was listed
    ]);
    qbit.downloads.lock().unwrap()[4].files =
        Some(&["a.mkv", "extras/sub.srt", "../up", "./here", "/rooted"]);
    let want = [
        "Gone.Folder",
        "dangling",
        "loose/stray",
        "movies/Old.Leftover.mkv",
    ];
    f.finds(&qbit.sources(), f.downloads(), &want);

    let snapshot = f.store.get();
    let folder = &snapshot.candidates[0];
    assert!(folder.is_downloads() && !folder.file);
    assert_eq!((folder.size_bytes, folder.tier_name.as_str()), (50, "ssd"));
    let file = &snapshot.candidates[3];
    assert!(file.is_downloads() && file.file);
    assert_eq!(file.size_bytes, 30);

    // A download whose data sits inside a library folder is known there too, and the
    // rest of that folder isn't a download's.
    let library = Fixture::new();
    library.folder("Seeding.From.Library");
    library.folder("Library.Orphan");
    let qbit = FakeQbit::new(&[(library.at(""), library.at("Seeding.From.Library"))]);
    library.finds(&qbit.sources(), library.library(), &["Library.Orphan"]);
    assert!(!library.store.get().candidates[0].is_downloads());
}

/// If any configured service can't say what it tracks, everything it tracks would look
/// orphaned - so the scan fails and keeps the last good result instead of reporting
/// that.
#[test]
fn an_unreachable_service_fails_the_scan() {
    let f = Fixture::new();
    f.folder("Show A");
    f.finds(&Sources::default(), f.library(), &["Show A"]);

    let failing = Server::fixed(500, "boom");
    let (url, none) = (failing.url.as_str(), Sources::default);
    let radarr = Some(Arc::new(RadarrClient::new(url, "key")));
    f.fails(
        &Sources { radarr, ..none() },
        f.library(),
        "fetching radarr movies: ",
    );
    let sonarr = Some(Arc::new(SonarrClient::new(url, "key")));
    f.fails(
        &Sources { sonarr, ..none() },
        f.library(),
        "fetching sonarr series: ",
    );
    let lidarr = Some(Arc::new(LidarrClient::new(url, "key")));
    f.fails(
        &Sources { lidarr, ..none() },
        f.library(),
        "fetching lidarr artists: ",
    );
    let media_libraries: Vec<Arc<dyn MediaLibrary>> = vec![
        Arc::new(jellyfin::Client::new(url, "key")),
        Arc::new(plex::Client::new(url, "key")),
    ];
    for library in media_libraries {
        let want = format!("fetching {} library item paths: ", library.server().app());
        let media_libraries = vec![library];
        f.fails(
            &Sources {
                media_libraries,
                ..none()
            },
            f.library(),
            &want,
        );
    }
    f.fails(
        &sources_at(url),
        f.downloads(),
        "fetching qBittorrent's downloads: ",
    );

    // A loose-layout download whose files can't be listed can't be told apart from the
    // orphans around it, so the scan fails rather than guess.
    let qbit = FakeQbit::new(&[(f.at(""), f.at(""))]);
    qbit.downloads.lock().unwrap()[0].files = Some(&[]);
    let want = r#"fetching qBittorrent's downloads: fetching the files of "Download": "#;
    f.fails(&qbit.sources(), f.downloads(), want);
}

#[test]
fn skips_paths_it_cannot_judge() {
    let f = Fixture::new();
    let missing = Tier {
        paths: vec![f.at("does-not-exist")],
        ..f.library()
    };
    f.finds(&Sources::default(), missing, &[]);
    let warnings = &f.store.get().warnings;
    let want = format!("skipping {}: ", f.at("does-not-exist"));
    assert!(
        warnings.len() == 1 && warnings[0].starts_with(&want),
        "{warnings:?}"
    );

    f.file("stray", 1);
    f.finds(&Sources::default(), f.downloads(), &[]);
    let warnings = &f.store.get().warnings;
    assert!(
        warnings[0].contains("qBittorrent isn't connected"),
        "{warnings:?}"
    );
}

/// The walk is all-or-nothing, wherever in it reading stops.
#[test]
fn an_unreadable_folder_fails_the_scan() {
    if is_root() {
        return;
    }
    let f = Fixture::new();
    f.folder("movies/Seeding");
    f.folder("Orphan");
    f.file("1-stray.mkv", 5);
    let qbit = FakeQbit::new(&[(f.at("movies"), f.at("movies/Seeding"))]);
    for (folder, mode, want) in [
        ("movies", 0o000, format!("reading {}", f.at("movies"))),
        ("Orphan", 0o000, format!("sizing {}", f.at("Orphan"))),
        // Its entries can be listed, but not looked at.
        ("", 0o400, format!("sizing {}", f.at("1-stray.mkv"))),
    ] {
        let _locked = Locked::new(&f.at(folder), mode);
        f.fails(&qbit.sources(), f.downloads(), &want);
    }
}

#[test]
fn finds_out_whether_it_can_write() {
    let f = Fixture::new();
    let top = f.at("");
    if !is_root() {
        let _locked = Locked::new(&top, 0o500);
        f.finds(&Sources::default(), f.library(), &[]);
        let snapshot = f.store.get();
        assert!(!snapshot.tier_writable[&top]);
        assert!(snapshot.tier_write_error[&top].starts_with("Permission denied"));
    }

    // A folder that takes a new file but won't give it up again can't have anything
    // deleted from it either, which is what the probe is for.
    let refuse = |_: &Path| Err(io::Error::other("operation not permitted"));
    let err = probe_writable(&top, refuse).unwrap_err();
    assert_eq!(err.to_string(), "operation not permitted");
}

/// The write test writes, so a downloads tier marked read-only doesn't get one -
/// Coldarr writes nothing there.
#[test]
fn leaves_read_only_download_folders_unwritten() {
    let f = Fixture::new();
    let qbit = FakeQbit::new(&[]);
    for allow_deletes in [false, true] {
        let tier = Tier {
            allow_deletes,
            ..f.downloads()
        };
        f.finds(&qbit.sources(), tier, &[]);
        assert_eq!(!f.store.get().tier_writable.is_empty(), allow_deletes);
    }
}

/// A folder and a file nobody knows, beside a download that's seeding.
fn deletable() -> (Fixture, FakeQbit) {
    let f = Fixture::new();
    f.file("Orphan/x.mkv", 10);
    f.file("stray.mkv", 5);
    f.folder("Seeding");
    let qbit = FakeQbit::new(&[(f.at(""), f.at("Seeding"))]);
    f.finds(&qbit.sources(), f.downloads(), &["Orphan", "stray.mkv"]);
    (f, qbit)
}

#[test]
fn deletes_what_the_scan_found() {
    let (f, qbit) = deletable();
    let sources = qbit.sources();
    let delete = |path: &str| f.store.delete_download(path, &sources, &[f.downloads()]);

    assert_eq!(delete(&f.at("Orphan")).unwrap().size_bytes, 10);
    assert!(!Path::new(&f.at("Orphan")).exists());
    let state = f._state.path().join("orphans.json");
    let saved = Store::load(state.to_str().unwrap()).unwrap().get();
    assert_eq!(saved, f.store.get());
    assert_eq!(saved.candidates.len(), 1);

    delete(&(f.at("stray.mkv") + "/")).unwrap();
    assert!(!Path::new(&f.at("stray.mkv")).exists());
    assert!(Path::new(&f.at("Seeding")).exists());
}

/// What couldn't be deleted is still there, so it stays on the list.
#[test]
fn a_failed_delete_keeps_the_orphan_listed() {
    if is_root() {
        return;
    }
    let (f, qbit) = deletable();
    let _locked = Locked::new(&f.at(""), 0o500);
    let stray = f.at("stray.mkv");
    let err = f
        .store
        .delete_download(&stray, &qbit.sources(), &[f.downloads()]);
    assert_eq!(err.unwrap_err().to_string(), format!("deleting {stray}"));
    assert_eq!(f.store.get().candidates.len(), 2);
}

#[test]
fn deletes_nothing_it_is_unsure_of() {
    let (f, qbit) = deletable();
    let orphan = f.at("Orphan");
    #[track_caller]
    fn refused(f: &Fixture, path: &str, sources: &Sources, tier: Tier, want: &str) {
        let result = f.store.delete_download(path, sources, &[tier]);
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains(want), "{err}");
    }
    let sources = qbit.sources();
    refused(
        &f,
        &orphan,
        &Sources::default(),
        f.downloads(),
        "qBittorrent isn't connected",
    );
    let etc = "/etc".to_string();
    for unlisted in [&f.at("Seeding"), &f.at(""), &etc, &f.at("Orphan/x.mkv")] {
        refused(
            &f,
            unlisted,
            &sources,
            f.downloads(),
            "isn't on the list from the last scan",
        );
    }
    let changed = |change: fn(&mut Tier)| {
        let mut tier = f.downloads();
        change(&mut tier);
        tier
    };
    let read_only = changed(|t| t.allow_deletes = false);
    refused(
        &f,
        &orphan,
        &sources,
        read_only,
        r#"tier "ssd" is read-only"#,
    );
    let renamed = changed(|t| t.name = "other".into());
    refused(&f, &orphan, &sources, renamed, "no longer a downloads tier");
    let library = changed(|t| t.domain = TierDomain::default());
    refused(&f, &orphan, &sources, library, "no longer a downloads tier");
    let elsewhere = changed(|t| t.paths = vec!["/elsewhere".into()]);
    refused(
        &f,
        &orphan,
        &sources,
        elsewhere,
        r#"isn't inside any of tier "ssd"'s paths"#,
    );
    let itself = Tier {
        paths: vec![orphan.clone()],
        ..f.downloads()
    };
    refused(&f, &orphan, &sources, itself, "isn't inside any of tier");
    let down = sources_at(&Server::unreachable());
    refused(&f, &orphan, &down, f.downloads(), "is still orphaned: ");

    // A tier path that isn't healthy stops everything, even with the orphan still
    // listed.
    let (top, away) = (f.at(""), f.at("") + ".away");
    fs::rename(&top, &away).unwrap();
    fs::write(&top, "").unwrap();
    refused(
        &f,
        &orphan,
        &sources,
        f.downloads(),
        "refusing to delete from",
    );
    fs::remove_file(&top).unwrap();
    fs::rename(&away, &top).unwrap();
    assert!(Path::new(&orphan).exists());

    // A download added since the scan now uses the folder.
    let new = Download {
        save_path: orphan.clone(),
        content_path: f.at("Orphan/x.mkv"),
        files: None,
    };
    qbit.downloads.lock().unwrap().push(new);
    refused(&f, &orphan, &sources, f.downloads(), "is in use now");
    assert!(Path::new(&orphan).exists());
    qbit.downloads.lock().unwrap().pop();

    fs::remove_dir_all(&orphan).unwrap();
    refused(
        &f,
        &orphan,
        &sources,
        f.downloads(),
        &format!("checking {orphan}: "),
    );
}

#[test]
fn reads_a_cache_from_before_downloads_tiers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("orphans.json");
    let cache = r#"{
        "candidates": [{"path": "/cold/X", "tier_name": "cold", "tier_role": "cold", "size_bytes": 7}],
        "scanned_at": "2026-05-01T10:00:00Z",
        "tier_writable": null
    }"#;
    fs::write(&path, cache).unwrap();
    let snapshot = Store::load(path.to_str().unwrap()).unwrap().get();
    let candidate = &snapshot.candidates[0];
    assert_eq!(
        (candidate.path.as_str(), candidate.size_bytes),
        ("/cold/X", 7)
    );
    assert!(!candidate.is_downloads() && !candidate.file);
    assert_eq!(
        snapshot.scanned_at,
        Time::parse("2026-05-01T10:00:00Z").unwrap()
    );
}

/// The files are gone either way, which is the part to be told apart from a failed delete.
#[test]
fn a_deletion_that_cant_be_recorded_says_so() {
    let (f, qbit) = deletable();
    fs::create_dir(f._state.path().join("orphans.json.tmp")).unwrap(); // in the way of a save
    let stray = f.at("stray.mkv");
    let err = f
        .store
        .delete_download(&stray, &qbit.sources(), &[f.downloads()]);
    assert!(format!("{:#}", err.unwrap_err()).starts_with("writing "));
    assert!(!Path::new(&stray).exists());
}
