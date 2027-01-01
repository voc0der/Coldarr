use serde_json::json;

use super::*;
use crate::logging::capture;
use crate::testclients::{Plex, password};
use crate::testserver::Server;

fn client(url: &str) -> Client {
    Client {
        patience: Patience {
            interval: Duration::from_millis(1),
            timeout: Duration::from_secs(10),
        },
        ..Client::new(url, password())
    }
}

/// A Plex with a movie and a show on hot storage.
fn library() -> (Plex, Client) {
    let plex = Plex::new(&["/hot", "/cold"]);
    plex.add(1, 1, "/hot/Movie A (2001)");
    plex.add(5, 2, "/hot/Show A");
    let client = client(&format!("{}/", plex.server.url));
    (plex, client)
}

fn moved(title: &str, old_path: &str, new_path: &str) -> MovedItem {
    MovedItem {
        title: title.into(),
        old_path: old_path.into(),
        new_path: new_path.into(),
    }
}

fn error<T: std::fmt::Debug>(result: anyhow::Result<T>, want: &str) {
    let err = format!("{:#}", result.unwrap_err());
    assert!(err.contains(want), "{err}");
}

fn folders<const N: usize>(paths: [&str; N]) -> HashSet<String> {
    paths.map(String::from).into()
}

#[test]
fn signs_in_with_the_token() {
    let (plex, client) = library();
    assert_eq!(client.version().unwrap(), "1.43.6.11212");
    assert_eq!(client.server_id().unwrap(), "plex-1");
    let request = &plex.server.requests()[0];
    assert_eq!(request.header("accept"), "application/json");
    assert_eq!(request.header("x-plex-product"), "Coldarr");

    let stranger = Client::new(&plex.server.url, &password()[1..]);
    error(stranger.version(), "GET /: Plex rejected the token");
    error(stranger.favorite_paths(), "listing libraries: ");
}

#[test]
fn unusable_answers_are_errors() {
    error(client(&Server::unreachable()).version(), "GET /: ");
    let other = Server::fixed(200, r#"{"version": "3.0"}"#);
    error(client(&other.url).version(), "isn't a Plex Media Server");
    let page = Server::fixed(200, "<html>");
    error(client(&page.url).library_item_ids(), "decoding response");
    let broken = Server::fixed(500, "oops");
    error(client(&broken.url).refresh_library(), "500");
}

#[test]
fn items_are_known_by_their_folders() {
    let (plex, client) = library();
    let ids = client.library_item_ids().unwrap();
    let known = |folder: &str| ids.get(folder).map(String::as_str);
    assert_eq!(known("/hot/Movie A (2001)"), Some("1"));
    assert_eq!(known("/hot/Show A"), Some("5"));
    assert_eq!(ids.len(), 2);

    // Shows are looked up a batch at a time, and one can be gone by then.
    for id in 100..160 {
        plex.add(id, 2, &format!("/hot/Show {id}"));
    }
    assert_eq!(client.library_item_ids().unwrap().len(), 62);
    let gone = ["998", "999"].map(String::from);
    assert!(client.shows(&gone).unwrap().is_empty());
}

/// A movie can have several versions, and a show can be spread over several folders.
#[test]
fn an_item_can_have_several_folders() {
    let item: Item = serde_json::from_value(json!({
        "Media": [
            { "Part": [{ "file": "/hot/A/A.cd1.mkv" }, { "file": "/hot/A/A.cd2.mkv" }] },
            { "Part": [{ "file": "/cold/A/A.4k.mkv" }] },
        ],
        "Location": [{ "path": "/tv/B/" }],
    }))
    .unwrap();
    assert_eq!(item.folders(), folders(["/hot/A", "/cold/A", "/tv/B"]));
}

/// Whatever is in a Favorites collection counts, in any library, as does the show that a
/// season or an episode in one is part of.
#[test]
fn favorites_are_the_ones_in_the_collections() {
    let (plex, client) = library();
    assert!(client.favorite_paths().unwrap().is_empty());

    for (id, folder) in [(6, "/hot/Show B"), (7, "/hot/Show C"), (8, "/hot/Show D")] {
        plex.add(id, 2, folder);
    }
    plex.add(2, 1, "/hot/Movie B");
    {
        let mut state = plex.state();
        let (movie, other, show) = (
            state.item(1, false),
            state.item(2, false),
            state.item(5, false),
        );
        state.collections = vec![
            (1, "Watch soon", vec![other]),
            (1, "Favorites", vec![movie]),
            (
                2,
                "favorites",
                vec![
                    show,
                    json!({ "ratingKey": "61", "type": "season", "parentRatingKey": "6" }),
                    json!({ "ratingKey": "71", "type": "episode", "parentRatingKey": "70",
                        "grandparentRatingKey": "7" }),
                ],
            ),
        ];
    }
    assert_eq!(
        client.favorite_paths().unwrap(),
        folders([
            "/hot/Movie A (2001)",
            "/hot/Show A",
            "/hot/Show B",
            "/hot/Show C"
        ])
    );
}

/// A show can be removed between the two requests it takes to get its folder.
#[test]
fn a_favorite_plex_no_longer_has_is_left_out() {
    let (plex, client) = library();
    let gone = json!({ "ratingKey": "99", "type": "show" });
    plex.state().collections = vec![(2, "Favorites", vec![gone])];
    assert!(client.favorite_paths().unwrap().is_empty());
}

#[test]
fn a_moved_item_is_found_by_scanning_its_new_folder() {
    let (plex, client) = library();
    client.report_moved(&[]).unwrap();
    assert!(plex.server.requests().is_empty());

    let items = [
        moved("Movie A", "/hot/Movie A (2001)", "/cold/Movie A (2001)/"),
        moved("Show A", "/hot/Show A", "/cold/Show A"),
    ];
    client.report_moved(&items).unwrap();
    client.resolve_and_refresh(&items).unwrap();
    // Both libraries are in both folders, so either could have it.
    assert_eq!(
        plex.state().scans,
        [
            "1 /cold/Movie A (2001)",
            "2 /cold/Movie A (2001)",
            "1 /cold/Show A",
            "2 /cold/Show A",
        ]
    );
}

/// Plex can miss a scan it's asked for while it's busy, so it's asked again.
#[test]
fn asks_again_for_an_item_it_missed() {
    let (plex, client) = library();
    plex.state().folders = [(1, vec!["/hot".into(), "/cold".into()])].into();
    plex.state().misses = 2;
    let items = [moved(
        "Movie A",
        "/hot/Movie A (2001)",
        "/cold/Movie A (2001)",
    )];
    client.report_moved(&items).unwrap();
    client.resolve_and_refresh(&items).unwrap();
    assert_eq!(plex.state().scans, ["1 /cold/Movie A (2001)"; 3]);
}

/// Plex only notices that an item has left a library in a full scan of it.
#[test]
fn a_library_an_item_left_is_scanned_whole() {
    let (plex, client) = library();
    plex.state().folders = [
        (1, vec!["/hot".into()]),
        (3, vec!["/cold".into()]),
        (4, vec!["/elsewhere".into()]),
    ]
    .into();
    let items = [moved(
        "Movie A",
        "/hot/Movie A (2001)",
        "/cold/Movie A (2001)",
    )];
    client.report_moved(&items).unwrap();
    assert_eq!(plex.state().scans, ["3 /cold/Movie A (2001)", "1"]);
}

/// Plex answers 200 to a scan of a folder that's in none of its libraries, so that has to be
/// said for it.
#[test]
fn a_folder_outside_every_library_is_an_error() {
    let (plex, mut client) = library();
    client.patience.timeout = Duration::from_millis(20);
    let items = [moved("Movie A", "/hot/Movie A (2001)", "/colder/Movie A")];
    let want =
        "scanning for Movie A: none of Plex's movie or show libraries include /colder/Movie A";
    error(client.report_moved(&items), want);
    error(
        client.resolve_and_refresh(&items),
        "could not refresh 1 item(s) in Plex: Movie A: no Plex item appeared at \
         /colder/Movie A within 20ms",
    );
    assert!(capture::contains(want));
    assert!(plex.state().scans.is_empty());
}

#[test]
fn scans_everything_when_asked_to() {
    let (plex, client) = library();
    client.refresh_library().unwrap();
    // It keeps the watch state of what has moved itself.
    client.restore_user_data().unwrap();
    assert_eq!(plex.state().scans, ["all"]);
}
