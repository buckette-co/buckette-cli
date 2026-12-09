//! A bucket's projected-depletion warning (the
//! CLI and MCP half; buckette-core's `GET <host>/help/depletion-warning` is
//! the reference):
//!
//! - `depletion-warning get`     GET    /buckets/:id/depletion-warning (the view)
//! - `depletion-warning set`     PUT    /buckets/:id/depletion-warning
//! - `depletion-warning remove`  DELETE /buckets/:id/depletion-warning
//!
//! The setting asks buckette-core's scheduler for one
//! `bucket.depletion_projected` webhook when the bucket, spent at its recent
//! rate, would run out more than a margin before its next scheduled refill.
//! `set` replaces the setting whole (a PUT, which also forgets which run was
//! warned about): every `set` names exactly one margin.
//!
//! Every flag is checked here before any request, with buckette-core's own
//! bounds, so a mistake is a usage error (exit 1) naming the flag. What needs
//! the bucket (archived, outside the key's scope) is buckette-core's to
//! refuse, and its refusal is printed as it gives it.
//!
//! Like `topup`, `execute` returns an `Answer` and prints nothing, so the MCP
//! tool reuses it.

use crate::api::Client;
use crate::args;
use crate::commands::reservations::{self, Answer};
use crate::error::CliError;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// buckette-core's bounds: a margin of at most
/// 366 days, a window of 60 s to 31 days.
const MAX_MARGIN_SECONDS: u64 = 366 * 86400;
const MIN_WINDOW_SECONDS: u64 = 60;
const MAX_WINDOW_SECONDS: u64 = 31 * 86400;

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    let answer = execute(client, args, bucket_id)?;
    println!("{}", reservations::render(&answer, args)?);
    Ok(())
}

pub fn execute(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<Answer, CliError> {
    let action = args::value(args, "action").unwrap_or("get");
    // Checked before the bucket so that a typo in the action is named as such.
    if !matches!(action, "get" | "show" | "set" | "remove" | "delete") {
        return Err(CliError::Usage(format!(
            "unknown depletion-warning action '{action}' (one of: get, set, remove; a bucket id goes after the action or in --bucket-id)"
        )));
    }
    let bucket = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage(format!(
            "depletion-warning {action} needs --bucket-id (the bucket to watch, or a bucket_id pinned in config)"
        ))
    })?;
    let path = format!("/buckets/{bucket}/depletion-warning");
    match action {
        "set" => {
            let body = config_body(args)?;
            let v = client.put(&path, &body).map_err(|e| explain(e, &bucket))?;
            Ok(Answer {
                text: format!(
                    "bucket {bucket}: depletion warning set (it replaces any previous one, and forgets which run was warned about)\n{}",
                    view_lines(&bucket, &v)
                ),
                json: v,
                refused: None,
            })
        }
        "remove" | "delete" => {
            client.delete_no_content(&path).map_err(|e| explain(e, &bucket))?;
            Ok(Answer {
                text: format!("bucket {bucket}: depletion warning removed (no more bucket.depletion_projected for it)"),
                json: json!({ "removed": bucket }),
                refused: None,
            })
        }
        _ => {
            let v = client.get(&path).map_err(|e| explain(e, &bucket))?;
            Ok(Answer { text: view_lines(&bucket, &v), json: v, refused: None })
        }
    }
}

// ─── the request ─────────────────────────────────────────────────────────────

/// The `DepletionWarningConfig` body of `set`, from the flags alone:
/// exactly one of `--margin-seconds` and `--margin-share`, and optionally
/// `--window-seconds`.
fn config_body(args: &HashMap<String, String>) -> Result<Value, CliError> {
    let mut body = Map::new();
    match (args::value(args, "margin-seconds"), args::value(args, "margin-share")) {
        (Some(_), Some(_)) => {
            return Err(CliError::Usage(
                "depletion-warning set: give --margin-seconds or --margin-share, not both".into(),
            ))
        }
        (None, None) => {
            return Err(CliError::Usage(
                "depletion-warning set needs --margin-seconds <n> (e.g. 300) or --margin-share <f> (a share of the period, e.g. 0.1)".into(),
            ))
        }
        (Some(raw), None) => {
            let s = whole(raw).filter(|s| *s <= MAX_MARGIN_SECONDS).ok_or_else(|| {
                CliError::Usage(format!(
                    "--margin-seconds must be a whole number of seconds from 0 to {MAX_MARGIN_SECONDS} (366 days) (got '{raw}')"
                ))
            })?;
            body.insert("margin_seconds".into(), json!(s));
        }
        (None, Some(raw)) => {
            let n = match serde_json::from_str::<Value>(raw.trim()) {
                Ok(Value::Number(n)) if n.as_f64().is_some_and(|f| (0.0..1.0).contains(&f)) => n,
                _ => {
                    return Err(CliError::Usage(format!(
                        "--margin-share must be a number at least 0 and below 1, a share of the period ending at the next refill (got '{raw}')"
                    )))
                }
            };
            body.insert("margin_share".into(), Value::Number(n));
        }
    }
    if let Some(raw) = args::value(args, "window-seconds") {
        let w = whole(raw).filter(|w| (MIN_WINDOW_SECONDS..=MAX_WINDOW_SECONDS).contains(w)).ok_or_else(|| {
            CliError::Usage(format!(
                "--window-seconds must be a whole number of seconds from {MIN_WINDOW_SECONDS} to {MAX_WINDOW_SECONDS} (31 days) (got '{raw}')"
            ))
        })?;
        body.insert("window_seconds".into(), json!(w));
    }
    Ok(Value::Object(body))
}

/// A whole number at or above 0, as written (`300`; an MCP client's `300.0`
/// is read too, since its numbers reach the flags as JSON text).
fn whole(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    raw.parse::<u64>().ok().or_else(|| {
        raw.parse::<f64>().ok().filter(|f| *f >= 0.0 && f.fract() == 0.0 && *f <= u64::MAX as f64).map(|f| f as u64)
    })
}

// ─── the answer ──────────────────────────────────────────────────────────────

/// A `DepletionWarningView` (`config`, `projection`, `warned_for`) as lines a
/// person reads: the setting, then the projection per dimension with the ones
/// that would warn flagged `short`.
fn view_lines(bucket: &str, v: &Value) -> String {
    let cfg = &v["config"];
    let margin = match (cfg["margin_seconds"].as_number(), cfg["margin_share"].as_number()) {
        (Some(s), _) => format!("{s} s before the next refill"),
        (None, Some(f)) => format!("{f} of the period ending at the next refill"),
        _ => "?".into(),
    };
    let window = match cfg["window_seconds"].as_number() {
        Some(w) => format!("{w} s"),
        None => "a tenth of the period, at least 300 s".into(),
    };
    let mut lines = vec![
        format!("bucket {bucket}: warns when spending runs it out more than {margin}"),
        format!("  window: {window} (the trailing consumption the rate is measured over)"),
    ];

    let p = &v["projection"];
    if p.is_null() {
        lines.push("  projection: none (the bucket has no replenishment schedule, or its next run is not ahead; the setting waits for one)".into());
    } else {
        lines.push(format!(
            "  projection: next refill at {} (in {} s), period {} s, window {} s, margin {} s",
            str_or(&p["next_refill_at"], "?"),
            p["seconds_until_refill"],
            p["period_seconds"],
            p["window_seconds"],
            p["margin_seconds"],
        ));
        match p["dimensions"].as_object() {
            Some(dims) if !dims.is_empty() => {
                for (dim, d) in dims {
                    let short = d["short"].as_bool() == Some(true);
                    let before = d["seconds_before_refill"].as_i64();
                    let when = match before {
                        Some(b) if b >= 0 => format!("{b} s before the refill"),
                        Some(b) => format!("{} s after the refill", -b),
                        None => format!("{} s before the refill", d["seconds_before_refill"]),
                    };
                    lines.push(format!(
                        "    {dim}{}: {} available, {} consumed in the window ({}/s), empty at {} ({when})",
                        if short { " [short]" } else { "" },
                        d["available"],
                        d["consumed_in_window"],
                        d["rate_per_second"],
                        str_or(&d["empty_at"], "?"),
                    ));
                }
                let n_short = dims.values().filter(|d| d["short"].as_bool() == Some(true)).count();
                let already = p["next_refill_at"].as_str().is_some() && v["warned_for"] == p["next_refill_at"];
                lines.push(match (n_short, already) {
                    (0, _) => "    nothing would warn now".into(),
                    (n, true) => format!("    {n} dimension(s) short: already warned for this run, not again before it"),
                    (n, false) => format!("    {n} dimension(s) short: the next tick warns, once for this run"),
                });
            }
            _ => lines.push("    no dimension spent in the window (nothing to project)".into()),
        }
    }
    lines.push(match v["warned_for"].as_str() {
        Some(at) => format!("  warned: for the run at {at} (bucket.depletion_projected fired to the webhooks)"),
        None => "  warned: not since the setting was made".into(),
    });
    lines.join("\n")
}

fn str_or(v: &Value, default: &str) -> String {
    v.as_str().unwrap_or(default).to_string()
}

/// buckette-core's 404 for a bucket with no setting, and a core from before
/// the routes existed, said in words that lead somewhere.
fn explain(e: CliError, bucket: &str) -> CliError {
    match e {
        CliError::Api(m) if m.starts_with("HTTP 404") && m.contains("no depletion warning") => CliError::Api(format!(
            "{m}\n  bucket {bucket} has no depletion warning (set one with: buckette-cli depletion-warning set --bucket-id {bucket} --margin-seconds <n>)"
        )),
        CliError::Api(m) if reservations::route_missing(&m) => CliError::Api(format!(
            "{m}\n  this buckette-core has no depletion-warning routes (a release from before the projected-depletion warning)"
        )),
        e => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::receipt::tests as r;

    const BUCKET: &str = "00000005-0000-0006-0000-000700000008";

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn next(seen: &r::Seen) -> (String, Value) {
        let (line, body) = seen.recv().unwrap();
        (line, if body.is_empty() { Value::Null } else { serde_json::from_str(&body).unwrap() })
    }

    fn view(config: Value, projection: Value, warned_for: Value) -> Value {
        json!({ "config": config, "projection": projection, "warned_for": warned_for })
    }

    #[test]
    fn set_sends_one_margin_and_the_window() {
        let path = format!("/buckets/{BUCKET}/depletion-warning");
        let cfg = json!({"margin_seconds": 300, "window_seconds": 600});
        let (core, seen) = r::fake_core(vec![("PUT", path.clone(), 200, view(cfg.clone(), Value::Null, Value::Null).to_string())], 1);
        let a = execute(
            &Client::new(core, "k".into()),
            &flags(&[("action", "set"), ("bucket-id", BUCKET), ("margin-seconds", "300"), ("window-seconds", "600")]),
            None,
        )
        .unwrap();
        let (line, body) = next(&seen);
        assert_eq!(line, format!("PUT {path}"));
        assert_eq!(body, cfg);
        assert!(a.text.starts_with(&format!("bucket {BUCKET}: depletion warning set")), "{}", a.text);
        assert!(a.text.contains("more than 300 s before the next refill"), "{}", a.text);
        assert!(a.text.contains("window: 600 s"), "{}", a.text);
        assert!(a.text.contains("projection: none"), "{}", a.text);
    }

    #[test]
    fn set_with_a_share_and_no_window() {
        let path = format!("/buckets/{BUCKET}/depletion-warning");
        let cfg = json!({"margin_share": 0.1});
        let (core, seen) = r::fake_core(vec![("PUT", path, 200, view(cfg.clone(), Value::Null, Value::Null).to_string())], 1);
        let a = execute(&Client::new(core, "k".into()), &flags(&[("action", "set"), ("margin-share", "0.1")]), Some(BUCKET.into()))
            .unwrap();
        assert_eq!(next(&seen).1, cfg);
        assert!(a.text.contains("0.1 of the period"), "{}", a.text);
        assert!(a.text.contains("a tenth of the period"), "{}", a.text);
    }

    /// Every one of these is refused before a request: the client points at
    /// a port nothing listens on, so a request would be an API error, not
    /// the usage error asserted.
    #[test]
    fn set_refuses_bad_flags_before_any_request() {
        let client = Client::new("http://127.0.0.1:9".into(), "k".into());
        let cases: Vec<(Vec<(&str, &str)>, &str)> = vec![
            (vec![], "needs --margin-seconds"),
            (vec![("margin-seconds", "300"), ("margin-share", "0.1")], "not both"),
            (vec![("margin-seconds", "-1")], "--margin-seconds"),
            (vec![("margin-seconds", "2.5")], "--margin-seconds"),
            (vec![("margin-seconds", "31622401")], "--margin-seconds"),
            (vec![("margin-seconds", "five")], "--margin-seconds"),
            (vec![("margin-share", "1")], "--margin-share"),
            (vec![("margin-share", "-0.1")], "--margin-share"),
            (vec![("margin-share", "half")], "--margin-share"),
            (vec![("margin-seconds", "0"), ("window-seconds", "59")], "--window-seconds"),
            (vec![("margin-seconds", "0"), ("window-seconds", "2678401")], "--window-seconds"),
            (vec![("margin-seconds", "0"), ("action", "sett")], "unknown depletion-warning action"),
            (vec![("margin-seconds", "0"), ("bucket-id", "")], "--bucket-id"),
        ];
        for (overrides, want) in cases {
            let mut f = flags(&[("action", "set"), ("bucket-id", BUCKET)]);
            for (k, v) in &overrides {
                f.insert(k.to_string(), v.to_string());
            }
            let e = execute(&client, &f, None).err().unwrap_or_else(|| panic!("{overrides:?} was accepted"));
            assert_eq!(e.exit_code(), 1, "{overrides:?}: {e}");
            assert!(e.to_string().contains(want), "{overrides:?}: {e}");
        }
        // The bounds themselves are accepted.
        for (k, v) in [("margin-seconds", "0"), ("margin-seconds", "31622400"), ("margin-seconds", "300.0"), ("margin-share", "0"), ("margin-share", "0.99")] {
            assert!(config_body(&flags(&[(k, v)])).is_ok(), "{k}={v}");
        }
        for w in ["60", "2678400"] {
            assert!(config_body(&flags(&[("margin-seconds", "1"), ("window-seconds", w)])).is_ok(), "{w}");
        }
    }

    #[test]
    fn get_prints_the_projection_per_dimension_with_short_flagged() {
        let path = format!("/buckets/{BUCKET}/depletion-warning");
        let v = view(
            json!({"margin_seconds": 300}),
            json!({
                "next_refill_at": "2026-11-23T06:00:00Z", "seconds_until_refill": 3600,
                "period_seconds": 3600, "window_seconds": 360, "margin_seconds": 300,
                "dimensions": {
                    "tokens": {"available": 100, "consumed_in_window": 12, "rate_per_second": 0.0333,
                               "empty_at": "2026-11-23T05:50:00Z", "seconds_before_refill": 600, "short": true},
                    "requests": {"available": 50, "consumed_in_window": 1, "rate_per_second": 0.0027,
                                 "empty_at": "2026-11-23T10:00:00Z", "seconds_before_refill": -14400, "short": false}
                }
            }),
            json!("2026-11-23T05:00:00Z"),
        );
        let (core, seen) = r::fake_core(vec![("GET", path.clone(), 200, v.to_string())], 1);
        let a = execute(&Client::new(core, "k".into()), &flags(&[("action", "show"), ("bucket-id", BUCKET)]), None).unwrap();
        assert_eq!(next(&seen).0, format!("GET {path}"));
        assert_eq!(a.json, v);
        for want in [
            "next refill at 2026-11-23T06:00:00Z (in 3600 s)",
            "tokens [short]: 100 available, 12 consumed in the window",
            "(600 s before the refill)",
            "requests: 50 available",
            "(14400 s after the refill)",
            "1 dimension(s) short",
            "warned: for the run at 2026-11-23T05:00:00Z",
        ] {
            assert!(a.text.contains(want), "missing {want:?} in:\n{}", a.text);
        }
        assert!(!a.text.contains("requests [short]"), "{}", a.text);
        assert_eq!(reservations::render(&a, &flags(&[("format", "json")])).unwrap(), v.to_string());
    }

    #[test]
    fn get_says_when_this_run_was_already_warned() {
        let at = "2026-11-23T06:00:00Z";
        let v = view(
            json!({"margin_share": 0.1}),
            json!({"next_refill_at": at, "seconds_until_refill": 10, "period_seconds": 3600, "window_seconds": 360,
                   "margin_seconds": 360, "dimensions": {"tokens": {"available": 1, "consumed_in_window": 9,
                   "rate_per_second": 0.025, "empty_at": "2026-11-23T05:59:00Z", "seconds_before_refill": 50, "short": true}}}),
            json!(at),
        );
        let text = view_lines(BUCKET, &v);
        assert!(text.contains("already warned for this run"), "{text}");
        assert!(!text.contains("the next tick warns"), "{text}");
    }

    #[test]
    fn get_on_a_bucket_without_a_setting_says_how_to_set_one() {
        let none = r#"{"errCode":"not_found","errMessage":"this bucket has no depletion warning (PUT /buckets/:id/depletion-warning sets one)"}"#;
        let (core, _seen) = r::fake_core(vec![("GET", format!("/buckets/{BUCKET}/depletion-warning"), 404, none.to_string())], 1);
        let e = execute(&Client::new(core, "k".into()), &flags(&[("bucket-id", BUCKET)]), None).err().unwrap();
        assert!(e.to_string().contains("depletion-warning set --bucket-id"), "{e}");
    }

    #[test]
    fn remove_deletes_the_setting() {
        let path = format!("/buckets/{BUCKET}/depletion-warning");
        let (core, seen) = r::fake_core(vec![("DELETE", path.clone(), 204, String::new())], 1);
        let a = execute(&Client::new(core, "k".into()), &flags(&[("action", "remove")]), Some(BUCKET.into())).unwrap();
        assert_eq!(next(&seen).0, format!("DELETE {path}"));
        assert!(a.text.contains("depletion warning removed"), "{}", a.text);
    }
}
