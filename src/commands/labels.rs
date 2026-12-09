//! `labels`:
//! the distinct `buckette/labels` values of the buckets `GET /buckets` would
//! match with the same filters, on any page, each with how many buckets
//! carry it. Most common first.
//!
//! One buckette-core call, `GET /buckets/labels` (scope read). `execute`
//! prints nothing and returns the server's JSON with its text rendering, so
//! the MCP tool reuses it.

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
    for (flag, param) in [
        ("q", "q"),
        ("status", "status"),
        ("used-within-hours", "used_within_hours"),
        ("unused-for-hours", "unused_for_hours"),
        ("with-parents", "with_parents"),
        ("with-descendants", "with_descendants"),
        ("limit", "limit"),
    ] {
        if let Some(v) = args::value(args, flag) {
            params.push(format!("{param}={}", encode(v)));
        }
    }
    if params.is_empty() {
        "/buckets/labels".to_string()
    } else {
        format!("/buckets/labels?{}", params.join("&"))
    }
}

pub fn execute(client: &Client, args: &HashMap<String, String>) -> Result<Answer, CliError> {
    let json = client.get(&path(args))?;
    let text = format_text(&json)?;
    Ok(Answer { text, json })
}

pub fn format_text(r: &Value) -> Result<String, CliError> {
    let labels = r
        .get("blrLabels")
        .and_then(Value::as_array)
        .ok_or_else(|| CliError::Api("expected blrLabels from GET /buckets/labels".into()))?;
    let mut lines = Vec::new();
    if labels.is_empty() {
        lines.push("(no bucket carries a label)".to_string());
    }
    for l in labels {
        lines.push(format!(
            "{} {}",
            l.get("blcLabel").and_then(Value::as_str).unwrap_or("?"),
            l.get("blcCount").and_then(Value::as_u64).unwrap_or(0)
        ));
    }
    if r.get("blrTruncated").and_then(Value::as_bool).unwrap_or(false) {
        lines.push(format!(
            "(more than {} distinct labels: the least common are left out)",
            r.get("blrLimit").and_then(Value::as_u64).unwrap_or(0)
        ));
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn path_maps_flags_to_query_parameters() {
        let a: HashMap<String, String> = [
            ("q", "team a"),
            ("status", "active"),
            ("unused-for-hours", "24"),
            ("with-parents", "true"),
            ("limit", "10"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(
            path(&a),
            "/buckets/labels?q=team%20a&status=active&unused_for_hours=24&with_parents=true&limit=10"
        );
        assert_eq!(path(&HashMap::new()), "/buckets/labels");
    }

    #[test]
    fn text_lists_labels_and_says_when_truncated() {
        let r = json!({"blrLabels": [{"blcLabel": "team:infra", "blcCount": 12}, {"blcLabel": "env:prod", "blcCount": 3}],
                       "blrTruncated": true, "blrLimit": 2});
        assert_eq!(
            format_text(&r).unwrap(),
            "team:infra 12\nenv:prod 3\n(more than 2 distinct labels: the least common are left out)"
        );
        let empty = json!({"blrLabels": [], "blrTruncated": false, "blrLimit": 200});
        assert_eq!(format_text(&empty).unwrap(), "(no bucket carries a label)");
    }
}
