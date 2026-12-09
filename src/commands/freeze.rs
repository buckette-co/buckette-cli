use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::json;
use std::collections::HashMap;

fn set_status(
    client: &Client,
    args: &HashMap<String, String>,
    bucket_id: Option<String>,
    status: &str,
) -> Result<(), CliError> {
    println!("{}", set_status_text(client, args, bucket_id, status)?);
    Ok(())
}

/// Same PATCH as `set_status`, but returns the rendered text instead of
/// printing it — see `commands::history::text` for why `commands::mcp`
/// needs this shape.
pub fn set_status_text(
    client: &Client,
    args: &HashMap<String, String>,
    bucket_id: Option<String>,
    status: &str,
) -> Result<String, CliError> {
    let bucket_id = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage(format!(
            "{} needs --bucket-id (or a bucket_id pinned in config)",
            status.to_lowercase()
        ))
    })?;

    let body = json!({
        "pbrStatus": status,
        "pbrMetadata": null,
        "pbrExpiresAt": null,
        "pbrClearExpiry": null,
    });
    client.patch(&format!("/buckets/{bucket_id}"), &body)?;
    Ok(format!("bucket {bucket_id}: {}", status.to_lowercase()))
}

pub fn freeze(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    set_status(client, args, bucket_id, "Frozen")
}

pub fn unfreeze(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    set_status(client, args, bucket_id, "Active")
}

pub fn archive(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    set_status(client, args, bucket_id, "Archived")
}
