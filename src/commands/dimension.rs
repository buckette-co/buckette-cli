use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    println!("{}", text(client, args, bucket_id)?);
    Ok(())
}

/// Same dispatch as `run`, returning the rendered text rather than printing
/// it — what `commands::mcp`'s `dimension` tool needs (stdout is the
/// JSON-RPC stream in MCP mode). `add`, `mode` and `line` (a
/// MeteredOverage dimension's overage line) exist;
/// removing a dimension is still a separate, not-yet-built buckette-core
/// feature, so there is nothing to
/// call for it yet.
pub fn text(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<String, CliError> {
    let action = args::value(args, "action")
        .ok_or_else(|| CliError::Usage("dimension needs --action (one of: add, mode, line)".into()))?;
    match action {
        "add" => add(client, args, bucket_id),
        "mode" => mode(client, args, bucket_id),
        "line" => line(client, args, bucket_id),
        other => Err(CliError::Usage(format!("unknown dimension action '{other}' (one of: add, mode, line)"))),
    }
}

const MODES: &str = "locking, reporting or metered-overage";

/// The wire name of a `--mode` value. `metered-overage` is the third mode
/// (gated like locking, but at minus the overage line rather than at zero).
pub fn parse_mode(raw: &str, what: &str) -> Result<&'static str, CliError> {
    match raw {
        "locking" | "Locking" => Ok("Locking"),
        "reporting" | "Reporting" => Ok("Reporting"),
        "metered-overage" | "metered_overage" | "MeteredOverage" | "overage" => Ok("MeteredOverage"),
        other => Err(CliError::Usage(format!("{what}: --mode must be {MODES}, got '{other}'"))),
    }
}

/// `--overage-limit`: absent (`None`), a non-negative number
/// (`Some(Some(n))`), or `none` / `unbounded` for no line at all
/// (`Some(None)`: consumption is never refused, every unit past zero is
/// overage).
pub fn overage_limit(args: &HashMap<String, String>, what: &str) -> Result<Option<Option<f64>>, CliError> {
    let Some(raw) = args::value(args, "overage-limit") else { return Ok(None) };
    match raw {
        "none" | "unbounded" | "null" => Ok(Some(None)),
        n => match n.parse::<f64>() {
            Ok(v) if v >= 0.0 => Ok(Some(Some(v))),
            _ => Err(CliError::Usage(format!(
                "{what}: --overage-limit must be a non-negative number, or none for an unbounded line"
            ))),
        },
    }
}

/// `--overrun-limit`: absent (`None`), a non-negative number
/// (`Some(Some(n))`: the most one commit of a hold may book as overrun past
/// the line of a MeteredOverage dimension, `raOverrunLimit`), or `none` to
/// remove it (`Some(None)`: a commit past the line is refused whole, as
/// before overrun existed).
pub fn overrun_limit(args: &HashMap<String, String>, what: &str) -> Result<Option<Option<f64>>, CliError> {
    let Some(raw) = args::value(args, "overrun-limit") else { return Ok(None) };
    match raw {
        "none" | "null" => Ok(Some(None)),
        n => match n.parse::<f64>() {
            Ok(v) if v >= 0.0 => Ok(Some(Some(v))),
            _ => Err(CliError::Usage(format!(
                "{what}: --overrun-limit must be a non-negative number, or none to remove it"
            ))),
        },
    }
}

/// How a dimension's mode and line read in this CLI's output:
/// `MeteredOverage (line=100)` or `MeteredOverage (no line)`, with
/// `overrun-limit=<n>` when the dimension books overrun past its line; the
/// other two modes as their name.
pub fn mode_text(ra: &Value) -> String {
    let mode = ra.get("raMode").and_then(Value::as_str).unwrap_or("?");
    if mode == "MeteredOverage" {
        let overrun = ra
            .get("raOverrunLimit")
            .filter(|v| !v.is_null())
            .map(|o| format!(", overrun-limit={o}"))
            .unwrap_or_default();
        match ra.get("raOverageLimit").filter(|v| !v.is_null()) {
            Some(l) => format!("{mode} (line={l}{overrun})"),
            None => format!("{mode} (no line{overrun})"),
        }
    } else {
        mode.to_string()
    }
}

fn number(args: &HashMap<String, String>, name: &str) -> Result<Option<f64>, CliError> {
    args::value(args, name)
        .map(|raw| raw.parse::<f64>().map_err(|_| CliError::Usage(format!("--{name} must be a number"))))
        .transpose()
}

fn add(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<String, CliError> {
    let bucket_id = args::value(args, "bucket-id")
        .map(str::to_string)
        .or(bucket_id)
        .ok_or_else(|| CliError::Usage("dimension add needs --bucket-id (or a bucket_id pinned in config)".into()))?;
    let dimension =
        args::value(args, "dimension").ok_or_else(|| CliError::Usage("dimension add needs --dimension".into()))?;
    let unit = args::value(args, "unit").ok_or_else(|| CliError::Usage("dimension add needs --unit".into()))?;
    let current = number(args, "current")?.unwrap_or(0.0);
    let max = number(args, "max")?;
    let mode = parse_mode(args::value(args, "mode").unwrap_or("locking"), "dimension add")?;
    let line = overage_limit(args, "dimension add")?;
    if line.is_some() && mode != "MeteredOverage" {
        return Err(CliError::Usage("dimension add: --overage-limit only applies with --mode metered-overage".into()));
    }
    let overrun = overrun_limit(args, "dimension add")?;
    if overrun.is_some() && mode != "MeteredOverage" {
        return Err(CliError::Usage("dimension add: --overrun-limit only applies with --mode metered-overage".into()));
    }
    let mut ra = json!({
        "raCurrent": current,
        "raMaximum": max,
        "raReserved": 0,
        "raUnit": unit,
        "raMode": mode,
    });
    if let Some(Some(l)) = line {
        ra["raOverageLimit"] = json!(l);
    }
    if let Some(Some(o)) = overrun {
        ra["raOverrunLimit"] = json!(o);
    }

    let body = json!({ "pbrAddDimensions": { dimension: ra } });
    let updated = client.patch(&format!("/buckets/{bucket_id}"), &body)?;
    let added = updated
        .get("bucketResources")
        .and_then(|r| r.get(dimension))
        .cloned()
        .unwrap_or(Value::Null);
    let field = |k: &str| added.get(k).cloned().unwrap_or(Value::Null);
    Ok(format!(
        "bucket {bucket_id}: added {dimension} (current={}, max={}, unit={}, mode={}); status {}",
        field("raCurrent"),
        field("raMaximum"),
        field("raUnit"),
        mode_text(&added),
        updated.get("bucketStatus").cloned().unwrap_or(Value::Null),
    ))
}

fn mode(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<String, CliError> {
    let bucket_id = args::value(args, "bucket-id")
        .map(str::to_string)
        .or(bucket_id)
        .ok_or_else(|| CliError::Usage("dimension mode needs --bucket-id (or a bucket_id pinned in config)".into()))?;
    let dimension =
        args::value(args, "dimension").ok_or_else(|| CliError::Usage("dimension mode needs --dimension".into()))?;
    let new_mode = parse_mode(
        args::value(args, "mode")
            .ok_or_else(|| CliError::Usage(format!("dimension mode needs --mode ({MODES})")))?,
        "dimension mode",
    )?;
    let reset_current = number(args, "reset-current")?;
    let confirm_demote = args::value(args, "confirm-demote").map(|v| v == "true").unwrap_or(false);
    let line = overage_limit(args, "dimension mode")?;
    if line.is_some() && new_mode != "MeteredOverage" {
        return Err(CliError::Usage("dimension mode: --overage-limit only applies with --mode metered-overage".into()));
    }
    let overrun = overrun_limit(args, "dimension mode")?;
    if overrun.is_some() && new_mode != "MeteredOverage" {
        return Err(CliError::Usage("dimension mode: --overrun-limit only applies with --mode metered-overage".into()));
    }

    let mut change = json!({
        "dmcMode": new_mode,
        "dmcResetCurrent": reset_current,
        "dmcConfirmDemote": confirm_demote,
    });
    if let Some(Some(l)) = line {
        change["dmcOverageLimit"] = json!(l);
    }
    if let Some(Some(o)) = overrun {
        change["dmcOverrunLimit"] = json!(o);
    }
    let mut body = json!({ "pbrDimensionMode": { dimension: change } });
    // dmcOverageLimit can only set a line; `--overage-limit none` on a
    // dimension that already had one removes it in the same PATCH. The
    // same for dmcOverrunLimit and `--overrun-limit none`.
    if let Some(None) = line {
        body["pbrOverageLimits"] = json!({ dimension: Value::Null });
    }
    if let Some(None) = overrun {
        body["pbrOverrunLimits"] = json!({ dimension: Value::Null });
    }
    let updated = client.patch(&format!("/buckets/{bucket_id}"), &body)?;
    let changed = updated
        .get("bucketResources")
        .and_then(|r| r.get(dimension))
        .cloned()
        .unwrap_or(Value::Null);
    let field = |k: &str| changed.get(k).cloned().unwrap_or(Value::Null);
    Ok(format!(
        "bucket {bucket_id}: {dimension} now {} (current={}, max={}); status {}",
        mode_text(&changed),
        field("raCurrent"),
        field("raMaximum"),
        updated.get("bucketStatus").cloned().unwrap_or(Value::Null),
    ))
}

/// `line`: set or remove a MeteredOverage dimension's overage line (PATCH
/// pbrOverageLimits), its overrun limit (pbrOverrunLimits, applied after
/// the line by buckette-core), or both in one PATCH. The server rejects a
/// dimension of another mode.
fn line(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<String, CliError> {
    let bucket_id = args::value(args, "bucket-id")
        .map(str::to_string)
        .or(bucket_id)
        .ok_or_else(|| CliError::Usage("dimension line needs --bucket-id (or a bucket_id pinned in config)".into()))?;
    let dimension =
        args::value(args, "dimension").ok_or_else(|| CliError::Usage("dimension line needs --dimension".into()))?;
    let body = line_body(args, dimension)?;
    let updated = client.patch(&format!("/buckets/{bucket_id}"), &body)?;
    let changed = updated
        .get("bucketResources")
        .and_then(|r| r.get(dimension))
        .cloned()
        .unwrap_or(Value::Null);
    Ok(format!(
        "bucket {bucket_id}: {dimension} now {} (current={}); status {}",
        mode_text(&changed),
        changed.get("raCurrent").cloned().unwrap_or(Value::Null),
        updated.get("bucketStatus").cloned().unwrap_or(Value::Null),
    ))
}

/// The PATCH body of `dimension line`: `pbrOverageLimits` for
/// `--overage-limit`, `pbrOverrunLimits` for `--overrun-limit`, at least
/// one of them.
fn line_body(args: &HashMap<String, String>, dimension: &str) -> Result<Value, CliError> {
    let line = overage_limit(args, "dimension line")?;
    let overrun = overrun_limit(args, "dimension line")?;
    if line.is_none() && overrun.is_none() {
        return Err(CliError::Usage(
            "dimension line needs --overage-limit <n>|none (the line) and/or --overrun-limit <n>|none (the most one commit may book as overrun past it)".into(),
        ));
    }
    let mut body = json!({});
    if let Some(l) = line {
        body["pbrOverageLimits"] = json!({ dimension: l });
    }
    if let Some(o) = overrun {
        body["pbrOverrunLimits"] = json!({ dimension: o });
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn modes_parse_to_wire_names() {
        assert_eq!(parse_mode("metered-overage", "x").unwrap(), "MeteredOverage");
        assert_eq!(parse_mode("MeteredOverage", "x").unwrap(), "MeteredOverage");
        assert_eq!(parse_mode("locking", "x").unwrap(), "Locking");
        assert!(parse_mode("debt", "x").is_err());
    }

    #[test]
    fn overage_limit_forms() {
        assert_eq!(overage_limit(&flags(&[]), "x").unwrap(), None);
        assert_eq!(overage_limit(&flags(&[("overage-limit", "100")]), "x").unwrap(), Some(Some(100.0)));
        assert_eq!(overage_limit(&flags(&[("overage-limit", "none")]), "x").unwrap(), Some(None));
        assert!(overage_limit(&flags(&[("overage-limit", "-1")]), "x").is_err());
        assert!(overage_limit(&flags(&[("overage-limit", "lots")]), "x").is_err());
    }

    #[test]
    fn mode_text_shows_the_line() {
        assert_eq!(mode_text(&json!({"raMode": "MeteredOverage", "raOverageLimit": 50})), "MeteredOverage (line=50)");
        assert_eq!(mode_text(&json!({"raMode": "MeteredOverage"})), "MeteredOverage (no line)");
        assert_eq!(mode_text(&json!({"raMode": "Locking"})), "Locking");
        assert_eq!(
            mode_text(&json!({"raMode": "MeteredOverage", "raOverageLimit": 20, "raOverrunLimit": 100})),
            "MeteredOverage (line=20, overrun-limit=100)"
        );
    }

    #[test]
    fn overrun_limit_forms() {
        assert_eq!(overrun_limit(&flags(&[]), "x").unwrap(), None);
        assert_eq!(overrun_limit(&flags(&[("overrun-limit", "100")]), "x").unwrap(), Some(Some(100.0)));
        assert_eq!(overrun_limit(&flags(&[("overrun-limit", "none")]), "x").unwrap(), Some(None));
        assert!(overrun_limit(&flags(&[("overrun-limit", "-1")]), "x").is_err());
        assert!(overrun_limit(&flags(&[("overrun-limit", "lots")]), "x").is_err());
    }

    #[test]
    fn line_sets_the_line_the_overrun_limit_or_both() {
        let both = line_body(&flags(&[("overage-limit", "20"), ("overrun-limit", "100")]), "usd").unwrap();
        assert_eq!(both, json!({"pbrOverageLimits": {"usd": 20.0}, "pbrOverrunLimits": {"usd": 100.0}}));
        let off = line_body(&flags(&[("overrun-limit", "none")]), "usd").unwrap();
        assert_eq!(off, json!({"pbrOverrunLimits": {"usd": null}}));
        assert!(line_body(&flags(&[]), "usd").is_err());
    }
}
