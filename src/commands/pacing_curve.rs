//! A bucket's pacing curve (the CLI and MCP half;
//! buckette-core's
//! `GET <host>/help/pacing-curves` is the reference):
//!
//! - `pacing-curve get`     GET    /buckets/:id/pacing-curve
//! - `pacing-curve set`     PUT    /buckets/:id/pacing-curve
//! - `pacing-curve remove`  DELETE /buckets/:id/pacing-curve
//!
//! The curve is the shape of the bucket's replenishment period: how much of
//! the period's allowance should be spent by each instant of it. Linear (an
//! even pace) unless one is set. It lives in the replenish config, so `set`
//! needs a schedule first; `replenish-schedule set` leaves it as it is.
//!
//! Every flag is checked here before any request, with buckette-core's own
//! ranges, so a mistake is a usage error (exit 1)
//! naming the flag; a parameter given for a shape that does not take it is
//! one too. What needs the bucket (no replenish config, archived, outside
//! the key's scope) is buckette-core's to refuse, and its refusal is printed
//! as it gives it.
//!
//! Like `depletion-warning`, `execute` returns an `Answer` and prints
//! nothing, so the MCP tool reuses it.

use crate::api::Client;
use crate::args;
use crate::commands::reservations::{self, Answer};
use crate::error::CliError;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// buckette-core's ranges: inclusive for
/// the sigmoid's two, and an exponent above 1 and at most 8.
const MIDPOINT_RANGE: (f64, f64) = (0.05, 0.95);
const STEEPNESS_RANGE: (f64, f64) = (1.0, 40.0);
const MAX_EXPONENT: f64 = 8.0;

/// The shapes as written on the command line, with their wire name and the
/// parameters each takes.
const SHAPES: [(&str, &str, &[&str]); 4] = [
    ("linear", "linear", &[]),
    ("sigmoid", "sigmoid", &["midpoint", "steepness"]),
    ("front-loaded", "front_loaded", &["exponent"]),
    ("back-loaded", "back_loaded", &["exponent"]),
];

const PARAMETERS: [&str; 3] = ["midpoint", "steepness", "exponent"];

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
            "unknown pacing-curve action '{action}' (one of: get, set, remove; a bucket id goes after the action or in --bucket-id)"
        )));
    }
    // The body is checked before the bucket too: a usage error is about the
    // flags, whatever bucket they were meant for.
    let body = if action == "set" { Some(curve_body(args)?) } else { None };
    let bucket = args::value(args, "bucket-id").filter(|b| !b.is_empty()).map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage(format!(
            "pacing-curve {action} needs --bucket-id (the bucket whose period it shapes, or a bucket_id pinned in config)"
        ))
    })?;
    let path = format!("/buckets/{bucket}/pacing-curve");
    match (action, body) {
        ("set", Some(body)) => {
            let v = client.put(&path, &body).map_err(|e| explain(e, &bucket))?;
            let head = if v["set"].as_bool() == Some(false) {
                "pacing curve set back to linear (an even pace)"
            } else {
                "pacing curve set"
            };
            Ok(Answer { text: format!("bucket {bucket}: {head}\n{}", view_line(&v)), json: v, refused: None })
        }
        ("remove" | "delete", _) => {
            client.delete_no_content(&path).map_err(|e| explain(e, &bucket))?;
            Ok(Answer {
                text: format!("bucket {bucket}: pacing curve removed (back to linear, an even pace)"),
                json: json!({ "removed": bucket }),
                refused: None,
            })
        }
        _ => {
            let v = client.get(&path).map_err(|e| explain(e, &bucket))?;
            Ok(Answer { text: format!("bucket {bucket}\n{}", view_line(&v)), json: v, refused: None })
        }
    }
}

// ─── the request ─────────────────────────────────────────────────────────────

/// The curve object of `set`, from the flags alone: `--shape`,
/// and the parameters that shape takes, each in its range. An omitted
/// parameter is left out (buckette-core fills its default in).
fn curve_body(args: &HashMap<String, String>) -> Result<Value, CliError> {
    let raw = args::value(args, "shape").ok_or_else(|| {
        CliError::Usage(
            "pacing-curve set needs --shape (one of: linear, sigmoid, front-loaded, back-loaded)".into(),
        )
    })?;
    // `front_loaded` (the wire spelling) is read too.
    let wanted = raw.trim().to_ascii_lowercase().replace('_', "-");
    let (name, wire, takes) = SHAPES.iter().find(|(n, _, _)| *n == wanted).copied().ok_or_else(|| {
        CliError::Usage(format!(
            "--shape must be one of: linear, sigmoid, front-loaded, back-loaded (got '{raw}')"
        ))
    })?;
    let mut body = Map::new();
    body.insert("shape".into(), json!(wire));
    for p in PARAMETERS {
        let Some(raw) = args::value(args, p) else { continue };
        if !takes.contains(&p) {
            return Err(CliError::Usage(match takes {
                [] => format!("--{p} does not apply to --shape {name} (it takes no parameter)"),
                _ => format!(
                    "--{p} does not apply to --shape {name} (it takes {})",
                    takes.iter().map(|t| format!("--{t}")).collect::<Vec<_>>().join(" and ")
                ),
            }));
        }
        let n = number(raw).filter(|x| in_range(p, x)).ok_or_else(|| {
            CliError::Usage(format!("--{p} must be {} (got '{raw}')", range_words(p)))
        })?;
        body.insert(p.into(), n);
    }
    Ok(Value::Object(body))
}

/// A finite number as written (`0.5`, `10`; an MCP client's numbers reach
/// the flags as JSON text, so `10.0` too), kept as the JSON number it was.
fn number(raw: &str) -> Option<Value> {
    match serde_json::from_str::<Value>(raw.trim()) {
        Ok(Value::Number(n)) if n.as_f64().is_some_and(f64::is_finite) => Some(Value::Number(n)),
        _ => None,
    }
}

fn in_range(p: &str, x: &Value) -> bool {
    let Some(x) = x.as_f64() else { return false };
    match p {
        "midpoint" => x >= MIDPOINT_RANGE.0 && x <= MIDPOINT_RANGE.1,
        "steepness" => x >= STEEPNESS_RANGE.0 && x <= STEEPNESS_RANGE.1,
        _ => x > 1.0 && x <= MAX_EXPONENT,
    }
}

fn range_words(p: &str) -> String {
    match p {
        "midpoint" => format!(
            "a number from {} to {}, the share of the period at which spending is fastest",
            MIDPOINT_RANGE.0, MIDPOINT_RANGE.1
        ),
        "steepness" => format!(
            "a number from {} to {}, how concentrated the spending is around the midpoint",
            STEEPNESS_RANGE.0, STEEPNESS_RANGE.1
        ),
        _ => format!("a number above 1 and at most {MAX_EXPONENT}"),
    }
}

// ─── the answer ──────────────────────────────────────────────────────────────

/// A `PacingCurveView` (`curve`, `set`) as a line a person reads.
fn view_line(v: &Value) -> String {
    match v["set"].as_bool() {
        Some(true) => format!("  pacing curve: {}", describe(&v["curve"])),
        _ => "  pacing curve: linear (none set: an even pace over the period)".into(),
    }
}

/// `sigmoid (midpoint 0.5, steepness 10)`, `front_loaded (exponent 2)`,
/// `linear`: a normalised curve object in the words `status` prints too.
pub fn describe(curve: &Value) -> String {
    let shape = curve["shape"].as_str().unwrap_or("?");
    let params: Vec<String> = PARAMETERS
        .iter()
        .filter_map(|p| curve.get(*p).and_then(Value::as_f64).map(|x| format!("{p} {}", short(x))))
        .collect();
    if params.is_empty() {
        shape.to_string()
    } else {
        format!("{shape} ({})", params.join(", "))
    }
}

/// `10` rather than `10.0`, as the flags were written.
fn short(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e15 {
        format!("{}", x as i64)
    } else {
        format!("{x}")
    }
}

/// The line `status` adds when the bucket's replenish config carries a
/// curve (`rcPacingCurve`; absent or null means linear, and nothing is
/// printed).
pub fn status_line(replenish_config: Option<&Value>) -> Option<String> {
    let curve = replenish_config?.get("rcPacingCurve")?;
    if curve.is_null() || curve["shape"] == "linear" {
        return None;
    }
    Some(format!("\n  pacing curve: {}", describe(curve)))
}

/// A bucket with no replenish config, and a core from before the routes
/// existed, said in words that lead somewhere.
fn explain(e: CliError, bucket: &str) -> CliError {
    match e {
        CliError::Api(m) if m.starts_with("HTTP 409") && m.contains("no_replenish_config") => CliError::Api(format!(
            "{m}\n  bucket {bucket} has no replenishment schedule, so no period for a curve to shape (set one with: buckette-cli replenish-schedule set --bucket-id {bucket} ...)"
        )),
        CliError::Api(m) if reservations::route_missing(&m) => CliError::Api(format!(
            "{m}\n  this buckette-core has no pacing-curve routes (a release from before pacing curves)"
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

    #[test]
    fn the_body_per_shape() {
        let cases: Vec<(Vec<(&str, &str)>, Value)> = vec![
            (vec![("shape", "linear")], json!({"shape": "linear"})),
            (vec![("shape", "sigmoid")], json!({"shape": "sigmoid"})),
            (
                vec![("shape", "sigmoid"), ("midpoint", "0.3"), ("steepness", "12")],
                json!({"shape": "sigmoid", "midpoint": 0.3, "steepness": 12}),
            ),
            (vec![("shape", "front-loaded"), ("exponent", "3")], json!({"shape": "front_loaded", "exponent": 3})),
            (vec![("shape", "back-loaded")], json!({"shape": "back_loaded"})),
            (vec![("shape", "back_loaded"), ("exponent", "2.5")], json!({"shape": "back_loaded", "exponent": 2.5})),
            (vec![("shape", "Sigmoid"), ("steepness", "40.0")], json!({"shape": "sigmoid", "steepness": 40.0})),
        ];
        for (f, want) in cases {
            assert_eq!(curve_body(&flags(&f)).unwrap(), want, "{f:?}");
        }
        // The ends of every range are accepted.
        for (p, v) in [("midpoint", "0.05"), ("midpoint", "0.95"), ("steepness", "1"), ("steepness", "40")] {
            assert!(curve_body(&flags(&[("shape", "sigmoid"), (p, v)])).is_ok(), "{p}={v}");
        }
        for v in ["1.0001", "8"] {
            assert!(curve_body(&flags(&[("shape", "front-loaded"), ("exponent", v)])).is_ok(), "{v}");
        }
    }

    #[test]
    fn set_sends_the_curve_and_prints_it() {
        let path = format!("/buckets/{BUCKET}/pacing-curve");
        let view = json!({"curve": {"shape": "sigmoid", "midpoint": 0.5, "steepness": 10.0}, "set": true});
        let (core, seen) = r::fake_core(vec![("PUT", path.clone(), 200, view.to_string())], 1);
        let a = execute(
            &Client::new(core, "k".into()),
            &flags(&[("action", "set"), ("bucket-id", BUCKET), ("shape", "sigmoid"), ("steepness", "10")]),
            None,
        )
        .unwrap();
        let (line, body) = next(&seen);
        assert_eq!(line, format!("PUT {path}"));
        assert_eq!(body, json!({"shape": "sigmoid", "steepness": 10}));
        assert_eq!(a.text, format!("bucket {BUCKET}: pacing curve set\n  pacing curve: sigmoid (midpoint 0.5, steepness 10)"));
        assert_eq!(a.json, view);
        assert_eq!(reservations::render(&a, &flags(&[("format", "json")])).unwrap(), view.to_string());
    }

    #[test]
    fn set_linear_says_it_went_back_to_linear() {
        let path = format!("/buckets/{BUCKET}/pacing-curve");
        let view = json!({"curve": {"shape": "linear"}, "set": false});
        let (core, seen) = r::fake_core(vec![("PUT", path, 200, view.to_string())], 1);
        let a = execute(&Client::new(core, "k".into()), &flags(&[("action", "set"), ("shape", "linear")]), Some(BUCKET.into()))
            .unwrap();
        assert_eq!(next(&seen).1, json!({"shape": "linear"}));
        assert!(a.text.contains("set back to linear"), "{}", a.text);
    }

    /// Every one of these is refused before a request: the client points at
    /// a port nothing listens on, so a request would be an API error, not
    /// the usage error asserted.
    #[test]
    fn set_refuses_bad_flags_before_any_request() {
        let client = Client::new("http://127.0.0.1:9".into(), "k".into());
        let cases: Vec<(Vec<(&str, &str)>, &str)> = vec![
            (vec![("shape", "")], "needs --shape"),
            (vec![("shape", "s-curve")], "--shape must be one of"),
            (vec![("shape", "sigmoid"), ("midpoint", "0.04")], "--midpoint must be a number from 0.05 to 0.95"),
            (vec![("shape", "sigmoid"), ("midpoint", "0.96")], "--midpoint"),
            (vec![("shape", "sigmoid"), ("midpoint", "half")], "--midpoint"),
            (vec![("shape", "sigmoid"), ("steepness", "0.5")], "--steepness must be a number from 1 to 40"),
            (vec![("shape", "sigmoid"), ("steepness", "41")], "--steepness"),
            (vec![("shape", "sigmoid"), ("steepness", "NaN")], "--steepness"),
            (vec![("shape", "front-loaded"), ("exponent", "1")], "--exponent must be a number above 1 and at most 8"),
            (vec![("shape", "back-loaded"), ("exponent", "8.5")], "--exponent"),
            (vec![("shape", "back-loaded"), ("exponent", "-2")], "--exponent"),
            (vec![("shape", "sigmoid"), ("exponent", "2")], "--exponent does not apply to --shape sigmoid (it takes --midpoint and --steepness)"),
            (vec![("shape", "front-loaded"), ("midpoint", "0.5")], "--midpoint does not apply to --shape front-loaded (it takes --exponent)"),
            (vec![("shape", "linear"), ("steepness", "10")], "--steepness does not apply to --shape linear (it takes no parameter)"),
            (vec![("shape", "sigmoid"), ("action", "sett")], "unknown pacing-curve action"),
            (vec![("shape", "sigmoid"), ("bucket-id", "")], "--bucket-id"),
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
        let e = execute(&client, &flags(&[("action", "set"), ("bucket-id", BUCKET)]), None).err().unwrap();
        assert!(e.to_string().contains("needs --shape"), "{e}");
    }

    #[test]
    fn get_prints_the_curve_or_linear() {
        let path = format!("/buckets/{BUCKET}/pacing-curve");
        let set = json!({"curve": {"shape": "front_loaded", "exponent": 2.0}, "set": true});
        let none = json!({"curve": {"shape": "linear"}, "set": false});
        let (core, seen) = r::fake_core(vec![("GET", path.clone(), 200, set.to_string())], 1);
        let a = execute(&Client::new(core, "k".into()), &flags(&[("action", "show"), ("bucket-id", BUCKET)]), None).unwrap();
        assert_eq!(next(&seen).0, format!("GET {path}"));
        assert_eq!(a.text, format!("bucket {BUCKET}\n  pacing curve: front_loaded (exponent 2)"));
        let (core, _seen) = r::fake_core(vec![("GET", path, 200, none.to_string())], 1);
        let b = execute(&Client::new(core, "k".into()), &flags(&[]), Some(BUCKET.into())).unwrap();
        assert!(b.text.contains("linear (none set"), "{}", b.text);
    }

    #[test]
    fn set_without_a_schedule_says_how_to_set_one() {
        let refusal = r#"{"errCode":"no_replenish_config","errMessage":"this bucket has no replenish config"}"#;
        let (core, _seen) = r::fake_core(vec![("PUT", format!("/buckets/{BUCKET}/pacing-curve"), 409, refusal.to_string())], 1);
        let e = execute(
            &Client::new(core, "k".into()),
            &flags(&[("action", "set"), ("bucket-id", BUCKET), ("shape", "sigmoid")]),
            None,
        )
        .err()
        .unwrap();
        assert!(e.to_string().contains("replenish-schedule set --bucket-id"), "{e}");
    }

    #[test]
    fn remove_deletes_the_curve() {
        let path = format!("/buckets/{BUCKET}/pacing-curve");
        let (core, seen) = r::fake_core(vec![("DELETE", path.clone(), 204, String::new())], 1);
        let a = execute(&Client::new(core, "k".into()), &flags(&[("action", "remove")]), Some(BUCKET.into())).unwrap();
        assert_eq!(next(&seen).0, format!("DELETE {path}"));
        assert!(a.text.contains("pacing curve removed"), "{}", a.text);
    }

    #[test]
    fn status_line_only_for_a_curve_that_is_set() {
        assert_eq!(status_line(None), None);
        assert_eq!(status_line(Some(&json!({"rcSchedule": null}))), None);
        assert_eq!(status_line(Some(&json!({"rcPacingCurve": null}))), None);
        assert_eq!(status_line(Some(&json!({"rcPacingCurve": {"shape": "linear"}}))), None);
        assert_eq!(
            status_line(Some(&json!({"rcPacingCurve": {"shape": "sigmoid", "midpoint": 0.5, "steepness": 10.0}}))),
            Some("\n  pacing curve: sigmoid (midpoint 0.5, steepness 10)".into())
        );
    }
}
