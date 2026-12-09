//! The reservation lifecycle: `reserve`,
//! `reservations`, `commit`, `release` (alias `cancel`), `refresh`, `grow`
//! (also spelled `reservations grow`), and the
//! two read-only questions asked before holding anything, `check` and
//! `eta`. They are the building blocks of a pacer (`buckette-cli pace`):
//! hold an estimate as a consume class, refresh the hold
//! while the work runs, settle it with the actual amount and a label of
//! what did the work (`crqMetadata`), release it when the work is dropped.
//!
//! Each command is one buckette-core call:
//!
//! - `reserve`      POST   /buckets/:id/reservations              (ReserveReq)
//! - `reservations` GET    /buckets/:id/reservations[/:rid]       (every page, or one)
//! - `commit`       POST   /buckets/:id/reservations/:rid/commit  (CommitReq)
//! - `release`      DELETE /buckets/:id/reservations/:rid         (`cancel`, and `release` alone)
//!                  POST   /buckets/:id/reservations/:rid/release (`release --outcome`, ReleaseReservationReq)
//! - `refresh`      POST   /buckets/:id/reservations/:rid/refresh (RefreshReservationReq)
//! - `grow`         POST   /buckets/:id/reservations/:rid/grow    (GrowReservationReq)
//! - `check`        POST   /buckets/:id/check                     (ConsumeRequest)
//! - `eta`          POST   /buckets/:id/eta                       (EtaRequest)
//!
//! `execute` returns an `Answer` (text, the server's JSON, and whether the
//! answer is a refusal) and prints nothing, so the MCP tools reuse it and
//! decide for themselves how to render it.

use crate::api::Client;
use crate::args;
use crate::commands::consume;
use crate::error::CliError;
use serde_json::{json, Map, Number, Value};
use std::collections::HashMap;

pub const COMMANDS: [&str; 9] = ["reserve", "reservations", "commit", "release", "cancel", "refresh", "grow", "check", "eta"];

pub struct Answer {
    pub text: String,
    /// What buckette-core answered (for `release`, which answers 204, a
    /// small object naming what was released).
    pub json: Value,
    /// `Some(why)` when the answer is a refusal the caller must not mistake
    /// for success: a reserve shortfall, or a check that would be refused.
    pub refused: Option<String>,
}

pub fn run(command: &str, client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    let answer = execute(command, client, args, bucket_id)?;
    println!("{}", render(&answer, args)?);
    match answer.refused {
        Some(why) => Err(CliError::Shortfall(why)),
        None => Ok(()),
    }
}

/// The answer as text, or as the server's JSON on one line with
/// `--format json` (or `--json <anything but false>`).
pub fn render(answer: &Answer, args: &HashMap<String, String>) -> Result<String, CliError> {
    let json_out = if args.contains_key("json") {
        args::value(args, "json") != Some("false")
    } else {
        match args::value(args, "format").unwrap_or("text") {
            "text" => false,
            "json" => true,
            other => return Err(CliError::Usage(format!("--format must be text or json (got '{other}')"))),
        }
    };
    Ok(if json_out { answer.json.to_string() } else { answer.text.clone() })
}

pub fn execute(
    command: &str,
    client: &Client,
    args: &HashMap<String, String>,
    bucket_id: Option<String>,
) -> Result<Answer, CliError> {
    let bucket = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage(format!("{command} needs --bucket-id (or a bucket_id pinned in config)"))
    })?;
    match command {
        "reserve" => reserve(client, args, &bucket),
        // `buckette-cli reservations grow ...`: the word after the command
        // arrives as --action (main's sugar), so both spellings work.
        "reservations" if args::value(args, "action") == Some("grow") => grow(client, args, &bucket),
        "reservations" => match args::value(args, "action") {
            None => list(client, args, &bucket),
            Some(other) => Err(CliError::Usage(format!("reservations takes no '{other}' (only `reservations grow`)"))),
        },
        "grow" => grow(client, args, &bucket),
        "commit" => commit(client, args, &bucket),
        "release" | "cancel" => release(client, args, &bucket, command),
        "refresh" => refresh(client, args, &bucket),
        "check" => check(client, args, &bucket),
        "eta" => eta(client, args, &bucket),
        other => Err(CliError::Usage(format!("unknown reservation command '{other}'"))),
    }
}

fn reserve(client: &Client, args: &HashMap<String, String>, bucket: &str) -> Result<Answer, CliError> {
    let amounts = amounts(args)?.ok_or_else(|| {
        CliError::Usage("reserve needs --amounts '<dim>=<n>,...' (or --dimension <name> --amount <n>)".into())
    })?;
    let expires_at = match expiry(args, "reserve")? {
        Expiry::Unset | Expiry::Never => Value::Null,
        Expiry::At(t) => Value::String(t),
    };
    let body = json!({
        "rrvAmounts": amounts,
        "rrvMode": consume::parse_mode(args)?,
        "rrvExpiresAt": expires_at,
        "rrvTransactionId": non_empty(args, "transaction-id")?,
        "rrvClass": non_empty(args, "class")?,
        "rrvNonce": non_empty(args, "nonce")?,
    });
    let outcome = client.post(&format!("/buckets/{bucket}/reservations"), &body).map_err(|e| {
        match (&e, args::value(args, "transaction-id")) {
            (CliError::Api(m), Some(tx)) if crate::error::is_transaction_id_used(m) => CliError::Api(format!(
                "{m}\n  transaction id {tx} was already used by a reservation of this tenant (remembered 7 days); \
                 if an earlier reserve's answer was lost, find it with: buckette-cli reservations --bucket-id {bucket} --transaction-id {tx}"
            )),
            (CliError::Api(m), Some(tx)) if crate::error::is_idempotency_key_mismatch(m) => CliError::Api(format!(
                "{m}\n  transaction id {tx} was already used by this tenant for a different reserve (another bucket, amounts or class): \
                 use a new id"
            )),
            _ => e,
        }
    })?;
    let tag = outcome.get("tag").and_then(Value::as_str).unwrap_or("?");
    let (text, refused) = match tag {
        "ReserveSuccess" => {
            let r = outcome.get("rsReservation").unwrap_or(&Value::Null);
            let mut text = format!("bucket {bucket}: reserved\n{}", reservation_lines(r));
            if let Some(t) = outcome.get("rsCommitToken").and_then(Value::as_str) {
                text.push_str(&format!("\n  commit token: {t}"));
            }
            (text, None)
        }
        "ReserveShortfall" => {
            let shortfall = field(&outcome, "roShortfall");
            let available = field(&outcome, "roAvailable");
            let mut text = format!(
                "bucket {bucket}: reserve refused (not enough available)\n  shortfall: {shortfall}\n  available: {available}"
            );
            text.push_str(&protection_line(outcome.get("roProtection")));
            let mut why = format!("bucket {bucket}: reserve refused, shortfall {shortfall}, available {available}");
            if let Some(p) = outcome.get("roProtection").filter(|p| !p.is_null()) {
                why.push_str(&format!("; class protection {p}"));
            }
            (text, Some(why))
        }
        "ReservePending" => (
            format!(
                "bucket {bucket}: reserve pending (queued until it fits)\n  pending id: {}\n  shortfall: {}\n  expires at: {}\n  auto-reserve: {}",
                field(&outcome, "roPendingId"),
                field(&outcome, "roShortfall"),
                field(&outcome, "roExpiresAt"),
                field(&outcome, "roAutoReserve"),
            ),
            None,
        ),
        other => (format!("bucket {bucket}: unrecognized reserve outcome '{other}': {outcome}"), None),
    };
    Ok(Answer { text, json: outcome, refused })
}

/// The list: `--status` (active by default,
/// committed, cancelled, expired, released, all), `--api-key-id` (the
/// holder), `--metadata-filter key:value[;key:value]`. Without `--limit`
/// every page is read, following `X-Next-Cursor` (as the list was one
/// answer before it paged); with `--limit` one page, and its next cursor is
/// printed for `--cursor`. `--reservation-id` reads that one hold instead.
fn list(client: &Client, args: &HashMap<String, String>, bucket: &str) -> Result<Answer, CliError> {
    if let Some(rid) = args::value(args, "reservation-id") {
        let r = client
            .get(&format!("/buckets/{bucket}/reservations/{rid}"))
            .map_err(|e| match e {
                CliError::Api(m) if route_missing(&m) => CliError::Api(format!(
                    "{m}\n  this buckette-core cannot read one reservation (a release older than the reservations pass); list them instead"
                )),
                e => not_active(e, bucket, rid),
            })?;
        return Ok(Answer { text: format!("bucket {bucket}: reservation\n{}", reservation_lines(&r)), json: r, refused: None });
    }
    let query = list_query(args)?;
    let one_page = args::value(args, "limit").is_some();
    let mut rows: Vec<Value> = Vec::new();
    let mut cursor = args::value(args, "cursor").map(str::to_string);
    let next = loop {
        let mut q = query.clone();
        if let Some(c) = &cursor {
            q.push(("cursor".into(), c.clone()));
        }
        let (page, next) = client.get_with_header(&format!("/buckets/{bucket}/reservations{}", query_string(&q)), "X-Next-Cursor")?;
        rows.extend(page.as_array().cloned().unwrap_or_default());
        match next {
            Some(n) if !one_page => cursor = Some(n),
            other => break other,
        }
    };
    let tx = args::value(args, "transaction-id");
    let rows: Vec<Value> = rows
        .into_iter()
        .filter(|r| tx.is_none() || r.get("rvTransactionId").and_then(Value::as_str) == tx)
        .collect();
    let which = args::value(args, "status").unwrap_or("active");
    let which = if which == "all" { String::new() } else { format!("{which} ") };
    let mut text = if rows.is_empty() {
        match tx {
            Some(tx) => format!("bucket {bucket}: no {which}reservation with transaction id {tx}"),
            None => format!("bucket {bucket}: no {which}reservations"),
        }
    } else {
        let mut lines = vec![format!("bucket {bucket}: {} {which}reservation(s)", rows.len())];
        for r in &rows {
            lines.push(reservation_lines(r));
        }
        lines.join("\n")
    };
    if let Some(n) = &next {
        text.push_str(&format!("\n  more: --cursor {n}"));
    }
    let json = if one_page { json!({ "reservations": rows, "next_cursor": next }) } else { Value::Array(rows) };
    Ok(Answer { text, json, refused: None })
}

/// The list's query parameters from the flags, checked where the CLI can
/// say more than buckette-core's 400 would.
fn list_query(args: &HashMap<String, String>) -> Result<Vec<(String, String)>, CliError> {
    let mut q = Vec::new();
    if let Some(st) = args::value(args, "status") {
        if !["active", "committed", "cancelled", "expired", "released", "all"].contains(&st) {
            return Err(CliError::Usage(format!(
                "--status must be active, committed, cancelled, expired, released or all (got '{st}')"
            )));
        }
        q.push(("status".into(), st.to_string()));
    }
    if let Some(k) = args::value(args, "api-key-id") {
        q.push(("api_key_id".into(), k.to_string()));
    }
    if let Some(m) = args::value(args, "metadata-filter") {
        for pair in m.split(';').map(str::trim).filter(|p| !p.is_empty()) {
            match pair.split_once(':') {
                Some((k, _)) if !k.is_empty() => q.push(("metadata".into(), pair.to_string())),
                _ => {
                    return Err(CliError::Usage(format!(
                        "--metadata-filter is key:value, several separated by ';' (got '{pair}')"
                    )))
                }
            }
        }
    }
    let limit = match args::value(args, "limit") {
        Some(l) => match l.parse::<u32>() {
            Ok(n) if (1..=500).contains(&n) => n,
            _ => return Err(CliError::Usage(format!("--limit must be 1 to 500 (got '{l}')"))),
        },
        None => 500,
    };
    q.push(("limit".into(), limit.to_string()));
    Ok(q)
}

/// `?k=v&...`, each part percent-encoded (a metadata value is the caller's).
fn query_string(q: &[(String, String)]) -> String {
    if q.is_empty() {
        return String::new();
    }
    let enc = |s: &str| -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect()
    };
    format!("?{}", q.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&"))
}

fn commit(client: &Client, args: &HashMap<String, String>, bucket: &str) -> Result<Answer, CliError> {
    let rid = reservation_id(args, "commit")?;
    let mut body = Map::new();
    if let Some(a) = amounts(args)? {
        body.insert("crqAmounts".into(), a);
    }
    if let Some(m) = metadata(args)? {
        body.insert("crqMetadata".into(), m);
    }
    if let Some(dest) = non_empty(args, "transfer-to")? {
        body.insert("crqTransferTo".into(), Value::String(dest));
    }
    let outcome = client
        .post(&format!("/buckets/{bucket}/reservations/{rid}/commit"), &Value::Object(body.clone()))
        .map_err(|e| not_active(e, bucket, &rid))?;
    let mut text = format!(
        "reservation {rid}: committed{}\n{}",
        if body.contains_key("crqAmounts") { " (the rest of the hold is released)" } else { " (the full hold)" },
        consume::format_outcome(bucket, &outcome)
    );
    if let Some(m) = body.get("crqMetadata") {
        text.push_str(&format!("\n  metadata: {m} (in the bucket.consumed event)"));
    }
    if let Some(d) = body.get("crqTransferTo") {
        text.push_str(&format!("\n  transferred to: {}", d.as_str().unwrap_or("?")));
    }
    Ok(Answer { text, json: outcome, refused: None })
}

/// `cancel`, and `release` with neither `--outcome` nor `--metadata`: the
/// DELETE, status `cancelled` (the work was dropped). `release --outcome
/// <label> [--metadata ...]`: the release route, status `released`, nothing consumed either way, the outcome
/// and metadata kept on the hold and carried on
/// `bucket.reservation_released`. What frees a slot when the work is done.
fn release(client: &Client, args: &HashMap<String, String>, bucket: &str, command: &str) -> Result<Answer, CliError> {
    let rid = reservation_id(args, command)?;
    let outcome = non_empty(args, "outcome")?;
    let meta = metadata(args)?;
    if command == "cancel" && (outcome.is_some() || meta.is_some()) {
        return Err(CliError::Usage(
            "cancel takes no --outcome or --metadata (a cancel says the work was dropped); use release --outcome <label>".into(),
        ));
    }
    if outcome.is_some() || meta.is_some() {
        let body = json!({ "rlrOutcome": outcome, "rlrMetadata": meta });
        let r = client
            .post(&format!("/buckets/{bucket}/reservations/{rid}/release"), &body)
            .map_err(|e| match e {
                CliError::Api(m) if route_missing(&m) => CliError::Api(format!(
                    "{m}\n  this buckette-core has no release route (a release older than the reservations pass): \
                     `release` without --outcome cancels the hold instead"
                )),
                e => not_active(e, bucket, &rid),
            })?;
        return Ok(Answer {
            text: format!("reservation {rid}: released with an outcome (nothing consumed, the hold is available again)\n{}", reservation_lines(&r)),
            json: r,
            refused: None,
        });
    }
    client
        .delete_no_content(&format!("/buckets/{bucket}/reservations/{rid}"))
        .map_err(|e| not_active(e, bucket, &rid))?;
    Ok(Answer {
        text: format!("reservation {rid}: released (nothing consumed, the hold is available again)"),
        json: json!({ "released": rid, "bucket_id": bucket }),
        refused: None,
    })
}

fn refresh(client: &Client, args: &HashMap<String, String>, bucket: &str) -> Result<Answer, CliError> {
    let rid = reservation_id(args, "refresh")?;
    let expires_at = match expiry(args, "refresh")? {
        Expiry::Unset => {
            return Err(CliError::Usage(
                "refresh needs --expires-in <secs> or --expires-at <ISO-8601> (--expires-at none: never expires)".into(),
            ))
        }
        Expiry::Never => Value::Null,
        Expiry::At(t) => Value::String(t),
    };
    let r = client
        .post(&format!("/buckets/{bucket}/reservations/{rid}/refresh"), &json!({ "rfrExpiresAt": expires_at }))
        .map_err(|e| not_active(e, bucket, &rid))?;
    Ok(Answer { text: format!("reservation {rid}: refreshed\n{}", reservation_lines(&r)), json: r, refused: None })
}

/// Add to an active hold. Checked by buckette-core as a Strict reserve of
/// the added amounts under the hold's class; a shortfall is a refusal
/// (exit 1) with nothing added, like a reserve's.
fn grow(client: &Client, args: &HashMap<String, String>, bucket: &str) -> Result<Answer, CliError> {
    let rid = reservation_id(args, "grow")?;
    let amounts = amounts(args)?.ok_or_else(|| {
        CliError::Usage("grow needs --amounts '<dim>=<n>,...' (what to add to the hold)".into())
    })?;
    let body = json!({ "grqAmounts": amounts, "grqTransactionId": non_empty(args, "transaction-id")? });
    let outcome = client.post(&format!("/buckets/{bucket}/reservations/{rid}/grow"), &body).map_err(|e| match e {
        CliError::Api(m) if route_missing(&m) => CliError::Api(format!(
            "{m}\n  this buckette-core has no grow route (a release older than 2026-11-01): reserve the extra as a second hold"
        )),
        e => not_active(e, bucket, &rid),
    })?;
    let (text, refused) = match outcome.get("tag").and_then(Value::as_str) {
        Some("ReserveSuccess") => {
            let r = outcome.get("rsReservation").unwrap_or(&Value::Null);
            (format!("reservation {rid}: grown by {amounts}\n{}", reservation_lines(r)), None)
        }
        Some("ReserveShortfall") => {
            let shortfall = field(&outcome, "roShortfall");
            let available = field(&outcome, "roAvailable");
            let mut text = format!(
                "reservation {rid}: grow refused (not enough available), the hold is unchanged\n  shortfall: {shortfall}\n  available: {available}"
            );
            text.push_str(&protection_line(outcome.get("roProtection")));
            (text, Some(format!("reservation {rid}: grow refused, shortfall {shortfall}, available {available}")))
        }
        _ => (format!("reservation {rid}: unrecognized grow outcome: {outcome}"), None),
    };
    Ok(Answer { text, json: outcome, refused })
}

/// An HTTP 404 or 405 without a JSON error body: the route itself is
/// missing (an older buckette-core, whose router answers with an empty
/// body), not an unknown reservation or bucket (those carry one).
pub fn route_missing(m: &str) -> bool {
    (m.starts_with("HTTP 404") || m.starts_with("HTTP 405")) && !m.contains('{')
}

fn check(client: &Client, args: &HashMap<String, String>, bucket: &str) -> Result<Answer, CliError> {
    let amounts = amounts(args)?.ok_or_else(|| {
        CliError::Usage("check needs --amounts '<dim>=<n>,...' (or --dimension <name> --amount <n>)".into())
    })?;
    let body = json!({
        "crAmounts": amounts,
        "crMode": { "tag": "Strict" },
        "crClass": non_empty(args, "class")?,
    });
    let outcome = client.post(&format!("/buckets/{bucket}/check"), &body)?;
    let protection = protection_line(outcome.get("coProtection"));
    let (text, refused) = match outcome.get("tag").and_then(Value::as_str) {
        Some("ConsumeSuccess") => (
            format!(
                "bucket {bucket}: check passed, a consume of {amounts} would succeed now (nothing was consumed)\n  would remain: {}{protection}",
                field(&outcome, "coRemaining")
            ),
            None,
        ),
        Some("ConsumeShortfall") => {
            let text = format!(
                "bucket {bucket}: check refused, a consume of {amounts} would be refused now\n  shortfall: {}\n  available: {}{protection}\n  {}",
                field(&outcome, "coShortfall"),
                field(&outcome, "coAvailable"),
                consume::format_eta(outcome.get("coEta")),
            );
            let why = format!(
                "bucket {bucket}: a consume of {amounts} would be refused, shortfall {}; {}",
                field(&outcome, "coShortfall"),
                consume::format_eta(outcome.get("coEta"))
            );
            (text, Some(why))
        }
        _ => (format!("bucket {bucket}: unrecognized check outcome: {outcome}"), None),
    };
    Ok(Answer { text, json: outcome, refused })
}

fn eta(client: &Client, args: &HashMap<String, String>, bucket: &str) -> Result<Answer, CliError> {
    let amounts = amounts(args)?.ok_or_else(|| {
        CliError::Usage("eta needs --amounts '<dim>=<n>,...' (or --dimension <name> --amount <n>)".into())
    })?;
    let body = json!({ "etqAmounts": amounts, "etqClass": non_empty(args, "class")? });
    let eta = client.post(&format!("/buckets/{bucket}/eta"), &body)?;
    Ok(Answer {
        text: format!("bucket {bucket}: {} for {amounts} (a lower bound: assumes nothing else consumes meanwhile)", consume::format_eta(Some(&eta))),
        json: eta,
        refused: None,
    })
}

// ─── arguments ───────────────────────────────────────────────────────────────

/// The per-dimension amounts, from `--amounts` (`tokens=500,usd=2`, or the
/// JSON object `{"tokens": 500}`) or from `--dimension` with `--amount`.
/// Numbers are sent as written (`500` stays an integer). `None` when none
/// of the flags is given.
pub fn amounts(args: &HashMap<String, String>) -> Result<Option<Value>, CliError> {
    if let Some(raw) = args::value(args, "amounts") {
        let raw = raw.trim();
        let map: Map<String, Value> = if raw.starts_with('{') {
            let v: Value = serde_json::from_str(raw)
                .map_err(|e| CliError::Usage(format!("--amounts must be <dim>=<n>,... or a JSON object: {e}")))?;
            let m = v.as_object().cloned().unwrap_or_default();
            if let Some((k, _)) = m.iter().find(|(_, v)| !v.is_number()) {
                return Err(CliError::Usage(format!("--amounts: the amount for '{k}' must be a number")));
            }
            m
        } else {
            let mut m = Map::new();
            for pair in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                let (dim, n) = pair
                    .split_once('=')
                    .ok_or_else(|| CliError::Usage(format!("--amounts: '{pair}' is not <dim>=<n>")))?;
                m.insert(dim.trim().to_string(), Value::Number(number(n.trim(), "--amounts")?));
            }
            m
        };
        if map.is_empty() {
            return Err(CliError::Usage("--amounts names no dimension".into()));
        }
        return Ok(Some(Value::Object(map)));
    }
    match (args::value(args, "dimension"), args::value(args, "amount")) {
        (Some(d), Some(n)) => Ok(Some(json!({ d: Value::Number(number(n, "--amount")?) }))),
        (Some(_), None) => Err(CliError::Usage("--dimension needs --amount".into())),
        (None, Some(_)) => Err(CliError::Usage("--amount needs --dimension (or use --amounts <dim>=<n>)".into())),
        (None, None) => Ok(None),
    }
}

pub fn number(raw: &str, flag: &str) -> Result<Number, CliError> {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Number(n)) if n.as_f64().is_some_and(|f| f >= 0.0) => Ok(n),
        _ => Err(CliError::Usage(format!("{flag}: '{raw}' is not a non-negative number"))),
    }
}

/// `--metadata`: a JSON value (an object as a rule), or `k=v,k=v` pairs
/// read as an object of strings.
pub fn metadata(args: &HashMap<String, String>) -> Result<Option<Value>, CliError> {
    let Some(raw) = args::value(args, "metadata") else { return Ok(None) };
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        return Ok(Some(v));
    }
    let mut m = Map::new();
    for pair in raw.split(',').filter(|p| !p.trim().is_empty()) {
        let (k, v) = pair.split_once('=').ok_or_else(|| {
            CliError::Usage(format!("--metadata must be JSON or <key>=<value>,... ('{pair}' is neither)"))
        })?;
        m.insert(k.trim().to_string(), Value::String(v.trim().to_string()));
    }
    Ok(Some(Value::Object(m)))
}

fn non_empty(args: &HashMap<String, String>, flag: &str) -> Result<Option<String>, CliError> {
    match args.get(flag).map(String::as_str) {
        Some("") => Err(CliError::Usage(format!("--{flag} must not be empty"))),
        Some(v) => Ok(Some(v.to_string())),
        None => Ok(None),
    }
}

fn reservation_id(args: &HashMap<String, String>, command: &str) -> Result<String, CliError> {
    args::value(args, "reservation-id")
        .map(str::to_string)
        .ok_or_else(|| CliError::Usage(format!("{command} needs --reservation-id (the rvId reserve printed)")))
}

enum Expiry {
    Unset,
    Never,
    At(String),
}

/// `--expires-in <secs>` (from now, on this machine's clock) or
/// `--expires-at <ISO-8601>`; `--expires-at none` means never.
fn expiry(args: &HashMap<String, String>, command: &str) -> Result<Expiry, CliError> {
    match (args::value(args, "expires-in"), args::value(args, "expires-at")) {
        (Some(_), Some(_)) => Err(CliError::Usage(format!("{command}: --expires-in and --expires-at are mutually exclusive"))),
        (Some(secs), None) => {
            let secs: u64 = secs
                .parse()
                .map_err(|_| CliError::Usage("--expires-in must be a whole number of seconds".into()))?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| CliError::Usage("this machine's clock is before 1970".into()))?
                .as_secs();
            Ok(Expiry::At(iso8601(now + secs)))
        }
        (None, Some("none")) | (None, Some("never")) => Ok(Expiry::Never),
        (None, Some(t)) => Ok(Expiry::At(t.to_string())),
        (None, None) => Ok(Expiry::Unset),
    }
}

/// A unix time as `YYYY-MM-DDTHH:MM:SSZ` (Howard Hinnant's civil-from-days).
pub fn iso8601(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let rem = unix % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60)
}

// ─── output ──────────────────────────────────────────────────────────────────

/// A refused or vanished reservation gets its own exit code (6), so a
/// settling script can tell "already settled or expired" from a network
/// failure (2) and stop retrying.
fn not_active(e: CliError, bucket: &str, rid: &str) -> CliError {
    match e {
        CliError::Api(m) if m.contains("reservation is not active") => CliError::NotActive(format!(
            "reservation {rid} on bucket {bucket} is not active: it was already committed or released, or it expired \
             (an expired hold is released by the scheduler). Nothing was changed. ({m})"
        )),
        CliError::Api(m) if m.contains("reservation not found") => CliError::NotActive(format!(
            "reservation {rid} not found on bucket {bucket} (wrong id, another bucket, or another tenant). Nothing was changed. ({m})"
        )),
        e => e,
    }
}

fn reservation_lines(r: &Value) -> String {
    let mut lines = vec![
        format!("  reservation id: {}", r.get("rvId").and_then(Value::as_str).unwrap_or("?")),
        format!("  amounts: {}", field(r, "rvAmounts")),
        format!("  status: {}", r.get("rvStatus").and_then(Value::as_str).unwrap_or("?")),
        format!(
            "  expires at: {}",
            r.get("rvExpiresAt").and_then(Value::as_str).unwrap_or("never (until committed or released)")
        ),
    ];
    if let Some(tx) = r.get("rvTransactionId").and_then(Value::as_str) {
        lines.push(format!("  transaction id: {tx}"));
    }
    if let Some(k) = r.get("rvApiKeyId").and_then(Value::as_str) {
        lines.push(format!("  held by key: {k}"));
    }
    if let Some(m) = r.get("rvMetadata").filter(|m| !m.is_null()) {
        lines.push(format!("  metadata: {m}"));
    }
    if let Some(o) = r.get("rvOutcome").and_then(Value::as_str) {
        lines.push(format!("  outcome: {o}"));
    }
    if let Some(m) = r.get("rvSettlementMetadata").filter(|m| !m.is_null()) {
        lines.push(format!("  settlement metadata: {m}"));
    }
    lines.join("\n")
}

fn protection_line(p: Option<&Value>) -> String {
    match p.filter(|p| !p.is_null()) {
        Some(p) => format!("\n  class protection: {p}"),
        None => String::new(),
    }
}

fn field(v: &Value, k: &str) -> String {
    v.get(k).map(Value::to_string).unwrap_or_else(|| "null".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::receipt::tests as r;

    const BUCKET: &str = "00000005-0000-0006-0000-000700000008";
    const RID: &str = "0000000a-0000-000b-0000-000c0000000d";

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn body(seen: &r::Seen) -> (String, Value) {
        let (line, body) = seen.recv().unwrap();
        (line, if body.is_empty() { Value::Null } else { serde_json::from_str(&body).unwrap() })
    }

    #[test]
    fn amounts_accept_pairs_json_and_dimension_amount() {
        assert_eq!(amounts(&flags(&[("amounts", "tokens=500, usd=2.5")])).unwrap(), Some(json!({"tokens": 500, "usd": 2.5})));
        assert_eq!(amounts(&flags(&[("amounts", "{\"tokens\": 7}")])).unwrap(), Some(json!({"tokens": 7})));
        assert_eq!(amounts(&flags(&[("dimension", "usd"), ("amount", "3")])).unwrap(), Some(json!({"usd": 3})));
        assert_eq!(amounts(&flags(&[])).unwrap(), None);
        for bad in ["tokens", "tokens=x", "tokens=-1", "{\"tokens\": \"7\"}", ","] {
            assert!(amounts(&flags(&[("amounts", bad)])).is_err(), "{bad}");
        }
        assert!(amounts(&flags(&[("amount", "3")])).is_err());
    }

    #[test]
    fn metadata_accepts_json_or_pairs() {
        assert_eq!(metadata(&flags(&[("metadata", "{\"session\": \"s1\"}")])).unwrap(), Some(json!({"session": "s1"})));
        assert_eq!(
            metadata(&flags(&[("metadata", "session=s1,model=opus")])).unwrap(),
            Some(json!({"session": "s1", "model": "opus"}))
        );
        assert!(metadata(&flags(&[("metadata", "nope")])).is_err());
    }

    #[test]
    fn iso8601_formats_utc() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601(1_790_000_000), "2026-09-21T14:13:20Z");
        assert_eq!(iso8601(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn reserve_sends_class_expiry_and_transaction_id() {
        let ok = json!({"tag": "ReserveSuccess", "rsCommitToken": null, "rsReservation": {
            "rvId": RID, "rvBucketId": BUCKET, "rvAmounts": {"usd": 5}, "rvCreatedAt": "2026-10-31T00:00:00Z",
            "rvExpiresAt": "2026-10-31T01:00:00Z", "rvStatus": "active", "rvTransactionId": "tx-1"}});
        let (core, seen) = r::fake_core(vec![("POST", format!("/buckets/{BUCKET}/reservations"), 200, ok.to_string())], 1);
        let client = Client::new(core, "bk_test".into());
        let a = execute(
            "reserve",
            &client,
            &flags(&[("bucket-id", BUCKET), ("amounts", "usd=5"), ("class", "batch"), ("expires-at", "2026-10-31T01:00:00Z"), ("transaction-id", "tx-1")]),
            None,
        )
        .unwrap();
        let (line, b) = body(&seen);
        assert_eq!(line, format!("POST /buckets/{BUCKET}/reservations"));
        assert_eq!(b["rrvAmounts"], json!({"usd": 5}));
        assert_eq!(b["rrvClass"], "batch");
        assert_eq!(b["rrvTransactionId"], "tx-1");
        assert_eq!(b["rrvExpiresAt"], "2026-10-31T01:00:00Z");
        assert_eq!(b["rrvMode"], json!({"tag": "Strict"}));
        assert!(a.refused.is_none());
        assert!(a.text.contains(&format!("reservation id: {RID}")), "{}", a.text);
        assert_eq!(a.json, ok);
    }

    #[test]
    fn a_reserve_shortfall_is_a_refusal() {
        let refused = json!({"tag": "ReserveShortfall", "roShortfall": {"usd": 2}, "roAvailable": {},
            "roProtection": {"cpClass": "batch"}});
        let (core, _seen) = r::fake_core(vec![("POST", format!("/buckets/{BUCKET}/reservations"), 200, refused.to_string())], 1);
        let a = execute("reserve", &Client::new(core, "k".into()), &flags(&[("bucket-id", BUCKET), ("amounts", "usd=5")]), None).unwrap();
        let why = a.refused.unwrap();
        assert!(why.contains("shortfall {\"usd\":2}"), "{why}");
        assert!(why.contains("batch"), "{why}");
    }

    #[test]
    fn commit_sends_partial_amounts_and_metadata() {
        let ok = json!({"tag": "ConsumeSuccess", "coConsumed": {"usd": 3}, "coRemaining": {"usd": 7}});
        let (core, seen) =
            r::fake_core(vec![("POST", format!("/buckets/{BUCKET}/reservations/{RID}/commit"), 200, ok.to_string())], 2);
        let client = Client::new(core, "k".into());
        let a = execute(
            "commit",
            &client,
            &flags(&[("bucket-id", BUCKET), ("reservation-id", RID), ("amounts", "usd=3"), ("metadata", "session=s1")]),
            None,
        )
        .unwrap();
        let (_, b) = body(&seen);
        assert_eq!(b, json!({"crqAmounts": {"usd": 3}, "crqMetadata": {"session": "s1"}}));
        assert!(a.text.contains("consumed: {\"usd\":3}"), "{}", a.text);

        // No amounts: an empty body, which commits the full hold.
        execute("commit", &client, &flags(&[("bucket-id", BUCKET), ("reservation-id", RID)]), None).unwrap();
        assert_eq!(body(&seen).1, json!({}));
    }

    #[test]
    fn a_settled_reservation_exits_6() {
        let (core, _seen) = r::fake_core(
            vec![
                ("POST", format!("/buckets/{BUCKET}/reservations/{RID}/commit"), 400, "{\"error\":\"invalid_operation\",\"message\":\"reservation is not active\"}".into()),
                ("DELETE", format!("/buckets/{BUCKET}/reservations/{RID}"), 404, "{\"error\":\"not_found\",\"message\":\"reservation not found\"}".into()),
            ],
            2,
        );
        let client = Client::new(core, "k".into());
        let f = flags(&[("bucket-id", BUCKET), ("reservation-id", RID)]);
        let e = execute("commit", &client, &f, None).err().unwrap();
        assert_eq!(e.exit_code(), 6);
        assert!(e.to_string().contains("not active"), "{e}");
        let e = execute("release", &client, &f, None).err().unwrap();
        assert_eq!(e.exit_code(), 6);
        assert!(e.to_string().contains("not found"), "{e}");
    }

    #[test]
    fn grow_sends_amounts_and_transaction_id_in_both_spellings() {
        let grown = json!({"tag": "ReserveSuccess", "rsCommitToken": null, "rsReservation": {"rvId": RID,
            "rvAmounts": {"usd": 10}, "rvStatus": "active", "rvTransactionId": "t"}});
        let refused = json!({"tag": "ReserveShortfall", "roShortfall": {"usd": 1}, "roAvailable": {"usd": 4}, "roProtection": null});
        let path = format!("/buckets/{BUCKET}/reservations/{RID}/grow");
        let (core, seen) = r::fake_core(vec![("POST", path.clone(), 200, grown.to_string())], 1);
        let client = Client::new(core, "k".into());
        let a = execute(
            "grow",
            &client,
            &flags(&[("bucket-id", BUCKET), ("reservation-id", RID), ("amounts", "usd=5"), ("transaction-id", "t:1")]),
            None,
        )
        .unwrap();
        assert!(a.refused.is_none());
        assert!(a.text.contains("grown by"), "{}", a.text);
        let (line, b) = body(&seen);
        assert_eq!(line, format!("POST {path}"));
        assert_eq!(b, json!({"grqAmounts": {"usd": 5}, "grqTransactionId": "t:1"}));
        // `reservations grow`: the second word arrives as --action.
        let (core, seen) = r::fake_core(vec![("POST", path.clone(), 200, refused.to_string())], 1);
        let client = Client::new(core, "k".into());
        let a = execute(
            "reservations",
            &client,
            &flags(&[("bucket-id", BUCKET), ("action", "grow"), ("reservation-id", RID), ("amounts", "usd=5")]),
            None,
        )
        .unwrap();
        assert!(a.refused.is_some(), "a shortfall is a refusal");
        assert_eq!(body(&seen).1, json!({"grqAmounts": {"usd": 5}, "grqTransactionId": null}));
        let e = execute("reservations", &client, &flags(&[("bucket-id", BUCKET), ("action", "shrink")]), None).err().unwrap();
        assert_eq!(e.exit_code(), 1);
    }

    #[test]
    fn route_missing_is_an_empty_404_only() {
        assert!(route_missing("HTTP 404: "));
        assert!(route_missing("HTTP 405: "));
        assert!(!route_missing("HTTP 404: {\"errCode\":\"not_found\",\"errMessage\":\"reservation not found\"}"));
        assert!(!route_missing("HTTP 400: "));
    }

    #[test]
    fn refresh_needs_an_expiry_and_none_clears_it() {
        let client = Client::new("http://127.0.0.1:9".into(), "k".into());
        let e = execute("refresh", &client, &flags(&[("bucket-id", BUCKET), ("reservation-id", RID)]), None).err().unwrap();
        assert_eq!(e.exit_code(), 1);

        let res = json!({"rvId": RID, "rvBucketId": BUCKET, "rvAmounts": {"usd": 5}, "rvCreatedAt": "2026-10-31T00:00:00Z",
            "rvExpiresAt": null, "rvStatus": "active", "rvTransactionId": null});
        let (core, seen) =
            r::fake_core(vec![("POST", format!("/buckets/{BUCKET}/reservations/{RID}/refresh"), 200, res.to_string())], 1);
        let a = execute(
            "refresh",
            &Client::new(core, "k".into()),
            &flags(&[("bucket-id", BUCKET), ("reservation-id", RID), ("expires-at", "none")]),
            None,
        )
        .unwrap();
        assert_eq!(body(&seen).1, json!({"rfrExpiresAt": null}));
        assert!(a.text.contains("expires at: never"), "{}", a.text);
    }

    #[test]
    fn check_refusal_is_a_refusal_and_eta_is_an_answer() {
        let refused = json!({"tag": "ConsumeShortfall", "coShortfall": {"usd": 4}, "coAvailable": {},
            "coEta": {"seOverall": {"tag": "EtaAt", "eaSeconds": 120, "eaAtUnix": 1_790_000_000}, "seDimensions": {}}});
        let eta = json!({"seOverall": {"tag": "EtaAt", "eaSeconds": 0, "eaAtUnix": 1_790_000_000}, "seDimensions": {}});
        let (core, seen) = r::fake_core(
            vec![
                ("POST", format!("/buckets/{BUCKET}/check"), 200, refused.to_string()),
                ("POST", format!("/buckets/{BUCKET}/eta"), 200, eta.to_string()),
            ],
            2,
        );
        let client = Client::new(core, "k".into());
        let f = flags(&[("bucket-id", BUCKET), ("amounts", "usd=4"), ("class", "batch")]);
        let a = execute("check", &client, &f, None).unwrap();
        let (_, b) = body(&seen);
        assert_eq!(b["crClass"], "batch");
        assert_eq!(b["crMode"], json!({"tag": "Strict"}));
        assert!(a.refused.unwrap().contains("enough in ~2m"));

        let a = execute("eta", &client, &f, None).unwrap();
        assert_eq!(body(&seen).1, json!({"etqAmounts": {"usd": 4}, "etqClass": "batch"}));
        assert!(a.refused.is_none());
        assert!(a.text.contains("available now"), "{}", a.text);
    }

    #[test]
    fn release_with_an_outcome_posts_and_without_one_deletes() {
        let released = json!({"rvId": RID, "rvBucketId": BUCKET, "rvAmounts": {"slots": 1}, "rvStatus": "released",
            "rvExpiresAt": null, "rvTransactionId": null, "rvApiKeyId": "k-1", "rvOutcome": "done",
            "rvSettlementMetadata": {"pr": "12"}});
        let (core, seen) = r::fake_core(
            vec![
                ("POST", format!("/buckets/{BUCKET}/reservations/{RID}/release"), 200, released.to_string()),
                ("DELETE", format!("/buckets/{BUCKET}/reservations/{RID}"), 204, String::new()),
            ],
            2,
        );
        let client = Client::new(core, "k".into());
        let a = execute(
            "release",
            &client,
            &flags(&[("bucket-id", BUCKET), ("reservation-id", RID), ("outcome", "done"), ("metadata", "pr=12")]),
            None,
        )
        .unwrap();
        let (line, b) = body(&seen);
        assert_eq!(line, format!("POST /buckets/{BUCKET}/reservations/{RID}/release"));
        assert_eq!(b, json!({"rlrOutcome": "done", "rlrMetadata": {"pr": "12"}}));
        assert!(a.text.contains("outcome: done") && a.text.contains("held by key: k-1"), "{}", a.text);
        execute("release", &client, &flags(&[("bucket-id", BUCKET), ("reservation-id", RID)]), None).unwrap();
        assert_eq!(body(&seen).0, format!("DELETE /buckets/{BUCKET}/reservations/{RID}"));
        // cancel says the work was dropped: no outcome.
        let e = execute("cancel", &client, &flags(&[("bucket-id", BUCKET), ("reservation-id", RID), ("outcome", "done")]), None)
            .err()
            .unwrap();
        assert_eq!(e.exit_code(), 1);
    }

    #[test]
    fn reservations_sends_the_filters_and_reads_one_hold() {
        let page = json!([{"rvId": RID, "rvAmounts": {"usd": 1}, "rvStatus": "committed", "rvApiKeyId": "k-2"}]);
        let one = json!({"rvId": RID, "rvAmounts": {"usd": 1}, "rvStatus": "expired"});
        let list_path = format!(
            "/buckets/{BUCKET}/reservations?status=committed&api_key_id=k-2&metadata=feature%3Aabc&metadata=team%3Ax%20y&limit=500"
        );
        let (core, seen) = r::fake_core(
            vec![
                ("GET", list_path.clone(), 200, page.to_string()),
                ("GET", format!("/buckets/{BUCKET}/reservations/{RID}"), 200, one.to_string()),
                ("GET", format!("/buckets/{BUCKET}/reservations?limit=2&cursor=c%3A1"), 200, "[]".into()),
            ],
            3,
        );
        let client = Client::new(core, "k".into());
        let a = execute(
            "reservations",
            &client,
            &flags(&[("bucket-id", BUCKET), ("status", "committed"), ("api-key-id", "k-2"), ("metadata-filter", "feature:abc; team:x y")]),
            None,
        )
        .unwrap();
        assert_eq!(body(&seen).0, format!("GET {list_path}"));
        assert!(a.text.contains("1 committed reservation(s)") && a.text.contains("held by key: k-2"), "{}", a.text);
        assert_eq!(a.json, page);
        let a = execute("reservations", &client, &flags(&[("bucket-id", BUCKET), ("reservation-id", RID)]), None).unwrap();
        assert_eq!(body(&seen).0, format!("GET /buckets/{BUCKET}/reservations/{RID}"));
        assert!(a.text.contains("status: expired"), "{}", a.text);
        // One page with --limit: the answer says there is no next cursor.
        let a = execute("reservations", &client, &flags(&[("bucket-id", BUCKET), ("limit", "2"), ("cursor", "c:1")]), None).unwrap();
        assert_eq!(body(&seen).0, format!("GET /buckets/{BUCKET}/reservations?limit=2&cursor=c%3A1"));
        assert_eq!(a.json, json!({"reservations": [], "next_cursor": null}));
        for bad in [("status", "done"), ("limit", "0"), ("limit", "501"), ("metadata-filter", "nocolon")] {
            let e = execute("reservations", &client, &flags(&[("bucket-id", BUCKET), bad]), None).err().unwrap();
            assert_eq!(e.exit_code(), 1, "{bad:?}");
        }
    }

    #[test]
    fn json_output_is_the_servers_answer() {
        let a = Answer { text: "t".into(), json: json!({"a": 1}), refused: None };
        assert_eq!(render(&a, &flags(&[("format", "json")])).unwrap(), "{\"a\":1}");
        assert_eq!(render(&a, &flags(&[("json", "yes")])).unwrap(), "{\"a\":1}");
        assert_eq!(render(&a, &flags(&[])).unwrap(), "t");
        assert!(render(&a, &flags(&[("format", "yaml")])).is_err());
    }
}
