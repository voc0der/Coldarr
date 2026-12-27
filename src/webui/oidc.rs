//! Signing in with an OpenID Connect provider: finding it, sending the browser to it, and
//! checking what it sends back.

use std::fmt;
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use aws_lc_rs::digest;
use aws_lc_rs::signature::{
    self, RsaPublicKeyComponents, UnparsedPublicKey, VerificationAlgorithm,
};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hyper::StatusCode;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use subtle::ConstantTimeEq as _;
use url::{Url, form_urlencoded};

use crate::config::{Config, OidcAuthConfig};
use crate::env;
use crate::http::{self, Client};
use crate::json;
use crate::logf;
use crate::secrets::{self, Connection};
use crate::time::Time;

/// What the client secret is stored under, next to the apps' credentials.
pub const SECRET_APP: &str = "oidc";

/// How long the provider gets to answer one request.
const TIMEOUT: Duration = Duration::from_secs(30);

pub const AUTH_AUTO: &str = "auto";
pub const AUTH_POST: &str = "client_secret_post";
pub const AUTH_BASIC: &str = "client_secret_basic";

/// The OIDC settings in effect: what the Auth page saved, with COLDARR_OIDC_* variables on
/// top.
#[derive(Clone, Default)]
pub struct Settings {
    pub oidc: OidcAuthConfig,
    pub client_secret: String,
    /// Whether any of it came from the environment, which the Auth page can't change.
    pub env_locked: bool,
}

impl Settings {
    pub fn load(config: &Config, connections: &secrets::Store) -> Settings {
        let stored = connections.get(SECRET_APP).unwrap_or_default();
        let mut oidc = config.auth.oidc.clone();
        let mut client_secret = stored.api_key;
        fill(&mut oidc.client_id, &stored.url);

        let mut env_locked = false;
        let mut var = |name: &str| {
            let value = env::lookup(&format!("COLDARR_OIDC_{name}"))?;
            env_locked = true;
            Some(value.trim().to_string())
        };
        for (name, setting) in [
            ("ISSUER_URL", &mut oidc.issuer_url),
            ("CLIENT_ID", &mut oidc.client_id),
            ("CLIENT_SECRET", &mut client_secret),
            ("REDIRECT_URL", &mut oidc.redirect_url),
            ("REQUIRED_GROUP", &mut oidc.required_group),
            ("GROUPS_CLAIM", &mut oidc.groups_claim),
            ("TOKEN_AUTH_METHOD", &mut oidc.token_auth_method),
        ] {
            if let Some(value) = var(name) {
                *setting = value;
            }
        }
        for (name, setting) in [
            ("ENABLED", &mut oidc.enabled),
            ("AUTO_LOGIN", &mut oidc.auto_login),
        ] {
            if let Some(value) = var(name).and_then(|value| env::parse_bool(&value)) {
                *setting = value;
            }
        }
        if let Some(post) = var("CLIENT_SECRET_POST") {
            let post = env::parse_bool(&post) == Some(true);
            oidc.token_auth_method = if post { AUTH_POST } else { AUTH_BASIC }.to_string();
        }

        fill(&mut oidc.required_group, "coldarr");
        fill(&mut oidc.groups_claim, "groups");
        fill(&mut oidc.token_auth_method, AUTH_AUTO);
        Settings {
            oidc,
            client_secret,
            env_locked,
        }
    }

    /// Whether there's enough here to sign in with.
    pub fn validate(&self) -> anyhow::Result<()> {
        let OidcAuthConfig {
            issuer_url,
            client_id,
            redirect_url,
            groups_claim,
            ..
        } = &self.oidc;
        ensure!(!issuer_url.trim().is_empty(), "issuer URL is required");
        ensure!(!client_id.trim().is_empty(), "client ID is required");
        ensure!(
            !self.client_secret.trim().is_empty(),
            "client secret is required"
        );
        ensure!(!groups_claim.trim().is_empty(), "groups claim is required");
        ensure!(
            matches!(
                self.oidc.token_auth_method.trim(),
                "" | AUTH_AUTO | AUTH_POST | AUTH_BASIC
            ),
            "token auth method must be {AUTH_AUTO:?}, {AUTH_POST:?}, or {AUTH_BASIC:?}"
        );
        Url::parse(issuer_url).context("issuer URL is invalid")?;
        if !redirect_url.is_empty() {
            Url::parse(redirect_url).context("redirect URL is invalid")?;
        }
        Ok(())
    }
}

/// The client ID and secret as the encrypted store keeps them.
pub fn stored_secret(client_id: &str, client_secret: &str) -> Connection {
    Connection {
        url: client_id.to_string(),
        api_key: client_secret.to_string(),
        enabled: true,
        ..Connection::default()
    }
}

fn fill(setting: &mut String, default: &str) {
    if setting.is_empty() {
        *setting = default.to_string();
    }
}

/// A sign-in that didn't work out, and the status that says whose doing it was.
#[derive(Debug)]
pub struct Refusal {
    pub status: StatusCode,
    pub reason: String,
}

impl Refusal {
    fn new(status: StatusCode, reason: impl fmt::Display) -> Refusal {
        Refusal {
            status,
            reason: reason.to_string(),
        }
    }
}

/// What ties the provider's answer to the sign-in that asked for it.
pub struct Exchange<'a> {
    pub code: &'a str,
    /// Proves to the provider that whoever presents the code also asked for it.
    pub verifier: &'a str,
    pub redirect_uri: &'a str,
    pub nonce: &'a str,
}

/// What a provider says about itself.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    userinfo_endpoint: String,
    id_token_signing_alg_values_supported: Vec<String>,
}

/// The configured provider, ready to sign someone in.
pub struct Provider<'a> {
    settings: &'a Settings,
    client: Client,
    found: Discovery,
}

impl<'a> Provider<'a> {
    pub fn discover(settings: &'a Settings) -> anyhow::Result<Provider<'a>> {
        let client = Client::strict(TIMEOUT);
        let found =
            discover(&client, &settings.oidc.issuer_url).context("discovering OIDC provider")?;
        Ok(Provider {
            settings,
            client,
            found,
        })
    }

    /// Where to send the browser to sign in.
    pub fn sign_in_url(&self, state: &str, exchange: &Exchange<'_>) -> anyhow::Result<String> {
        let endpoint = &self.found.authorization_endpoint;
        let mut url = Url::parse(endpoint)
            .with_context(|| format!("the OIDC provider's authorization endpoint {endpoint:?}"))?;
        let challenge = digest::digest(&digest::SHA256, exchange.verifier.as_bytes());
        url.query_pairs_mut().extend_pairs([
            ("client_id", self.settings.oidc.client_id.as_str()),
            ("code_challenge", &URL_SAFE_NO_PAD.encode(challenge)),
            ("code_challenge_method", "S256"),
            ("nonce", exchange.nonce),
            ("redirect_uri", exchange.redirect_uri),
            ("response_type", "code"),
            ("scope", "openid profile email groups"),
            ("state", state),
        ]);
        Ok(url.into())
    }

    /// Turns the code the provider sent the browser back with into the user it stands for,
    /// and checks they may use Coldarr.
    pub fn finish(&self, exchange: &Exchange<'_>) -> Result<(), Refusal> {
        let gateway = |err| Refusal::new(StatusCode::BAD_GATEWAY, format_args!("{err:#}"));
        let tokens = self
            .redeem(exchange)
            .context("exchanging OIDC code")
            .map_err(gateway)?;
        if tokens.id_token.is_empty() {
            let reason = "OIDC provider did not return an id_token";
            return Err(Refusal::new(StatusCode::BAD_GATEWAY, reason));
        }

        let unauthorized = |reason: String| Refusal::new(StatusCode::UNAUTHORIZED, reason);
        let claims = self.verify(&tokens.id_token, Time::now());
        let mut claims =
            claims.map_err(|err| unauthorized(format!("verifying OIDC token: {err:#}")))?;
        let nonce = claims
            .get("nonce")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !bool::from(nonce.as_bytes().ct_eq(exchange.nonce.as_bytes())) {
            return Err(unauthorized(
                "OIDC token nonce did not match login state".into(),
            ));
        }
        if text(&claims, "sub").is_empty() {
            let reason = "OIDC token did not include a subject";
            return Err(Refusal::new(StatusCode::BAD_GATEWAY, reason));
        }

        self.add_userinfo(&mut claims, &tokens.access_token);
        let required = self.settings.oidc.required_group.trim();
        let groups = groups(claims.get(&self.settings.oidc.groups_claim));
        if !required.is_empty() && !groups.contains(&required) {
            let reason = format!("OIDC user is not a member of required group {required:?}");
            return Err(Refusal::new(StatusCode::FORBIDDEN, reason));
        }
        Ok(())
    }

    fn redeem(&self, exchange: &Exchange<'_>) -> anyhow::Result<Tokens> {
        match self.settings.oidc.token_auth_method.trim() {
            AUTH_POST => self.request_tokens(exchange, false),
            AUTH_BASIC => self.request_tokens(exchange, true),
            // Providers accept one or the other, and not all say which.
            _ => self
                .request_tokens(exchange, true)
                .or_else(|_| self.request_tokens(exchange, false)),
        }
    }

    /// Redeems the code, with the client's credentials in the Authorization header or in
    /// the form.
    fn request_tokens(&self, exchange: &Exchange<'_>, basic: bool) -> anyhow::Result<Tokens> {
        let id = self.settings.oidc.client_id.as_str();
        let secret = self.settings.client_secret.as_str();
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", exchange.code),
            ("code_verifier", exchange.verifier),
            ("redirect_uri", exchange.redirect_uri),
        ];
        let mut headers = vec![
            ("Content-Type", "application/x-www-form-urlencoded"),
            ("Accept", "application/json"),
        ];
        let encoded = |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
        let credentials = STANDARD.encode(format!("{}:{}", encoded(id), encoded(secret)));
        let credentials = format!("Basic {credentials}");
        if basic {
            headers.push(("Authorization", &credentials));
        } else {
            form.extend([("client_id", id), ("client_secret", secret)]);
        }

        let endpoint = &self.found.token_endpoint;
        let body = http::encode(&form);
        let response = self
            .client
            .send("POST", endpoint, &headers, Some(body.as_bytes()))?;
        if !response.ok() {
            let said = http::truncate(response.text().trim(), 500);
            bail!("the provider answered {}: {said}", response.status);
        }
        json::decode(&response.body).context("reading the provider's tokens")
    }

    /// Checks that a token is this provider's, meant for this client, and current, and
    /// returns what it says.
    fn verify(&self, token: &str, now: Time) -> anyhow::Result<Claims> {
        let claims = self.signed_claims(token)?;

        let issuer = text(&claims, "iss");
        ensure!(issuer == self.found.issuer, "it was issued by {issuer:?}");
        let client_id = self.settings.oidc.client_id.as_str();
        let audiences = match claims.get("aud") {
            Some(Value::Array(all)) => all.iter().filter_map(Value::as_str).collect(),
            Some(Value::String(one)) => vec![one.as_str()],
            _ => Vec::new(),
        };
        ensure!(
            audiences.contains(&client_id),
            "it's meant for {audiences:?}, not this client"
        );
        // A token another client asked for, which merely lists this one among its
        // audiences, mustn't sign its user in here.
        match claims.get("azp") {
            Some(party) => {
                ensure!(
                    party == client_id,
                    "token was issued to another client (azp)"
                );
            }
            None => ensure!(
                audiences.len() == 1,
                "token has several audiences but no authorized party (azp)"
            ),
        }

        let now = now.timestamp().as_second() as f64;
        let at = |name: &str| claims.get(name).and_then(Value::as_f64);
        ensure!(
            at("exp").is_some_and(|expires| now <= expires),
            "it has expired"
        );
        // The provider's clock may be a little ahead.
        const LEEWAY: f64 = 5.0 * 60.0;
        ensure!(
            at("nbf").is_none_or(|from| from <= now + LEEWAY),
            "it isn't valid yet"
        );
        Ok(claims)
    }

    /// Reads a signed token, if one of the provider's keys signed it.
    fn signed_claims(&self, token: &str) -> anyhow::Result<Claims> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Header {
            alg: String,
            kid: String,
        }

        let mut parts = token.split('.');
        let (Some(header), Some(payload), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            bail!("it isn't a signed token");
        };
        let message = &token[..header.len() + 1 + payload.len()];
        let header: Header = decode_part(header).context("reading its header")?;
        let signature = URL_SAFE_NO_PAD
            .decode(signature)
            .context("reading its signature")?;

        // The provider names the algorithms it signs with. RS256 is every provider's
        // default.
        let named = &self.found.id_token_signing_alg_values_supported;
        let mut known = named
            .iter()
            .map(String::as_str)
            .filter(|alg| ALGORITHMS.contains(alg));
        let expected = if known.clone().next().is_none() {
            header.alg == "RS256"
        } else {
            known.any(|alg| alg == header.alg)
        };
        ensure!(
            expected,
            "it's signed with {:?}, which the provider doesn't use",
            header.alg
        );

        let keys = self.keys().context("fetching the provider's keys")?;
        let mut keys = keys
            .iter()
            .filter(|key| header.kid.is_empty() || key.kid == header.kid);
        ensure!(
            keys.any(|key| key.signed(&header.alg, message.as_bytes(), &signature)),
            "none of the provider's keys signed it"
        );
        decode_part(payload).context("reading its claims")
    }

    fn keys(&self) -> anyhow::Result<Vec<Key>> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct KeySet {
            keys: Vec<Value>,
        }
        let set: KeySet = get_json(&self.client, &self.found.jwks_uri, &[])?;
        // Keys of a kind Coldarr doesn't know are no reason to give up on the others.
        Ok(set
            .keys
            .into_iter()
            .filter_map(|key| serde_json::from_value(key).ok())
            .collect())
    }

    /// Fills in claims the ID token leaves out from the provider's userinfo, which may not
    /// be signed: it never overrides the token, and only counts when it's about the user
    /// the token names.
    fn add_userinfo(&self, claims: &mut Claims, access_token: &str) {
        let endpoint = &self.found.userinfo_endpoint;
        if endpoint.is_empty() || access_token.is_empty() {
            return;
        }
        let bearer = format!("Bearer {access_token}");
        let response = self.client.get(endpoint, &[("Authorization", &bearer)]);
        let Some(response) = response.ok().filter(http::Response::ok) else {
            return;
        };
        let info: Claims = match serde_json::from_slice(&response.body) {
            Ok(info) => info,
            Err(_) => match self.signed_claims(response.text().trim()) {
                Ok(info) => info,
                Err(_) => return,
            },
        };
        if text(&info, "sub").is_empty() || text(&info, "sub") != text(claims, "sub") {
            logf!("auth: ignored OIDC userinfo that wasn't about the signed-in user");
            return;
        }
        for (name, value) in info {
            claims.entry(name).or_insert(value);
        }
    }
}

fn discover(client: &Client, issuer: &str) -> anyhow::Result<Discovery> {
    let base = issuer.strip_suffix('/').unwrap_or(issuer);
    let found: Discovery = get_json(
        client,
        &format!("{base}/.well-known/openid-configuration"),
        &[],
    )?;
    // Anything else would let one provider's tokens pass for another's.
    ensure!(
        found.issuer == issuer,
        "the provider at {issuer:?} calls itself {:?}: the issuer URL must match exactly",
        found.issuer
    );
    Ok(found)
}

fn get_json<T: DeserializeOwned + Default>(
    client: &Client,
    url: &str,
    headers: &http::Params<'_>,
) -> anyhow::Result<T> {
    let response = client
        .get(url, headers)
        .with_context(|| format!("requesting {url}"))?;
    if !response.ok() {
        let said = http::truncate(response.text().trim(), 500);
        bail!("{url} answered {}: {said}", response.status);
    }
    json::decode(&response.body).with_context(|| format!("reading {url}"))
}

type Claims = Map<String, Value>;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Tokens {
    access_token: String,
    id_token: String,
}

fn text<'a>(claims: &'a Claims, name: &str) -> &'a str {
    claims.get(name).and_then(Value::as_str).unwrap_or_default()
}

/// The groups a claim lists, as an array or as one string with commas or spaces between.
fn groups(claim: Option<&Value>) -> Vec<&str> {
    let names: Vec<&str> = match claim {
        Some(Value::Array(all)) => all.iter().filter_map(Value::as_str).collect(),
        Some(Value::String(list)) => list.split([',', ' ']).collect(),
        _ => Vec::new(),
    };
    names
        .into_iter()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect()
}

fn decode_part<T: DeserializeOwned>(part: &str) -> anyhow::Result<T> {
    Ok(serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part)?)?)
}

/// The signature algorithms Coldarr can check - all of them public-key ones, so a token
/// can't be signed with something everyone knows.
const ALGORITHMS: [&str; 10] = [
    "RS256", "RS384", "RS512", "PS256", "PS384", "PS512", "ES256", "ES384", "ES512", "EdDSA",
];

/// One of the provider's public keys.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Key {
    kid: String,
    #[serde(rename = "use")]
    usage: String,
    kty: String,
    crv: String,
    n: Base64,
    e: Base64,
    x: Base64,
    y: Base64,
}

#[derive(Default)]
struct Base64(Vec<u8>);

impl<'de> Deserialize<'de> for Base64 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Base64, D::Error> {
        let text = String::deserialize(d)?;
        URL_SAFE_NO_PAD
            .decode(text)
            .map(Base64)
            .map_err(serde::de::Error::custom)
    }
}

impl Key {
    /// Whether this key made `signature`. The algorithm has to suit the key: what a token
    /// says about itself decides nothing.
    fn signed(&self, alg: &str, message: &[u8], signature: &[u8]) -> bool {
        if self.usage == "enc" {
            return false;
        }
        let elliptic = |alg: &'static dyn VerificationAlgorithm, size: usize| {
            let Key {
                x: Base64(x),
                y: Base64(y),
                ..
            } = self;
            let point = [&[4], x.as_slice(), y].concat();
            x.len() == size
                && y.len() == size
                && UnparsedPublicKey::new(alg, point)
                    .verify(message, signature)
                    .is_ok()
        };
        let rsa = |params: &'static signature::RsaParameters| {
            let key = RsaPublicKeyComponents {
                n: &self.n.0,
                e: &self.e.0,
            };
            key.verify(params, message, signature).is_ok()
        };
        match (self.kty.as_str(), self.crv.as_str(), alg) {
            ("RSA", _, "RS256") => rsa(&signature::RSA_PKCS1_2048_8192_SHA256),
            ("RSA", _, "RS384") => rsa(&signature::RSA_PKCS1_2048_8192_SHA384),
            ("RSA", _, "RS512") => rsa(&signature::RSA_PKCS1_2048_8192_SHA512),
            ("RSA", _, "PS256") => rsa(&signature::RSA_PSS_2048_8192_SHA256),
            ("RSA", _, "PS384") => rsa(&signature::RSA_PSS_2048_8192_SHA384),
            ("RSA", _, "PS512") => rsa(&signature::RSA_PSS_2048_8192_SHA512),
            ("EC", "P-256", "ES256") => elliptic(&signature::ECDSA_P256_SHA256_FIXED, 32),
            ("EC", "P-384", "ES384") => elliptic(&signature::ECDSA_P384_SHA384_FIXED, 48),
            ("EC", "P-521", "ES512") => elliptic(&signature::ECDSA_P521_SHA512_FIXED, 66),
            ("OKP", "Ed25519", "EdDSA") => {
                let key = UnparsedPublicKey::new(&signature::ED25519, &self.x.0);
                key.verify(message, signature).is_ok()
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::rsa::{KeySize, PublicKeyComponents};
    use aws_lc_rs::signature::{
        EcdsaKeyPair, Ed25519KeyPair, KeyPair as _, RsaEncoding, RsaKeyPair,
    };
    use serde_json::json;

    use super::*;

    const MESSAGE: &[u8] = b"header.claims";

    fn b64(bytes: &[u8]) -> String {
        URL_SAFE_NO_PAD.encode(bytes)
    }

    /// A key takes its own signature under `alg`, and no other.
    #[track_caller]
    fn check(mut key: Value, alg: &str, signature: &[u8]) {
        let read = |key: &Value| Key::deserialize(key).unwrap();
        let known = read(&key);
        assert!(known.signed(alg, MESSAGE, signature), "{alg}");
        assert!(!known.signed(alg, b"header.other", signature), "{alg}");
        for other in ALGORITHMS.iter().filter(|other| **other != alg) {
            assert!(!known.signed(other, MESSAGE, signature), "{alg} as {other}");
        }
        key["use"] = "enc".into();
        assert!(!read(&key).signed(alg, MESSAGE, signature), "{alg}");
    }

    #[test]
    fn every_algorithm_checks_its_signatures() {
        let rng = SystemRandom::new();
        let rsa = RsaKeyPair::generate(KeySize::Rsa2048).unwrap();
        let public: PublicKeyComponents<Vec<u8>> = rsa.public_key().into();
        let key = json!({"kty": "RSA", "n": b64(&public.n), "e": b64(&public.e)});
        let encodings: [(&str, &dyn RsaEncoding); 6] = [
            ("RS256", &signature::RSA_PKCS1_SHA256),
            ("RS384", &signature::RSA_PKCS1_SHA384),
            ("RS512", &signature::RSA_PKCS1_SHA512),
            ("PS256", &signature::RSA_PSS_SHA256),
            ("PS384", &signature::RSA_PSS_SHA384),
            ("PS512", &signature::RSA_PSS_SHA512),
        ];
        for (alg, encoding) in encodings {
            let mut signature = vec![0; rsa.public_modulus_len()];
            rsa.sign(encoding, &rng, MESSAGE, &mut signature).unwrap();
            check(key.clone(), alg, &signature);
        }

        for (alg, curve, size, algorithm) in [
            (
                "ES256",
                "P-256",
                32,
                &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            ),
            (
                "ES384",
                "P-384",
                48,
                &signature::ECDSA_P384_SHA384_FIXED_SIGNING,
            ),
            (
                "ES512",
                "P-521",
                66,
                &signature::ECDSA_P521_SHA512_FIXED_SIGNING,
            ),
        ] {
            let pair = EcdsaKeyPair::generate(algorithm).unwrap();
            let (x, y) = pair.public_key().as_ref()[1..].split_at(size);
            let key = json!({"kty": "EC", "crv": curve, "x": b64(x), "y": b64(y)});
            check(key, alg, pair.sign(&rng, MESSAGE).unwrap().as_ref());
        }

        let pair = Ed25519KeyPair::generate().unwrap();
        let x = b64(pair.public_key().as_ref());
        let key = json!({"kty": "OKP", "crv": "Ed25519", "x": x});
        check(key, "EdDSA", pair.sign(MESSAGE).as_ref());
    }
}
