//! Receipts: the signed attestation buckette-core mints when a consume, a
//! claim, or a commit carried a nonce.
//!
//! A receipt is `base64url(payload) "." base64url(Ed25519 signature)`. The
//! payload comes in two versions, told apart by which key is present, never
//! guessed:
//!
//! - version 2: `"v": 2`, `typ` `receipt` or `claim_receipt`, keys without a
//!   prefix (`tenantId`, `nonce`, ...);
//! - version 1: `ppV` 1 with `ppTyp` `"proof"` (consume, reservation commit)
//!   or `clpV` 1 with `clpTyp` `"claim_proof"` (claim), keys prefixed.
//!
//! One tenant key verifies both. This module is the CLI's copy of
//! buckette-core's verification rule, and its tests run core's
//! known-answer tokens.
//!
//! A commit token (`rsCommitToken`) is signed the same way but is a bearer
//! capability, not a receipt: it has none of the version keys and is refused.

use crate::args;
use crate::config;
use crate::error::CliError;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde_json::{Map, Value};
use std::collections::HashMap;

/// The receipt a consume or claim response carries: the new name first
/// (`coReceipt` / `cloReceipt`, `receipt` in events and callbacks), then the
/// name core sent before the rename (`coProofToken` / `cloProofToken` /
/// `proof_token`), which a core older than the rename sends alone. A current
/// core no longer sends the old names, but a claim's `grant_result` stored
/// before the rename still carries `proof_token` (beside `receipt`).
pub fn receipt_of(outcome: &Value) -> Option<&str> {
    ["coReceipt", "cloReceipt", "receipt", "coProofToken", "cloProofToken", "proof_token"]
        .iter()
        .find_map(|k| outcome.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A consume or a reservation commit.
    Consume,
    Claim,
}

/// What a verified (or, before the signature check, decoded) receipt says,
/// in either version.
#[derive(Debug, Clone, PartialEq)]
pub struct Receipt {
    pub version: u8,
    pub kind: Kind,
    pub tenant_id: String,
    pub nonce: String,
    pub event_type: String,
    pub occurred_at: String,
    /// Consume: the bucket.
    pub bucket_id: Option<String>,
    /// Consume: per-dimension amounts.
    pub amounts: Option<Value>,
    /// Consume: the reservation committed, if it was a commit.
    pub reservation_id: Option<String>,
    /// Claim: the claim, when it has an id.
    pub claim_id: Option<String>,
    /// Claim: the grants, in the claim response's own shape.
    pub grants: Option<Value>,
}

/// Splits a token at its one `.` and decodes both halves (unpadded
/// base64url; padding is tolerated).
fn split(token: &str) -> Result<(Vec<u8>, Vec<u8>), String> {
    let token = token.trim();
    let mut parts = token.split('.');
    let (Some(p), Some(s), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err("not a receipt: expected <payload>.<signature>".into());
    };
    let decode = |half: &str, what: &str| {
        URL_SAFE_NO_PAD
            .decode(half.trim_end_matches('='))
            .map_err(|e| format!("not a receipt: {what} is not base64url ({e})"))
    };
    Ok((decode(p, "payload")?, decode(s, "signature")?))
}

/// The payload, signature unchecked: only for finding which tenant's key to
/// verify it with, as a relying party does before fetching the key.
pub fn decode_unverified(token: &str) -> Result<Receipt, String> {
    let (payload, _) = split(token)?;
    parse_payload(&payload)
}

/// Verifies `token` under `public_key` (raw 32 bytes), then reads the
/// payload by the version rule.
pub fn verify(public_key: &[u8], token: &str) -> Result<Receipt, String> {
    let (payload, sig) = split(token)?;
    let key: [u8; 32] = public_key
        .try_into()
        .map_err(|_| format!("public key must be 32 bytes, got {}", public_key.len()))?;
    let key = VerifyingKey::from_bytes(&key).map_err(|e| format!("invalid public key: {e}"))?;
    let sig: [u8; 64] = sig
        .as_slice()
        .try_into()
        .map_err(|_| format!("signature must be 64 bytes, got {}", sig.len()))?;
    key.verify(&payload, &Signature::from_bytes(&sig))
        .map_err(|_| "receipt signature verification failed".to_string())?;
    parse_payload(&payload)
}

fn parse_payload(bytes: &[u8]) -> Result<Receipt, String> {
    let Ok(Value::Object(o)) = serde_json::from_slice::<Value>(bytes) else {
        return Err("malformed receipt payload".into());
    };
    if o.contains_key("v") {
        parse_v2(&o)
    } else if o.contains_key("ppV") {
        parse_v1(&o, "pp", Kind::Consume)
    } else if o.contains_key("clpV") {
        parse_v1(&o, "clp", Kind::Claim)
    } else {
        Err("not a receipt: no version key (v, ppV or clpV); a commit token is not a receipt".into())
    }
}

fn str_field(o: &Map<String, Value>, key: &str) -> Result<String, String> {
    o.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("receipt payload has no string \"{key}\""))
}

/// A key that must be present, `null` allowed (`reservationId`, `claimId`).
fn nullable(o: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match o.get(key) {
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("receipt payload's \"{key}\" is neither a string nor null")),
        None => Err(format!("receipt payload has no \"{key}\"")),
    }
}

fn object(o: &Map<String, Value>, key: &str) -> Result<Value, String> {
    match o.get(key) {
        Some(v @ Value::Object(_)) => Ok(v.clone()),
        _ => Err(format!("receipt payload has no object \"{key}\"")),
    }
}

fn array(o: &Map<String, Value>, key: &str) -> Result<Value, String> {
    match o.get(key) {
        Some(v @ Value::Array(_)) => Ok(v.clone()),
        _ => Err(format!("receipt payload has no array \"{key}\"")),
    }
}

fn parse_v2(o: &Map<String, Value>) -> Result<Receipt, String> {
    // Any JSON number equal to 2, as core's Int parser reads it.
    if o.get("v").and_then(Value::as_f64) != Some(2.0) {
        return Err(format!("unknown receipt version {} (this CLI reads 1 and 2)", o["v"]));
    }
    let kind = match o.get("typ").and_then(Value::as_str) {
        Some("receipt") => Kind::Consume,
        Some("claim_receipt") => Kind::Claim,
        other => {
            return Err(format!(
                "version-2 receipt must have typ \"receipt\" or \"claim_receipt\", not {}",
                other.map(|t| format!("\"{t}\"")).unwrap_or_else(|| "none".into())
            ))
        }
    };
    let mut r = Receipt {
        version: 2,
        kind,
        tenant_id: str_field(o, "tenantId")?,
        nonce: str_field(o, "nonce")?,
        event_type: str_field(o, "eventType")?,
        occurred_at: str_field(o, "occurredAt")?,
        bucket_id: None,
        amounts: None,
        reservation_id: None,
        claim_id: None,
        grants: None,
    };
    match kind {
        Kind::Consume => {
            r.bucket_id = Some(str_field(o, "bucketId")?);
            r.amounts = Some(object(o, "amounts")?);
            r.reservation_id = nullable(o, "reservationId")?;
        }
        Kind::Claim => {
            r.claim_id = nullable(o, "claimId")?;
            r.grants = Some(array(o, "grants")?);
        }
    }
    Ok(r)
}

fn parse_v1(o: &Map<String, Value>, prefix: &str, kind: Kind) -> Result<Receipt, String> {
    let k = |name: &str| format!("{prefix}{name}");
    let typ = if kind == Kind::Consume { "proof" } else { "claim_proof" };
    if o.get(&k("V")).and_then(Value::as_f64) != Some(1.0)
        || o.get(&k("Typ")).and_then(Value::as_str) != Some(typ)
    {
        return Err(format!("version-1 receipt must have {} 1 and {} \"{typ}\"", k("V"), k("Typ")));
    }
    let mut r = Receipt {
        version: 1,
        kind,
        tenant_id: str_field(o, &k("TenantId"))?,
        nonce: str_field(o, &k("Nonce"))?,
        event_type: str_field(o, &k("EventType"))?,
        occurred_at: str_field(o, &k("OccurredAt"))?,
        bucket_id: None,
        amounts: None,
        reservation_id: None,
        claim_id: None,
        grants: None,
    };
    match kind {
        Kind::Consume => {
            r.bucket_id = Some(str_field(o, "ppBucketId")?);
            r.amounts = Some(object(o, "ppAmounts")?);
            // Derived Maybe field: absent and null both mean none.
            r.reservation_id = o.get("ppReservationId").and_then(Value::as_str).map(str::to_string);
        }
        Kind::Claim => {
            r.claim_id = o.get("clpClaimId").and_then(Value::as_str).map(str::to_string);
            r.grants = Some(array(o, "clpGrants")?);
        }
    }
    Ok(r)
}

pub fn format_receipt(r: &Receipt, key_route: &str) -> String {
    let kind = match r.kind {
        Kind::Consume => "consume",
        Kind::Claim => "claim",
    };
    let mut out = format!(
        "receipt verified (payload version {}, {kind}; key from {key_route})\n  tenant: {}\n",
        r.version, r.tenant_id
    );
    if let Some(b) = &r.bucket_id {
        out.push_str(&format!("  bucket: {b}\n"));
    }
    if let Some(c) = &r.claim_id {
        out.push_str(&format!("  claim: {c}\n"));
    }
    if let Some(res) = &r.reservation_id {
        out.push_str(&format!("  reservation: {res}\n"));
    }
    out.push_str(&format!("  nonce: {}\n", r.nonce));
    if let Some(a) = &r.amounts {
        out.push_str(&format!("  amounts: {a}\n"));
    }
    if let Some(g) = &r.grants {
        out.push_str(&format!("  grants: {g}\n"));
    }
    out.push_str(&format!("  event: {}\n  occurred at: {}", r.event_type, r.occurred_at));
    out
}

/// GET the tenant's public key: `receipt-public-key` first, then
/// `proof-public-key` (its name before the rename, the only one an older
/// core serves). Returns the raw key and the route that answered.
pub fn fetch_public_key(core: &str, tenant_id: &str) -> Result<(Vec<u8>, String), CliError> {
    let core = core.trim_end_matches('/');
    let mut last = String::new();
    for route in ["receipt-public-key", "proof-public-key"] {
        let path = format!("/tenants/{tenant_id}/{route}");
        match ureq::get(&format!("{core}{path}")).call() {
            Ok(resp) => {
                let body: Value = resp
                    .into_json()
                    .map_err(|e| CliError::Api(format!("GET {path}: bad JSON response: {e}")))?;
                if let Some(alg) = body.get("tpkAlgorithm").and_then(Value::as_str) {
                    if alg != "ed25519" {
                        return Err(CliError::Api(format!("GET {path}: unsupported algorithm '{alg}'")));
                    }
                }
                let key = body
                    .get("tpkPublicKey")
                    .and_then(Value::as_str)
                    .ok_or_else(|| CliError::Api(format!("GET {path}: no tpkPublicKey in {body}")))?;
                let raw = decode_key(key).map_err(|e| CliError::Api(format!("GET {path}: {e}")))?;
                return Ok((raw, route.to_string()));
            }
            // 404: an older core without the new route. Anything else is an
            // answer about the tenant, not about the route, so it stands.
            Err(ureq::Error::Status(404, r)) if route == "receipt-public-key" => {
                last = r.into_string().unwrap_or_default();
            }
            Err(ureq::Error::Status(code, r)) => {
                let body = r.into_string().unwrap_or_default();
                return Err(CliError::Api(format!("GET {path}: HTTP {code}: {body}")));
            }
            Err(e) => return Err(CliError::Api(format!("GET {path}: request failed: {e}"))),
        }
    }
    Err(CliError::Api(format!("no public key for tenant {tenant_id}: {last}")))
}

fn decode_key(key: &str) -> Result<Vec<u8>, String> {
    URL_SAFE_NO_PAD
        .decode(key.trim().trim_end_matches('='))
        .map_err(|e| format!("public key is not base64url: {e}"))
}

/// Which buckette-core to ask for the key: `--core`, else `--base-url`, else
/// the selected context's base URL, else the local default. No API key is
/// needed: the public-key routes are unauthenticated.
fn core_url(args: &HashMap<String, String>) -> String {
    args::value(args, "core")
        .or_else(|| args::value(args, "base-url"))
        .map(str::to_string)
        .or_else(|| config::resolve(args).ok().map(|r| r.base_url))
        .unwrap_or_else(|| "http://localhost:8080".to_string())
}

/// `verify-receipt`: the text to print, or why the receipt does not verify.
pub fn text(args: &HashMap<String, String>) -> Result<String, CliError> {
    let token = args::value(args, "receipt")
        .or_else(|| args::value(args, "action"))
        .ok_or_else(|| CliError::Usage("verify-receipt needs --receipt <token>".into()))?;
    let unverified = decode_unverified(token).map_err(CliError::Invalid)?;
    let (key, from) = match args::value(args, "public-key") {
        Some(k) => (decode_key(k).map_err(CliError::Usage)?, "--public-key".to_string()),
        None => {
            let core = core_url(args);
            let (key, route) = fetch_public_key(&core, &unverified.tenant_id)?;
            (key, format!("{}/tenants/{}/{route}", core.trim_end_matches('/'), unverified.tenant_id))
        }
    };
    let receipt = verify(&key, token).map_err(CliError::Invalid)?;
    if let Some(expected) = args::value(args, "nonce") {
        if receipt.nonce != expected {
            return Err(CliError::Invalid(format!(
                "receipt verified but its nonce is '{}', not '{expected}'",
                receipt.nonce
            )));
        }
    }
    Ok(format_receipt(&receipt, &from))
}

pub fn run(args: &HashMap<String, String>) -> Result<(), CliError> {
    println!("{}", text(args)?);
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    // Core's known-answer tokens:
    // the fixed key 0x2a x 32, consume facts tenant 00000001-..., bucket
    // 00000005-..., nonce rp-nonce-1, {"tokens": 3}.
    pub const KNOWN_V1: &str = "eyJwcEFtb3VudHMiOnsidG9rZW5zIjozfSwicHBCdWNrZXRJZCI6IjAwMDAwMDA1LTAwMDAtMDAwNi0wMDAwLTAwMDcwMDAwMDAwOCIsInBwRXZlbnRUeXBlIjoiYnVja2V0LmNvbnN1bWVkIiwicHBOb25jZSI6InJwLW5vbmNlLTEiLCJwcE9jY3VycmVkQXQiOiIyMDI2LTEwLTI0VDAxOjAwOjAwWiIsInBwUmVzZXJ2YXRpb25JZCI6bnVsbCwicHBUZW5hbnRJZCI6IjAwMDAwMDAxLTAwMDAtMDAwMi0wMDAwLTAwMDMwMDAwMDAwNCIsInBwVHlwIjoicHJvb2YiLCJwcFYiOjF9.hbtj9Pq_XaNMovRvYyXv1QtegNXvKY3DurleolotH3ZVD_NCRRimOLPdgfLgf6jZoI6_55t8oGH_lWUYPqqeDA";
    pub const KNOWN_V2: &str = "eyJ2IjoyLCJ0eXAiOiJyZWNlaXB0IiwidGVuYW50SWQiOiIwMDAwMDAwMS0wMDAwLTAwMDItMDAwMC0wMDAzMDAwMDAwMDQiLCJidWNrZXRJZCI6IjAwMDAwMDA1LTAwMDAtMDAwNi0wMDAwLTAwMDcwMDAwMDAwOCIsIm5vbmNlIjoicnAtbm9uY2UtMSIsImFtb3VudHMiOnsidG9rZW5zIjozfSwiZXZlbnRUeXBlIjoiYnVja2V0LmNvbnN1bWVkIiwib2NjdXJyZWRBdCI6IjIwMjYtMTAtMjRUMDE6MDA6MDBaIiwicmVzZXJ2YXRpb25JZCI6bnVsbH0.Z1YDuiO6T_AhxzkrwnQ1Pw2WMWzcgdMtGAhzzTBJb8S6M-9dL-jMWnT-rr_LR3oMrHI8pFJ7caYSJ1TvH5LwDg";
    pub const TENANT: &str = "00000001-0000-0002-0000-000300000004";
    const BUCKET: &str = "00000005-0000-0006-0000-000700000008";
    const CLAIM: &str = "00000009-0000-000a-0000-000b0000000c";

    // Core's exact claim payload bytes (same spec), signed here.
    const CLAIM_V1: &str = "{\"clpClaimId\":\"00000009-0000-000a-0000-000b0000000c\",\"clpEventType\":\"claim.granted\",\"clpGrants\":[{\"cgBucketId\":\"00000005-0000-0006-0000-000700000008\",\"cgConsumed\":{\"tokens\":3},\"cgRemaining\":{\"tokens\":7}}],\"clpNonce\":\"rp-nonce-2\",\"clpOccurredAt\":\"2026-10-24T01:00:00Z\",\"clpTenantId\":\"00000001-0000-0002-0000-000300000004\",\"clpTyp\":\"claim_proof\",\"clpV\":1}";
    const CLAIM_V2: &str = "{\"v\":2,\"typ\":\"claim_receipt\",\"tenantId\":\"00000001-0000-0002-0000-000300000004\",\"claimId\":\"00000009-0000-000a-0000-000b0000000c\",\"nonce\":\"rp-nonce-2\",\"grants\":[{\"cgBucketId\":\"00000005-0000-0006-0000-000700000008\",\"cgConsumed\":{\"tokens\":3},\"cgRemaining\":{\"tokens\":7}}],\"eventType\":\"claim.granted\",\"occurredAt\":\"2026-10-24T01:00:00Z\"}";

    fn signing_key(seed: u8) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
    }

    pub fn public_key_b64() -> String {
        URL_SAFE_NO_PAD.encode(signing_key(42).verifying_key().to_bytes())
    }

    fn public_key() -> Vec<u8> {
        signing_key(42).verifying_key().to_bytes().to_vec()
    }

    fn sign(payload: &str) -> String {
        use ed25519_dalek::Signer;
        let sig = signing_key(42).sign(payload.as_bytes());
        format!("{}.{}", URL_SAFE_NO_PAD.encode(payload), URL_SAFE_NO_PAD.encode(sig.to_bytes()))
    }

    fn payload_of(token: &str) -> String {
        String::from_utf8(split(token).unwrap().0).unwrap()
    }

    fn consume_facts(version: u8) -> Receipt {
        Receipt {
            version,
            kind: Kind::Consume,
            tenant_id: TENANT.into(),
            nonce: "rp-nonce-1".into(),
            event_type: "bucket.consumed".into(),
            occurred_at: "2026-10-24T01:00:00Z".into(),
            bucket_id: Some(BUCKET.into()),
            amounts: Some(json!({"tokens": 3})),
            reservation_id: None,
            claim_id: None,
            grants: None,
        }
    }

    #[test]
    fn signing_core_payloads_with_the_fixed_key_gives_the_known_tokens() {
        // Ed25519 is deterministic: this pins that the key and the envelope
        // here are core's, so the claim tokens below are what core mints.
        assert_eq!(sign(&payload_of(KNOWN_V1)), KNOWN_V1);
        assert_eq!(sign(&payload_of(KNOWN_V2)), KNOWN_V2);
    }

    #[test]
    fn both_known_tokens_verify_against_the_one_key_and_say_their_version() {
        assert_eq!(verify(&public_key(), KNOWN_V1), Ok(consume_facts(1)));
        assert_eq!(verify(&public_key(), KNOWN_V2), Ok(consume_facts(2)));
    }

    #[test]
    fn claim_receipts_of_both_versions_verify() {
        for (payload, version) in [(CLAIM_V1, 1), (CLAIM_V2, 2)] {
            let r = verify(&public_key(), &sign(payload)).unwrap();
            assert_eq!(r.version, version);
            assert_eq!(r.kind, Kind::Claim);
            assert_eq!(r.tenant_id, TENANT);
            assert_eq!(r.claim_id.as_deref(), Some(CLAIM));
            assert_eq!(r.nonce, "rp-nonce-2");
            assert_eq!(r.grants.unwrap()[0]["cgRemaining"], json!({"tokens": 7}));
        }
    }

    #[test]
    fn refuses_another_key() {
        let other = signing_key(7).verifying_key().to_bytes();
        assert!(verify(&other, KNOWN_V1).is_err());
        assert!(verify(&other, KNOWN_V2).is_err());
    }

    #[test]
    fn refuses_a_payload_changed_after_signing() {
        for tok in [KNOWN_V1, KNOWN_V2] {
            let changed = payload_of(tok).replace("rp-nonce-1", "rp-nonce-9");
            let sig = tok.split('.').nth(1).unwrap();
            let forged = format!("{}.{sig}", URL_SAFE_NO_PAD.encode(changed));
            assert_eq!(verify(&public_key(), &forged), Err("receipt signature verification failed".into()));
        }
    }

    #[test]
    fn refuses_a_version_or_typ_that_does_not_match() {
        let v1 = payload_of(KNOWN_V1);
        let v2 = payload_of(KNOWN_V2);
        for bad in [
            v2.replace("\"v\":2", "\"v\":3"),
            v2.replace("\"receipt\"", "\"proof\""),
            v1.replace("\"ppV\":1", "\"ppV\":2"),
            v1.replace("\"proof\"", "\"receipt\""),
            CLAIM_V1.replace("\"claim_proof\"", "\"proof\""),
        ] {
            assert!(verify(&public_key(), &sign(&bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn refuses_a_commit_token() {
        let commit = sign(
            "{\"cpBucketId\":\"00000005-0000-0006-0000-000700000008\",\"cpExpiresAt\":\"2026-10-24T01:00:00Z\",\
             \"cpNonce\":\"n\",\"cpReservationId\":\"00000009-0000-000a-0000-000b0000000c\",\
             \"cpTenantRef\":\"opaque\",\"cpTyp\":\"commit\",\"cpV\":1}",
        );
        let err = verify(&public_key(), &commit).unwrap_err();
        assert!(err.contains("commit token is not a receipt"), "{err}");
    }

    #[test]
    fn reads_the_tenant_without_the_key_for_either_version() {
        for tok in [KNOWN_V1, KNOWN_V2, &sign(CLAIM_V1), &sign(CLAIM_V2)] {
            assert_eq!(decode_unverified(tok).unwrap().tenant_id, TENANT);
        }
    }

    #[test]
    fn reads_the_new_field_names_then_the_old_ones() {
        assert_eq!(receipt_of(&json!({"coReceipt": "new", "coProofToken": "old"})), Some("new"));
        assert_eq!(receipt_of(&json!({"coProofToken": "old"})), Some("old"));
        assert_eq!(receipt_of(&json!({"cloReceipt": "new", "cloProofToken": "old"})), Some("new"));
        assert_eq!(receipt_of(&json!({"cloProofToken": "old"})), Some("old"));
        assert_eq!(receipt_of(&json!({"receipt": "new", "proof_token": "old"})), Some("new"));
        assert_eq!(receipt_of(&json!({"proof_token": "old"})), Some("old"));
        assert_eq!(receipt_of(&json!({"coReceipt": null, "coProofToken": null})), None);
    }

    /// A fake buckette-core: answers `(method, path)` with `(status, body)`,
    /// 404 for anything else, and reports each request line and body.
    pub type Seen = std::sync::mpsc::Receiver<(String, String)>;
    pub fn fake_core(routes: Vec<(&'static str, String, u16, String)>, requests: usize) -> (String, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(requests) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0u8; len];
                reader.read_exact(&mut body).unwrap();
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap().to_string();
                let path = parts.next().unwrap().to_string();
                let (status, answer) = routes
                    .iter()
                    .find(|(m, p, _, _)| *m == method && *p == path)
                    .map(|(_, _, s, a)| (*s, a.clone()))
                    .unwrap_or((404, "{\"error\":\"not_found\"}".to_string()));
                tx.send((format!("{method} {path}"), String::from_utf8(body).unwrap())).unwrap();
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });
        (format!("http://{addr}"), rx)
    }

    pub fn key_body() -> String {
        json!({"tpkTenantId": TENANT, "tpkPublicKey": public_key_b64(), "tpkAlgorithm": "ed25519"}).to_string()
    }

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn verify_receipt_fetches_the_receipt_public_key_route() {
        let (core, seen) = fake_core(
            vec![("GET", format!("/tenants/{TENANT}/receipt-public-key"), 200, key_body())],
            2,
        );
        for tok in [KNOWN_V1, KNOWN_V2] {
            let out = text(&flags(&[("receipt", tok), ("core", &core), ("nonce", "rp-nonce-1")])).unwrap();
            assert!(out.contains("receipt verified"), "{out}");
            assert!(out.contains("receipt-public-key"), "{out}");
            assert!(out.contains(BUCKET), "{out}");
            assert_eq!(seen.recv().unwrap().0, format!("GET /tenants/{TENANT}/receipt-public-key"));
        }
    }

    #[test]
    fn verify_receipt_falls_back_to_proof_public_key_on_an_older_core() {
        let (core, seen) = fake_core(
            vec![("GET", format!("/tenants/{TENANT}/proof-public-key"), 200, key_body())],
            2,
        );
        let out = text(&flags(&[("receipt", KNOWN_V2), ("core", &core)])).unwrap();
        assert!(out.contains("payload version 2"), "{out}");
        assert!(out.contains("/proof-public-key"), "{out}");
        assert_eq!(seen.recv().unwrap().0, format!("GET /tenants/{TENANT}/receipt-public-key"));
        assert_eq!(seen.recv().unwrap().0, format!("GET /tenants/{TENANT}/proof-public-key"));
    }

    #[test]
    fn verify_receipt_refuses_a_wrong_nonce_and_a_wrong_key() {
        let pk = public_key_b64();
        let err = text(&flags(&[("receipt", KNOWN_V1), ("public-key", &pk), ("nonce", "other")])).unwrap_err();
        assert!(matches!(err, CliError::Invalid(_)), "{err}");
        let other = URL_SAFE_NO_PAD.encode(signing_key(7).verifying_key().to_bytes());
        let err = text(&flags(&[("receipt", KNOWN_V2), ("public-key", &other)])).unwrap_err();
        assert!(matches!(err, CliError::Invalid(_)), "{err}");
    }
}
