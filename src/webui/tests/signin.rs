use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use aws_lc_rs::digest;
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::{KeySize, PublicKeyComponents};
use aws_lc_rs::signature::{
    ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _, RSA_PKCS1_SHA256, RsaKeyPair,
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use proptest::prelude::*;
use serde_json::{Map, Value, json};
use url::Url;

use super::*;
use crate::logging::capture;
use crate::testserver::{self, Reply};
use crate::time::Time;
use crate::webui::auth::clean_return_to;
use crate::webui::oidc::{SECRET_APP, Settings, stored_secret};
use crate::webui::web::Request;

fn cookie_set<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    let cookies = response.headers.get_all(header::SET_COOKIE).iter();
    let mut cookies = cookies.map(|cookie| cookie.to_str().unwrap());
    cookies.find(|cookie| cookie.split_once('=').unwrap().0 == name)
}

#[test]
fn return_paths_stay_on_this_site() {
    let longest = format!("/plan?q={}", "a".repeat(2048 - "/plan?q=".len()));
    for (raw, want) in [
        ("/plan?page=1", "/plan?page=1"),
        (longest.as_str(), longest.as_str()),
        (&format!("{longest}a"), "/"),
        ("", "/"),
        ("plan", "/"),
        ("https://evil.example/plan", "/"),
        ("//evil.example/plan", "/"),
        (r"/\evil.example/plan", "/"),
        (r"/x/../\evil.example", "/"),
        (r"/#/../\evil.example", "/"),
        ("/#/../\0", "/"),
        ("/\t/evil.example", "/"),
        ("/login", "/"),
        ("/login?return_to=/plan", "/"),
        ("/auth/login", "/"),
        ("/%61uth/logout", "/"),
        ("/auth/callback?code=x", "/"),
    ] {
        assert_eq!(clean_return_to(raw), want, "{raw:?}");
    }
}

proptest! {
    /// Wherever a link to the login page says to go, the browser ends up on this site.
    #[test]
    fn signing_in_never_leaves_the_site(raw in r#"([/\\.a-z?#%:@\t\x00-\x1f]|//|evil\.example|\PC){0,24}"#) {
        let to = Response::found(clean_return_to(&raw));
        let base = Url::parse("https://coldarr.test/login").unwrap();
        let landed = base.join(location(&to)).unwrap();
        prop_assert_eq!(landed.origin(), base.origin());
        prop_assert!(landed.path() != "/login" && !landed.path().starts_with("/auth/"));
    }
}

#[test]
fn the_password_opens_a_session() {
    env::testing::set("COLDARR_PASSWORD", " pw\n");
    let site = Setup::new().start().unwrap();
    assert_eq!(
        location(&site.get("/settings/tiers?x=1")),
        "/login?return_to=%2Fsettings%2Ftiers%3Fx%3D1"
    );
    let page = site.page("/login?return_to=/settings/tiers");
    assert_has(
        &page,
        &[
            r#"<main class="portal">"#,
            r#"value="/settings/tiers""#,
            r#"type="password""#,
        ],
    );
    assert_lacks(&page, &["<nav>", "signed out", "OIDC login"]);

    let page = site.submit("/login", &[("password", "wrong"), ("return_to", "/plan")]);
    assert_has(&page, &["Incorrect password.", r#"value="/plan""#]);
    assert!(site.cookies.borrow().is_empty());

    let response = site.post(
        "/login",
        &[("password", "pw"), ("return_to", "/settings/tiers")],
    );
    assert_eq!(
        (response.status, location(&response)),
        (StatusCode::FOUND, "/settings/tiers")
    );
    let cookie = cookie_set(&response, "coldarr_session").unwrap();
    assert!(
        cookie.ends_with("; Path=/; Max-Age=43200; HttpOnly; SameSite=Lax"),
        "{cookie}"
    );
    site.page("/settings/tiers");
    // There's nothing to sign in to any more.
    assert_eq!(location(&site.get("/login?return_to=/plan")), "/plan");
    assert_eq!(location(&site.get("/login?return_to=//evil.example")), "/");

    // Signing out ends the session itself, not just the browser's memory of it.
    let session = site.cookies.borrow().clone();
    let response = site.get("/auth/logout");
    assert_eq!(location(&response), "/login?signed_out=1");
    assert!(
        cookie_set(&response, "coldarr_session")
            .unwrap()
            .contains("=; Path=/; Max-Age=0;")
    );
    assert_has(
        &site.page("/login?signed_out=1"),
        &["You've been signed out."],
    );
    *site.cookies.borrow_mut() = session;
    assert_eq!(site.get("/settings/tiers").status, StatusCode::FOUND);
}

#[test]
fn sessions_end_after_twelve_hours() {
    let site = Setup::new().sign_in();
    site.page("/settings/tiers");
    let mut state = site.server.auth.state.lock().unwrap();
    for ends in state.sessions.values_mut() {
        assert!(*ends > Instant::now() + Duration::from_mins(12 * 60 - 1));
        *ends = Instant::now() - Duration::from_secs(1);
    }
    drop(state);
    assert_eq!(site.get("/settings/tiers").status, StatusCode::FOUND);
    // Signing in again clears the old one out.
    site.post("/login", &[("password", "pw")]);
    assert_eq!(site.server.auth.state.lock().unwrap().sessions.len(), 1);
}

#[test]
fn a_page_whose_session_ended_is_replaced_whole() {
    env::testing::set("COLDARR_PASSWORD", "pw");
    let site = Setup::new().start().unwrap();
    for (page, back) in [
        ("https://coldarr.test/plan?x=1#top", "%2Fplan%3Fx%3D1"),
        ("https://coldarr.test/login", "%2F"),
        ("", "%2F"),
        ("nonsense", "%2F"),
    ] {
        let request = Request {
            target: "/plan/apply/status".into(),
            ..Request::default()
        };
        let request = with_header(request, "hx-request", "true");
        let response = site.send(with_header(request, "hx-current-url", page));
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers["hx-redirect"],
            format!("/login?return_to={back}"),
            "{page}"
        );
    }
}

#[test]
fn cookies_over_https_belong_to_this_host_alone() {
    env::testing::set("COLDARR_PASSWORD", "pw");
    let site = Setup::new().start().unwrap();
    let request = Request {
        https: true,
        ..form_request("/login", &[("password", "pw")])
    };
    let response = site.send(request);
    let cookie = cookie_set(&response, "__Host-coldarr_session").unwrap();
    assert!(
        cookie.ends_with("; Path=/; Max-Age=43200; HttpOnly; SameSite=Lax; Secure"),
        "{cookie}"
    );
    let get = |https| Request {
        https,
        target: "/settings/tiers".into(),
        ..Request::default()
    };
    assert_eq!(site.send(get(true)).status, StatusCode::OK);
    assert_eq!(site.send(get(false)).status, StatusCode::FOUND);

    // The unprefixed name, which a sibling subdomain could set, counts for nothing.
    let session = site
        .cookies
        .borrow_mut()
        .remove("__Host-coldarr_session")
        .unwrap();
    site.cookies
        .borrow_mut()
        .insert("coldarr_session".into(), session);
    assert_eq!(site.send(get(true)).status, StatusCode::FOUND);
}

#[test]
fn guessing_is_logged_and_stopped() {
    env::testing::set("COLDARR_PASSWORD", "pw");
    let site = Setup::new().start().unwrap();
    let attempt = |password: &str, client: &str| {
        let client = Some(client.parse().unwrap());
        site.send(Request {
            client,
            ..form_request("/login", &[("password", password)])
        })
    };
    for _ in 0..9 {
        assert_eq!(attempt("guess", "192.0.2.77").status, StatusCode::OK);
    }
    // Getting it right starts the count over.
    assert_eq!(attempt("pw", "192.0.2.77").status, StatusCode::FOUND);
    for _ in 0..10 {
        assert_eq!(attempt("guess", "192.0.2.77").status, StatusCode::OK);
    }
    for _ in 0..2 {
        let response = attempt("pw", "192.0.2.77");
        assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers[header::RETRY_AFTER], "900");
        assert_has(
            &text(&response),
            &["Too many failed sign-in attempts.", r#"type="password""#],
        );
    }
    assert_eq!(attempt("pw", "192.0.2.78").status, StatusCode::FOUND);

    assert_eq!(capture::count("wrong password from 192.0.2.77"), 19);
    assert_eq!(
        capture::count("signed in with the password from 192.0.2.77"),
        1
    );
    assert_eq!(
        capture::count("refusing password sign-ins from 192.0.2.77"),
        1
    );
}

#[test]
fn the_password_comes_from_a_file_first() {
    let setup = Setup::new();
    let file = setup.at("password");
    std::fs::write(&file, "from-file\n").unwrap();
    env::testing::set("COLDARR_PASSWORD_FILE", &file);
    env::testing::set("COLDARR_PASSWORD", "from-env");
    let site = setup.start().unwrap();
    assert_has(
        &site.submit("/login", &[("password", "from-env")]),
        &["Incorrect"],
    );
    assert_eq!(
        location(&site.post("/login", &[("password", "from-file")])),
        "/"
    );

    std::fs::write(&file, " \n").unwrap();
    let error = |setup: Setup| format!("{:#}", setup.start().err().unwrap());
    assert!(error(Setup::new()).contains("is empty"));
    env::testing::set("COLDARR_PASSWORD_FILE", "/no/such/file");
    assert!(error(Setup::new()).contains("reading COLDARR_PASSWORD_FILE /no/such/file"));
}

#[test]
fn a_password_is_made_up_when_none_is_set() {
    let site = Setup::new().start().unwrap();
    let password = site.server.auth.password.clone().unwrap();
    assert_eq!(password.len(), 64);
    assert!(capture::contains(&format!("password: {password}")));
    assert_eq!(
        location(&site.post("/login", &[("password", &password)])),
        "/"
    );
}

/// Just enough of an OpenID provider: discovery, keys, a token endpoint that checks the
/// PKCE verifier against the challenge from the login redirect, and userinfo.
struct Issuer {
    server: testserver::Server,
    answers: Arc<Mutex<Answers>>,
}

struct Answers {
    url: String,
    discovery: Value,
    /// From the authorization request; the token request has to match them.
    challenge: String,
    redirect_uri: String,
    /// The ID token's claims, over iss, aud, and exp.
    claims: Value,
    userinfo: Reply,
    /// Replaces the token endpoint's answer.
    tokens: Option<Reply>,
    /// The ID token's header, and what signs it.
    sign: (Value, fn(&str) -> String),
    /// How each token request sent the client's credentials.
    client_auth: Vec<&'static str>,
    /// Which of the two the provider takes, if not both.
    accepts: Option<&'static str>,
}

/// Shared by every issuer: making one is the slowest thing these tests do.
static RSA_KEY: LazyLock<RsaKeyPair> =
    LazyLock::new(|| RsaKeyPair::generate(KeySize::Rsa2048).unwrap());
static EC_KEY: LazyLock<EcdsaKeyPair> =
    LazyLock::new(|| EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap());

fn b64(bytes: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn rs256(message: &str) -> String {
    let mut signature = vec![0; RSA_KEY.public_modulus_len()];
    let rng = SystemRandom::new();
    RSA_KEY
        .sign(&RSA_PKCS1_SHA256, &rng, message.as_bytes(), &mut signature)
        .unwrap();
    b64(signature)
}

fn es256(message: &str) -> String {
    b64(EC_KEY
        .sign(&SystemRandom::new(), message.as_bytes())
        .unwrap())
}

fn token(header: &Value, claims: &Value, sign: fn(&str) -> String) -> String {
    let message = format!("{}.{}", b64(header.to_string()), b64(claims.to_string()));
    let signature = sign(&message);
    format!("{message}.{signature}")
}

fn merge(base: &Value, over: &Value) -> Value {
    let mut merged: Map<String, Value> = base.as_object().unwrap().clone();
    merged.extend(over.as_object().unwrap().clone());
    merged.into()
}

impl Answers {
    fn answer(&mut self, request: &testserver::Request) -> Reply {
        let url = &self.url;
        match request.path.as_str() {
            "/.well-known/openid-configuration" => {
                let found = json!({
                    "issuer": url,
                    "authorization_endpoint": format!("{url}/authorize"),
                    "token_endpoint": format!("{url}/token"),
                    "jwks_uri": format!("{url}/keys"),
                    "userinfo_endpoint": format!("{url}/userinfo"),
                    "id_token_signing_alg_values_supported": ["RS256", "ES256", "HS256"],
                });
                Reply::json(&merge(&found, &self.discovery))
            }
            "/keys" => {
                let rsa: PublicKeyComponents<Vec<u8>> = RSA_KEY.public_key().into();
                let point = EC_KEY.public_key().as_ref();
                Reply::json(&json!({"keys": [
                    {"kty": "unheard-of", "n": 5},
                    {"kty": "RSA", "kid": "rsa", "use": "sig", "n": b64(rsa.n), "e": b64(rsa.e)},
                    {"kty": "EC", "kid": "ec", "crv": "P-256", "x": b64(&point[1..33]), "y": b64(&point[33..])},
                ]}))
            }
            "/token" => self.tokens(request),
            "/userinfo" if request.header("authorization") == "Bearer access-1" => {
                self.userinfo.clone()
            }
            _ => Reply::not_found(),
        }
    }

    fn tokens(&mut self, request: &testserver::Request) -> Reply {
        let basic = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("coldarr:s%26cret")
        );
        let client_auth = if request.header("authorization") == basic {
            "basic"
        } else if request.form("client_id") == "coldarr"
            && request.form("client_secret") == "s&cret"
        {
            "post"
        } else {
            "none"
        };
        self.client_auth.push(client_auth);
        let verifier = request.form("code_verifier");
        let matches = request.form("grant_type") == "authorization_code"
            && request.form("code") == "code-1"
            && request.form("redirect_uri") == self.redirect_uri
            && b64(digest::digest(&digest::SHA256, verifier.as_bytes())) == self.challenge
            && self.accepts.is_none_or(|accepted| accepted == client_auth);
        if !matches || client_auth == "none" {
            return Reply::status(400, r#"{"error": "invalid_grant"}"#);
        }
        if let Some(reply) = &self.tokens {
            return reply.clone();
        }
        let hour = Time::now().timestamp().as_second() + 3600;
        let claims = json!({"iss": self.url, "aud": "coldarr", "exp": hour});
        let (header, sign) = &self.sign;
        let id_token = token(header, &merge(&claims, &self.claims), *sign);
        Reply::json(&json!({"access_token": "access-1", "id_token": id_token}))
    }
}

impl Issuer {
    fn new() -> Issuer {
        let answers = Arc::new(Mutex::new(Answers {
            url: String::new(),
            discovery: json!({}),
            challenge: String::new(),
            redirect_uri: String::new(),
            claims: json!({}),
            userinfo: Reply::not_found(),
            tokens: None,
            sign: (json!({"alg": "RS256", "kid": "rsa"}), rs256),
            client_auth: Vec::new(),
            accepts: None,
        }));
        let shared = answers.clone();
        let server = testserver::Server::new(move |r| shared.lock().unwrap().answer(r));
        answers.lock().unwrap().url.clone_from(&server.url);
        Issuer { server, answers }
    }

    fn answers(&self) -> std::sync::MutexGuard<'_, Answers> {
        self.answers.lock().unwrap()
    }

    /// A Coldarr that signs in with this provider.
    fn site(&self) -> Site {
        self.site_with(|_| {})
    }

    fn site_with(&self, change: impl FnOnce(&mut crate::config::OidcAuthConfig)) -> Site {
        let mut setup = Setup::new();
        let oidc = &mut setup.config.auth.oidc;
        oidc.enabled = true;
        oidc.issuer_url.clone_from(&self.server.url);
        oidc.client_id = "coldarr".into();
        change(oidc);
        setup
            .connections
            .set(SECRET_APP, stored_secret("coldarr", "s&cret"))
            .unwrap();
        setup.start().unwrap()
    }

    /// Follows the login page's link, and gets ready to answer for a user with `claims`.
    /// Returns what the browser was sent to the provider with.
    fn begin(&self, site: &Site, target: &str, claims: &Value) -> BTreeMap<String, String> {
        self.expect(&site.get(target), claims)
    }

    fn expect(&self, response: &Response, claims: &Value) -> BTreeMap<String, String> {
        assert_eq!(response.status, StatusCode::FOUND, "{}", text(response));
        let url = Url::parse(location(response)).unwrap();
        assert!(
            url.as_str()
                .starts_with(&format!("{}/authorize?", self.server.url)),
            "{url}"
        );
        let asked: BTreeMap<String, String> = url.query_pairs().into_owned().collect();
        let mut answers = self.answers();
        answers.challenge.clone_from(&asked["code_challenge"]);
        answers.redirect_uri.clone_from(&asked["redirect_uri"]);
        answers.claims = merge(&json!({"nonce": asked["nonce"]}), claims);
        drop(answers);
        asked
    }
}

fn callback(asked: &BTreeMap<String, String>) -> String {
    format!("/auth/callback?code=code-1&state={}", asked["state"])
}

fn member() -> Value {
    json!({"sub": "user-1", "groups": ["media", "coldarr"]})
}

#[test]
fn a_provider_signs_its_users_in() {
    let issuer = Issuer::new();
    let site = issuer.site();
    let page = site.page("/login?return_to=/settings/tiers");
    assert_has(
        &page,
        &[
            "Sign in with your identity provider.",
            r#"href="/auth/login?return_to=%2Fsettings%2Ftiers""#,
        ],
    );
    assert_lacks(&page, &["password", "data-auto-login"]);
    // The password form is no way around it.
    assert_eq!(
        location(&site.post("/login", &[("password", "")])),
        "/login"
    );

    let response = site.get("/auth/login?return_to=/settings/tiers");
    let cookie = cookie_set(&response, "coldarr_oidc").unwrap();
    assert!(
        cookie.ends_with("; Path=/; Max-Age=600; HttpOnly; SameSite=Lax"),
        "{cookie}"
    );
    let asked = issuer.expect(&response, &member());
    assert_eq!(asked["client_id"], "coldarr");
    assert_eq!(asked["response_type"], "code");
    assert_eq!(asked["code_challenge_method"], "S256");
    assert_eq!(asked["redirect_uri"], "http://coldarr.test/auth/callback");
    assert_eq!(asked["scope"], "openid profile email groups");

    // The provider may send the browser back to another of Coldarr's addresses.
    let back = Request {
        host: "10.0.0.5".into(),
        target: callback(&asked),
        ..Request::default()
    };
    let response = site.send(back);
    assert_eq!(
        (response.status, location(&response)),
        (StatusCode::FOUND, "/settings/tiers")
    );
    site.page("/settings/tiers");
    // Each sign-in finishes once.
    assert_eq!(site.get(&callback(&asked)).status, StatusCode::BAD_REQUEST);
}

#[test]
fn what_cant_be_trusted_is_refused() {
    let with = |claims: Value| merge(&member(), &claims);
    let now = Time::now().timestamp().as_second();
    let unauthorized = StatusCode::UNAUTHORIZED;
    for (claims, status, reason) in [
        (
            with(json!({"aud": "someone-else"})),
            unauthorized,
            "not this client",
        ),
        (with(json!({"aud": 5})), unauthorized, "not this client"),
        (
            with(json!({"azp": "someone-else"})),
            unauthorized,
            "issued to another client (azp)",
        ),
        (
            with(json!({"azp": null})),
            unauthorized,
            "issued to another client (azp)",
        ),
        (
            with(json!({"aud": ["coldarr", "api"]})),
            unauthorized,
            "several audiences but no authorized party",
        ),
        (
            with(json!({"iss": "https://elsewhere.example"})),
            unauthorized,
            "issued by",
        ),
        (with(json!({"exp": now - 60})), unauthorized, "expired"),
        (with(json!({"exp": null})), unauthorized, "expired"),
        (
            with(json!({"nbf": now + 600})),
            unauthorized,
            "isn't valid yet",
        ),
        (
            with(json!({"nonce": "stale"})),
            unauthorized,
            "nonce did not match",
        ),
        (
            with(json!({"groups": ["family"]})),
            StatusCode::FORBIDDEN,
            r#"required group "coldarr""#,
        ),
        (
            json!({"groups": ["coldarr"]}),
            StatusCode::BAD_GATEWAY,
            "did not include a subject",
        ),
    ] {
        let issuer = Issuer::new();
        let site = issuer.site();
        let asked = issuer.begin(&site, "/auth/login", &claims);
        let response = site.get(&callback(&asked));
        assert_eq!(response.status, status, "{claims}: {}", text(&response));
        assert_has(&text(&response), &[reason]);
        assert!(site.server.auth.state.lock().unwrap().sessions.is_empty());
    }
}

#[test]
fn answers_only_count_for_a_sign_in_this_browser_started() {
    let issuer = Issuer::new();
    let site = issuer.site();
    let asked = issuer.begin(&site, "/auth/login", &member());
    let state = &asked["state"];
    let missing = "missing or expired";

    // A link can't put its own words on the page.
    let forged = text(&site.get("/auth/callback?error=evil.example"));
    assert_has(&forged, &[missing]);
    assert_lacks(&forged, &["evil.example"]);
    assert_has(
        &text(&site.get("/auth/callback?code=code-1&state=forged")),
        &[missing],
    );

    // Nor can someone else finish the sign-in, or cancel it.
    let cookies = site.cookies.take();
    for cookie in [None, Some(b64([0; 32])), Some("x".into())] {
        site.cookies
            .borrow_mut()
            .extend(cookie.map(|c| ("coldarr_oidc".into(), c)));
        assert_has(&text(&site.get(&callback(&asked))), &[missing]);
        site.cookies.borrow_mut().clear();
    }
    *site.cookies.borrow_mut() = cookies;
    assert_eq!(location(&site.get(&callback(&asked))), "/");

    let asked = issuer.begin(&site, "/auth/login", &member());
    let response = site.get(&format!(
        "/auth/callback?error=access_denied&state={}",
        asked["state"]
    ));
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert_has(&text(&response), &["refused the sign-in: access_denied"]);
    let asked = issuer.begin(&site, "/auth/login", &member());
    let response = site.get(&format!("/auth/callback?state={}", asked["state"]));
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_has(&text(&response), &["did not include an authorization code"]);
    let asked = issuer.begin(&site, "/auth/login", &member());
    for login in site.server.auth.state.lock().unwrap().logins.values_mut() {
        login.expires = Instant::now() - Duration::from_secs(1);
    }
    assert_has(&text(&site.get(&callback(&asked))), &[missing]);
    assert_ne!(state, &asked["state"]);
}

#[test]
fn tabs_can_sign_in_together() {
    let issuer = Issuer::new();
    let site = issuer.site();
    let first = issuer.begin(&site, "/auth/login", &member());
    let browser = site.cookies.borrow()["coldarr_oidc"].clone();
    let second = site.get("/auth/login?return_to=/plan");
    assert_eq!(site.cookies.borrow()["coldarr_oidc"], browser);
    let second = issuer.expect(&second, &member());
    assert_eq!(location(&site.get(&callback(&second))), "/plan");

    let first_nonce = json!({"nonce": first["nonce"]});
    let mut answers = issuer.answers();
    answers.challenge.clone_from(&first["code_challenge"]);
    answers.claims = merge(&member(), &first_nonce);
    drop(answers);
    assert_eq!(location(&site.get(&callback(&first))), "/");
}

#[test]
fn sign_ins_in_flight_are_bounded() {
    let issuer = Issuer::new();
    let site = issuer.site();
    let auth = &site.server.auth;
    let soon = Instant::now() + Duration::from_mins(1);
    for n in 0..10_000 {
        let mut state = auth.state.lock().unwrap();
        let login = crate::webui::auth::Login {
            verifier: String::new(),
            nonce: String::new(),
            return_to: String::new(),
            redirect_uri: String::new(),
            browser: String::new(),
            expires: soon + Duration::from_millis(n),
        };
        state.logins.insert(n.to_string(), login);
    }
    let asked = issuer.begin(&site, "/auth/login", &member());
    let state = auth.state.lock().unwrap();
    assert_eq!(state.logins.len(), 10_000);
    assert!(!state.logins.contains_key("0") && state.logins.contains_key("1"));
    assert!(state.logins.contains_key(&asked["state"]));
}

#[test]
fn userinfo_only_fills_in_what_the_token_leaves_out() {
    let user = json!({"sub": "user-1"});
    let no_groups = json!({"sub": "user-1", "groups": []});
    let (ok, forbidden) = (StatusCode::FOUND, StatusCode::FORBIDDEN);
    let signed =
        |claims: &Value| Reply::ok(token(&json!({"alg": "RS256", "kid": "rsa"}), claims, rs256));
    let forged =
        |claims: &Value| Reply::ok(token(&json!({"alg": "RS256", "kid": "rsa"}), claims, es256));
    let info = json!({"sub": "user-1", "groups": "media, coldarr"});
    for (claims, userinfo, status) in [
        (&user, Reply::json(&info), ok),
        (&user, signed(&info), ok),
        (&user, forged(&info), forbidden),
        (
            &user,
            Reply::json(&json!({"sub": "user-2", "groups": ["coldarr"]})),
            forbidden,
        ),
        (
            &user,
            Reply::json(&json!({"groups": ["coldarr"]})),
            forbidden,
        ),
        (&user, Reply::status(500, info.to_string()), forbidden),
        (&no_groups, Reply::json(&info), forbidden),
        (
            &member(),
            Reply::json(&json!({"sub": "user-1", "groups": []})),
            ok,
        ),
    ] {
        let issuer = Issuer::new();
        issuer.answers().userinfo = userinfo.clone();
        let site = issuer.site();
        let asked = issuer.begin(&site, "/auth/login", claims);
        let response = site.get(&callback(&asked));
        assert_eq!(
            response.status,
            status,
            "{claims}, {userinfo:?}: {}",
            text(&response)
        );
    }

    // With nowhere to ask, the token is all there is.
    let issuer = Issuer::new();
    issuer.answers().discovery = json!({"userinfo_endpoint": ""});
    let site = issuer.site();
    let asked = issuer.begin(&site, "/auth/login", &user);
    assert_eq!(site.get(&callback(&asked)).status, forbidden);
}

#[test]
fn tokens_need_one_of_the_providers_signatures() {
    let bad_gateway = StatusCode::BAD_GATEWAY;
    let unauthorized = StatusCode::UNAUTHORIZED;
    let tokens = |id_token: &str| Some(Reply::json(&json!({"id_token": id_token})));
    let claims = json!({"iss": "x"});
    let rsa = json!({"alg": "RS256", "kid": "rsa"});
    for (tokens, status, reason) in [
        (
            Some(Reply::status(503, "down for maintenance")),
            bad_gateway,
            "exchanging OIDC code: the provider answered 503: down for maintenance",
        ),
        (
            Some(Reply::ok("<html>")),
            bad_gateway,
            "reading the provider's tokens",
        ),
        (tokens(""), bad_gateway, "did not return an id_token"),
        (tokens("a.b"), unauthorized, "isn't a signed token"),
        (tokens("a.b.c.d"), unauthorized, "isn't a signed token"),
        (tokens("!.b.c"), unauthorized, "reading its header"),
        (
            tokens(&token(&rsa, &claims, |_| "!".into())),
            unauthorized,
            "reading its signature",
        ),
        (
            tokens(&token(&json!({"alg": "none"}), &claims, |_| String::new())),
            unauthorized,
            r#"signed with "none""#,
        ),
        // Offered by the provider, but anyone who knows the secret can sign with it.
        (
            tokens(&token(&json!({"alg": "HS256"}), &claims, rs256)),
            unauthorized,
            r#"signed with "HS256""#,
        ),
        (
            tokens(&token(&json!({"alg": "PS256"}), &claims, rs256)),
            unauthorized,
            r#"signed with "PS256""#,
        ),
        (
            tokens(&token(&rsa, &claims, es256)),
            unauthorized,
            "none of the provider's keys",
        ),
        (
            tokens(&token(
                &json!({"alg": "RS256", "kid": "ec"}),
                &claims,
                rs256,
            )),
            unauthorized,
            "none of the provider's keys",
        ),
        (
            tokens(&token(
                &json!({"alg": "RS256", "kid": "other"}),
                &claims,
                rs256,
            )),
            unauthorized,
            "none of the provider's keys",
        ),
        (
            tokens(&token(&rsa, &json!([]), rs256)),
            unauthorized,
            "reading its claims",
        ),
        (
            tokens(&token(&rsa, &claims, rs256)),
            unauthorized,
            r#"issued by "x""#,
        ),
    ] {
        let issuer = Issuer::new();
        let site = issuer.site();
        let asked = issuer.begin(&site, "/auth/login", &member());
        issuer.answers().tokens = tokens;
        let response = site.get(&callback(&asked));
        assert_eq!(response.status, status, "{reason}: {}", text(&response));
        assert_has(&text(&response), &[reason]);
    }

    // A provider that's only partly there.
    for (endpoint, status, reason) in [
        ("token_endpoint", bad_gateway, "exchanging OIDC code"),
        ("jwks_uri", unauthorized, "fetching the provider's keys"),
    ] {
        let issuer = Issuer::new();
        issuer.answers().discovery = json!({endpoint: testserver::Server::unreachable()});
        let site = issuer.site();
        let asked = issuer.begin(&site, "/auth/login", &member());
        let response = site.get(&callback(&asked));
        assert_eq!(response.status, status, "{reason}: {}", text(&response));
        assert_has(&text(&response), &[reason]);
    }

    // A provider that names no algorithm, nor anywhere to ask for more about a user.
    let issuer = Issuer::new();
    issuer.answers().discovery =
        json!({"id_token_signing_alg_values_supported": [], "userinfo_endpoint": ""});
    let site = issuer.site();
    let asked = issuer.begin(&site, "/auth/login", &member());
    assert_eq!(location(&site.get(&callback(&asked))), "/");

    // Elliptic curve keys work as well, found without being named.
    let issuer = Issuer::new();
    issuer.answers().sign = (json!({"alg": "ES256"}), es256);
    let site = issuer.site();
    let several = json!({"aud": ["coldarr", "api"], "azp": "coldarr"});
    let asked = issuer.begin(&site, "/auth/login", &merge(&member(), &several));
    let response = site.get(&callback(&asked));
    assert_eq!(response.status, StatusCode::FOUND, "{}", text(&response));
}

#[test]
fn the_client_secret_is_sent_as_configured() {
    for (method, accepts, want) in [
        ("client_secret_post", None, vec!["post"]),
        ("client_secret_basic", None, vec!["basic"]),
        ("auto", None, vec!["basic"]),
        ("auto", Some("post"), vec!["basic", "post"]),
    ] {
        let issuer = Issuer::new();
        issuer.answers().accepts = accepts;
        let site = issuer.site_with(|oidc| oidc.token_auth_method = method.into());
        let asked = issuer.begin(&site, "/auth/login", &member());
        assert_eq!(site.get(&callback(&asked)).status, StatusCode::FOUND);
        assert_eq!(issuer.answers().client_auth, want, "{method}");
    }
}

#[test]
fn a_public_https_address_makes_cookies_secure() {
    let issuer = Issuer::new();
    let public = "https://coldarr.example.com/auth/callback";
    let site = issuer.site_with(|oidc| oidc.redirect_url = public.into());
    let response = site.get("/auth/login");
    assert!(
        cookie_set(&response, "coldarr_oidc")
            .unwrap()
            .ends_with("; Secure")
    );
    let asked = issuer.expect(&response, &member());
    assert_eq!(asked["redirect_uri"], public);
    let response = site.get(&callback(&asked));
    assert!(
        cookie_set(&response, "coldarr_session")
            .unwrap()
            .ends_with("; Secure")
    );

    // Over HTTPS, the address comes from the request, and the cookies are this host's own.
    let site = issuer.site();
    let https = |target: String| Request {
        https: true,
        target,
        ..Request::default()
    };
    let asked = issuer.expect(&site.send(https("/auth/login".into())), &member());
    assert_eq!(asked["redirect_uri"], "https://coldarr.test/auth/callback");
    assert_eq!(site.get(&callback(&asked)).status, StatusCode::BAD_REQUEST);
    let response = site.send(https(callback(&asked)));
    assert!(cookie_set(&response, "__Host-coldarr_session").is_some());
}

#[test]
fn auto_login_starts_from_the_login_page() {
    let issuer = Issuer::new();
    let site = issuer.site_with(|oidc| oidc.auto_login = true);
    let auto = [
        r#"data-auto-login="true""#,
        "/static/oidc-autologin.js",
        "Redirecting",
    ];
    for target in ["/login", "/login?return_to=/plan"] {
        assert_has(&site.page(target), &auto);
    }
    // Straight after signing out it would only sign the user back in.
    assert_lacks(&site.page("/login?signed_out=1"), &auto);
}

/// The proxy vouches for each request, so there's no session to keep or to end.
#[test]
fn a_user_the_proxy_signed_in_needs_no_session() {
    let named = |target: &str| Request {
        target: target.into(),
        user: Some("<alice>".into()),
        ..Request::default()
    };
    env::testing::set("COLDARR_PASSWORD", "pw");
    let site = Setup::new().start().unwrap();
    let page = text(&site.send(named("/settings/auth")));
    assert_has(
        &page,
        &["signed you in as <strong>&#60;alice&#62;</strong>"],
    );
    assert_lacks(&page, &["/auth/logout"]);
    let login = site.send(named("/login?return_to=/plan"));
    assert_eq!(location(&login), "/plan");
    assert!(site.cookies.borrow().is_empty());

    // Another site's form is refused all the same, and so is anyone the proxy didn't name.
    let mut forged = named("/settings/auth");
    forged.method = Method::POST;
    let from = HeaderValue::from_static("cross-site");
    forged.headers.insert("sec-fetch-site", from);
    assert_eq!(site.send(forged).status, StatusCode::FORBIDDEN);
    assert!(location(&site.get("/settings/auth")).starts_with("/login"));
    assert_has(&site.page("/login"), &[r#"type="password""#]);

    // OIDC still waiting to be set up is no reason to keep them out.
    let site = Issuer::new().site();
    site.server.connections.delete(SECRET_APP).unwrap();
    let status = |request| site.send(request).status;
    assert_eq!(status(named("/settings/auth")), StatusCode::OK);
    assert_eq!(
        site.get("/settings/auth").status,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[test]
fn a_provider_that_isnt_set_up_right_lets_nobody_in() {
    let issuer = Issuer::new();
    let site = issuer.site_with(|oidc| oidc.auto_login = true);
    site.server.connections.delete(SECRET_APP).unwrap();
    for target in ["/settings", "/auth/login", "/auth/callback?code=c&state=s"] {
        let response = site.get(target);
        assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_has(&text(&response), &["not ready: client secret is required"]);
    }
    let page = site.page("/login");
    assert_has(&page, &["client secret is required"]);
    assert_lacks(&page, &["oidc-login"]);

    // One that can't be reached, or isn't who it should be.
    let site = issuer.site();
    let asked = issuer.begin(&site, "/auth/login", &member());
    for discovery in [
        json!({"issuer": "https://elsewhere.example"}),
        json!({"issuer": 5}),
    ] {
        issuer.answers().discovery = discovery;
        for target in ["/auth/login", &callback(&asked)] {
            let response = site.get(target);
            let missing = text(&response).contains("missing or expired");
            assert!(missing || response.status == StatusCode::BAD_GATEWAY);
            assert!(missing || text(&response).contains("discovering OIDC provider"));
        }
    }
    let site = issuer.site_with(|oidc| oidc.issuer_url = format!("{}/other", issuer.server.url));
    assert_has(&text(&site.get("/auth/login")), &["answered 404"]);
    let unreachable = testserver::Server::unreachable();
    let site = issuer.site_with(|oidc| oidc.issuer_url.clone_from(&unreachable));
    let response = text(&site.get("/auth/login"));
    assert_has(
        &response,
        &[&format!("requesting {unreachable}/.well-known")],
    );
    issuer.answers().discovery = json!({"authorization_endpoint": "/authorize"});
    assert_has(
        &text(&issuer.site().get("/auth/login")),
        &["authorization endpoint"],
    );
}

#[test]
fn startup_warns_when_callbacks_follow_the_host_header() {
    let issuer = Issuer::new();
    issuer.site();
    assert!(capture::contains(
        "build their callback address from each request's Host header"
    ));
}

#[test]
fn oidc_addresses_go_home_when_its_off() {
    env::testing::set("COLDARR_PASSWORD", "pw");
    let site = Setup::new().start().unwrap();
    assert_eq!(location(&site.get("/auth/login")), "/");
    assert_eq!(location(&site.get("/auth/callback?code=c&state=s")), "/");
}

#[test]
fn the_environment_overrides_oidc_settings() {
    let mut setup = Setup::new();
    setup
        .connections
        .set(SECRET_APP, stored_secret("stored-client", "stored-secret"))
        .unwrap();
    let oidc = &mut setup.config.auth.oidc;
    oidc.enabled = true;
    oidc.auto_login = true;
    oidc.issuer_url = "https://stored.example".into();
    oidc.token_auth_method = "client_secret_post".into();
    let load = || Settings::load(&setup.config, &setup.connections);

    let settings = load();
    assert!(!settings.env_locked);
    assert_eq!(settings.oidc.client_id, "stored-client");
    assert_eq!(settings.client_secret, "stored-secret");
    assert_eq!(settings.oidc.token_auth_method, "client_secret_post");

    for (name, value) in [
        ("ISSUER_URL", " https://env.example "),
        ("CLIENT_ID", "env-client"),
        ("CLIENT_SECRET", "env-secret"),
        ("REQUIRED_GROUP", ""),
        ("AUTO_LOGIN", "false"),
        ("ENABLED", "sometimes"),
        // Set, but to nothing it knows: it still counts, as a no.
        ("CLIENT_SECRET_POST", "sometimes"),
    ] {
        env::testing::set(&format!("COLDARR_OIDC_{name}"), value);
    }
    let settings = load();
    assert!(settings.env_locked && settings.oidc.enabled && !settings.oidc.auto_login);
    assert_eq!(settings.oidc.issuer_url, "https://env.example");
    assert_eq!(settings.oidc.client_id, "env-client");
    assert_eq!(settings.client_secret, "env-secret");
    assert_eq!(settings.oidc.required_group, "coldarr");
    assert_eq!(settings.oidc.token_auth_method, "client_secret_basic");
    env::testing::set("COLDARR_OIDC_CLIENT_SECRET_POST", "true");
    assert_eq!(load().oidc.token_auth_method, "client_secret_post");
}

#[test]
fn incomplete_oidc_settings_are_refused() {
    let valid = || {
        let mut settings = Settings {
            client_secret: "secret".into(),
            ..Settings::default()
        };
        settings.oidc.issuer_url = "https://auth.example.com".into();
        settings.oidc.client_id = "coldarr".into();
        settings.oidc.groups_claim = "groups".into();
        settings
    };
    valid().validate().unwrap();
    type Break = fn(&mut Settings);
    let cases: [(Break, &str); 7] = [
        (|s| s.oidc.issuer_url = " ".into(), "issuer URL is required"),
        (|s| s.oidc.client_id.clear(), "client ID is required"),
        (|s| s.client_secret.clear(), "client secret is required"),
        (|s| s.oidc.groups_claim.clear(), "groups claim is required"),
        (
            |s| s.oidc.token_auth_method = "private_key_jwt".into(),
            "token auth method must be",
        ),
        (
            |s| s.oidc.issuer_url = "auth.example.com".into(),
            "issuer URL is invalid",
        ),
        (
            |s| s.oidc.redirect_url = "coldarr/callback".into(),
            "redirect URL is invalid",
        ),
    ];
    for (change, want) in cases {
        let mut settings = valid();
        change(&mut settings);
        let err = format!("{:#}", settings.validate().unwrap_err());
        assert!(err.contains(want), "{err}");
    }
}
