//! Claim reservations: a hold across several
//! buckets, committed or released later. `claim-reservation` (also spelled
//! `claim-reservations`) with an action:
//!
//! - `list` (default) GET    /claim-reservations[?status=&bucket_id=&limit=&offset=]
//! - `get`            GET    /claim-reservations/:id
//! - `create`         POST   /claim-reservations             (ClaimReserveReq)
//! - `commit`         POST   /claim-reservations/:id/commit  (ClaimCommitReq, optional)
//! - `release`        DELETE /claim-reservations/:id         (alias `cancel`)
//!
//! `commit --amounts <bucket>:<dim>=<n>,...` books less than the hold
//! (`ccqTargets`): the rest of each hold is
//! released in the same transaction. Without `--amounts` no body is sent and
//! everything held is booked. The rules (a held bucket at most once, a held
//! dimension, not above the hold) are buckette-core's; this only parses the
//! flag, and prints core's refusal as it comes.
//!
//! `execute` returns a `reservations::Answer` and prints nothing, so the MCP
//! tool reuses it.

use crate::api::Client;
use crate::args;
use crate::commands::consume;
use crate::commands::reservations::{self, Answer};
use crate::error::CliError;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

pub const COMMANDS: [&str; 2] = ["claim-reservation", "claim-reservations"];

pub fn run(client: &Client, args: &HashMap<String, String>) -> Result<(), CliError> {
    let answer = execute(client, args)?;
    println!("{}", reservations::render(&answer, args)?);
    match answer.refused {
        Some(why) => Err(CliError::Shortfall(why)),
        None => Ok(()),
    }
}

pub fn execute(client: &Client, args: &HashMap<String, String>) -> Result<Answer, CliError> {
    match args::value(args, "action").unwrap_or("list") {
        "list" => list(client, args),
        "get" | "show" => get(client, args),
        "create" | "reserve" => create(client, args),
        "commit" => commit(client, args),
        "release" | "cancel" => release(client, args),
        other => Err(CliError::Usage(format!(
            "claim-reservation takes list (default), get, create, commit or release (got '{other}')"
        ))),
    }
}

fn list(client: &Client, args: &HashMap<String, String>) -> Result<Answer, CliError> {
    let mut q: Vec<(String, String)> = Vec::new();
    for (flag, param) in [("status", "status"), ("bucket-id", "bucket_id"), ("limit", "limit"), ("offset", "offset")] {
        if let Some(v) = args::value(args, flag) {
            q.push((param.into(), v.to_string()));
        }
    }
    let path = if q.is_empty() {
        "/claim-reservations".to_string()
    } else {
        format!("/claim-reservations?{}", q.iter().map(|(k, v)| format!("{k}={}", encode(v))).collect::<Vec<_>>().join("&"))
    };
    let rows = client.get(&path)?;
    let list = rows.as_array().cloned().unwrap_or_default();
    let which = args::value(args, "status").map(|s| format!("{s} ")).unwrap_or_default();
    let text = if list.is_empty() {
        format!("no {which}claim reservations")
    } else {
        let mut lines = vec![format!("{} {which}claim reservation(s)", list.len())];
        lines.extend(list.iter().map(reservation_lines));
        lines.join("\n")
    };
    Ok(Answer { text, json: rows, refused: None })
}

fn get(client: &Client, args: &HashMap<String, String>) -> Result<Answer, CliError> {
    let id = reservation_id(args, "get")?;
    let r = client.get(&format!("/claim-reservations/{id}")).map_err(|e| not_active(e, &id))?;
    Ok(Answer { text: format!("claim reservation\n{}", reservation_lines(&r)), json: r, refused: None })
}

fn create(client: &Client, args: &HashMap<String, String>) -> Result<Answer, CliError> {
    let targets = targets(args, "targets")?.ok_or_else(|| {
        CliError::Usage("claim-reservation create needs --targets '<bucket>:<dim>=<n>,...' (or a JSON array of {ctBucketId, ctAmounts})".into())
    })?;
    let mut body = Map::new();
    body.insert("clrrTargets".into(), targets);
    body.insert("clrrStrategy".into(), strategy(args)?);
    body.insert("clrrMode".into(), consume::parse_mode(args)?);
    for (flag, field) in [("class", "clrrClass"), ("transaction-id", "clrrTransactionId"), ("nonce", "clrrNonce")] {
        if let Some(v) = args.get(flag) {
            if v.is_empty() {
                return Err(CliError::Usage(format!("--{flag} must not be empty")));
            }
            body.insert(field.into(), Value::String(v.clone()));
        }
    }
    if let Some(m) = reservations::metadata(args)? {
        body.insert("clrrMetadata".into(), m);
    }
    if let Some(t) = expires_at(args)? {
        body.insert("clrrExpiresAt".into(), Value::String(t));
    }
    let outcome = client.post("/claim-reservations", &Value::Object(body)).map_err(never_fits)?;
    let (text, refused) = match outcome.get("tag").and_then(Value::as_str) {
        Some("ClaimReserveSuccess") => {
            let r = outcome.get("crsReservation").unwrap_or(&Value::Null);
            let mut text = format!("claim reservation: held\n{}", reservation_lines(r));
            if let Some(t) = outcome.get("crsCommitToken").and_then(Value::as_str) {
                text.push_str(&format!("\n  commit token: {t}"));
            }
            (text, None)
        }
        Some("ClaimReserveShortfall") => {
            let lines = shortfall_lines(outcome.get("crsShortfalls"));
            (
                format!("claim reservation refused (not enough available), nothing is held\n{lines}"),
                Some(format!("claim reservation refused, nothing is held: {}", lines.trim())),
            )
        }
        Some("ClaimReservePending") => (
            format!(
                "claim reservation pending (queued until it fits)\n  pending id: {}\n  priority: {}\n  auto-reserve: {}\n  expires at: {}",
                field(&outcome, "crpPendingId"),
                field(&outcome, "crpPriority"),
                field(&outcome, "crpAutoReserve"),
                field(&outcome, "crpExpiresAt"),
            ),
            None,
        ),
        _ => (format!("unrecognized claim reservation outcome: {outcome}"), None),
    };
    Ok(Answer { text, json: outcome, refused })
}

fn commit(client: &Client, args: &HashMap<String, String>) -> Result<Answer, CliError> {
    let id = reservation_id(args, "commit")?;
    let path = format!("/claim-reservations/{id}/commit");
    let partial = targets(args, "amounts")?;
    let outcome = match &partial {
        Some(t) => client.post(&path, &json!({ "ccqTargets": t })),
        None => client.post_empty(&path),
    }
    .map_err(|e| not_active(e, &id))?;
    let mut lines = vec![format!(
        "claim reservation {id}: committed{}",
        if partial.is_some() {
            " (what --amounts names; the rest of each hold is released)"
        } else {
            " (everything held)"
        }
    )];
    match outcome.get("tag").and_then(Value::as_str) {
        Some("ClaimSuccess") => {
            for g in outcome.get("cloGrants").and_then(Value::as_array).into_iter().flatten() {
                lines.push(format!("  bucket {}", g.get("cgBucketId").and_then(Value::as_str).unwrap_or("?")));
                lines.push(format!("    booked: {}", field(g, "cgConsumed")));
                lines.push(format!("    remaining: {}", field(g, "cgRemaining")));
            }
            if let Some(r) = outcome.get("cloReceipt").and_then(Value::as_str) {
                lines.push(format!("  receipt: {r}"));
            }
        }
        _ => lines.push(format!("  unrecognized commit outcome: {outcome}")),
    }
    Ok(Answer { text: lines.join("\n"), json: outcome, refused: None })
}

fn release(client: &Client, args: &HashMap<String, String>) -> Result<Answer, CliError> {
    let id = reservation_id(args, "release")?;
    client
        .delete_no_content(&format!("/claim-reservations/{id}"))
        .map_err(|e| not_active(e, &id))?;
    Ok(Answer {
        text: format!("claim reservation {id}: released (nothing booked, every hold is available again)"),
        json: json!({ "released": id }),
        refused: None,
    })
}

// ─── arguments ───────────────────────────────────────────────────────────────

/// Per-bucket amounts, as `ClaimTarget`s (`[{ctBucketId, ctAmounts}]`), from
/// `--<flag>`: `<bucket>:<dim>=<n>` entries separated by commas (one bucket
/// may appear on several, one per dimension), a JSON array of targets (sent
/// as written), or a JSON object `{"<bucket>": {"<dim>": <n>}}`. `None` when
/// the flag is absent. Only the syntax is checked here: which buckets and
/// amounts a request may name is buckette-core's to say.
pub fn targets(args: &HashMap<String, String>, flag: &str) -> Result<Option<Value>, CliError> {
    let Some(raw) = args::value(args, flag) else { return Ok(None) };
    let raw = raw.trim();
    let usage = |why: String| CliError::Usage(format!("--{flag}: {why}"));
    if raw.starts_with('[') {
        let v: Value = serde_json::from_str(raw).map_err(|e| usage(format!("not a JSON array: {e}")))?;
        if v.as_array().is_some_and(|a| a.is_empty()) {
            return Err(usage("names no bucket".into()));
        }
        return Ok(Some(v));
    }
    let mut out: Vec<(String, Map<String, Value>)> = Vec::new();
    let mut add = |bucket: &str, dim: &str, n: Value| -> Result<(), CliError> {
        if bucket.is_empty() || dim.is_empty() {
            return Err(usage(format!("'{bucket}:{dim}' needs a bucket and a dimension")));
        }
        let i = match out.iter().position(|(b, _)| b == bucket) {
            Some(i) => i,
            None => {
                out.push((bucket.to_string(), Map::new()));
                out.len() - 1
            }
        };
        if out[i].1.insert(dim.to_string(), n).is_some() {
            return Err(usage(format!("{bucket}:{dim} is given twice")));
        }
        Ok(())
    };
    if raw.starts_with('{') {
        let v: Value = serde_json::from_str(raw).map_err(|e| usage(format!("not a JSON object: {e}")))?;
        for (bucket, amounts) in v.as_object().into_iter().flatten() {
            let amounts = amounts
                .as_object()
                .ok_or_else(|| usage(format!("the amounts for {bucket} must be an object of <dim>: <n>")))?;
            for (dim, n) in amounts {
                if !n.is_number() {
                    return Err(usage(format!("the amount for {bucket}:{dim} must be a number")));
                }
                add(bucket, dim, n.clone())?;
            }
        }
    } else {
        for entry in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (bucket, rest) = entry
                .split_once(':')
                .ok_or_else(|| usage(format!("'{entry}' is not <bucket>:<dim>=<n>")))?;
            let (dim, n) = rest
                .split_once('=')
                .ok_or_else(|| usage(format!("'{entry}' is not <bucket>:<dim>=<n>")))?;
            let n = reservations::number(n.trim(), &format!("--{flag}"))?;
            add(bucket.trim(), dim.trim(), Value::Number(n))?;
        }
    }
    if out.is_empty() {
        return Err(usage("names no bucket".into()));
    }
    Ok(Some(Value::Array(
        out.into_iter().map(|(b, a)| json!({ "ctBucketId": b, "ctAmounts": a })).collect(),
    )))
}

/// `--strategy all-of` (default) or `first-of`, with `--pick in-order`
/// (default), `most-available` or `round-robin` for first-of.
fn strategy(args: &HashMap<String, String>) -> Result<Value, CliError> {
    let pick = args::value(args, "pick");
    match args::value(args, "strategy").unwrap_or("all-of") {
        "all-of" | "AllOf" => match pick {
            None => Ok(json!({ "tag": "AllOf" })),
            Some(_) => Err(CliError::Usage("--pick goes with --strategy first-of".into())),
        },
        "first-of" | "FirstOf" => {
            let policy = match pick.unwrap_or("in-order") {
                "in-order" => "PickInOrder",
                "most-available" => "PickMostAvailable",
                "round-robin" => "PickRoundRobin",
                other => {
                    return Err(CliError::Usage(format!(
                        "--pick must be in-order, most-available or round-robin (got '{other}')"
                    )))
                }
            };
            Ok(json!({ "tag": "FirstOf", "contents": policy }))
        }
        other => Err(CliError::Usage(format!("--strategy must be all-of or first-of (got '{other}')"))),
    }
}

/// `--expires-in <secs>` or `--expires-at <ISO-8601>`: what bounds the
/// commit token (`clrrExpiresAt`); an active claim reservation is never
/// released by a sweep.
fn expires_at(args: &HashMap<String, String>) -> Result<Option<String>, CliError> {
    match (args::value(args, "expires-in"), args::value(args, "expires-at")) {
        (Some(_), Some(_)) => Err(CliError::Usage("--expires-in and --expires-at are mutually exclusive".into())),
        (Some(secs), None) => {
            let secs: u64 = secs
                .parse()
                .map_err(|_| CliError::Usage("--expires-in must be a whole number of seconds".into()))?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| CliError::Usage("this machine's clock is before 1970".into()))?
                .as_secs();
            Ok(Some(reservations::iso8601(now + secs)))
        }
        (None, Some(t)) => Ok(Some(t.to_string())),
        (None, None) => Ok(None),
    }
}

fn reservation_id(args: &HashMap<String, String>, action: &str) -> Result<String, CliError> {
    args::value(args, "claim-reservation-id").map(str::to_string).ok_or_else(|| {
        CliError::Usage(format!(
            "claim-reservation {action} needs the claim reservation's id (crId): `claim-reservation {action} <crId>` or --claim-reservation-id"
        ))
    })
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

// ─── output ──────────────────────────────────────────────────────────────────

/// Not active (already committed or released) or not found: exit 6, as
/// for a single-bucket reservation, so a settling script stops retrying.
fn not_active(e: CliError, id: &str) -> CliError {
    match e {
        CliError::Api(m) if m.contains("claim reservation is not active") => CliError::NotActive(format!(
            "claim reservation {id} is not active: it was already committed or released. Nothing was changed. ({m})"
        )),
        CliError::Api(m) if m.contains("claim reservation not found") => CliError::NotActive(format!(
            "claim reservation {id} not found (wrong id, or another tenant's). Nothing was changed. ({m})"
        )),
        e => e,
    }
}

/// `422 claim_never_fits`: a target asks more than its bucket can ever pay
/// at once (its maximum; plus the credit line for a MeteredOverage
/// dimension), so core refused the claim reservation at submission and
/// queued nothing. Still exit 2, with one line per dimension beyond reach
/// ahead of core's answer.
fn never_fits(e: CliError) -> CliError {
    match e {
        CliError::Api(m) if m.contains("\"claim_never_fits\"") => {
            let body = m.split_once(": ").map(|(_, b)| b).unwrap_or("");
            let lines: Vec<String> = serde_json::from_str::<Value>(body)
                .ok()
                .and_then(|v| v.pointer("/errDetails/never_fits").and_then(Value::as_array).cloned())
                .unwrap_or_default()
                .iter()
                .map(|b| {
                    format!(
                        "  {}: {} asked, at most {} can ever be paid at once",
                        b.get("bucket_id").and_then(Value::as_str).unwrap_or("?"),
                        format!("{} {}", b.get("requested").cloned().unwrap_or(Value::Null),
                                b.get("dimension").and_then(Value::as_str).unwrap_or("?")),
                        b.get("maximum").cloned().unwrap_or(Value::Null),
                    )
                })
                .collect();
            CliError::Api(format!(
                "claim reservation refused: it can never fit, waiting would not help, nothing is held or queued. \
                 Ask for less, or raise the bucket's maximum.\n{}\n({m})",
                lines.join("\n")
            ))
        }
        e => e,
    }
}

fn reservation_lines(r: &Value) -> String {
    let strategy = match r.get("crStrategy") {
        Some(s) if s.get("tag").and_then(Value::as_str) == Some("FirstOf") => {
            format!("FirstOf ({})", s.get("contents").and_then(Value::as_str).unwrap_or("?"))
        }
        Some(s) => s.get("tag").and_then(Value::as_str).unwrap_or("?").to_string(),
        None => "?".into(),
    };
    let mut lines = vec![
        format!("  claim reservation id: {}", r.get("crId").and_then(Value::as_str).unwrap_or("?")),
        format!("  status: {}", r.get("crStatus").and_then(Value::as_str).unwrap_or("?")),
        format!("  strategy: {strategy}"),
    ];
    for g in r.get("crGrants").and_then(Value::as_array).into_iter().flatten() {
        lines.push(format!(
            "  holds on {}: {}",
            g.get("crgBucketId").and_then(Value::as_str).unwrap_or("?"),
            field(g, "crgAmounts")
        ));
    }
    if let Some(t) = r.get("crExpiresAt").and_then(Value::as_str) {
        lines.push(format!("  commit token expires at: {t}"));
    }
    if let Some(tx) = r.get("crTransactionId").and_then(Value::as_str) {
        lines.push(format!("  transaction id: {tx}"));
    }
    if let Some(m) = r.get("crHoldMetadata").filter(|m| !m.is_null()) {
        lines.push(format!("  metadata: {m}"));
    }
    if let Some(v) = r.get("crValue").filter(|v| !v.is_null()) {
        lines.push(format!("  value: {v}"));
    }
    lines.join("\n")
}

fn shortfall_lines(s: Option<&Value>) -> String {
    let mut lines = Vec::new();
    for b in s.and_then(Value::as_array).into_iter().flatten() {
        lines.push(format!(
            "  bucket {} ({}): shortfall {}, available {}",
            b.get("cbsBucketId").and_then(Value::as_str).unwrap_or("?"),
            b.get("cbsStatus").and_then(Value::as_str).unwrap_or("?"),
            field(b, "cbsShortfall"),
            field(b, "cbsAvailable"),
        ));
        if let Some(p) = b.get("cbsProtection").filter(|p| !p.is_null()) {
            lines.push(format!("    class protection: {p}"));
        }
    }
    lines.join("\n")
}

fn field(v: &Value, k: &str) -> String {
    v.get(k).map(Value::to_string).unwrap_or_else(|| "null".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::receipt::tests as r;

    const B1: &str = "00000001-0000-0000-0000-000000000001";
    const B2: &str = "00000002-0000-0000-0000-000000000002";
    const CR: &str = "0000000c-0000-0000-0000-00000000000c";

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn body(seen: &r::Seen) -> (String, Value) {
        let (line, body) = seen.recv().unwrap();
        (line, if body.is_empty() { Value::Null } else { serde_json::from_str(&body).unwrap() })
    }

    #[test]
    fn targets_parse_pairs_json_arrays_and_objects() {
        let f = |v: &str| targets(&flags(&[("amounts", v)]), "amounts");
        assert_eq!(
            f(&format!("{B1}:tokens=1234, {B1}:usd=2.5,{B2}:tokens=0")).unwrap(),
            Some(json!([
                {"ctBucketId": B1, "ctAmounts": {"tokens": 1234, "usd": 2.5}},
                {"ctBucketId": B2, "ctAmounts": {"tokens": 0}}
            ]))
        );
        assert_eq!(
            f(&format!("{{\"{B2}\": {{\"tokens\": 7}}}}")).unwrap(),
            Some(json!([{"ctBucketId": B2, "ctAmounts": {"tokens": 7}}]))
        );
        // A JSON array is sent as written: core says what is wrong with it.
        let arr = format!("[{{\"ctBucketId\":\"{B1}\",\"ctAmounts\":{{\"t\":1}}}},{{\"ctBucketId\":\"{B1}\",\"ctAmounts\":{{}}}}]");
        assert_eq!(f(&arr).unwrap(), Some(serde_json::from_str(&arr).unwrap()));
        assert_eq!(targets(&flags(&[]), "amounts").unwrap(), None);
        for bad in ["tokens=5", "b:tokens", "b:tokens=x", "b:tokens=-1", ":t=1", "b:=1", "b:t=1,b:t=2", ",", "[]", "{\"b\": 3}"] {
            assert!(f(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn commit_with_amounts_sends_ccq_targets_and_prints_what_was_booked() {
        let ok = json!({"tag": "ClaimSuccess", "cloReceipt": null, "cloCorrelationId": CR, "cloGrants": [
            {"cgBucketId": B1, "cgConsumed": {"tokens": 1234}, "cgRemaining": {"tokens": 98766}},
            {"cgBucketId": B2, "cgConsumed": {"tokens": 1234}, "cgRemaining": {"tokens": 5}}]});
        let path = format!("/claim-reservations/{CR}/commit");
        let (core, seen) = r::fake_core(vec![("POST", path.clone(), 200, ok.to_string())], 2);
        let client = Client::new(core, "k".into());
        let a = execute(
            &client,
            &flags(&[("action", "commit"), ("claim-reservation-id", CR), ("amounts", &format!("{B1}:tokens=1234,{B2}:tokens=1234"))]),
        )
        .unwrap();
        let (line, b) = body(&seen);
        assert_eq!(line, format!("POST {path}"));
        assert_eq!(
            b,
            json!({"ccqTargets": [
                {"ctBucketId": B1, "ctAmounts": {"tokens": 1234}},
                {"ctBucketId": B2, "ctAmounts": {"tokens": 1234}}]})
        );
        assert!(a.text.contains("the rest of each hold is released"), "{}", a.text);
        assert!(a.text.contains(&format!("bucket {B2}\n    booked: {{\"tokens\":1234}}")), "{}", a.text);
        assert_eq!(a.json, ok);

        // No --amounts: no body at all, everything held is booked.
        let a = execute(&client, &flags(&[("action", "commit"), ("claim-reservation-id", CR)])).unwrap();
        assert_eq!(body(&seen), (format!("POST {path}"), Value::Null));
        assert!(a.text.contains("(everything held)"), "{}", a.text);
    }

    #[test]
    fn a_refused_or_settled_commit_is_core_s_answer() {
        let (core, _seen) = r::fake_core(
            vec![
                ("POST", format!("/claim-reservations/{CR}/commit"), 400,
                 "{\"error\":\"invalid_operation\",\"message\":\"claim reservation is not active\"}".into()),
                ("DELETE", format!("/claim-reservations/{CR}"), 404,
                 "{\"error\":\"not_found\",\"message\":\"claim reservation not found\"}".into()),
            ],
            3,
        );
        let client = Client::new(core, "k".into());
        let e = execute(&client, &flags(&[("action", "commit"), ("claim-reservation-id", CR)])).err().unwrap();
        assert_eq!(e.exit_code(), 6);
        let e = execute(&client, &flags(&[("action", "release"), ("claim-reservation-id", CR)])).err().unwrap();
        assert_eq!(e.exit_code(), 6);
        // Any other refusal (above the hold, a bucket not held) is printed as core gives it: exit 2.
        let e = execute(&client, &flags(&[("action", "commit"), ("claim-reservation-id", "x"), ("amounts", "b:t=1")]))
            .err()
            .unwrap();
        assert_eq!(e.exit_code(), 2);
        let e = execute(&client, &flags(&[("action", "commit")])).err().unwrap();
        assert_eq!(e.exit_code(), 1);
    }

    #[test]
    fn create_sends_targets_strategy_and_mode_and_a_shortfall_is_a_refusal() {
        let held = json!({"tag": "ClaimReserveSuccess", "crsCommitToken": null, "crsReservation": {
            "crId": CR, "crStatus": "active", "crStrategy": {"tag": "AllOf"}, "crCreatedAt": "2026-11-28T00:00:00Z",
            "crExpiresAt": null, "crTransactionId": "tx", "crValue": null, "crHoldMetadata": {"job": "j1"},
            "crGrants": [{"crgBucketId": B1, "crgAmounts": {"tokens": 5000}}, {"crgBucketId": B2, "crgAmounts": {"tokens": 5000}}]}});
        let short = json!({"tag": "ClaimReserveShortfall", "crsShortfalls": [{"cbsBucketId": B2, "cbsStatus": "Active",
            "cbsShortfall": {"tokens": 10}, "cbsAvailable": {"tokens": 4990}, "cbsProtection": null}]});
        let (core, seen) = r::fake_core(vec![("POST", "/claim-reservations".into(), 200, held.to_string())], 1);
        let a = execute(
            &Client::new(core, "k".into()),
            &flags(&[("action", "create"), ("targets", &format!("{B1}:tokens=5000,{B2}:tokens=5000")),
                     ("transaction-id", "tx"), ("metadata", "job=j1")]),
        )
        .unwrap();
        let (_, b) = body(&seen);
        assert_eq!(b["clrrStrategy"], json!({"tag": "AllOf"}));
        assert_eq!(b["clrrMode"], json!({"tag": "Strict"}));
        assert_eq!(b["clrrTransactionId"], "tx");
        assert_eq!(b["clrrMetadata"], json!({"job": "j1"}));
        assert_eq!(b["clrrTargets"][1], json!({"ctBucketId": B2, "ctAmounts": {"tokens": 5000}}));
        assert!(a.refused.is_none());
        assert!(a.text.contains(&format!("holds on {B2}: {{\"tokens\":5000}}")), "{}", a.text);

        let (core, seen) = r::fake_core(vec![("POST", "/claim-reservations".into(), 200, short.to_string())], 1);
        let a = execute(
            &Client::new(core, "k".into()),
            &flags(&[("action", "create"), ("targets", &format!("{B1}:tokens=1")), ("strategy", "first-of"), ("pick", "most-available")]),
        )
        .unwrap();
        assert_eq!(body(&seen).1["clrrStrategy"], json!({"tag": "FirstOf", "contents": "PickMostAvailable"}));
        assert!(a.refused.unwrap().contains("shortfall {\"tokens\":10}"));
    }

    #[test]
    fn create_names_the_target_that_can_never_fit() {
        let refusal = json!({"errCode": "claim_never_fits", "errMessage": "The claim asks bucket b for 5000 gpu_sec",
            "errDetails": {"strategy": "all_of", "never_fits": [{"bucket_id": B1, "dimension": "gpu_sec", "requested": 5000, "maximum": 3600}]}});
        let (core, _seen) = r::fake_core(vec![("POST", "/claim-reservations".into(), 422, refusal.to_string())], 1);
        let e = execute(
            &Client::new(core, "k".into()),
            &flags(&[("action", "create"), ("targets", &format!("{B1}:gpu_sec=5000")), ("mode", "async"), ("async-timeout", "60")]),
        )
        .err()
        .unwrap();
        let m = e.to_string();
        assert_eq!(e.exit_code(), 2, "{m}");
        assert!(m.contains("can never fit"), "{m}");
        assert!(m.contains(&format!("{B1}: 5000 gpu_sec asked, at most 3600")), "{m}");
    }

    #[test]
    fn list_sends_only_the_filters_given_and_get_reads_one() {
        let one = json!({"crId": CR, "crStatus": "committed", "crStrategy": {"tag": "FirstOf", "contents": "PickInOrder"},
            "crGrants": [{"crgBucketId": B1, "crgAmounts": {"t": 1}}]});
        let (core, seen) = r::fake_core(
            vec![
                ("GET", "/claim-reservations".into(), 200, "[]".into()),
                ("GET", format!("/claim-reservations?status=active&bucket_id={B1}&limit=5"), 200, format!("[{one}]")),
                ("GET", format!("/claim-reservations/{CR}"), 200, one.to_string()),
            ],
            3,
        );
        let client = Client::new(core, "k".into());
        let a = execute(&client, &flags(&[])).unwrap();
        assert_eq!(body(&seen).0, "GET /claim-reservations");
        assert_eq!(a.text, "no claim reservations");
        let a = execute(&client, &flags(&[("action", "list"), ("status", "active"), ("bucket-id", B1), ("limit", "5")])).unwrap();
        assert!(a.text.contains("1 active claim reservation(s)"), "{}", a.text);
        body(&seen);
        let a = execute(&client, &flags(&[("action", "get"), ("claim-reservation-id", CR)])).unwrap();
        assert_eq!(body(&seen).0, format!("GET /claim-reservations/{CR}"));
        assert!(a.text.contains("strategy: FirstOf (PickInOrder)") && a.text.contains("status: committed"), "{}", a.text);
        assert!(execute(&client, &flags(&[("action", "shrink")])).is_err());
    }
}
