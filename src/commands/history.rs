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
/// it — see `status::text` for why `commands::mcp` needs this shape.
pub fn text(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<String, CliError> {
    let bucket_id = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage("history needs --bucket-id (or a bucket_id pinned in config)".into())
    })?;
    let limit = args::value(args, "limit").unwrap_or("50");
    let offset = args::value(args, "offset").unwrap_or("0");
    let kind = args::value(args, "kind").unwrap_or("all");
    let before = args::value(args, "before");
    // The cursor pages the event log only; the replenishment log has none,
    // so --before with --kind all would page one stream and not the other.
    if before.is_some() && kind != "events" {
        return Err(CliError::Usage("--before pages the event log only: add --kind events".into()));
    }

    let mut lines = Vec::new();
    let mut next_cursor: Option<String> = None;

    if kind == "events" || kind == "all" {
        let mut path = format!("/buckets/{bucket_id}/events?limit={limit}&offset={offset}");
        if let Some(c) = before {
            // A cursor is digits, '_' and a uuid: nothing to escape. Anything
            // else is not one, and is refused here rather than sent mangled.
            if c.is_empty() || !c.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '_' || ch == '-') {
                return Err(CliError::Usage(format!("--before {c:?} is not an event cursor (an erCursor from a previous page)")));
            }
            path.push_str(&format!("&before={c}"));
        }
        let events = client.get(&path)?;
        let events = events.as_array().ok_or_else(|| CliError::Api("expected an array from GET .../events".into()))?;
        for e in events {
            lines.push((occurred_at(e), format_event(e)));
        }
        // A full page may have more behind it; a short one is the end.
        if kind == "events" && limit.parse::<usize>().map_or(false, |l| l > 0 && events.len() >= l) {
            next_cursor = events.last().and_then(|e| e.get("erCursor")).and_then(Value::as_str).map(str::to_string);
        }
    }

    if kind == "replenishments" || kind == "all" {
        let repls = client.get(&format!("/buckets/{bucket_id}/replenishments?limit={limit}&offset={offset}"))?;
        for r in repls.as_array().ok_or_else(|| CliError::Api("expected an array from GET .../replenishments".into()))? {
            lines.push((occurred_at(r), format_replenishment(r)));
        }
    }

    // Both endpoints already return most-recent-first; re-sort only matters
    // when --kind all interleaves the two independently-paginated streams.
    lines.sort_by(|a, b| b.0.cmp(&a.0));

    if lines.is_empty() {
        return Ok("(no history found)".to_string());
    }
    let mut out = lines.into_iter().map(|(_, line)| line).collect::<Vec<_>>();
    if let Some(c) = next_cursor {
        out.push(format!("(older events: --kind events --before {c})"));
    }
    Ok(out.join("\n"))
}

fn occurred_at(v: &Value) -> String {
    v.get("erOccurredAt")
        .or_else(|| v.get("rlOccurredAt"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn format_event(e: &Value) -> String {
    let ts = e.get("erOccurredAt").and_then(Value::as_str).unwrap_or("?");
    let event_type = e.get("erEventType").and_then(Value::as_str).unwrap_or("?");
    let actor = e.get("erActor").and_then(Value::as_str).unwrap_or("?");
    let details = e.get("erDetails").map(Value::to_string).unwrap_or_else(|| "{}".to_string());
    format!("{ts} event    {event_type} actor={actor} details={details}")
}

fn format_replenishment(r: &Value) -> String {
    let ts = r.get("rlOccurredAt").and_then(Value::as_str).unwrap_or("?");
    let source = r.get("rlSource").and_then(Value::as_str).unwrap_or("?");
    let amounts = r.get("rlAmountsAdded").map(Value::to_string).unwrap_or_else(|| "{}".to_string());
    format!("{ts} replenish source={source} amounts_added={amounts}")
}
