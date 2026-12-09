//! A bucket's automatic top-up (the CLI and MCP
//! half; buckette-core's `GET <host>/help/topups` is the reference):
//!
//! - `topup get`     GET    /buckets/:id/topup-config   (TopupConfigView)
//! - `topup set`     PUT    /buckets/:id/topup-config   (TopupConfig)
//! - `topup remove`  DELETE /buckets/:id/topup-config
//!
//! The policy lives on the bucket that receives: whenever one of its
//! trigger dimensions is at or below its level, buckette-core's scheduler
//! moves the dose to it from the source bucket. `set` replaces the policy
//! whole (a PUT, and buckette-core starts its bookkeeping again), so unlike
//! `auction set` it does not lay the flags over the current policy: every
//! `set` names the source, the trigger and the dose.
//!
//! Every flag is checked here before any request: a trigger, dose or cap
//! that does not parse is a usage error (exit 1) naming the flag. What
//! needs the buckets themselves (a dimension a bucket lacks, a percentage
//! on a dimension with no maximum, a cap period out of bounds, a cycle) is
//! buckette-core's to refuse, and its refusal is printed as it gives it.
//!
//! Like `auction`, `execute` returns an `Answer` and prints nothing, so the
//! MCP tool reuses it.

use crate::api::Client;
use crate::args;
use crate::commands::reservations::{self, Answer};
use crate::error::CliError;
use serde_json::{json, Map, Number, Value};
use std::collections::HashMap;

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    let answer = execute(client, args, bucket_id)?;
    println!("{}", reservations::render(&answer, args)?);
    Ok(())
}

pub fn execute(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<Answer, CliError> {
    let action = args::value(args, "action").unwrap_or("get");
    // Checked before the bucket so that a typo in the action is named as such.
    if !matches!(action, "get" | "show" | "set" | "remove" | "delete") {
        return Err(CliError::Usage(format!("unknown topup action '{action}' (one of: get, set, remove; a bucket id goes after the action or in --bucket-id)")));
    }
    let bucket = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage(format!(
            "topup {action} needs --bucket-id (the bucket that receives the top-ups, or a bucket_id pinned in config)"
        ))
    })?;
    match action {
        "set" => {
            let body = config_body(args, &bucket)?;
            let v = client
                .put(&format!("/buckets/{bucket}/topup-config"), &body)
                .map_err(|e| explain(e, &bucket))?;
            Ok(Answer {
                text: format!(
                    "bucket {bucket}: top-up policy set (it replaces any previous one, and its bookkeeping starts again)\n{}",
                    view_lines(&bucket, &v)
                ),
                json: v,
                refused: None,
            })
        }
        "remove" | "delete" => {
            client
                .delete_no_content(&format!("/buckets/{bucket}/topup-config"))
                .map_err(|e| explain(e, &bucket))?;
            Ok(Answer {
                text: format!("bucket {bucket}: top-up policy removed (no more automatic top-ups; nothing already moved comes back)"),
                json: json!({ "removed": bucket }),
                refused: None,
            })
        }
        _ => {
            let v = client.get(&format!("/buckets/{bucket}/topup-config")).map_err(|e| explain(e, &bucket))?;
            Ok(Answer { text: view_lines(&bucket, &v), json: v, refused: None })
        }
    }
}

// ─── the request ─────────────────────────────────────────────────────────────

/// The `TopupConfig` body of `set`, from the flags alone.
fn config_body(args: &HashMap<String, String>, bucket: &str) -> Result<Value, CliError> {
    let source = args::value(args, "source-bucket-id").ok_or_else(|| {
        CliError::Usage("topup set needs --source-bucket-id (the bucket the top-ups come from, usually the parent)".into())
    })?;
    if source.trim() == bucket {
        return Err(CliError::Usage(
            "topup set: --source-bucket-id is the bucket itself; a top-up comes from another bucket".into(),
        ));
    }
    let trigger = trigger(
        args::value(args, "trigger")
            .ok_or_else(|| CliError::Usage("topup set needs --trigger, e.g. tokens=100 or tokens=10% (of the maximum)".into()))?,
    )?;
    let dose = amounts(
        args::value(args, "dose").ok_or_else(|| CliError::Usage("topup set needs --dose, e.g. tokens=500".into()))?,
        "dose",
    )?;
    let cap = match (args::value(args, "cap"), args::value(args, "cap-period-secs")) {
        (None, None) => Value::Null,
        (Some(raw), Some(period)) => {
            let secs: u64 = period.trim().parse().ok().filter(|s| *s > 0).ok_or_else(|| {
                CliError::Usage(format!("--cap-period-secs must be a whole number of seconds above 0 (got '{period}')"))
            })?;
            json!({ "tcpAmounts": amounts(raw, "cap")?, "tcpPeriodSeconds": secs })
        }
        (Some(_), None) => {
            return Err(CliError::Usage(
                "topup set: --cap needs --cap-period-secs (the period the cap counts over, e.g. 86400 for a day)".into(),
            ))
        }
        (None, Some(_)) => {
            return Err(CliError::Usage("topup set: --cap-period-secs needs --cap (the most top-ups move per period)".into()))
        }
    };
    let class = match args::value(args, "class") {
        None | Some("none") => Value::Null,
        Some(c) => json!(c.trim()),
    };
    Ok(json!({
        "tuSource": source.trim(),
        "tuTrigger": trigger,
        "tuDose": dose,
        "tuCap": cap,
        "tuClass": class,
    }))
}

/// `--trigger`: `<dim>=<n>` (an amount, `AbsoluteThreshold`) or
/// `<dim>=<n>%` (a percentage of the dimension's maximum,
/// `PercentThreshold`), comma-separated; or a JSON object whose values are
/// a number (an amount), a string `"<n>%"`, or a `ThresholdLevel` as
/// buckette-core writes it (`{"tag": "PercentThreshold", "contents": 10}`),
/// which is what the MCP tool receives when an agent passes an object.
fn trigger(raw: &str) -> Result<Value, CliError> {
    let mut out = Map::new();
    if raw.trim_start().starts_with('{') {
        let v: Value = serde_json::from_str(raw).map_err(|e| CliError::Usage(format!("--trigger: bad JSON: {e}")))?;
        let obj = v.as_object().ok_or_else(|| CliError::Usage("--trigger must be a JSON object".into()))?;
        for (dim, level) in obj {
            let parsed = match level {
                Value::Number(n) => level_of(&n.to_string(), dim)?,
                Value::String(s) => level_of(s, dim)?,
                Value::Object(o) => match (o.get("tag").and_then(Value::as_str), o.get("contents")) {
                    (Some("AbsoluteThreshold"), Some(Value::Number(n))) => level_of(&n.to_string(), dim)?,
                    (Some("PercentThreshold"), Some(Value::Number(n))) => level_of(&format!("{n}%"), dim)?,
                    _ => return Err(bad_level(dim, &level.to_string())),
                },
                other => return Err(bad_level(dim, &other.to_string())),
            };
            out.insert(dim.clone(), parsed);
        }
    } else {
        for pair in raw.split(',').filter(|p| !p.trim().is_empty()) {
            let (dim, level) = pair.split_once('=').ok_or_else(|| {
                CliError::Usage(format!("--trigger must be <dim>=<n> or <dim>=<n>%, comma-separated ('{pair}' is neither)"))
            })?;
            let dim = dim.trim();
            if dim.is_empty() {
                return Err(CliError::Usage(format!("--trigger: '{pair}' names no dimension")));
            }
            out.insert(dim.to_string(), level_of(level, dim)?);
        }
    }
    if out.is_empty() {
        return Err(CliError::Usage("--trigger names no dimension".into()));
    }
    Ok(Value::Object(out))
}

/// One trigger level: `<n>` an amount at or above 0, `<n>%` a percentage
/// above 0 and at most 100 (buckette-core's bounds, checked here too so the
/// mistake is named before any request).
fn level_of(raw: &str, dim: &str) -> Result<Value, CliError> {
    let raw = raw.trim();
    if let Some(pct) = raw.strip_suffix('%') {
        let n = number(pct).ok_or_else(|| bad_level(dim, raw))?;
        let f = n.as_f64().unwrap_or(f64::NAN);
        if !(f > 0.0 && f <= 100.0) {
            return Err(CliError::Usage(format!(
                "--trigger {dim}={raw}: a percentage must be above 0 and at most 100"
            )));
        }
        Ok(json!({ "tag": "PercentThreshold", "contents": n }))
    } else {
        let n = number(raw).ok_or_else(|| bad_level(dim, raw))?;
        if n.as_f64().is_some_and(|f| f < 0.0) {
            return Err(CliError::Usage(format!("--trigger {dim}={raw}: an amount must not be negative")));
        }
        Ok(json!({ "tag": "AbsoluteThreshold", "contents": n }))
    }
}

fn bad_level(dim: &str, raw: &str) -> CliError {
    CliError::Usage(format!(
        "--trigger {dim}: '{raw}' is neither an amount (<n>) nor a percentage of the maximum (<n>%)"
    ))
}

/// `--dose` and `--cap`: `<dim>=<n>,...` or a JSON object of numbers, every
/// amount above 0.
fn amounts(raw: &str, flag: &str) -> Result<Value, CliError> {
    let mut out = Map::new();
    if raw.trim_start().starts_with('{') {
        let v: Value = serde_json::from_str(raw).map_err(|e| CliError::Usage(format!("--{flag}: bad JSON: {e}")))?;
        let obj = v.as_object().ok_or_else(|| CliError::Usage(format!("--{flag} must be a JSON object of numbers")))?;
        for (dim, n) in obj {
            let n = n.as_number().cloned().ok_or_else(|| {
                CliError::Usage(format!("--{flag}: {dim} must be a number (got {n})"))
            })?;
            out.insert(dim.clone(), positive(n, flag, dim)?);
        }
    } else {
        for pair in raw.split(',').filter(|p| !p.trim().is_empty()) {
            let (dim, n) = pair.split_once('=').ok_or_else(|| {
                CliError::Usage(format!("--{flag} must be <dim>=<n>,... or a JSON object ('{pair}' is neither)"))
            })?;
            let dim = dim.trim();
            if dim.is_empty() {
                return Err(CliError::Usage(format!("--{flag}: '{pair}' names no dimension")));
            }
            let parsed = number(n).ok_or_else(|| {
                CliError::Usage(format!("--{flag} {dim}: '{}' is not a number", n.trim()))
            })?;
            out.insert(dim.to_string(), positive(parsed, flag, dim)?);
        }
    }
    if out.is_empty() {
        return Err(CliError::Usage(format!("--{flag} names no dimension")));
    }
    Ok(Value::Object(out))
}

fn positive(n: Number, flag: &str, dim: &str) -> Result<Value, CliError> {
    if n.as_f64().is_some_and(|f| f > 0.0) {
        Ok(Value::Number(n))
    } else {
        Err(CliError::Usage(format!("--{flag} {dim}: the amount must be above 0 (got {n})")))
    }
}

/// A JSON number as written (so `2.5` stays `2.5`, `100` stays `100`).
fn number(raw: &str) -> Option<Number> {
    match serde_json::from_str::<Value>(raw.trim()) {
        Ok(Value::Number(n)) => Some(n),
        _ => None,
    }
}

// ─── the answer ──────────────────────────────────────────────────────────────

/// A `TopupConfigView` (`tcvConfig`, `tcvState`) as lines a person reads.
fn view_lines(bucket: &str, v: &Value) -> String {
    let cfg = &v["tcvConfig"];
    let st = &v["tcvState"];
    let mut lines = vec![format!("bucket {bucket}: tops up from bucket {}", str_or(&cfg["tuSource"], "?"))];

    let triggers: Vec<String> = cfg["tuTrigger"]
        .as_object()
        .map(|o| {
            o.iter()
                .map(|(dim, level)| match (level["tag"].as_str(), &level["contents"]) {
                    (Some("PercentThreshold"), n) => format!("{dim} at or below {n}% of its maximum"),
                    (Some("AbsoluteThreshold"), n) => format!("{dim} at or below {n}"),
                    _ => format!("{dim} at {level}"),
                })
                .collect()
        })
        .unwrap_or_default();
    lines.push(format!("  when:   {} (available balance; any one is enough)", triggers.join(", ")));
    lines.push(format!("  dose:   {}", amounts_text(&cfg["tuDose"])));

    match cfg["tuCap"].as_object() {
        Some(cap) => {
            let period = cap.get("tcpPeriodSeconds").cloned().unwrap_or(Value::Null);
            let amounts = cap.get("tcpAmounts").cloned().unwrap_or(Value::Null);
            lines.push(format!("  cap:    {} per {period} s", amounts_text(&amounts)));
            match st["tusPeriodStartedAt"].as_str() {
                Some(since) => lines.push(format!(
                    "          this period (since {since}): {} moved",
                    amounts_or_nothing(&st["tusMovedInPeriod"])
                )),
                None => lines.push("          no period open yet (one opens with the next top-up)".into()),
            }
        }
        None => lines.push("  cap:    none (the source's balance and floors are the only limit)".into()),
    }
    lines.push(format!("  class:  {}", str_or(&cfg["tuClass"], "none")));

    let count = st["tusTopups"].as_u64().unwrap_or(0);
    lines.push(match st["tusLastTopupAt"].as_str() {
        Some(at) => format!("  state:  {count} top-up(s) since the policy was set, the last at {at}"),
        None => "  state:  no top-up since the policy was set".into(),
    });
    if let Some(since) = st["tusShortSince"].as_str() {
        lines.push(format!(
            "          the source has been unable to pay a due top-up since {since} (bucket.transfer_shortfall, booked once)"
        ));
    }
    lines.join("\n")
}

fn str_or(v: &Value, default: &str) -> String {
    v.as_str().unwrap_or(default).to_string()
}

fn amounts_text(v: &Value) -> String {
    v.as_object()
        .map(|o| o.iter().map(|(d, n)| format!("{d} {n}")).collect::<Vec<_>>().join(", "))
        .unwrap_or_else(|| "?".into())
}

fn amounts_or_nothing(v: &Value) -> String {
    match v.as_object() {
        Some(o) if !o.is_empty() => amounts_text(v),
        _ => "nothing".into(),
    }
}

/// buckette-core's 404 for a bucket with no policy, and a core from before
/// the routes existed, said in words that lead somewhere.
fn explain(e: CliError, bucket: &str) -> CliError {
    match e {
        CliError::Api(m) if m.starts_with("HTTP 404") && m.contains("no top-up policy") => CliError::Api(format!(
            "{m}\n  bucket {bucket} has no top-up policy (set one with: buckette-cli topup set --bucket-id {bucket} --source-bucket-id <id> --trigger <dim>=<n> --dose <dim>=<n>)"
        )),
        CliError::Api(m) if reservations::route_missing(&m) => CliError::Api(format!(
            "{m}\n  this buckette-core has no top-up routes (a release from before automatic top-ups, 2026-11-12)"
        )),
        e => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::receipt::tests as r;

    const BUCKET: &str = "00000005-0000-0006-0000-000700000008";
    const SOURCE: &str = "00000001-0000-0002-0000-000300000004";

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn next(seen: &r::Seen) -> (String, Value) {
        let (line, body) = seen.recv().unwrap();
        (line, if body.is_empty() { Value::Null } else { serde_json::from_str(&body).unwrap() })
    }

    fn view(cap: Value, state: Value) -> Value {
        json!({
            "tcvConfig": {
                "tuSource": SOURCE,
                "tuTrigger": {"tokens": {"tag": "AbsoluteThreshold", "contents": 100},
                              "requests": {"tag": "PercentThreshold", "contents": 10}},
                "tuDose": {"tokens": 500, "requests": 5},
                "tuCap": cap,
                "tuClass": null
            },
            "tcvState": state
        })
    }

    fn empty_state() -> Value {
        json!({"tusPeriodStartedAt": null, "tusMovedInPeriod": {}, "tusShortSince": null, "tusLastTopupAt": null, "tusTopups": 0})
    }

    #[test]
    fn trigger_reads_amounts_and_percentages() {
        assert_eq!(
            trigger("tokens=100, requests=10%").unwrap(),
            json!({"tokens": {"tag": "AbsoluteThreshold", "contents": 100},
                   "requests": {"tag": "PercentThreshold", "contents": 10}})
        );
        assert_eq!(
            trigger("{\"tokens\": 2.5, \"requests\": \"50%\", \"gpu\": {\"tag\": \"PercentThreshold\", \"contents\": 5}}").unwrap(),
            json!({"tokens": {"tag": "AbsoluteThreshold", "contents": 2.5},
                   "requests": {"tag": "PercentThreshold", "contents": 50},
                   "gpu": {"tag": "PercentThreshold", "contents": 5}})
        );
        assert_eq!(trigger("tokens=0").unwrap()["tokens"]["contents"], json!(0));
        for bad in ["", "tokens", "tokens=x", "tokens=-1", "tokens=0%", "tokens=101%", "tokens=ten%", "=5", "{}", "{\"t\": true}", "[1]"] {
            let e = trigger(bad).err().unwrap_or_else(|| panic!("{bad} was accepted"));
            assert_eq!(e.exit_code(), 1, "{bad}");
            assert!(e.to_string().contains("--trigger"), "{bad}: {e}");
        }
    }

    #[test]
    fn dose_and_cap_are_positive_amounts() {
        assert_eq!(amounts("tokens=500,requests=2.5", "dose").unwrap(), json!({"tokens": 500, "requests": 2.5}));
        assert_eq!(amounts("{\"tokens\": 1}", "cap").unwrap(), json!({"tokens": 1}));
        for bad in ["", "tokens", "tokens=0", "tokens=-3", "tokens=x", "{\"tokens\": \"1\"}", "{}"] {
            let e = amounts(bad, "dose").err().unwrap_or_else(|| panic!("{bad} was accepted"));
            assert!(e.to_string().contains("--dose"), "{bad}: {e}");
        }
    }

    #[test]
    fn set_sends_the_whole_policy() {
        let path = format!("/buckets/{BUCKET}/topup-config");
        let cap = json!({"tcpAmounts": {"tokens": 5000}, "tcpPeriodSeconds": 86400});
        let (core, seen) = r::fake_core(vec![("PUT", path.clone(), 200, view(cap.clone(), empty_state()).to_string())], 1);
        let a = execute(
            &Client::new(core, "k".into()),
            &flags(&[
                ("action", "set"), ("bucket-id", BUCKET), ("source-bucket-id", SOURCE), ("trigger", "tokens=100,requests=10%"),
                ("dose", "tokens=500,requests=5"), ("cap", "tokens=5000"), ("cap-period-secs", "86400"), ("class", "batch"),
            ]),
            None,
        )
        .unwrap();
        let (line, body) = next(&seen);
        assert_eq!(line, format!("PUT {path}"));
        assert_eq!(
            body,
            json!({"tuSource": SOURCE,
                   "tuTrigger": {"tokens": {"tag": "AbsoluteThreshold", "contents": 100},
                                 "requests": {"tag": "PercentThreshold", "contents": 10}},
                   "tuDose": {"tokens": 500, "requests": 5}, "tuCap": cap, "tuClass": "batch"})
        );
        assert!(a.text.starts_with(&format!("bucket {BUCKET}: top-up policy set")), "{}", a.text);
        assert!(a.text.contains("tokens at or below 100"), "{}", a.text);
        assert!(a.text.contains("requests at or below 10% of its maximum"), "{}", a.text);
        assert!(a.text.contains("cap:    tokens 5000 per 86400 s"), "{}", a.text);
    }

    #[test]
    fn set_without_cap_or_class_sends_nulls() {
        let path = format!("/buckets/{BUCKET}/topup-config");
        let (core, seen) = r::fake_core(vec![("PUT", path, 200, view(Value::Null, empty_state()).to_string())], 1);
        execute(
            &Client::new(core, "k".into()),
            &flags(&[("action", "set"), ("bucket-id", BUCKET), ("source-bucket-id", SOURCE), ("trigger", "tokens=1"), ("dose", "tokens=2")]),
            None,
        )
        .unwrap();
        let (_, body) = next(&seen);
        assert_eq!(body["tuCap"], Value::Null);
        assert_eq!(body["tuClass"], Value::Null);
    }

    /// Every one of these is refused before a request: the client points at
    /// a port nothing listens on, so a request would be an API error, not
    /// the usage error asserted.
    #[test]
    fn set_refuses_bad_flags_before_any_request() {
        let client = Client::new("http://127.0.0.1:9".into(), "k".into());
        let base = [("action", "set"), ("bucket-id", BUCKET), ("source-bucket-id", SOURCE), ("trigger", "tokens=1"), ("dose", "tokens=2")];
        let cases: Vec<(Vec<(&str, &str)>, &str)> = vec![
            (vec![("source-bucket-id", "")], "--source-bucket-id"),
            (vec![("source-bucket-id", BUCKET)], "the bucket itself"),
            (vec![("trigger", "")], "--trigger"),
            (vec![("trigger", "tokens=lots")], "--trigger"),
            (vec![("dose", "")], "--dose"),
            (vec![("dose", "tokens=0")], "--dose"),
            (vec![("cap", "tokens=10")], "--cap-period-secs"),
            (vec![("cap-period-secs", "60")], "needs --cap"),
            (vec![("cap", "tokens=10"), ("cap-period-secs", "a day")], "--cap-period-secs"),
            (vec![("action", "sett")], "unknown topup action"),
            (vec![("bucket-id", "")], "--bucket-id"),
        ];
        for (overrides, want) in cases {
            let mut f = flags(&base);
            for (k, v) in &overrides {
                f.insert(k.to_string(), v.to_string());
            }
            let e = execute(&client, &f, None).err().unwrap_or_else(|| panic!("{overrides:?} was accepted"));
            assert_eq!(e.exit_code(), 1, "{overrides:?}: {e}");
            assert!(e.to_string().contains(want), "{overrides:?}: {e}");
        }
    }

    #[test]
    fn get_prints_the_policy_and_its_state() {
        let path = format!("/buckets/{BUCKET}/topup-config");
        let state = json!({"tusPeriodStartedAt": "2026-11-12T10:00:00Z", "tusMovedInPeriod": {"tokens": 1500},
                           "tusShortSince": "2026-11-12T11:00:00Z", "tusLastTopupAt": "2026-11-12T10:30:00Z", "tusTopups": 3});
        let v = view(json!({"tcpAmounts": {"tokens": 5000}, "tcpPeriodSeconds": 86400}), state);
        let (core, seen) = r::fake_core(vec![("GET", path.clone(), 200, v.to_string())], 1);
        let a = execute(&Client::new(core, "k".into()), &flags(&[("bucket-id", BUCKET)]), None).unwrap();
        assert_eq!(next(&seen).0, format!("GET {path}"));
        assert_eq!(a.json, v);
        for want in [
            format!("tops up from bucket {SOURCE}"),
            "dose:   requests 5, tokens 500".into(),
            "this period (since 2026-11-12T10:00:00Z): tokens 1500 moved".into(),
            "class:  none".into(),
            "3 top-up(s) since the policy was set, the last at 2026-11-12T10:30:00Z".into(),
            "unable to pay a due top-up since 2026-11-12T11:00:00Z".into(),
        ] {
            assert!(a.text.contains(&want), "missing {want:?} in:\n{}", a.text);
        }
        assert_eq!(reservations::render(&a, &flags(&[("format", "json")])).unwrap(), v.to_string());
    }

    #[test]
    fn get_on_a_bucket_without_a_policy_says_how_to_set_one() {
        let none = r#"{"errCode":"not_found","errMessage":"this bucket has no top-up policy (PUT /buckets/:id/topup-config sets one)"}"#;
        let (core, _seen) = r::fake_core(vec![("GET", format!("/buckets/{BUCKET}/topup-config"), 404, none.to_string())], 1);
        let e = execute(&Client::new(core, "k".into()), &flags(&[("action", "get"), ("bucket-id", BUCKET)]), None).err().unwrap();
        assert!(e.to_string().contains("topup set --bucket-id"), "{e}");
    }

    #[test]
    fn remove_deletes_the_policy() {
        let path = format!("/buckets/{BUCKET}/topup-config");
        let (core, seen) = r::fake_core(vec![("DELETE", path.clone(), 204, String::new())], 1);
        let a = execute(&Client::new(core, "k".into()), &flags(&[("action", "remove")]), Some(BUCKET.into())).unwrap();
        assert_eq!(next(&seen).0, format!("DELETE {path}"));
        assert!(a.text.contains("top-up policy removed"), "{}", a.text);
    }
}
