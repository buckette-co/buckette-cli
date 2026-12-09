use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    println!("{}", text(client, args, bucket_id)?);
    Ok(())
}

/// Same reserve+consume+freeze sweep as `run`, but returns the per-bucket
/// report lines joined as one string instead of printing them as they
/// happen — see `status::text` for why `commands::mcp` needs this shape.
/// A later bucket's line still reports "failed to freeze: ..." inline
/// (unchanged from `run`'s behavior) rather than aborting the sweep, so
/// the returned text is exactly what would otherwise have gone to stdout.
pub fn text(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<String, CliError> {
    let bucket_id = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage("drain needs --bucket-id (or a bucket_id pinned in config)".into())
    })?;

    let tree = client.get(&format!("/buckets/{bucket_id}/tree"))?;
    let mut buckets = Vec::new();
    flatten(&tree, &mut buckets);

    let mut lines = Vec::new();
    for bucket in &buckets {
        drain_one(client, bucket, &mut lines)?;
    }
    Ok(lines.join("\n"))
}

fn flatten<'a>(node: &'a Value, out: &mut Vec<&'a Value>) {
    if let Some(bucket) = node.get("btnBucket") {
        out.push(bucket);
    }
    if let Some(children) = node.get("btnChildren").and_then(Value::as_array) {
        for child in children {
            flatten(child, out);
        }
    }
}

fn drain_one(client: &Client, bucket: &Value, lines: &mut Vec<String>) -> Result<(), CliError> {
    let id = bucket
        .get("bucketId")
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::Api("tree node missing bucketId".into()))?;

    let resources = bucket.get("bucketResources").and_then(Value::as_object);
    let Some(resources) = resources else {
        lines.push(format!("bucket {id}: skipped (no resources)"));
        return Ok(());
    };

    let mut available = serde_json::Map::new();
    for (dim, res) in resources {
        let amount = super::status::ra_available(res).max(0.0);
        if amount > 0.0 {
            available.insert(dim.clone(), json!(amount));
        }
    }

    if available.is_empty() {
        lines.push(format!("bucket {id}: nothing to drain"));
        return Ok(());
    }

    let consume_body = json!({
        "crAmounts": Value::Object(available.clone()),
        "crMode": { "tag": "Partial" },
        "crMetadata": { super::metadata::reserved_key("drain"): true },
        "crNonce": null,
        "crIdempotencyKey": super::consume::fresh_idempotency_key("drain"),
    });
    let outcome = client.post(&format!("/buckets/{id}/consume"), &consume_body)?;
    lines.push(format!(
        "bucket {id}: drained {} -> {}",
        Value::Object(available),
        outcome.get("tag").cloned().unwrap_or(Value::Null)
    ));

    let freeze_body = json!({
        "pbrStatus": "Frozen",
        "pbrMetadata": null,
        "pbrExpiresAt": null,
        "pbrClearExpiry": null,
    });
    match client.patch(&format!("/buckets/{id}"), &freeze_body) {
        Ok(_) => lines.push(format!("bucket {id}: frozen")),
        Err(e) => lines.push(format!("bucket {id}: drained but failed to freeze: {e}")),
    }

    Ok(())
}
