use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::Value;
use std::collections::HashMap;

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    println!("{}", execute(client, args, bucket_id, true)?);
    Ok(())
}

/// The rules the answer proposes, as `--apply` names them.
const RULES: [&str; 3] = ["reset", "carry_over", "custom"];

/// A replenishment policy dry-run against the bucket's recorded periods
/// (core `GET /buckets/:id/replenishment-dry-run`),
/// read-only unless `allow_apply` and `--apply <rule>` are both given.
/// Applying sends the rule's `switch`: its `patch_bucket` body to
/// `PATCH /buckets/:id`, then its `put_replenish_config` body to
/// `PUT /buckets/:id/replenish-config`, in that order,
/// and needs `--confirm <bucket-id>` repeating the bucket id, as
/// `class-floors` does. A rule whose `switch` is null is refused with its
/// `switch_blocked` reason. The MCP tool passes `allow_apply = false`.
pub fn execute(
    client: &Client,
    args: &HashMap<String, String>,
    bucket_id: Option<String>,
    allow_apply: bool,
) -> Result<String, CliError> {
    let id = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage("replenishment-dry-run needs --bucket-id (or a bucket_id pinned in config)".into())
    })?;
    let path = format!("/buckets/{id}/replenishment-dry-run{}", query(args)?);
    let resp = client.get(&path)?;
    let mut out = text(&resp);

    let Some(rule) = args::value(args, "apply") else {
        if allow_apply && resp.get("proposals").is_some_and(|p| !p.is_null()) {
            out.push_str(&format!(
                "\nnothing is set by this. To switch to a proposal: buckette-cli replenishment-dry-run --bucket-id {id} \
                 --apply reset|carry_over|custom --confirm {id} (with the same --dimension and other flags)."
            ));
        }
        return Ok(out);
    };
    if !allow_apply {
        return Err(CliError::Usage(
            "apply is not available here; run buckette-cli replenishment-dry-run --apply <rule> --confirm <bucket-id> from the command line".into(),
        ));
    }
    if !RULES.contains(&rule) {
        return Err(CliError::Usage(format!("--apply must be one of reset, carry_over, custom (got '{rule}')")));
    }
    let (patch, put) = switch_of(&resp, rule)?;
    if args::value(args, "confirm") != Some(id.as_str()) {
        out.push_str(&format!(
            "\nnot applied: --apply {rule} also needs --confirm {id} (the bucket id, repeated) because it changes the dimension's mode and limit and replaces the bucket's replenishment configuration. Re-run with both to apply."
        ));
        return Ok(out);
    }
    client.patch(&format!("/buckets/{id}"), &patch)?;
    out.push_str(&format!("\napplied ({rule}) 1/2: PATCH /buckets/{id} with switch.patch_bucket"));
    client.put(&format!("/buckets/{id}/replenish-config"), &put)?;
    out.push_str(&format!("\napplied ({rule}) 2/2: PUT /buckets/{id}/replenish-config with switch.put_replenish_config"));
    Ok(out)
}

/// The query string from the flags. `--amount`, `--cap` and `--carryover`
/// go together (the custom policy), as core requires; the CLI checks it
/// first so the mistake is named here.
fn query(args: &HashMap<String, String>) -> Result<String, CliError> {
    let dimension = args::value(args, "dimension")
        .ok_or_else(|| CliError::Usage("replenishment-dry-run needs --dimension <name>".into()))?;
    let mut pairs: Vec<(&str, String)> = vec![("dimension", dimension.to_string())];
    if let Some(p) = args::value(args, "period") {
        if !["day", "week", "month", "schedule"].contains(&p) {
            return Err(CliError::Usage(format!("--period must be one of day, week, month, schedule (got '{p}')")));
        }
        pairs.push(("period", p.to_string()));
    }
    for flag in ["coverage", "periods"] {
        if let Some(v) = args::value(args, flag) {
            v.parse::<u32>().map_err(|_| CliError::Usage(format!("--{flag} must be a whole number")))?;
            pairs.push((flag, v.to_string()));
        }
    }
    let custom: Vec<Option<&str>> = ["amount", "cap", "carryover"].iter().map(|f| args::value(args, f)).collect();
    match custom.iter().filter(|v| v.is_some()).count() {
        0 => {}
        3 => {
            let carryover = custom[2].unwrap_or_default();
            if !["none", "unlimited"].contains(&carryover) {
                return Err(CliError::Usage(format!("--carryover must be none or unlimited (got '{carryover}')")));
            }
            pairs.push(("amount", custom[0].unwrap_or_default().to_string()));
            pairs.push(("cap", custom[1].unwrap_or_default().to_string()));
            pairs.push(("carryover", carryover.to_string()));
        }
        _ => {
            return Err(CliError::Usage(
                "--amount, --cap and --carryover go together (the custom policy to dry-run)".into(),
            ))
        }
    }
    for (flag, param) in [("uncensored-only", "uncensored_only"), ("subtree", "subtree")] {
        if args::value(args, flag).is_some_and(|v| v == "yes" || v == "true") {
            pairs.push((param, "true".to_string()));
        }
    }
    Ok(format!(
        "?{}",
        pairs.iter().map(|(k, v)| format!("{k}={}", encode(v))).collect::<Vec<_>>().join("&")
    ))
}

fn encode(v: &str) -> String {
    v.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The two bodies of a rule's `switch`, or why there are none.
fn switch_of(resp: &Value, rule: &str) -> Result<(Value, Value), CliError> {
    let proposal = resp.get("proposals").and_then(|p| p.get(rule)).filter(|p| !p.is_null());
    let Some(proposal) = proposal else {
        let why = if resp.get("too_few_periods").and_then(Value::as_bool) == Some(true) {
            "too few complete periods for a proposal"
        } else if resp.get("no_demand").and_then(Value::as_bool) == Some(true) {
            "no demand at this coverage"
        } else if rule == "custom" {
            "no custom policy was given (--amount, --cap, --carryover)"
        } else {
            "the answer has no such proposal"
        };
        return Err(CliError::Usage(format!("cannot apply {rule}: {why}")));
    };
    match proposal.get("switch").filter(|s| !s.is_null()) {
        Some(sw) => {
            let patch = sw.get("patch_bucket").cloned().ok_or_else(|| CliError::Api("switch without patch_bucket".into()))?;
            let put = sw
                .get("put_replenish_config")
                .cloned()
                .ok_or_else(|| CliError::Api("switch without put_replenish_config".into()))?;
            Ok((patch, put))
        }
        None => Err(CliError::Usage(format!(
            "cannot apply {rule}: switch_blocked: {}",
            proposal.get("switch_blocked").and_then(Value::as_str).unwrap_or("no switch for this rule")
        ))),
    }
}

pub fn text(resp: &Value) -> String {
    let mut lines = vec![format!(
        "bucket {} dimension {} mode={} balance={} grain={} (offered {}, recommended {}) periods={} censored={} rows read={} skipped={}",
        s(resp, "bucket_id"),
        s(resp, "dimension"),
        s(resp, "mode"),
        n(resp, "balance"),
        s(resp, "grain"),
        resp.get("grains").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")).unwrap_or_default(),
        opt(resp, "recommended_grain"),
        n(resp, "periods"),
        n(resp, "periods_censored"),
        n(resp, "rows_read"),
        n(resp, "rows_skipped"),
    )];
    if resp.get("subtree").and_then(Value::as_bool) == Some(true) {
        lines.push(format!("subtree: {} buckets under this one", n(resp, "subtree_buckets")));
    }
    if let Some(d) = resp.get("demand").filter(|d| !d.is_null()) {
        lines.push(format!(
            "demand per period: min={} median={} at {}%={} max={} total={} (amounts rounded up to {})",
            n(d, "min"),
            n(d, "median"),
            n(d, "coverage_percent"),
            n(d, "at_coverage"),
            n(d, "max"),
            n(d, "total"),
            n(d, "unit_grain"),
        ));
    }
    lines.push("series (oldest first):".into());
    for p in resp.get("series").and_then(Value::as_array).into_iter().flatten() {
        lines.push(format!(
            "  {} .. {}  demand={} consumed={} shortfall={} mode={}{}",
            s(p, "start"),
            s(p, "end"),
            n(p, "demand"),
            n(p, "consumed"),
            n(p, "shortfall"),
            s(p, "mode"),
            if p.get("observed").and_then(Value::as_bool) == Some(false) { " (not observed)" } else { "" },
        ));
    }
    if resp.get("too_few_periods").and_then(Value::as_bool) == Some(true) {
        lines.push("proposals: none (too few complete periods on this grain)".into());
    } else if resp.get("no_demand").and_then(Value::as_bool) == Some(true) {
        lines.push("proposals: none (no demand at this coverage)".into());
    }
    if let Some(props) = resp.get("proposals").and_then(Value::as_object) {
        lines.push("proposals:".into());
        for rule in RULES {
            match props.get(rule).filter(|p| !p.is_null()) {
                None => lines.push(format!("  {rule}: -")),
                Some(p) => {
                    let pol = p.get("policy").cloned().unwrap_or(Value::Null);
                    let r = p.get("replay").cloned().unwrap_or(Value::Null);
                    lines.push(format!(
                        "  {rule}: amount={} cap={} carryover={} schedule={}",
                        n(&pol, "amount"),
                        n(&pol, "cap"),
                        s(&pol, "carryover"),
                        opt(&pol, "schedule"),
                    ));
                    lines.push(format!(
                        "    replay: start={} supplied={} served={} refused={} (in {} periods) discarded carry-over={} overflow={} left={}",
                        n(&r, "start"),
                        n(&r, "supplied"),
                        n(&r, "served"),
                        n(&r, "refused"),
                        n(&r, "periods_refused"),
                        n(&r, "discarded_carryover"),
                        n(&r, "discarded_overflow"),
                        n(&r, "left"),
                    ));
                    match p.get("switch").filter(|s| !s.is_null()) {
                        Some(_) => lines.push(format!("    switch: ready (--apply {rule})")),
                        None => lines.push(format!(
                            "    switch_blocked: {}",
                            p.get("switch_blocked").and_then(Value::as_str).unwrap_or("no switch")
                        )),
                    }
                }
            }
        }
    }
    lines.push(format!("existing_replenish_config: {}", opt(resp, "existing_replenish_config")));
    for a in resp.get("assumptions").and_then(Value::as_array).into_iter().flatten() {
        lines.push(format!("assumption: {}", a.as_str().unwrap_or("?")));
    }
    lines.join("\n")
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("?")
}

fn n(v: &Value, k: &str) -> String {
    v.get(k).filter(|x| !x.is_null()).map(Value::to_string).unwrap_or_else(|| "-".into())
}

fn opt(v: &Value, k: &str) -> String {
    match v.get(k) {
        None | Some(Value::Null) => "none".into(),
        Some(Value::String(t)) => t.clone(),
        Some(other) => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn query_needs_a_dimension() {
        assert!(matches!(query(&flags(&[])), Err(CliError::Usage(_))));
        assert_eq!(query(&flags(&[("dimension", "tokens")])).unwrap(), "?dimension=tokens");
    }

    #[test]
    fn query_carries_the_flags_and_encodes() {
        let q = query(&flags(&[
            ("dimension", "usd cost"),
            ("period", "week"),
            ("coverage", "90"),
            ("periods", "30"),
            ("uncensored-only", "yes"),
            ("subtree", "true"),
        ]))
        .unwrap();
        assert_eq!(q, "?dimension=usd%20cost&period=week&coverage=90&periods=30&uncensored_only=true&subtree=true");
    }

    #[test]
    fn the_custom_policy_is_all_three_or_none() {
        assert!(matches!(query(&flags(&[("dimension", "t"), ("amount", "5")])), Err(CliError::Usage(_))));
        assert!(matches!(
            query(&flags(&[("dimension", "t"), ("amount", "5"), ("cap", "10"), ("carryover", "limited")])),
            Err(CliError::Usage(_))
        ));
        assert_eq!(
            query(&flags(&[("dimension", "t"), ("amount", "5"), ("cap", "10"), ("carryover", "none")])).unwrap(),
            "?dimension=t&amount=5&cap=10&carryover=none"
        );
    }

    #[test]
    fn period_is_checked() {
        assert!(matches!(query(&flags(&[("dimension", "t"), ("period", "year")])), Err(CliError::Usage(_))));
    }

    #[test]
    fn switch_or_its_blocked_reason() {
        let resp = json!({
            "proposals": {
                "reset": {"switch": {"patch_bucket": {"a": 1}, "put_replenish_config": {"b": 2}}, "switch_blocked": null},
                "carry_over": {"switch": null, "switch_blocked": "the bucket's carry-over is CarryoverNone"},
                "custom": null
            }
        });
        assert_eq!(switch_of(&resp, "reset").unwrap(), (json!({"a": 1}), json!({"b": 2})));
        match switch_of(&resp, "carry_over") {
            Err(CliError::Usage(m)) => assert!(m.contains("CarryoverNone"), "{m}"),
            other => panic!("{other:?}"),
        }
        match switch_of(&resp, "custom") {
            Err(CliError::Usage(m)) => assert!(m.contains("no custom policy"), "{m}"),
            other => panic!("{other:?}"),
        }
        match switch_of(&json!({"proposals": null, "too_few_periods": true}), "reset") {
            Err(CliError::Usage(m)) => assert!(m.contains("too few"), "{m}"),
            other => panic!("{other:?}"),
        }
    }
}
