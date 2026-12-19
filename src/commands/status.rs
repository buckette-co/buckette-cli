use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::Value;
use std::collections::HashMap;

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    println!("{}", text(client, args, bucket_id)?);
    Ok(())
}

/// Same lookup as `run`, but returns the rendered text instead of printing
/// it — the shape `commands::mcp`'s `status` tool needs, since it can't let
/// this write to the process's real stdout (that stream carries only
/// JSON-RPC frames in MCP mode).
pub fn text(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<String, CliError> {
    let bucket_id = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage("status needs --bucket-id (or a bucket_id pinned in config)".into())
    })?;

    let stats = client.get(&format!("/buckets/{bucket_id}/stats"))?;
    // A second call, only for the opt-in "buckette/promised" display
    // convention — /stats has no metadata on
    // it, so reading a bucket's promise means reading the bucket itself.
    // Buckets that never set the key pay this call and get nothing extra
    // printed for it; that's the same trade-off `metadata get` already
    // makes for its one call, just paid unconditionally here since there's
    // no cheaper way to know in advance whether the key is set.
    // The same read also gives each dimension's mode and, on a
    // MeteredOverage one, its overage line.
    let bucket = client.get(&format!("/buckets/{bucket_id}"))?;
    let promised = bucket
        .get("bucketMetadata")
        // "buckette/promised", or "budgetz/promised" on a bucket nobody
        // has rewritten since the rename.
        .and_then(|m| super::metadata::lookup_reserved(m, "promised"))
        .and_then(Value::as_object)
        .cloned();
    let mut out = format_stats(&bucket_id, &stats, bucket.get("bucketResources"), promised.as_ref());
    // The pacing curve, when one is set.
    if let Some(line) = super::pacing_curve::status_line(bucket.get("bucketReplenishConfig")) {
        out.push_str(&line);
    }
    Ok(out)
}

fn format_stats(
    bucket_id: &str,
    stats: &Value,
    resources: Option<&Value>,
    promised: Option<&serde_json::Map<String, Value>>,
) -> String {
    let mut out = format!("bucket {bucket_id}");
    let balance = stats.get("bsCurrentBalance").and_then(Value::as_object);
    let fraction = stats.get("bsFractionRemaining").and_then(Value::as_object);
    let Some(balance) = balance else {
        out.push_str("\n  (no balance data)");
        return out;
    };
    let mut dims: Vec<&String> = balance.keys().collect();
    dims.sort();
    for dim in dims {
        let current = balance.get(dim).cloned().unwrap_or(Value::Null);
        match fraction.and_then(|f| f.get(dim)) {
            Some(pct) => out.push_str(&format!("\n  {dim}: current={current} remaining%={pct}")),
            None => out.push_str(&format!("\n  {dim}: current={current}")),
        }
        out.push_str(&format_reserved(resources.and_then(|r| r.get(dim))));
        out.push_str(&format_available(resources.and_then(|r| r.get(dim)), &current));
        out.push_str(&format_overage(stats, resources.and_then(|r| r.get(dim)), dim));
    }
    out.push_str(&format_promised(stats, promised));
    out
}

/// ` reserved=N` when open reservations hold part of the dimension
/// (`raReserved`): what other consumers can take is current minus that.
fn format_reserved(resource: Option<&Value>) -> String {
    match resource.and_then(|r| r.get("raReserved")).filter(|v| v.as_f64().is_some_and(|f| f != 0.0)) {
        Some(r) => format!(" reserved={r}"),
        None => String::new(),
    }
}

/// A dimension's `raAvailable` (current minus reserved, unclamped) as the
/// bucket read gives it, else that subtraction, for a core older than the
/// field. A missing current or reserved counts as 0. `drain` and `pack` take
/// what they may consume from this.
pub fn ra_available(ra: &Value) -> f64 {
    ra.get("raAvailable").and_then(Value::as_f64).unwrap_or_else(|| {
        ra.get("raCurrent").and_then(Value::as_f64).unwrap_or(0.0)
            - ra.get("raReserved").and_then(Value::as_f64).unwrap_or(0.0)
    })
}

/// ` available=N`, what other consumers can take now: the bucket read's
/// `raAvailable` (current minus reserved, unclamped). A core older than the
/// field does not send it, and then the same subtraction is done here, from
/// the read's `raCurrent` (else the stats balance) and `raReserved`. Empty
/// when the bucket read has no entry for the dimension, or no number to
/// compute from: nothing is guessed.
fn format_available(resource: Option<&Value>, balance: &Value) -> String {
    let Some(ra) = resource else { return String::new() };
    if let Some(a) = ra.get("raAvailable").filter(|v| v.is_number()) {
        return format!(" available={a}");
    }
    let current = ra.get("raCurrent").and_then(Value::as_f64).or_else(|| balance.as_f64());
    let reserved = ra.get("raReserved").and_then(Value::as_f64).unwrap_or(0.0);
    match current {
        Some(c) => format!(" available={}", c - reserved),
        None => String::new(),
    }
}

/// A MeteredOverage dimension's line and all-time overage, appended to its
/// balance line: ` mode=MeteredOverage line=100 overage-all-time=30
/// forgiven-all-time=0`, then `overrun-limit=<n> overrun-all-time=<n>` when
/// the dimension books overrun. `line=none` means unbounded (never refused). Empty
/// for the other two modes, so their line reads as before. The period's own
/// overage is in `periods` (dpOverage).
fn format_overage(stats: &Value, ra: Option<&Value>, dim: &str) -> String {
    let Some(ra) = ra else { return String::new() };
    if ra.get("raMode").and_then(Value::as_str) != Some("MeteredOverage") {
        return String::new();
    }
    let line = ra
        .get("raOverageLimit")
        .filter(|v| !v.is_null())
        .map(Value::to_string)
        .unwrap_or_else(|| "none".into());
    let all_time = |key: &str| {
        stats.get(key).and_then(|m| m.get(dim)).map(Value::to_string).unwrap_or_else(|| "0".into())
    };
    let mut out = format!(
        " mode=MeteredOverage line={line} overage-all-time={} forgiven-all-time={}",
        all_time("bsTotalOverageAllTime"),
        all_time("bsTotalForgivenAllTime"),
    );
    // Overrun: used past the line by a commit, recorded and never charged
    // (not part of consumed). Shown where the dimension books it, or a
    // total was recorded before its limit was removed.
    let overrun_limit = ra.get("raOverrunLimit").filter(|v| !v.is_null());
    let overrun_total = stats.get("bsTotalOverrunAllTime").and_then(|m| m.get(dim));
    if let Some(l) = overrun_limit {
        out.push_str(&format!(" overrun-limit={l}"));
    }
    if overrun_limit.is_some() || overrun_total.is_some() {
        out.push_str(&format!(" overrun-all-time={}", all_time("bsTotalOverrunAllTime")));
    }
    out
}

/// Renders the "buckette/promised" convention documented in `GET
/// /help/metadata`: per dimension present in *both* the promised object and
/// the bucket, promised/consumed/% and, when consumed exceeds it, the
/// overspend. Deliberately compares against `bsTotalConsumedAllTime`, never
/// `bsTotalReplenishedAllTime` — the latter records requested refill
/// amounts, not what a capped/rejected refill actually credited, so it must
/// not feed this computation (see the help topic; the Console renders the
/// same convention).
/// A dimension with no numeric promised entry, or not present on the
/// bucket's all-time consumed figures, is silently skipped — this is a
/// display convention, not validation, so a malformed or partial
/// `buckette/promised` degrades rather than errors.
fn format_promised(stats: &Value, promised: Option<&serde_json::Map<String, Value>>) -> String {
    let Some(promised) = promised else { return String::new() };
    let consumed_all_time = stats.get("bsTotalConsumedAllTime").and_then(Value::as_object);
    let mut dims: Vec<&String> = promised.keys().collect();
    dims.sort();
    let mut out = String::new();
    for dim in dims {
        let Some(p) = promised.get(dim).and_then(Value::as_f64) else { continue };
        let Some(consumed) = consumed_all_time.and_then(|c| c.get(dim)).and_then(Value::as_f64) else { continue };
        let pct = if p != 0.0 { format!(" ({:.0}%)", consumed / p * 100.0) } else { String::new() };
        let overspend = consumed - p;
        if overspend > 0.0 {
            out.push_str(&format!(
                "\n  {dim}: promised={p} consumed={consumed}{pct} overspend={overspend}"
            ));
        } else {
            out.push_str(&format!("\n  {dim}: promised={p} consumed={consumed}{pct}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn no_promised_key_prints_nothing_extra() {
        let stats = json!({ "bsTotalConsumedAllTime": { "usd": 1200.0 } });
        assert_eq!(format_promised(&stats, None), "");
    }

    #[test]
    fn within_promise_has_no_overspend_line() {
        let stats = json!({ "bsTotalConsumedAllTime": { "usd": 800.0 } });
        let promised = json!({ "usd": 1000.0 }).as_object().unwrap().clone();
        assert_eq!(
            format_promised(&stats, Some(&promised)),
            "\n  usd: promised=1000 consumed=800 (80%)"
        );
    }

    #[test]
    fn overshoot_reports_overspend() {
        let stats = json!({ "bsTotalConsumedAllTime": { "usd": 1200.0 } });
        let promised = json!({ "usd": 1000.0 }).as_object().unwrap().clone();
        assert_eq!(
            format_promised(&stats, Some(&promised)),
            "\n  usd: promised=1000 consumed=1200 (120%) overspend=200"
        );
    }

    #[test]
    fn non_numeric_and_dimensions_missing_from_stats_are_skipped() {
        let stats = json!({ "bsTotalConsumedAllTime": { "usd": 500.0 } });
        let promised = json!({ "usd": 1000.0, "tokens": "not a number", "gpu_hours": 5.0 })
            .as_object()
            .unwrap()
            .clone();
        // "tokens" isn't numeric, "gpu_hours" has a promise but no consumed
        // figure on the bucket at all — both silently skipped, only "usd"
        // (present and numeric on both sides) is rendered.
        assert_eq!(
            format_promised(&stats, Some(&promised)),
            "\n  usd: promised=1000 consumed=500 (50%)"
        );
    }

    #[test]
    fn full_status_text_appends_promised_section_after_balance() {
        let stats = json!({
            "bsCurrentBalance": { "usd": 300.0 },
            "bsFractionRemaining": { "usd": 0.3 },
            "bsTotalConsumedAllTime": { "usd": 1200.0 }
        });
        let promised = json!({ "usd": 1000.0 }).as_object().unwrap().clone();
        assert_eq!(
            format_stats("bucket-1", &stats, None, Some(&promised)),
            "bucket bucket-1\n  usd: current=300.0 remaining%=0.3\n  usd: promised=1000 consumed=1200 (120%) overspend=200"
        );
    }

    #[test]
    fn metered_overage_dimension_shows_line_and_overage() {
        let stats = json!({
            "bsCurrentBalance": { "usd": -30.0, "tokens": 5.0 },
            "bsTotalOverageAllTime": { "usd": 30.0 }
        });
        let resources = json!({
            "usd": { "raMode": "MeteredOverage", "raOverageLimit": 100 },
            "tokens": { "raMode": "Locking" }
        });
        assert_eq!(
            format_stats("b", &stats, Some(&resources), None),
            "bucket b\n  tokens: current=5.0 available=5\n  usd: current=-30.0 available=-30 mode=MeteredOverage line=100 overage-all-time=30.0 forgiven-all-time=0"
        );
        let unbounded = json!({ "usd": { "raMode": "MeteredOverage" } });
        assert!(format_stats("b", &stats, Some(&unbounded), None).contains("line=none"));
    }

    #[test]
    fn an_overrun_limit_shows_with_the_all_time_overrun() {
        let stats = json!({
            "bsCurrentBalance": { "usd": -20.0 },
            "bsTotalOverageAllTime": { "usd": 20.0 },
            "bsTotalOverrunAllTime": { "usd": 25.0 }
        });
        let resources = json!({ "usd": { "raMode": "MeteredOverage", "raOverageLimit": 20, "raOverrunLimit": 100 } });
        assert!(
            format_stats("b", &stats, Some(&resources), None)
                .ends_with("line=20 overage-all-time=20.0 forgiven-all-time=0 overrun-limit=100 overrun-all-time=25.0"),
            "{}",
            format_stats("b", &stats, Some(&resources), None)
        );
        // No limit and no total: the line reads as before.
        let none = json!({ "bsCurrentBalance": { "usd": 1 } });
        let plain = json!({ "usd": { "raMode": "MeteredOverage", "raOverageLimit": 20 } });
        assert!(!format_stats("b", &none, Some(&plain), None).contains("overrun"));
    }

    #[test]
    fn a_held_dimension_shows_what_is_reserved() {
        let stats = json!({ "bsCurrentBalance": { "usd": 10, "tokens": 5 } });
        let resources = json!({ "usd": { "raMode": "Locking", "raReserved": 5 }, "tokens": { "raMode": "Locking", "raReserved": 0 } });
        assert_eq!(
            format_stats("b", &stats, Some(&resources), None),
            "bucket b\n  tokens: current=5 available=5\n  usd: current=10 reserved=5 available=5"
        );
    }

    #[test]
    fn available_is_read_from_the_bucket_when_sent() {
        // The core's value wins, even where the stats balance (a second
        // read) has moved since; the subtraction is only for an older core.
        let stats = json!({ "bsCurrentBalance": { "usd": 10 } });
        let resources = json!({ "usd": { "raMode": "Locking", "raCurrent": 9, "raReserved": 5, "raAvailable": 4 } });
        assert_eq!(
            format_stats("b", &stats, Some(&resources), None),
            "bucket b\n  usd: current=10 reserved=5 available=4"
        );
        let older = json!({ "usd": { "raMode": "Locking", "raCurrent": 9, "raReserved": 5 } });
        assert_eq!(
            format_stats("b", &stats, Some(&older), None),
            "bucket b\n  usd: current=10 reserved=5 available=4"
        );
        // No bucket read at all: nothing printed, as before.
        assert_eq!(format_stats("b", &stats, None, None), "bucket b\n  usd: current=10");
    }
}
