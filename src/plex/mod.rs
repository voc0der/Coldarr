//! Tells Plex about media Coldarr has moved between tiers, and reads the Favorites
//! collections, so what's in them is kept on hot storage.
//!
//! Plex recognizes a file that turns up in another folder of the same library, and keeps
//! the item it belongs to: its artwork, watch state, date added and collections all stay.
//! So all it needs is to look in the new folder, which it does on request.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};

use crate::config::MediaServer;
use crate::errors;
use crate::http::{self, Params, StatusError};
use crate::json::{api_structs, decode};
use crate::medialibrary::{MediaLibrary, MovedItem, Patience, wait_for_moved};
use crate::{logf, parallel, paths};

/// The server's name, as messages spell it.
pub const NAME: &str = "Plex";

/// Plex has no favorites of its own. Coldarr takes the titles in a collection with this
/// name, in any library, however it's capitalized.
const FAVORITES: &str = "Favorites";

/// What a listing leaves out. Coldarr reads none of it, and it's most of each item.
const UNREAD: &Params<'_> = &[
    (
        "excludeElements",
        "Genre,Country,Director,Writer,Role,Image,UltraBlurColors",
    ),
    ("excludeFields", "summary,tagline"),
];

/// How many shows' folders are asked for in one request.
const SHOWS_PER_REQUEST: usize = 50;

pub struct Client {
    base_url: String,
    token: String,
    http: http::Client,
    pub patience: Patience,
}

api_structs! { "camelCase";
    struct Response {
        #[serde(rename = "MediaContainer")]
        container: Container,
    }

    struct Container {
        version: String,
        machine_identifier: String,
        #[serde(rename = "Directory")]
        libraries: Vec<Library>,
        #[serde(rename = "Metadata")]
        items: Vec<Item>,
    }

    struct Library {
        key: String,
        #[serde(rename = "type")]
        kind: String,
        #[serde(rename = "Location")]
        folders: Vec<Folder>,
    }

    struct Folder {
        path: String,
    }

    struct Item {
        #[serde(rename = "ratingKey")]
        id: String,
        #[serde(rename = "type")]
        kind: String,
        title: String,
        parent_rating_key: String,
        grandparent_rating_key: String,
        /// A movie's or an episode's files, one entry for each version.
        #[serde(rename = "Media")]
        versions: Vec<Version>,
        /// A show's folders. Only in the item's own details, never in a list.
        #[serde(rename = "Location")]
        folders: Vec<Folder>,
    }

    struct Version {
        #[serde(rename = "Part")]
        files: Vec<File>,
    }

    struct File {
        file: String,
    }
}

impl Library {
    fn contains(&self, path: &str) -> bool {
        let inside = |folder: &Folder| paths::inside(&folder.path, path).is_some();
        self.folders.iter().any(inside)
    }
}

impl Item {
    /// The folders Radarr/Sonarr would know this item by: the ones a movie's files are in,
    /// or a show's own.
    fn folders(&self) -> HashSet<String> {
        let files = self.versions.iter().flat_map(|version| &version.files);
        files
            .map(|file| paths::dir(&file.file))
            .chain(self.folders.iter().map(|folder| paths::clean(&folder.path)))
            .collect()
    }
}

impl Client {
    pub fn new(base_url: &str, token: &str) -> Client {
        Client {
            base_url: base_url.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http: http::Client::new(Duration::from_secs(60)),
            patience: Patience {
                interval: Duration::from_secs(5),
                timeout: Duration::from_secs(15 * 60),
            },
        }
    }

    fn get(&self, path: &str, query: &Params<'_>) -> anyhow::Result<Container> {
        let mut url = format!("{}{path}", self.base_url);
        if !query.is_empty() {
            url = format!("{url}?{}", http::encode(query));
        }
        // The token alone signs in. The rest is what Plex lists Coldarr as.
        let headers = [
            ("Accept", "application/json"),
            ("X-Plex-Token", self.token.as_str()),
            ("X-Plex-Client-Identifier", "coldarr"),
            ("X-Plex-Product", "Coldarr"),
            ("X-Plex-Version", env!("COLDARR_VERSION")),
        ];
        let response = self
            .http
            .get(&url, &headers)
            .with_context(|| format!("GET {path}"))?;
        if response.status == 401 {
            bail!("GET {path}: Plex rejected the token");
        }
        if !response.ok() {
            bail!(StatusError {
                method: "GET".into(),
                path: path.into(),
                code: response.status,
                body: response.text(),
            });
        }
        let response: Response =
            decode(&response.body).with_context(|| format!("GET {path}: decoding response"))?;
        Ok(response.container)
    }

    /// The server itself. Unlike /identity, it takes a valid token to see.
    fn about(&self) -> anyhow::Result<Container> {
        let server = self.get("/", &[])?;
        ensure!(
            !server.machine_identifier.is_empty(),
            "GET /: this isn't a Plex Media Server"
        );
        Ok(server)
    }

    /// The libraries of movies and shows. Radarr and Sonarr have nothing in any other.
    fn libraries(&self) -> anyhow::Result<Vec<Library>> {
        let mut libraries = self
            .get("/library/sections", &[])
            .context("listing libraries")?
            .libraries;
        libraries.retain(|library| matches!(library.kind.as_str(), "movie" | "show"));
        Ok(libraries)
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<Item>> {
        Ok(self.get(path, UNREAD)?.items)
    }

    /// The shows with the given IDs, with their folders. Any that Plex no longer has are
    /// left out.
    fn shows(&self, ids: &[String]) -> anyhow::Result<Vec<Item>> {
        let requests: Vec<&[String]> = ids.chunks(SHOWS_PER_REQUEST).collect();
        let answers = parallel::map(&requests, 4, |ids| {
            match self.list(&format!("/library/metadata/{}", ids.join(","))) {
                // That's its answer when it has none of them.
                Err(e)
                    if e.downcast_ref()
                        .is_some_and(|e: &StatusError| e.code == 404) =>
                {
                    Ok(Vec::new())
                }
                answer => answer.context("listing the folders of shows"),
            }
        });
        let shows: anyhow::Result<Vec<Vec<Item>>> = answers.into_iter().collect();
        Ok(shows?.concat())
    }

    /// Has Plex look for new and changed files in an item's new folder, in every library
    /// that folder is part of. That alone has it find the item's files again.
    ///
    /// Plex says 200 to a folder in none of its libraries and does nothing, so that's
    /// checked first.
    fn scan_new_folder(&self, libraries: &[Library], item: &MovedItem) -> anyhow::Result<()> {
        let path = paths::clean(&item.new_path);
        let (new, others): (Vec<&Library>, Vec<&Library>) = libraries
            .iter()
            .partition(|library| library.contains(&path));
        if new.is_empty() {
            bail!("none of Plex's movie or show libraries include {path}");
        }
        for library in new {
            logf!("plex: scanning {path} in library {}", library.key);
            self.get(
                &format!("/library/sections/{}/refresh", library.key),
                &[("path", &path)],
            )?;
        }
        // To a library it left, it's just gone, and Plex only notices that in a full scan.
        for library in others {
            if library.contains(&item.old_path) {
                logf!("plex: scanning library {}", library.key);
                self.get(&format!("/library/sections/{}/refresh", library.key), &[])?;
            }
        }
        Ok(())
    }
}

impl MediaLibrary for Client {
    fn server(&self) -> MediaServer {
        MediaServer::Plex
    }

    fn version(&self) -> anyhow::Result<String> {
        Ok(self.about()?.version)
    }

    fn server_id(&self) -> anyhow::Result<String> {
        Ok(self.about()?.machine_identifier)
    }

    /// The folder of everything in a collection named [`FAVORITES`]. A collection of shows
    /// can also hold seasons and episodes, which count as their show.
    fn favorite_paths(&self) -> anyhow::Result<HashSet<String>> {
        let mut folders = HashSet::new();
        let mut shows = Vec::new();
        for library in self.libraries()? {
            let collections = self
                .list(&format!("/library/sections/{}/collections", library.key))
                .context("listing collections")?;
            for collection in collections {
                if !collection.title.trim().eq_ignore_ascii_case(FAVORITES) {
                    continue;
                }
                let items = self
                    .list(&format!("/library/collections/{}/children", collection.id))
                    .context("listing the Favorites collection")?;
                for item in items {
                    match item.kind.as_str() {
                        "show" => shows.push(item.id),
                        "season" => shows.push(item.parent_rating_key),
                        "episode" => shows.push(item.grandparent_rating_key),
                        _ => folders.extend(item.folders()),
                    }
                }
            }
        }
        shows.sort();
        shows.dedup();
        folders.extend(self.shows(&shows)?.iter().flat_map(Item::folders));
        Ok(folders)
    }

    fn library_item_ids(&self) -> anyhow::Result<HashMap<String, String>> {
        let mut ids = HashMap::new();
        for library in self.libraries()? {
            let mut items = self
                .list(&format!("/library/sections/{}/all", library.key))
                .context("listing library items")?;
            if library.kind == "show" {
                let shows: Vec<String> = items.into_iter().map(|item| item.id).collect();
                items = self.shows(&shows)?;
            }
            for item in items {
                let folders = item.folders();
                ids.extend(folders.into_iter().map(|folder| (folder, item.id.clone())));
            }
        }
        Ok(ids)
    }

    fn report_moved(&self, items: &[MovedItem]) -> anyhow::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let libraries = self.libraries()?;
        let scans = items.iter().map(|item| {
            self.scan_new_folder(&libraries, item)
                .with_context(|| format!("scanning for {}", item.title))
        });
        errors::join(scans.filter_map(Result::err).collect())
    }

    /// There's nothing to refresh: an item Plex has found again is the one it had before.
    /// One it hasn't is asked for again, as it can miss a request while it's busy.
    fn resolve_and_refresh(&self, items: &[MovedItem]) -> anyhow::Result<()> {
        wait_for_moved(
            self,
            self.patience,
            items,
            |_, _| Ok(true),
            |missing| {
                if let Err(e) = self.report_moved(missing) {
                    logf!("plex: {e:#}");
                }
            },
        )
    }

    fn refresh_library(&self) -> anyhow::Result<()> {
        self.get("/library/sections/all/refresh", &[]).map(drop)
    }
}

#[cfg(test)]
mod tests;
