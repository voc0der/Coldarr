//! The parts of Radarr's and Sonarr's APIs that Coldarr calls.

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::fixture::App;
use crate::http::{Reply, Request};
use crate::library::{Command, Item, Library};

/// Answers one request to `app`.
pub fn answer(library: &Arc<Library>, app: App, version: &str, request: &Request) -> Reply {
    let (app_name, collection) = match app {
        App::Radarr => ("Radarr", "movie"),
        App::Sonarr => ("Sonarr", "series"),
    };
    let Some(path) = request.path.strip_prefix("/api/v3/") else {
        return Reply::not_found();
    };
    let path: Vec<&str> = path.split('/').collect();
    match (request.method.as_str(), path.as_slice()) {
        ("GET", ["system", "status"]) => ok(json!({"appName": app_name, "version": version})),
        ("GET", [name]) if *name == collection => {
            let state = library.state();
            ok(state.items(app).map(|item| render(library, item)).collect())
        }
        ("GET", [name, id]) if *name == collection => {
            let state = library.state();
            let mut items = state.items(app);
            match items.find(|item| item.id.to_string() == *id) {
                Some(item) => ok(render(library, item)),
                None => not_found(),
            }
        }
        ("PUT", [name, "editor"]) if *name == collection => edit(library, app, request),
        ("GET", ["tag"]) => ok(numbered("label", &library.tags)),
        ("GET", ["qualityprofile"]) => ok(numbered("name", &library.profiles)),
        ("GET", ["queue"]) => queue(library, app),
        ("GET", ["history"]) => history(library, app, &request.query("downloadId")),
        ("GET", ["wanted", "cutoff"]) => cutoff(library, app, request),
        ("GET", ["command"]) => {
            let state = library.state();
            let commands = state.commands.iter().filter(|c| c.app == app);
            ok(commands.map(render_command).collect())
        }
        ("GET", ["command", id]) => {
            let state = library.state();
            let mut commands = state.commands.iter().filter(|c| c.app == app);
            match commands.find(|command| command.id.to_string() == *id) {
                Some(command) => ok(render_command(command)),
                None => not_found(),
            }
        }
        ("POST", ["command"]) => run_command(library, app, request),
        _ => Reply::not_found(),
    }
}

fn ok(value: Value) -> Reply {
    Reply::json(200, &value)
}

fn not_found() -> Reply {
    Reply::json(404, &json!({"message": "NotFound"}))
}

fn bad_request(message: &str) -> Reply {
    Reply::json(400, &json!({"message": message}))
}

fn numbered(field: &str, names: &[String]) -> Value {
    let name = |(index, name)| json!({"id": index + 1, field: name});
    names.iter().enumerate().map(name).collect()
}

/// The ID of `name` in a list that [`numbered`] shows.
fn number(names: &[String], name: &str) -> usize {
    names.iter().position(|n| n == name).map_or(0, |i| i + 1)
}

/// One item as Radarr's /movie or Sonarr's /series returns it.
fn render(library: &Library, item: &Item) -> Value {
    let spec = &item.spec;
    let tags = spec.tags.iter().map(|tag| number(&library.tags, tag));
    let mut shown = json!({
        "id": item.id,
        "title": spec.title,
        "titleSlug": item.slug(),
        "year": spec.year,
        "path": item.path(),
        "rootFolderPath": spec.root,
        "qualityProfileId": number(&library.profiles, &spec.profile),
        "monitored": spec.monitored,
        "added": item.added.to_string(),
        "tags": tags.collect::<Vec<_>>(),
        "status": item.status(),
    });
    match item.app {
        App::Radarr => {
            shown["hasFile"] = item.has_file().into();
            shown["sizeOnDisk"] = spec.size.into();
        }
        App::Sonarr => {
            shown["ended"] = (item.status() == "ended").into();
            shown["seasonCount"] = spec.seasons.into();
            if let Some(aired) = item.last_aired {
                shown["previousAiring"] = aired.to_string().into();
            }
            shown["statistics"] = json!({
                "sizeOnDisk": spec.size,
                "episodeFileCount": item.files().len(),
                "seasonCount": spec.seasons,
            });
        }
    }
    shown
}

fn render_command(command: &Command) -> Value {
    let mut shown = json!({
        "id": command.id,
        "name": command.name,
        "status": command.status,
    });
    if let Some(message) = &command.message {
        shown["message"] = message.as_str().into();
    }
    shown
}

/// The download queue: items the fixture marks as downloading, and downloads that
/// are yet to be imported.
fn queue(library: &Library, app: App) -> Reply {
    let state = library.state();
    let mut records = Vec::new();
    for item in state.items(app).filter(|item| item.spec.downloading) {
        let id_field = match app {
            App::Radarr => "movieId",
            App::Sonarr => "seriesId",
        };
        records.push(json!({"id": 1000 + item.id, id_field: item.id, "status": "downloading"}));
    }
    for download in &state.downloads {
        if download.spec.imported_by == Some(app) && download.spec.queued {
            let hash = download.hash.to_uppercase();
            records.push(json!({"downloadId": hash, "status": "downloading"}));
        }
    }
    ok(json!({"page": 1, "totalRecords": records.len(), "records": records}))
}

/// What was imported from the download with this hash, which is how Coldarr checks
/// real ones.
fn history(library: &Library, app: App, hash: &str) -> Reply {
    let state = library.state();
    let mut records = Vec::new();
    for download in &state.downloads {
        if download.spec.imported_by == Some(app)
            && download.spec.imported
            && download.hash.eq_ignore_ascii_case(hash)
        {
            let hash = download.hash.to_uppercase();
            records.push(json!({"downloadId": hash, "eventType": "downloadFolderImported"}));
        }
    }
    ok(json!({"records": records}))
}

/// Radarr's cutoff list is movies; Sonarr's is episodes, one standing in for each
/// cutoff-unmet series here.
fn cutoff(library: &Library, app: App, request: &Request) -> Reply {
    let number = |name, fallback: usize| request.query(name).parse().unwrap_or(fallback).max(1);
    let (page, size) = (number("page", 1), number("pageSize", 10));
    let state = library.state();
    let unmet: Vec<&Item> = state
        .items(app)
        .filter(|item| item.spec.cutoff_unmet && item.spec.monitored)
        .collect();
    let on_page = unmet.iter().skip((page - 1) * size).take(size);
    let records: Vec<Value> = on_page
        .map(|item| match app {
            App::Radarr => json!({"id": item.id, "title": item.spec.title}),
            App::Sonarr => json!({"id": 5000 + item.id, "seriesId": item.id}),
        })
        .collect();
    ok(json!({
        "page": page,
        "pageSize": size,
        "totalRecords": unmet.len(),
        "records": records,
    }))
}

/// Finishes any command (a rescan) at once: sizes are always read live, so there
/// is nothing to rescan.
fn run_command(library: &Library, app: App, request: &Request) -> Reply {
    #[derive(Deserialize)]
    struct Wanted {
        name: String,
    }
    match serde_json::from_slice::<Wanted>(&request.body) {
        Ok(wanted) if !wanted.name.is_empty() => {
            let mut state = library.state();
            let command = state.add_command(app, &wanted.name, "completed");
            Reply::json(201, &render_command(command))
        }
        _ => bad_request("command name required"),
    }
}

fn edit(library: &Arc<Library>, app: App, request: &Request) -> Reply {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Edit {
        #[serde(alias = "movieIds", alias = "seriesIds")]
        ids: Vec<usize>,
        root_folder_path: String,
        #[serde(default)]
        move_files: bool,
    }
    let edit: Edit = match serde_json::from_slice(&request.body) {
        Ok(edit) => edit,
        Err(e) => return bad_request(&e.to_string()),
    };
    // The folder it knows, never the one in the request, so nothing from a request
    // reaches the filesystem.
    let wanted = Path::new(&edit.root_folder_path);
    let Some(root) = library.root_folders.iter().find(|root| *root == wanted) else {
        return bad_request(&format!(
            "root folder {} is not a configured root folder",
            edit.root_folder_path
        ));
    };
    let name = match app {
        App::Radarr => "BulkMoveMovie",
        App::Sonarr => "BulkMoveSeries",
    };
    if edit.move_files {
        for id in edit.ids {
            library.start_move(app, name, id, root);
        }
    }
    Reply::json(202, &json!([]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::{library, wait};

    fn send(
        library: &Arc<Library>,
        app: App,
        method: &str,
        target: &str,
        body: &str,
    ) -> (u16, Value) {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let request = Request {
            method: method.into(),
            path: format!("/api/v3/{path}"),
            raw_query: query.into(),
            body: body.into(),
        };
        let reply = answer(library, app, "6.0", &request);
        let body = serde_json::from_slice(&reply.body).unwrap_or_default();
        (reply.status, body)
    }

    #[test]
    fn a_move_lands_on_the_other_drive() {
        let base = tempfile::tempdir().unwrap();
        let (library, _) = library(
            base.path(),
            "
series:
  - {title: Tidewater County, year: 2024, root: BASE/hot/tv, size: 8000, tags: [keep-hot]}
",
        );
        let send = |method, target, body: &str| send(&library, App::Sonarr, method, target, body);
        let show = || send("GET", "series/1", "").1;
        assert_eq!(show()["statistics"]["episodeFileCount"], 8);
        assert_eq!(show()["tags"], json!([1]));
        assert_eq!(send("GET", "series/2", "").0, 404);
        assert_eq!(send("GET", "movie", "").0, 404);

        let to = |root: &str| {
            let root = base.path().join(root);
            json!({"seriesIds": [1, 2], "rootFolderPath": root, "moveFiles": true}).to_string()
        };
        let (status, refused) = send("PUT", "series/editor", &to("elsewhere"));
        assert_eq!(status, 400);
        let reason = refused["message"].as_str().unwrap();
        assert!(
            reason.ends_with("is not a configured root folder"),
            "{reason}"
        );

        let from = base.path().join("hot/tv/Tidewater County (2024)");
        assert_eq!(show()["path"], json!(from));
        assert_eq!(
            send("PUT", "series/editor", &to("cold/tv")),
            (202, json!([]))
        );
        assert_eq!(show()["path"], json!(from), "until the copy lands");
        let (_, commands) = send("GET", "command", "");
        assert_eq!(
            commands,
            json!([{"id": 1, "name": "BulkMoveSeries", "status": "started"}])
        );
        wait(&library, |state| state.commands[0].status != "started");
        assert_eq!(send("GET", "command/1", "").1["status"], "completed");
        assert_eq!(show()["rootFolderPath"], json!(base.path().join("cold/tv")));
        assert!(!from.exists());
        let season = base
            .path()
            .join("cold/tv/Tidewater County (2024)/Season 01");
        let sizes = season.read_dir().unwrap();
        let sizes = sizes.map(|file| file.unwrap().metadata().unwrap().len());
        assert_eq!(sizes.sum::<u64>(), 8000);
    }

    #[test]
    fn a_move_that_fails_says_so() {
        let base = tempfile::tempdir().unwrap();
        let (library, _) = library(
            base.path(),
            "movies: [{title: Hedgerow, year: 2008, root: BASE/hot/movies, size: 10}]",
        );
        std::fs::remove_dir(base.path().join("cold/movies")).unwrap();
        std::fs::write(base.path().join("cold/movies"), "in the way").unwrap();
        let root = base.path().join("cold/movies");
        library.start_move(App::Radarr, "BulkMoveMovie", 1, &root);
        wait(&library, |state| state.commands[0].status == "failed");
        let (_, command) = send(&library, App::Radarr, "GET", "command/1", "");
        let message = command["message"].as_str().unwrap();
        assert!(message.contains("cold/movies"), "{message}");
        let (_, movie) = send(&library, App::Radarr, "GET", "movie/1", "");
        assert_eq!(
            movie["rootFolderPath"],
            json!(base.path().join("hot/movies"))
        );
    }

    #[test]
    fn commands_finish_at_once() {
        let base = tempfile::tempdir().unwrap();
        let (library, _) = library(base.path(), "");
        let send = |method, target, body: &str| send(&library, App::Radarr, method, target, body);
        let rescan = json!({"id": 1, "name": "RescanMovie", "status": "completed"});
        assert_eq!(
            send(
                "POST",
                "command",
                r#"{"name": "RescanMovie", "movieId": 3}"#
            ),
            (201, rescan.clone())
        );
        assert_eq!(send("GET", "command/1", ""), (200, rescan));
        assert_eq!(send("GET", "command/2", "").0, 404);
        assert_eq!(send("POST", "command", "{}").0, 400);
    }

    #[test]
    fn cutoffs_come_in_pages() {
        let base = tempfile::tempdir().unwrap();
        let (library, _) = library(
            base.path(),
            "
movies:
  - {title: One, year: 2001, root: BASE/hot/movies, cutoff_unmet: true}
  - {title: Two, year: 2002, root: BASE/hot/movies}
  - {title: Three, year: 2003, root: BASE/hot/movies, cutoff_unmet: true, monitored: false}
  - {title: Four, year: 2004, root: BASE/hot/movies, cutoff_unmet: true}
",
        );
        let page = |query: &str| {
            let target = format!("wanted/cutoff?{query}");
            send(&library, App::Radarr, "GET", &target, "").1
        };
        let first = page("page=1&pageSize=1");
        assert_eq!(first["totalRecords"], 2);
        assert_eq!(first["records"], json!([{"id": 1, "title": "One"}]));
        let second = page("page=2&pageSize=1");
        assert_eq!(second["records"], json!([{"id": 4, "title": "Four"}]));
        assert_eq!(page("page=3&pageSize=1")["records"], json!([]));
        assert_eq!(page("")["records"].as_array().unwrap().len(), 2);
    }

    /// Coldarr decides whether a download is done with from these.
    #[test]
    fn import_evidence_goes_by_hash() {
        let base = tempfile::tempdir().unwrap();
        let (library, _) = library(
            base.path(),
            "
downloads:
  - {name: A, root: BASE/downloads, size: 1, imported_by: radarr, imported: true}
  - {name: B, root: BASE/downloads, size: 1, imported_by: sonarr, queued: true}
",
        );
        let hashes: Vec<String> = library
            .state()
            .downloads
            .iter()
            .map(|d| d.hash.clone())
            .collect();
        let found = |app, target: &str| {
            let (status, body) = send(&library, app, "GET", target, "");
            assert_eq!(status, 200);
            body["records"].as_array().unwrap().clone()
        };
        let of = |hash: &str| format!("history?downloadId={}", hash.to_uppercase());
        let imported = found(App::Radarr, &of(&hashes[0]));
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0]["downloadId"], hashes[0].to_uppercase());
        assert_eq!(found(App::Radarr, &of(&hashes[1])).len(), 0, "another hash");
        assert_eq!(found(App::Sonarr, &of(&hashes[0])).len(), 0, "another app");
        let queued = found(App::Sonarr, "queue");
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0]["downloadId"], hashes[1].to_uppercase());
        assert_eq!(found(App::Radarr, "queue").len(), 0);
    }
}
