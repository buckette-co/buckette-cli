//! `breakdown`: what a bucket consumed, grouped
//! by the value one key had in each consume's caller metadata (`crMetadata`,
//! a commit's `crqMetadata`): spend per session, model or worktree.
//!
//! One buckette-core call, `GET /buckets/:id/consume-breakdown?key=...` (scope
//! read). `execute` prints nothing and returns the server's JSON with its text
//! rendering, so the MCP tool reuses it.

use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::Value;
use std::collections::HashMap;

pub struct Answer {
    pub text: String,
    pub json: Value,
}

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    let answer = execute(client, args, bucket_id)?;
    println!("{}", render(&answer, args)?);
    Ok(())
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

pub fn execute(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<Answer, CliError> {
    let bucket = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage("breakdown needs --bucket-id (or a bucket_id pinned in config)".into())
    })?;
    let key = args::value(args, "key").ok_or_else(|| {
        CliError::Usage("breakdown needs --key <metadata key> (for example session, model or worktree)".into())
    })?;
    if args::value(args, "periods-back").is_some() && args::value(args, "window-days").is_some() {
        return Err(CliError::Usage("--periods-back and --window-days are mutually exclusive".into()));
    }
    let mut path = format!("/buckets/{bucket}/consume-breakdown?key={}", encode(key));
    for (flag, param) in [
        ("dimension", "dimension"),
        ("periods-back", "periods_back"),
        ("window-days", "window_days"),
        ("subtree", "subtree"),
        ("limit", "limit"),
    ] {
        if let Some(v) = args::value(args, flag) {
            path.push_str(&format!("&{param}={}", encode(v)));
        }
    }
    let json = client.get(&path)?;
    let text = format_text(&bucket, &json)?;
    Ok(Answer { text, json })
}

pub fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn amounts(m: Option<&Value>) -> String {
    match m.and_then(Value::as_object) {
        Some(o) if !o.is_empty() => o.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" "),
        _ => "-".to_string(),
    }
}

pub fn format_text(bucket: &str, r: &Value) -> Result<String, CliError> {
    let groups = r
        .get("brGroups")
        .and_then(Value::as_array)
        .ok_or_else(|| CliError::Api("expected brGroups from GET /buckets/:id/consume-breakdown".into()))?;
    let key = r.get("brKey").and_then(Value::as_str).unwrap_or("?");
    let when = match (r.get("brPeriodsBack").and_then(Value::as_i64), r.get("brWindowDays").and_then(Value::as_i64)) {
        (Some(0), _) => "the open period".to_string(),
        (Some(n), _) => format!("the period {n} back"),
        (_, Some(d)) => format!("the last {d} days"),
        _ => "the window".to_string(),
    };
    let mut head = format!("bucket {bucket}: consumption by {key}, {when}");
    if let Some(d) = r.get("brDimension").and_then(Value::as_str) {
        head.push_str(&format!(", dimension {d}"));
    }
    if r.get("brSubtree").and_then(Value::as_bool).unwrap_or(false) {
        head.push_str(", with the buckets under it");
    }
    let mut lines = vec![head];
    match r.get("brSince").and_then(Value::as_str) {
        Some(since) => lines.push(format!(
            "  from {since} to {}",
            r.get("brUntil").and_then(Value::as_str).unwrap_or("?")
        )),
        None => lines.push("  (nothing read: the bucket has no such period on record)".to_string()),
    }
    if groups.is_empty() {
        lines.push(format!("  (no consume carried {key})"));
    }
    for g in groups {
        lines.push(format!(
            "  {} consumes={} {}",
            g.get("bgValue").and_then(Value::as_str).unwrap_or("?"),
            g.get("bgConsumes").and_then(Value::as_u64).unwrap_or(0),
            amounts(g.get("bgConsumed")),
        ));
    }
    if let Some(o) = r.get("brOther").filter(|o| o.get("btConsumes").and_then(Value::as_u64).unwrap_or(0) > 0) {
        lines.push(format!(
            "  other ({} more values) consumes={} {}",
            o.get("btValues").and_then(Value::as_u64).unwrap_or(0),
            o.get("btConsumes").and_then(Value::as_u64).unwrap_or(0),
            amounts(o.get("btConsumed")),
        ));
    }
    if let Some(u) = r.get("brUnattributed").filter(|u| u.get("btConsumes").and_then(Value::as_u64).unwrap_or(0) > 0) {
        lines.push(format!(
            "  unattributed (no {key}) consumes={} {}",
            u.get("btConsumes").and_then(Value::as_u64).unwrap_or(0),
            amounts(u.get("btConsumed")),
        ));
    }
    lines.push(format!(
        "  {} distinct value(s); showing the first {}",
        r.get("brDistinctValues").and_then(Value::as_u64).unwrap_or(0),
        r.get("brLimit").and_then(Value::as_u64).unwrap_or(0),
    ));
    if let Some(a) = r.get("brAccuracy").and_then(Value::as_str) {
        lines.push(format!("accuracy: {a}"));
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_lists_groups_other_and_unattributed() {
        let r = json!({
            "brKey": "session", "brSubtree": true, "brDimension": "usd", "brPeriodsBack": 0,
            "brSince": "2026-11-01T00:00:00Z", "brUntil": "2026-11-01T12:00:00Z", "brLimit": 1,
            "brGroups": [{"bgValue": "s-1", "bgConsumes": 3, "bgConsumed": {"usd": 4.5}}],
            "brOther": {"btValues": 2, "btConsumes": 2, "btConsumed": {"usd": 1}},
            "brUnattributed": {"btValues": 0, "btConsumes": 1, "btConsumed": {"usd": 0.5}},
            "brDistinctValues": 3, "brAccuracy": "read from the event log"
        });
        let t = format_text("b1", &r).unwrap();
        assert!(t.starts_with("bucket b1: consumption by session, the open period, dimension usd, with the buckets under it"));
        assert!(t.contains("  s-1 consumes=3 usd=4.5"));
        assert!(t.contains("other (2 more values) consumes=2 usd=1"));
        assert!(t.contains("unattributed (no session) consumes=1 usd=0.5"));
        assert!(t.contains("3 distinct value(s); showing the first 1"));
    }

    #[test]
    fn encodes_a_key_for_the_query() {
        assert_eq!(encode("a b&c"), "a%20b%26c");
        assert_eq!(encode("work-tree_1"), "work-tree_1");
    }
}
