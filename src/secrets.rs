//! Stores connection info for Radarr, Sonarr, Lidarr, the media servers and the download clients (a
//! URL plus an API key or a login) encrypted at rest, separate from the human-edited
//! coldarr.yaml. It also resolves the env-var override layer: a
//! container env var like RADARR_URL/RADARR_API_KEY always wins over whatever is
//! stored, so a deployment can be configured entirely via Docker env vars,
//! entirely via the web GUI, or a mix of both per app.
//!
//! Threat model: this defends against a connection's URL/API key leaking through
//! casual exposure of the config directory (pasted into a support thread, an
//! accidentally-committed volume backup, etc.) - not against an attacker who
//! already has read access to the container/filesystem, since the decryption key
//! lives right next to the ciphertext on the same volume.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::sync::RwLock;

use aes_gcm::aead::{Aead as _, KeyInit as _};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use anyhow::{Context as _, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::config::null_default;
use crate::{env, fsutil, logf};

const KEY_BYTES: usize = 32;
const NONCE_BYTES: usize = 12;

/// Where an app's effective connection came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Env,
    Stored,
    None,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Source::Env => "env",
            Source::Stored => "stored",
            Source::None => "none",
        })
    }
}

/// One app's connection info. `enabled` is only meaningful for apps that can be
/// toggled off independent of having credentials on file (currently just
/// Jellyfin) - every other app is considered enabled whenever it's configured
/// (see [`Connection::configured`]).
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Connection {
    #[serde(deserialize_with = "null_default")]
    pub url: String,
    #[serde(deserialize_with = "null_default")]
    pub api_key: String,
    /// A download client's login, with `password` - Deluge has only the password. qBittorrent
    /// can have an API key (5.2+) instead, in `api_key` like any other app's. All of them are
    /// optional, since each client can be set to let Coldarr in without.
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub username: String,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub password: String,
    #[serde(deserialize_with = "null_default")]
    pub enabled: bool,
    /// If set, replaces `url` as the prefix used to build clickable links into
    /// this app's web UI from the Plan/History pages (the "Links" column) - e.g. a
    /// public hostname a reverse proxy exposes instead of `url`'s internal/LAN
    /// address. It is never used for Coldarr's own API calls, so unlike
    /// `url`/`api_key` it has no env var override and isn't exercised by "Test
    /// connection".
    #[serde(deserialize_with = "null_default")]
    pub external_url: String,
}

/// Leaves the credentials out, so a connection can't end up in a log by accident.
impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("url", &self.url)
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

/// Whether `app` is signed in to with a username and password. A download client can also be
/// reachable with no credentials at all.
pub fn takes_username(app: &str) -> bool {
    matches!(app, "qbittorrent" | "transmission")
}

/// Whether `app` is signed in to with a password, be it with a username or, like Deluge,
/// without.
pub fn takes_password(app: &str) -> bool {
    takes_username(app) || app == "deluge"
}

/// What `app` calls its API key.
pub fn key_name(app: &str) -> &'static str {
    if app == "plex" { "token" } else { "API key" }
}

/// Whether `app` is signed in to with an API key.
pub fn takes_api_key(app: &str) -> bool {
    app == "qbittorrent" || !takes_password(app)
}

impl Connection {
    /// Whether this holds enough to reach `app`: a URL and an API key for the *arr
    /// apps and media servers, but only a URL for a download client.
    fn configured(&self, app: &str) -> bool {
        !self.url.is_empty() && (takes_password(app) || !self.api_key.is_empty())
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct EncryptedBlob {
    #[serde(with = "base64_bytes")]
    nonce: Vec<u8>,
    #[serde(with = "base64_bytes")]
    ciphertext: Vec<u8>,
}

mod base64_bytes {
    use super::*;

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let text = Option::<String>::deserialize(d)?.unwrap_or_default();
        STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}

type Connections = BTreeMap<String, Connection>;

pub struct Store {
    data_path: String,
    key: [u8; KEY_BYTES],
    conns: RwLock<Connections>,
}

impl Store {
    /// Loads the encrypted connection store from `dir`, generating a new random
    /// encryption key on first run if one doesn't already exist.
    pub fn load_or_create(dir: &str) -> anyhow::Result<Store> {
        let key_path = crate::paths::join(dir, ".coldarr.key");
        let data_path = crate::paths::join(dir, "connections.enc.json");
        logf!(
            "secrets: using connection store directory {} (resolved from {dir:?})",
            fsutil::absolute(dir)
        );

        let key = load_or_generate_key(&key_path)?;
        let blobs: Option<BTreeMap<String, EncryptedBlob>> =
            fsutil::load_json(&data_path, "connection store")?;
        let mut conns = Connections::new();
        match blobs {
            None => {
                logf!("secrets: no connection store found at {data_path} (nothing saved yet)");
            }
            Some(blobs) => {
                for (app, blob) in blobs {
                    let conn = decrypt(&key, &blob).map_err(|e| {
                        anyhow::anyhow!(
                            "decrypting stored connection for {app:?}: {e:#} (was {key_path} replaced or lost?)"
                        )
                    })?;
                    conns.insert(app, conn);
                }
                let names: Vec<&str> = conns.keys().map(String::as_str).collect();
                logf!(
                    "secrets: loaded {} stored connection(s) from {data_path}: [{}]",
                    names.len(),
                    names.join(" ")
                );
            }
        }
        Ok(Store {
            data_path,
            key,
            conns: RwLock::new(conns),
        })
    }

    /// The raw stored connection for `app` (ignoring env overrides), for rendering
    /// the "what's saved" state in the GUI's edit form.
    pub fn get(&self, app: &str) -> Option<Connection> {
        self.conns.read().unwrap().get(app).cloned()
    }

    /// Stores (encrypted) a connection for `app`, persisting immediately.
    pub fn set(&self, app: &str, conn: Connection) -> anyhow::Result<()> {
        let mut conns = self.conns.write().unwrap();
        conns.insert(app.to_string(), conn);
        self.persist(&conns)
    }

    /// Removes any stored connection for `app`.
    pub fn delete(&self, app: &str) -> anyhow::Result<()> {
        let mut conns = self.conns.write().unwrap();
        conns.remove(app);
        self.persist(&conns)
    }

    fn persist(&self, conns: &Connections) -> anyhow::Result<()> {
        let mut blobs = BTreeMap::new();
        for (app, conn) in conns {
            blobs.insert(app, encrypt(&self.key, conn)?);
        }
        fsutil::replace(&self.data_path, &serde_json::to_vec_pretty(&blobs)?)
    }

    /// Resolves the connection Coldarr should actually use for `app`: the env vars
    /// named by [`env_vars`] always take precedence over whatever is stored. The
    /// source tells the caller (the GUI) whether the effective value came from the
    /// environment, the encrypted store, or neither.
    pub fn effective(&self, app: &str) -> (Connection, Source) {
        let stored = self.get(app);
        let prefix = format!("{}_", app.to_uppercase());
        let var = |name: &str| Some(env::get(&format!("{prefix}{name}"))).filter(|v| !v.is_empty());
        let url = var("URL");
        let api_key = takes_api_key(app).then(|| var(key_var(app))).flatten();
        let username = takes_username(app).then(|| var("USERNAME")).flatten();
        let password = takes_password(app).then(|| var("PASSWORD")).flatten();

        if url.is_none() && api_key.is_none() && username.is_none() && password.is_none() {
            return match stored {
                Some(mut conn) if conn.configured(app) => {
                    conn.enabled |= app != "jellyfin";
                    (conn, Source::Stored)
                }
                _ => (Connection::default(), Source::None),
            };
        }

        let stored = stored.unwrap_or_default();
        let conn = Connection {
            url: url.unwrap_or(stored.url),
            api_key: api_key.unwrap_or(stored.api_key),
            username: username.unwrap_or(stored.username),
            password: password.unwrap_or(stored.password),
            enabled: var("ENABLED")
                .and_then(|v| env::parse_bool(&v))
                .unwrap_or(true),
            external_url: stored.external_url,
        };
        (conn, Source::Env)
    }
}

/// The end of the environment variable with `app`'s API key.
fn key_var(app: &str) -> &'static str {
    if app == "plex" { "TOKEN" } else { "API_KEY" }
}

/// The environment variables that override `app`'s stored connection, in the order
/// the Connections page lists them: `<APP>_URL`, whichever of `<APP>_API_KEY`
/// (`PLEX_TOKEN` for Plex), `<APP>_USERNAME` and `<APP>_PASSWORD` it takes, and `<APP>_ENABLED` for Jellyfin.
pub fn env_vars(app: &str) -> Vec<String> {
    [
        ("URL", true),
        (key_var(app), takes_api_key(app)),
        ("USERNAME", takes_username(app)),
        ("PASSWORD", takes_password(app)),
        ("ENABLED", app == "jellyfin"),
    ]
    .into_iter()
    .filter(|(_, taken)| *taken)
    .map(|(name, _)| format!("{}_{name}", app.to_uppercase()))
    .collect()
}

fn load_or_generate_key(path: &str) -> anyhow::Result<[u8; KEY_BYTES]> {
    match std::fs::read(path) {
        Ok(raw) => {
            let Ok(key) = raw.try_into() else {
                bail!("encryption key at {path} is not 32 bytes - it looks corrupt");
            };
            logf!("secrets: loaded existing encryption key from {path}");
            return Ok(key);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("reading encryption key {path}")),
    }

    let key = random_bytes::<KEY_BYTES>();
    fsutil::create_parent(path)?;
    fsutil::write_private(path, &key).with_context(|| format!("writing encryption key {path}"))?;
    logf!(
        "secrets: generated a new encryption key at {path} (any connections encrypted under a previous key are now unreadable - expected only on first run)"
    );
    Ok(key)
}

/// Random bytes from the operating system. Without them there is no safe way to go
/// on, and Linux doesn't fail to provide them.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("the operating system provides random bytes");
    bytes
}

fn cipher(key: &[u8; KEY_BYTES]) -> Aes256Gcm {
    Aes256Gcm::new(&Key::<Aes256Gcm>::from(*key))
}

fn encrypt(key: &[u8; KEY_BYTES], conn: &Connection) -> anyhow::Result<EncryptedBlob> {
    let plaintext = serde_json::to_vec(conn)?;
    let nonce = random_bytes::<NONCE_BYTES>();
    let ciphertext = cipher(key)
        .encrypt(&Nonce::from(nonce), plaintext.as_slice())
        .expect("a connection is short enough to seal");
    Ok(EncryptedBlob {
        nonce: nonce.to_vec(),
        ciphertext,
    })
}

fn decrypt(key: &[u8; KEY_BYTES], blob: &EncryptedBlob) -> anyhow::Result<Connection> {
    // A damaged or hand-edited store is exactly where a nonce of another size
    // turns up.
    let nonce = <[u8; NONCE_BYTES]>::try_from(blob.nonce.as_slice());
    ensure!(
        nonce.is_ok(),
        "decrypting: stored nonce is {} bytes, want {NONCE_BYTES}",
        blob.nonce.len()
    );
    let plaintext = cipher(key)
        .decrypt(&Nonce::from(nonce?), blob.ciphertext.as_slice())
        .map_err(|_| anyhow::anyhow!("decrypting: message authentication failed"))?;
    Ok(serde_json::from_slice(&plaintext)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn conn(url: &str, api_key: &str) -> Connection {
        Connection {
            url: url.into(),
            api_key: api_key.into(),
            ..Connection::default()
        }
    }

    fn store() -> (tempfile::TempDir, String, Store) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().display().to_string();
        let store = Store::load_or_create(&path).unwrap();
        (dir, path, store)
    }

    fn load_error(dir: &str) -> String {
        let err = Store::load_or_create(dir).err().expect("the store loaded");
        format!("{err:#}")
    }

    #[test]
    fn survives_a_restart_encrypted() {
        let (_dir, path, s) = store();
        s.set("radarr", conn("http://radarr:7878", "do-not-leak"))
            .unwrap();
        s.set("sonarr", conn("http://sonarr:8989", "b")).unwrap();
        s.delete("sonarr").unwrap();

        let raw = std::fs::read_to_string(format!("{path}/connections.enc.json")).unwrap();
        assert!(!raw.contains("do-not-leak") && !raw.contains("7878"));

        let reloaded = Store::load_or_create(&path).unwrap();
        assert_eq!(
            reloaded.get("radarr"),
            Some(conn("http://radarr:7878", "do-not-leak"))
        );
        assert_eq!(reloaded.get("sonarr"), None);
        assert_eq!(reloaded.effective("sonarr").1, Source::None);
        assert!(!format!("{:?}", reloaded.get("radarr")).contains("do-not-leak"));
    }

    /// A /config volume from a release before the Rust one still opens.
    #[test]
    fn reads_a_store_the_go_version_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = "tests/fixtures/go-config";
        for (from, to) in [
            ("key.bin", ".coldarr.key"),
            ("connections.json", "connections.enc.json"),
        ] {
            std::fs::copy(format!("{fixture}/{from}"), dir.path().join(to)).unwrap();
        }
        let s = Store::load_or_create(&dir.path().display().to_string()).unwrap();
        let radarr = s.get("radarr").unwrap();
        assert_eq!(radarr.url, "http://radarr.example:7878");
        assert_eq!(radarr.api_key, "radarr-example-key");
        assert_eq!(radarr.external_url, "https://radarr.example.org");
        assert!(radarr.enabled);
        let qbit = s.get("qbittorrent").unwrap();
        assert_eq!(
            (qbit.username.as_str(), qbit.password.as_str()),
            ("admin", "päss <&> \"word\"")
        );
    }

    #[test]
    fn the_environment_wins_over_the_store() {
        let (_dir, _path, s) = store();
        s.set("radarr", conn("http://stored:7878", "stored-key"))
            .unwrap();
        assert_eq!(s.effective("radarr").1, Source::Stored);
        assert!(s.effective("radarr").0.enabled);
        env::testing::set("RADARR_URL", "http://env:7878");
        let (got, source) = s.effective("radarr");
        assert_eq!(
            (got.url.as_str(), got.api_key.as_str(), source),
            ("http://env:7878", "stored-key", Source::Env)
        );
        env::testing::set("RADARR_API_KEY", "env-key");
        assert_eq!(s.effective("radarr").0.api_key, "env-key");
    }

    #[test]
    fn jellyfin_can_be_switched_off() {
        let (_dir, _path, s) = store();
        s.set("jellyfin", conn("http://jellyfin:8096", "k"))
            .unwrap();
        assert_eq!(
            (s.effective("jellyfin").0.enabled, s.effective("jellyfin").1),
            (false, Source::Stored)
        );
        env::testing::set("JELLYFIN_URL", "http://jellyfin:8096");
        for (value, want) in [
            ("", true),
            ("false", false),
            ("0", false),
            ("true", true),
            ("maybe", true),
        ] {
            env::testing::set("JELLYFIN_ENABLED", value);
            let (got, source) = s.effective("jellyfin");
            assert_eq!((got.enabled, source), (want, Source::Env), "{value:?}");
        }
    }

    #[test]
    fn qbittorrent_needs_only_a_url_and_has_a_login() {
        let (_dir, _path, s) = store();
        s.set("lidarr", conn("http://lidarr:8686", "")).unwrap();
        assert_eq!(s.effective("lidarr").1, Source::None);
        s.set("qbittorrent", conn("http://stored:8080", ""))
            .unwrap();
        assert_eq!(
            (
                s.effective("qbittorrent").0.enabled,
                s.effective("qbittorrent").1
            ),
            (true, Source::Stored)
        );

        let login = Connection {
            username: "stored-user".into(),
            password: "stored-pass".into(),
            ..conn("http://stored:8080", "")
        };
        s.set("qbittorrent", login).unwrap();
        env::testing::set("QBITTORRENT_PASSWORD", "env-pass");
        let (got, source) = s.effective("qbittorrent");
        assert_eq!(source, Source::Env);
        assert_eq!(
            (
                got.url.as_str(),
                got.username.as_str(),
                got.password.as_str()
            ),
            ("http://stored:8080", "stored-user", "env-pass")
        );
        env::testing::set("QBITTORRENT_USERNAME", "env-user");
        assert_eq!(s.effective("qbittorrent").0.username, "env-user");
        // The login variables mean nothing for an API-key app.
        env::testing::set("RADARR_USERNAME", "ignored");
        assert_eq!(s.effective("radarr").1, Source::None);
    }

    /// Each takes the variables it has a use for, and no others.
    #[test]
    fn every_download_client_needs_only_a_url() {
        let (_dir, _path, s) = store();
        for app in ["DELUGE", "TRANSMISSION"] {
            for field in ["API_KEY", "USERNAME", "PASSWORD"] {
                env::testing::set(&format!("{app}_{field}"), field);
            }
        }
        for (app, username) in [("deluge", ""), ("transmission", "USERNAME")] {
            s.set(app, conn("http://stored", "")).unwrap();
            let (got, source) = s.effective(app);
            assert_eq!((got.url.as_str(), source), ("http://stored", Source::Env));
            let login = (got.username.as_str(), got.password.as_str());
            assert_eq!(login, (username, "PASSWORD"));
            assert_eq!(got.api_key, "");
        }
        // Anything else, known here or not, is signed in to with a key.
        assert!(takes_api_key("apprise") && !takes_password("apprise"));
    }

    #[test]
    fn lists_each_apps_variables() {
        for (app, want) in [
            ("radarr", "RADARR_URL RADARR_API_KEY"),
            (
                "qbittorrent",
                "QBITTORRENT_URL QBITTORRENT_API_KEY QBITTORRENT_USERNAME QBITTORRENT_PASSWORD",
            ),
            ("deluge", "DELUGE_URL DELUGE_PASSWORD"),
            (
                "transmission",
                "TRANSMISSION_URL TRANSMISSION_USERNAME TRANSMISSION_PASSWORD",
            ),
            ("jellyfin", "JELLYFIN_URL JELLYFIN_API_KEY JELLYFIN_ENABLED"),
            ("plex", "PLEX_URL PLEX_TOKEN"),
        ] {
            assert_eq!(env_vars(app).join(" "), want);
        }
        assert_eq!(
            [Source::Env, Source::Stored, Source::None].map(|s| s.to_string()),
            ["env", "stored", "none"]
        );
    }

    /// A key that was replaced or lost makes every stored connection unreadable.
    /// That has to stop startup with an error naming the key file, not come up
    /// looking like nothing was ever configured.
    #[test]
    fn a_replaced_key_is_an_error() {
        let (_dir, path, s) = store();
        s.set("radarr", conn("http://radarr:7878", "secret"))
            .unwrap();
        std::fs::write(format!("{path}/.coldarr.key"), [0; 32]).unwrap();
        let err = load_error(&path);
        assert!(
            err.contains("decrypting stored connection for \"radarr\""),
            "{err}"
        );
        assert!(err.contains(&format!("{path}/.coldarr.key")), "{err}");
    }

    #[test]
    fn damaged_files_are_errors() {
        let sealed = "\"ciphertext\": \"AAAAAAAAAAAAAAAAAAAAAA==\"";
        for (entry, want) in [
            ("{", "parsing"),
            (
                &*format!("{{\"radarr\": {{\"nonce\": \"AAAAAAAAAAAAAAAA\", {sealed}}}}}"),
                "authentication failed",
            ),
            (
                &*format!("{{\"radarr\": {{\"nonce\": \"AAAA\", {sealed}}}}}"),
                "nonce is 3 bytes",
            ),
            (
                &*format!("{{\"radarr\": {{{sealed}}}}}"),
                "nonce is 0 bytes",
            ),
            ("{\"radarr\": {\"nonce\": \"!\"}}", "parsing"),
        ] {
            let (_dir, path, _) = store();
            std::fs::write(format!("{path}/connections.enc.json"), entry).unwrap();
            let err = load_error(&path);
            assert!(err.contains(want), "{err}");
        }

        let (_dir, path, _) = store();
        std::fs::write(format!("{path}/connections.enc.json"), "").unwrap();
        assert!(
            Store::load_or_create(&path)
                .unwrap()
                .get("radarr")
                .is_none()
        );
        let key = format!("{path}/.coldarr.key");
        std::fs::write(&key, "short").unwrap();
        assert!(load_error(&path).contains("is not 32 bytes"));
        // One that can't be kept is no use: what it encrypts would be lost.
        std::fs::remove_file(&key).unwrap();
        std::os::unix::fs::symlink(format!("{path}/no/such"), &key).unwrap();
        assert!(load_error(&path).starts_with("writing encryption key "));
        std::fs::remove_file(format!("{path}/.coldarr.key")).unwrap();
        std::fs::create_dir(format!("{path}/.coldarr.key")).unwrap();
        assert!(load_error(&path).contains("reading encryption key"));
    }

    #[test]
    fn creates_a_missing_directory_or_says_why_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().display().to_string();
        Store::load_or_create(&format!("{root}/new"))
            .unwrap()
            .set("radarr", conn("u", "k"))
            .unwrap();
        std::fs::write(format!("{root}/file"), "").unwrap();
        assert!(load_error(&format!("{root}/file/config")).contains("/file/config"));
        std::fs::create_dir_all(format!("{root}/blocked/.coldarr.key")).unwrap();
        assert!(fsutil::write_private(&format!("{root}/blocked/.coldarr.key"), b"x").is_err());
    }

    #[test]
    fn a_failed_save_is_reported() {
        let (_dir, path, s) = store();
        std::fs::create_dir(format!("{path}/connections.enc.json.tmp")).unwrap();
        let err = format!("{:#}", s.set("radarr", conn("u", "k")).unwrap_err());
        assert!(err.contains("writing"), "{err}");
        std::fs::remove_dir(format!("{path}/connections.enc.json.tmp")).unwrap();
        std::fs::create_dir(format!("{path}/connections.enc.json")).unwrap();
        let err = format!("{:#}", s.delete("radarr").unwrap_err());
        assert!(err.contains("saving"), "{err}");
    }

    #[test]
    fn contents_that_are_not_a_connection_are_an_error() {
        let key = [7; 32];
        let nonce = [0; NONCE_BYTES];
        let ciphertext = cipher(&key)
            .encrypt(&Nonce::from(nonce), b"not json".as_slice())
            .unwrap();
        assert!(
            decrypt(
                &key,
                &EncryptedBlob {
                    nonce: nonce.to_vec(),
                    ciphertext
                }
            )
            .is_err()
        );
    }

    proptest! {
        /// A saved connection reads back unchanged, and changing any bit of its
        /// nonce, ciphertext or key stops it decrypting.
        #[test]
        fn encrypted_connections_are_authenticated(
            url: String, api_key: String, username: String, password: String,
            index: prop::sample::Index, bit in 0u8..8,
        ) {
            let mut key = [7; 32];
            let conn = Connection { external_url: url.clone(), url, api_key, username, password, enabled: true };
            let mut blob = encrypt(&key, &conn).unwrap();
            prop_assert_eq!(&decrypt(&key, &blob).unwrap(), &conn);

            let i = index.index(blob.nonce.len() + blob.ciphertext.len());
            let mut flip = || {
                match i.checked_sub(blob.nonce.len()) {
                    None => blob.nonce[i] ^= 1 << bit,
                    Some(i) => blob.ciphertext[i] ^= 1 << bit,
                }
                decrypt(&key, &blob).is_ok()
            };
            prop_assert!(!flip());
            prop_assert!(flip());
            key[index.index(32)] ^= 1 << bit;
            prop_assert!(decrypt(&key, &blob).is_err());
        }

        /// A corrupt store fails with an error, never a panic.
        #[test]
        fn malformed_blobs_never_panic(nonce: Vec<u8>, ciphertext: Vec<u8>) {
            let blob = EncryptedBlob { nonce, ciphertext };
            prop_assert!(decrypt(&[7; 32], &blob).is_err());
        }
    }
}
