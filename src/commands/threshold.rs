use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

fn resolve_bucket_id(args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<String, CliError> {
    args::value(args, "bucket-id")
        .map(str::to_string)
        .or_else(|| bucket_id.clone())
        .ok_or_else(|| CliError::Usage("threshold needs --bucket-id (or a bucket_id pinned in config)".into()))
}

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    let action = args::value(args, "action")
        .ok_or_else(|| CliError::Usage("threshold needs --action (one of: set, delete)".into()))?;
    match action {
        "set" => set(client, args, &bucket_id),
        "delete" => delete(client, args, &bucket_id),
        other => Err(CliError::Usage(format!(
            "unknown threshold action '{other}' (one of: set, delete)"
        ))),
    }
}

/// `--warning-abs`/`--warning-pct` are mutually exclusive, same for the
/// critical pair. Absent means "leave/clear that level" (ThresholdSpec's
/// tsWarning/tsCritical are each a Maybe).
fn parse_level(args: &HashMap<String, String>, prefix: &str) -> Result<Value, CliError> {
    let abs = args::value(args, &format!("{prefix}-abs"));
    let pct = args::value(args, &format!("{prefix}-pct"));
    match (abs, pct) {
        (Some(_), Some(_)) => Err(CliError::Usage(format!(
            "threshold set: pass either --{prefix}-abs or --{prefix}-pct, not both"
        ))),
        (Some(raw), None) => {
            let n: f64 = raw
                .parse()
                .map_err(|_| CliError::Usage(format!("--{prefix}-abs must be a number")))?;
            Ok(json!({ "tag": "AbsoluteThreshold", "contents": n }))
        }
        (None, Some(raw)) => {
            let n: f64 = raw
                .parse()
                .map_err(|_| CliError::Usage(format!("--{prefix}-pct must be a number")))?;
            Ok(json!({ "tag": "PercentThreshold", "contents": n }))
        }
        (None, None) => Ok(Value::Null),
    }
}

/// PUT replaces the whole per-tenant ThresholdConfig map, so a naive set
/// would silently wipe every other dimension's thresholds. Read the
/// bucket's current config first and merge this dimension's entry into it.
fn set(client: &Client, args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<(), CliError> {
    println!("{}", set_text(client, args, bucket_id)?);
    Ok(())
}

/// Same PUT as `set`, but returns the rendered text instead of printing it
/// — see `commands::history::text` for why `commands::mcp` needs this
/// shape.
pub fn set_text(client: &Client, args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<String, CliError> {
    let bucket_id = resolve_bucket_id(args, bucket_id)?;
    let dimension =
        args::value(args, "dimension").ok_or_else(|| CliError::Usage("threshold set needs --dimension".into()))?;

    let bucket = client.get(&format!("/buckets/{bucket_id}"))?;
    let mut config: Map<String, Value> = bucket
        .get("bucketThresholdConfig")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let spec = json!({
        "tsWarning": parse_level(args, "warning")?,
        "tsCritical": parse_level(args, "critical")?,
    });
    config.insert(dimension.to_string(), spec);

    let updated = client.put(
        &format!("/buckets/{bucket_id}/threshold-config"),
        &Value::Object(config),
    )?;
    let new_config = updated
        .get("bucketThresholdConfig")
        .cloned()
        .unwrap_or(Value::Null);
    Ok(format!(
        "bucket {bucket_id}: threshold-config set (merged into existing per-dimension config)\n{}",
        serde_json::to_string_pretty(&new_config).expect("Value always serializes")
    ))
}

/// The server-side endpoint has no per-dimension variant — this clears
/// every dimension's thresholds on the bucket at once.
fn delete(client: &Client, args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<(), CliError> {
    println!("{}", delete_text(client, args, bucket_id)?);
    Ok(())
}

/// Same DELETE as `delete`, but returns the rendered text instead of
/// printing it — see `commands::history::text` for why `commands::mcp`
/// needs this shape.
pub fn delete_text(client: &Client, args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<String, CliError> {
    let bucket_id = resolve_bucket_id(args, bucket_id)?;
    client.delete_no_content(&format!("/buckets/{bucket_id}/threshold-config"))?;
    Ok(format!("bucket {bucket_id}: threshold-config removed (every dimension)"))
}
