use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::Value;
use std::collections::HashMap;

pub fn run(client: &Client, args: &HashMap<String, String>) -> Result<(), CliError> {
    println!("{}", text(client, args)?);
    Ok(())
}

/// Same lookup as `run`, but returns the rendered text instead of printing
/// it — the shape `commands::mcp`'s `list` tool needs, since it can't let
/// this write to the process's real stdout (that stream carries only
/// JSON-RPC frames in MCP mode).
pub fn text(client: &Client, args: &HashMap<String, String>) -> Result<String, CliError> {
    let limit = args::value(args, "limit").unwrap_or("200");
    let mut path = format!("/buckets?limit={limit}");
    if let Some(status) = args::value(args, "status") {
        path.push_str(&format!("&status={status}"));
    }

    let buckets = client.get(&path)?;
    let arr = buckets
        .as_array()
        .ok_or_else(|| CliError::Api("expected an array from GET /buckets".into()))?;

    // A switch: `--roots-only` alone (or with any value but false/no/0/off,
    // so `--roots-only yes` still works). The MCP tool sends a boolean,
    // and `false` must not mean "roots only".
    let roots_only = args::switch_on(args, "roots-only");
    let mut lines = Vec::new();
    for bucket in arr {
        let parent = bucket.get("bucketParentId").and_then(Value::as_str);
        if roots_only && parent.is_some() {
            continue;
        }
        let id = bucket.get("bucketId").and_then(Value::as_str).unwrap_or("?");
        let status = bucket.get("bucketStatus").and_then(Value::as_str).unwrap_or("?");
        let last_consumed = last_consumed_at(client, id);
        match parent {
            Some(p) => lines.push(format!("{id} ({status}) parent={p} last-consumed={last_consumed}")),
            None => lines.push(format!("{id} ({status}) root last-consumed={last_consumed}")),
        }
    }
    if lines.is_empty() {
        lines.push("(no buckets found)".to_string());
    }
    Ok(lines.join("\n"))
}

/// One GET /buckets/:id/stats per listed bucket -- there is no bulk
/// endpoint reporting bsLastConsumedAt for a whole listing, only the
/// per-bucket stats route (see status.rs). Fine for the CLI's interactive/
/// agent use, not meant for very large --limit values.
fn last_consumed_at(client: &Client, bucket_id: &str) -> String {
    match client.get(&format!("/buckets/{bucket_id}/stats")) {
        Ok(stats) => stats
            .get("bsLastConsumedAt")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| "never".to_string()),
        Err(_) => "?".to_string(),
    }
}
