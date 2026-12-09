//! A manual replenishment: `POST
//! /buckets/:id/replenish` (`ReplenishReq`), buckette-core's `GET
//! <host>/help/replenishment` being the reference.
//!
//! - `replenish <bucket> --amounts tokens=100,...` (or `--dimension tokens
//!   --amount 100`)
//!
//! The amounts are **added to the balance** by default: the CLI always
//! sends `repKeepBalance: true`, as the Console does. `--keep-balance false` leaves the
//! field out, and the top-up then follows the bucket's `rcCarryover`:
//! under `CarryoverNone` the balance becomes the amount, under
//! `CarryoverLimited` it is first cut to `rcCarryoverMax`. That is the API's
//! own default, so it is the one a caller must ask for by name here.
//!
//! Every flag is checked before any request. buckette-core answers 200 to
//! a dimension the bucket does not have and credits nothing for it, so the
//! answer is checked after: a named dimension missing from the balance is
//! printed and makes the command fail (exit 2; `isError` in MCP), whatever
//! the other dimensions got. Like `topup`, `execute` returns an `Answer`
//! and prints nothing, so the MCP tool reuses it.

use crate::api::Client;
use crate::args;
use crate::commands::reservations::{self, Answer};
use crate::error::CliError;
use serde_json::{Map, Value};
use std::collections::HashMap;

/// `repSource` when `--source` is not given: what kind of thing credited
/// the bucket.
pub const DEFAULT_SOURCE: &str = "buckette-cli";

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    let answer = execute(client, args, bucket_id)?;
    println!("{}", reservations::render(&answer, args)?);
    match answer.refused {
        Some(why) => Err(CliError::Api(why)),
        None => Ok(()),
    }
}

pub fn execute(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<Answer, CliError> {
    let bucket = args::value(args, "bucket-id").map(str::to_string).or(bucket_id).ok_or_else(|| {
        CliError::Usage("replenish needs a bucket: `replenish <bucket-id> ...`, --bucket-id, or a bucket_id pinned in config".into())
    })?;
    let body = body(args)?;
    let keep_balance = body.get("repKeepBalance") == Some(&Value::Bool(true));
    let replay = !body["repTransactionId"].is_null();
    // A refusal (an archived bucket, an amount buckette-core does not take,
    // a key without the refill scope) is printed as buckette-core gives it.
    let v = client.post(&format!("/buckets/{bucket}/replenish"), &body)?;
    let missing = missing_dimensions(&body["repAmounts"], &v);
    let refused = (!missing.is_empty()).then(|| {
        format!(
            "bucket {bucket} has no dimension {}: nothing was credited for it (add it with `dimension add`, or check the name)",
            missing.join(", ")
        )
    });
    Ok(Answer { text: text(&bucket, keep_balance, replay, &missing, &v), json: v, refused })
}

/// The `ReplenishReq` body, from the flags alone.
pub fn body(args: &HashMap<String, String>) -> Result<Value, CliError> {
    let amounts = reservations::amounts(args)?.ok_or_else(|| {
        CliError::Usage("replenish needs --amounts '<dim>=<n>,...' (or --dimension <name> --amount <n>)".into())
    })?;
    if let Some((dim, n)) = amounts
        .as_object()
        .and_then(|m| m.iter().find(|(_, n)| !n.as_f64().is_some_and(|f| f > 0.0)))
    {
        return Err(CliError::Usage(format!("replenish {dim}: the amount must be above 0 (got {n})")));
    }
    let keep_balance = match args::value(args, "keep-balance").map(str::trim) {
        None | Some("true") | Some("yes") => true,
        Some("false") | Some("no") => false,
        Some(other) => {
            return Err(CliError::Usage(format!(
                "--keep-balance must be true or false (got '{other}'); false follows the bucket's carryover, \
                 which under CarryoverNone sets the balance to the amount"
            )))
        }
    };
    let source = match args.get("source").map(|s| s.trim()) {
        None | Some("") => DEFAULT_SOURCE.to_string(),
        Some(s) => s.to_string(),
    };
    let transaction_id = match args.get("transaction-id").map(String::as_str) {
        Some("") => return Err(CliError::Usage("--transaction-id must not be empty".into())),
        Some(t) => Value::String(t.to_string()),
        None => Value::Null,
    };
    let mut body = Map::new();
    body.insert("repAmounts".into(), amounts);
    body.insert("repSource".into(), Value::String(source));
    body.insert("repTransactionId".into(), transaction_id);
    body.insert("repMetadata".into(), reservations::metadata(args)?.unwrap_or(Value::Null));
    // Absent rather than false: the API's default, said by leaving it out.
    if keep_balance {
        body.insert("repKeepBalance".into(), Value::Bool(true));
    }
    Ok(Value::Object(body))
}

/// The requested dimensions the bucket does not have: those missing from
/// `repNewBalance`, which lists every dimension of the bucket.
pub fn missing_dimensions(requested: &Value, v: &Value) -> Vec<String> {
    let Some(balance) = v.get("repNewBalance").and_then(Value::as_object) else { return vec![] };
    requested
        .as_object()
        .map(|m| m.keys().filter(|d| !balance.contains_key(*d)).cloned().collect())
        .unwrap_or_default()
}

/// `ReplenishResp` in words: what was added, the balance after, and what
/// was discarded or forgiven when there was any.
pub fn text(bucket: &str, keep_balance: bool, replay: bool, missing: &[String], v: &Value) -> String {
    let how = if keep_balance {
        "added to the balance"
    } else {
        "credited under the bucket's carryover policy"
    };
    let added = v.get("repAdded").and_then(Value::as_object);
    let mut lines = vec![match added {
        Some(m) if !m.is_empty() => format!("bucket {bucket}: replenished ({how})"),
        // An empty repAdded: no named dimension is the bucket's, or a
        // replayed transaction id (nothing written).
        _ if !missing.is_empty() => format!("bucket {bucket}: nothing added"),
        _ if replay => format!("bucket {bucket}: nothing added (this transaction id was already applied; a repeat is a no-op)"),
        _ => format!("bucket {bucket}: nothing added"),
    }];
    if !missing.is_empty() {
        lines.push(format!("  not on the bucket, ignored: {}", missing.join(", ")));
    }
    if let Some(m) = added.filter(|m| !m.is_empty()) {
        lines.push(format!("  added:     {}", pairs(m)));
    }
    if let Some(bal) = v.get("repNewBalance").and_then(Value::as_object) {
        let shown: Vec<String> = bal
            .iter()
            .map(|(d, ra)| {
                let current = ra.get("raCurrent").cloned().unwrap_or(Value::Null);
                match ra.get("raMaximum").filter(|m| !m.is_null()) {
                    Some(max) => format!("{d} {current} (max {max})"),
                    None => format!("{d} {current}"),
                }
            })
            .collect();
        lines.push(format!("  balance:   {}", shown.join(", ")));
    }
    if let Some(causes) = v.get("repDiscarded").and_then(Value::as_object).filter(|m| !m.is_empty()) {
        for (cause, dims) in causes {
            if let Some(d) = dims.as_object().filter(|d| !d.is_empty()) {
                lines.push(format!("  discarded ({cause}): {}", pairs(d)));
            }
        }
    }
    if let Some(f) = v.get("repForgiven").and_then(Value::as_object).filter(|m| !m.is_empty()) {
        lines.push(format!("  forgiven:  {} (debt below zero written off)", pairs(f)));
    }
    lines.join("\n")
}

fn pairs(m: &Map<String, Value>) -> String {
    m.iter().map(|(d, n)| format!("{d} {n}")).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::receipt::tests::fake_core;
    use serde_json::json;

    const BUCKET: &str = "00000005-0000-0006-0000-000700000008";

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn keeps_the_balance_by_default() {
        let b = body(&flags(&[("amounts", "tokens=100,requests=2.5")])).unwrap();
        assert_eq!(
            b,
            json!({"repAmounts": {"tokens": 100, "requests": 2.5}, "repSource": "buckette-cli",
                   "repTransactionId": null, "repMetadata": null, "repKeepBalance": true})
        );
    }

    #[test]
    fn keep_balance_false_leaves_the_field_out() {
        let b = body(&flags(&[("dimension", "tokens"), ("amount", "7"), ("keep-balance", "false")])).unwrap();
        assert!(b.get("repKeepBalance").is_none(), "{b}");
        assert_eq!(b["repAmounts"], json!({"tokens": 7}));
    }

    #[test]
    fn source_transaction_id_and_metadata_are_sent() {
        let b = body(&flags(&[
            ("amounts", "{\"tokens\": 5}"),
            ("source", "stripe"),
            ("transaction-id", "ch_1"),
            ("metadata", "invoice=42"),
        ]))
        .unwrap();
        assert_eq!(b["repSource"], "stripe");
        assert_eq!(b["repTransactionId"], "ch_1");
        assert_eq!(b["repMetadata"], json!({"invoice": "42"}));
    }

    #[test]
    fn bad_flags_are_refused_before_any_request() {
        for bad in [
            flags(&[]),
            flags(&[("amounts", "tokens=0")]),
            flags(&[("amounts", "tokens=-1")]),
            flags(&[("amounts", "tokens=1"), ("keep-balance", "maybe")]),
            flags(&[("amounts", "tokens=1"), ("transaction-id", "")]),
            flags(&[("dimension", "tokens")]),
        ] {
            assert!(matches!(body(&bad), Err(CliError::Usage(_))), "{bad:?} was accepted");
        }
    }

    #[test]
    fn posts_and_prints_what_was_added() {
        let resp = json!({"repAdded": {"tokens": 100}, "repNewBalance": {"tokens": {"raCurrent": 140, "raMaximum": null}},
                          "repDiscarded": {}, "repForgiven": {}});
        let (core, seen) = fake_core(vec![("POST", format!("/buckets/{BUCKET}/replenish"), 200, resp.to_string())], 1);
        let client = Client::new(core, "bk_test".into());
        let a = execute(&client, &flags(&[("amounts", "tokens=100")]), Some(BUCKET.into())).unwrap();
        let (line, sent) = seen.recv().unwrap();
        assert_eq!(line, format!("POST /buckets/{BUCKET}/replenish"));
        assert_eq!(serde_json::from_str::<Value>(&sent).unwrap()["repKeepBalance"], true);
        assert_eq!(
            a.text,
            format!("bucket {BUCKET}: replenished (added to the balance)\n  added:     tokens 100\n  balance:   tokens 140")
        );
        assert_eq!(a.json, resp);
    }

    #[test]
    fn says_what_a_carryover_top_up_discarded() {
        let resp = json!({"repAdded": {"tokens": 50}, "repNewBalance": {"tokens": {"raCurrent": 50, "raMaximum": 100}},
                          "repDiscarded": {"carryover": {"tokens": 30}}, "repForgiven": {}});
        let t = text(BUCKET, false, false, &[], &resp);
        assert!(t.contains("credited under the bucket's carryover policy"), "{t}");
        assert!(t.contains("balance:   tokens 50 (max 100)"), "{t}");
        assert!(t.contains("discarded (carryover): tokens 30"), "{t}");
    }

    #[test]
    fn a_replay_says_nothing_was_added() {
        let resp = json!({"repAdded": {}, "repNewBalance": {"tokens": {"raCurrent": 9}}, "repDiscarded": {}, "repForgiven": {}});
        assert!(text(BUCKET, true, true, &[], &resp).contains("already applied"));
    }

    #[test]
    fn a_dimension_the_bucket_lacks_is_named_and_fails_the_command() {
        let resp = json!({"repAdded": {"tokens": 1}, "repNewBalance": {"tokens": {"raCurrent": 9}}, "repDiscarded": {}, "repForgiven": {}});
        let (core, _seen) = fake_core(vec![("POST", format!("/buckets/{BUCKET}/replenish"), 200, resp.to_string())], 1);
        let client = Client::new(core, "bk_test".into());
        let a = execute(&client, &flags(&[("amounts", "tokens=1,nope=2")]), Some(BUCKET.into())).unwrap();
        assert!(a.text.contains("not on the bucket, ignored: nope"), "{}", a.text);
        assert!(a.refused.as_deref().is_some_and(|r| r.contains("has no dimension nope")), "{:?}", a.refused);
    }
}
