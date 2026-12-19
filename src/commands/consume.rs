use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    let (bucket_id, outcome, metadata) = execute(client, args, bucket_id)?;
    println!("{}", format_outcome(&bucket_id, &outcome));
    if !metadata.is_null() {
        // buckette-core doesn't echo crMetadata back on any ConsumeOutcome variant,
        // so this confirms what was actually sent rather than what was stored.
        println!("  metadata sent: {metadata}");
    }
    check_shortfall(&bucket_id, &outcome)
}

/// The HTTP call and its argument parsing, split from `run`'s printing so
/// `commands::mcp`'s `consume` tool can reuse it and decide for itself how
/// to render the result (and whether a shortfall counts as `isError`)
/// instead of this writing straight to the process's real stdout.
pub fn execute(
    client: &Client,
    args: &HashMap<String, String>,
    bucket_id: Option<String>,
) -> Result<(String, Value, Value), CliError> {
    let bucket_id = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage("consume needs --bucket-id (or a bucket_id pinned in config)".into())
    })?;
    let dimension =
        args::value(args, "dimension").ok_or_else(|| CliError::Usage("consume needs --dimension".into()))?;
    let amount: f64 = args::value(args, "amount")
        .ok_or_else(|| CliError::Usage("consume needs --amount".into()))?
        .parse()
        .map_err(|_| CliError::Usage("--amount must be a number".into()))?;
    let metadata: Value = match args::value(args, "metadata") {
        Some(raw) => serde_json::from_str(raw)
            .map_err(|e| CliError::Usage(format!("--metadata must be valid JSON: {e}")))?,
        None => Value::Null,
    };

    let mode = parse_mode(args)?;
    let key = match args::value(args, "idempotency-key") {
        Some("") => return Err(CliError::Usage("--idempotency-key must not be empty".into())),
        Some(k) => k.to_string(),
        None => fresh_idempotency_key("consume"),
    };

    // A nonce asks core for a signed receipt (see the receipts help topic).
    let nonce = match args::value(args, "nonce") {
        Some("") => return Err(CliError::Usage("--nonce must not be empty".into())),
        Some(n) => Value::String(n.to_string()),
        None => Value::Null,
    };

    let body = json!({
        "crAmounts": { dimension: amount },
        "crMode": mode,
        "crMetadata": metadata,
        "crNonce": nonce,
        "crIdempotencyKey": key,
        // The consume class (`crClass`); omitted, core picks the key's one
        // class or the bucket's default class.
        "crClass": match args::value(args, "class") {
            Some(c) => Value::String(c.to_string()),
            None => Value::Null,
        },
    });

    let outcome = client.post(&format!("/buckets/{bucket_id}/consume"), &body)?;
    Ok((bucket_id, outcome, metadata))
}

/// Builds `ConsumeMode`'s JSON from `--mode` and its
/// mode-specific flags. Defaults to `Strict`, matching this command's
/// pre-`--mode` behavior exactly. Shared by consume, reserve and
/// claim-reservation create, so the async callback flags work on all three.
pub fn parse_mode(args: &HashMap<String, String>) -> Result<Value, CliError> {
    let mode = args::value(args, "mode").unwrap_or("strict");
    if mode != "async" {
        if let Some(flag) = ["callback-url", "callback-secret", "callback-metadata"]
            .into_iter()
            .find(|f| args::value(args, f).is_some())
        {
            return Err(CliError::Usage(format!(
                "--{flag} only applies with --mode async (a per-request callback fires when a pending intent resolves)"
            )));
        }
    }
    match mode {
        "strict" => Ok(json!({ "tag": "Strict" })),
        "partial" => Ok(json!({ "tag": "Partial" })),
        "wait" => {
            let timeout: i64 = args::value(args, "timeout")
                .ok_or_else(|| CliError::Usage("--mode wait needs --timeout <secs>".into()))?
                .parse()
                .map_err(|_| CliError::Usage("--timeout must be a whole number of seconds".into()))?;
            Ok(json!({ "tag": "Wait", "contents": { "wcMaxDelaySecs": timeout } }))
        }
        "async" => {
            let timeout: i64 = args::value(args, "async-timeout")
                .ok_or_else(|| CliError::Usage("--mode async needs --async-timeout <secs>".into()))?
                .parse()
                .map_err(|_| CliError::Usage("--async-timeout must be a whole number of seconds".into()))?;
            let auto_consume = match args::value(args, "auto-consume") {
                None => true,
                Some("true") => true,
                Some("false") => false,
                Some(_) => return Err(CliError::Usage("--auto-consume must be true or false".into())),
            };
            let (url, secret, metadata) = callback(args)?;
            Ok(json!({
                "tag": "Async",
                "contents": {
                    "acMaxDelaySecs": timeout,
                    "acAutoConsume": auto_consume,
                    "acCallbackUrl": url,
                    "acCallbackSecret": secret,
                    "acCallbackMetadata": metadata,
                },
            }))
        }
        other => Err(CliError::Usage(format!(
            "--mode must be one of strict, partial, wait, async (got '{other}')"
        ))),
    }
}

/// The per-request callback of an async consume (`acCallbackUrl`,
/// `acCallbackSecret`, `acCallbackMetadata`), from `--callback-url`,
/// `--callback-secret` and `--callback-metadata` (JSON). A secret or
/// metadata without a URL is refused rather than dropped. The URL's host
/// must be on the tenant's callback allowlist and covered by a verified
/// destination; buckette-core checks that and refuses the whole call
/// otherwise.
fn callback(args: &HashMap<String, String>) -> Result<(Value, Value, Value), CliError> {
    let url = args::value(args, "callback-url");
    let secret = args::value(args, "callback-secret");
    let metadata = match args::value(args, "callback-metadata") {
        Some(raw) => Some(
            serde_json::from_str::<Value>(raw)
                .map_err(|e| CliError::Usage(format!("--callback-metadata must be valid JSON: {e}")))?,
        ),
        None => None,
    };
    match url {
        None if secret.is_some() => Err(CliError::Usage("--callback-secret needs --callback-url".into())),
        None if metadata.is_some() => Err(CliError::Usage("--callback-metadata needs --callback-url".into())),
        None => Ok((Value::Null, Value::Null, Value::Null)),
        Some(u) => Ok((
            Value::String(u.to_string()),
            secret.map(|s| Value::String(s.to_string())).unwrap_or(Value::Null),
            metadata.unwrap_or(Value::Null),
        )),
    }
}

/// `Err(CliError::Shortfall)` on a `ConsumeShortfall` outcome, `Ok(())`
/// otherwise. Repeats shortfall/available in the error text itself, not
/// just in `format_outcome`'s already-printed text — a caller that only
/// surfaces stderr on non-zero exit (a common bash-tools assumption) would
/// otherwise lose the numbers needed to decide what amount to retry with.
pub fn check_shortfall(bucket_id: &str, outcome: &Value) -> Result<(), CliError> {
    if outcome.get("tag").and_then(Value::as_str) == Some("ConsumeShortfall") {
        let shortfall = outcome.get("coShortfall").unwrap_or(&Value::Null);
        let available = outcome.get("coAvailable").unwrap_or(&Value::Null);
        return Err(CliError::Shortfall(format!(
            "bucket {bucket_id}: shortfall {shortfall}, available {available}{}; {}",
            available_empty_note(available),
            format_eta(outcome.get("coEta"))
        )));
    }
    Ok(())
}

fn available_empty_note(available: &Value) -> &'static str {
    match available.as_object() {
        Some(m) if m.is_empty() => {
            " (available={} here just means no *other* requested dimension had \
             enough — run `status` for this dimension's actual current balance)"
        }
        _ => "",
    }
}

pub fn format_outcome(bucket_id: &str, outcome: &Value) -> String {
    let tag = outcome.get("tag").and_then(Value::as_str).unwrap_or("?");
    match tag {
        "ConsumeSuccess" => format!(
            "bucket {bucket_id}: consumed\n  consumed: {}\n  remaining: {}{}{}{}",
            outcome.get("coConsumed").unwrap_or(&Value::Null),
            outcome.get("coRemaining").unwrap_or(&Value::Null),
            // The part that took a MeteredOverage balance below zero; absent
            // when there was none.
            outcome
                .get("coOverage")
                .filter(|v| !v.is_null())
                .map(|o| format!("\n  overage: {o}"))
                .unwrap_or_default(),
            // A commit of a hold past the line of a dimension with
            // raOverrunLimit: recorded as used, never charged, so what was
            // used is consumed + overrun. Absent when there was none.
            outcome
                .get("coOverrun")
                .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
                .map(|o| format!("\n  overrun: {o} (used past the line: recorded, not charged)"))
                .unwrap_or_default(),
            // Present only when the consume carried a nonce (`--nonce`).
            crate::commands::receipt::receipt_of(outcome)
                .map(|r| format!("\n  receipt: {r}"))
                .unwrap_or_default(),
        ),
        "ConsumeShortfall" => {
            let available = outcome.get("coAvailable").unwrap_or(&Value::Null);
            format!(
                "bucket {bucket_id}: shortfall (not enough available)\n  shortfall: {}\n  available: {available}{}{}\n  {}",
                outcome.get("coShortfall").unwrap_or(&Value::Null),
                available_empty_note(available),
                // Set when the consume was made as a class: its floors, and
                // whether the floor is why it was refused.
                outcome
                    .get("coProtection")
                    .filter(|p| !p.is_null())
                    .map(|p| format!("\n  class protection: {p}"))
                    .unwrap_or_default(),
                format_eta(outcome.get("coEta")),
            )
        }
        "ConsumePending" => format!(
            "bucket {bucket_id}: pending (queued for async fulfillment)\n  pending id: {}\n  expires at: {}\n  {}",
            outcome.get("coPendingId").unwrap_or(&Value::Null),
            outcome.get("coExpiresAt").unwrap_or(&Value::Null),
            format_eta(outcome.get("coEta")),
        ),
        other => format!("bucket {bucket_id}: unrecognized outcome '{other}': {outcome}"),
    }
}

/// One line for a `ShortfallEta`: the overall answer, then
/// each short dimension's when there's more than one — the long pole is the
/// dimension worth acting on. A lower bound: it assumes nothing else
/// consumes meanwhile and ignores the scheduler's tick. An absent `coEta`
/// (an older buckette-core) says so rather than guessing.
pub fn format_eta(eta: Option<&Value>) -> String {
    let Some(eta) = eta.filter(|v| !v.is_null()) else {
        return "eta: not reported by this server".into();
    };
    let overall = format_eta_answer(eta.get("seOverall").unwrap_or(&Value::Null));
    let dims: Vec<String> = eta
        .get("seDimensions")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(dim, a)| format!("{dim}: {}", format_eta_answer(a))).collect())
        .unwrap_or_default();
    if dims.len() > 1 {
        format!("eta: {overall} ({})", dims.join("; "))
    } else {
        format!("eta: {overall}")
    }
}

fn format_eta_answer(answer: &Value) -> String {
    let reason = || answer.get("eaReason").and_then(Value::as_str).unwrap_or("?").to_string();
    match answer.get("tag").and_then(Value::as_str) {
        Some("EtaAt") => {
            let secs = answer.get("eaSeconds").and_then(Value::as_i64).unwrap_or(0);
            let at = answer.get("eaAtUnix").and_then(Value::as_i64).unwrap_or(0);
            if secs <= 0 {
                return "available now".into();
            }
            format!("enough in ~{} (at unix {at})", humanize_secs(secs))
        }
        Some("EtaNever") => format!("never ({})", reason()),
        Some("EtaUnknown") => format!("unknown ({})", reason()),
        _ => format!("unrecognized {answer}"),
    }
}

fn humanize_secs(s: i64) -> String {
    match s {
        s if s < 90 => format!("{s}s"),
        s if s < 5400 => format!("{}m", s / 60),
        s if s < 172_800 => format!("{}h {}m", s / 3600, (s % 3600) / 60),
        s => format!("{}d {}h", s / 86400, (s % 86400) / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eta_names_the_long_pole_when_several_dimensions_are_short() {
        let eta = json!({
            "seOverall": { "tag": "EtaAt", "eaSeconds": 7980, "eaAtUnix": 1_790_000_000 },
            "seDimensions": {
                "calls": { "tag": "EtaAt", "eaSeconds": 7980, "eaAtUnix": 1_790_000_000 },
                "tokens": { "tag": "EtaAt", "eaSeconds": 60, "eaAtUnix": 1_789_992_080 }
            }
        });
        assert_eq!(
            format_eta(Some(&eta)),
            "eta: enough in ~2h 13m (at unix 1790000000) \
             (calls: enough in ~2h 13m (at unix 1790000000); tokens: enough in ~60s (at unix 1789992080))"
        );
    }

    #[test]
    fn eta_reports_never_and_a_missing_field() {
        let eta = json!({
            "seOverall": { "tag": "EtaNever", "eaReason": "ExceedsMaximum" },
            "seDimensions": { "tokens": { "tag": "EtaNever", "eaReason": "ExceedsMaximum" } }
        });
        assert_eq!(format_eta(Some(&eta)), "eta: never (ExceedsMaximum)");
        assert_eq!(format_eta(None), "eta: not reported by this server");
    }

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn async_mode_carries_the_callback() {
        let m = parse_mode(&flags(&[
            ("mode", "async"),
            ("async-timeout", "60"),
            ("callback-url", "https://svc.example.com/resume/1"),
            ("callback-secret", "s3"),
            ("callback-metadata", r#"{"task":1}"#),
        ]))
        .unwrap();
        let c = &m["contents"];
        assert_eq!(c["acCallbackUrl"], json!("https://svc.example.com/resume/1"));
        assert_eq!(c["acCallbackSecret"], json!("s3"));
        assert_eq!(c["acCallbackMetadata"], json!({"task": 1}));
        let m = parse_mode(&flags(&[("mode", "async"), ("async-timeout", "60")])).unwrap();
        assert_eq!(m["contents"]["acCallbackUrl"], Value::Null);
    }

    #[test]
    fn callback_flags_are_refused_where_they_would_be_dropped() {
        assert!(parse_mode(&flags(&[("callback-url", "https://svc.example.com/x")])).is_err());
        assert!(parse_mode(&flags(&[("mode", "wait"), ("timeout", "5"), ("callback-url", "https://x.example.com")])).is_err());
        assert!(parse_mode(&flags(&[("mode", "async"), ("async-timeout", "60"), ("callback-secret", "s")])).is_err());
        assert!(parse_mode(&flags(&[
            ("mode", "async"),
            ("async-timeout", "60"),
            ("callback-url", "https://x.example.com"),
            ("callback-metadata", "not json"),
        ]))
        .is_err());
    }
}

/// A key for one consume this process sends.
/// buckette writes a `bucket.consume_shortfall` event, and counts a refusal
/// exactly, only for a consume that carries a key, so every consume the CLI
/// and its MCP tools send carries one: the process id and the clock in
/// nanoseconds make it unique per call without a dependency. A caller that
/// retries the same logical consume passes its own with `--idempotency-key`,
/// so the retry replays instead of running twice.
pub fn fresh_idempotency_key(what: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    // Two calls in one process within one clock tick (a coarse clock, or
    // the MCP server answering two tools at once) still get distinct keys.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("buckette-cli:{what}:{}:{nanos}:{seq}", std::process::id())
}

#[cfg(test)]
mod idempotency_key_tests {
    use super::fresh_idempotency_key;

    #[test]
    fn every_call_gets_its_own_key() {
        let keys: std::collections::HashSet<String> = (0..1000).map(|_| fresh_idempotency_key("consume")).collect();
        assert_eq!(keys.len(), 1000);
    }

    #[test]
    fn the_key_names_the_cli_and_the_command() {
        assert!(fresh_idempotency_key("drain").starts_with("buckette-cli:drain:"));
    }
}

/// End to end against a fake buckette-core:
/// `consume --nonce` sends the nonce and prints the receipt, under the new
/// field name or, from an older core, the old one; `verify-receipt` then
/// checks it against the key route, for both payload versions, with core's
/// known-answer tokens.
#[cfg(test)]
mod receipt_tests {
    use super::*;
    use crate::api::Client;
    use crate::commands::receipt::{self, tests as r};

    const BUCKET: &str = "00000005-0000-0006-0000-000700000008";

    fn success(fields: Value) -> String {
        let mut o = json!({"tag": "ConsumeSuccess", "coConsumed": {"tokens": 3}, "coRemaining": {"tokens": 7}});
        o.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        o.to_string()
    }

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn consume_with_a_nonce_prints_a_receipt_that_verify_receipt_accepts() {
        let cases = [
            // A core signing v2, sending both names during the overlap.
            (r::KNOWN_V2, json!({"coReceipt": r::KNOWN_V2, "coProofToken": r::KNOWN_V2}), "receipt-public-key", 2),
            // A core signing v1 with the new names.
            (r::KNOWN_V1, json!({"coReceipt": r::KNOWN_V1, "coProofToken": r::KNOWN_V1}), "receipt-public-key", 1),
            // A core from before the rename: old field, old key route only.
            (r::KNOWN_V1, json!({"coProofToken": r::KNOWN_V1}), "proof-public-key", 1),
        ];
        for (token, fields, key_route, version) in cases {
            let (core, seen) = r::fake_core(
                vec![
                    ("POST", format!("/buckets/{BUCKET}/consume"), 200, success(fields)),
                    ("GET", format!("/tenants/{}/{key_route}", r::TENANT), 200, r::key_body()),
                ],
                if key_route == "proof-public-key" { 3 } else { 2 },
            );
            let client = Client::new(core.clone(), "bk_test".into());
            let args = flags(&[("bucket-id", BUCKET), ("dimension", "tokens"), ("amount", "3"), ("nonce", "rp-nonce-1")]);
            let (id, outcome, _) = execute(&client, &args, None).unwrap();
            let (line, body) = seen.recv().unwrap();
            assert_eq!(line, format!("POST /buckets/{BUCKET}/consume"));
            assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["crNonce"], "rp-nonce-1");

            let printed = format_outcome(&id, &outcome);
            let receipt_line = printed.lines().find_map(|l| l.trim().strip_prefix("receipt: ")).unwrap();
            assert_eq!(receipt_line, token);

            let out = receipt::text(&flags(&[("receipt", receipt_line), ("core", &core), ("nonce", "rp-nonce-1")]))
                .unwrap();
            assert!(out.contains(&format!("payload version {version}")), "{out}");
            assert!(out.contains(key_route), "{out}");
        }
    }

    #[test]
    fn consume_without_a_nonce_sends_null_and_prints_no_receipt() {
        let (core, seen) = r::fake_core(
            vec![("POST", format!("/buckets/{BUCKET}/consume"), 200, success(json!({"coReceipt": null})))],
            1,
        );
        let client = Client::new(core, "bk_test".into());
        let args = flags(&[("bucket-id", BUCKET), ("dimension", "tokens"), ("amount", "3")]);
        let (id, outcome, _) = execute(&client, &args, None).unwrap();
        let (_, body) = seen.recv().unwrap();
        assert!(serde_json::from_str::<Value>(&body).unwrap()["crNonce"].is_null());
        assert!(!format_outcome(&id, &outcome).contains("receipt"));
    }
}

#[cfg(test)]
mod overrun_tests {
    use super::format_outcome;
    use serde_json::json;

    #[test]
    fn a_commit_that_booked_overrun_says_so() {
        let o = json!({"tag": "ConsumeSuccess", "coConsumed": {"usd": 35}, "coRemaining": {"usd": 5}, "coOverrun": {"usd": 20}});
        let text = format_outcome("b", &o);
        assert!(text.contains("\n  overrun: {\"usd\":20} (used past the line: recorded, not charged)"), "{text}");
        let none = json!({"tag": "ConsumeSuccess", "coConsumed": {"usd": 3}, "coRemaining": {"usd": 7}});
        assert!(!format_outcome("b", &none).contains("overrun"));
    }
}
