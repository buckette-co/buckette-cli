//! `attribution list|show|apply`: a tenant's attribution maps (tables of
//! rates that turn bucket units into another unit, EUR say), stored and
//! applied by control-plane (the routes are
//! `/tenants/:id/attribution-maps`).
//!
//! The one command of this CLI that talks to control-plane rather than to
//! buckette-core, so it resolves its own credentials
//! (`config::resolve_control_plane`: a `cpk_...` key, control-plane's URL and
//! a tenant) instead of the core api-key/base-url pair every other command
//! uses. Read-only from the map's side: `apply` prices figures and stores
//! nothing. Creating and editing maps is the Console's Prices panel.

use crate::api::Client;
use crate::args;
use crate::config;
use crate::error::CliError;
use serde_json::{json, Value};
use std::collections::HashMap;

pub const ACTIONS: &str = "list, show, apply";

pub fn run(args: &HashMap<String, String>) -> Result<(), CliError> {
    println!("{}", text(args)?);
    Ok(())
}

/// The whole command as a string (the MCP tool's shape too).
pub fn text(args: &HashMap<String, String>) -> Result<String, CliError> {
    let action = args::value(args, "action")
        .ok_or_else(|| CliError::Usage(format!("attribution needs an action (one of: {ACTIONS})")))?
        .to_string();
    if !["list", "show", "apply"].contains(&action.as_str()) {
        return Err(CliError::Usage(format!("unknown attribution action '{action}' (one of: {ACTIONS})")));
    }
    let resolved = config::resolve_control_plane(args)?;
    let client = Client::new(resolved.base_url.clone(), resolved.api_key.clone());
    let tenant = tenant_id(&client, &resolved)?;
    let base = format!("/tenants/{tenant}/attribution-maps");
    let json_out = wants_json(args)?;
    match action.as_str() {
        "list" => {
            let deleted = args::value(args, "deleted").is_some_and(|v| v != "false");
            let path = if deleted { format!("{base}/deleted") } else { base };
            let maps = client.get(&path)?;
            Ok(if json_out { pretty(&maps) } else { format_list(&maps) })
        }
        "show" => {
            let id = map_id(&client, &base, args)?;
            let m = client.get(&format!("{base}/{id}"))?;
            Ok(if json_out { pretty(&m) } else { format_show(&m) })
        }
        _ => {
            let body = apply_body(args)?;
            let id = map_id(&client, &base, args)?;
            let answer = client.post(&format!("{base}/{id}/apply"), &body)?;
            Ok(if json_out { pretty(&answer) } else { format_apply(&answer) })
        }
    }
}

pub fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
}

/// `--json <anything>` or `--format json` (as `pack` spells it).
pub fn wants_json(args: &HashMap<String, String>) -> Result<bool, CliError> {
    if args.contains_key("json") {
        return Ok(args::value(args, "json") != Some("false"));
    }
    match args::value(args, "format").unwrap_or("text") {
        "text" => Ok(false),
        "json" => Ok(true),
        other => Err(CliError::Usage(format!("--format must be text or json (got '{other}')"))),
    }
}

// * Which tenant, which map -------------------------------------------------

/// Control-plane's id for the tenant to act on. `--tenant` (or the context's
/// `control_plane_tenant`) may be control-plane's tenant id, the
/// buckette-core tenant id or the tenant's name; without one, the context's
/// core `tenant_id` is looked up, and failing that an account with exactly
/// one tenant uses it. A value that matches none of the account's
/// provisioned tenants but is a UUID is used as given, since an external
/// tenant (a self-hosted core the Console connects to) is not in
/// `GET /tenants` and its maps are still listable.
pub fn tenant_id(client: &Client, resolved: &config::ResolvedControlPlane) -> Result<String, CliError> {
    let tenants = client.get("/tenants")?;
    pick_tenant(&tenants, resolved.tenant.as_deref(), resolved.core_tenant_id.as_deref())
}

pub fn pick_tenant(tenants: &Value, wanted: Option<&str>, core_tenant: Option<&str>) -> Result<String, CliError> {
    let rows: Vec<&Value> = tenants.as_array().map(|a| a.iter().collect()).unwrap_or_default();
    let field = |t: &Value, k: &str| t.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let describe = || {
        rows.iter()
            .map(|t| format!("  {}  {} (core tenant {})", field(t, "ptiId"), field(t, "ptiTenantName"), field(t, "ptiTenantId")))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let find = |w: &str| -> Vec<&Value> {
        let by_id: Vec<&Value> = rows
            .iter()
            .copied()
            .filter(|t| field(t, "ptiId") == w || field(t, "ptiTenantId") == w)
            .collect();
        if !by_id.is_empty() {
            return by_id;
        }
        rows.iter().copied().filter(|t| field(t, "ptiTenantName") == w).collect()
    };
    if let Some(w) = wanted {
        return match find(w).as_slice() {
            [one] => Ok(field(one, "ptiId")),
            [] if looks_like_uuid(w) => Ok(w.to_string()),
            [] => Err(CliError::Usage(format!(
                "no tenant of this account is '{w}' (by id, core tenant id or name). Its tenants:\n{}",
                describe()
            ))),
            _ => Err(CliError::Usage(format!(
                "several tenants are named '{w}'; pass --tenant with an id instead:\n{}",
                describe()
            ))),
        };
    }
    if let Some(core) = core_tenant {
        if let [one] = find(core).as_slice() {
            return Ok(field(one, "ptiId"));
        }
    }
    match rows.as_slice() {
        [one] => Ok(field(one, "ptiId")),
        [] => Err(CliError::Usage("this account has no tenants; pass --tenant <id> for an external one".into())),
        _ => Err(CliError::Usage(format!(
            "this account has several tenants; pass --tenant <id or name> (or pin one with \
             `config pin --control-plane-tenant <id or name>`):\n{}",
            describe()
        ))),
    }
}

pub fn looks_like_uuid(s: &str) -> bool {
    s.len() == 36
        && s.chars().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) { c == '-' } else { c.is_ascii_hexdigit() }
        })
}

/// `--map` is a map's id or its exact name; a name is looked up in the live
/// maps (one `GET`).
fn map_id(client: &Client, base: &str, args: &HashMap<String, String>) -> Result<String, CliError> {
    let wanted = args::value(args, "map")
        .ok_or_else(|| CliError::Usage("this action needs --map <id or name> (see `attribution list`)".into()))?;
    if looks_like_uuid(wanted) {
        return Ok(wanted.to_string());
    }
    pick_map(&client.get(base)?, wanted)
}

pub fn pick_map(maps: &Value, wanted: &str) -> Result<String, CliError> {
    let rows: Vec<&Value> = maps.as_array().map(|a| a.iter().collect()).unwrap_or_default();
    let named: Vec<&&Value> = rows.iter().filter(|m| m.get("atmName").and_then(Value::as_str) == Some(wanted)).collect();
    match named.as_slice() {
        [one] => Ok(s(one, "atmId")),
        [] => {
            let names: Vec<String> = rows.iter().map(|m| format!("'{}'", s(m, "atmName"))).collect();
            Err(CliError::Usage(format!(
                "no map named '{wanted}' (maps: {})",
                if names.is_empty() { "none".to_string() } else { names.join(", ") }
            )))
        }
        _ => Err(CliError::Usage(format!("several maps are named '{wanted}'; pass --map <id> (see `attribution list`)"))),
    }
}

// * The apply request -------------------------------------------------------

/// The body of `POST .../apply` from the flags; every field is optional on
/// the server, so only the ones given are sent.
pub fn apply_body(args: &HashMap<String, String>) -> Result<Value, CliError> {
    let mut body = serde_json::Map::new();
    if let Some(d) = args::value(args, "window-days") {
        let n: i64 = d.parse().map_err(|_| CliError::Usage(format!("--window-days must be a whole number (got '{d}')")))?;
        body.insert("aamWindowDays".into(), json!(n));
    }
    if let Some(g) = args::value(args, "granularity") {
        if !["total", "day", "week", "month"].contains(&g) {
            return Err(CliError::Usage(format!("--granularity must be total, day, week or month (got '{g}')")));
        }
        body.insert("aamGranularity".into(), json!(g));
    }
    if let Some(m) = args::value(args, "measure") {
        if !["consumed", "credited", "shortfall", "discarded"].contains(&m) {
            return Err(CliError::Usage(format!("--measure must be consumed, credited, shortfall or discarded (got '{m}')")));
        }
        body.insert("aamMeasure".into(), json!(m));
    }
    if let Some(p) = args::value(args, "projection") {
        body.insert("aamProjection".into(), parse_projection(p)?);
    }
    if let Some(p) = args::value(args, "predicate") {
        let v: Value = serde_json::from_str(p).map_err(|e| CliError::Usage(format!("--predicate is not JSON: {e}")))?;
        if !v.is_array() {
            return Err(CliError::Usage("--predicate must be a JSON array of clauses, e.g. '[{\"tag\":\"ByMetadata\",\"contents\":[\"project\",\"x\"]}]'".into()));
        }
        body.insert("aamPredicate".into(), v);
    }
    if let Some(d) = args::value(args, "as-of") {
        body.insert("aamAsOf".into(), json!(d));
    }
    Ok(Value::Object(body))
}

/// `metadata:<key>`, `label-prefix:<prefix>`, `class`, `bucket`, `rule`,
/// `none`, or the JSON object itself (`{"metadata":"project"}`).
pub fn parse_projection(p: &str) -> Result<Value, CliError> {
    let p = p.trim();
    if p.starts_with('{') || p == "null" {
        return serde_json::from_str(p).map_err(|e| CliError::Usage(format!("--projection is not JSON: {e}")));
    }
    if let Some(k) = p.strip_prefix("metadata:") {
        return Ok(json!({ "metadata": k }));
    }
    if let Some(k) = p.strip_prefix("label-prefix:") {
        return Ok(json!({ "labelPrefix": k }));
    }
    match p {
        "none" | "all" => Ok(Value::Null),
        "class" => Ok(json!({ "class": true })),
        "bucket" => Ok(json!({ "bucket": true })),
        "rule" => Ok(json!({ "rule": true })),
        other => Err(CliError::Usage(format!(
            "unknown --projection '{other}' (one of: metadata:<key>, label-prefix:<prefix>, class, bucket, rule, none)"
        ))),
    }
}

// * Text output --------------------------------------------------------------

fn s(v: &Value, k: &str) -> String {
    match v.get(k) {
        Some(Value::String(x)) => x.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn day(ts: &str) -> &str {
    ts.get(..10).unwrap_or(ts)
}

pub fn format_list(maps: &Value) -> String {
    let rows = maps.as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        return "(no attribution maps; create one in the Console: Monitors > Prices)".to_string();
    }
    let mut lines = Vec::new();
    for m in &rows {
        let map = m.get("atmMap").cloned().unwrap_or(Value::Null);
        let target = map.get("target").cloned().unwrap_or(Value::Null);
        let rules = map.get("rules").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
        let deleted = match m.get("atmDeletedAt").and_then(Value::as_str) {
            Some(d) => format!("  deleted {}", day(d)),
            None => String::new(),
        };
        lines.push(format!(
            "{}  {}  unit={} rules={} updated={}{deleted}",
            s(m, "atmId"),
            s(m, "atmName"),
            s(&target, "unit"),
            rules,
            day(&s(m, "atmUpdatedAt")),
        ));
    }
    lines.push(format!("{} map(s). `attribution show --map <id or name>` for its rules, `attribution apply --map ...` to price figures.", rows.len()));
    lines.join("\n")
}

fn clause_text(c: &Value) -> String {
    if let Some(pair) = c.get("metadata").and_then(Value::as_array) {
        let k = pair.first().and_then(Value::as_str).unwrap_or("");
        let v = match pair.get(1) {
            Some(Value::String(x)) => x.clone(),
            Some(other) => other.to_string(),
            None => String::new(),
        };
        return format!("{k}={v}");
    }
    for (key, label) in [("label", "label:"), ("class", "class:"), ("descendantOf", "under:")] {
        if let Some(v) = c.get(key) {
            return format!("{label}{}", v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()));
        }
    }
    c.to_string()
}

pub fn format_show(m: &Value) -> String {
    let map = m.get("atmMap").cloned().unwrap_or(Value::Null);
    let target = map.get("target").cloned().unwrap_or(Value::Null);
    let mut lines = vec![
        format!("{}  ({})", s(m, "atmName"), s(m, "atmId")),
        format!("target: {} ({} decimals)", s(&target, "unit"), s(&target, "decimals")),
        format!("created {}  updated {}", day(&s(m, "atmCreatedAt")), day(&s(m, "atmUpdatedAt"))),
    ];
    if let Some(d) = m.get("atmDeletedAt").and_then(Value::as_str) {
        lines.push(format!("deleted {} (restore it in the Console)", day(d)));
    }
    let rules = map.get("rules").and_then(Value::as_array).cloned().unwrap_or_default();
    if rules.is_empty() {
        lines.push("rules: none (every figure is unpriced)".to_string());
    } else {
        lines.push(format!("rules ({}; the rule number is what `apply` cites as rule=N):", rules.len()));
    }
    for (i, r) in rules.iter().enumerate() {
        let matches: Vec<String> = r.get("match").and_then(Value::as_array).map(|a| a.iter().map(clause_text).collect()).unwrap_or_default();
        let matched = if matches.is_empty() { "every bucket".to_string() } else { matches.join(", ") };
        let from = r.get("from").and_then(Value::as_str).unwrap_or("always");
        let until = r.get("until").and_then(Value::as_str).map(|u| format!(" until {u}")).unwrap_or_default();
        let note = r.get("note").and_then(Value::as_str).map(|n| format!("  \"{n}\"")).unwrap_or_default();
        lines.push(format!(
            "  [{i}] {} x {} {} per unit  where {matched}  from {from}{until}{note}",
            s(r, "dimension"),
            s(r, "rate"),
            s(&target, "unit"),
        ));
    }
    lines.push("Most specific rule wins (more clauses, then later from); a figure no rule prices is reported as unpriced, never as zero.".to_string());
    lines.join("\n")
}

pub fn format_apply(a: &Value) -> String {
    let unit = s(a, "arUnit");
    let window = a.get("arWindow").cloned().unwrap_or(Value::Null);
    let since = window.get("since").and_then(Value::as_str).map(day).unwrap_or("?");
    let until = window.get("until").and_then(Value::as_str).map(day).unwrap_or("?");
    let granularity = s(&window, "granularity");
    let projection = match a.get("arProjection") {
        None | Some(Value::Null) => "none".to_string(),
        Some(p) => p.to_string(),
    };
    let mut lines = vec![
        format!("{} in {unit}: {} from {since} to {until} (until excluded), {granularity}", s(a, "arMap"), s(a, "arMeasure")),
        format!("buckets matched: {}  projection: {projection}", s(a, "arBuckets")),
    ];
    let points = a.get("arPoints").and_then(Value::as_array).cloned().unwrap_or_default();
    if points.is_empty() {
        lines.push("(no amounts: nothing matched or nothing was priced)".to_string());
    }
    let mut last_start: Option<String> = None;
    for p in &points {
        let start = p.get("apStart").and_then(Value::as_str).map(|d| day(d).to_string());
        if let Some(st) = &start {
            if last_start.as_ref() != Some(st) {
                lines.push(format!("{st}:"));
                last_start = Some(st.clone());
            }
        }
        let indent = if start.is_some() { "  " } else { "" };
        lines.push(format!("{indent}{}  {} {unit}", s(p, "apGroup"), s(p, "apAmount")));
        for part in p.get("apParts").and_then(Value::as_array).cloned().unwrap_or_default() {
            lines.push(format!(
                "{indent}    {} {} x {} = {} (rule {})",
                s(&part, "dimension"),
                s(&part, "quantity"),
                s(&part, "rate"),
                s(&part, "amount"),
                s(&part, "rule"),
            ));
        }
    }
    let unpriced = a.get("arUnpriced").and_then(Value::as_array).cloned().unwrap_or_default();
    for u in &unpriced {
        lines.push(format!(
            "not priced: {} {} on {} bucket(s) (no rule matches; this is not zero)",
            s(u, "quantity"),
            s(u, "dimension"),
            s(u, "buckets"),
        ));
    }
    let one_day = a.get("arPricedAtOneDay").and_then(Value::as_array).cloned().unwrap_or_default();
    if !one_day.is_empty() {
        let on = a.get("arUndatedPricedOn").and_then(Value::as_str).map(day).unwrap_or("one day");
        for u in &one_day {
            lines.push(format!(
                "priced at one day ({on}) although its rule changed in the window: {} {}",
                s(u, "quantity"),
                s(u, "dimension"),
            ));
        }
    }
    if a.get("arTruncated").and_then(Value::as_bool) == Some(true) {
        lines.push("truncated: more groups than shown; the rest are summed under (other)".to_string());
    }
    if a.get("arSourceTruncated").and_then(Value::as_bool) == Some(true) {
        lines.push("source truncated: buckette-core cut a read short, so these amounts are lower bounds; narrow --predicate or --window-days".to_string());
    }
    lines.push(format!(
        "amounts are rounded once per group to {} decimals; parts are shown rounded, so they may differ from the total by less than the last place.",
        s(a, "arDecimals")
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    const T1: &str = "11111111-1111-1111-1111-111111111111";
    const C1: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
    const T2: &str = "22222222-2222-2222-2222-222222222222";
    const M1: &str = "33333333-3333-3333-3333-333333333333";

    fn tenants() -> Value {
        json!([
            {"ptiId": T1, "ptiTenantId": C1, "ptiTenantName": "prod"},
            {"ptiId": T2, "ptiTenantId": "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb", "ptiTenantName": "staging"}
        ])
    }

    fn sample_map() -> Value {
        json!({
            "atmId": M1, "atmName": "Anthropic list prices",
            "atmCreatedAt": "2026-10-20T10:00:00Z", "atmUpdatedAt": "2026-10-21T10:00:00Z", "atmDeletedAt": null,
            "atmMap": {"name": "Anthropic list prices", "target": {"unit": "EUR", "decimals": 2},
                "rules": [
                    {"dimension": "output_tokens", "match": [{"metadata": ["model", "claude-opus"]}], "rate": "0.000069", "from": "2026-10-01"},
                    {"dimension": "output_tokens", "match": [{"metadata": ["model", "claude-opus"]}, {"class": "batch"}], "rate": "0.0000345", "from": "2026-10-01", "note": "batch discount"}
                ]}
        })
    }

    fn sample_answer() -> Value {
        json!({
            "arMap": "Anthropic list prices", "arUnit": "EUR", "arDecimals": 2,
            "arProjection": {"metadata": "project"},
            "arPoints": [
                {"apStart": null, "apGroup": "kitchensink-hs", "apAmount": "41.27",
                 "apParts": [{"dimension": "output_tokens", "quantity": 412000, "rate": "0.000069", "amount": "28.43", "rule": 1}]},
                {"apStart": null, "apGroup": "(none)", "apAmount": "3.10", "apParts": []}
            ],
            "arUnpriced": [{"dimension": "web_search_requests", "quantity": 14, "buckets": 2}],
            "arPricedAtOneDay": [], "arUndatedPricedOn": null,
            "arWindow": {"since": "2026-10-16T00:00:00Z", "until": "2026-10-24T00:00:00Z", "granularity": "total"},
            "arTruncated": false, "arMeasure": "consumed", "arBuckets": 12, "arSourceTruncated": true
        })
    }

    #[test]
    fn a_tenant_is_found_by_any_of_its_names() {
        for w in [T1, C1, "prod"] {
            assert_eq!(pick_tenant(&tenants(), Some(w), None).unwrap(), T1, "{w}");
        }
        // The context's core tenant id picks it when nothing is named.
        assert_eq!(pick_tenant(&tenants(), None, Some(C1)).unwrap(), T1);
        // An unknown UUID is passed through (an external tenant).
        let ext = "44444444-4444-4444-4444-444444444444";
        assert_eq!(pick_tenant(&tenants(), Some(ext), None).unwrap(), ext);
        assert!(pick_tenant(&tenants(), Some("nope"), None).unwrap_err().to_string().contains("staging"));
        // Several tenants and nothing to choose by: an error listing them.
        assert!(pick_tenant(&tenants(), None, None).is_err());
        let one = json!([{"ptiId": T2, "ptiTenantId": "x", "ptiTenantName": "only"}]);
        assert_eq!(pick_tenant(&one, None, None).unwrap(), T2);
    }

    #[test]
    fn a_map_is_found_by_name() {
        let maps = json!([sample_map()]);
        assert_eq!(pick_map(&maps, "Anthropic list prices").unwrap(), M1);
        assert!(pick_map(&maps, "Other").unwrap_err().to_string().contains("'Anthropic list prices'"));
    }

    #[test]
    fn projection_shorthands() {
        assert_eq!(parse_projection("metadata:project").unwrap(), json!({"metadata": "project"}));
        assert_eq!(parse_projection("label-prefix:model:").unwrap(), json!({"labelPrefix": "model:"}));
        assert_eq!(parse_projection("class").unwrap(), json!({"class": true}));
        assert_eq!(parse_projection("none").unwrap(), Value::Null);
        assert_eq!(parse_projection("{\"rule\":true}").unwrap(), json!({"rule": true}));
        assert!(parse_projection("team").is_err());
    }

    #[test]
    fn apply_body_sends_only_what_was_given() {
        assert_eq!(apply_body(&flags(&[])).unwrap(), json!({}));
        let b = apply_body(&flags(&[
            ("window-days", "30"),
            ("granularity", "week"),
            ("measure", "credited"),
            ("projection", "metadata:project"),
            ("predicate", "[{\"tag\":\"ByStatus\",\"contents\":\"Active\"}]"),
            ("as-of", "2026-10-20"),
        ]))
        .unwrap();
        assert_eq!(
            b,
            json!({"aamWindowDays": 30, "aamGranularity": "week", "aamMeasure": "credited",
                   "aamProjection": {"metadata": "project"},
                   "aamPredicate": [{"tag": "ByStatus", "contents": "Active"}], "aamAsOf": "2026-10-20"})
        );
        assert!(apply_body(&flags(&[("granularity", "hour")])).is_err());
        assert!(apply_body(&flags(&[("predicate", "{}")])).is_err());
    }

    #[test]
    fn show_lists_rules_with_their_numbers() {
        let t = format_show(&sample_map());
        assert!(t.contains("target: EUR (2 decimals)"));
        assert!(t.contains("[0] output_tokens x 0.000069 EUR per unit  where model=claude-opus  from 2026-10-01"));
        assert!(t.contains("[1] output_tokens x 0.0000345 EUR per unit  where model=claude-opus, class:batch"));
        assert!(t.contains("\"batch discount\""));
    }

    #[test]
    fn apply_text_says_what_is_unpriced_and_lower_bounds() {
        let t = format_apply(&sample_answer());
        assert!(t.contains("Anthropic list prices in EUR: consumed from 2026-10-16 to 2026-10-24"));
        assert!(t.contains("kitchensink-hs  41.27 EUR"));
        assert!(t.contains("output_tokens 412000 x 0.000069 = 28.43 (rule 1)"));
        assert!(t.contains("not priced: 14 web_search_requests on 2 bucket(s)"));
        assert!(t.contains("lower bounds"));
    }

    #[test]
    fn apply_text_groups_a_series_by_day() {
        let mut a = sample_answer();
        a["arPoints"] = json!([
            {"apStart": "2026-10-20T00:00:00Z", "apGroup": "all", "apAmount": "1.00", "apParts": []},
            {"apStart": "2026-10-21T00:00:00Z", "apGroup": "all", "apAmount": "2.00", "apParts": []}
        ]);
        let t = format_apply(&a);
        assert!(t.contains("2026-10-20:\n  all  1.00 EUR\n2026-10-21:\n  all  2.00 EUR"));
    }

    #[test]
    fn list_text_is_one_line_per_map() {
        let t = format_list(&json!([sample_map()]));
        assert!(t.starts_with(&format!("{M1}  Anthropic list prices  unit=EUR rules=2 updated=2026-10-21")));
        assert!(format_list(&json!([])).contains("Prices"));
    }

    /// A test double for control-plane: answers each request from `routes`
    /// (method and path) and records what it was sent.
    fn fake_control_plane(routes: Vec<(&'static str, &'static str, Value)>) -> (String, std::sync::mpsc::Receiver<(String, String, String)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(routes.len()) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut len = 0usize;
                let mut auth = String::new();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if lower.starts_with("authorization:") {
                        auth = h.trim().to_string();
                    }
                }
                let mut body = vec![0u8; len];
                reader.read_exact(&mut body).unwrap();
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap().to_string();
                let path = parts.next().unwrap().to_string();
                let answer = routes
                    .iter()
                    .find(|(m, p, _)| *m == method && *p == path)
                    .map(|(_, _, v)| v.to_string())
                    .unwrap_or_else(|| "{}".to_string());
                tx.send((format!("{method} {path}"), String::from_utf8(body).unwrap(), auth)).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });
        (format!("http://{addr}"), rx)
    }

    #[test]
    fn apply_by_name_reaches_the_routes_with_the_cpk_key() {
        let (url, rx) = fake_control_plane(vec![
            ("GET", "/tenants", tenants()),
            ("GET", "/tenants/11111111-1111-1111-1111-111111111111/attribution-maps", json!([sample_map()])),
            ("POST", "/tenants/11111111-1111-1111-1111-111111111111/attribution-maps/33333333-3333-3333-3333-333333333333/apply", sample_answer()),
        ]);
        let dir = std::env::temp_dir().join(format!("buckette-cli-attr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("context.json");
        std::fs::write(&path, "{}").unwrap();
        let out = text(&flags(&[
            ("action", "apply"),
            ("path", path.to_str().unwrap()),
            ("control-plane-url", &url),
            ("control-plane-key", "cpk_test"),
            ("tenant", "prod"),
            ("map", "Anthropic list prices"),
            ("projection", "metadata:project"),
        ]))
        .unwrap();
        assert!(out.contains("kitchensink-hs  41.27 EUR"), "{out}");
        let seen: Vec<_> = rx.try_iter().collect();
        assert_eq!(seen.len(), 3);
        assert!(seen.iter().all(|(_, _, auth)| auth == "Authorization: Bearer cpk_test"));
        assert_eq!(serde_json::from_str::<Value>(&seen[2].1).unwrap(), json!({"aamProjection": {"metadata": "project"}}));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
