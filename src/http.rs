//! The HTTP client Coldarr reaches its configured apps with.
//!
//! Local servers' self-signed or mismatched certificates are accepted; public
//! IPs and DNS names other than localhost still need valid ones. That's
//! decided for each request, so a redirect to a public host restores
//! verification.

use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use cookie_store::CookieStore;
use ureq::Agent;
use ureq::http::{HeaderMap, Request, header};
use ureq::tls::{RootCerts, TlsConfig};
use url::{Host, Url, form_urlencoded};

const MAX_REDIRECTS: usize = 10;

/// Query or form parameters, in order.
pub type Params<'a> = [(&'a str, &'a str)];

/// Encodes query or form parameters.
pub fn encode(params: &Params<'_>) -> String {
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params)
        .finish()
}

/// Escapes one path segment, slashes included.
pub fn escape_segment(segment: &str) -> String {
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
    const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~');
    utf8_percent_encode(segment, SEGMENT).to_string()
}

/// Why a request got no response.
#[derive(Debug)]
pub enum Error {
    /// The request could not be built, usually because of its URL.
    Build(String),
    /// Nothing usable came back.
    Transport(String),
    /// Nothing came back in time. The request may well have arrived.
    TimedOut,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Build(msg) => write!(f, "building request: {msg}"),
            Error::Transport(msg) => f.write_str(msg),
            Error::TimedOut => f.write_str("timed out"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// A header's value, or "" without one that's readable.
    pub fn header(&self, name: &str) -> &str {
        let value = self.headers.get(name).and_then(|value| value.to_str().ok());
        value.unwrap_or_default()
    }
}

/// An answer other than success, so callers can tell a refusal - the server
/// decided not to do something - from a request that may never have arrived.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusError {
    pub method: String,
    pub path: String,
    pub code: u16,
    pub body: String,
}

impl fmt::Display for StatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let StatusError {
            method, path, code, ..
        } = self;
        let body = truncate(self.body.trim(), 500);
        write!(f, "{method} {path}: unexpected status {code}: {body}")
    }
}

impl std::error::Error for StatusError {}

/// Shortens a response that's quoted in an error: it can be a whole web page.
pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    format!("{}...", &s[..s.floor_char_boundary(max)])
}

/// How a connection to one host is made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    /// Certificates must be valid.
    Verified,
    /// A private or link-local address: any certificate will do.
    Local,
    /// This machine: any certificate will do, and no proxy is involved.
    Loopback,
}

fn route(url: &Url) -> Route {
    let ip = match url.host() {
        Some(Host::Domain(name)) => {
            let name = name.strip_suffix('.').unwrap_or(name);
            return if name.eq_ignore_ascii_case("localhost") {
                Route::Loopback
            } else {
                Route::Verified
            };
        }
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip).to_canonical(),
        None => return Route::Verified,
    };
    let local = match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_unicast_link_local(),
    };
    if ip.is_loopback() {
        Route::Loopback
    } else if local {
        Route::Local
    } else {
        Route::Verified
    }
}

struct Agents {
    verified: Agent,
    local: Agent,
    loopback: Agent,
    loopback_verified: Agent,
}

/// Shared, so connections are reused across app clients.
static AGENTS: LazyLock<Agents> = LazyLock::new(|| {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = |verify: bool| {
        let roots = rustls_native_certs::load_native_certs().certs;
        TlsConfig::builder()
            .unversioned_rustls_crypto_provider(provider.clone())
            .root_certs(RootCerts::from(roots.iter().map(|cert| {
                ureq::tls::Certificate::from_der(cert.as_ref()).to_owned()
            })))
            .disable_verification(!verify)
            .build()
    };
    let agent = |verify: bool, proxy: bool| {
        let mut config = Agent::config_builder()
            .http_status_as_error(false)
            // Redirects are followed here, not by ureq: each hop picks its
            // own agent, and with it whether certificates are verified.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .user_agent(concat!("Coldarr/", env!("COLDARR_VERSION")))
            .tls_config(tls(verify));
        if !proxy {
            config = config.proxy(None);
        }
        config.build().new_agent()
    };
    Agents {
        verified: agent(true, true),
        // Local servers may present any certificate; see route.
        local: agent(false, true),
        loopback: agent(false, false),
        loopback_verified: agent(true, false),
    }
});

/// A client with one timeout covering each request, redirects included.
#[derive(Debug)]
pub struct Client {
    timeout: Duration,
    /// Whether public-grade certificates are required everywhere.
    strict: bool,
    cookies: Option<Mutex<CookieStore>>,
}

impl Client {
    /// A client for a configured app, which may be a local server with a
    /// certificate nobody signed.
    pub fn new(timeout: Duration) -> Client {
        Client {
            timeout,
            strict: false,
            cookies: None,
        }
    }

    /// A client that accepts only valid certificates, wherever the server is.
    pub fn strict(timeout: Duration) -> Client {
        Client {
            strict: true,
            ..Client::new(timeout)
        }
    }

    /// Keeps cookies between requests.
    pub fn with_cookies(self) -> Client {
        Client {
            cookies: Some(Mutex::new(CookieStore::new())),
            ..self
        }
    }

    pub fn get(&self, url: &str, headers: &Params<'_>) -> Result<Response, Error> {
        self.send("GET", url, headers, None)
    }

    /// Sends a request and reads the whole response, following redirects.
    pub fn send(
        &self,
        method: &str,
        url: &str,
        headers: &Params<'_>,
        body: Option<&[u8]>,
    ) -> Result<Response, Error> {
        let mut url = Url::parse(url).map_err(|e| Error::Build(format!("{url:?}: {e}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Error::Transport(format!(
                "unsupported protocol scheme {:?}",
                url.scheme()
            )));
        }
        let origin = url.host_str().unwrap_or_default().to_ascii_lowercase();
        let deadline = Instant::now() + self.timeout;
        let mut method = method;
        let mut body = body;

        for _ in 0..=MAX_REDIRECTS {
            let trusted = same_site(&origin, url.host_str().unwrap_or_default());
            let mut response = self.exchange(method, &url, headers, body, trusted, deadline)?;
            let status = response.status().as_u16();

            let next = response
                .headers()
                .get(header::LOCATION)
                .filter(|_| matches!(status, 301 | 302 | 303 | 307 | 308))
                .map(|location| String::from_utf8_lossy(location.as_bytes()).into_owned());
            let Some(location) = next else {
                let body = response
                    .body_mut()
                    .with_config()
                    .limit(u64::MAX)
                    .read_to_vec()
                    .map_err(|e| Error::Transport(format!("reading response: {e}")))?;
                let headers = std::mem::take(response.headers_mut());
                return Ok(Response {
                    status,
                    headers,
                    body,
                });
            };
            url = url
                .join(&location)
                .ok()
                .filter(|next| matches!(next.scheme(), "http" | "https"))
                .ok_or_else(|| {
                    Error::Transport(format!("invalid redirect location {location:?}"))
                })?;
            if !matches!(status, 307 | 308) {
                body = None;
                method = "GET";
            }
        }
        Err(Error::Transport(format!(
            "stopped after {MAX_REDIRECTS} redirects"
        )))
    }

    fn agent(&self, url: &Url) -> &'static Agent {
        match route(url) {
            Route::Loopback if self.strict => &AGENTS.loopback_verified,
            Route::Loopback => &AGENTS.loopback,
            Route::Local if !self.strict => &AGENTS.local,
            _ => &AGENTS.verified,
        }
    }

    fn exchange(
        &self,
        method: &str,
        url: &Url,
        headers: &Params<'_>,
        body: Option<&[u8]>,
        trusted: bool,
        deadline: Instant,
    ) -> Result<ureq::http::Response<ureq::Body>, Error> {
        let mut target = url.clone();
        target.set_fragment(None);
        let _ = target.set_username("");
        let _ = target.set_password(None);

        let mut request = Request::builder().method(method).uri(target.as_str());
        for &(name, value) in headers {
            // Credentials don't follow a redirect to another site, and
            // neither does the type of a body that's no longer sent.
            let skip = (!trusted && name.eq_ignore_ascii_case("authorization"))
                || (body.is_none() && name.eq_ignore_ascii_case("content-type"));
            if !skip {
                request = request.header(name, value);
            }
        }
        let has_auth = headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("authorization"));
        if !has_auth && (!url.username().is_empty() || url.password().is_some()) {
            request = request.header(header::AUTHORIZATION, basic_auth_from(url));
        }
        if let Some(jar) = &self.cookies {
            let jar = jar.lock().unwrap();
            let cookies: Vec<String> = jar
                .get_request_values(url)
                .map(|(name, value)| format!("{name}={value}"))
                .collect();
            if !cookies.is_empty() {
                request = request.header(header::COOKIE, cookies.join("; "));
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Error::TimedOut);
        }
        let agent = self.agent(url);
        let build = |e: ureq::http::Error| Error::Build(e.to_string());
        let sent = match body {
            Some(body) => {
                let request = request.body(body).map_err(build)?;
                let request = agent
                    .configure_request(request)
                    .timeout_global(Some(remaining))
                    .build();
                agent.run(request)
            }
            None => {
                let request = request.body(()).map_err(build)?;
                let request = agent
                    .configure_request(request)
                    .timeout_global(Some(remaining))
                    .allow_non_standard_methods(true)
                    .build();
                agent.run(request)
            }
        };
        let response = sent.map_err(|e| match e {
            ureq::Error::Timeout(_) => Error::TimedOut,
            e => Error::Transport(describe(&e)),
        })?;

        if let Some(jar) = &self.cookies {
            let mut jar = jar.lock().unwrap();
            let cookies = response.headers().get_all(header::SET_COOKIE);
            for cookie in cookies.iter().filter_map(|cookie| cookie.to_str().ok()) {
                // One that can't be stored is one the server can't expect back.
                let _ = jar.parse(cookie, url);
            }
        }
        Ok(response)
    }
}

fn describe(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Io(e) => e.to_string(),
        e => e.to_string(),
    }
}

/// An Authorization header for a username and password.
pub fn basic_auth(username: &[u8], password: &[u8]) -> String {
    let raw = [username, b":", password].concat();
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(raw)
    )
}

/// Whether credentials meant for `origin` may go to `host`: only to the same
/// host or a subdomain of it.
fn same_site(origin: &str, host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == origin
        || host.strip_suffix(origin).is_some_and(|rest| {
            rest.ends_with('.') && ![origin, host.as_str()].into_iter().any(is_ip)
        })
}

/// An address has no subdomains, whichever side of the comparison it's on.
fn is_ip(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok()
}

fn basic_auth_from(url: &Url) -> String {
    let decode = |s| percent_encoding::percent_decode_str(s).collect::<Vec<u8>>();
    basic_auth(
        &decode(url.username()),
        &decode(url.password().unwrap_or_default()),
    )
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};

    use super::*;
    use crate::testserver::{Reply, Server};

    fn client() -> Client {
        Client::new(Duration::from_secs(5))
    }

    #[test]
    fn only_local_addresses_may_have_any_certificate() {
        for (host, want) in [
            ("172.30.12.102", Route::Local),
            ("10.0.0.2", Route::Local),
            ("192.168.1.2", Route::Local),
            ("169.254.1.2", Route::Local),
            ("[fd00::2]", Route::Local),
            ("[fe80::2]", Route::Local),
            ("[::ffff:172.30.12.102]", Route::Local),
            ("127.0.0.1", Route::Loopback),
            ("[::1]", Route::Loopback),
            ("localhost", Route::Loopback),
            ("LOCALHOST.", Route::Loopback),
            ("example.com", Route::Verified),
            ("localhost.example.com", Route::Verified),
            ("8.8.8.8", Route::Verified),
            ("172.32.0.1", Route::Verified),
            ("[2001:4860:4860::8888]", Route::Verified),
        ] {
            let url = Url::parse(&format!("https://{host}/")).unwrap();
            assert_eq!(route(&url), want, "{host}");
        }
        assert_eq!(route(&Url::parse("data:x").unwrap()), Route::Verified);
    }

    #[test]
    fn each_address_gets_its_own_checks() {
        let strict = Client::strict(Duration::from_secs(5));
        for (url, usual, when_strict) in [
            (
                "https://localhost/",
                &AGENTS.loopback,
                &AGENTS.loopback_verified,
            ),
            ("https://10.0.0.2/", &AGENTS.local, &AGENTS.verified),
            ("https://example.com/", &AGENTS.verified, &AGENTS.verified),
        ] {
            let url = Url::parse(url).unwrap();
            assert!(std::ptr::eq(client().agent(&url), usual), "{url}");
            assert!(std::ptr::eq(strict.agent(&url), when_strict), "{url}");
        }
    }

    #[test]
    fn strict_clients_refuse_a_certificate_nobody_signed() {
        let server = Server::tls(|_| Reply::ok("hello"));
        let response = client().get(&server.url, &[]).unwrap();
        assert_eq!((response.status, response.text().as_str()), (200, "hello"));
        let strict = Client::strict(Duration::from_secs(5));
        let e = strict.get(&server.url, &[]).unwrap_err().to_string();
        assert!(e.to_lowercase().contains("certificate"), "{e}");
    }

    #[test]
    fn redirects_are_followed() {
        let server = Server::new(|r| match r.path.as_str() {
            "/301" => Reply::status(301, "").with_header("Location", "/end?x=1"),
            "/307" => Reply::status(307, "").with_header("Location", "/end"),
            "/loop" => Reply::status(302, "").with_header("Location", "/loop"),
            "/bad" => Reply::status(302, "").with_header("Location", "ftp://example.com/"),
            "/304" => Reply::status(304, "").with_header("Location", "/end"),
            _ => Reply::ok("end"),
        });
        let url = |path: &str| format!("{}{path}", server.url);
        let post = |path: &str| {
            let headers = [
                ("Content-Type", "text/plain"),
                ("X-Api-Key", "k"),
                ("Authorization", "a"),
            ];
            client().send("POST", &url(path), &headers, Some(b"body"))
        };
        assert_eq!(post("/301").unwrap().text(), "end");
        assert_eq!(post("/307").unwrap().text(), "end");
        let ends = server.requests_to("/end");
        assert_eq!(
            (ends[0].method.as_str(), ends[0].text().as_str()),
            ("GET", "")
        );
        assert_eq!(
            (ends[0].query("x").as_str(), ends[0].header("content-type")),
            ("1", "")
        );
        assert_eq!(
            (ends[1].method.as_str(), ends[1].text().as_str()),
            ("POST", "body")
        );
        assert_eq!(
            (ends[1].header("x-api-key"), ends[1].header("authorization")),
            ("k", "a")
        );

        assert!(
            post("/loop")
                .unwrap_err()
                .to_string()
                .contains("stopped after 10 redirects")
        );
        assert!(
            post("/bad")
                .unwrap_err()
                .to_string()
                .contains("invalid redirect location")
        );
        assert_eq!(client().get(&url("/304"), &[]).unwrap().status, 304);
    }

    /// 127.0.0.1 and localhost are the same server here, but not the same site.
    #[test]
    fn authorization_does_not_follow_to_another_site() {
        let server = Server::new(|r| match r.path.as_str() {
            "/away" => {
                let away = format!("http://localhost:{}/end", r.query("port"));
                Reply::status(302, "").with_header("Location", &away)
            }
            _ => Reply::ok(""),
        });
        let port = server.url.rsplit_once(':').unwrap().1;
        let url = format!("{}/away?port={port}", server.url);
        client().get(&url, &[("Authorization", "secret")]).unwrap();
        assert_eq!(
            server.requests_to("/away")[0].header("authorization"),
            "secret"
        );
        assert_eq!(server.requests_to("/end")[0].header("authorization"), "");

        assert!(same_site("example.com", "API.example.com"));
        assert!(!same_site("example.com", "badexample.com"));
        assert!(!same_site("0.0.1", "127.0.0.1"));
        assert!(!same_site("127.0.0.1", "x.127.0.0.1"));
    }

    #[test]
    fn a_login_in_the_url_is_sent_as_one() {
        let server = Server::fixed(200, "");
        let url = server.url.replace("http://", "http://user:p%40ss@");
        client().get(&url, &[]).unwrap();
        client().get(&url, &[("Authorization", "own")]).unwrap();
        let requests = server.requests();
        assert_eq!(requests[0].header("authorization"), "Basic dXNlcjpwQHNz");
        assert_eq!(requests[1].header("authorization"), "own");
    }

    #[test]
    fn cookies_are_kept_only_when_asked_for() {
        let server = Server::new(|_| Reply::ok("").with_header("Set-Cookie", "a=1; Path=/"));
        let (plain, jar) = (client(), client().with_cookies());
        for c in [&plain, &plain, &jar, &jar] {
            c.get(&server.url, &[]).unwrap();
        }
        let cookies: Vec<_> = server
            .requests()
            .iter()
            .map(|r| r.header("cookie").to_string())
            .collect();
        assert_eq!(cookies, ["", "", "", "a=1"]);
    }

    #[test]
    fn requests_time_out() {
        // Answers only once the client has given up.
        let (gave_up, wait) = std::sync::mpsc::channel::<()>();
        let wait = std::sync::Mutex::new(wait);
        let server = Server::new(move |_| {
            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(10));
            Reply::ok("")
        });
        let start = Instant::now();
        let quick = Client::new(Duration::from_millis(50));
        assert!(matches!(quick.get(&server.url, &[]), Err(Error::TimedOut)));
        assert!(start.elapsed() < Duration::from_secs(5));
        drop(gave_up);
        // Redirects count towards the time a request may take.
        let e = Client::new(Duration::ZERO).get(&server.url, &[]);
        assert_eq!(e.unwrap_err().to_string(), "timed out");
    }

    /// Such as a Deluge daemon's own port in place of its Web UI's.
    #[test]
    fn a_server_that_speaks_something_else() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 1024]).unwrap();
            stream.write_all(b"220 ready\r\n\r\n").unwrap();
        });
        let e = client().get(&url, &[]).unwrap_err();
        assert!(e.to_string().starts_with("protocol: "), "{e}");
        server.join().unwrap();
    }

    #[test]
    fn unusable_urls() {
        for url in ["http://a b/", "nonsense", ""] {
            assert!(
                matches!(client().get(url, &[]), Err(Error::Build(_))),
                "{url}"
            );
        }
        let bad_header = client().get("http://localhost/", &[("X", "a\nb")]);
        assert!(matches!(bad_header, Err(Error::Build(_))));
        let e = client().get("ftp://example.com/", &[]).unwrap_err();
        assert_eq!(e.to_string(), "unsupported protocol scheme \"ftp\"");
        assert_eq!(escape_segment("a/b ü"), "a%2Fb%20%C3%BC");
        assert_eq!(encode(&[("a", "b c"), ("d", "&")]), "a=b+c&d=%26");
    }
}
