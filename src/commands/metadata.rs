use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::{json, Value};
use std::collections::HashMap;

/// The reserved metadata-key prefix. Since the rename to buckette the
/// reserved keys are spelled `buckette/<name>`; metadata stored before that
/// still carries `budgetz/<name>`, because the server stores what it is
/// sent and rewrites nothing.
pub const RESERVED_PREFIX: &str = "buckette/";
/// The spelling from before the rename: still read, never written. Read
/// until 2026-11-10; dropping the fallback is deleting this constant and
/// its one use.
pub const LEGACY_PREFIX: &str = "budgetz/";

/// `reserved_key("drain") == "buckette/drain"`: what a writer writes.
pub fn reserved_key(name: &str) -> String {
    format!("{RESERVED_PREFIX}{name}")
}

/// Reads a reserved key by its bare name (`"promised"`) out of a metadata
/// value: `buckette/<name>` if the object has it, whatever its value, else
/// `budgetz/<name>`. The one place in the CLI that knows both spellings;
/// same precedence as the server's filters and the Console.
pub fn lookup_reserved<'a>(metadata: &'a Value, name: &str) -> Option<&'a Value> {
    let obj = metadata.as_object()?;
    obj.get(&reserved_key(name)).or_else(|| obj.get(&format!("{LEGACY_PREFIX}{name}")))
}

fn resolve_bucket_id(args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<String, CliError> {
    args::value(args, "bucket-id")
        .map(str::to_string)
        .or_else(|| bucket_id.clone())
        .ok_or_else(|| CliError::Usage("metadata needs --bucket-id (or a bucket_id pinned in config)".into()))
}

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    let action = args::value(args, "action")
        .ok_or_else(|| CliError::Usage("metadata needs --action (one of: get, set, merge)".into()))?;
    match action {
        "get" => get(client, args, &bucket_id),
        "set" => set(client, args, &bucket_id),
        other => Err(CliError::Usage(format!(
            "unknown metadata action '{other}' (one of: get, set)"
        ))),
    }
}

fn get(client: &Client, args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<(), CliError> {
    println!("{}", get_text(client, args, bucket_id)?);
    Ok(())
}

/// Same lookup as `get`, but returns the rendered text instead of printing
/// it — the shape `commands::mcp`'s `metadata` tool needs, since it can't
/// let this write to the process's real stdout (that stream carries only
/// JSON-RPC frames in MCP mode).
pub fn get_text(client: &Client, args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<String, CliError> {
    let bucket_id = resolve_bucket_id(args, bucket_id)?;
    let bucket = client.get(&format!("/buckets/{bucket_id}"))?;
    let meta = bucket.get("bucketMetadata").cloned().unwrap_or(Value::Null);
    Ok(serde_json::to_string_pretty(&meta).expect("Value always serializes"))
}

fn set(client: &Client, args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<(), CliError> {
    println!("{}", set_text(client, args, bucket_id)?);
    Ok(())
}

/// Same update as `set`, but returns the rendered text instead of printing
/// it — the shape `commands::mcp`'s `metadata` tool needs for its `set`
/// action, since it can't let this write to the process's real stdout
/// (that stream carries only JSON-RPC frames in MCP mode).
pub fn set_text(client: &Client, args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<String, CliError> {
    let bucket_id = resolve_bucket_id(args, bucket_id)?;
    let raw = args::value(args, "metadata")
        .ok_or_else(|| CliError::Usage("metadata set needs --metadata '<json>'".into()))?;
    let value: Value = serde_json::from_str(raw)
        .map_err(|e| CliError::Usage(format!("--metadata must be valid JSON: {e}")))?;
    if value.is_null() {
        // buckette-core's PATCH /buckets/:id treats a null pbrMetadata as "leave
        // unchanged" (same convention as its other optional PATCH fields), so
        // sending null here would silently no-op while this command claimed success.
        return Err(CliError::Usage(
            "--metadata null would be a silent no-op (the server treats a null \
             pbrMetadata as \"leave unchanged\"); pass '{}' instead to actually clear it"
                .into(),
        ));
    }

    let updated = client.patch(&format!("/buckets/{bucket_id}"), &whole_body(&value))?;
    let meta = updated.get("bucketMetadata").cloned().unwrap_or(Value::Null);
    Ok(format!(
        "bucket {bucket_id}: metadata updated\n{}",
        serde_json::to_string_pretty(&meta).expect("Value always serializes")
    ))
}

fn merge(client: &Client, args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<(), CliError> {
    println!("{}", merge_text(client, args, bucket_id)?);
    Ok(())
}

/// The key a migrating writer must null out when it writes `key`: the legacy
/// twin of a `buckette/<name>` key. The server stores exactly what it is
/// sent and never cleans the old spelling, so a client that writes the new
/// key names the old one too, or both end up stored (readers prefer the new
/// one, but a stale `budgetz/<name>` would resurface if the new key is
/// later deleted). Keys outside the reserved prefix have no twin.
fn legacy_twin(key: &str) -> Option<String> {
    key.strip_prefix(RESERVED_PREFIX).map(|name| format!("{LEGACY_PREFIX}{name}"))
}

/// Builds the RFC 7396 body for `PATCH /buckets/:id/metadata` from the
/// caller's patch: the patch itself, plus `"budgetz/<name>": null` for every
/// top-level `buckette/<name>` it names (a null patch value included: deleting
/// the new key deletes the old one too). A legacy key the caller names itself
/// is left exactly as given.
pub fn build_merge_body(patch: &serde_json::Map<String, Value>) -> Value {
    let mut out = patch.clone();
    for key in patch.keys() {
        if let Some(twin) = legacy_twin(key) {
            out.entry(twin).or_insert(Value::Null);
        }
    }
    Value::Object(out)
}

/// RFC 7396 MergePatch(target, patch), used only by the fallback below to do
/// on the client what the server's route does atomically.
pub fn apply_merge_patch(target: &Value, patch: &Value) -> Value {
    let Some(p) = patch.as_object() else {
        return patch.clone();
    };
    let mut out = match target.as_object() {
        Some(t) => t.clone(),
        None => serde_json::Map::new(),
    };
    for (k, v) in p {
        if v.is_null() {
            out.remove(k);
        } else {
            let merged = apply_merge_patch(out.get(k).unwrap_or(&Value::Null), v);
            out.insert(k.clone(), merged);
        }
    }
    Value::Object(out)
}

/// True when an API error says the route does not exist on this core. The
/// deployed core predates `PATCH /buckets/:id/metadata` (it ships with the
/// release after v11): such a core answers 404 or 405. A 404 for a bucket
/// that does not exist on a new core also lands here, which is harmless: the
/// fallback's read then fails with the real error.
pub fn is_route_missing(e: &CliError) -> bool {
    match e {
        CliError::Api(m) => m.starts_with("HTTP 404") || m.starts_with("HTTP 405"),
        _ => false,
    }
}

/// The merge itself, with the three server interactions passed in so the
/// fallback can be tested without a server. `patch_route` calls
/// `PATCH /buckets/:id/metadata` and returns the resulting metadata; `read`
/// returns the bucket's current metadata; `write_whole` replaces it through
/// `PATCH /buckets/:id` and returns the stored metadata.
///
/// Compatibility: when the route is missing (older core) this does the
/// whole-object read-modify-write the CLI always did. That path is not
/// atomic (a concurrent writer between the read and the write is
/// overwritten); only the route is.
fn merge_with(
    body: &Value,
    patch_route: impl FnOnce(&Value) -> Result<Value, CliError>,
    read: impl FnOnce() -> Result<Value, CliError>,
    write_whole: impl FnOnce(&Value) -> Result<Value, CliError>,
) -> Result<Value, CliError> {
    match patch_route(body) {
        Ok(v) => Ok(v),
        Err(e) if is_route_missing(&e) => {
            let current = read()?;
            let merged = apply_merge_patch(&current, body);
            write_whole(&merged)
        }
        Err(e) => Err(e),
    }
}

/// Merge-patches a bucket's metadata (`--action merge --metadata '<json
/// object>'`): keys in the patch are set, keys set to null are deleted,
/// nested objects merge, everything else is left alone. Returns rendered
/// text, like `set_text`, for the MCP tool.
pub fn merge_text(client: &Client, args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<String, CliError> {
    let bucket_id = resolve_bucket_id(args, bucket_id)?;
    let raw = args::value(args, "metadata")
        .ok_or_else(|| CliError::Usage("metadata merge needs --metadata '<json object>'".into()))?;
    let value: Value = serde_json::from_str(raw)
        .map_err(|e| CliError::Usage(format!("--metadata must be valid JSON: {e}")))?;
    let Some(patch) = value.as_object() else {
        return Err(CliError::Usage(
            "metadata merge needs a JSON object (use `set` to replace the whole metadata)".into(),
        ));
    };
    let body = build_merge_body(patch);
    let meta = merge_with(
        &body,
        |b| client.patch(&format!("/buckets/{bucket_id}/metadata"), b),
        || {
            let bucket = client.get(&format!("/buckets/{bucket_id}"))?;
            Ok(bucket.get("bucketMetadata").cloned().unwrap_or(Value::Null))
        },
        |whole| {
            let updated = client.patch(&format!("/buckets/{bucket_id}"), &whole_body(whole))?;
            Ok(updated.get("bucketMetadata").cloned().unwrap_or(Value::Null))
        },
    )?;
    Ok(format!(
        "bucket {bucket_id}: metadata merged\n{}",
        serde_json::to_string_pretty(&meta).expect("Value always serializes")
    ))
}

fn whole_body(metadata: &Value) -> Value {
    json!({
        "pbrStatus": null,
        "pbrMetadata": metadata,
        "pbrExpiresAt": null,
        "pbrClearExpiry": null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_new_spelling() {
        let md = json!({ "buckette/promised": { "usd": 1 } });
        assert_eq!(lookup_reserved(&md, "promised"), Some(&json!({ "usd": 1 })));
    }

    #[test]
    fn falls_back_to_the_old_spelling() {
        let md = json!({ "budgetz/promised": { "usd": 2 } });
        assert_eq!(lookup_reserved(&md, "promised"), Some(&json!({ "usd": 2 })));
    }

    #[test]
    fn new_spelling_wins_when_both_are_present() {
        let md = json!({ "budgetz/promised": { "usd": 2 }, "buckette/promised": { "usd": 1 } });
        assert_eq!(lookup_reserved(&md, "promised"), Some(&json!({ "usd": 1 })));
        // Present wins whatever its value: no merging, no "first usable".
        let md = json!({ "budgetz/promised": { "usd": 2 }, "buckette/promised": null });
        assert_eq!(lookup_reserved(&md, "promised"), Some(&Value::Null));
    }

    #[test]
    fn nothing_when_absent_or_not_an_object() {
        assert_eq!(lookup_reserved(&json!({ "promised": 1 }), "promised"), None);
        assert_eq!(lookup_reserved(&Value::Null, "promised"), None);
        assert_eq!(lookup_reserved(&json!("buckette/promised"), "promised"), None);
    }

    #[test]
    fn writes_the_new_prefix() {
        assert_eq!(reserved_key("drain"), "buckette/drain");
    }

    fn obj(v: Value) -> serde_json::Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn merge_body_nulls_out_the_legacy_spelling() {
        let body = build_merge_body(&obj(json!({ "buckette/promised": { "usd": 1 }, "note": "x" })));
        assert_eq!(
            body,
            json!({ "buckette/promised": { "usd": 1 }, "budgetz/promised": null, "note": "x" })
        );
    }

    #[test]
    fn merge_body_keeps_a_legacy_key_the_caller_names() {
        let body = build_merge_body(&obj(json!({ "buckette/a": 1, "budgetz/a": 2, "budgetz/b": 3 })));
        assert_eq!(body, json!({ "buckette/a": 1, "budgetz/a": 2, "budgetz/b": 3 }));
        // Deleting the new key deletes the old one too.
        let body = build_merge_body(&obj(json!({ "buckette/a": null })));
        assert_eq!(body, json!({ "buckette/a": null, "budgetz/a": null }));
    }

    #[test]
    fn merge_patch_follows_rfc_7396() {
        let t = json!({ "a": { "b": 1, "c": 2 }, "d": [1, 2], "e": 5 });
        let p = json!({ "a": { "b": null, "x": 9 }, "d": [3], "e": null });
        assert_eq!(apply_merge_patch(&t, &p), json!({ "a": { "c": 2, "x": 9 }, "d": [3] }));
        assert_eq!(apply_merge_patch(&Value::Null, &json!({ "k": 1 })), json!({ "k": 1 }));
        assert_eq!(apply_merge_patch(&t, &json!("s")), json!("s"));
    }

    #[test]
    fn route_missing_means_404_or_405_only() {
        assert!(is_route_missing(&CliError::Api("HTTP 404: ".into())));
        assert!(is_route_missing(&CliError::Api("HTTP 405: ".into())));
        assert!(!is_route_missing(&CliError::Api("HTTP 403: forbidden".into())));
        assert!(!is_route_missing(&CliError::Api("request failed: x".into())));
    }

    #[test]
    fn merge_uses_the_route_when_present() {
        let body = json!({ "k": 1 });
        let got = merge_with(
            &body,
            |b| Ok(json!({ "echo": b })),
            || panic!("must not read"),
            |_| panic!("must not write"),
        )
        .unwrap();
        assert_eq!(got, json!({ "echo": { "k": 1 } }));
    }

    #[test]
    fn merge_falls_back_to_read_modify_write_on_404() {
        let body = build_merge_body(&obj(json!({ "buckette/promised": 1, "gone": null })));
        let mut written = None;
        let got = merge_with(
            &body,
            |_| Err(CliError::Api("HTTP 404: not found".into())),
            || Ok(json!({ "budgetz/promised": 0, "gone": true, "keep": 1 })),
            |w| {
                written = Some(w.clone());
                Ok(w.clone())
            },
        )
        .unwrap();
        let expect = json!({ "buckette/promised": 1, "keep": 1 });
        assert_eq!(written, Some(expect.clone()));
        assert_eq!(got, expect);
    }

    #[test]
    fn merge_does_not_fall_back_on_other_errors() {
        let r = merge_with(
            &json!({}),
            |_| Err(CliError::Api("HTTP 403: nope".into())),
            || panic!("must not read"),
            |_| panic!("must not write"),
        );
        assert!(r.is_err());
    }
}
