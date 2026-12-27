//! Stand-ins for the apps, which do what they're asked so an apply runs for real.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::testserver::{Reply, Request, Server};
use crate::time::{Time, days};

pub fn movie(id: i64, title: &str, root: &str) -> Value {
    json!({
        "id": id, "title": title, "titleSlug": format!("slug-{id}"),
        "path": format!("{root}/{title}"), "rootFolderPath": root,
        "monitored": true, "hasFile": true, "added": "2020-01-01T00:00:00Z",
        "sizeOnDisk": 5_000_000, "status": "released",
    })
}

/// Radarr. Moves only change the path it reports, which is what the mover goes by when disk
/// usage can't show growth.
pub struct Radarr {
    pub server: Server,
    state: Arc<Mutex<RadarrState>>,
}

#[derive(Default)]
pub struct RadarrState {
    pub movies: Vec<Value>,
    pub tags: Value,
    /// How many move commands it's still carrying out.
    pub moving: usize,
    /// Downloads in its queue, by ID.
    pub queue: Vec<String>,
    /// Downloads it has imported, by their ID in qBittorrent.
    pub imported: HashSet<String>,
    /// Paths that answer 500.
    pub failing: HashSet<&'static str>,
}

impl Radarr {
    pub fn new(movies: Vec<Value>) -> Radarr {
        let state = Arc::new(Mutex::new(RadarrState {
            movies,
            ..RadarrState::default()
        }));
        let shared = state.clone();
        let server = Server::new(move |request| shared.lock().unwrap().answer(request));
        Radarr { server, state }
    }

    pub fn state(&self) -> MutexGuard<'_, RadarrState> {
        self.state.lock().unwrap()
    }

    /// Makes a path answer 500 from now on.
    pub fn fail(&self, path: &'static str) {
        self.state().failing.insert(path);
    }

    /// The moves it was asked for.
    pub fn moves(&self) -> Vec<Value> {
        let requests = self.server.requests_to("/api/v3/movie/editor");
        requests.iter().map(Request::json).collect()
    }
}

impl RadarrState {
    fn answer(&mut self, request: &Request) -> Reply {
        if self.failing.contains(request.path.as_str()) {
            return Reply::status(500, "boom");
        }
        let records = |records: Vec<Value>| {
            Reply::json(&json!({ "totalRecords": records.len(), "records": records }))
        };
        match (
            request.method.as_str(),
            request.path.strip_prefix("/api/v3/").unwrap(),
        ) {
            ("GET", "movie") => Reply::json(&json!(self.movies)),
            ("PUT", "movie/editor") => {
                let body = request.json();
                let root = body["rootFolderPath"].as_str().unwrap();
                let asked = body["movieIds"].as_array().unwrap();
                for movie in self.movies.iter_mut().filter(|m| asked.contains(&m["id"])) {
                    movie["path"] = json!(format!("{root}/{}", movie["title"].as_str().unwrap()));
                    movie["rootFolderPath"] = json!(root);
                }
                Reply::ok("[]")
            }
            ("GET", "tag") if !self.tags.is_null() => Reply::json(&self.tags),
            ("GET", "queue") => records(
                self.queue
                    .iter()
                    .map(|id| json!({ "downloadId": id }))
                    .collect(),
            ),
            ("GET", "wanted/cutoff") => records(Vec::new()),
            ("GET", "history") => {
                let id = request.query("downloadId");
                let record = json!({ "downloadId": id, "eventType": "downloadFolderImported" });
                let imported = self.imported.contains(&id.to_lowercase());
                records(imported.then_some(record).into_iter().collect())
            }
            ("GET", "command") => {
                let command = json!({ "id": 1, "name": "MoveMovie", "status": "started" });
                Reply::json(&json!(vec![command; self.moving]))
            }
            (_, "command" | "command/1") => Reply::ok(r#"{"id": 1, "status": "completed"}"#),
            (_, path) => {
                let id = path
                    .strip_prefix("movie/")
                    .and_then(|id| id.parse::<i64>().ok());
                let movie = self
                    .movies
                    .iter()
                    .find(|m| m["id"].as_i64() == id && id.is_some());
                match (id, movie) {
                    (Some(_), None) => Reply::not_found(),
                    (_, Some(movie)) => Reply::json(movie),
                    _ => Reply::ok("[]"),
                }
            }
        }
    }
}

/// qBittorrent. It really moves and deletes what it's asked to, so an apply settles and
/// confirms as it would for real.
pub struct Qbit {
    pub server: Server,
    state: Arc<Mutex<QbitState>>,
}

#[derive(Default)]
pub struct QbitState {
    pub torrents: Vec<Value>,
    pub categories: BTreeMap<String, String>,
    pub tags: Vec<String>,
    /// Tracker hosts, by download.
    pub trackers: BTreeMap<String, Vec<String>>,
    /// Refuses moves, as it does when it can't create the destination.
    pub fail_moves: bool,
    /// Refuses to change a category.
    pub fail_labels: bool,
    /// Accepts a delete request, but never carries it out.
    pub drop_deletes: bool,
    /// Never finishes a move.
    pub stuck: bool,
}

impl Qbit {
    pub fn new() -> Qbit {
        let state: Arc<Mutex<QbitState>> = Arc::default();
        let shared = state.clone();
        let server = Server::new(move |request| QbitState::answer(&shared, request));
        Qbit { server, state }
    }

    pub fn state(&self) -> MutexGuard<'_, QbitState> {
        self.state.lock().unwrap()
    }

    pub fn add(&self, torrent: Value) {
        let folder = Path::new(torrent["content_path"].as_str().unwrap());
        if torrent["progress"] == 1.0 {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(folder.join("data.bin"), [0; 4096]).unwrap();
        }
        self.state().torrents.push(torrent);
    }

    /// Takes a download out, leaving its files.
    pub fn forget(&self, hash: &str) {
        self.state().torrents.retain(|t| t["hash"] != hash);
    }

    /// A download as it is now, `Null` once it's gone.
    pub fn torrent(&self, hash: &str) -> Value {
        let state = self.state();
        state
            .torrents
            .iter()
            .find(|t| t["hash"] == hash)
            .cloned()
            .unwrap_or_default()
    }
}

/// A download that finished long enough ago to have settled, and has been seeding since.
pub fn finished(hash: &str, name: &str, category: &str, folder: &str) -> Value {
    json!({
        "hash": hash, "name": name, "state": "stalledUP", "category": category, "tags": "",
        "save_path": folder, "content_path": format!("{folder}/{name}"), "auto_tmm": false,
        "completion_on": Time::now().minus(days(7)).timestamp().as_second(),
        "seeding_time": 7 * 86400, "amount_left": 0, "size": 4096, "progress": 1.0, "tracker": "",
    })
}

/// A download still being fetched, with `left` bytes to write.
pub fn unfinished(hash: &str, name: &str, category: &str, folder: &str, left: u64) -> Value {
    let mut torrent = finished(hash, name, category, folder);
    for (field, value) in [
        ("state", json!("downloading")),
        ("progress", json!(0.5)),
        ("completion_on", json!(0)),
        ("seeding_time", json!(0)),
        ("amount_left", json!(left)),
    ] {
        torrent[field] = value;
    }
    torrent
}

impl QbitState {
    fn answer(shared: &Arc<Mutex<QbitState>>, request: &Request) -> Reply {
        let mut state = shared.lock().unwrap();
        let hashes = match request.method.as_str() {
            "POST" => request.form("hashes"),
            _ => request.query("hashes"),
        };
        let chosen: HashSet<&str> = hashes.split('|').filter(|hash| !hash.is_empty()).collect();
        let is_chosen = |t: &Value| chosen.contains(t["hash"].as_str().unwrap());
        match request.path.strip_prefix("/api/v2/").unwrap() {
            "app/version" => return Reply::ok("v5.2.3"),
            "torrents/info" => {
                let listed = state
                    .torrents
                    .iter()
                    .filter(|t| chosen.is_empty() || is_chosen(t));
                return Reply::json(&json!(listed.collect::<Vec<_>>()));
            }
            "torrents/categories" => {
                let category = |(name, path)| (name, json!({ "name": name, "savePath": path }));
                let categories = state.categories.iter().map(category);
                return Reply::json(&json!(categories.collect::<BTreeMap<_, _>>()));
            }
            "torrents/tags" => return Reply::json(&json!(state.tags)),
            "torrents/trackers" => {
                let Some(hosts) = state.trackers.get(&request.query("hash")) else {
                    return Reply::not_found();
                };
                let url = |host| json!({ "url": format!("https://{host}/announce/secretpasskey") });
                let mut trackers = vec![json!({ "url": "** [DHT] **" })];
                trackers.extend(hosts.iter().map(url));
                return Reply::json(&json!(trackers));
            }
            "torrents/createCategory" => {
                state
                    .categories
                    .insert(request.form("category"), request.form("savePath"));
            }
            "torrents/setCategory" => {
                let category = request.form("category");
                if state.fail_labels || !state.categories.contains_key(&category) {
                    return Reply::status(409, "Incorrect category name");
                }
                for torrent in state.torrents.iter_mut().filter(|t| is_chosen(t)) {
                    torrent["category"] = json!(category);
                }
            }
            "torrents/setAutoManagement" => {
                for torrent in state.torrents.iter_mut().filter(|t| is_chosen(t)) {
                    torrent["auto_tmm"] = json!(request.form("enable") == "true");
                }
            }
            "torrents/setLocation" => {
                if state.fail_moves {
                    return Reply::status(409, "Cannot make save path");
                }
                for torrent in state.torrents.iter_mut().filter(|t| is_chosen(t)) {
                    torrent["state"] = json!("moving");
                }
                if !state.stuck {
                    let (shared, to) = (shared.clone(), request.form("location"));
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(30));
                        shared.lock().unwrap().land(&hashes, &to);
                    });
                }
            }
            "torrents/delete" => {
                if state.drop_deletes {
                    return Reply::ok("");
                }
                let gone: Vec<Value> = state.torrents.extract_if(.., |t| is_chosen(t)).collect();
                if request.form("deleteFiles") == "true" {
                    for torrent in gone {
                        let _ = std::fs::remove_dir_all(torrent["content_path"].as_str().unwrap());
                    }
                }
            }
            _ => return Reply::not_found(),
        }
        Reply::ok("")
    }

    /// Finishes a move.
    fn land(&mut self, hashes: &str, to: &str) {
        for torrent in &mut self.torrents {
            if !hashes.split('|').any(|hash| torrent["hash"] == hash) {
                continue;
            }
            let from = torrent["content_path"].as_str().unwrap().to_string();
            let landed = format!("{to}/{}", from.rsplit('/').next().unwrap());
            std::fs::create_dir_all(to).unwrap();
            // Downloads that share files move together, but the files only once.
            let _ = std::fs::rename(&from, &landed);
            torrent["save_path"] = json!(to);
            torrent["content_path"] = json!(landed);
            torrent["state"] = json!("stalledUP");
        }
    }
}

/// Apprise, keeping the notifications it gets.
pub struct Apprise {
    pub server: Server,
}

#[derive(Debug)]
pub struct Note {
    pub title: String,
    pub body: String,
    pub level: String,
}

impl Apprise {
    pub fn new() -> Apprise {
        Apprise {
            server: Server::fixed(200, ""),
        }
    }

    pub fn notes(&self) -> Vec<Note> {
        let requests = self.server.requests();
        let note = |request: &Request| {
            let note = request.json();
            let text = |field: &str| note[field].as_str().unwrap().to_string();
            Note {
                title: text("title"),
                body: text("body"),
                level: text("type"),
            }
        };
        requests.iter().map(note).collect()
    }

    /// Waits for the notifications a run sends once its moves are done.
    pub fn wait_for(&self, count: usize) -> Vec<Note> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let notes = self.notes();
            if notes.len() >= count {
                return notes;
            }
            assert!(
                Instant::now() < deadline,
                "want {count} notifications, got {notes:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Note {
    /// Checks its level, its title, and that its body has each of `wanted`.
    #[track_caller]
    pub fn check(&self, level: &str, title: &str, wanted: &[&str]) {
        assert_eq!((&*self.level, &*self.title), (level, title), "{self:?}");
        for wanted in wanted {
            assert!(self.body.contains(wanted), "no {wanted:?} in {self:?}");
        }
    }
}
