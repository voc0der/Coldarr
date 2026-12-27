use std::collections::HashSet;
use std::sync::Arc;

use askama::Template;
use hyper::StatusCode;

use super::links::Link;
use super::verify::Verify;
use super::web::{Request, Response};
use super::{Nav, Server, filters};
use crate::history::Record;
use crate::model::{ArrApp, Key};

/// How many records one page of History covers - and so one click of "Verify sizes", which
/// only checks the page on screen, so it costs the same however much history has piled up.
pub(super) const PAGE_SIZE: usize = 25;

#[derive(Default, Template)]
#[template(path = "history.html")]
struct HistoryPage {
    nav: Nav,
    error: Option<anyhow::Error>,
    rows: Vec<(Record, Vec<Link>)>,
    page: usize,
    pages: usize,
    total: usize,
}

/// One page of the records, counted from 1 - or the nearest there is.
fn paginate(mut all: Vec<Record>, page: usize) -> (Vec<Record>, usize, usize) {
    let pages = all.len().div_ceil(PAGE_SIZE).max(1);
    let page = page.clamp(1, pages);
    let mut records = all.split_off(((page - 1) * PAGE_SIZE).min(all.len()));
    records.truncate(PAGE_SIZE);
    (records, page, pages)
}

fn page_number(raw: Option<String>) -> usize {
    raw.and_then(|page| page.parse().ok()).unwrap_or(1)
}

impl Server {
    pub(super) fn history_page(&self, request: &Request) -> Response {
        self.show_history(self.read_history(page_number(request.query("page"))))
    }

    fn show_history(&self, page: anyhow::Result<HistoryPage>) -> Response {
        let page = match page {
            Ok(page) => page,
            Err(error) => HistoryPage {
                error: Some(error),
                ..HistoryPage::default()
            },
        };
        Response::page(&HistoryPage {
            nav: self.nav(),
            ..page
        })
    }

    fn read_history(&self, page: usize) -> anyhow::Result<HistoryPage> {
        let all = self.engine()?.history.all();
        let total = all.len();
        let links = self.links();

        // An item moved since the link cache last looked is cached at the folder it left,
        // whose Jellyfin item goes away once Jellyfin re-indexes. Its Jellyfin link is left
        // out until the next refresh, rather than pointing there.
        let moved_since = all
            .iter()
            .filter(|record| record.moved_at > links.cache.refreshed_at);
        let moved_since: HashSet<Key> = moved_since.map(Record::key).collect();

        let (records, page, pages) = paginate(all, page);
        let link = |record: Record| {
            // A record holds only the tier paths a move went between, never the item's own
            // folder, and Jellyfin's items are matched by folder - so this links to the
            // item wherever the cache last saw it.
            let (slugs, paths) = match record.arr_app {
                ArrApp::Radarr => (
                    &links.cache.radarr_title_slug_by_id,
                    &links.cache.radarr_path_by_id,
                ),
                ArrApp::Sonarr => (
                    &links.cache.sonarr_title_slug_by_id,
                    &links.cache.sonarr_path_by_id,
                ),
            };
            let path = paths
                .get(&record.item_id)
                .filter(|_| !moved_since.contains(&record.key()));
            let slug = slugs.get(&record.item_id);
            let known = |text: Option<&String>| text.cloned().unwrap_or_default();
            let links = links.of(record.arr_app, &known(slug), &known(path));
            (record, links)
        };
        let rows = records.into_iter().map(link).collect();
        Ok(HistoryPage {
            rows,
            page,
            pages,
            total,
            ..HistoryPage::default()
        })
    }

    /// Re-checks every record on one page against what's there now, in the background -
    /// see [`Verify`]. While a check is running, this only shows it.
    pub(super) fn start_verify(&self, request: &Request) -> Response {
        let mut verify = self.verify.lock().unwrap();
        if verify.as_ref().is_none_or(|verify| verify.done()) {
            let engine = match self.engine() {
                Ok(engine) => engine,
                Err(error) => return self.show_history(Err(error)),
            };
            let page = page_number(request.submitted("page"));
            let (records, ..) = paginate(engine.history.all(), page);
            let complete = request.field("mode") == "complete";
            *verify = Some(Verify::start(Arc::new(engine), records, complete));
        }
        Response::see_other("/history/verify/status")
    }

    pub(super) fn verify_page(&self) -> Response {
        let status = self
            .verify
            .lock()
            .unwrap()
            .as_ref()
            .map(|verify| verify.status());
        Response::page(&VerifyPage {
            nav: self.nav(),
            status,
        })
    }

    /// The polled part of the page.
    pub(super) fn verify_status(&self) -> Response {
        match &*self.verify.lock().unwrap() {
            Some(verify) => Response::page(&verify.status()),
            // Coldarr was restarted since.
            None => Response::text(StatusCode::OK, "").reload(),
        }
    }
}

#[derive(Template)]
#[template(path = "verify.html")]
struct VerifyPage {
    nav: Nav,
    status: Option<super::verify::Status>,
}
