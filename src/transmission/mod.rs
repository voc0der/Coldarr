//! A small client for Transmission's RPC API (see [`crate::downloader`] for what it has to
//! do), in the form every version from 3.00 on understands.
//!
//! Transmission does one thing at a time: while it moves a torrent to another disk, it
//! answers nothing else, and has no state that says so. A request that gets no answer in time
//! is the only sign of a move in progress.
//!
//! Its labels are a plain list, with nothing like a category, so they're all tags here.

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::downloader::{
    Activity, AuthError, Downloader, Label, LabelKind, NotFound, Refused, State, StatusError,
    Torrent, content_path, move_refused, seconds, top_level, tracker_hosts, unix_time, unmoved,
};
use crate::http;
use crate::json::{api_structs, decode};
use crate::paths;

pub const NAME: &str = "Transmission";

/// The first RPC version with labels, which came with Transmission 3.00.
const RPC_WITH_LABELS: i64 = 16;

const SESSION_HEADER: &str = "X-Transmission-Session-Id";

pub struct Client {
    url: String,
    /// Empty to sign in with nothing.
    username: String,
    password: String,
    http: http::Client,
    /// What Transmission wants repeated in every request, as proof that it isn't a web page
    /// making them. It hands out a new one now and then, by refusing the old.
    session_id: Mutex<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Answer {
    result: String,
    arguments: Value,
}

api_structs! { "kebab-case";
    struct Session {
        version: String,
        rpc_version: i64,
        incomplete_dir: String,
        incomplete_dir_enabled: bool,
    }
}

/// Without the list it's an error, and never the same as having none: that would make every
/// file Transmission seeds look orphaned.
#[derive(Deserialize)]
struct Torrents {
    torrents: Vec<Resource>,
}

api_structs! { "camelCase";
    struct Resource {
        hash_string: String,
        name: String,
        status: i64,
        error: i64,
        error_string: String,
        labels: Vec<String>,
        download_dir: String,
        files: Vec<File>,
        added_date: i64,
        done_date: i64,
        seconds_seeding: Option<i64>,
        left_until_done: i64,
        size_when_done: i64,
        percent_done: f64,
        upload_ratio: f64,
        trackers: Vec<Tracker>,
    }

    struct File {
        name: String,
    }

    struct Tracker {
        announce: String,
    }
}

const TORRENT_FIELDS: [&str; 16] = [
    "hashString",
    "name",
    "status",
    "error",
    "errorString",
    "labels",
    "downloadDir",
    "files",
    "addedDate",
    "doneDate",
    "secondsSeeding",
    "leftUntilDone",
    "sizeWhenDone",
    "percentDone",
    "uploadRatio",
    "trackers",
];

impl Resource {
    fn files(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|file| file.name.as_str())
    }

    fn complete(&self) -> bool {
        self.size_when_done > 0 && self.left_until_done == 0
    }

    /// `incomplete_dir` is where torrents are kept until they're done, when Transmission is
    /// set to have them somewhere else until then.
    fn torrent(self, incomplete_dir: Option<&str>) -> Torrent {
        let complete = self.complete();
        let dir = incomplete_dir
            .filter(|_| !complete)
            .unwrap_or(&self.download_dir);
        let announce = self.trackers.iter().map(|t| t.announce.as_str());
        Torrent {
            state: state(self.status, self.error, &self.error_string, complete),
            content_path: content_path(dir, self.files()),
            tracker_host: tracker_hosts(announce)
                .into_iter()
                .next()
                .unwrap_or_default(),
            hash: self.hash_string.to_lowercase(),
            name: self.name,
            category: String::new(),
            tags: self.labels,
            save_path: self.download_dir,
            added_on: unix_time(self.added_date),
            completed_on: unix_time(self.done_date),
            seeding_time: self.seconds_seeding.and_then(seconds),
            amount_left: self.left_until_done,
            size: self.size_when_done,
            // A magnet link it knows nothing about yet has nothing left to download either.
            progress: if self.size_when_done > 0 {
                self.percent_done
            } else {
                0.0
            },
            auto_tmm: false,
            // Negative without one.
            ratio: self.upload_ratio.max(0.0),
        }
    }
}

/// The error that's about a torrent's data. The others come from its trackers, and keep it
/// from nothing.
const LOCAL_ERROR: i64 = 3;

fn state(status: i64, error: i64, message: &str, complete: bool) -> State {
    let (activity, name) = match status {
        _ if error == LOCAL_ERROR => (Activity::Errored, "an error"),
        0 if complete => (Activity::Seeding, "stopped"),
        0 => (Activity::Other, "stopped"),
        1 | 2 => (Activity::Checking, "verifying"),
        3 => (Activity::Other, "queued to download"),
        4 => (Activity::Other, "downloading"),
        5 => (Activity::Seeding, "queued to seed"),
        6 => (Activity::Seeding, "seeding"),
        _ => (Activity::Other, "unknown"),
    };
    State {
        activity,
        stopped: status == 0,
        name: match activity {
            Activity::Errored if !message.is_empty() => format!("{name} ({message})"),
            Activity::Other if name == "unknown" => format!("status {status}"),
            _ => name.to_string(),
        },
    }
}

/// The RPC address for what someone gave as Transmission's: its own, its web interface's,
/// or the RPC address itself.
fn rpc_url(url: &str) -> String {
    let url = url.trim_end_matches('/');
    if url.ends_with("/rpc") {
        return url.to_string();
    }
    let url = url.strip_suffix("/web").unwrap_or(url);
    let url = url.strip_suffix("/transmission").unwrap_or(url);
    format!("{url}/transmission/rpc")
}

impl Client {
    pub fn new(url: &str, username: &str, password: &str) -> Client {
        Client {
            url: rpc_url(url),
            username: username.to_string(),
            password: password.to_string(),
            http: http::Client::new(Duration::from_secs(30)),
            session_id: Mutex::default(),
        }
    }

    fn send(&self, method: &str, body: &str) -> anyhow::Result<http::Response> {
        let session_id = self.session_id.lock().unwrap().clone();
        let authorization = http::basic_auth(self.username.as_bytes(), self.password.as_bytes());
        let mut headers = vec![
            ("Content-Type", "application/json"),
            (SESSION_HEADER, &*session_id),
        ];
        if !self.username.is_empty() {
            headers.push(("Authorization", &authorization));
        }
        // The operator chooses Transmission's address in connection settings, and reaching
        // arbitrary LAN services is intentional.
        self.http
            .send("POST", &self.url, &headers, Some(body.as_bytes()))
            .with_context(|| method.to_string())
    }

    /// Calls a method, and again once with a new session ID if Transmission hands one out.
    fn call(&self, method: &str, arguments: Value) -> anyhow::Result<Value> {
        let body = json!({ "method": method, "arguments": arguments }).to_string();
        let mut response = self.send(method, &body)?;
        if response.status == 409 {
            *self.session_id.lock().unwrap() = response.header(SESSION_HEADER).to_string();
            response = self.send(method, &body)?;
        }

        let denied = |reason: &str| AuthError {
            client: NAME,
            reason: reason.to_string(),
        };
        match response.status {
            401 if self.username.is_empty() => {
                bail!(denied("it needs a login - set a username and password"))
            }
            401 => bail!(denied("it rejected the username or password")),
            403 => bail!(denied(
                "it doesn't accept connections from Coldarr's address - add it to rpc-whitelist \
                 in its settings"
            )),
            421 => bail!(denied(
                "it doesn't answer to the host name in the URL - turn on its password \
                 authentication, or add the name to rpc-host-whitelist in its settings"
            )),
            _ if !response.ok() => bail!(StatusError {
                method: "POST".to_string(),
                path: format!("/transmission/rpc ({method})"),
                code: response.status,
                body: response.text(),
            }),
            _ => {}
        }
        let answer: Answer = decode(&response.body).map_err(|e| {
            if response.body.trim_ascii().starts_with(b"<") {
                anyhow!(
                    "{method}: Transmission sent back a web page instead of data - is the URL \
                     pointing at Transmission, and not a login page in front of it?"
                )
            } else {
                anyhow!(e).context(format!("{method}: decoding response"))
            }
        })?;
        if answer.result != "success" {
            bail!(Refused {
                client: NAME,
                reason: format!("{method}: {}", http::truncate(&answer.result, 300)),
            });
        }
        Ok(answer.arguments)
    }

    fn read<T: DeserializeOwned>(&self, method: &str, arguments: Value) -> anyhow::Result<T> {
        let answer = self.call(method, arguments)?;
        serde_json::from_value(answer).with_context(|| format!("{method}: decoding response"))
    }

    /// The asked-for fields of the named torrents, or of every one it has.
    fn get(&self, hashes: Option<&[String]>, fields: &[&str]) -> anyhow::Result<Vec<Resource>> {
        let mut arguments = json!({ "fields": fields });
        if let Some(hashes) = hashes {
            arguments["ids"] = json!(hashes);
        }
        let found: Torrents = self.read("torrent-get", arguments)?;
        Ok(found.torrents)
    }

    fn session(&self) -> anyhow::Result<Session> {
        let fields = [
            "version",
            "rpc-version",
            "incomplete-dir",
            "incomplete-dir-enabled",
        ];
        self.read("session-get", json!({ "fields": fields }))
    }

    /// Where torrents are kept until they're done, if any of `torrents` isn't and that's
    /// somewhere else.
    fn incomplete_dir(&self, torrents: &[Resource]) -> anyhow::Result<Option<String>> {
        if torrents.iter().all(Resource::complete) {
            return Ok(None);
        }
        let session = self.session()?;
        let enabled = session.incomplete_dir_enabled && !session.incomplete_dir.is_empty();
        Ok(enabled.then_some(session.incomplete_dir))
    }

    fn list(&self, hashes: Option<&[String]>) -> anyhow::Result<Vec<Torrent>> {
        let torrents = self.get(hashes, &TORRENT_FIELDS)?;
        let incomplete = self.incomplete_dir(&torrents)?;
        let torrents = torrents.into_iter();
        Ok(torrents.map(|t| t.torrent(incomplete.as_deref())).collect())
    }
}

impl Downloader for Client {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> anyhow::Result<String> {
        let session = self.session()?;
        // It's followed by the commit it was built from.
        let version = session.version.split(' ').next().unwrap_or_default();
        if session.rpc_version < RPC_WITH_LABELS {
            bail!(Refused {
                client: NAME,
                reason: format!(
                    "Coldarr goes by labels, which need Transmission 3.00 or later, and this is \
                     {version}"
                ),
            });
        }
        Ok(version.to_string())
    }

    fn torrents(&self) -> anyhow::Result<Vec<Torrent>> {
        self.list(None)
    }

    fn torrents_by_hash(&self, hashes: &[String]) -> anyhow::Result<Vec<Torrent>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        self.list(Some(hashes))
    }

    /// The labels its torrents have: it keeps no list of its own.
    fn labels(&self) -> anyhow::Result<Vec<Label>> {
        let torrents = self.get(None, &["labels"])?;
        let names: BTreeSet<String> = torrents.into_iter().flat_map(|t| t.labels).collect();
        let label = |name| Label {
            name,
            kind: LabelKind::Label,
        };
        Ok(names.into_iter().map(label).collect())
    }

    fn tracker_hosts(&self, hash: &str) -> anyhow::Result<Vec<String>> {
        let found = self.get(Some(&[hash.to_string()]), &["trackers"])?;
        let torrent = found.first().ok_or(NotFound(NAME))?;
        let announce = torrent.trackers.iter().map(|t| t.announce.as_str());
        Ok(tracker_hosts(announce))
    }

    fn occupied_paths(&self) -> anyhow::Result<Vec<String>> {
        let fields = ["downloadDir", "files", "leftUntilDone", "sizeWhenDone"];
        let torrents = self.get(None, &fields)?;
        let incomplete = self.incomplete_dir(&torrents)?;
        let mut occupied = Vec::new();
        for t in &torrents {
            let tops = top_level(t.files());
            occupied.extend(tops.iter().map(|top| paths::join(&t.download_dir, top)));
            if t.complete() {
                continue;
            }
            // It doesn't say which of the two folders an unfinished one is in, nor whether
            // it's set to add .part to the names of unfinished files.
            for dir in [Some(&t.download_dir), incomplete.as_ref()]
                .into_iter()
                .flatten()
            {
                let at = |top: &&str| {
                    [
                        paths::join(dir, top),
                        paths::join(dir, &format!("{top}.part")),
                    ]
                };
                occupied.extend(tops.iter().flat_map(at));
            }
        }
        Ok(occupied)
    }

    /// Transmission answers once a move is over, so getting no answer in time means that it's
    /// still at it. By the time it does answer, a torrent that hasn't moved isn't going to -
    /// which 3.00 says nothing about.
    fn set_location(&self, hashes: &[String], location: &str) -> anyhow::Result<()> {
        let arguments = json!({ "ids": hashes, "location": location, "move": true });
        if let Err(err) = self.call("torrent-set-location", arguments) {
            let timed_out = matches!(err.downcast_ref(), Some(http::Error::TimedOut));
            return if timed_out { Ok(()) } else { Err(err) };
        }
        // Accepted, even if it can't be checked on just now.
        let torrents = self.torrents_by_hash(hashes).unwrap_or_default();
        match unmoved(&torrents, location) {
            Some(t) => bail!(move_refused(NAME, t, location)),
            None => Ok(()),
        }
    }

    fn shows_moves(&self) -> bool {
        false
    }

    fn set_label(&self, hashes: &[String], label: &str) -> anyhow::Result<()> {
        let torrents = self
            .get(Some(hashes), &["hashString", "labels"])
            .context("reading Transmission's labels")?;
        for mut t in torrents {
            if !t.labels.iter().any(|known| known == label) {
                t.labels.push(label.to_string());
                let arguments = json!({ "ids": [t.hash_string], "labels": t.labels });
                self.call("torrent-set", arguments)?;
            }
        }
        Ok(())
    }

    fn delete(&self, hashes: &[String], delete_files: bool) -> anyhow::Result<()> {
        let arguments = json!({ "ids": hashes, "delete-local-data": delete_files });
        self.call("torrent-remove", arguments).map(drop)
    }
}

#[cfg(test)]
mod tests;
