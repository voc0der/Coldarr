use hyper::header::{self, HeaderName};
use hyper::{Method, StatusCode};
use url::Url;

use super::web::{Request, Response};

/// Headers every response carries: public pages and refusals as well as signed-in ones.
pub fn protect(request: &Request, response: Response) -> Response {
    let response = response
        .with_header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .with_header(header::X_FRAME_OPTIONS, "DENY")
        .with_header(header::REFERRER_POLICY, "same-origin")
        // The templates use inline scripts, event handlers and styles. Keep those working
        // while restricting resources, framing and form targets.
        .with_header(header::CONTENT_SECURITY_POLICY, "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'");
    if request.path().starts_with("/static/") {
        response
    } else {
        response.with_header(header::CACHE_CONTROL, "no-store")
    }
}

/// Refuses a request another site made a browser send. Browsers say where a request came
/// from in Sec-Fetch-Site; ones too old to are caught by an Origin that isn't this host -
/// the public one, behind a trusted proxy. With neither header it isn't a browser's.
pub fn refuse_cross_origin(request: &Request) -> Option<Response> {
    if matches!(request.method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return None;
    }
    const SEC_FETCH_SITE: HeaderName = HeaderName::from_static("sec-fetch-site");
    let same_origin = if let Some(site) = request.headers.get(SEC_FETCH_SITE) {
        site == "same-origin" || site == "none"
    } else if let Some(origin) = request.headers.get(header::ORIGIN) {
        origin
            .to_str()
            .is_ok_and(|origin| authority(origin) == Some(&request.host))
    } else {
        true
    };
    (!same_origin).then(|| {
        Response::text(StatusCode::FORBIDDEN, "cross-origin request refused: this form was submitted from another site, or by a browser too old to say where from")
    })
}

/// An origin's host and port, as a Host header names them.
fn authority(origin: &str) -> Option<&str> {
    Url::parse(origin).ok()?;
    origin.split_once("://").map(|(_, authority)| authority)
}

#[cfg(test)]
mod tests {
    use hyper::header::HeaderValue;

    use super::*;

    fn refused(method: Method, headers: &[(&'static str, &'static str)]) -> bool {
        let mut request = Request {
            method,
            host: "coldarr.example.com:8478".into(),
            ..Request::default()
        };
        for &(name, value) in headers {
            request
                .headers
                .insert(name, HeaderValue::from_static(value));
        }
        refuse_cross_origin(&request).is_some()
    }

    #[test]
    fn only_this_sites_own_forms_are_let_in() {
        for (headers, want) in [
            (vec![], false),
            (vec![("sec-fetch-site", "same-origin")], false),
            (vec![("sec-fetch-site", "none")], false),
            (vec![("sec-fetch-site", "cross-site")], true),
            // A sibling subdomain is another site as far as this is concerned.
            (vec![("sec-fetch-site", "same-site")], true),
            // What the browser says outright counts, whatever the Origin.
            (
                vec![("sec-fetch-site", "same-origin"), ("origin", "null")],
                false,
            ),
            (vec![("origin", "https://coldarr.example.com:8478")], false),
            (vec![("origin", "https://coldarr.example.com")], true),
            (vec![("origin", "https://evil.example.com")], true),
            (vec![("origin", "null")], true),
        ] {
            assert_eq!(refused(Method::POST, &headers), want, "{headers:?}");
            assert!(!refused(Method::GET, &headers), "{headers:?}");
        }
    }

    #[test]
    fn only_static_files_are_kept_by_browsers() {
        let caching = |target: &str| {
            let request = Request {
                target: target.into(),
                ..Request::default()
            };
            let response = protect(&request, Response::not_found());
            assert_eq!(response.headers["x-frame-options"], "DENY");
            assert_eq!(response.headers["x-content-type-options"], "nosniff");
            assert!(response.headers.contains_key("content-security-policy"));
            response.headers.get("cache-control").cloned()
        };
        assert_eq!(caching("/static/style.css"), None);
        for page in ["/", "/login", "/static"] {
            assert_eq!(caching(page).unwrap(), "no-store", "{page}");
        }
    }
}
