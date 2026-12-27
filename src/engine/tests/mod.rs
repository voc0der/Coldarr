use std::fs;

use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::model::{MediaType, Tier, TierRole};
use crate::secrets::Connection;
use crate::testserver::{Reply, Request, Server};
use crate::time::Time;

mod downloads;
mod jellyfin;
mod library;

/// A config folder, storage to tier, and the apps an engine is built to use.
struct Setup {
    dir: TempDir,
    config: Config,
    connections: secrets::Store,
}

impl Setup {
    fn new() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let mut config = Config::default();
        config.history.path = path("config/history.json");
        Setup {
            connections: secrets::Store::load_or_create(&path("config")).unwrap(),
            config,
            dir,
        }
    }

    fn at(&self, name: &str) -> String {
        self.dir.path().join(name).to_str().unwrap().to_string()
    }

    fn folder(&self, name: &str) -> String {
        let path = self.at(name);
        fs::create_dir_all(&path).unwrap();
        path
    }

    /// Adds a tier with one path, a folder that exists.
    fn tier(&mut self, name: &str, domain: TierDomain, role: TierRole) -> &mut Tier {
        let tier = Tier {
            name: name.into(),
            role,
            paths: vec![self.folder(name)],
            media: match domain {
                TierDomain::Downloads => Vec::new(),
                _ => vec![MediaType::Movie, MediaType::Tv],
            },
            domain,
            target_used_percent: 95.0,
            max_used_percent: 100.0,
            ..Tier::default()
        };
        self.config.tiers.push(tier);
        self.config.tiers.last_mut().unwrap()
    }

    fn connect(&self, app: &str, url: &str) {
        let conn = Connection {
            url: url.into(),
            api_key: "key".into(),
            enabled: true,
            ..Connection::default()
        };
        self.connections.set(app, conn).unwrap();
    }

    fn engine(&self) -> Engine {
        Engine::new(Arc::new(self.config.clone()), &self.connections).unwrap()
    }
}

fn error<T>(result: anyhow::Result<T>) -> String {
    match result {
        Ok(_) => panic!("want an error"),
        Err(err) => format!("{err:#}"),
    }
}

/// What goes wrong in a thread isn't lost with it.
#[test]
fn a_panic_carries_over_from_a_thread() {
    let panic = std::panic::catch_unwind(|| {
        std::thread::scope(|scope| inventory::join(scope.spawn(|| panic!("on purpose"))))
    });
    assert_eq!(
        *panic.unwrap_err().downcast::<&str>().unwrap(),
        "on purpose"
    );
}
