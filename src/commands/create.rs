//! Create a bucket: `POST /buckets` (`cbrResources`, `cbrMetadata`, ...).
//!
//! - `create --title "agent budget" --amounts tokens=100000 --unit tok`
//! - `create --title "..." --dimension tokens --amount 100000`
//! - `create --title "..." --resources '<cbrResources JSON>'` for anything
//!   the shorthand does not say (per-dimension modes, maximums, lines)
//!
//! With no `--parent-id` the bucket is a new top-level bucket, which needs
//! a tenant-wide admin key (a key scoped to a subtree is refused, 403). A
//! pinned `bucket_id` is never used as the parent: a parent is only ever
//! named. Every bucket gets a title (`buckette/bucket-title`), so that a
//! person looking at the tenant sees what it is for. `execute` returns an
//! `Answer` and prints nothing, so the MCP `create` tool reuses it.

use crate::api::Client;
use crate::args;
use crate::commands::dimension;
use crate::commands::reservations::{self, Answer};
use crate::error::CliError;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

pub fn run(client: &Client, args: &HashMap<String, String>) -> Result<(), CliError> {
    let answer = execute(client, args)?;
    println!("{}", reservations::render(&answer, args)?);
    Ok(())
}

pub fn execute(client: &Client, args: &HashMap<String, String>) -> Result<Answer, CliError> {
    let body = body(args)?;
    let v = client.post("/buckets", &body)?;
    Ok(Answer { text: text(&v), json: v, refused: None })
}

/// The `CreateBucketReq` the flags describe. Every flag is checked here,
/// before any request.
pub fn body(args: &HashMap<String, String>) -> Result<Value, CliError> {
    if let Some(word) = args::value(args, "action") {
        return Err(CliError::Usage(format!(
            "create takes no positional argument (got '{word}'); name the bucket with --title"
        )));
    }
    let mut body = Map::new();
    body.insert("cbrResources".into(), resources(args)?);
    body.insert("cbrMetadata".into(), metadata(args)?);
    if let Some(p) = args::value(args, "parent-id") {
        body.insert("cbrParentId".into(), json!(p));
    }
    if let Some(t) = args::value(args, "expires-at") {
        body.insert("cbrExpiresAt".into(), json!(t));
    }
    if let Some(k) = args::value(args, "idempotency-key") {
        body.insert("cbrIdempotencyKey".into(), json!(k));
    }
    Ok(Value::Object(body))
}

/// `cbrResources`: `--resources` as given (each dimension an object; a
/// missing `raReserved` is sent as 0 and a missing `raUnit` as the
/// dimension's name), or one dimension per `--amounts` entry (or
/// `--dimension` with `--amount`), starting at that amount, capped at it
/// unless `--max` says otherwise, in `--mode` (locking by default).
fn resources(args: &HashMap<String, String>) -> Result<Value, CliError> {
    let shorthand = ["amounts", "dimension", "amount", "unit", "max", "mode", "overage-limit", "overrun-limit"];
    if let Some(raw) = args::value(args, "resources") {
        if let Some(flag) = shorthand.iter().find(|f| args::value(args, f).is_some()) {
            return Err(CliError::Usage(format!(
                "create: --{flag} does not combine with --resources (say it inside the JSON)"
            )));
        }
        let v: Value = serde_json::from_str(raw)
            .map_err(|e| CliError::Usage(format!("--resources must be a JSON object of dimensions: {e}")))?;
        let dims = v
            .as_object()
            .filter(|m| !m.is_empty())
            .ok_or_else(|| CliError::Usage("--resources must be a non-empty JSON object of dimensions".into()))?;
        let mut out = Map::new();
        for (name, ra) in dims {
            let mut ra = ra
                .as_object()
                .cloned()
                .ok_or_else(|| CliError::Usage(format!("--resources: dimension '{name}' must be an object (raCurrent, raMaximum, raUnit, raMode)")))?;
            if !ra.contains_key("raCurrent") {
                return Err(CliError::Usage(format!("--resources: dimension '{name}' needs raCurrent")));
            }
            ra.entry("raReserved").or_insert(json!(0));
            ra.entry("raUnit").or_insert(json!(name));
            out.insert(name.clone(), Value::Object(ra));
        }
        return Ok(Value::Object(out));
    }

    let amounts = reservations::amounts(args)?.ok_or_else(|| {
        CliError::Usage(
            "create needs its dimensions: --amounts <dim>=<n>,... (or --dimension <dim> --amount <n>), or --resources '<json>'".into(),
        )
    })?;
    let amounts = amounts.as_object().cloned().unwrap_or_default();
    let units = units(args, &amounts)?;
    let max = match args::value(args, "max") {
        None => None,
        Some("none") | Some("uncapped") => Some(None),
        Some(raw) => {
            if amounts.len() > 1 {
                return Err(CliError::Usage(
                    "create: --max <n> is for one dimension; with several, each is capped at its amount (--max none: uncapped), or use --resources".into(),
                ));
            }
            Some(Some(Value::Number(reservations::number(raw, "--max")?)))
        }
    };
    let mode = dimension::parse_mode(args::value(args, "mode").unwrap_or("locking"), "create")?;
    let line = dimension::overage_limit(args, "create")?;
    if line.is_some() && mode != "MeteredOverage" {
        return Err(CliError::Usage("create: --overage-limit only applies with --mode metered-overage".into()));
    }
    let overrun = dimension::overrun_limit(args, "create")?;
    if overrun.is_some() && mode != "MeteredOverage" {
        return Err(CliError::Usage("create: --overrun-limit only applies with --mode metered-overage".into()));
    }

    let mut out = Map::new();
    for (name, amount) in amounts {
        let maximum = match &max {
            None => amount.clone(),
            Some(None) => Value::Null,
            Some(Some(m)) => m.clone(),
        };
        let mut ra = json!({
            "raCurrent": amount,
            "raMaximum": maximum,
            "raReserved": 0,
            "raUnit": units.get(&name).cloned().unwrap_or_else(|| name.clone()),
            "raMode": mode,
        });
        if let Some(Some(l)) = line {
            ra["raOverageLimit"] = json!(l);
        }
        if let Some(Some(o)) = overrun {
            ra["raOverrunLimit"] = json!(o);
        }
        out.insert(name, ra);
    }
    Ok(Value::Object(out))
}

/// `--unit`: one label for every dimension (`tok`), or one per dimension
/// (`tokens=tok,usd=EUR`). A dimension it does not name is labelled with
/// its own name; a name that is not one of the dimensions is refused.
fn units(args: &HashMap<String, String>, amounts: &Map<String, Value>) -> Result<HashMap<String, String>, CliError> {
    let Some(raw) = args::value(args, "unit") else { return Ok(HashMap::new()) };
    if !raw.contains('=') {
        return Ok(amounts.keys().map(|k| (k.clone(), raw.to_string())).collect());
    }
    let mut out = HashMap::new();
    for pair in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (dim, unit) = pair
            .split_once('=')
            .ok_or_else(|| CliError::Usage(format!("--unit: '{pair}' is not <dim>=<unit>")))?;
        let dim = dim.trim();
        if !amounts.contains_key(dim) {
            return Err(CliError::Usage(format!("--unit names '{dim}', which is not one of the dimensions")));
        }
        out.insert(dim.to_string(), unit.trim().to_string());
    }
    Ok(out)
}

/// `cbrMetadata`: `--metadata` (a JSON object, or `k=v,...`), with
/// `--title` as `buckette/bucket-title`, `--labels a,b` as
/// `buckette/labels` and `--description` as `buckette/description`. A
/// title is required, from `--title` or already in `--metadata`.
fn metadata(args: &HashMap<String, String>) -> Result<Value, CliError> {
    let mut m = match reservations::metadata(args)? {
        None => Map::new(),
        Some(Value::Object(m)) => m,
        Some(_) => return Err(CliError::Usage("create: --metadata must be a JSON object (or k=v,...)".into())),
    };
    if let Some(t) = args::value(args, "title") {
        m.insert("buckette/bucket-title".into(), json!(t));
    }
    if let Some(raw) = args::value(args, "labels") {
        let labels: Vec<Value> = raw
            .split(',')
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| json!(l))
            .collect();
        m.insert("buckette/labels".into(), Value::Array(labels));
    }
    if let Some(d) = args::value(args, "description") {
        m.insert("buckette/description".into(), json!(d));
    }
    match m.get("buckette/bucket-title") {
        Some(Value::String(t)) if !t.trim().is_empty() => Ok(Value::Object(m)),
        _ => Err(CliError::Usage(
            "create needs a title: --title \"<what this bucket is for>\" (a bucket without one shows as a bare id in the Console)".into(),
        )),
    }
}

/// What `create` prints: the new id first, alone on its line's end, so a
/// script can take it with `awk 'NR==1{print $3}'`.
pub fn text(v: &Value) -> String {
    let id = v.get("bucketId").and_then(Value::as_str).unwrap_or("?");
    let status = v.get("bucketStatus").and_then(Value::as_str).unwrap_or("?");
    let mut lines = vec![format!("created bucket {id} ({status})")];
    if let Some(p) = v.get("bucketParentId").and_then(Value::as_str) {
        lines.push(format!("  parent: {p}"));
    } else {
        lines.push("  top-level (no parent)".to_string());
    }
    if let Some(t) = v
        .get("bucketMetadata")
        .and_then(|m| m.get("buckette/bucket-title"))
        .and_then(Value::as_str)
    {
        lines.push(format!("  title: {t}"));
    }
    if let Some(dims) = v.get("bucketResources").and_then(Value::as_object) {
        for (name, ra) in dims {
            let f = |k: &str| match ra.get(k) {
                Some(Value::String(s)) => s.clone(),
                Some(v) => v.to_string(),
                None => "null".to_string(),
            };
            lines.push(format!(
                "  {name}: current={} max={} unit={} mode={}",
                f("raCurrent"),
                f("raMaximum"),
                f("raUnit"),
                f("raMode")
            ));
        }
    }
    lines.push(format!("  next: buckette-cli config pin --bucket-id {id}   (make it the default bucket)"));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn amounts_become_capped_locking_dimensions_with_a_title() {
        let b = body(&flags(&[("title", "agent budget"), ("amounts", "tokens=1000,usd=5"), ("unit", "tokens=tok")])).unwrap();
        assert_eq!(b["cbrResources"]["tokens"], json!({"raCurrent": 1000, "raMaximum": 1000, "raReserved": 0, "raUnit": "tok", "raMode": "Locking"}));
        assert_eq!(b["cbrResources"]["usd"]["raUnit"], json!("usd"));
        assert_eq!(b["cbrMetadata"], json!({"buckette/bucket-title": "agent budget"}));
        assert!(b.get("cbrParentId").is_none());
    }

    #[test]
    fn one_dimension_with_max_mode_and_labels() {
        let b = body(&flags(&[
            ("title", "t"),
            ("dimension", "usd"),
            ("amount", "10"),
            ("max", "none"),
            ("mode", "metered-overage"),
            ("overage-limit", "5"),
            ("overrun-limit", "50"),
            ("labels", "a, b"),
            ("parent-id", "p1"),
        ]))
        .unwrap();
        assert_eq!(b["cbrResources"]["usd"]["raMaximum"], Value::Null);
        assert_eq!(b["cbrResources"]["usd"]["raMode"], json!("MeteredOverage"));
        assert_eq!(b["cbrResources"]["usd"]["raOverageLimit"], json!(5.0));
        assert_eq!(b["cbrResources"]["usd"]["raOverrunLimit"], json!(50.0));
        assert_eq!(b["cbrMetadata"]["buckette/labels"], json!(["a", "b"]));
        assert_eq!(b["cbrParentId"], json!("p1"));
    }

    #[test]
    fn resources_json_is_completed_not_rewritten() {
        let b = body(&flags(&[("metadata", r#"{"buckette/bucket-title":"x"}"#), ("resources", r#"{"calls":{"raCurrent":3,"raMode":"Reporting"}}"#)])).unwrap();
        assert_eq!(b["cbrResources"]["calls"], json!({"raCurrent": 3, "raMode": "Reporting", "raReserved": 0, "raUnit": "calls"}));
    }

    #[test]
    fn refusals_before_any_request() {
        assert!(body(&flags(&[("amounts", "tokens=1")])).is_err(), "no title");
        assert!(body(&flags(&[("title", "t")])).is_err(), "no dimension");
        assert!(body(&flags(&[("title", "t"), ("amounts", "a=1,b=2"), ("max", "3")])).is_err(), "--max with several");
        assert!(body(&flags(&[("title", "t"), ("amounts", "a=1"), ("unit", "b=x")])).is_err(), "unit for an unknown dimension");
        assert!(body(&flags(&[("title", "t"), ("resources", r#"{"a":{"raCurrent":1}}"#), ("amounts", "a=1")])).is_err(), "mixed forms");
        assert!(body(&flags(&[("title", "t"), ("amounts", "a=1"), ("overage-limit", "2")])).is_err(), "line without the mode");
        assert!(body(&flags(&[("title", "t"), ("amounts", "a=1"), ("overrun-limit", "2")])).is_err(), "overrun limit without the mode");
        assert!(body(&flags(&[("action", "oops"), ("title", "t"), ("amounts", "a=1")])).is_err(), "stray word");
    }
}
