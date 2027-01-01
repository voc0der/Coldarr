//! Stand-ins for Deluge, Transmission and Plex, which answer the way the real ones do. The
//! download clients really move and delete what they're asked to, so an apply runs for real.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use crate::paths;
use crate::secrets::random_bytes;
use crate::testserver::{Reply, Request, Server};
use crate::time::{Time, days};

/// The password that signs in to them: another one each time the tests run.
pub fn password() -> &'static str {
    static PASSWORD: LazyLock<String> =
        LazyLock::new(|| URL_SAFE_NO_PAD.encode(random_bytes::<12>()));
    &PASSWORD
}

/// How a client's moves go.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Moves {
    /// The data is there by the time it answers.
    #[default]
    Land,
    /// It never starts, and says nothing of it.
    NeverStart,
    /// It gives up, and says why.
    Fail,
    /// It starts, and goes on for as long as the test does. Deluge only: Transmission says
    /// nothing at all while it moves something.
    Drag,
}

/// The files of a torrent that is one folder with one file in it.
const FILE: &str = "data.bin";

fn write_files(folder: &str, name: &str) {
    let folder = Path::new(folder).join(name);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(FILE), [0; 4096]).unwrap();
}

fn move_files(name: &Value, from: &Value, to: &str) {
    std::fs::create_dir_all(to).unwrap();
    let name = name.as_str().unwrap();
    // Torrents that share files move together, but the files only once.
    let _ = std::fs::rename(
        Path::new(from.as_str().unwrap()).join(name),
        Path::new(to).join(name),
    );
}

fn delete_files(name: &Value, folder: &Value) {
    let folder = Path::new(folder.as_str().unwrap());
    let _ = std::fs::remove_dir_all(folder.join(name.as_str().unwrap()));
}

fn strings(list: &Value) -> Vec<String> {
    let list = list.as_array().unwrap().iter();
    list.map(|s| s.as_str().unwrap().to_string()).collect()
}

/// Only the fields that were asked for, of those there are.
fn only(torrent: &Value, fields: &Value) -> Value {
    let fields = strings(fields).into_iter();
    let fields = fields.filter_map(|f| Some((f.clone(), torrent.get(&f)?.clone())));
    Value::Object(fields.collect())
}

fn a_week_ago() -> i64 {
    Time::now().minus(days(7)).timestamp().as_second()
}

/// Deluge's Web UI, with a daemon behind it.
pub struct Deluge {
    pub server: Server,
    state: Arc<Mutex<DelugeState>>,
}

pub struct DelugeState {
    pub password: &'static str,
    /// The one session it knows. Changing it ends the one a client has.
    pub session: u32,
    /// The daemons it knows: their ID, host, port and username.
    pub hosts: Value,
    /// Whether the daemon is running.
    pub daemon: bool,
    /// Whether the Web UI is connected to it.
    pub connected: bool,
    /// Its labels, if the Label plugin is on.
    pub labels: Option<Vec<String>>,
    /// The status of each torrent, by hash.
    pub torrents: BTreeMap<String, Value>,
    pub moves: Moves,
}

impl Deluge {
    pub fn new() -> Deluge {
        let state = Arc::new(Mutex::new(DelugeState {
            password: password(),
            session: 1,
            hosts: json!([
                ["remote-id", "192.0.2.9", 58846, "user"],
                ["local-id", "127.0.0.1", 58846, "localclient"],
            ]),
            daemon: true,
            connected: false,
            labels: Some(Vec::new()),
            torrents: BTreeMap::new(),
            moves: Moves::default(),
        }));
        let shared = state.clone();
        let server = Server::new(move |request| shared.lock().unwrap().answer(request));
        Deluge { server, state }
    }

    pub fn state(&self) -> MutexGuard<'_, DelugeState> {
        self.state.lock().unwrap()
    }

    /// Adds a torrent that finished a week ago and has been seeding since, with its files.
    pub fn add(&self, hash: &str, name: &str, label: &str, folder: &str) {
        write_files(folder, name);
        let torrent = json!({
            "name": name, "state": "Seeding", "message": "OK", "label": label,
            "download_location": folder,
            "files": [{ "index": 0, "path": format!("{name}/{FILE}"), "size": 4096 }],
            "time_added": a_week_ago() as f64 + 0.5, "completed_time": a_week_ago(),
            "finished_time": 7 * 86400, "total_wanted": 4096, "total_remaining": 0,
            "tracker": "https://tracker.example.org/announce/PASSKEY",
            "trackers": [{ "url": "https://tracker.example.org/announce/PASSKEY", "tier": 0 }],
            "ratio": 1.5,
        });
        self.state().torrents.insert(hash.into(), torrent);
    }

    /// What it was asked to do through a method, in order.
    pub fn asked(&self, method: &str) -> Vec<Value> {
        let calls = self.server.requests().into_iter().map(|r| r.json());
        calls
            .filter(|call| call["method"] == method)
            .map(|mut call| call["params"].take())
            .collect()
    }
}

impl DelugeState {
    fn answer(&mut self, request: &Request) -> Reply {
        assert_eq!(request.path, "/json");
        assert_eq!(request.header("content-type"), "application/json");
        let call = request.json();
        let (method, params) = (call["method"].as_str().unwrap(), &call["params"]);
        let cookie = format!("_session_id={}", self.session);
        let result = if method == "auth.login" {
            Ok(json!(params[0] == self.password))
        } else if request.header("cookie") != cookie {
            Err((1, "Not authenticated".to_string()))
        } else if let Some(method) = method.strip_prefix("web.") {
            Ok(self.web(method, params))
        } else if self.connected && !self.daemon {
            // It waits for an answer that never comes.
            return Reply {
                cut_short: 10,
                ..Reply::ok("")
            };
        } else if self.connected {
            self.daemon(method, params)
        } else {
            Err((2, "Unknown method".to_string()))
        };
        let (result, error) = match result {
            Ok(result) => (result, Value::Null),
            Err((code, message)) => (Value::Null, json!({ "message": message, "code": code })),
        };
        Reply::json(&json!({ "id": call["id"], "result": result, "error": error }))
            .with_header("Set-Cookie", &format!("{cookie}; Path=/json"))
    }

    fn web(&mut self, method: &str, params: &Value) -> Value {
        match method {
            "connected" => {
                self.connected &= self.daemon;
                json!(self.connected)
            }
            "get_hosts" => self.hosts.clone(),
            _ => {
                assert_eq!(method, "connect");
                assert_eq!(params[0], "local-id", "connected to the wrong daemon");
                self.connected = self.daemon;
                Value::Null
            }
        }
    }

    fn daemon(&mut self, method: &str, params: &Value) -> Result<Value, (i64, String)> {
        // What goes wrong in the daemon comes back as a whole traceback.
        let failed = |kind: &str, message: &str| {
            let failure = "Failure: [Failure instance: Traceback (failure with no frames):";
            let trace = "Traceback (most recent call last):\n  File \"rpcserver.py\", line 1";
            let message = format!("{failure} <class '{kind}'>: {message}\n{trace}\n]");
            Err((4, message))
        };
        if let Some(method) = method.strip_prefix("label.") {
            let Some(labels) = &mut self.labels else {
                return Err((2, "Unknown method".to_string()));
            };
            let label = |at: usize| params[at].as_str().unwrap().to_string();
            return match method {
                "get_labels" => Ok(json!(labels)),
                "add" if label(0).contains(',') => failed(
                    "deluge.error.WrappedException",
                    "Invalid label, valid characters:[a-z0-9_-]",
                ),
                "add" => {
                    labels.push(label(0).to_lowercase());
                    Ok(Value::Null)
                }
                _ if !labels.contains(&label(1)) => {
                    failed("deluge.error.WrappedException", "Unknown Label")
                }
                _ => {
                    assert_eq!(method, "set_torrent");
                    let torrent = self.torrents.get_mut(&label(0)).unwrap();
                    torrent["label"] = json!(label(1));
                    Ok(Value::Null)
                }
            };
        }
        match method {
            "daemon.get_version" => Ok(json!("2.1.1")),
            "core.get_torrents_status" => {
                let wanted = params[0].get("id").map(strings);
                let wanted = |hash: &String| wanted.as_ref().is_none_or(|ids| ids.contains(hash));
                let found = self.torrents.iter().filter(|(hash, _)| wanted(hash));
                let status = |(hash, torrent): (&String, &Value)| {
                    let mut torrent = only(torrent, &params[1]);
                    if self.labels.is_none() {
                        torrent.as_object_mut().unwrap().remove("label");
                    }
                    (hash.clone(), torrent)
                };
                Ok(Value::Object(found.map(status).collect()))
            }
            "core.move_storage" => {
                let to = params[1].as_str().unwrap();
                for hash in strings(&params[0]) {
                    let Some(torrent) = self.torrents.get_mut(&hash) else {
                        return failed("builtins.KeyError", &format!("'{hash}'"));
                    };
                    match self.moves {
                        Moves::Land => {
                            move_files(&torrent["name"], &torrent["download_location"], to);
                            torrent["download_location"] = json!(to);
                        }
                        Moves::NeverStart => {}
                        Moves::Fail => {
                            torrent["state"] = json!("Error");
                            torrent["message"] = json!("Failed to move download folder: disk full");
                        }
                        Moves::Drag => torrent["state"] = json!("Moving"),
                    }
                }
                Ok(Value::Null)
            }
            _ => {
                assert_eq!(method, "core.remove_torrents");
                let mut errors = Vec::new();
                for hash in strings(&params[0]) {
                    match self.torrents.remove(&hash) {
                        Some(torrent) if params[1] == true => {
                            delete_files(&torrent["name"], &torrent["download_location"]);
                        }
                        Some(_) => {}
                        None => errors.push(json!([hash, "torrent_id not in session"])),
                    }
                }
                Ok(json!(errors))
            }
        }
    }
}

pub struct Transmission {
    pub server: Server,
    state: Arc<Mutex<TransmissionState>>,
}

pub struct TransmissionState {
    /// The Authorization header it wants, if any.
    pub login: String,
    /// What it wants in every request. It changes when Transmission restarts.
    pub session_id: &'static str,
    /// What session-get answers.
    pub session: Value,
    pub torrents: Vec<Value>,
    pub moves: Moves,
}

impl Transmission {
    pub fn new() -> Transmission {
        let state = Arc::new(Mutex::new(TransmissionState {
            login: String::new(),
            session_id: "first",
            session: json!({
                "version": "4.0.6 (38c164933e)", "rpc-version": 17,
                "incomplete-dir": "/incomplete", "incomplete-dir-enabled": false,
            }),
            torrents: Vec::new(),
            moves: Moves::default(),
        }));
        let shared = state.clone();
        let server = Server::new(move |request| shared.lock().unwrap().answer(request));
        Transmission { server, state }
    }

    pub fn state(&self) -> MutexGuard<'_, TransmissionState> {
        self.state.lock().unwrap()
    }

    /// Adds a torrent that finished a week ago and has been seeding since, with its files.
    pub fn add(&self, hash: &str, name: &str, labels: &[&str], folder: &str) {
        write_files(folder, name);
        self.state().torrents.push(json!({
            "hashString": hash, "name": name, "status": 6, "error": 0, "errorString": "",
            "labels": labels, "downloadDir": folder,
            "files": [{ "name": format!("{name}/{FILE}"), "length": 4096, "bytesCompleted": 4096 }],
            "addedDate": a_week_ago(), "doneDate": a_week_ago(), "secondsSeeding": 7 * 86400,
            "leftUntilDone": 0, "sizeWhenDone": 4096, "percentDone": 1, "uploadRatio": 1.5,
            "trackers": [{ "announce": "https://tracker.example.org/announce/PASSKEY", "tier": 0 }],
        }));
    }

    /// A torrent as it is now, `Null` once it's gone.
    pub fn torrent(&self, hash: &str) -> Value {
        let state = self.state();
        let found = state.torrents.iter().find(|t| t["hashString"] == hash);
        found.cloned().unwrap_or_default()
    }

    /// What it was asked to do through a method, in order, leaving out what it refused.
    pub fn asked(&self, method: &str) -> Vec<Value> {
        let session_id = self.state().session_id;
        let requests = self.server.requests().into_iter();
        requests
            .filter(|r| r.header("x-transmission-session-id") == session_id)
            .map(|r| r.json())
            .filter(|call| call["method"] == method)
            .map(|mut call| call["arguments"].take())
            .collect()
    }
}

impl TransmissionState {
    fn answer(&mut self, request: &Request) -> Reply {
        assert_eq!(request.path, "/transmission/rpc");
        if request.header("authorization") != self.login {
            return Reply::status(401, "<h1>401: Unauthorized</h1>");
        }
        if request.header("x-transmission-session-id") != self.session_id {
            return Reply::status(409, "<h1>409: Conflict</h1>")
                .with_header("X-Transmission-Session-Id", self.session_id);
        }
        let call = request.json();
        let arguments = &call["arguments"];
        let ids = arguments.get("ids").map(strings);
        let chosen = |torrent: &Value| {
            let hash = torrent["hashString"].as_str().unwrap();
            ids.as_ref()
                .is_none_or(|ids| ids.iter().any(|id| id == hash))
        };
        let mut answer = json!({});
        match call["method"].as_str().unwrap() {
            "session-get" => answer = only(&self.session, &arguments["fields"]),
            "torrent-get" => {
                let found = self.torrents.iter().filter(|t| chosen(t));
                let found = found.map(|t| only(t, &arguments["fields"]));
                answer = json!({ "torrents": found.collect::<Vec<_>>() });
            }
            "torrent-set" => {
                let labels = strings(&arguments["labels"]);
                if labels.iter().any(|label| label.contains(',')) {
                    let refusal = json!({ "result": "labels cannot contain comma (,) character" });
                    return Reply::json(&refusal);
                }
                for torrent in self.torrents.iter_mut().filter(|t| chosen(t)) {
                    torrent["labels"] = json!(labels);
                }
            }
            "torrent-set-location" => {
                assert_eq!(arguments["move"], true);
                let to = arguments["location"].as_str().unwrap();
                for torrent in self.torrents.iter_mut().filter(|t| chosen(t)) {
                    match self.moves {
                        Moves::Land => {
                            move_files(&torrent["name"], &torrent["downloadDir"], to);
                            torrent["downloadDir"] = json!(to);
                        }
                        Moves::Fail => {
                            torrent["status"] = json!(0);
                            torrent["error"] = json!(3);
                            torrent["errorString"] = json!("Permission denied (13)");
                        }
                        Moves::NeverStart | Moves::Drag => {}
                    }
                }
            }
            method => {
                assert_eq!(method, "torrent-remove");
                for torrent in self.torrents.extract_if(.., |t| chosen(t)) {
                    if arguments["delete-local-data"] == true {
                        delete_files(&torrent["name"], &torrent["downloadDir"]);
                    }
                }
            }
        }
        Reply::json(&json!({ "result": "success", "arguments": answer }))
    }
}

/// A Plex with a library of movies, one of shows, and one of music, which Coldarr has no
/// business in. Like the real one, it only finds an item in another folder once it's told to
/// scan that folder, and lists a show's folders nowhere but in the show's own details.
pub struct Plex {
    pub server: Server,
    state: Arc<Mutex<PlexState>>,
}

#[derive(Default)]
pub struct PlexState {
    /// Each library's folders, by its ID: 1 has the movies, 2 the shows.
    pub folders: BTreeMap<u32, Vec<String>>,
    /// Each item's library and folder, by its ID.
    pub items: BTreeMap<u32, (u32, String)>,
    /// Each collection's library, name and items, as it lists them.
    pub collections: Vec<(u32, &'static str, Vec<Value>)>,
    /// The scans it was asked for: "1 /cold/Movie A", or "1" for the whole library.
    pub scans: Vec<String>,
    /// How many of the next scans it misses.
    pub misses: usize,
}

impl Plex {
    /// One with both libraries in each of `tiers`.
    pub fn new(tiers: &[&str]) -> Plex {
        let folders: Vec<String> = tiers.iter().map(|tier| (*tier).to_string()).collect();
        let state = Arc::new(Mutex::new(PlexState {
            folders: [(1, folders.clone()), (2, folders)].into(),
            ..PlexState::default()
        }));
        let answering = state.clone();
        let server = Server::new(move |request| {
            if request.header("x-plex-token") != password() {
                return Reply::status(401, "");
            }
            answering.lock().unwrap().answer(request)
        });
        Plex { server, state }
    }

    /// Adds a movie (library 1) or a show (library 2) in a folder of its own.
    pub fn add(&self, id: u32, library: u32, folder: &str) {
        self.state().items.insert(id, (library, folder.into()));
    }

    pub fn state(&self) -> MutexGuard<'_, PlexState> {
        self.state.lock().unwrap()
    }
}

impl PlexState {
    /// An item as Plex lists it, or as its own details have it.
    pub fn item(&self, id: u32, details: bool) -> Value {
        let (library, folder) = &self.items[&id];
        let mut item = json!({ "ratingKey": id.to_string(), "type": "show" });
        if *library == 1 {
            let file = format!("{folder}/{}.mkv", paths::base(folder));
            item = json!({ "ratingKey": id.to_string(), "type": "movie",
                "Media": [{ "Part": [{ "file": file }] }] });
        } else if details {
            item["Location"] = json!([{ "path": folder }]);
        }
        item
    }

    fn scan(&mut self, library: u32, folder: &str) {
        self.scans.push(format!("{library} {folder}").trim().into());
        if self.misses > 0 {
            self.misses -= 1;
            return;
        }
        let name = paths::base(folder);
        for item in self.items.values_mut() {
            if (item.0 == 2) == (library == 2) && paths::base(&item.1) == name {
                *item = (library, folder.into());
            }
        }
    }

    fn answer(&mut self, request: &Request) -> Reply {
        let holds = |items: Vec<Value>| {
            Reply::json(&json!({ "MediaContainer": { "size": items.len(), "Metadata": items } }))
        };
        let path: Vec<&str> = request.path.split('/').skip(1).collect();
        let number = |text: &str| text.parse::<u32>().unwrap();
        match path[..] {
            [""] => Reply::json(&json!({ "MediaContainer": {
                "version": "1.43.6.11212", "machineIdentifier": "plex-1",
            } })),
            ["library", "sections"] => {
                let library = |(id, folders): (&u32, &Vec<String>)| {
                    let folders: Vec<Value> =
                        folders.iter().map(|path| json!({ "path": path })).collect();
                    json!({ "key": id.to_string(), "Location": folders,
                        "type": if *id == 2 { "show" } else { "movie" } })
                };
                let mut libraries: Vec<Value> = self.folders.iter().map(library).collect();
                libraries
                    .push(json!({ "key": "9", "type": "artist", "Location": [{ "path": "/" }] }));
                Reply::json(&json!({ "MediaContainer": { "Directory": libraries } }))
            }
            ["library", "sections", "all", "refresh"] => {
                self.scans.push("all".into());
                Reply::ok("")
            }
            ["library", "sections", id, "refresh"] => {
                self.scan(number(id), &request.query("path"));
                Reply::ok("")
            }
            ["library", "sections", id, "all"] => {
                let listed = self.items.iter().filter(|(_, item)| item.0 == number(id));
                holds(listed.map(|(id, _)| self.item(*id, false)).collect())
            }
            ["library", "sections", id, "collections"] => {
                let all = self.collections.iter().enumerate();
                let listed = all.filter(|(_, (library, ..))| *library == number(id));
                holds(
                    listed
                        .map(|(i, (_, name, _))| json!({ "ratingKey": i.to_string(), "title": name }))
                        .collect(),
                )
            }
            ["library", "collections", id, "children"] => {
                holds(self.collections[number(id) as usize].2.clone())
            }
            // ["library", "metadata", ids]
            _ => {
                let known = path[2].split(',').map(number);
                let known = known.filter(|id| self.items.contains_key(id));
                let items: Vec<Value> = known.map(|id| self.item(id, true)).collect();
                if items.is_empty() {
                    Reply::not_found()
                } else {
                    holds(items)
                }
            }
        }
    }
}
