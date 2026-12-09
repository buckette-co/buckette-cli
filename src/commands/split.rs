use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    let (bucket_id, resp) = execute(client, args, bucket_id)?;
    println!("{}", format_result(&bucket_id, &resp));
    Ok(())
}

/// Same rendering `run` prints, shared with `commands::mcp`'s `split` tool
/// — see `commands::history::text` for why `commands::mcp` needs a
/// string-returning shape rather than printing directly.
pub fn format_result(bucket_id: &str, resp: &Value) -> String {
    let child_id = resp.get("srChildId").and_then(Value::as_str).unwrap_or("?");
    let remaining = resp.get("srParentRemaining").cloned().unwrap_or(Value::Null);
    format!(
        "bucket {bucket_id}: split, new child {child_id}\n  parent remaining: {}",
        serde_json::to_string(&remaining).expect("Value always serializes")
    )
}

/// The HTTP call and its argument parsing, split from `run`'s printing so
/// `commands::config`'s `pin --fork` can reuse it (split the currently
/// pinned bucket, then pin the new child) without duplicating the
/// SplitRequest construction.
pub fn execute(
    client: &Client,
    args: &HashMap<String, String>,
    bucket_id: Option<String>,
) -> Result<(String, Value), CliError> {
    let bucket_id = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage("split needs --bucket-id (or a bucket_id pinned in config)".into())
    })?;
    let allocation: Value = match args::value(args, "allocation") {
        Some(raw) => serde_json::from_str(raw)
            .map_err(|e| CliError::Usage(format!("--allocation must be valid JSON, e.g. '{{\"tokens\":50}}': {e}")))?,
        None => return Err(CliError::Usage("split needs --allocation '<json>'".into())),
    };
    let metadata: Value = match args::value(args, "metadata") {
        Some(raw) => serde_json::from_str(raw)
            .map_err(|e| CliError::Usage(format!("--metadata must be valid JSON: {e}")))?,
        None => Value::Null,
    };
    let expires_at = args::value(args, "expires-at").map(Value::from).unwrap_or(Value::Null);
    let child_limit_mode = match args::value(args, "child-limit-mode") {
        None => Value::Null,
        Some("cap") => json!("CapAtAllocation"),
        Some("inherit") => json!("InheritParentMax"),
        Some(other) => {
            return Err(CliError::Usage(format!(
                "--child-limit-mode must be cap or inherit (got '{other}')"
            )))
        }
    };
    let shrink_parent_max = args::value(args, "shrink-parent-max").is_some();

    let body = json!({
        "srAllocation": allocation,
        "srMetadata": metadata,
        "srExpiresAt": expires_at,
        "srChildLimitMode": child_limit_mode,
        "srShrinkParentMax": shrink_parent_max,
    });
    let resp = client.post(&format!("/buckets/{bucket_id}/split"), &body)?;
    Ok((bucket_id, resp))
}
