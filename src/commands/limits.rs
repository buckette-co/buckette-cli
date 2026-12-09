use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::{json, Value};
use std::collections::HashMap;

fn resolve_bucket_id(args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<String, CliError> {
    args::value(args, "bucket-id")
        .map(str::to_string)
        .or_else(|| bucket_id.clone())
        .ok_or_else(|| CliError::Usage("limits needs --bucket-id (or a bucket_id pinned in config)".into()))
}

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    println!("{}", text(client, args, bucket_id)?);
    Ok(())
}

/// Same dispatch as `run`, but returns the rendered text instead of
/// printing it — the shape `commands::mcp`'s `limits` tool needs, since it
/// can't let this write to the process's real stdout (that stream carries
/// only JSON-RPC frames in MCP mode).
pub fn text(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<String, CliError> {
    let action = args::value(args, "action")
        .ok_or_else(|| CliError::Usage("limits needs --action (one of: get, set)".into()))?;
    match action {
        "get" => get(client, args, &bucket_id),
        "set" => set(client, args, &bucket_id),
        other => Err(CliError::Usage(format!(
            "unknown limits action '{other}' (one of: get, set)"
        ))),
    }
}

fn get(client: &Client, args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<String, CliError> {
    let bucket_id = resolve_bucket_id(args, bucket_id)?;
    let bucket = client.get(&format!("/buckets/{bucket_id}"))?;
    let resources = bucket.get("bucketResources").and_then(Value::as_object);
    let Some(resources) = resources else {
        return Ok(format!("bucket {bucket_id}: (no resources)"));
    };
    let mut dims: Vec<&String> = resources.keys().collect();
    dims.sort();
    let mut out = format!("bucket {bucket_id}:");
    for dim in dims {
        let max = resources
            .get(dim)
            .and_then(|r| r.get("raMaximum"))
            .cloned()
            .unwrap_or(Value::Null);
        out.push_str(&format!("\n  {dim}: max={max}"));
    }
    Ok(out)
}

fn set(client: &Client, args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<String, CliError> {
    let bucket_id = resolve_bucket_id(args, bucket_id)?;
    let dimension =
        args::value(args, "dimension").ok_or_else(|| CliError::Usage("limits set needs --dimension".into()))?;
    let clear = args::value(args, "clear").is_some();
    let max = args::value(args, "max");
    let new_max = match (clear, max) {
        (true, Some(_)) => {
            return Err(CliError::Usage("limits set: pass either --max or --clear, not both".into()))
        }
        (true, None) => Value::Null,
        (false, Some(raw)) => {
            let n: f64 = raw
                .parse()
                .map_err(|_| CliError::Usage("--max must be a number".into()))?;
            json!(n)
        }
        (false, None) => {
            return Err(CliError::Usage("limits set needs --max <n> (or --clear to remove the cap)".into()))
        }
    };

    let body = json!({
        "pbrStatus": null,
        "pbrMetadata": null,
        "pbrExpiresAt": null,
        "pbrClearExpiry": null,
        "pbrClearMetadata": null,
        "pbrResourceLimits": { dimension: new_max },
    });
    let updated = client.patch(&format!("/buckets/{bucket_id}"), &body)?;
    let new_value = updated
        .get("bucketResources")
        .and_then(|r| r.get(dimension))
        .and_then(|r| r.get("raMaximum"))
        .cloned()
        .unwrap_or(Value::Null);
    Ok(format!("bucket {bucket_id}: {dimension} max set to {new_value}"))
}
