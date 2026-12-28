//! The parts of Jellyfin's API that Coldarr calls.

use std::hash::{DefaultHasher, Hash, Hasher};

use serde_json::{Value, json};

use crate::fixture::App;
use crate::http::{Reply, Request};
use crate::library::Library;

const SERVER_ID: &str = "5c0d1a6e3f2b4a8c9d7e6f5a4b3c2d1e";

/// Favorites belong to the first, so Coldarr's per-user union has something to
/// union.
const USERS: [(&str, &str); 2] = [
    ("8a2f6c1d4b3e4f5a9c8d7e6b5a4f3e2d", "alex"),
    ("1b9e8d7c6a5f4e3d2c1b0a9f8e7d6c5b", "sam"),
];

pub fn answer(library: &Library, version: &str, request: &Request) -> Reply {
    let path: Vec<&str> = request.path.split('/').skip(1).collect();
    match (request.method.as_str(), path.as_slice()) {
        ("GET", ["System", "Info"] | ["System", "Info", "Public"]) => ok(json!({
            "Id": SERVER_ID,
            "ServerName": "jellyfin",
            "Version": version,
            "ProductName": "Jellyfin Server",
        })),
        ("GET", ["Users"]) => ok(USERS
            .iter()
            .map(|(id, name)| json!({"Id": id, "Name": name}))
            .collect()),
        ("GET", ["Users", user, "Items"]) => items(library, user, request),
        ("GET", ["ScheduledTasks"]) => ok(json!([{
            "Id": "e1f2a3b4c5d6e7f8a9b0c1d2e3f4a5b6",
            "Key": "UserDataRestore",
            "Name": "Restore user data after move",
            "State": "Idle",
        }])),
        (
            "POST",
            ["Library", "Media", "Updated"]
            | ["Library", "Refresh"]
            | ["Items", _, "Refresh"]
            | ["ScheduledTasks", "Running", _],
        ) => Reply::no_content(),
        _ => Reply::not_found(),
    }
}

fn ok(value: Value) -> Reply {
    Reply::json(200, &value)
}

/// Whatever Radarr/Sonarr have on disk right now. A Movie's Path is its video
/// file; a Series' is its folder.
fn items(library: &Library, user: &str, request: &Request) -> Reply {
    let favorites_only = request.query("Filters").contains("IsFavorite");
    let types = request.query("IncludeItemTypes");
    let state = library.state();
    let mut items = Vec::new();
    for item in &state.items {
        let (kind, path) = match (item.app, item.files().first()) {
            (App::Sonarr, _) => ("Series", item.path()),
            (App::Radarr, Some(file)) => ("Movie", item.path().join(&file.path)),
            (App::Radarr, None) => continue,
        };
        let wanted = types.is_empty() || types.split(',').any(|wanted| wanted == kind);
        let shown = !favorites_only || (item.spec.favorite && user == USERS[0].0);
        if wanted && shown {
            let id = item_id(&path.to_string_lossy());
            items.push(json!({"Id": id, "Name": item.spec.title, "Path": path, "Type": kind}));
        }
    }
    ok(json!({"TotalRecordCount": items.len(), "Items": items}))
}

/// Mimics Jellyfin's path-derived item IDs: a moved item comes back under a new
/// ID, just as it does in real Jellyfin.
fn item_id(path: &str) -> String {
    let half = |half: u8| {
        let mut hasher = DefaultHasher::new();
        (half, path).hash(&mut hasher);
        hasher.finish()
    };
    format!("{:016x}{:016x}", half(0), half(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::library;

    #[test]
    fn favorites_belong_to_the_first_user() {
        let base = tempfile::tempdir().unwrap();
        let (library, _) = library(
            base.path(),
            "
movies:
  - {title: Hedgerow, year: 2008, root: BASE/hot/movies, size: 5, favorite: true}
  - {title: Announced, year: 2030, root: BASE/hot/movies, favorite: true}
series:
  - {title: Precinct Nine, year: 1951, root: BASE/hot/tv, size: 5}
",
        );
        let names = |user: &str, raw_query: &str| -> Vec<String> {
            let request = Request {
                method: "GET".into(),
                path: format!("/Users/{user}/Items"),
                raw_query: raw_query.into(),
                body: Vec::new(),
            };
            let reply = answer(&library, "10", &request);
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            let items = body["Items"].as_array().unwrap();
            assert_eq!(body["TotalRecordCount"], items.len());
            let name = |item: &Value| item["Name"].as_str().unwrap().to_string();
            items.iter().map(name).collect()
        };
        let [(alex, _), (sam, _)] = USERS;
        assert_eq!(names(sam, ""), ["Hedgerow", "Precinct Nine"]);
        assert_eq!(names(alex, "IncludeItemTypes=Series"), ["Precinct Nine"]);
        assert_eq!(
            names(alex, "Filters=IsFavorite&IncludeItemTypes=Movie%2CSeries"),
            ["Hedgerow"]
        );
        assert_eq!(names(sam, "Filters=IsFavorite"), [""; 0]);
    }

    #[test]
    fn ids_follow_the_path() {
        let id = item_id("/data/media/movies/Hedgerow (2008)");
        assert_eq!(id.len(), 32);
        assert_eq!(id, item_id("/data/media/movies/Hedgerow (2008)"));
        assert_ne!(id, item_id("/mnt/sat1/movies/Hedgerow (2008)"));
    }
}
