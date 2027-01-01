//! Requests and responses as the web GUI's handlers see them: read in full, and written
//! in one go, so a handler never deals with a half-sent page.

use std::borrow::Cow;
use std::net::IpAddr;

use askama::Template;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, StatusCode};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use url::form_urlencoded;

/// A request, read in full.
#[derive(Clone, Debug, Default)]
pub struct Request {
    pub method: Method,
    /// The path and query, as they were sent.
    pub target: String,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
    /// The host and port the browser asked for - what a trusted proxy says, behind one.
    pub host: String,
    /// Whether it came over HTTPS, to Coldarr itself or by a trusted proxy's account.
    pub https: bool,
    /// The client's address: a trusted proxy's word for it, behind one.
    pub client: Option<IpAddr>,
    /// Who a trusted proxy says it signed in, if Coldarr is set up to go by that.
    pub user: Option<String>,
    /// What the route's `{}` stood for.
    pub param: String,
}

impl Request {
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }

    /// A query parameter.
    pub fn query(&self, name: &str) -> Option<String> {
        let (_, query) = self.target.split_once('?')?;
        first(query.as_bytes(), name)
    }

    pub fn header(&self, name: &str) -> &str {
        let value = self.headers.get(name);
        value.and_then(|v| v.to_str().ok()).unwrap_or_default()
    }

    /// A header's every value, for one that may be repeated.
    pub fn header_values(&self, name: &str) -> impl Iterator<Item = &str> {
        self.headers
            .get_all(name)
            .iter()
            .filter_map(|v| v.to_str().ok())
    }

    /// The submitted form, if there is one.
    fn form(&self) -> &[u8] {
        let kind = self
            .header("content-type")
            .split(';')
            .next()
            .unwrap_or_default();
        if kind
            .trim()
            .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        {
            &self.body
        } else {
            &[]
        }
    }

    /// A form field, if it was submitted at all.
    pub fn submitted(&self, name: &str) -> Option<String> {
        first(self.form(), name)
    }

    /// A form field as typed, empty if it wasn't submitted.
    pub fn field(&self, name: &str) -> String {
        self.submitted(name).unwrap_or_default()
    }

    /// A form field without the spaces around it.
    pub fn trimmed(&self, name: &str) -> String {
        self.field(name).trim().to_string()
    }

    /// Every value submitted under one name.
    pub fn fields(&self, name: &str) -> Vec<String> {
        let pairs = form_urlencoded::parse(self.form());
        pairs
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.into_owned())
            .collect()
    }

    /// Whether a checkbox was ticked.
    pub fn checked(&self, name: &str) -> bool {
        self.submitted(name).as_deref() == Some("on")
    }

    pub fn cookie(&self, name: &str) -> Option<&str> {
        let pairs = self
            .header_values("cookie")
            .flat_map(|header| header.split(';'));
        let mut cookies = pairs.filter_map(|pair| pair.trim().split_once('='));
        cookies.find(|(n, _)| *n == name).map(|(_, value)| value)
    }
}

fn first(encoded: &[u8], name: &str) -> Option<String> {
    let mut pairs = form_urlencoded::parse(encoded);
    pairs.find(|(n, _)| n == name).map(|(_, v)| v.into_owned())
}

#[derive(Clone, Debug)]
pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Cow<'static, [u8]>,
}

impl Response {
    pub fn new(
        status: StatusCode,
        content_type: &'static str,
        body: impl Into<Cow<'static, [u8]>>,
    ) -> Response {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
        Response {
            status,
            headers,
            body: body.into(),
        }
    }

    /// A page, or part of one. It's rendered whole before anything is sent, so one that
    /// can't be is a clean error rather than half a page.
    pub fn page(page: &impl Template) -> Response {
        match page.render() {
            Ok(html) => Response::new(
                StatusCode::OK,
                "text/html; charset=utf-8",
                html.into_bytes(),
            ),
            Err(err) => Response::text(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
        }
    }

    /// A line of plain text: an error, usually.
    pub fn text(status: StatusCode, message: &str) -> Response {
        Response::new(
            status,
            "text/plain; charset=utf-8",
            format!("{message}\n").into_bytes(),
        )
    }

    pub fn not_found() -> Response {
        Response::text(StatusCode::NOT_FOUND, "404 page not found")
    }

    /// Has htmx reload the whole page, rather than swap in this part of it.
    pub fn reload(self) -> Response {
        self.with_header(HeaderName::from_static("hx-refresh"), "true")
    }

    fn redirect(status: StatusCode, to: &str) -> Response {
        // What a header can't hold, a URL can't either, unencoded.
        const UNSAFE: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'<').add(b'>');
        let to = utf8_percent_encode(to, UNSAFE).to_string();
        Response::text(status, &to).with_header(header::LOCATION, &to)
    }

    /// Sends the browser somewhere else for now.
    pub fn found(to: &str) -> Response {
        Response::redirect(StatusCode::FOUND, to)
    }

    /// Sends the browser on from a form, to a page that can be reloaded.
    pub fn see_other(to: &str) -> Response {
        Response::redirect(StatusCode::SEE_OTHER, to)
    }

    /// Sends the browser to where a page has moved for good.
    pub fn moved(to: &str) -> Response {
        Response::redirect(StatusCode::MOVED_PERMANENTLY, to)
    }

    pub fn with_status(self, status: StatusCode) -> Response {
        Response { status, ..self }
    }

    /// Adds a header, unless `value` can't be one.
    pub fn with_header(mut self, name: HeaderName, value: &str) -> Response {
        if let Ok(value) = HeaderValue::from_str(value) {
            self.headers.append(name, value);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(body: &str) -> Request {
        let mut request = Request {
            body: body.into(),
            ..Request::default()
        };
        let kind = HeaderValue::from_static("application/x-www-form-urlencoded; charset=UTF-8");
        request.headers.insert(header::CONTENT_TYPE, kind);
        request
    }

    #[test]
    fn forms_are_read_field_by_field() {
        let request = form("name=+Radarr%26co+&box=on&day=mon&day=tue&empty=");
        assert_eq!(request.field("name"), " Radarr&co ");
        assert_eq!(request.trimmed("name"), "Radarr&co");
        assert!(request.checked("box") && !request.checked("name") && !request.checked("other"));
        assert_eq!(request.fields("day"), ["mon", "tue"]);
        assert_eq!(request.submitted("empty").as_deref(), Some(""));
        assert_eq!(request.submitted("other"), None);

        // A body that isn't a form has no fields.
        let request = Request {
            body: b"name=x".into(),
            ..Request::default()
        };
        assert_eq!(request.submitted("name"), None);
    }

    #[test]
    fn targets_split_into_path_and_query() {
        let request = Request {
            target: "/login?return_to=%2Fplan&x".into(),
            ..Request::default()
        };
        assert_eq!(request.path(), "/login");
        assert_eq!(request.query("return_to").as_deref(), Some("/plan"));
        assert_eq!(request.query("x").as_deref(), Some(""));
        assert_eq!(request.query("y"), None);
    }

    #[test]
    fn cookies_are_found_by_name() {
        let mut request = Request::default();
        request
            .headers
            .append(header::COOKIE, HeaderValue::from_static("a=1; bb=2"));
        request
            .headers
            .append(header::COOKIE, HeaderValue::from_static("c=3=4"));
        let found = ["a", "b", "bb", "c"].map(|name| request.cookie(name));
        assert_eq!(found, [Some("1"), None, Some("2"), Some("3=4")]);
    }

    #[test]
    fn redirects_are_valid_headers() {
        let response = Response::found("/plan?x=é y");
        assert_eq!(response.status, StatusCode::FOUND);
        assert_eq!(response.headers[header::LOCATION], "/plan?x=%C3%A9%20y");
        let response = Response::found("/a\r\nSet-Cookie: x=y");
        assert_eq!(
            response.headers[header::LOCATION],
            "/a%0D%0ASet-Cookie:%20x=y"
        );
    }

    #[test]
    fn a_page_that_cant_be_rendered_is_an_error() {
        struct Broken;
        impl std::fmt::Display for Broken {
            fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                Err(std::fmt::Error)
            }
        }
        #[derive(Template)]
        #[template(source = "{{ part }}", ext = "txt")]
        struct Page {
            part: Broken,
        }
        let response = Response::page(&Page { part: Broken });
        assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn a_header_that_cant_be_sent_is_left_out() {
        let response = Response::not_found().with_header(header::LOCATION, "a\r\nb: c");
        assert!(!response.headers.contains_key(header::LOCATION));
    }
}
