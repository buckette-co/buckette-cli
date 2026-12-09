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
        CliError::Usage("tree needs --bucket-id (or a bucket_id pinned in config)".into())
    })?;

    let node = client.get(&format!("/buckets/{bucket_id}/tree"))?;
    let mut out = String::new();
    format_node(&node, 0, &mut out);
    out.truncate(out.trim_end().len());
    Ok(out)
}

fn format_node(node: &Value, depth: usize, out: &mut String) {
    let indent = "  ".repeat(depth);
    let bucket = node.get("btnBucket");
    let id = bucket
        .and_then(|b| b.get("bucketId"))
        .and_then(Value::as_str)
        .unwrap_or("?");
    let status = bucket
        .and_then(|b| b.get("bucketStatus"))
        .and_then(Value::as_str)
        .unwrap_or("?");
    out.push_str(&format!("{indent}{id} ({status})\n"));

    if let Some(children) = node.get("btnChildren").and_then(Value::as_array) {
        for child in children {
            format_node(child, depth + 1, out);
        }
    }
}
