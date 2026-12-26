//! Signing in (#204): offline checks of OAuth access tokens against an
//! OIDC provider's published keys, and the role each user gets.
//!
//! Any provider that issues JWT access tokens (RFC 9068) works. The keys
//! are found through the issuer's `/.well-known/openid-configuration`,
//! fetched at start-up, refreshed every [`REFRESH_INTERVAL`] so a
//! withdrawn key goes, and fetched again when a token names a key the
//! gateway does not have, at most once per [`LOOKUP_INTERVAL`]. A failed
//! fetch keeps the old keys.
//!
//! Nothing in here logs a token or a subject, and no error carries one.
//! Nothing in here touches the gateway's state, so a slow provider never
//! holds up its lock; and a token signed with a known key never waits for
//! a fetch.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, Jwk, PublicKeyUse};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use thiserror::Error;
use trunker_wire::Role;

use crate::lock;

/// How far the provider's clock may differ from the gateway's, in
/// seconds: a token is accepted this long after `exp` and before `nbf`.
pub const LEEWAY_S: u64 = 30;

/// How often the provider's keys are fetched again.
const REFRESH_INTERVAL: Duration = Duration::from_secs(3600);

/// Shortest time between fetches for keys the gateway does not know, so
/// made-up key ids cannot make it flood the provider. A failed refresh is
/// retried after the same time.
const LOOKUP_INTERVAL: Duration = Duration::from_secs(60);

/// Longest one fetch from the provider may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Largest document accepted from the provider, in bytes.
const MAX_DOCUMENT_BYTES: u64 = 256 * 1024;

/// Where an issuer publishes its endpoints (OpenID Connect Discovery 1.0
/// §4), after the issuer without any trailing slash.
const DISCOVERY_PATH: &str = "/.well-known/openid-configuration";

/// The `typ` of a JWT access token (RFC 9068 §4), in any case. A session
/// or ID token has another one.
const ACCESS_TOKEN_TYPES: [&str; 2] = ["at+jwt", "application/at+jwt"];

/// The `typ` of a token made from a template (RFC 7519 §5.1), in any
/// case; see [`AuthConfig::token_template`]. The provider's ID tokens
/// share it, and are refused for their audience, the client's ID.
const TEMPLATE_TOKEN_TYPE: &str = "JWT";

/// The OIDC provider to trust, and who is an admin.
pub struct AuthConfig {
    /// The provider's issuer, exactly as its tokens name it in `iss`.
    pub issuer: String,
    /// The public client the apps sign in as.
    pub client_id: String,
    /// The audience access tokens must carry; apps ask for it as
    /// `resource`.
    pub audience: String,
    /// Subjects (`sub`) with the admin role.
    pub admin_subjects: Vec<String>,
    /// The Clerk JWT template that apps signing in with Clerk's native
    /// SDK get their tokens from. It must set `aud` to `audience`. Without
    /// one only access tokens are accepted.
    pub token_template: Option<String>,
}

/// The OIDC configuration is unusable.
#[derive(Debug, Error)]
pub enum AuthConfigError {
    /// The issuer is not a plain `https` URL.
    #[error("the OIDC issuer must be an https:// URL without a query or fragment, not {0:?}")]
    Issuer(String),
    /// A value is empty.
    #[error("the OIDC {0} is empty")]
    Empty(&'static str),
    /// ID tokens, whose audience is the client ID, would pass for tokens
    /// from the template.
    #[error("with a token template the OIDC audience must differ from the client id")]
    AudienceIsClient,
}

/// Why the provider's keys could not be fetched.
#[derive(Debug, Error)]
pub enum FetchError {
    /// The request failed.
    #[error(transparent)]
    Request(#[from] Box<ureq::Error>),
    /// The answer was not `200 OK`; redirects are not followed.
    #[error("expected HTTP status 200, got {0}")]
    Status(u16),
    /// The document is not the JSON expected.
    #[error("unexpected document: {0}")]
    Document(#[from] serde_json::Error),
    /// The discovery document is another issuer's.
    #[error("the provider calls itself {found:?}, not {expected:?}")]
    WrongIssuer {
        /// The configured issuer.
        expected: String,
        /// The one in the document.
        found: String,
    },
    /// The provider's keys are not served over https.
    #[error("the provider's jwks_uri is not https: {0:?}")]
    InsecureKeys(String),
}

/// Fetches the text at an `https` URL; [`fetch_https`] outside tests.
pub type Fetch = Box<dyn Fn(&str) -> Result<String, FetchError> + Send + Sync>;

/// Why a token was refused, for the log; clients are told less.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum Refusal {
    /// Not a JWT, or not one with the claims an access token has.
    #[error("malformed token")]
    Malformed,
    /// Its `typ` is missing or another kind of token's.
    #[error("not an access token (typ must be at+jwt)")]
    NotAccessToken,
    /// Not signed with RS256 or ES256.
    #[error("unsupported signature algorithm")]
    Algorithm,
    /// Its header has no `kid`.
    #[error("no key id")]
    NoKeyId,
    /// The provider publishes no such key.
    #[error("unknown signing key")]
    UnknownKey,
    /// The provider's keys have never been fetched.
    #[error("the provider's keys are not available")]
    Unavailable,
    /// The signature does not match.
    #[error("wrong signature")]
    Signature,
    /// Past its `exp`.
    #[error("expired")]
    Expired,
    /// Before its `nbf`.
    #[error("not valid yet")]
    NotYetValid,
    /// Another issuer's.
    #[error("wrong issuer")]
    Issuer,
    /// Meant for another service, or for none.
    #[error("wrong or missing audience")]
    Audience,
}

/// The user an accepted token stands for. Not `Debug`, so its subject
/// cannot end up in a log.
pub struct User {
    /// The provider's subject identifier.
    pub subject: String,
    /// What the user may do, as far as the configuration says: admin or
    /// listener. The profile store may hold another role ([`crate::store`]).
    pub role: Role,
    /// When the token stops counting, in seconds since the Unix epoch:
    /// its `exp` plus [`LEEWAY_S`].
    pub expires_at: u64,
}

/// The claims read from a token, besides those checked by the library.
#[derive(Deserialize)]
struct Claims {
    iss: String,
    sub: String,
    exp: u64,
}

/// What is read of the discovery document.
#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    jwks_uri: String,
}

/// A published key set. Keys are parsed one by one, so one of a kind not
/// known here does not spoil the others.
#[derive(Deserialize)]
struct KeySet {
    keys: Vec<serde_json::Value>,
}

/// One of the provider's keys.
struct Key {
    id: String,
    /// The only algorithm it is used with.
    algorithm: Algorithm,
    decoding: DecodingKey,
}

/// Checks access tokens for one provider and audience.
pub struct Verifier {
    config: AuthConfig,
    fetch: Fetch,
    keys: Mutex<Vec<Key>>,
    /// When a key the gateway does not know was last looked for. Held
    /// during any fetch, so there is one at a time and threads after the
    /// same new key share its result.
    last_lookup: Mutex<Option<Instant>>,
}

impl Verifier {
    /// A verifier for `config` that reads the provider's documents with
    /// `fetch`. It has no keys until [`Verifier::refresh`] or the first
    /// token.
    pub fn new(config: AuthConfig, fetch: Fetch) -> Result<Self, AuthConfigError> {
        if !is_https(&config.issuer) || config.issuer.contains(['?', '#']) {
            return Err(AuthConfigError::Issuer(config.issuer));
        }
        if config.client_id.is_empty() {
            return Err(AuthConfigError::Empty("client id"));
        }
        if config.audience.is_empty() {
            return Err(AuthConfigError::Empty("audience"));
        }
        if let Some(template) = &config.token_template {
            if template.is_empty() {
                return Err(AuthConfigError::Empty("token template"));
            }
            if config.audience == config.client_id {
                return Err(AuthConfigError::AudienceIsClient);
            }
        }
        Ok(Self {
            config,
            fetch,
            keys: Mutex::default(),
            last_lookup: Mutex::default(),
        })
    }

    /// The provider's issuer, an `https` URL.
    pub fn issuer(&self) -> &str {
        &self.config.issuer
    }

    /// What clients need to sign in, as the JSON of `GET /auth/config`.
    pub fn client_config(&self) -> String {
        let mut config = serde_json::json!({
            "issuer": self.config.issuer,
            "client_id": self.config.client_id,
            "resource": self.config.audience,
        });
        if let Some(template) = &self.config.token_template {
            config["token_template"] = template.as_str().into();
        }
        config.to_string()
    }

    /// Check an access token. May fetch the provider's keys, so never
    /// call it with the gateway's state locked.
    pub fn verify(&self, token: &str) -> Result<User, Refusal> {
        self.verify_at(token, Instant::now())
    }

    /// [`Verifier::verify`], with `now` for the limit on key lookups.
    fn verify_at(&self, token: &str, now: Instant) -> Result<User, Refusal> {
        let header = decode_header(token).map_err(|_| Refusal::Malformed)?;
        if !header.typ.is_some_and(|typ| self.accepts_type(&typ)) {
            return Err(Refusal::NotAccessToken);
        }
        if !matches!(header.alg, Algorithm::RS256 | Algorithm::ES256) {
            return Err(Refusal::Algorithm);
        }
        let key_id = header.kid.ok_or(Refusal::NoKeyId)?;
        let key = self.key(&key_id, header.alg, now)?;

        let mut validation = Validation::new(header.alg);
        validation.leeway = LEEWAY_S;
        validation.validate_nbf = true;
        validation.set_audience(&[&self.config.audience]);
        validation.set_required_spec_claims(&["exp", "aud", "iss", "sub"]);
        let claims = decode::<Claims>(token, &key, &validation)
            .map_err(|error| refusal(error.kind()))?
            .claims;
        if claims.iss != self.config.issuer {
            return Err(Refusal::Issuer);
        }
        Ok(User {
            role: self.role(&claims.sub),
            subject: claims.sub,
            expires_at: claims.exp.saturating_add(LEEWAY_S),
        })
    }

    /// Whether a token of type `typ` may be one for this gateway.
    fn accepts_type(&self, typ: &str) -> bool {
        let is = |expected: &str| typ.eq_ignore_ascii_case(expected);
        ACCESS_TOKEN_TYPES.into_iter().any(is)
            || (self.config.token_template.is_some() && is(TEMPLATE_TOKEN_TYPE))
    }

    /// The configured role of the user `subject`: admin when named,
    /// otherwise listener.
    fn role(&self, subject: &str) -> Role {
        if self.config.admin_subjects.iter().any(|it| it == subject) {
            Role::Admin
        } else {
            Role::Listener
        }
    }

    /// The key `id` for `algorithm`, fetching the provider's keys if it is
    /// not known and the last such fetch is long enough ago.
    fn key(&self, id: &str, algorithm: Algorithm, now: Instant) -> Result<DecodingKey, Refusal> {
        if let Some(key) = self.known_key(id, algorithm) {
            return Ok(key);
        }
        let mut last_lookup = lock(&self.last_lookup);
        // Another thread may have fetched it while this one waited.
        if let Some(key) = self.known_key(id, algorithm) {
            return Ok(key);
        }
        if last_lookup.is_none_or(|last| now.saturating_duration_since(last) >= LOOKUP_INTERVAL) {
            *last_lookup = Some(now);
            self.fetch_keys();
        }
        self.known_key(id, algorithm).ok_or_else(|| {
            if lock(&self.keys).is_empty() {
                Refusal::Unavailable
            } else {
                Refusal::UnknownKey
            }
        })
    }

    fn known_key(&self, id: &str, algorithm: Algorithm) -> Option<DecodingKey> {
        lock(&self.keys)
            .iter()
            .find(|key| key.id == id && key.algorithm == algorithm)
            .map(|key| key.decoding.clone())
    }

    /// Fetch the provider's keys now. Returns false (logged), keeping the
    /// old ones, if that fails.
    pub fn refresh(&self) -> bool {
        let _one_at_a_time = lock(&self.last_lookup);
        self.fetch_keys()
    }

    /// [`Verifier::refresh`], for a caller that holds `last_lookup`.
    fn fetch_keys(&self) -> bool {
        match self.provider_keys() {
            Ok(keys) => {
                tracing::info!(keys = keys.len(), "fetched the sign-in provider's keys");
                *lock(&self.keys) = keys;
                true
            }
            Err(error) => {
                tracing::warn!(issuer = %self.config.issuer, %error,
                    "cannot fetch the sign-in provider's keys; keeping the old ones");
                false
            }
        }
    }

    /// The keys the provider publishes now, those usable here.
    fn provider_keys(&self) -> Result<Vec<Key>, FetchError> {
        let base = self.config.issuer.trim_end_matches('/');
        let discovery: Discovery = self.document(&format!("{base}{DISCOVERY_PATH}"))?;
        if discovery.issuer != self.config.issuer {
            return Err(FetchError::WrongIssuer {
                expected: self.config.issuer.clone(),
                found: discovery.issuer,
            });
        }
        if !is_https(&discovery.jwks_uri) {
            return Err(FetchError::InsecureKeys(discovery.jwks_uri));
        }
        let set: KeySet = self.document(&discovery.jwks_uri)?;
        Ok(set.keys.into_iter().filter_map(usable_key).collect())
    }

    fn document<T: DeserializeOwned>(&self, url: &str) -> Result<T, FetchError> {
        Ok(serde_json::from_str(&(self.fetch)(url)?)?)
    }
}

/// Fetch the provider's keys now and then every [`REFRESH_INTERVAL`],
/// until `stop` closes.
pub fn keep_keys_fresh(verifier: &Verifier, stop: &Receiver<()>) {
    loop {
        let wait = if verifier.refresh() {
            REFRESH_INTERVAL
        } else {
            LOOKUP_INTERVAL
        };
        if stop.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
            return;
        }
    }
}

/// Fetch a document over https: no redirects, at most [`FETCH_TIMEOUT`]
/// and [`MAX_DOCUMENT_BYTES`].
pub fn fetch_https(url: &str) -> Result<String, FetchError> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .https_only(true)
            .max_redirects(0)
            .timeout_global(Some(FETCH_TIMEOUT))
            .build(),
    );
    let mut response = agent.get(url).call().map_err(Box::new)?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(FetchError::Status(status));
    }
    let text = response
        .body_mut()
        .with_config()
        .limit(MAX_DOCUMENT_BYTES)
        .read_to_string()
        .map_err(Box::new)?;
    Ok(text)
}

fn is_https(url: &str) -> bool {
    url.strip_prefix("https://")
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'))
}

/// A published key as one to check tokens with; `None` for one that is
/// not for RS256 or ES256 signatures, or has no id.
fn usable_key(jwk: serde_json::Value) -> Option<Key> {
    let jwk: Jwk = serde_json::from_value(jwk).ok()?;
    let algorithm = match &jwk.algorithm {
        AlgorithmParameters::RSA(_) => Algorithm::RS256,
        AlgorithmParameters::EllipticCurve(key) if key.curve == EllipticCurve::P256 => {
            Algorithm::ES256
        }
        _ => return None,
    };
    let common = &jwk.common;
    let for_signatures = matches!(common.public_key_use, None | Some(PublicKeyUse::Signature));
    let for_algorithm = common
        .key_algorithm
        .is_none_or(|named| named == algorithm.into());
    if !for_signatures || !for_algorithm {
        return None;
    }
    Some(Key {
        id: common.key_id.clone()?,
        algorithm,
        decoding: DecodingKey::from_jwk(&jwk).ok()?,
    })
}

/// The library's reason for refusing a token, without the token's
/// contents, which some of its errors quote.
fn refusal(kind: &ErrorKind) -> Refusal {
    match kind {
        ErrorKind::InvalidSignature => Refusal::Signature,
        ErrorKind::ExpiredSignature => Refusal::Expired,
        ErrorKind::ImmatureSignature => Refusal::NotYetValid,
        ErrorKind::InvalidAudience => Refusal::Audience,
        ErrorKind::MissingRequiredClaim(claim) if claim == "aud" => Refusal::Audience,
        _ => Refusal::Malformed,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};

    use super::*;
    use crate::tokens::{AUDIENCE, FakeProvider, ISSUER, SigningKey, claims, encode_unsigned};

    fn config() -> AuthConfig {
        AuthConfig {
            issuer: ISSUER.into(),
            client_id: "app".into(),
            audience: AUDIENCE.into(),
            admin_subjects: vec!["admin-1".into()],
            token_template: None,
        }
    }

    fn verifier(provider: &Arc<FakeProvider>) -> Verifier {
        verifier_with(config(), provider)
    }

    fn verifier_with(config: AuthConfig, provider: &Arc<FakeProvider>) -> Verifier {
        let provider = Arc::clone(provider);
        let fetch = move |url: &str| provider.respond(url).ok_or(FetchError::Status(503));
        Verifier::new(config, Box::new(fetch)).unwrap()
    }

    /// The reason a verifier that trusts `key` refuses `token`.
    fn refused(key: &SigningKey, token: &str) -> Refusal {
        let verifier = verifier(&FakeProvider::with(&[key]));
        verifier.verify(token).err().expect("refused")
    }

    /// Valid claims with `name` set to `value`, or left out when null.
    fn claims_with(name: &str, value: Value) -> Value {
        let mut claims = claims("user-1", 60);
        if value.is_null() {
            claims.as_object_mut().unwrap().remove(name);
        } else {
            claims[name] = value;
        }
        claims
    }

    #[test]
    fn rs256_and_es256_access_tokens_are_accepted() {
        for key in [SigningKey::rsa("k"), SigningKey::ec("k")] {
            let verifier = verifier(&FakeProvider::with(&[&key]));
            let user = verifier.verify(&key.token(&claims("user-1", 60))).ok();
            let user = user.expect("accepted");
            assert_eq!(
                (user.subject.as_str(), user.role),
                ("user-1", Role::Listener)
            );
            let admin = verifier.verify(&key.token(&claims("admin-1", 60))).ok();
            assert_eq!(admin.expect("accepted").role, Role::Admin);
            let among_others = claims_with("aud", json!(["other", AUDIENCE]));
            assert!(verifier.verify(&key.token(&among_others)).is_ok());
        }
    }

    #[test]
    fn a_token_counts_until_its_expiry_and_the_leeway() {
        let key = SigningKey::ec("k");
        let verifier = verifier(&FakeProvider::with(&[&key]));
        let claims = claims("user-1", -5);
        let user = verifier.verify(&key.token(&claims)).ok();
        let expected = claims["exp"].as_u64().unwrap() + LEEWAY_S;
        assert_eq!(user.map(|user| user.expires_at), Some(expected));
    }

    #[test]
    fn wrong_or_missing_claims_are_refused() {
        let key = SigningKey::ec("k");
        let past = json!(claims("", -120)["exp"]);
        let future = json!(claims("", 120)["exp"]);
        for (name, value, expected) in [
            ("exp", past, Refusal::Expired),
            ("exp", Value::Null, Refusal::Malformed),
            ("exp", json!("soon"), Refusal::Malformed),
            ("nbf", future, Refusal::NotYetValid),
            ("iss", json!("https://other.example"), Refusal::Issuer),
            ("iss", json!(format!("{ISSUER}/")), Refusal::Issuer),
            ("iss", json!([ISSUER]), Refusal::Malformed),
            ("iss", Value::Null, Refusal::Malformed),
            ("aud", json!("https://other.example"), Refusal::Audience),
            ("aud", json!([]), Refusal::Audience),
            ("aud", Value::Null, Refusal::Audience),
            ("sub", Value::Null, Refusal::Malformed),
        ] {
            let token = key.token(&claims_with(name, value.clone()));
            assert_eq!(refused(&key, &token), expected, "{name} = {value}");
        }
    }

    #[test]
    fn only_access_tokens_are_accepted() {
        let key = SigningKey::ec("k");
        let verifier = verifier(&FakeProvider::with(&[&key]));
        let claims = claims("user-1", 60);
        for typ in ["at+jwt", "AT+JWT", "application/at+jwt"] {
            let token = key.sign(&json!({"alg": "ES256", "kid": "k", "typ": typ}), &claims);
            assert!(verifier.verify(&token).is_ok(), "{typ}");
        }
        for header in [
            json!({"alg": "ES256", "kid": "k", "typ": "JWT"}),
            json!({"alg": "ES256", "kid": "k"}),
        ] {
            let token = key.sign(&header, &claims);
            assert_eq!(refused(&key, &token), Refusal::NotAccessToken, "{header}");
        }
        let no_kid = key.sign(&json!({"alg": "ES256", "typ": "at+jwt"}), &claims);
        assert_eq!(refused(&key, &no_kid), Refusal::NoKeyId);
    }

    #[test]
    fn template_tokens_need_a_template_and_this_audience() {
        let key = SigningKey::rsa("k");
        let template = || AuthConfig {
            token_template: Some("trunker".into()),
            ..config()
        };
        let verifier = verifier_with(template(), &FakeProvider::with(&[&key]));
        let sign =
            |claims: &Value| key.sign(&json!({"alg": "RS256", "kid": "k", "typ": "JWT"}), claims);
        let admin = verifier.verify(&sign(&claims("admin-1", 60))).ok();
        assert_eq!(admin.expect("accepted").role, Role::Admin);
        assert!(verifier.verify(&key.token(&claims("user-1", 60))).is_ok());
        // A plain session token has no audience; an ID token has the client's.
        for audience in [Value::Null, json!("app"), json!("https://other.example")] {
            let refusal = verifier.verify(&sign(&claims_with("aud", audience.clone())));
            assert_eq!(refusal.err(), Some(Refusal::Audience), "{audience}");
        }
        let expired = verifier.verify(&sign(&claims("user-1", -60)));
        assert_eq!(expired.err(), Some(Refusal::Expired));
        let no_type = key.sign(&json!({"alg": "RS256", "kid": "k"}), &claims("user-1", 60));
        assert_eq!(
            verifier.verify(&no_type).err(),
            Some(Refusal::NotAccessToken)
        );

        let told: Value = serde_json::from_str(&verifier.client_config()).unwrap();
        assert_eq!(told["token_template"], "trunker");
    }

    #[test]
    fn a_token_template_that_would_let_id_tokens_in_is_refused() {
        let new = |audience: &str, template: &str| {
            let config = AuthConfig {
                audience: audience.into(),
                token_template: Some(template.into()),
                ..config()
            };
            Verifier::new(config, Box::new(|_| Err(FetchError::Status(503)))).err()
        };
        assert!(matches!(
            new("app", "t"),
            Some(AuthConfigError::AudienceIsClient)
        ));
        assert!(matches!(new(AUDIENCE, ""), Some(AuthConfigError::Empty(_))));
    }

    #[test]
    fn unsigned_and_symmetric_tokens_are_refused() {
        let key = SigningKey::rsa("k");
        let claims = claims("user-1", 60);
        let header = json!({"alg": "none", "kid": "k", "typ": "at+jwt"});
        let unsigned = format!("{}.", encode_unsigned(&header, &claims));
        assert_eq!(refused(&key, &unsigned), Refusal::Malformed);
        let confused = key.token_hs256_with_public_key(&claims);
        assert_eq!(refused(&key, &confused), Refusal::Algorithm);
        for garbage in ["", "a.b.c", "not a token"] {
            assert_eq!(refused(&key, garbage), Refusal::Malformed, "{garbage:?}");
        }
    }

    #[test]
    fn altered_and_foreign_tokens_are_refused() {
        let key = SigningKey::rsa("k");
        let token = key.token(&claims("user-1", 60));
        let forged = encode_unsigned(&key.header(), &claims("admin-1", 60));
        let signature = token.rsplit('.').next().unwrap();
        let altered = format!("{forged}.{signature}");
        assert_eq!(refused(&key, &altered), Refusal::Signature);
        let impostor = SigningKey::rsa("k").token(&claims("user-1", 60));
        assert_eq!(refused(&key, &impostor), Refusal::Signature);
        // The same key id, but a key of the other type.
        let other_type = SigningKey::ec("k").token(&claims("user-1", 60));
        assert_eq!(refused(&key, &other_type), Refusal::UnknownKey);
    }

    #[test]
    fn keys_not_for_these_signatures_are_not_used() {
        let key = SigningKey::rsa("k");
        let token = key.token(&claims("user-1", 60));
        for (name, value) in [("use", "enc"), ("alg", "RS512")] {
            let mut jwk = key.jwk();
            jwk[name] = json!(value);
            let provider = FakeProvider::with(&[&SigningKey::ec("other")]);
            provider.publish(vec![jwk, SigningKey::ec("other").jwk()]);
            let refusal = verifier(&provider).verify(&token).err();
            assert_eq!(refusal, Some(Refusal::UnknownKey), "{name}");
        }
        // A key of an unknown kind does not spoil the set.
        let provider = FakeProvider::with(&[]);
        provider.publish(vec![json!({"kty": "new", "kid": "x"}), key.jwk()]);
        assert!(verifier(&provider).verify(&token).is_ok());
    }

    #[test]
    fn a_new_key_is_looked_up_at_most_once_a_minute() {
        let (old, new) = (SigningKey::ec("old"), SigningKey::ec("new"));
        let provider = FakeProvider::with(&[&old]);
        let verifier = verifier(&provider);
        assert!(verifier.refresh());
        let start = Instant::now();
        let new_token = new.token(&claims("user-1", 60));
        let refusal = |at| verifier.verify_at(&new_token, at).err();

        assert_eq!(refusal(start), Some(Refusal::UnknownKey));
        assert_eq!(provider.key_requests(), 2, "looked for");
        provider.publish(vec![new.jwk()]);
        let within = start + LOOKUP_INTERVAL - Duration::from_millis(1);
        assert_eq!(refusal(within), Some(Refusal::UnknownKey));
        assert_eq!(provider.key_requests(), 2, "not looked for again yet");
        assert_eq!(refusal(start + LOOKUP_INTERVAL), None);
        assert_eq!(provider.key_requests(), 3);
        let old_token = old.token(&claims("user-1", 60));
        let withdrawn = verifier.verify_at(&old_token, start + LOOKUP_INTERVAL);
        assert_eq!(withdrawn.err(), Some(Refusal::UnknownKey));
        assert_eq!(provider.key_requests(), 3);
    }

    #[test]
    fn a_refresh_drops_withdrawn_keys_and_a_failed_one_keeps_them() {
        let key = SigningKey::ec("k");
        let token = key.token(&claims("user-1", 60));
        let provider = FakeProvider::with(&[&key]);
        let verifier = verifier(&provider);
        assert!(verifier.refresh());
        provider.set_down(true);
        assert!(!verifier.refresh());
        assert!(verifier.verify(&token).is_ok(), "the old keys are kept");
        provider.set_down(false);
        provider.publish(vec![SigningKey::ec("next").jwk()]);
        assert!(verifier.refresh());
        assert_eq!(verifier.verify(&token).err(), Some(Refusal::UnknownKey));
    }

    #[test]
    fn without_any_keys_sign_in_is_unavailable() {
        let provider = FakeProvider::with(&[]);
        provider.set_down(true);
        let token = SigningKey::ec("k").token(&claims("user-1", 60));
        let refusal = verifier(&provider).verify(&token).err();
        assert_eq!(refusal, Some(Refusal::Unavailable));
    }

    #[test]
    fn discovery_must_name_the_issuer_and_https_keys() {
        for (issuer, jwks_uri) in [
            ("https://other.example", "https://id.example/jwks"),
            (ISSUER, "http://id.example/jwks"),
        ] {
            let document = json!({"issuer": issuer, "jwks_uri": jwks_uri}).to_string();
            let fetch = move |url: &str| {
                assert!(url.ends_with(DISCOVERY_PATH), "never fetched: {url}");
                Ok(document.clone())
            };
            let verifier = Verifier::new(config(), Box::new(fetch)).unwrap();
            assert!(!verifier.refresh(), "{issuer} {jwks_uri}");
        }
    }

    #[test]
    fn an_unusable_configuration_is_refused() {
        for issuer in [
            "http://id.example",
            "id.example",
            "https://",
            "https://x/?a",
        ] {
            let config = AuthConfig {
                issuer: issuer.into(),
                ..config()
            };
            assert!(Verifier::new(config, Box::new(fetch_https)).is_err());
        }
        let config = AuthConfig {
            audience: String::new(),
            ..config()
        };
        assert!(Verifier::new(config, Box::new(fetch_https)).is_err());
    }

    #[test]
    fn plain_http_is_never_fetched() {
        assert!(matches!(
            fetch_https("http://127.0.0.1:1/"),
            Err(FetchError::Request(error)) if matches!(*error, ureq::Error::RequireHttpsOnly(_))
        ));
    }
}
