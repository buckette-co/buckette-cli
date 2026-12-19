use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::Value;
use std::collections::HashMap;

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    println!("{}", text(client, args, bucket_id)?);
    Ok(())
}

/// The per-period ledger (core `GET /buckets/:id/periods` and
/// `GET /buckets/periods`). Two shapes, chosen by the flags:
///
/// * a bucket's own periods (open one first, then closed, newest first) when
///   none of `--window-days`, `--sort`, `--dimension`, `--include-open` is
///   given;
/// * the window summary, one row per bucket and dimension, otherwise.
///   `--bucket-id` narrows it only when passed explicitly (a pinned
///   bucket_id from config does not, since the window is tenant-wide by
///   default).
pub fn text(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<String, CliError> {
    let window = ["window-days", "sort", "dimension", "include-open"]
        .iter()
        .any(|k| args::value(args, k).is_some());
    if window {
        window_text(client, args)
    } else {
        let id = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
            CliError::Usage("periods needs --bucket-id (or a bucket_id pinned in config), or --window-days/--sort/--dimension for the tenant-wide summary".into())
        })?;
        bucket_text(client, args, &id)
    }
}

fn bucket_text(client: &Client, args: &HashMap<String, String>, id: &str) -> Result<String, CliError> {
    let mut path = format!("/buckets/{id}/periods");
    let mut sep = '?';
    for (flag, param) in [("limit", "limit"), ("before", "before"), ("subtree", "subtree")] {
        if let Some(v) = args::value(args, flag) {
            path.push_str(&format!("{sep}{param}={v}"));
            sep = '&';
        }
    }
    let resp = client.get(&path)?;
    let periods = resp
        .get("plPeriods")
        .and_then(Value::as_array)
        .ok_or_else(|| CliError::Api("expected plPeriods from GET /buckets/:id/periods".into()))?;
    if periods.is_empty() {
        return Ok("(no periods recorded)".to_string());
    }
    let mut lines = Vec::new();
    for p in periods {
        let start = s(p, "pvPeriodStart");
        let end = p.get("pvPeriodEnd").and_then(Value::as_str).unwrap_or("open");
        let kind = s(p, "pvKind");
        let partial = if p.get("pvPartial").and_then(Value::as_bool).unwrap_or(false) { " partial" } else { "" };
        lines.push(format!("period {start} -> {end} kind={kind}{partial}"));
        if let Some(dims) = p.get("pvDimensions").and_then(Value::as_object) {
            for (dim, d) in dims {
                lines.push(format!("  {dim}: {}", dimension_line(d)));
            }
        }
    }
    if let Some(next) = resp.get("plNextBefore").and_then(Value::as_str) {
        lines.push(format!("more: --before {next}"));
    }
    if resp.get("plSubtree").and_then(Value::as_bool).unwrap_or(false) {
        let under = resp.get("plSubtreeBuckets").and_then(Value::as_u64).unwrap_or(0);
        lines.push(format!(
            "subtree: each period also holds the flows of the {under} bucket(s) under this one (a scheduled period counts where it closed, any other where it started); balances (opening, closing, low) have no subtree sum and are left out; a move between two of them is in both moved-in and moved-out"
        ));
    }
    lines.push(
        "accuracy: classes are parts of consumed and shortfall, not additions (unclassed is the remainder; reservation commits are unclassed); shortfall is exact (consumes sent with an idempotency key); shortfall-unkeyed is an upper bound (every refused consume without a key, retries included). unspent = closing (closed period) or opening - consumed (open one); allowance cut with no extra shortfall = opening - low."
            .to_string(),
    );
    Ok(lines.join("\n"))
}

fn dimension_line(d: &Value) -> String {
    let mut parts = Vec::new();
    for (label, key) in [
        ("opening", "dpOpening"),
        ("closing", "dpClosing"),
        ("low", "dpLow"),
        ("credited", "dpCredited"),
        ("consumed", "dpConsumed"),
        ("shortfall", "dpShortfall"),
        ("shortfall-unkeyed", "dpShortfallUnkeyed"),
    ] {
        if let Some(v) = d.get(key).filter(|v| !v.is_null()) {
            parts.push(format!("{label}={v}"));
        }
    }
    let disc = d.get("dpDiscarded").map(Value::to_string).unwrap_or_else(|| "{}".to_string());
    parts.push(format!("discarded={disc}"));
    parts.push(overage_text(d, "dpOverage", "dpForgiven", "dpOverrun"));
    parts.retain(|p| !p.is_empty());
    let mut line = parts.join(" ");
    line.push_str(&classes_text(d.get("dpClasses"), d.get("dpUnclassed"), "dpClasses"));
    line
}

/// The per-class split a dimension or a window figure carries (core: classes
/// are parts of consumed/shortfall, `unclassed` is the remainder). Empty when
/// no class has a figure, so a bucket that declares none reads as before.
fn classes_text(classes: Option<&Value>, unclassed: Option<&Value>, _what: &str) -> String {
    let Some(map) = classes.and_then(Value::as_object).filter(|m| !m.is_empty()) else {
        return String::new();
    };
    let one = |name: &str, f: &Value| {
        // A class's overrun only when it has one, so other classes read as before.
        let overrun = match f.get("cfOverrun").and_then(Value::as_f64) {
            Some(o) if o != 0.0 => format!(" overrun={}", n(f, "cfOverrun")),
            _ => String::new(),
        };
        format!(
            "{name}[consumed={} shortfall={} shortfall-unkeyed={}{overrun}]",
            n(f, "cfConsumed"), n(f, "cfShortfall"), n(f, "cfShortfallUnkeyed"),
        )
    };
    let mut parts: Vec<String> = map.iter().map(|(k, f)| one(k, f)).collect();
    if let Some(u) = unclassed {
        parts.push(one("unclassed", u));
    }
    format!(" classes: {}", parts.join(" "))
}

/// A MeteredOverage dimension's figures: `overage=` (the part of consumed
/// that went below zero) and `forgiven=` (debt a reset wrote off), then
/// `overrun=` (used past the line by a commit, recorded and never charged:
/// not a part of consumed, so used = consumed + overrun). Each pair is
/// empty when zero or absent, so other dimensions read as before.
fn overage_text(d: &Value, overage: &str, forgiven: &str, overrun: &str) -> String {
    let num = |k: &str| d.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    let mut parts = Vec::new();
    if num(overage) != 0.0 || num(forgiven) != 0.0 {
        parts.push(format!("overage={} forgiven={}", n(d, overage), n(d, forgiven)));
    }
    if num(overrun) != 0.0 {
        parts.push(format!("overrun={}", n(d, overrun)));
    }
    parts.join(" ")
}

fn window_text(client: &Client, args: &HashMap<String, String>) -> Result<String, CliError> {
    let mut path = "/buckets/periods".to_string();
    let mut sep = '?';
    for (flag, param) in [
        ("window-days", "window_days"),
        ("bucket-id", "bucket_id"),
        ("dimension", "dimension"),
        ("sort", "sort"),
        ("limit", "limit"),
        ("include-open", "include_open"),
    ] {
        if let Some(v) = args::value(args, flag) {
            path.push_str(&format!("{sep}{param}={v}"));
            sep = '&';
        }
    }
    let resp = client.get(&path)?;
    let rows = resp
        .get("lgRows")
        .and_then(Value::as_array)
        .ok_or_else(|| CliError::Api("expected lgRows from GET /buckets/periods".into()))?;
    let mut lines = vec![format!(
        "window {} -> {} ({} days, limited by {}), sort={}, open period {}",
        s(&resp, "lgSince"),
        s(&resp, "lgUntil"),
        resp.get("lgWindowDays").map(Value::to_string).unwrap_or_else(|| "?".into()),
        s(&resp, "lgWindowLimitedBy"),
        s(&resp, "lgSort"),
        if resp.get("lgIncludesOpen").and_then(Value::as_bool).unwrap_or(false) { "included" } else { "excluded" },
    )];
    if rows.is_empty() {
        lines.push("(no rows)".to_string());
    }
    for r in rows {
        let title = r.get("lrTitle").and_then(Value::as_str).unwrap_or("");
        lines.push(format!(
            "{} {} ({}) dim={} periods={} low={}",
            s(r, "lrBucketId"),
            title,
            s(r, "lrStatus"),
            s(r, "lrDimension"),
            r.get("lrPeriods").map(Value::to_string).unwrap_or_else(|| "?".into()),
            r.get("lrLow").map(Value::to_string).unwrap_or_else(|| "null".into()),
        ));
        for (label, key) in [("own", "lrOwn"), ("subtree", "lrSubtree")] {
            if let Some(f) = r.get(key) {
                let ov = overage_text(f, "lfOverage", "lfForgiven", "lfOverrun");
                lines.push(format!(
                    "  {label}: credited={} consumed={} shortfall={} shortfall-unkeyed={} discarded={}{}",
                    n(f, "lfCredited"), n(f, "lfConsumed"), n(f, "lfShortfall"), n(f, "lfShortfallUnkeyed"),
                    f.get("lfDiscarded").map(Value::to_string).unwrap_or_else(|| "{}".into()),
                    if ov.is_empty() { String::new() } else { format!(" {ov}") },
                ));
                let c = classes_text(f.get("lfClasses"), f.get("lfUnclassed"), "lfClasses");
                if !c.is_empty() {
                    lines.push(format!("    {label}{c}"));
                }
            }
        }
    }
    if resp.get("lgTruncated").and_then(Value::as_bool).unwrap_or(false) {
        lines.push("(truncated: more rows matched, raise --limit)".to_string());
    }
    Ok(lines.join("\n"))
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("?")
}

fn n(v: &Value, k: &str) -> String {
    v.get(k).map(Value::to_string).unwrap_or_else(|| "0".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn overage_figures_only_when_present() {
        let plain = json!({ "dpConsumed": 5, "dpDiscarded": {} });
        assert_eq!(dimension_line(&plain), "consumed=5 discarded={}");
        let metered = json!({ "dpConsumed": 50, "dpDiscarded": {}, "dpOverage": 30, "dpForgiven": 0 });
        assert_eq!(dimension_line(&metered), "consumed=50 discarded={} overage=30 forgiven=0");
    }

    #[test]
    fn overrun_is_shown_beside_consumed_and_per_class() {
        let d = json!({
            "dpConsumed": 35, "dpDiscarded": {}, "dpOverage": 20, "dpForgiven": 0, "dpOverrun": 20,
            "dpClasses": {"batch": {"cfConsumed": 35, "cfShortfall": 0, "cfShortfallUnkeyed": 0, "cfOverrun": 20}},
        });
        assert_eq!(
            dimension_line(&d),
            "consumed=35 discarded={} overage=20 forgiven=0 overrun=20 classes: batch[consumed=35 shortfall=0 shortfall-unkeyed=0 overrun=20]"
        );
        let only = json!({ "dpConsumed": 1, "dpDiscarded": {}, "dpOverrun": 2 });
        assert_eq!(dimension_line(&only), "consumed=1 discarded={} overrun=2");
    }
}
