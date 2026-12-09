use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::{json, Value};
use std::collections::HashMap;

/// `--scopes read,consume,refill` -> `["ScopeRead","ScopeConsume","ScopeRefill"]`
/// (buckette-core's Scope, plain-string encoding since it's an all-nullary sum).
/// `bid` is ScopeBid, the auction participant's scope; `auction set
/// --key-scopes` uses this too (core refuses `bid` there).
pub fn parse_scopes(raw: &str) -> Result<Vec<Value>, CliError> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| match s {
            "read" => Ok(json!("ScopeRead")),
            "consume" => Ok(json!("ScopeConsume")),
            "refill" => Ok(json!("ScopeRefill")),
            "admin" => Ok(json!("ScopeAdmin")),
            "bid" => Ok(json!("ScopeBid")),
            other => Err(CliError::Usage(format!(
                "unknown scope '{other}' (one of: read, consume, refill, admin, bid)"
            ))),
        })
        .collect()
}

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    let resp = execute(client, args, bucket_id)?;
    println!("{}", format_result(&resp));
    Ok(())
}

/// The HTTP call and its argument parsing, split from `run`'s printing so
/// `commands::mcp`'s `delegate` tool can reuse it without duplicating the
/// request construction — same split as `commands::split::execute`.
pub fn execute(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<Value, CliError> {
    let name =
        args::value(args, "name").ok_or_else(|| CliError::Usage("delegate needs --name".into()))?;
    let scopes_raw =
        args::value(args, "scopes").ok_or_else(|| CliError::Usage("delegate needs --scopes (comma-separated: read,consume,refill,admin,bid)".into()))?;
    let scopes = parse_scopes(scopes_raw)?;

    let target_bucket_id = args::value(args, "bucket-id").map(str::to_string).or(bucket_id);
    // `--bucket-id a,b`: a key with several roots (cakreBucketIds), e.g. a
    // funded auction's bidder, which reaches the auctioned bucket and its
    // own payer. One id keeps the single-root field.
    let roots: Vec<String> = target_bucket_id
        .as_deref()
        .map(|raw| raw.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect())
        .unwrap_or_default();
    let (single, several) = if roots.len() > 1 { (Value::Null, json!(roots)) } else { (json!(roots.first()), Value::Null) };

    let expires_at = args::value(args, "expires-at").map(Value::from).unwrap_or(Value::Null);
    let expires_in_minutes = match args::value(args, "expires-in-minutes") {
        Some(raw) => {
            let n: i64 = raw
                .parse()
                .map_err(|_| CliError::Usage("--expires-in-minutes must be a whole number".into()))?;
            json!(n)
        }
        None => Value::Null,
    };
    let rate_limit_rpm = match args::value(args, "rate-limit-rpm") {
        Some(raw) => json!(raw
            .parse::<i64>()
            .map_err(|_| CliError::Usage("--rate-limit-rpm must be a whole number".into()))?),
        None => Value::Null,
    };
    let rate_limit_burst = match args::value(args, "rate-limit-burst") {
        Some(raw) => json!(raw
            .parse::<i64>()
            .map_err(|_| CliError::Usage("--rate-limit-burst must be a whole number".into()))?),
        None => Value::Null,
    };

    let body = json!({
        "cakreName": name,
        "cakreScopes": scopes,
        "cakreExpiresAt": expires_at,
        "cakreExpiresInMinutes": expires_in_minutes,
        "cakreRateLimitRpm": rate_limit_rpm,
        "cakreRateLimitBurst": rate_limit_burst,
        "cakreBucketId": single,
        "cakreBucketIds": several,
    });
    client.post("/api-keys", &body)
}

/// Same rendering `run` prints, shared with `commands::mcp`'s `delegate`
/// tool — see `commands::history::text` for why `commands::mcp` needs a
/// string-returning shape rather than printing directly.
pub fn format_result(resp: &Value) -> String {
    let id = resp.get("cakrId").and_then(Value::as_str).unwrap_or("?");
    let name = resp.get("cakrName").and_then(Value::as_str).unwrap_or("?");
    let key = resp.get("cakrKey").and_then(Value::as_str).unwrap_or("?");
    let mut text = format!(
        "api key {id} created for '{name}'\n  key: {key}  (shown once — store it now, it cannot be retrieved again)"
    );
    match resp.get("cakrBucketIds").and_then(Value::as_array) {
        Some(ids) if ids.len() > 1 => {
            let ids: Vec<&str> = ids.iter().filter_map(Value::as_str).collect();
            text.push_str(&format!("\n  scoped to buckets: {}", ids.join(", ")));
        }
        _ => {
            if let Some(b) = resp.get("cakrBucketId").and_then(Value::as_str) {
                text.push_str(&format!("\n  scoped to bucket: {b}"));
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::receipt::tests as r;

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn one_root_or_several_and_the_bid_scope() {
        let (core, seen) = r::fake_core(vec![("POST", "/api-keys".to_string(), 201, "{}".to_string())], 2);
        let client = Client::new(core, "k".into());
        execute(&client, &flags(&[("name", "n"), ("scopes", "bid"), ("bucket-id", "a, b")]), None).unwrap();
        let body: Value = serde_json::from_str(&seen.recv().unwrap().1).unwrap();
        assert_eq!(body["cakreScopes"], json!(["ScopeBid"]));
        assert_eq!(body["cakreBucketIds"], json!(["a", "b"]));
        assert!(body["cakreBucketId"].is_null());
        execute(&client, &flags(&[("name", "n"), ("scopes", "read")]), Some("p".into())).unwrap();
        let body: Value = serde_json::from_str(&seen.recv().unwrap().1).unwrap();
        assert_eq!(body["cakreBucketId"], json!("p"));
        assert!(body["cakreBucketIds"].is_null());
        assert!(format_result(&json!({"cakrBucketIds": ["a", "b"]})).contains("scoped to buckets: a, b"));
    }
}
