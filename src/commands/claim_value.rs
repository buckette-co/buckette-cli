//! `claim-value`: value against spend. What the
//! value recorded on claims says about what was granted and what was
//! refused, over a window: claims per outcome (with the unvalued apart), the
//! value of each kind per outcome, the amounts consumed and short behind each
//! kind, and the refused or expired claims ranked by value per kind.
//!
//! One buckette-core call, `GET /buckets/claim-value` (scope read).
//! Tenant-wide unless `--bucket-id` names a bucket, whose subtree
//! is then read; a pinned bucket_id is deliberately not used, so the default
//! answer is the whole tenant. `execute` prints nothing and returns the
//! server's JSON with its text rendering, so the MCP tool reuses it.

use crate::api::Client;
use crate::args;
use crate::commands::breakdown::{encode, render, Answer};
use crate::error::CliError;
use serde_json::Value;
use std::collections::HashMap;

pub fn run(client: &Client, args: &HashMap<String, String>) -> Result<(), CliError> {
    let answer = execute(client, args)?;
    println!("{}", render(&answer, args)?);
    Ok(())
}

pub fn path(args: &HashMap<String, String>) -> String {
    let mut params = Vec::new();
    for (flag, param) in [("window-days", "window_days"), ("bucket-id", "bucket_id"), ("limit", "limit")] {
        if let Some(v) = args::value(args, flag) {
            params.push(format!("{param}={}", encode(v)));
        }
    }
    if params.is_empty() {
        "/buckets/claim-value".to_string()
    } else {
        format!("/buckets/claim-value?{}", params.join("&"))
    }
}

pub fn execute(client: &Client, args: &HashMap<String, String>) -> Result<Answer, CliError> {
    let json = client.get(&path(args))?;
    let text = format_text(&json)?;
    Ok(Answer { text, json })
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("?")
}

fn n(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}

fn num(v: &Value, k: &str) -> String {
    v.get(k).map(Value::to_string).unwrap_or_else(|| "?".to_string())
}

fn amounts(m: Option<&Value>) -> String {
    match m.and_then(Value::as_object) {
        Some(o) if !o.is_empty() => o.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" "),
        _ => "-".to_string(),
    }
}

fn rows<'a>(r: &'a Value, k: &str) -> Result<&'a Vec<Value>, CliError> {
    r.get(k)
        .and_then(Value::as_array)
        .ok_or_else(|| CliError::Api(format!("expected {k} from GET /buckets/claim-value")))
}

pub fn format_text(r: &Value) -> Result<String, CliError> {
    let outcomes = rows(r, "cvOutcomes")?;
    let kinds = rows(r, "cvKinds")?;
    let amounts_rows = rows(r, "cvAmounts")?;
    let top = rows(r, "cvTopRefused")?;

    let mut head = format!("claim value over the last {} days ({})", n(r, "cvWindowDays"), s(r, "cvWindowLimitedBy"));
    if let Some(b) = r.get("cvBucketId").and_then(Value::as_str) {
        head.push_str(&format!(", bucket {b} and the buckets under it"));
    }
    let mut lines = vec![head, format!("  from {} to {}", s(r, "cvSince"), s(r, "cvUntil"))];

    lines.push("claims per outcome:".to_string());
    if outcomes.is_empty() {
        lines.push("  (no claim decided in the window)".to_string());
    }
    for o in outcomes {
        lines.push(format!("  {} claims={} unvalued={}", s(o, "cvoOutcome"), n(o, "cvoClaims"), n(o, "cvoUnvalued")));
    }

    lines.push("value per kind and outcome:".to_string());
    if kinds.is_empty() {
        lines.push("  (no claim carried a value)".to_string());
    }
    for k in kinds {
        lines.push(format!(
            "  {} {} claims={} value={}",
            s(k, "cvkKind"),
            s(k, "cvkOutcome"),
            n(k, "cvkClaims"),
            num(k, "cvkValue")
        ));
    }

    lines.push("amounts per kind and dimension:".to_string());
    if amounts_rows.is_empty() {
        lines.push("  (none)".to_string());
    }
    for a in amounts_rows {
        let kind = a.get("cvaKind").and_then(Value::as_str).unwrap_or("(unvalued)");
        lines.push(format!(
            "  {kind} {} consumed={} short={}",
            s(a, "cvaDimension"),
            num(a, "cvaConsumed"),
            num(a, "cvaShortfall")
        ));
    }

    lines.push(format!(
        "most valuable refused or expired claims (top {} per kind):",
        n(r, "cvLimit")
    ));
    if top.is_empty() {
        lines.push("  (none)".to_string());
    }
    for t in top {
        let buckets = t
            .get("cvrBuckets")
            .and_then(Value::as_array)
            .map(|b| b.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(","))
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| "-".to_string());
        lines.push(format!(
            "  {} #{} {} value: {} claim {} at {} buckets={} short: {}",
            s(t, "cvrKind"),
            n(t, "cvrRank"),
            s(t, "cvrOutcome"),
            amounts(t.get("cvrValue")),
            s(t, "cvrClaimId"),
            s(t, "cvrAt"),
            buckets,
            amounts(t.get("cvrShortfall")),
        ));
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn path_carries_only_the_given_parameters() {
        assert_eq!(path(&args(&[])), "/buckets/claim-value");
        assert_eq!(
            path(&args(&[("window-days", "30"), ("bucket-id", "b1"), ("limit", "5")])),
            "/buckets/claim-value?window_days=30&bucket_id=b1&limit=5"
        );
        // A pinned bucket_id in the config never reaches this path: only
        // the flag narrows.
        assert_eq!(path(&args(&[("limit", "3")])), "/buckets/claim-value?limit=3");
    }

    #[test]
    fn text_has_the_four_sections() {
        let r = json!({
            "cvWindowDays": 7, "cvWindowLimitedBy": "default",
            "cvSince": "2026-11-08T00:00:00Z", "cvUntil": "2026-11-15T00:00:00Z",
            "cvBucketId": "b1", "cvLimit": 20,
            "cvOutcomes": [
                {"cvoOutcome": "granted", "cvoClaims": 4, "cvoUnvalued": 1},
                {"cvoOutcome": "refused", "cvoClaims": 2, "cvoUnvalued": 0}
            ],
            "cvKinds": [{"cvkKind": "eur", "cvkOutcome": "refused", "cvkClaims": 2, "cvkValue": 340.5}],
            "cvAmounts": [
                {"cvaKind": "eur", "cvaDimension": "tokens", "cvaConsumed": 0, "cvaShortfall": 120},
                {"cvaKind": null, "cvaDimension": "tokens", "cvaConsumed": 30, "cvaShortfall": 0}
            ],
            "cvTopRefused": [{
                "cvrKind": "eur", "cvrRank": 1, "cvrClaimId": "c-1", "cvrOutcome": "refused",
                "cvrValue": {"eur": 300}, "cvrAt": "2026-11-14T10:00:00Z",
                "cvrBuckets": ["b1", "b2"], "cvrShortfall": {"tokens": 100}
            }]
        });
        let t = format_text(&r).unwrap();
        assert!(t.starts_with("claim value over the last 7 days (default), bucket b1 and the buckets under it"), "{t}");
        assert!(t.contains("  granted claims=4 unvalued=1"), "{t}");
        assert!(t.contains("  eur refused claims=2 value=340.5"), "{t}");
        assert!(t.contains("  eur tokens consumed=0 short=120"), "{t}");
        assert!(t.contains("  (unvalued) tokens consumed=30 short=0"), "{t}");
        assert!(t.contains("top 20 per kind"), "{t}");
        assert!(
            t.contains("  eur #1 refused value: eur=300 claim c-1 at 2026-11-14T10:00:00Z buckets=b1,b2 short: tokens=100"),
            "{t}"
        );
    }

    #[test]
    fn empty_answer_says_so() {
        let r = json!({
            "cvWindowDays": 365, "cvWindowLimitedBy": "history_retention",
            "cvSince": "a", "cvUntil": "b", "cvBucketId": null, "cvLimit": 20,
            "cvOutcomes": [], "cvKinds": [], "cvAmounts": [], "cvTopRefused": []
        });
        let t = format_text(&r).unwrap();
        assert!(t.starts_with("claim value over the last 365 days (history_retention)\n"), "{t}");
        assert!(t.contains("(no claim decided in the window)"));
        assert!(t.contains("(no claim carried a value)"));
    }

    #[test]
    fn a_wrong_answer_is_an_api_error() {
        assert!(matches!(format_text(&json!({"cvOutcomes": []})), Err(CliError::Api(_))));
    }
}
