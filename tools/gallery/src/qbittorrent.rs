//! The parts of qBittorrent's API that the gallery's scenes use. It can't delete
//! anything.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::thread;

use serde_json::{Map, Value, json};

use crate::http::{Reply, Request};
use crate::library::{Download, Library};

pub fn answer(library: &Arc<Library>, version: &str, request: &Request) -> Reply {
    let Some(path) = request.path.strip_prefix("/api/v2/") else {
        return Reply::not_found();
    };
    match (request.method.as_str(), path) {
        ("GET", "app/version") => Reply::text(200, version),
        ("GET", "torrents/info") => {
            let hashes = request.query("hashes");
            let state = library.state();
            let wanted = |d: &&Download| hashes.is_empty() || has(&hashes, d);
            ok(state.downloads.iter().filter(wanted).map(render).collect())
        }
        ("GET", "torrents/categories") => {
            let state = library.state();
            let used = state.downloads.iter().map(|d| d.spec.category.as_str());
            let category = |name: &str| (name.into(), json!({"name": name, "savePath": ""}));
            let categories: Map<_, _> = used.chain(["seed"]).map(category).collect();
            ok(categories.into())
        }
        ("GET", "torrents/tags") => {
            let state = library.state();
            let tags: BTreeSet<&String> =
                state.downloads.iter().flat_map(|d| &d.spec.tags).collect();
            ok(json!(tags))
        }
        ("GET", "torrents/trackers") => about(library, request, |download| {
            let hosts = download.spec.trackers.iter();
            hosts.map(|host| json!({"url": announce(host)})).collect()
        }),
        ("GET", "torrents/files") => about(library, request, |download| {
            let name = |path: &str| format!("{}/{path}", download.spec.name);
            let files = download.files();
            files
                .iter()
                .map(|f| json!({"name": name(&f.path)}))
                .collect()
        }),
        ("POST", "torrents/setCategory") => set_category(library, request),
        ("POST", "torrents/setLocation") => set_location(library, request),
        _ => Reply::not_found(),
    }
}

fn ok(value: Value) -> Reply {
    Reply::json(200, &value)
}

fn announce(host: &str) -> String {
    format!("https://{host}/announce")
}

/// Whether a download is one of these hashes, separated by `|`.
fn has(hashes: &str, download: &Download) -> bool {
    hashes.split('|').any(|hash| hash == download.hash)
}

fn render(download: &Download) -> Value {
    let spec = &download.spec;
    let (progress, left) = match download.completed_on {
        0 => (0.45, spec.size * 55 / 100),
        _ => (1.0, 0),
    };
    json!({
        "hash": download.hash,
        "name": spec.name,
        "state": spec.state,
        "category": spec.category,
        "tags": spec.tags.join(", "),
        "save_path": spec.root,
        "content_path": download.path(),
        "completion_on": download.completed_on,
        "seeding_time": (spec.seeded_days * 86400.0) as i64,
        "size": spec.size,
        "amount_left": left,
        "progress": progress,
        "auto_tmm": spec.auto_tmm,
        "tracker": spec.trackers.first().map(|host| announce(host)),
    })
}

/// Answers with something about the one download a request names.
fn about(library: &Library, request: &Request, show: impl Fn(&Download) -> Value) -> Reply {
    let hash = request.query("hash");
    let state = library.state();
    match state.downloads.iter().find(|d| d.hash == hash) {
        Some(download) => ok(show(download)),
        None => Reply::not_found(),
    }
}

fn set_category(library: &Library, request: &Request) -> Reply {
    if request.form("category") != "seed" {
        return Reply::text(409, "gallery only supports the seed category");
    }
    let hashes = request.form("hashes");
    for download in &mut library.state().downloads {
        if has(&hashes, download) {
            download.spec.category = "seed".into();
        }
    }
    Reply::text(200, "")
}

/// Moves downloads that share their content, as cross-seeds do.
fn set_location(library: &Arc<Library>, request: &Request) -> Reply {
    // Coldarr keeps category folders (/downloads/movies becomes /seed/movies), but
    // every destination must stay on seed storage. This is the folder it knows,
    // never the one in the request, so nothing from a request reaches the
    // filesystem.
    let location = request.form("location");
    let wanted = Path::new(&location);
    let Some(root) = library.seed_folders.iter().find(|root| *root == wanted) else {
        return Reply::text(400, "not a configured seed path");
    };

    let mut state = library.state();
    let mut group: Vec<usize> = Vec::new();
    for hash in request.form("hashes").split('|') {
        let Some(at) = state.downloads.iter().position(|d| d.hash == hash) else {
            return Reply::not_found();
        };
        let download = &state.downloads[at];
        let settled = download.completed_on != 0
            && !download.spec.auto_tmm
            && download.spec.state != "moving";
        let shared = group
            .first()
            .is_none_or(|first| state.downloads[*first].path() == download.path());
        if !settled || !shared {
            return Reply::text(409, "downloads must be settled and share the same content");
        }
        group.push(at);
    }
    for at in &group {
        state.downloads[*at].spec.state = "moving".into();
    }

    let first = &state.downloads[group[0]];
    let (from, files) = (first.path(), first.files());
    let (library, root) = (library.clone(), root.clone());
    thread::spawn(move || {
        let moved = library.relocate(&from, &root, &files);
        if let Err(e) = &moved {
            eprintln!("gallery: qbittorrent: {e:#}");
        }
        let mut state = library.state();
        for at in group {
            let spec = &mut state.downloads[at].spec;
            if moved.is_ok() {
                spec.root = root.clone();
                spec.state = "stalledUP".into();
            } else {
                spec.state = "error".into();
            }
        }
    });
    Reply::text(200, "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::{library, wait};

    fn get(library: &Arc<Library>, target: &str) -> Reply {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let request = Request {
            method: "GET".into(),
            path: format!("/api/v2/torrents/{path}"),
            raw_query: query.into(),
            body: Vec::new(),
        };
        answer(library, "v5.2.0", &request)
    }

    fn post(library: &Arc<Library>, path: &str, form: &[(&str, &str)]) -> u16 {
        let mut body = form_urlencoded::Serializer::new(String::new());
        let request = Request {
            method: "POST".into(),
            path: format!("/api/v2/torrents/{path}"),
            raw_query: String::new(),
            body: body.extend_pairs(form).finish().into(),
        };
        answer(library, "v5.2.0", &request).status
    }

    #[test]
    fn cross_seeds_move_together() {
        let base = tempfile::tempdir().unwrap();
        let (library, _) = library(
            base.path(),
            "
downloads:
  - {name: Film, root: BASE/downloads/movies, size: 4096, category: movies, completed_days_ago: 5}
  - {name: Film, root: BASE/downloads/movies, size: 4096, category: movies, completed_days_ago: 5}
",
        );
        let [first, second] = [0, 1].map(|at| library.state().downloads[at].hash.clone());
        let hashes = format!("{first}|{second}");
        let destination = base.path().join("seed/movies");
        let move_to = |folder: &Path| {
            let folder = folder.to_str().unwrap();
            post(
                &library,
                "setLocation",
                &[("hashes", &hashes), ("location", folder)],
            )
        };
        assert_eq!(move_to(&base.path().join("outside")), 400);
        assert_eq!(move_to(&destination), 200);
        assert_eq!(move_to(&destination), 409, "already moving");
        wait(&library, |state| state.downloads[0].spec.state != "moving");

        let info = get(&library, &format!("info?hashes={first}"));
        let info: Value = serde_json::from_slice(&info.body).unwrap();
        assert_eq!(info.as_array().unwrap().len(), 1);
        assert_eq!(info[0]["state"], "stalledUP");
        assert_eq!(info[0]["save_path"], json!(destination));
        // Coldarr relabels it once it has confirmed the move.
        assert_eq!(info[0]["category"], "movies");
        assert!(!base.path().join("downloads/movies/Film").exists());
        let moved = std::fs::metadata(destination.join("Film/content.mkv"));
        assert_eq!(moved.unwrap().len(), 4096);

        let relabel = |category| {
            post(
                &library,
                "setCategory",
                &[("hashes", &hashes), ("category", category)],
            )
        };
        assert_eq!(relabel("tv"), 409);
        assert_eq!(relabel("seed"), 200);
        for download in &library.state().downloads {
            assert_eq!(download.spec.root, destination);
            assert_eq!(download.spec.category, "seed");
            assert_eq!(download.spec.state, "stalledUP");
        }
    }

    #[test]
    fn only_settled_downloads_that_share_content_move() {
        let base = tempfile::tempdir().unwrap();
        let (library, _) = library(
            base.path(),
            "
downloads:
  - {name: Done, root: BASE/downloads, size: 100, completed_days_ago: 5, tags: [b, a]}
  - {name: Other, root: BASE/downloads, size: 100, completed_days_ago: 5, tags: [b]}
  - {name: Managed, root: BASE/downloads, size: 100, completed_days_ago: 5, auto_tmm: true}
  - {name: Partial, root: BASE/downloads, size: 100, state: downloading}
",
        );
        let hashes: Vec<String> = library
            .state()
            .downloads
            .iter()
            .map(|d| d.hash.clone())
            .collect();
        let seed = base.path().join("seed");
        let move_to_seed = |hashes: &str| {
            let location = seed.to_str().unwrap();
            post(
                &library,
                "setLocation",
                &[("hashes", hashes), ("location", location)],
            )
        };
        assert_eq!(move_to_seed(&hashes[..2].join("|")), 409);
        assert_eq!(move_to_seed(&hashes[2]), 409);
        assert_eq!(move_to_seed(&hashes[3]), 409);
        assert_eq!(move_to_seed("feed"), 404);
        assert_eq!(move_to_seed(""), 404);

        let info: Value = serde_json::from_slice(&get(&library, "info").body).unwrap();
        assert_eq!(info[0]["tags"], "b, a");
        assert_eq!(info[3]["amount_left"], 55);
        assert_eq!(info[3]["completion_on"], 0);
        assert_eq!(get(&library, "tags").body, br#"["a","b"]"#);
        let files = get(&library, &format!("files?hash={}", hashes[0]));
        assert_eq!(files.body, br#"[{"name":"Done/content.mkv"}]"#);
        let trackers = get(&library, &format!("trackers?hash={}", hashes[0]));
        assert_eq!(
            trackers.body,
            br#"[{"url":"https://tracker.example.org/announce"}]"#
        );
        assert_eq!(get(&library, "files?hash=feed").status, 404);
    }
}
