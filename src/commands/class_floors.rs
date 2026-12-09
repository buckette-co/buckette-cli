use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::Value;
use std::collections::HashMap;

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    println!("{}", execute(client, args, bucket_id, true)?);
    Ok(())
}

/// The suggested consume-class floors (core `GET /buckets/:id/class-floor-suggestion`),
/// read-only unless `allow_apply` and `--apply yes` are both given. Applying
/// PUTs the answer's `proposed_class_config` to `/buckets/:id/class-config`
/// and needs `--confirm <bucket-id>` repeating the bucket id, so a stray
/// `--apply yes` never writes; without it the command prints the exact
/// command to run. The MCP tool passes `allow_apply = false`: a tool call
/// reads and never writes.
pub fn execute(
    client: &Client,
    args: &HashMap<String, String>,
    bucket_id: Option<String>,
    allow_apply: bool,
) -> Result<String, CliError> {
    let id = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage("class-floors needs --bucket-id (or a bucket_id pinned in config)".into())
    })?;
    let mut path = format!("/buckets/{id}/class-floor-suggestion");
    let mut sep = '?';
    for flag in ["order", "periods", "coverage", "dimension"] {
        if let Some(v) = args::value(args, flag) {
            path.push_str(&format!("{sep}{flag}={v}"));
            sep = '&';
        }
    }
    let resp = client.get(&path)?;
    let mut out = text(&resp);

    let apply = args::value(args, "apply").is_some_and(|v| v == "yes" || v == "true");
    if apply {
        if !allow_apply {
            return Err(CliError::Usage("apply is not available here; run buckette-cli class-floors --apply yes --confirm <bucket-id> from the command line".into()));
        }
        let proposed = resp
            .get("proposed_class_config")
            .ok_or_else(|| CliError::Api("expected proposed_class_config from the suggestion".into()))?;
        if args::value(args, "confirm") != Some(id.as_str()) {
            out.push_str(&format!(
                "\nnot applied: --apply yes also needs --confirm {id} (the bucket id, repeated) because it replaces the bucket's class configuration. Re-run with both to apply."
            ));
            return Ok(out);
        }
        client.put(&format!("/buckets/{id}/class-config"), proposed)?;
        out.push_str(&format!("\napplied: PUT /buckets/{id}/class-config with the proposed_class_config above"));
    } else if allow_apply {
        out.push_str(&format!(
            "\nnothing is set by this. To apply the proposed configuration: buckette-cli class-floors --bucket-id {id} --apply yes --confirm {id} (same --order/--periods/--coverage)."
        ));
    }
    Ok(out)
}

pub fn text(resp: &Value) -> String {
    let mut lines = vec![format!(
        "bucket {} order={} coverage={}% periods requested={} skipped={}",
        s(resp, "bucket_id"),
        resp.get("order").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")).unwrap_or_default(),
        n(resp, "coverage_percent"),
        n(resp, "periods_requested"),
        n(resp, "periods_skipped"),
    )];
    if let Some(dims) = resp.get("dimensions").and_then(Value::as_object) {
        for (dim, d) in dims {
            lines.push(format!("dimension {dim}: periods used={}", n(d, "periods_used")));
            for c in d.get("classes").and_then(Value::as_array).into_iter().flatten() {
                lines.push(format!(
                    "  {} (rank {}): suggested={} current={} higher-class demand/period={}",
                    s(c, "class"),
                    n(c, "rank"),
                    opt(c, "suggested"),
                    opt(c, "current"),
                    opt(c, "higher_class_demand_per_period"),
                ));
                if let Some(r) = c.get("replay") {
                    lines.push(format!("    replay: {}", replay(r)));
                }
                for w in c.get("warnings").and_then(Value::as_array).into_iter().flatten() {
                    lines.push(format!("    warning: {}", w.as_str().unwrap_or("?")));
                }
            }
            if let Some(u) = d.get("unclassed").filter(|u| !u.is_null()) {
                lines.push(format!("  unclassed: replay: {}", replay(u)));
            }
        }
    }
    lines.push(format!("proposed_class_config: {}", opt(resp, "proposed_class_config")));
    for a in resp.get("assumptions").and_then(Value::as_array).into_iter().flatten() {
        lines.push(format!("assumption: {}", a.as_str().unwrap_or("?")));
    }
    lines.join("\n")
}

fn replay(r: &Value) -> String {
    format!(
        "demand={} actual consumed={} shortfall={}; without floors consumed={} shortfall={}; with floors consumed={} shortfall={}; refused_by_floor={} shortfall_avoided={}",
        n(r, "demand"), n(r, "actual_consumed"), n(r, "actual_shortfall"),
        n(r, "consumed_without"), n(r, "shortfall_without"),
        n(r, "consumed_with"), n(r, "shortfall_with"),
        n(r, "refused_by_floor"), n(r, "shortfall_avoided"),
    )
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("?")
}

fn n(v: &Value, k: &str) -> String {
    v.get(k).map(Value::to_string).unwrap_or_else(|| "0".into())
}

fn opt(v: &Value, k: &str) -> String {
    v.get(k).map(Value::to_string).unwrap_or_else(|| "null".into())
}
