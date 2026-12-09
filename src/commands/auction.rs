//! Auctions on a bucket and the bids on them (the CLI and
//! MCP slice; buckette-core's `GET <host>/help/auctions` is the reference). Two commands, each
//! with actions, over the routes buckette-core has today:
//!
//! - `auction get`     GET    /buckets/:id/auction
//! - `auction set`     PUT    /buckets/:id/auction            (AuctionConfig)
//! - `auction remove`  DELETE /buckets/:id/auction
//! - `auction bids`    GET    /buckets/:id/auction/bids
//! - `auction rounds`  GET    /buckets/:id/auction/rounds[/:rid]
//! - `bid place`       POST   /buckets/:id/auction/bids       (PlaceBidReq)
//! - `bid list`        GET    /bids
//! - `bid get`         GET    /bids/:id
//! - `bid change`      PATCH  /bids/:id                       (PatchBidReq)
//! - `bid cancel`      DELETE /bids/:id
//! - `bid key`         POST   /bids/:id/key
//!
//! The owner (ScopeAdmin on the bucket) configures and removes the auction;
//! a participant (ScopeBid) places, changes and cancels its own bids and
//! collects the key of a bid it won. Rounds are cleared by core's
//! scheduler, never by a request, so nothing here runs one.
//!
//! Both kinds: `quantity` (rounds on a schedule sell units of the bucket)
//! and `bucket` (the bucket itself is sold once, at `closesAt`). Each kind has fields the other
//! lacks and core refuses a body naming one of the other kind, so `auction
//! set` drops the other kind's fields it carries over from the current
//! configuration and refuses them when given (`QUANTITY_ONLY`,
//! `BUCKET_ONLY`). `auction get` prints a bucket auction's `catalogue`;
//! `bid place` sends `units` only when given (a bucket bid has none).
//! Funded bids are in: `--funding funded` on the auction,
//! `--payer-bucket-id` on a bid, and the escrow on each bid's view. Not in
//! core yet, so not here: `open` visibility.
//!
//! Like `reservations`, `execute` returns an `Answer` and prints nothing,
//! so the MCP tools reuse it.

use crate::api::Client;
use crate::args;
use crate::commands::delegate;
use crate::commands::reservations::{self, Answer};
use crate::error::CliError;
use serde_json::{json, Map, Number, Value};
use std::collections::HashMap;

pub fn run(command: &str, client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    let answer = execute(command, client, args, bucket_id)?;
    println!("{}", reservations::render(&answer, args)?);
    Ok(())
}

pub fn execute(
    command: &str,
    client: &Client,
    args: &HashMap<String, String>,
    bucket_id: Option<String>,
) -> Result<Answer, CliError> {
    match command {
        "auction" => {
            let action = args::value(args, "action").unwrap_or("get");
            let bucket = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
                CliError::Usage(format!("auction {action} needs --bucket-id (the auctioned bucket, or a bucket_id pinned in config)"))
            })?;
            match action {
                "get" | "show" => auction_get(client, &bucket),
                "set" => auction_set(client, args, &bucket),
                "remove" | "delete" => auction_remove(client, &bucket),
                "bids" => auction_bids(client, args, &bucket),
                "rounds" => auction_rounds(client, args, &bucket),
                other => Err(CliError::Usage(format!(
                    "unknown auction action '{other}' (one of: get, set, remove, bids, rounds)"
                ))),
            }
        }
        "bid" | "bids" => {
            let action = args::value(args, "action").unwrap_or("list");
            match action {
                "place" => {
                    let bucket = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
                        CliError::Usage("bid place needs --bucket-id (the auctioned bucket, or a bucket_id pinned in config)".into())
                    })?;
                    bid_place(client, args, &bucket)
                }
                // --bucket-id is a filter here, so only an explicit one counts:
                // a pinned bucket would silently narrow the list.
                "list" => bid_list(client, args),
                "get" | "show" => {
                    let id = bid_id(args, "get")?;
                    let b = client.get(&format!("/bids/{id}"))?;
                    Ok(Answer { text: bid_lines(&b), json: b, refused: None })
                }
                "change" => bid_change(client, args),
                "cancel" => {
                    let id = bid_id(args, "cancel")?;
                    client.delete_no_content(&format!("/bids/{id}"))?;
                    Ok(Answer {
                        text: format!("bid {id}: cancelled (a funded bid's escrow is released)"),
                        json: json!({ "cancelled": id }),
                        refused: None,
                    })
                }
                "key" => bid_key(client, args),
                other => Err(CliError::Usage(format!(
                    "unknown bid action '{other}' (one of: place, list, get, change, cancel, key)"
                ))),
            }
        }
        other => Err(CliError::Usage(format!("unknown auction command '{other}'"))),
    }
}

// ─── auction ─────────────────────────────────────────────────────────────────

fn auction_get(client: &Client, bucket: &str) -> Result<Answer, CliError> {
    let v = client.get(&format!("/buckets/{bucket}/auction")).map_err(|e| no_auction(e, bucket))?;
    Ok(Answer { text: auction_lines(&v), json: v, refused: None })
}

/// The configuration fields only one kind has, with the flags that write
/// them. core refuses a body naming a field of the other kind (and a
/// bucket auction's `award.expiresAt` on a quantity one, and the reverse),
/// so `auction set` never sends one: carried over from the current
/// configuration it is dropped, given by a flag or by --config it is a
/// usage error.
const QUANTITY_ONLY: &[(&str, &str)] = &[
    ("unit", "--unit"),
    ("schedule", "--interval-secs, --daily-at or --schedule"),
    ("lot", "--lot"),
    ("class", "--class"),
    ("award.expiresAfterSeconds", "--award-expires-in"),
];
const BUCKET_ONLY: &[(&str, &str)] = &[("closesAt", "--closes-at or --closes-in"), ("award.expiresAt", "--award-expires-at")];

/// A field of the configuration, `award.expiresAt` reaching into `award`.
fn field<'a>(config: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    match key.split_once('.') {
        Some((outer, inner)) => config.get(outer).and_then(|o| o.get(inner)),
        None => config.get(key),
    }
}

fn drop_field(config: &mut Map<String, Value>, key: &str) {
    match key.split_once('.') {
        Some((outer, inner)) => {
            if let Some(o) = config.get_mut(outer).and_then(Value::as_object_mut) {
                o.remove(inner);
            }
        }
        None => {
            config.remove(key);
        }
    }
}

/// `auction set`: the flags given, laid over `--config <json>` if given,
/// laid over the auction's current configuration if the bucket has one. So
/// changing the reserve price is `auction set --reserve-price 3`. A new
/// quantity auction needs at least `--unit`, a schedule and `--price-unit`;
/// a new bucket auction (`--kind bucket`) `--closes-at`, `--award-expires-at`
/// and `--price-unit`. The kind is `--kind`, else the one in --config, else
/// the current auction's, else quantity.
fn auction_set(client: &Client, args: &HashMap<String, String>, bucket: &str) -> Result<Answer, CliError> {
    let mut config = match client.get(&format!("/buckets/{bucket}/auction")) {
        Ok(v) => v.get("config").and_then(Value::as_object).cloned().unwrap_or_default(),
        Err(CliError::Api(m)) if is_no_auction(&m) => Map::new(),
        Err(e) => return Err(e),
    };
    // What the caller said, by --config or by a flag: checked against the kind.
    let mut given_fields: Vec<(String, String)> = Vec::new();
    if let Some(raw) = args::value(args, "config") {
        let given: Value = serde_json::from_str(raw)
            .map_err(|e| CliError::Usage(format!("--config must be a JSON object (an AuctionConfig): {e}")))?;
        let Value::Object(given) = given else {
            return Err(CliError::Usage("--config must be a JSON object (an AuctionConfig)".into()));
        };
        for (k, v) in &given {
            given_fields.push((k.clone(), format!("--config's {k}")));
            if let (true, Some(o)) = (k == "award", v.as_object()) {
                given_fields.extend(o.keys().map(|i| (format!("award.{i}"), format!("--config's award.{i}"))));
            }
        }
        config.extend(given);
    }
    if let Some(k) = args::value(args, "kind") {
        match k {
            "quantity" | "bucket" => config.insert("kind".into(), json!(k)),
            other => return Err(CliError::Usage(format!("auction set: --kind must be quantity or bucket (got '{other}')"))),
        };
    }
    config.entry("kind").or_insert_with(|| json!("quantity"));
    let kind = config.get("kind").and_then(Value::as_str).unwrap_or("quantity").to_string();
    if let Some(raw) = args::value(args, "unit") {
        config.insert("unit".into(), pairs(raw, "unit")?);
        given_fields.push(("unit".into(), "--unit".into()));
    }
    if let Some((s, flag)) = schedule(args)? {
        config.insert("schedule".into(), s);
        given_fields.push(("schedule".into(), flag));
    }
    match (args::value(args, "closes-at"), args::value(args, "closes-in")) {
        (Some(_), Some(_)) => return Err(CliError::Usage("auction set: --closes-at and --closes-in are mutually exclusive".into())),
        (Some(t), None) => {
            config.insert("closesAt".into(), json!(t.trim()));
            given_fields.push(("closesAt".into(), "--closes-at".into()));
        }
        (None, Some(raw)) => {
            config.insert("closesAt".into(), json!(reservations::iso8601(now_unix()? + whole(raw, "closes-in")?)));
            given_fields.push(("closesAt".into(), "--closes-in".into()));
        }
        (None, None) => {}
    }
    if let Some(p) = args::value(args, "price-unit") {
        config.insert("priceUnit".into(), json!(p));
    }
    if let Some(raw) = args::value(args, "lot") {
        let lot = if raw == "available" { json!("available") } else { json!(whole(raw, "lot")?) };
        config.insert("lot".into(), lot);
        given_fields.push(("lot".into(), "--lot".into()));
    }
    if let Some(raw) = args::value(args, "reserve-price") {
        let v = if raw == "none" { Value::Null } else { Value::Number(number(raw, "reserve-price")?) };
        config.insert("reservePrice".into(), v);
    }
    if let Some(p) = args::value(args, "pricing") {
        match p {
            "uniform" | "pay_as_bid" => config.insert("pricing".into(), json!(p)),
            "pay-as-bid" => config.insert("pricing".into(), json!("pay_as_bid")),
            other => return Err(CliError::Usage(format!("--pricing must be uniform or pay_as_bid (got '{other}')"))),
        };
    }
    if let Some(f) = args::value(args, "funding") {
        match f {
            "unfunded" | "funded" => config.insert("funding".into(), json!(f)),
            other => return Err(CliError::Usage(format!("--funding must be unfunded or funded (got '{other}')"))),
        };
    }
    if let Some(c) = args::value(args, "class") {
        config.insert("class".into(), if c == "none" { Value::Null } else { json!(c) });
        given_fields.push(("class".into(), "--class".into()));
    }
    let award_secs = args::value(args, "award-expires-in");
    let award_at = args::value(args, "award-expires-at");
    let award_scopes = args::value(args, "key-scopes");
    if award_secs.is_some() || award_at.is_some() || award_scopes.is_some() {
        let mut award = config.get("award").and_then(Value::as_object).cloned().unwrap_or_default();
        if let Some(raw) = award_secs {
            award.insert("expiresAfterSeconds".into(), json!(whole(raw, "award-expires-in")?));
            given_fields.push(("award.expiresAfterSeconds".into(), "--award-expires-in".into()));
        }
        if let Some(t) = award_at {
            award.insert("expiresAt".into(), json!(t.trim()));
            given_fields.push(("award.expiresAt".into(), "--award-expires-at".into()));
        }
        if let Some(raw) = award_scopes {
            award.insert("keyScopes".into(), Value::Array(delegate::parse_scopes(raw)?));
        }
        config.insert("award".into(), Value::Object(award));
    }

    let (other_kind, other_fields, required): (&str, &[(&str, &str)], &[(&str, &str)]) = if kind == "bucket" {
        ("quantity", QUANTITY_ONLY, &[("closesAt", "--closes-at (or --closes-in)"), ("award.expiresAt", "--award-expires-at"), ("priceUnit", "--price-unit")])
    } else {
        ("bucket", BUCKET_ONLY, &[("unit", "--unit"), ("schedule", "--interval-secs, --daily-at or --schedule"), ("priceUnit", "--price-unit")])
    };
    let refused: Vec<&str> = given_fields
        .iter()
        .filter(|(k, _)| other_fields.iter().any(|(o, _)| o == k))
        .map(|(_, how)| how.as_str())
        .collect();
    if !refused.is_empty() {
        let hint = if kind == "bucket" {
            "a bucket auction sells the bucket itself, once, at closesAt: it has no unit, schedule, lot or class, and its award expires at --award-expires-at"
        } else {
            "a quantity auction clears on its schedule and its award lasts --award-expires-in seconds; pass --kind bucket to sell the bucket itself"
        };
        return Err(CliError::Usage(format!("auction set: {} is for a {other_kind} auction; this one is {kind} ({hint})", refused.join(", "))));
    }
    for (k, _) in other_fields {
        drop_field(&mut config, k);
    }
    let missing: Vec<&str> = required
        .iter()
        .filter(|(k, _)| field(&config, k).map_or(true, Value::is_null))
        .map(|(_, flag)| *flag)
        .collect();
    if !missing.is_empty() {
        return Err(CliError::Usage(format!(
            "auction set: a {kind} auction needs {} (given here, in --config, or in the current configuration)",
            missing.join(" and ")
        )));
    }
    let v = client.put(&format!("/buckets/{bucket}/auction"), &Value::Object(config))?;
    Ok(Answer { text: format!("auction set\n{}", auction_lines(&v)), json: v, refused: None })
}

fn now_unix() -> Result<u64, CliError> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| CliError::Usage("this machine's clock is before 1970".into()))?
        .as_secs())
}

fn auction_remove(client: &Client, bucket: &str) -> Result<Answer, CliError> {
    client.delete_no_content(&format!("/buckets/{bucket}/auction")).map_err(|e| no_auction(e, bucket))?;
    Ok(Answer {
        text: format!(
            "bucket {bucket}: auction removed; every standing bid is cancelled (funded escrows released), awards already made stay their winners'"
        ),
        json: json!({ "removed": bucket }),
        refused: None,
    })
}

fn auction_bids(client: &Client, args: &HashMap<String, String>, bucket: &str) -> Result<Answer, CliError> {
    let q = query(args, &[("status", "status"), ("limit", "limit"), ("offset", "offset")]);
    let v = client.get(&format!("/buckets/{bucket}/auction/bids{q}")).map_err(|e| no_auction(e, bucket))?;
    let text = bids_text(&v, &format!("bucket {bucket}'s auction"));
    Ok(Answer { text, json: v, refused: None })
}

fn auction_rounds(client: &Client, args: &HashMap<String, String>, bucket: &str) -> Result<Answer, CliError> {
    if let Some(rid) = args::value(args, "round-id") {
        let v = client.get(&format!("/buckets/{bucket}/auction/rounds/{rid}")).map_err(|e| no_auction(e, bucket))?;
        return Ok(Answer { text: round_lines(&v), json: v, refused: None });
    }
    let q = query(args, &[("limit", "limit"), ("offset", "offset")]);
    let v = client.get(&format!("/buckets/{bucket}/auction/rounds{q}")).map_err(|e| no_auction(e, bucket))?;
    let rows = v.as_array().cloned().unwrap_or_default();
    let text = if rows.is_empty() {
        format!("bucket {bucket}'s auction: no round cleared yet")
    } else {
        let mut lines = vec![format!("bucket {bucket}'s auction: {} round(s), newest first", rows.len())];
        lines.extend(rows.iter().map(round_lines));
        lines.join("\n")
    };
    Ok(Answer { text, json: v, refused: None })
}

// ─── bid ─────────────────────────────────────────────────────────────────────

fn bid_place(client: &Client, args: &HashMap<String, String>, bucket: &str) -> Result<Answer, CliError> {
    let price = args::value(args, "price")
        .ok_or_else(|| CliError::Usage("bid place needs --price (per unit, or for a bucket auction the bucket's price, in the auction's price unit)".into()))?;
    let mut body = Map::new();
    // --units is required by a quantity auction and absent (or 1) on a bucket
    // auction; this does not read the auction to know which, so core's
    // refusal (`units is required ...`) is the answer to a missing one.
    if let Some(units) = args::value(args, "units") {
        body.insert("units".into(), json!(whole(units, "units")?));
    }
    body.insert("price".into(), Value::Number(number(price, "price")?));
    if let Some(raw) = args::value(args, "min-units") {
        body.insert("minUnits".into(), json!(whole(raw, "min-units")?));
    }
    match (args::value(args, "expires-in"), args::value(args, "expires-at")) {
        (Some(_), Some(_)) => return Err(CliError::Usage("bid place: --expires-in and --expires-at are mutually exclusive".into())),
        (Some(raw), None) => {
            body.insert("expiresInSeconds".into(), json!(whole(raw, "expires-in")?));
        }
        (None, Some(t)) => {
            body.insert("expiresAt".into(), json!(t));
        }
        (None, None) => {}
    }
    if let Some(m) = reservations::metadata(args)? {
        body.insert("metadata".into(), m);
    }
    if let Some(p) = args::value(args, "payer-bucket-id") {
        body.insert("payerBucketId".into(), json!(p));
    }
    if let Some(u) = args::value(args, "callback-url") {
        body.insert("callbackUrl".into(), json!(u));
        if let Some(s) = args::value(args, "callback-secret") {
            body.insert("callbackSecret".into(), json!(s));
        }
        if let Some(raw) = args::value(args, "callback-metadata") {
            let m: Value = serde_json::from_str(raw)
                .map_err(|e| CliError::Usage(format!("--callback-metadata must be JSON: {e}")))?;
            body.insert("callbackMetadata".into(), m);
        }
    }
    let b = client.post(&format!("/buckets/{bucket}/auction/bids"), &Value::Object(body)).map_err(|e| no_auction(e, bucket))?;
    Ok(Answer { text: format!("bid placed\n{}", bid_lines(&b)), json: b, refused: None })
}

fn bid_list(client: &Client, args: &HashMap<String, String>) -> Result<Answer, CliError> {
    let q = query(args, &[("status", "status"), ("bucket-id", "bucket_id"), ("limit", "limit"), ("offset", "offset")]);
    let v = client.get(&format!("/bids{q}"))?;
    Ok(Answer { text: bids_text(&v, "this key"), json: v, refused: None })
}

fn bid_change(client: &Client, args: &HashMap<String, String>) -> Result<Answer, CliError> {
    let id = bid_id(args, "change")?;
    let mut body = Map::new();
    if let Some(raw) = args::value(args, "price") {
        body.insert("price".into(), Value::Number(number(raw, "price")?));
    }
    if let Some(raw) = args::value(args, "units") {
        body.insert("units".into(), json!(whole(raw, "units")?));
    }
    if let Some(raw) = args::value(args, "min-units") {
        body.insert("minUnits".into(), json!(whole(raw, "min-units")?));
    }
    if body.is_empty() {
        return Err(CliError::Usage("bid change needs at least one of --price, --units (the new total), --min-units".into()));
    }
    let b = client.patch(&format!("/bids/{id}"), &Value::Object(body))?;
    Ok(Answer { text: format!("bid changed, from the next round\n{}", bid_lines(&b)), json: b, refused: None })
}

/// The winner's key on its award bucket. Core answers it once, with the
/// secret; a second call is 409 `key_already_collected`.
fn bid_key(client: &Client, args: &HashMap<String, String>) -> Result<Answer, CliError> {
    let id = bid_id(args, "key")?;
    let k = client.post(&format!("/bids/{id}/key"), &json!({})).map_err(|e| match e {
        CliError::Api(m) if m.contains("key_already_collected") => CliError::Api(format!(
            "{m}\n  the key of bid {id} was already collected: core shows a key's secret once, and keeps no copy"
        )),
        e => e,
    })?;
    let mut text = format!("bid {id}: award key collected\n{}", delegate::format_result(&k));
    text.push_str(
        "\n  spend the award with it (consume/reserve on the award bucket) until it expires; a quantity auction's award can be given back early (POST /buckets/:award/reclaim) by a key on the auctioned bucket, or by this key if the auction's award.keyScopes includes ScopeAdmin",
    );
    Ok(Answer { text, json: k, refused: None })
}

// ─── parsing ─────────────────────────────────────────────────────────────────

fn bid_id(args: &HashMap<String, String>, action: &str) -> Result<String, CliError> {
    args::value(args, "bid-id")
        .map(str::to_string)
        .ok_or_else(|| CliError::Usage(format!("bid {action} needs --bid-id (the id bid place or bid list printed)")))
}

/// `<dim>=<n>,<dim>=<n>` or a JSON object of numbers.
fn pairs(raw: &str, flag: &str) -> Result<Value, CliError> {
    if raw.trim_start().starts_with('{') {
        let v: Value = serde_json::from_str(raw).map_err(|e| CliError::Usage(format!("--{flag}: bad JSON: {e}")))?;
        if v.as_object().is_some_and(|o| !o.is_empty() && o.values().all(Value::is_number)) {
            return Ok(v);
        }
        return Err(CliError::Usage(format!("--{flag} must be a non-empty JSON object of numbers")));
    }
    let mut m = Map::new();
    for pair in raw.split(',').filter(|p| !p.trim().is_empty()) {
        let (k, v) = pair
            .split_once('=')
            .ok_or_else(|| CliError::Usage(format!("--{flag} must be <dim>=<n>,... or a JSON object ('{pair}' is neither)")))?;
        m.insert(k.trim().to_string(), Value::Number(number(v.trim(), flag)?));
    }
    if m.is_empty() {
        return Err(CliError::Usage(format!("--{flag} names no dimension")));
    }
    Ok(Value::Object(m))
}

fn number(raw: &str, flag: &str) -> Result<Number, CliError> {
    match serde_json::from_str::<Value>(raw.trim()) {
        Ok(Value::Number(n)) if n.as_f64().is_some_and(|f| f >= 0.0) => Ok(n),
        _ => Err(CliError::Usage(format!("--{flag} must be a non-negative number (got '{raw}')"))),
    }
}

fn whole(raw: &str, flag: &str) -> Result<u64, CliError> {
    raw.trim().parse().map_err(|_| CliError::Usage(format!("--{flag} must be a whole number (got '{raw}')")))
}

/// `--interval-secs`, `--daily-at HH:MM` (UTC) or `--schedule <json>` (any
/// ReplenishSchedule, e.g. `{"tag":"Every",...}`), at most one.
fn schedule(args: &HashMap<String, String>) -> Result<Option<(Value, String)>, CliError> {
    let given: Vec<&str> = ["interval-secs", "daily-at", "schedule"].into_iter().filter(|k| args::value(args, k).is_some()).collect();
    if given.len() > 1 {
        return Err(CliError::Usage(format!("auction set: pass one of --interval-secs, --daily-at, --schedule (got --{})", given.join(", --"))));
    }
    if let Some(raw) = args::value(args, "interval-secs") {
        return Ok(Some((json!({ "tag": "IntervalSecs", "contents": whole(raw, "interval-secs")? }), "--interval-secs".into())));
    }
    if let Some(raw) = args::value(args, "daily-at") {
        let parsed = raw.split_once(':').and_then(|(h, m)| Some((h.parse::<u32>().ok()?, m.parse::<u32>().ok()?)));
        let (h, m) = parsed.ok_or_else(|| CliError::Usage("--daily-at must be HH:MM (24h, UTC)".into()))?;
        return Ok(Some((json!({ "tag": "DailyAtUTC", "contents": [h, m] }), "--daily-at".into())));
    }
    if let Some(raw) = args::value(args, "schedule") {
        let v: Value = serde_json::from_str(raw).map_err(|e| CliError::Usage(format!("--schedule must be JSON (a replenishment schedule): {e}")))?;
        return Ok(Some((v, "--schedule".into())));
    }
    Ok(None)
}

/// `?k=v&...` from the flags given (values are ids, statuses and numbers,
/// none of which needs escaping; anything else is refused by core).
fn query(args: &HashMap<String, String>, keys: &[(&str, &str)]) -> String {
    let parts: Vec<String> = keys
        .iter()
        .filter_map(|(flag, param)| args::value(args, flag).map(|v| format!("{param}={}", v.trim())))
        .collect();
    if parts.is_empty() { String::new() } else { format!("?{}", parts.join("&")) }
}

fn is_no_auction(m: &str) -> bool {
    m.starts_with("HTTP 404") && m.contains("this bucket has no auction")
}

fn no_auction(e: CliError, bucket: &str) -> CliError {
    match e {
        CliError::Api(m) if is_no_auction(&m) => CliError::Api(format!(
            "{m}\n  bucket {bucket} has no auction (its owner opens one with: buckette-cli auction set --bucket-id {bucket} ...)"
        )),
        CliError::Api(m) if reservations::route_missing(&m) => CliError::Api(format!(
            "{m}\n  this buckette-core has no auction routes (a release older than 2026-10-19)"
        )),
        e => e,
    }
}

// ─── output ──────────────────────────────────────────────────────────────────

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("?")
}

fn f(v: &Value, k: &str) -> String {
    match v.get(k) {
        None | Some(Value::Null) => "none".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn auction_lines(v: &Value) -> String {
    let c = v.get("config").cloned().unwrap_or(Value::Null);
    let award = c.get("award").cloned().unwrap_or(Value::Null);
    let mut lines = vec![
        format!("auction {} on bucket {}: {}", s(v, "id"), s(v, "bucketId"), s(v, "status")),
        format!("  kind: {}, funding: {}, pricing: {}, visibility: {}", f(&c, "kind"), f(&c, "funding"), f(&c, "pricing"), f(&c, "visibility")),
    ];
    if c.get("kind").and_then(Value::as_str) == Some("bucket") {
        // A listing: the bucket itself is sold once, at closesAt.
        lines.extend([
            format!("  sells the bucket itself, once, at: {}  priced in: {}", f(&c, "closesAt"), f(&c, "priceUnit")),
            format!("  reserve price: {}", f(&c, "reservePrice")),
            format!("  once sold: the bucket and its key expire at {}, key scopes {}", f(&award, "expiresAt"), f(&award, "keyScopes")),
            format!("  closes at: {}  rounds held: {}  standing bids: {}", f(v, "nextRoundAt"), f(v, "roundsHeld"), f(v, "standingBids")),
        ]);
        if let Some(cat) = v.get("catalogue").filter(|c| !c.is_null()) {
            lines.push(catalogue_lines(cat));
        }
    } else {
        lines.extend([
            format!("  unit: {}  priced in: {}", f(&c, "unit"), f(&c, "priceUnit")),
            format!("  lot: {}  reserve price: {}  class: {}", f(&c, "lot"), f(&c, "reservePrice"), f(&c, "class")),
            format!("  schedule: {}", f(&c, "schedule")),
            format!("  award: expires {}s after its round, key scopes {}", f(&award, "expiresAfterSeconds"), f(&award, "keyScopes")),
            format!("  next round at: {}  rounds held: {}  standing bids: {}", f(v, "nextRoundAt"), f(v, "roundsHeld"), f(v, "standingBids")),
        ]);
    }
    lines.join("\n")
}

/// A bucket auction's catalogue entry: the listed bucket as it is now (read
/// live by core at each GET, not a snapshot of what will be sold).
fn catalogue_lines(cat: &Value) -> String {
    let mut lines = vec![format!("  catalogue (the bucket now): status {}, expires {}", f(cat, "status"), f(cat, "expiresAt"))];
    match cat.get("resources").and_then(Value::as_object) {
        Some(rs) if !rs.is_empty() => {
            for (dim, r) in rs {
                lines.push(format!(
                    "    {dim}: {} of {} ({} reserved)",
                    f(r, "raCurrent"),
                    f(r, "raMaximum"),
                    f(r, "raReserved")
                ));
            }
        }
        _ => lines.push("    no resources".into()),
    }
    lines.push(format!("    replenishment: {}", f(cat, "replenishConfig")));
    lines.push(format!("    sold with: expiry {}, key scopes {}", f(cat, "awardExpiresAt"), f(cat, "keyScopes")));
    lines.join("\n")
}

fn bid_lines(b: &Value) -> String {
    let mut lines = vec![
        format!("  bid id: {}", s(b, "id")),
        format!(
            "  status: {}{}",
            s(b, "status"),
            b.get("statusReason").and_then(Value::as_str).filter(|r| *r != s(b, "status")).map(|r| format!(" ({r})")).unwrap_or_default()
        ),
        format!("  bucket: {}  auction: {}", s(b, "bucketId"), s(b, "auctionId")),
        // A bid on a bucket auction is for the whole bucket (units is always
        // 1): its price is the bucket's, and units mean nothing. A core from
        // before auctionKind sends none, read as a quantity bid.
        if b.get("auctionKind").and_then(Value::as_str) == Some("bucket") {
            format!("  price: {} for the whole bucket (bucket auction)", f(b, "price"))
        } else {
            format!(
                "  units: {} (min fill {}), remaining {}, awarded {}  price: {} per unit",
                f(b, "units"),
                f(b, "minUnits"),
                f(b, "remaining"),
                f(b, "unitsAwarded"),
                f(b, "price")
            )
        },
        format!("  expires at: {}", f(b, "expiresAt")),
    ];
    if let Some(a) = b.get("awardBucketId").and_then(Value::as_str) {
        let collected = b.get("keyCollected").and_then(Value::as_bool).unwrap_or(false);
        lines.push(format!(
            "  award bucket: {a}  key: {}",
            if collected { "collected".to_string() } else { format!("not collected yet (bid key --bid-id {})", s(b, "id")) }
        ));
    }
    if let Some(p) = b.get("payerBucketId").and_then(Value::as_str) {
        lines.push(format!("  payer bucket: {p}  escrow held: {}  escrow reservation: {}", f(b, "escrow"), f(b, "escrowReservationId")));
    }
    if let Some(u) = b.get("callbackUrlTruncated").and_then(Value::as_str) {
        // Shortened by core (scheme, host, a short first segment): the rest is never returned.
        lines.push(format!("  calls back: {u}"));
    }
    if b.get("metadata").is_some_and(|m| !m.is_null()) {
        lines.push(format!("  metadata: {}", f(b, "metadata")));
    }
    lines.join("\n")
}

fn bids_text(v: &Value, whose: &str) -> String {
    let rows = v.as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        return format!("{whose}: no bids");
    }
    let mut lines = vec![format!("{whose}: {} bid(s)", rows.len())];
    lines.extend(rows.iter().map(bid_lines));
    lines.join("\n\n")
}

fn round_lines(r: &Value) -> String {
    let mut lines = vec![
        format!("round {} (#{}) cleared at {}", s(r, "id"), f(r, "seq"), f(r, "clearedAt")),
        format!(
            "  lot: {}  allocated: {}  clearing price: {}  pricing: {}  bids: {}{}",
            f(r, "lot"),
            f(r, "allocated"),
            f(r, "clearingPrice"),
            f(r, "pricing"),
            f(r, "bidCount"),
            match r.get("proceeds") {
                Some(p) if !p.is_null() => format!("  proceeds: {p}"),
                _ => String::new(),
            }
        ),
    ];
    for l in r.get("lines").and_then(Value::as_array).cloned().unwrap_or_default() {
        lines.push(format!(
            "    bid {}: {} at {} asked {} awarded {} paid {}{}",
            s(&l, "bidId"),
            s(&l, "outcome"),
            f(&l, "price"),
            f(&l, "unitsAsked"),
            f(&l, "unitsAwarded"),
            f(&l, "pricePaid"),
            l.get("awardBucketId").and_then(Value::as_str).map(|a| format!(" -> bucket {a}")).unwrap_or_default()
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::receipt::tests as r;

    const BUCKET: &str = "00000005-0000-0006-0000-000700000008";
    const BID: &str = "0000000a-0000-000b-0000-000c0000000d";

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn next(seen: &r::Seen) -> (String, Value) {
        let (line, body) = seen.recv().unwrap();
        (line, if body.is_empty() { Value::Null } else { serde_json::from_str(&body).unwrap() })
    }

    fn auction_view(config: Value) -> Value {
        json!({"id": "a1", "bucketId": BUCKET, "status": "open", "config": config, "nextRoundAt": "2026-11-12T16:00:00Z",
               "roundsHeld": 0, "standingBids": 0, "createdAt": "2026-11-12T15:00:00Z", "updatedAt": "2026-11-12T15:00:00Z"})
    }

    fn bid_view(extra: Value) -> Value {
        let mut b = json!({"id": BID, "auctionId": "a1", "bucketId": BUCKET, "bidder": "k1", "units": 40, "minUnits": 0,
            "remaining": 40, "unitsAwarded": 0, "price": 7, "status": "standing", "statusReason": null,
            "createdAt": "x", "updatedAt": "x", "expiresAt": "2026-11-13T15:00:00Z", "resolvedAt": null,
            "awardBucketId": null, "keyCollected": false, "metadata": null, "payerBucketId": null, "escrow": null,
            "escrowReservationId": null});
        if let (Some(b), Some(e)) = (b.as_object_mut(), extra.as_object()) {
            b.extend(e.clone());
        }
        b
    }

    #[test]
    fn pairs_accept_dim_eq_n_and_json() {
        assert_eq!(pairs("tokens=1000, requests=10", "unit").unwrap(), json!({"tokens": 1000, "requests": 10}));
        assert_eq!(pairs("{\"tokens\": 2.5}", "unit").unwrap(), json!({"tokens": 2.5}));
        for bad in ["", "tokens", "tokens=x", "{}", "{\"t\": \"1\"}", "tokens=-1"] {
            assert!(pairs(bad, "unit").is_err(), "{bad}");
        }
    }

    #[test]
    fn set_on_a_bucket_without_an_auction_builds_the_whole_config() {
        let path = format!("/buckets/{BUCKET}/auction");
        let none = r#"{"error":"not_found","message":"this bucket has no auction"}"#.to_string();
        let answer = auction_view(json!({"kind": "quantity"})).to_string();
        let (core, seen) = r::fake_core(vec![("GET", path.clone(), 404, none), ("PUT", path.clone(), 200, answer)], 2);
        let a = execute(
            "auction",
            &Client::new(core, "k".into()),
            &flags(&[
                ("action", "set"), ("bucket-id", BUCKET), ("unit", "tokens=1000"), ("interval-secs", "60"),
                ("price-unit", "points"), ("reserve-price", "2"), ("pricing", "pay-as-bid"), ("funding", "funded"),
                ("award-expires-in", "600"), ("key-scopes", "consume,read"), ("lot", "5"),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(next(&seen).0, format!("GET {path}"));
        let (line, body) = next(&seen);
        assert_eq!(line, format!("PUT {path}"));
        assert_eq!(
            body,
            json!({"kind": "quantity", "unit": {"tokens": 1000}, "schedule": {"tag": "IntervalSecs", "contents": 60},
                   "priceUnit": "points", "reservePrice": 2, "pricing": "pay_as_bid", "funding": "funded", "lot": 5,
                   "award": {"expiresAfterSeconds": 600, "keyScopes": ["ScopeConsume", "ScopeRead"]}})
        );
        assert!(a.text.starts_with("auction set\nauction a1 on bucket"), "{}", a.text);
    }

    #[test]
    fn set_keeps_the_current_config_for_what_is_not_given() {
        let path = format!("/buckets/{BUCKET}/auction");
        let current = json!({"kind": "quantity", "unit": {"tokens": 10}, "schedule": {"tag": "IntervalSecs", "contents": 30},
            "priceUnit": "usd", "reservePrice": 1, "pricing": "uniform", "funding": "unfunded", "lot": "available",
            "award": {"expiresAfterSeconds": 3600, "keyScopes": ["ScopeConsume"]}, "visibility": "sealed", "class": "auction"});
        let (core, seen) = r::fake_core(
            vec![("GET", path.clone(), 200, auction_view(current.clone()).to_string()), ("PUT", path.clone(), 200, auction_view(current.clone()).to_string())],
            2,
        );
        execute(
            "auction",
            &Client::new(core, "k".into()),
            &flags(&[("action", "set"), ("bucket-id", BUCKET), ("reserve-price", "none"), ("class", "none"), ("award-expires-in", "120")]),
            None,
        )
        .unwrap();
        next(&seen);
        let (_, body) = next(&seen);
        let mut want = current;
        want["reservePrice"] = Value::Null;
        want["class"] = Value::Null;
        want["award"]["expiresAfterSeconds"] = json!(120);
        assert_eq!(body, want);
    }

    #[test]
    fn set_without_unit_schedule_or_price_unit_is_a_usage_error() {
        let path = format!("/buckets/{BUCKET}/auction");
        let none = r#"{"error":"not_found","message":"this bucket has no auction"}"#.to_string();
        let (core, _seen) = r::fake_core(vec![("GET", path, 404, none)], 1);
        let e = execute("auction", &Client::new(core, "k".into()), &flags(&[("action", "set"), ("bucket-id", BUCKET), ("unit", "t=1")]), None)
            .err()
            .unwrap();
        assert_eq!(e.exit_code(), 1);
        assert!(e.to_string().contains("--price-unit"), "{e}");
        assert!(!e.to_string().contains("--unit and"), "{e}");
    }

    #[test]
    fn get_on_a_bucket_without_an_auction_says_how_to_open_one() {
        let none = r#"{"error":"not_found","message":"this bucket has no auction"}"#.to_string();
        let (core, _seen) = r::fake_core(vec![("GET", format!("/buckets/{BUCKET}/auction"), 404, none)], 1);
        let e = execute("auction", &Client::new(core, "k".into()), &flags(&[("bucket-id", BUCKET)]), None).err().unwrap();
        assert!(e.to_string().contains("auction set --bucket-id"), "{e}");
    }

    #[test]
    fn a_bid_on_a_bucket_auction_is_a_price_for_the_bucket() {
        let text = bid_lines(&bid_view(json!({"auctionKind": "bucket", "units": 1, "remaining": 1, "price": 12})));
        assert!(text.contains("price: 12 for the whole bucket"), "{text}");
        assert!(!text.contains("units"), "{text}");
        for kind in [json!("quantity"), Value::Null] {
            let text = bid_lines(&bid_view(json!({"auctionKind": kind})));
            assert!(text.contains("units: 40 (min fill 0)") && text.contains("price: 7 per unit"), "{text}");
        }
    }

    #[test]
    fn a_bid_with_a_callback_shows_its_shortened_url() {
        let text = bid_lines(&bid_view(json!({"callbackUrlTruncated": "https://hooks.example.com/bids/\u{2026}?\u{2026}"})));
        assert!(text.contains("calls back: https://hooks.example.com/bids/\u{2026}?\u{2026}"), "{text}");
        assert!(!bid_lines(&bid_view(json!({}))).contains("calls back"));
    }

    #[test]
    fn place_sends_the_bid_and_lists_its_escrow() {
        let path = format!("/buckets/{BUCKET}/auction/bids");
        let answer = bid_view(json!({"payerBucketId": "p1", "escrow": 280, "escrowReservationId": "r1"}));
        let (core, seen) = r::fake_core(vec![("POST", path.clone(), 201, answer.to_string())], 1);
        let a = execute(
            "bid",
            &Client::new(core, "k".into()),
            &flags(&[
                ("action", "place"), ("bucket-id", BUCKET), ("units", "40"), ("price", "7"), ("min-units", "10"),
                ("expires-in", "3600"), ("payer-bucket-id", "p1"), ("metadata", "agent=a1"),
            ]),
            None,
        )
        .unwrap();
        let (line, body) = next(&seen);
        assert_eq!(line, format!("POST {path}"));
        assert_eq!(
            body,
            json!({"units": 40, "price": 7, "minUnits": 10, "expiresInSeconds": 3600, "payerBucketId": "p1", "metadata": {"agent": "a1"}})
        );
        assert!(a.text.contains("escrow held: 280"), "{}", a.text);
    }

    #[test]
    fn list_uses_only_an_explicit_bucket_filter() {
        let (core, seen) = r::fake_core(
            vec![
                ("GET", "/bids".to_string(), 200, "[]".to_string()),
                ("GET", format!("/bids?status=standing&bucket_id={BUCKET}&limit=5"), 200, format!("[{}]", bid_view(json!({})))),
            ],
            2,
        );
        let client = Client::new(core, "k".into());
        // A pinned bucket (the last argument) does not narrow the list.
        let a = execute("bid", &client, &flags(&[]), Some(BUCKET.into())).unwrap();
        assert_eq!(next(&seen).0, "GET /bids");
        assert_eq!(a.text, "this key: no bids");
        let a = execute("bids", &client, &flags(&[("status", "standing"), ("bucket-id", BUCKET), ("limit", "5")]), None).unwrap();
        assert_eq!(next(&seen).0, format!("GET /bids?status=standing&bucket_id={BUCKET}&limit=5"));
        assert!(a.text.contains(&format!("bid id: {BID}")), "{}", a.text);
    }

    #[test]
    fn change_cancel_and_key() {
        let (core, seen) = r::fake_core(
            vec![
                ("PATCH", format!("/bids/{BID}"), 200, bid_view(json!({"price": 9})).to_string()),
                ("DELETE", format!("/bids/{BID}"), 204, String::new()),
                ("POST", format!("/bids/{BID}/key"), 201, json!({"cakrId": "kid", "cakrName": "award", "cakrKey": "bk_secret", "cakrBucketId": "aw1"}).to_string()),
            ],
            4,
        );
        let client = Client::new(core, "k".into());
        let a = execute("bid", &client, &flags(&[("action", "change"), ("bid-id", BID), ("price", "9")]), None).unwrap();
        assert_eq!(next(&seen), (format!("PATCH /bids/{BID}"), json!({"price": 9})));
        assert!(a.text.contains("price: 9 per unit"), "{}", a.text);

        assert!(execute("bid", &client, &flags(&[("action", "change"), ("bid-id", BID)]), None).is_err());

        let a = execute("bid", &client, &flags(&[("action", "cancel"), ("bid-id", BID)]), None).unwrap();
        assert_eq!(next(&seen).0, format!("DELETE /bids/{BID}"));
        assert!(a.text.contains("cancelled"));

        let a = execute("bid", &client, &flags(&[("action", "key"), ("bid-id", BID)]), None).unwrap();
        assert_eq!(next(&seen).0, format!("POST /bids/{BID}/key"));
        assert!(a.text.contains("key: bk_secret"), "{}", a.text);
        assert!(a.text.contains("scoped to bucket: aw1"), "{}", a.text);

        let (core, _seen) = r::fake_core(
            vec![("POST", format!("/bids/{BID}/key"), 409, r#"{"error":"key_already_collected","message":"x"}"#.to_string())],
            1,
        );
        let e = execute("bid", &Client::new(core, "k".into()), &flags(&[("action", "key"), ("bid-id", BID)]), None).err().unwrap();
        assert!(e.to_string().contains("already collected"), "{e}");
    }

    #[test]
    fn rounds_list_and_one_round() {
        let round = json!({"id": "r1", "auctionId": "a1", "bucketId": BUCKET, "seq": 1, "clearedAt": "t", "lot": 100,
            "allocated": 100, "clearingPrice": 6, "proceeds": null, "pricing": "uniform", "bidCount": 2,
            "lines": [{"bidId": BID, "bidder": "k1", "price": 7, "unitsAsked": 40, "unitsAwarded": 40, "pricePaid": 6,
                       "awardBucketId": "aw1", "outcome": "won"}]});
        let (core, seen) = r::fake_core(
            vec![
                ("GET", format!("/buckets/{BUCKET}/auction/rounds?limit=1"), 200, format!("[{round}]")),
                ("GET", format!("/buckets/{BUCKET}/auction/rounds/r1"), 200, round.to_string()),
            ],
            2,
        );
        let client = Client::new(core, "k".into());
        let a = execute("auction", &client, &flags(&[("action", "rounds"), ("bucket-id", BUCKET), ("limit", "1")]), None).unwrap();
        next(&seen);
        assert!(a.text.contains(&format!("bid {BID}: won at 7 asked 40 awarded 40 paid 6 -> bucket aw1")), "{}", a.text);
        let a = execute("auction", &client, &flags(&[("action", "rounds"), ("bucket-id", BUCKET), ("round-id", "r1")]), None).unwrap();
        assert_eq!(next(&seen).0, format!("GET /buckets/{BUCKET}/auction/rounds/r1"));
        assert!(a.text.contains("clearing price: 6"), "{}", a.text);
    }

    const NONE: &str = r#"{"error":"not_found","message":"this bucket has no auction"}"#;

    fn bucket_config() -> Value {
        json!({"kind": "bucket", "closesAt": "2026-11-25T12:00:00Z", "reservePrice": 5, "pricing": "uniform",
               "priceUnit": "points", "funding": "unfunded", "visibility": "sealed",
               "award": {"expiresAt": "2026-12-01T00:00:00Z", "keyScopes": ["ScopeConsume"]}})
    }

    #[test]
    fn set_kind_bucket_sends_a_listing_and_nothing_of_the_quantity_kind() {
        let path = format!("/buckets/{BUCKET}/auction");
        let (core, seen) = r::fake_core(
            vec![("GET", path.clone(), 404, NONE.to_string()), ("PUT", path.clone(), 200, auction_view(bucket_config()).to_string())],
            2,
        );
        let a = execute(
            "auction",
            &Client::new(core, "k".into()),
            &flags(&[
                ("action", "set"), ("bucket-id", BUCKET), ("kind", "bucket"), ("closes-at", "2026-11-25T12:00:00Z"),
                ("award-expires-at", "2026-12-01T00:00:00Z"), ("price-unit", "points"), ("reserve-price", "5"),
                ("key-scopes", "consume"),
            ]),
            None,
        )
        .unwrap();
        next(&seen);
        let (_, body) = next(&seen);
        assert_eq!(
            body,
            json!({"kind": "bucket", "closesAt": "2026-11-25T12:00:00Z", "priceUnit": "points", "reservePrice": 5,
                   "award": {"expiresAt": "2026-12-01T00:00:00Z", "keyScopes": ["ScopeConsume"]}})
        );
        assert!(a.text.contains("sells the bucket itself, once, at: 2026-11-25T12:00:00Z"), "{}", a.text);
        assert!(a.text.contains("expire at 2026-12-01T00:00:00Z"), "{}", a.text);
    }

    #[test]
    fn set_kind_bucket_over_a_quantity_auction_drops_the_quantity_fields() {
        let path = format!("/buckets/{BUCKET}/auction");
        let current = json!({"kind": "quantity", "unit": {"tokens": 10}, "schedule": {"tag": "IntervalSecs", "contents": 30},
            "priceUnit": "usd", "reservePrice": 1, "pricing": "uniform", "funding": "funded", "lot": "available",
            "award": {"expiresAfterSeconds": 3600, "keyScopes": ["ScopeRead"]}, "visibility": "sealed", "class": "auction"});
        let (core, seen) = r::fake_core(
            vec![("GET", path.clone(), 200, auction_view(current).to_string()), ("PUT", path.clone(), 200, auction_view(bucket_config()).to_string())],
            2,
        );
        execute(
            "auction",
            &Client::new(core, "k".into()),
            &flags(&[("action", "set"), ("bucket-id", BUCKET), ("kind", "bucket"), ("closes-at", "2026-11-25T12:00:00Z"), ("award-expires-at", "2026-12-01T00:00:00Z")]),
            None,
        )
        .unwrap();
        next(&seen);
        let (_, body) = next(&seen);
        assert_eq!(
            body,
            json!({"kind": "bucket", "closesAt": "2026-11-25T12:00:00Z", "priceUnit": "usd", "reservePrice": 1, "pricing": "uniform",
                   "funding": "funded", "visibility": "sealed", "award": {"expiresAt": "2026-12-01T00:00:00Z", "keyScopes": ["ScopeRead"]}})
        );
    }

    #[test]
    fn set_on_a_listing_keeps_its_kind_and_close() {
        let path = format!("/buckets/{BUCKET}/auction");
        let (core, seen) = r::fake_core(
            vec![("GET", path.clone(), 200, auction_view(bucket_config()).to_string()), ("PUT", path.clone(), 200, auction_view(bucket_config()).to_string())],
            2,
        );
        execute("auction", &Client::new(core, "k".into()), &flags(&[("action", "set"), ("bucket-id", BUCKET), ("reserve-price", "8")]), None).unwrap();
        next(&seen);
        let (_, body) = next(&seen);
        let mut want = bucket_config();
        want["reservePrice"] = json!(8);
        assert_eq!(body, want);
    }

    #[test]
    fn set_closes_in_is_counted_from_now() {
        let path = format!("/buckets/{BUCKET}/auction");
        let (core, seen) = r::fake_core(
            vec![("GET", path.clone(), 404, NONE.to_string()), ("PUT", path.clone(), 200, auction_view(bucket_config()).to_string())],
            2,
        );
        let before = now_unix().unwrap();
        execute(
            "auction",
            &Client::new(core, "k".into()),
            &flags(&[("action", "set"), ("bucket-id", BUCKET), ("kind", "bucket"), ("closes-in", "3600"), ("award-expires-at", "2030-01-01T00:00:00Z"), ("price-unit", "p")]),
            None,
        )
        .unwrap();
        let after = now_unix().unwrap();
        next(&seen);
        let (_, body) = next(&seen);
        let got = body["closesAt"].as_str().unwrap().to_string();
        assert!(got == reservations::iso8601(before + 3600) || got == reservations::iso8601(after + 3600), "{got}");
    }

    #[test]
    fn set_refuses_a_flag_of_the_other_kind_before_any_put() {
        let path = format!("/buckets/{BUCKET}/auction");
        for (fl, kind, want) in [
            (vec![("kind", "bucket"), ("unit", "t=1")], "bucket", "--unit is for a quantity auction"),
            (vec![("kind", "bucket"), ("interval-secs", "60")], "bucket", "--interval-secs is for a quantity auction"),
            (vec![("kind", "bucket"), ("award-expires-in", "600")], "bucket", "--award-expires-in is for a quantity auction"),
            (vec![("kind", "bucket"), ("config", r#"{"lot": 3}"#)], "bucket", "--config's lot is for a quantity auction"),
            (vec![("closes-at", "2026-11-25T12:00:00Z")], "quantity", "--closes-at is for a bucket auction"),
            (vec![("award-expires-at", "2026-11-25T12:00:00Z")], "quantity", "--award-expires-at is for a bucket auction"),
        ] {
            // Only the GET: a refused flag never reaches a PUT.
            let (core, _seen) = r::fake_core(vec![("GET", path.clone(), 404, NONE.to_string())], 1);
            let mut fl = fl;
            fl.extend([("action", "set"), ("bucket-id", BUCKET)]);
            let e = execute("auction", &Client::new(core, "k".into()), &flags(&fl), None).err().unwrap();
            assert_eq!(e.exit_code(), 1, "{e}");
            assert!(e.to_string().contains(want), "{e}");
            assert!(e.to_string().contains(&format!("this one is {kind}")), "{e}");
        }
        let (core, _seen) = r::fake_core(vec![("GET", path.clone(), 404, NONE.to_string())], 1);
        let e = execute("auction", &Client::new(core, "k".into()), &flags(&[("action", "set"), ("bucket-id", BUCKET), ("kind", "lot")]), None)
            .err()
            .unwrap();
        assert!(e.to_string().contains("--kind must be quantity or bucket"), "{e}");
    }

    #[test]
    fn a_new_listing_needs_its_close_and_award_expiry() {
        let path = format!("/buckets/{BUCKET}/auction");
        let (core, _seen) = r::fake_core(vec![("GET", path, 404, NONE.to_string())], 1);
        let e = execute(
            "auction",
            &Client::new(core, "k".into()),
            &flags(&[("action", "set"), ("bucket-id", BUCKET), ("kind", "bucket"), ("closes-in", "60"), ("price-unit", "p")]),
            None,
        )
        .err()
        .unwrap();
        assert!(e.to_string().contains("--award-expires-at"), "{e}");
        assert!(!e.to_string().contains("--closes-at"), "{e}");
    }

    #[test]
    fn get_on_a_listing_prints_the_catalogue() {
        let mut view = auction_view(bucket_config());
        view["catalogue"] = json!({"resources": {"tokens": {"raCurrent": 400, "raMaximum": 1000, "raReserved": 25}},
            "status": "Active", "replenishConfig": null, "expiresAt": null, "awardExpiresAt": "2026-12-01T00:00:00Z",
            "keyScopes": ["ScopeConsume"]});
        let (core, _seen) = r::fake_core(vec![("GET", format!("/buckets/{BUCKET}/auction"), 200, view.to_string())], 1);
        let a = execute("auction", &Client::new(core, "k".into()), &flags(&[("bucket-id", BUCKET)]), None).unwrap();
        assert!(a.text.contains("catalogue (the bucket now): status Active, expires none"), "{}", a.text);
        assert!(a.text.contains("tokens: 400 of 1000 (25 reserved)"), "{}", a.text);
        assert!(a.text.contains("sold with: expiry 2026-12-01T00:00:00Z"), "{}", a.text);
        assert!(!a.text.contains("schedule:"), "{}", a.text);
    }

    #[test]
    fn place_on_a_listing_sends_no_units() {
        let path = format!("/buckets/{BUCKET}/auction/bids");
        let answer = bid_view(json!({"units": 1, "minUnits": 1, "remaining": 1, "price": 12}));
        let (core, seen) = r::fake_core(vec![("POST", path.clone(), 201, answer.to_string())], 1);
        execute("bid", &Client::new(core, "k".into()), &flags(&[("action", "place"), ("bucket-id", BUCKET), ("price", "12")]), None).unwrap();
        assert_eq!(next(&seen), (format!("POST {path}"), json!({"price": 12})));
    }
}
