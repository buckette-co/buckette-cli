use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::Value;
use std::collections::HashMap;

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    println!("{}", text(client, args, bucket_id)?);
    Ok(())
}

/// Same DELETE as `run`, but returns the rendered text instead of printing
/// it — see `commands::history::text` for why `commands::mcp` needs this
/// shape.
pub fn text(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<String, CliError> {
    let bucket_id = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage("delete needs --bucket-id (or a bucket_id pinned in config)".into())
    })?;

    let status = client.delete(&format!("/buckets/{bucket_id}"))?;
    let subtree_size = status.get("bdsSubtreeSize").and_then(Value::as_i64);
    Ok(match subtree_size {
        Some(n) => format!("bucket {bucket_id}: marked for deletion ({n} bucket(s) in subtree)"),
        None => format!("bucket {bucket_id}: marked for deletion"),
    })
}
