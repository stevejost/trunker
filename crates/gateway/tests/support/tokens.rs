//! A fake OIDC provider and tokens for it, for the unit tests and
//! `tests/gateway.rs`. Every key is generated at run time and thrown away.

// Each of the two uses its own part of this.
#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{
    ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair, RSA_PKCS1_SHA256,
};
use aws_lc_rs::{hmac, rsa};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

/// The fake provider's issuer.
pub const ISSUER: &str = "https://id.example";

/// The audience the gateway under test requires.
pub const AUDIENCE: &str = "https://gateway.example";

const JWKS_URI: &str = "https://id.example/jwks";

enum Pair {
    Rsa(rsa::KeyPair),
    Ec(EcdsaKeyPair),
}

/// A throwaway signing key.
pub struct SigningKey {
    id: String,
    pair: Pair,
}

impl SigningKey {
    pub fn rsa(id: &str) -> Self {
        let pair = rsa::KeyPair::generate(rsa::KeySize::Rsa2048).unwrap();
        Self {
            id: id.into(),
            pair: Pair::Rsa(pair),
        }
    }

    pub fn ec(id: &str) -> Self {
        let pair = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap();
        Self {
            id: id.into(),
            pair: Pair::Ec(pair),
        }
    }

    /// The public key as the provider publishes it.
    pub fn jwk(&self) -> Value {
        match &self.pair {
            Pair::Rsa(pair) => {
                let public = pair.public_key();
                json!({
                    "kty": "RSA", "kid": self.id, "use": "sig", "alg": "RS256",
                    "n": encode(public.modulus().big_endian_without_leading_zero()),
                    "e": encode(public.exponent().big_endian_without_leading_zero()),
                })
            }
            Pair::Ec(pair) => {
                // Uncompressed point: 0x04, then x and y, 32 bytes each.
                let point = pair.public_key().as_ref();
                json!({
                    "kty": "EC", "kid": self.id, "crv": "P-256",
                    "x": encode(&point[1..33]), "y": encode(&point[33..]),
                })
            }
        }
    }

    /// The header of an access token signed with this key.
    pub fn header(&self) -> Value {
        let algorithm = match self.pair {
            Pair::Rsa(_) => "RS256",
            Pair::Ec(_) => "ES256",
        };
        json!({"alg": algorithm, "kid": self.id, "typ": "at+jwt"})
    }

    /// An access token with `claims`.
    pub fn token(&self, claims: &Value) -> String {
        self.sign(&self.header(), claims)
    }

    /// A token with this header, whatever it says, signed with this key.
    pub fn sign(&self, header: &Value, claims: &Value) -> String {
        let message = encode_unsigned(header, claims);
        let random = SystemRandom::new();
        let signature = match &self.pair {
            Pair::Rsa(pair) => {
                let mut signature = vec![0; pair.public_modulus_len()];
                pair.sign(
                    &RSA_PKCS1_SHA256,
                    &random,
                    message.as_bytes(),
                    &mut signature,
                )
                .unwrap();
                signature
            }
            Pair::Ec(pair) => pair
                .sign(&random, message.as_bytes())
                .unwrap()
                .as_ref()
                .to_vec(),
        };
        format!("{message}.{}", encode(&signature))
    }

    /// The algorithm confusion attack: HS256 with the public key, which
    /// everyone knows, as the secret.
    pub fn token_hs256_with_public_key(&self, claims: &Value) -> String {
        let public = match &self.pair {
            Pair::Rsa(pair) => pair.public_key().as_ref(),
            Pair::Ec(pair) => pair.public_key().as_ref(),
        };
        let header = json!({"alg": "HS256", "kid": self.id, "typ": "at+jwt"});
        let message = encode_unsigned(&header, claims);
        let tag = hmac::sign(
            &hmac::Key::new(hmac::HMAC_SHA256, public),
            message.as_bytes(),
        );
        format!("{message}.{}", encode(tag.as_ref()))
    }
}

/// The header and claims of a token, without a signature.
pub fn encode_unsigned(header: &Value, claims: &Value) -> String {
    let [header, claims] = [header, claims].map(|part| encode(part.to_string().as_bytes()));
    format!("{header}.{claims}")
}

/// Valid claims for `subject`, expiring `expires_in` seconds from now.
pub fn claims(subject: &str, expires_in: i64) -> Value {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let expires = i64::try_from(now.as_secs()).unwrap() + expires_in;
    json!({"iss": ISSUER, "aud": AUDIENCE, "sub": subject, "exp": expires})
}

fn encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The provider's published documents.
pub struct FakeProvider {
    keys: Mutex<Vec<Value>>,
    key_requests: AtomicUsize,
    down: AtomicBool,
}

impl FakeProvider {
    pub fn with(keys: &[&SigningKey]) -> Arc<Self> {
        Arc::new(Self {
            keys: Mutex::new(keys.iter().map(|key| key.jwk()).collect()),
            key_requests: AtomicUsize::new(0),
            down: AtomicBool::new(false),
        })
    }

    /// Replace the published keys.
    pub fn publish(&self, keys: Vec<Value>) {
        *self.keys.lock().unwrap() = keys;
    }

    pub fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    /// How often the keys were fetched.
    pub fn key_requests(&self) -> usize {
        self.key_requests.load(Ordering::SeqCst)
    }

    /// The document at `url`, or `None` while the provider is down.
    pub fn respond(&self, url: &str) -> Option<String> {
        if self.down.load(Ordering::SeqCst) {
            return None;
        }
        let document = match url {
            JWKS_URI => {
                self.key_requests.fetch_add(1, Ordering::SeqCst);
                json!({"keys": *self.keys.lock().unwrap()})
            }
            "https://id.example/.well-known/openid-configuration" => {
                json!({"issuer": ISSUER, "jwks_uri": JWKS_URI})
            }
            other => panic!("unexpected request for {other}"),
        };
        Some(document.to_string())
    }
}
