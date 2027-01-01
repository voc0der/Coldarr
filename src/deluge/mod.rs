//! A small client for Deluge 2, through the JSON-RPC API its Web UI is built on (see
//! [`crate::downloader`] for what it has to do).
//!
//! The Web UI is a go-between: Coldarr signs in to it with its one password, and it passes
//! calls on to a Deluge daemon - once it's connected to one, which it isn't after a restart
//! until someone asks. So signing in includes connecting it. Labels come from the Label
//! plugin, which ships with Deluge but is off until someone turns it on.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::downloader::{
    Activity, AuthError, Downloader, Label, LabelKind, NotFound, Refused, State, StatusError,
    Torrent, content_path, move_refused, seconds, top_level, tracker_host, tracker_hosts,
    unix_time, unmoved,
};
use crate::http;
use crate::json::{api_structs, decode};
use crate::paths;

pub const NAME: &str = "Deluge";

pub struct Client {
    url: String,
    password: String,
    http: http::Client,
    /// Whether the client is signed in, to a Web UI that's connected to a daemon. Held while
    /// signing in, since callers may share one client across threads.
    ready: Mutex<bool>,
    /// How often a move is checked on until it shows signs of having started.
    move_check_interval: Duration,
}

/// How many times a move is checked on before concluding that it never started.
const MOVE_CHECKS: usize = 5;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Answer {
    result: Value,
    error: Option<RpcError>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RpcError {
    message: String,
    code: i64,
}

/// The session has lapsed.
const NOT_AUTHENTICATED: i64 = 1;
/// The Web UI has no such method - or hasn't got it from a daemon or a plugin yet.
const UNKNOWN_METHOD: i64 = 2;

api_structs! { "snake_case";
    struct Status {
        name: String,
        state: String,
        message: String,
        label: String,
        download_location: String,
        files: Vec<File>,
        time_added: f64,
        completed_time: i64,
        finished_time: Option<i64>,
        total_wanted: i64,
        total_remaining: i64,
        tracker: String,
        ratio: f64,
    }

    struct File {
        path: String,
    }

    struct Trackers {
        trackers: Vec<Tracker>,
    }

    struct Tracker {
        url: String,
    }
}

const STATUS_KEYS: [&str; 13] = [
    "name",
    "state",
    "message",
    "label",
    "download_location",
    "files",
    "time_added",
    "completed_time",
    "finished_time",
    "total_wanted",
    "total_remaining",
    "tracker",
    "ratio",
];

impl Status {
    fn files(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|file| file.path.as_str())
    }

    fn torrent(self, hash: String) -> Torrent {
        let (left, size) = (self.total_remaining, self.total_wanted);
        // Worked out rather than asked for: Deluge's own figure is the progress of whatever
        // it's doing, such as a move, and 100% for a torrent with an error.
        let progress = if size > 0 {
            (size - left) as f64 / size as f64
        } else {
            0.0
        };
        Torrent {
            state: state(&self.state, &self.message, size > 0 && left == 0),
            content_path: content_path(&self.download_location, self.files()),
            hash: hash.to_lowercase(),
            name: self.name,
            category: self.label,
            tags: Vec::new(),
            save_path: self.download_location,
            added_on: unix_time(self.time_added as i64),
            completed_on: unix_time(self.completed_time),
            seeding_time: self.finished_time.and_then(seconds),
            amount_left: left,
            size,
            progress,
            auto_tmm: false,
            tracker_host: tracker_host(&self.tracker),
            ratio: self.ratio.max(0.0),
        }
    }
}

/// Deluge's state says what a torrent is doing now, so whether one that's paused or queued
/// has finished is up to `complete`.
fn state(name: &str, message: &str, complete: bool) -> State {
    let activity = match name {
        "Moving" => Activity::Moving,
        "Checking" => Activity::Checking,
        "Allocating" => Activity::Allocating,
        "Error" => Activity::Errored,
        "Seeding" => Activity::Seeding,
        "Paused" | "Queued" if complete => Activity::Seeding,
        _ => Activity::Other,
    };
    State {
        activity,
        stopped: name == "Paused",
        name: if activity == Activity::Errored && !message.is_empty() {
            format!("{name} ({message})")
        } else {
            name.to_string()
        },
    }
}

impl Client {
    pub fn new(url: &str, password: &str) -> Client {
        let url = url.trim_end_matches('/');
        Client {
            url: format!("{}/json", url.strip_suffix("/json").unwrap_or(url)),
            password: password.to_string(),
            http: http::Client::new(Duration::from_secs(30)).with_cookies(),
            ready: Mutex::new(false),
            move_check_interval: Duration::from_millis(500),
        }
    }

    /// Performs one call, leaving an error Deluge answers with to its callers.
    fn send(&self, method: &str, params: &Value) -> anyhow::Result<Result<Value, RpcError>> {
        let body = json!({ "method": method, "params": params, "id": 1 }).to_string();
        // The operator chooses Deluge's address in connection settings, and reaching
        // arbitrary LAN services is intentional.
        let response = self
            .http
            .send(
                "POST",
                &self.url,
                &[("Content-Type", "application/json")],
                Some(body.as_bytes()),
            )
            .with_context(|| method.to_string())?;
        if !response.ok() {
            bail!(StatusError {
                method: "POST".to_string(),
                path: format!("/json ({method})"),
                code: response.status,
                body: response.text(),
            });
        }
        let answer: Answer = decode(&response.body).map_err(|e| {
            if response.body.trim_ascii().starts_with(b"<") {
                anyhow!(
                    "{method}: Deluge sent back a web page instead of data - is the URL \
                     pointing at Deluge's Web UI, and not a login page in front of it?"
                )
            } else {
                anyhow!(e).context(format!("{method}: decoding response"))
            }
        })?;
        Ok(match answer.error {
            Some(err) => Err(err),
            None => Ok(answer.result),
        })
    }

    /// Calls a method, signing in first if need be, and again once if the session has lapsed.
    /// After a restart the Web UI can still know the session, but not the daemon or its
    /// methods.
    fn call<T: DeserializeOwned>(&self, method: &str, params: Value) -> anyhow::Result<T> {
        self.sign_in(false)?;
        let mut answer = self.send(method, &params);
        if matches!(&answer, Ok(Err(err)) if [NOT_AUTHENTICATED, UNKNOWN_METHOD].contains(&err.code))
        {
            self.sign_in(true)?;
            answer = self.send(method, &params);
        }
        if answer.is_err() {
            // The Web UI answers nothing once it has lost its daemon, so the next call starts
            // over, connecting it again.
            *self.ready.lock().unwrap() = false;
        }
        let result = answer?.map_err(|err| refused(method, &err))?;
        serde_json::from_value(result).with_context(|| format!("{method}: decoding response"))
    }

    /// Makes sure there's a session, and a daemon behind it. `again` is for one that's no
    /// longer any good.
    fn sign_in(&self, again: bool) -> anyhow::Result<()> {
        let mut ready = self.ready.lock().unwrap();
        if *ready && !again {
            return Ok(());
        }
        *ready = false;
        let web = |method: &str, params: Value| {
            self.send(method, &params)?
                .map_err(|err| refused(method, &err).into())
        };
        if web("auth.login", json!([self.password]))? != Value::Bool(true) {
            bail!(AuthError {
                client: NAME,
                reason: "it rejected the password - it's the one its Web UI asks for".to_string(),
            });
        }
        self.connect_daemon(web)?;
        *ready = true;
        Ok(())
    }

    /// Connects the Web UI to a daemon if it isn't already - to the one on its own machine if
    /// it knows several, as there's no telling what the others are for.
    fn connect_daemon(
        &self,
        web: impl Fn(&str, Value) -> anyhow::Result<Value>,
    ) -> anyhow::Result<()> {
        let connected = || Ok::<_, anyhow::Error>(web("web.connected", json!([]))? == true);
        if connected()? {
            return Ok(());
        }
        // Each is its ID, host, port, and username.
        let hosts = web("web.get_hosts", json!([]))?;
        let hosts = hosts.as_array().map(Vec::as_slice).unwrap_or_default();
        let local = hosts
            .iter()
            .find(|host| matches!(host[1].as_str(), Some("127.0.0.1" | "localhost")));
        let Some(host) = local.or(hosts.first()) else {
            bail!(Refused {
                client: NAME,
                reason: "its Web UI knows no daemon to connect to - add one in its Connection \
                         Manager"
                    .to_string(),
            });
        };
        web("web.connect", json!([host[0]]))?;
        if !connected()? {
            bail!(Refused {
                client: NAME,
                reason: format!(
                    "its Web UI couldn't connect to the daemon at {}:{} - is it running?",
                    host[1].as_str().unwrap_or_default(),
                    host[2]
                ),
            });
        }
        Ok(())
    }

    /// The asked-for status of the torrents `filter` picks out, by hash.
    fn statuses<T: DeserializeOwned>(
        &self,
        filter: Value,
        keys: &[&str],
    ) -> anyhow::Result<BTreeMap<String, T>> {
        self.call("core.get_torrents_status", json!([filter, keys]))
    }

    fn list(&self, filter: Value) -> anyhow::Result<Vec<Torrent>> {
        let statuses: BTreeMap<String, Status> = self.statuses(filter, &STATUS_KEYS)?;
        let torrents = statuses.into_iter();
        Ok(torrents.map(|(hash, s)| s.torrent(hash)).collect())
    }
}

/// An error Deluge answered with. One from the daemon is a whole Python traceback, of which
/// only the message is of use to anyone.
fn refused(method: &str, err: &RpcError) -> Refused {
    let reason = match err.code {
        UNKNOWN_METHOD if method.starts_with("label.") => {
            "its Label plugin is off, and Coldarr goes by labels - turn it on under Preferences > \
             Plugins"
                .to_string()
        }
        UNKNOWN_METHOD => format!("it has no {method} - Coldarr needs Deluge 2 or later"),
        _ => {
            let message = err
                .message
                .split_once("'>: ")
                .map_or(&*err.message, |m| m.1);
            let line = message.lines().next().unwrap_or_default();
            format!("{method}: {}", http::truncate(line, 300))
        }
    };
    Refused {
        client: NAME,
        reason,
    }
}

impl Downloader for Client {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> anyhow::Result<String> {
        let version = self.call("daemon.get_version", json!([]))?;
        // Without the plugin Coldarr would find nothing it may touch, and never say why.
        self.labels()?;
        Ok(version)
    }

    fn torrents(&self) -> anyhow::Result<Vec<Torrent>> {
        self.list(json!({}))
    }

    fn torrents_by_hash(&self, hashes: &[String]) -> anyhow::Result<Vec<Torrent>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        self.list(json!({ "id": hashes }))
    }

    fn labels(&self) -> anyhow::Result<Vec<Label>> {
        let names: Vec<String> = self.call("label.get_labels", json!([]))?;
        let label = |name| Label {
            name,
            kind: LabelKind::Label,
        };
        Ok(names.into_iter().map(label).collect())
    }

    fn tracker_hosts(&self, hash: &str) -> anyhow::Result<Vec<String>> {
        let mut found: HashMap<String, Trackers> = self
            .statuses(json!({ "id": [hash] }), &["trackers"])?
            .into_iter()
            .collect();
        let found = found.remove(hash).ok_or(NotFound(NAME))?;
        Ok(tracker_hosts(found.trackers.iter().map(|t| t.url.as_str())))
    }

    fn occupied_paths(&self) -> anyhow::Result<Vec<String>> {
        let statuses: BTreeMap<String, Status> =
            self.statuses(json!({}), &["download_location", "files"])?;
        let mut occupied = Vec::new();
        for (hash, status) in statuses {
            let at = |name: &str| paths::join(&status.download_location, name);
            occupied.extend(top_level(status.files()).into_iter().map(at));
            // Where libtorrent keeps the pieces that files left out of the download share
            // with the ones in it.
            occupied.push(at(&format!(".{hash}.parts")));
        }
        Ok(occupied)
    }

    /// Deluge says nothing when it can't start a move, such as one to a folder it can't
    /// create, so it's checked on until it has started, or is over already.
    fn set_location(&self, hashes: &[String], location: &str) -> anyhow::Result<()> {
        let () = self.call("core.move_storage", json!([hashes, location]))?;
        for check in 1.. {
            // Accepted, even if it can't be checked on just now.
            let Ok(torrents) = self.torrents_by_hash(hashes) else {
                break;
            };
            match unmoved(&torrents, location) {
                None => break,
                Some(t) if check == MOVE_CHECKS => bail!(move_refused(NAME, t, location)),
                Some(_) => std::thread::sleep(self.move_check_interval),
            }
        }
        Ok(())
    }

    fn set_label(&self, hashes: &[String], label: &str) -> anyhow::Result<()> {
        let labels: Vec<String> = self
            .call("label.get_labels", json!([]))
            .context("reading Deluge's labels")?;
        if !labels.iter().any(|known| known == label) {
            let () = self
                .call("label.add", json!([label]))
                .with_context(|| format!("creating the {label:?} label"))?;
        }
        for hash in hashes {
            let () = self.call("label.set_torrent", json!([hash, label]))?;
        }
        Ok(())
    }

    fn delete(&self, hashes: &[String], delete_files: bool) -> anyhow::Result<()> {
        // What it answers with are the torrents it doesn't have, which is as good as removed.
        let _: Value = self.call("core.remove_torrents", json!([hashes, delete_files]))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
