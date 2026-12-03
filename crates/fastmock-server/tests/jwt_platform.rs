//! FastMock's JWT security expectations, run against the validation it takes from the platform
//! crate `franshub-oidc` (`fastmock_server::oidc::jwt`), so a change of the pinned platform commit
//! cannot weaken them unnoticed: asymmetric algorithms only (no `none`, no HMAC with the public
//! key), key selection by `kid`, `iss`/`aud`/`azp`/`exp`/`nbf`/`iat`/`nonce` with 60 s leeway,
//! size limits and JWKS parsing. These were the unit tests of `oidc/jwt.rs` up to 0.1.0-dev15.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fastmock_server::oidc::jwt::*;
use ring::rand::SystemRandom;
use ring::signature::{self, EcdsaKeyPair, Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};

#[test]
fn every_supported_algorithm_is_asymmetric() {
    assert_eq!(
        ALL_ALGS.map(Alg::as_str),
        ["RS256", "PS256", "ES256", "EdDSA"]
    );
    for a in [
        "none", "HS256", "HS384", "HS512", "RS384", "ES384", "ES512", "",
    ] {
        assert_eq!(Alg::parse(a), None, "{a}");
    }
    assert_eq!(MAX_TOKEN_BYTES, 64 * 1024);
    assert_eq!(SKEW_SECS, 60);
}

const NOW: i64 = 1_800_000_000;
const ISS: &str = "https://idp.example.com/realms/test";
const AUD: &str = "fastmock";

fn enc(v: &Value) -> String {
    URL_SAFE_NO_PAD.encode(serde_json::to_vec(v).unwrap())
}

fn claims() -> Value {
    json!({"iss": ISS, "aud": AUD, "sub": "u1", "exp": NOW + 300, "iat": NOW - 10, "nonce": "n-1", "azp": AUD})
}

fn expect() -> Expect<'static> {
    Expect {
        issuer: ISS,
        audience: AUD,
        nonce: Some("n-1"),
        check_azp: true,
        require_iat: true,
        now: NOW,
        algs: &ALL_ALGS,
    }
}

struct Ec {
    kp: EcdsaKeyPair,
    kid: String,
}

impl Ec {
    fn new(kid: &str) -> Self {
        let rng = SystemRandom::new();
        let alg = &signature::ECDSA_P256_SHA256_FIXED_SIGNING;
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
        Ec {
            kp: EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).unwrap(),
            kid: kid.into(),
        }
    }

    fn jwk(&self) -> Value {
        let p = self.kp.public_key().as_ref();
        json!({"kty": "EC", "crv": "P-256", "kid": self.kid, "use": "sig", "alg": "ES256",
            "x": URL_SAFE_NO_PAD.encode(&p[1..33]), "y": URL_SAFE_NO_PAD.encode(&p[33..65])})
    }

    fn sign_with_header(&self, header: &Value, claims: &Value) -> String {
        let input = format!("{}.{}", enc(header), enc(claims));
        let sig = self
            .kp
            .sign(&SystemRandom::new(), input.as_bytes())
            .unwrap();
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref()))
    }

    fn sign(&self, claims: &Value) -> String {
        self.sign_with_header(
            &json!({"alg": "ES256", "kid": self.kid, "typ": "JWT"}),
            claims,
        )
    }
}

fn set(keys: &[Value]) -> JwkSet {
    JwkSet::parse(&serde_json::to_vec(&json!({ "keys": keys })).unwrap()).unwrap()
}

#[test]
fn tokens_up_to_64_kib_are_accepted() {
    let k = Ec::new("k1");
    let keys = set(&[k.jwk()]);
    let sized = |bytes: usize| {
        let mut n = bytes / 60;
        loop {
            let mut c = claims();
            let groups: Vec<String> = (0..n)
                .map(|i| format!("group-with-a-long-name-{i:010}"))
                .collect();
            c["groups"] = json!(groups);
            let t = k.sign(&c);
            if t.len() >= bytes {
                return t;
            }
            n += 8;
        }
    };
    let t17 = sized(17 * 1000);
    assert!(t17.len() < 17 * 1000 + 500, "{}", t17.len());
    assert!(t17.len() > 16 * 1024, "{}", t17.len());
    assert!(verify(&t17, &keys, &expect()).is_ok());
    let t70 = sized(70 * 1000);
    assert!(t70.len() > MAX_TOKEN_BYTES, "{}", t70.len());
    assert_eq!(verify(&t70, &keys, &expect()), Err(JwtError::Malformed));
}

#[test]
fn valid_es256() {
    let k = Ec::new("k1");
    let keys = set(&[k.jwk()]);
    let c = verify(&k.sign(&claims()), &keys, &expect()).unwrap();
    assert_eq!(c["sub"], "u1");
    let mut no_kid = k.sign_with_header(&json!({"alg": "ES256"}), &claims());
    assert!(verify(&no_kid, &keys, &expect()).is_ok());
    no_kid.push('A');
    assert_eq!(verify(&no_kid, &keys, &expect()), Err(JwtError::Signature));
}

#[test]
fn valid_eddsa() {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
    let jwk = json!({"kty": "OKP", "crv": "Ed25519", "kid": "ed",
        "x": URL_SAFE_NO_PAD.encode(kp.public_key().as_ref())});
    let input = format!(
        "{}.{}",
        enc(&json!({"alg": "EdDSA", "kid": "ed"})),
        enc(&claims())
    );
    let t = format!(
        "{input}.{}",
        URL_SAFE_NO_PAD.encode(kp.sign(input.as_bytes()).as_ref())
    );
    assert!(verify(&t, &set(&[jwk]), &expect()).is_ok());
}

/// RS256 and PS256 tokens signed once with a throw-away 2048-bit key whose private part was
/// discarded; validated at the fixed time `NOW`.
const RSA_JWK: &str = include_str!("data/jwt-rsa-public.json");
const RS256_TOKEN: &str = include_str!("data/jwt-rs256.txt");
const PS256_TOKEN: &str = include_str!("data/jwt-ps256.txt");
const RSA_PUBLIC_PEM: &str = include_str!("data/jwt-rsa-public.pem");

#[test]
fn valid_rs256_and_ps256() {
    let keys = JwkSet::parse(RSA_JWK.as_bytes()).unwrap();
    for t in [RS256_TOKEN, PS256_TOKEN] {
        let c = verify(t.trim(), &keys, &expect()).unwrap();
        assert_eq!(c["iss"], ISS);
    }
    let mut late = expect();
    late.now = NOW + 3600;
    assert_eq!(
        verify(RS256_TOKEN.trim(), &keys, &late),
        Err(JwtError::Claims("exp"))
    );
}

fn hmac_token(alg: &str, secret: &[u8], claims: &Value) -> String {
    let input = format!(
        "{}.{}",
        enc(&json!({"alg": alg, "kid": "rsa-1"})),
        enc(claims)
    );
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
    let tag = ring::hmac::sign(&key, input.as_bytes());
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(tag.as_ref()))
}

#[test]
fn rejects_hmac_signed_with_the_public_key() {
    let keys = JwkSet::parse(RSA_JWK.as_bytes()).unwrap();
    for secret in [RSA_PUBLIC_PEM.as_bytes(), RSA_JWK.as_bytes()] {
        for alg in ["HS256", "HS384", "HS512"] {
            let t = hmac_token(alg, secret, &claims());
            assert_eq!(verify(&t, &keys, &expect()), Err(JwtError::Algorithm));
        }
    }
}

#[test]
fn rejects_alg_none_and_others() {
    let k = Ec::new("k1");
    let keys = set(&[k.jwk()]);
    let body = enc(&claims());
    for alg in ["none", "None", "NONE", "RS384", "ES384", "ES512", ""] {
        let h = enc(&json!({"alg": alg, "kid": "k1"}));
        for sig in ["", "AAAA"] {
            let t = format!("{h}.{body}.{sig}");
            assert!(
                matches!(
                    verify(&t, &keys, &expect()),
                    Err(JwtError::Algorithm | JwtError::Malformed)
                ),
                "{alg}"
            );
        }
    }
    let t = format!("{}.{body}.", enc(&json!({"alg": "none"})));
    assert!(verify(&t, &keys, &expect()).is_err());
    let crit = k.sign_with_header(
        &json!({"alg": "ES256", "kid": "k1", "crit": ["exp"]}),
        &claims(),
    );
    assert_eq!(verify(&crit, &keys, &expect()), Err(JwtError::Algorithm));
    let es_as_rs = k.sign_with_header(&json!({"alg": "RS256", "kid": "k1"}), &claims());
    assert_eq!(
        verify(&es_as_rs, &keys, &expect()),
        Err(JwtError::UnknownKey)
    );
}

#[test]
fn rejects_unknown_kid() {
    let k = Ec::new("k1");
    let other = Ec::new("k2");
    let keys = set(&[k.jwk()]);
    assert_eq!(
        verify(&other.sign(&claims()), &keys, &expect()),
        Err(JwtError::UnknownKey)
    );
    let forged = Ec::new("k1");
    assert_eq!(
        verify(&forged.sign(&claims()), &keys, &expect()),
        Err(JwtError::Signature)
    );
    assert!(keys.knows("k1"));
    assert!(!keys.knows("k2"));
    assert_eq!(kid_of(&other.sign(&claims())).as_deref(), Some("k2"));
}

#[test]
fn claim_checks() {
    let k = Ec::new("k1");
    let keys = set(&[k.jwk()]);
    let with = |f: &dyn Fn(&mut Value)| {
        let mut c = claims();
        f(&mut c);
        verify(&k.sign(&c), &keys, &expect())
    };
    assert_eq!(
        with(&|c| c["iss"] = json!("https://evil.example.com")),
        Err(JwtError::Claims("iss"))
    );
    assert_eq!(
        with(&|c| c["iss"] = json!(format!("{ISS}/"))),
        Err(JwtError::Claims("iss"))
    );
    assert_eq!(
        with(&|c| c["aud"] = json!("other")),
        Err(JwtError::Claims("aud"))
    );
    assert!(with(&|c| c["aud"] = json!(["other", AUD])).is_ok());
    assert_eq!(
        with(&|c| c["azp"] = json!("other")),
        Err(JwtError::Claims("azp"))
    );
    assert!(
        with(&|c| {
            c.as_object_mut().unwrap().remove("azp");
        })
        .is_ok()
    );
    assert_eq!(
        with(&|c| c["exp"] = json!(NOW - SKEW_SECS - 1)),
        Err(JwtError::Claims("exp"))
    );
    assert!(with(&|c| c["exp"] = json!(NOW - SKEW_SECS + 1)).is_ok());
    assert_eq!(
        with(&|c| c["exp"] = json!(NOW - SKEW_SECS)),
        Err(JwtError::Claims("exp")),
        "a token is invalid from exp on (RFC 7519 4.1.4)"
    );
    assert_eq!(
        with(&|c| {
            c.as_object_mut().unwrap().remove("exp");
        }),
        Err(JwtError::Claims("exp"))
    );
    assert_eq!(
        with(&|c| c["exp"] = json!("tomorrow")),
        Err(JwtError::Claims("exp"))
    );
    assert_eq!(
        with(&|c| c["nbf"] = json!(NOW + SKEW_SECS + 5)),
        Err(JwtError::Claims("nbf"))
    );
    assert!(with(&|c| c["nbf"] = json!(NOW + 30)).is_ok());
    assert_eq!(
        with(&|c| c["iat"] = json!(NOW + SKEW_SECS + 5)),
        Err(JwtError::Claims("iat"))
    );
    assert_eq!(
        with(&|c| {
            c.as_object_mut().unwrap().remove("iat");
        }),
        Err(JwtError::Claims("iat"))
    );
    assert_eq!(
        with(&|c| c["nonce"] = json!("n-2")),
        Err(JwtError::Claims("nonce"))
    );
    assert_eq!(
        with(&|c| {
            c.as_object_mut().unwrap().remove("nonce");
        }),
        Err(JwtError::Claims("nonce"))
    );
    assert_eq!(
        with(&|c| c["sub"] = json!("")),
        Err(JwtError::Claims("sub"))
    );
    let api = Expect {
        issuer: ISS,
        audience: "fastmock-api",
        nonce: None,
        check_azp: false,
        require_iat: false,
        now: NOW,
        algs: &ALL_ALGS,
    };
    let mut c = claims();
    c["aud"] = json!("fastmock-api");
    c["azp"] = json!("some-cli");
    c.as_object_mut().unwrap().remove("nonce");
    c.as_object_mut().unwrap().remove("iat");
    assert!(verify(&k.sign(&c), &keys, &api).is_ok());
    assert_eq!(
        verify(&k.sign(&claims()), &keys, &api),
        Err(JwtError::Claims("aud"))
    );
    c["nonce"] = json!("n-1");
    assert_eq!(
        verify(&k.sign(&c), &keys, &api),
        Err(JwtError::Claims("nonce")),
        "an ID token is not an API token"
    );
}

#[test]
fn malformed_and_jwks_parsing() {
    let keys = set(&[Ec::new("k").jwk()]);
    for t in [
        "",
        "a.b",
        "a.b.c.d",
        "a..c",
        "a.b.c=",
        "eyJ.eyJ.sig",
        "a+b.c.d",
    ] {
        assert!(verify(t, &keys, &expect()).is_err(), "{t}");
    }
    assert!(!looks_like_jwt(&"a".repeat(MAX_TOKEN_BYTES + 1)));
    assert!(jwt_shaped("eyJhbGciOiJub25lIn0.eyJzdWIiOiJ4In0."));
    assert!(jwt_shaped(&format!("a.{}.c", "b".repeat(MAX_TOKEN_BYTES))));
    assert!(!jwt_shaped("fm_0123"));
    assert!(!jwt_shaped("a.b"));
    assert!(!looks_like_jwt("fm_0123"));
    assert!(JwkSet::parse(b"{}").is_err());
    assert!(JwkSet::parse(b"{\"keys\": [{\"kty\": \"oct\", \"k\": \"c2VjcmV0\"}]}").is_err());
    let enc_only = json!({"keys": [{"kty": "EC", "crv": "P-256", "use": "enc", "x": URL_SAFE_NO_PAD.encode([1u8; 32]), "y": URL_SAFE_NO_PAD.encode([1u8; 32])}]});
    assert!(JwkSet::parse(&serde_json::to_vec(&enc_only).unwrap()).is_err());
    let short_rsa =
        json!({"keys": [{"kty": "RSA", "n": URL_SAFE_NO_PAD.encode([7u8; 128]), "e": "AQAB"}]});
    assert!(JwkSet::parse(&serde_json::to_vec(&short_rsa).unwrap()).is_err());
    let mixed = json!({"keys": [{"kty": "oct", "k": "c2VjcmV0"}, Ec::new("x").jwk()]});
    assert_eq!(
        JwkSet::parse(&serde_json::to_vec(&mixed).unwrap())
            .unwrap()
            .len(),
        1
    );
}
