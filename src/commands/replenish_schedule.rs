use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::{json, Value};
use std::collections::HashMap;

fn resolve_bucket_id(args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<String, CliError> {
    args::value(args, "bucket-id")
        .map(str::to_string)
        .or_else(|| bucket_id.clone())
        .ok_or_else(|| {
            CliError::Usage("replenish-schedule needs --bucket-id (or a bucket_id pinned in config)".into())
        })
}

pub fn run(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<(), CliError> {
    println!("{}", text(client, args, bucket_id)?);
    Ok(())
}

/// Same dispatch as `run`, but returns the rendered text instead of
/// printing it — the shape `commands::mcp`'s `replenish-schedule` tool
/// needs, since it can't let this write to the process's real stdout (that
/// stream carries only JSON-RPC frames in MCP mode).
pub fn text(client: &Client, args: &HashMap<String, String>, bucket_id: Option<String>) -> Result<String, CliError> {
    let action = args::value(args, "action")
        .ok_or_else(|| CliError::Usage("replenish-schedule needs --action (one of: set, delete)".into()))?;
    match action {
        "set" => set(client, args, &bucket_id),
        "delete" => delete(client, args, &bucket_id),
        other => Err(CliError::Usage(format!(
            "unknown replenish-schedule action '{other}' (one of: set, delete)"
        ))),
    }
}

/// The schedule flags, at most one of them, into `ReplenishSchedule`'s JSON
/// (buckette-core's `GET <host>/help` lists the reference topics):
///
/// - `--interval-secs <n>`: `IntervalSecs`, free-running;
/// - `--every <n><s|m|h|d|w> --from <rfc3339>`: `Every`, on a grid from the
///   anchor;
/// - `--daily-at HH:MM`: `DailyAtUTC`; with `--zone Z`, `Daily` in that zone;
/// - `--weekly <weekday>@HH:MM --zone Z`: `Weekly`;
/// - `--monthly <day|last>@HH:MM --zone Z`: `Monthly`.
///
/// None given is valid too: `rcSchedule` is a `Maybe`, meaning "no automatic
/// firing, replenish only via the explicit `POST .../replenish` endpoint".
/// Core checks the values again (ranges, the zone name, the shortest step)
/// and its 400 is printed as it comes.
fn parse_schedule(args: &HashMap<String, String>) -> Result<Value, CliError> {
    let forms = ["interval-secs", "every", "daily-at", "weekly", "monthly"];
    let given: Vec<&str> = forms.iter().copied().filter(|f| args::value(args, f).is_some()).collect();
    if given.len() > 1 {
        return Err(CliError::Usage(format!(
            "replenish-schedule set: pass one schedule flag, not several (got --{})",
            given.join(", --")
        )));
    }
    let zone = args::value(args, "zone");
    let from = args::value(args, "from");
    let form = given.first().copied();
    if from.is_some() && form != Some("every") {
        return Err(CliError::Usage("--from goes with --every".into()));
    }
    if zone.is_some() && !matches!(form, Some("daily-at" | "weekly" | "monthly")) {
        return Err(CliError::Usage("--zone goes with --daily-at, --weekly or --monthly".into()));
    }
    let need_zone = |flag: &str| {
        zone.map(str::to_string).ok_or_else(|| {
            CliError::Usage(format!("--{flag} needs --zone (UTC or an IANA name such as Europe/Paris)"))
        })
    };
    match form {
        None => Ok(Value::Null),
        Some("interval-secs") => {
            let secs: i64 = args::value(args, "interval-secs")
                .unwrap_or_default()
                .parse()
                .map_err(|_| CliError::Usage("--interval-secs must be a whole number".into()))?;
            Ok(json!({ "tag": "IntervalSecs", "contents": secs }))
        }
        Some("every") => {
            let (count, unit) = parse_step(args::value(args, "every").unwrap_or_default())?;
            let anchor = from.ok_or_else(|| {
                CliError::Usage("--every needs --from <rfc3339>, the instant the grid starts at, e.g. 2026-10-12T00:00:00Z".into())
            })?;
            Ok(json!({ "tag": "Every", "count": count, "unit": unit, "anchor": anchor }))
        }
        Some("daily-at") => {
            let (h, m) = parse_hhmm("--daily-at", args::value(args, "daily-at").unwrap_or_default())?;
            match zone {
                None => Ok(json!({ "tag": "DailyAtUTC", "contents": [h, m] })),
                Some(z) => Ok(json!({ "tag": "Daily", "at": format!("{h:02}:{m:02}"), "zone": z })),
            }
        }
        Some("weekly") => {
            let (day, at) = split_at_sign("--weekly", args::value(args, "weekly").unwrap_or_default())?;
            let weekday = parse_weekday(day)?;
            let (h, m) = parse_hhmm("--weekly", at)?;
            Ok(json!({ "tag": "Weekly", "weekday": weekday, "at": format!("{h:02}:{m:02}"), "zone": need_zone("weekly")? }))
        }
        Some("monthly") => {
            let (day, at) = split_at_sign("--monthly", args::value(args, "monthly").unwrap_or_default())?;
            let day: Value = if day == "last" {
                json!("last")
            } else {
                json!(day.parse::<u32>().map_err(|_| CliError::Usage(format!("--monthly day must be 1 to 31 or last (got '{day}')")))?)
            };
            let (h, m) = parse_hhmm("--monthly", at)?;
            Ok(json!({ "tag": "Monthly", "day": day, "at": format!("{h:02}:{m:02}"), "zone": need_zone("monthly")? }))
        }
        Some(other) => Err(CliError::Usage(format!("unknown schedule flag --{other}"))),
    }
}

/// `6h` into `(6, "hours")`.
fn parse_step(raw: &str) -> Result<(u64, &'static str), CliError> {
    let bad = || CliError::Usage(format!("--every must be a count and a unit, such as 30m, 6h, 1d or 2w (got '{raw}')"));
    let split = raw.find(|c: char| !c.is_ascii_digit()).ok_or_else(bad)?;
    let (n, unit) = raw.split_at(split);
    let count: u64 = n.parse().map_err(|_| bad())?;
    let unit = match unit {
        "s" => "seconds",
        "m" => "minutes",
        "h" => "hours",
        "d" => "days",
        "w" => "weeks",
        _ => return Err(bad()),
    };
    Ok((count, unit))
}

fn split_at_sign<'a>(flag: &str, raw: &'a str) -> Result<(&'a str, &'a str), CliError> {
    raw.split_once('@')
        .ok_or_else(|| CliError::Usage(format!("{flag} must be <day>@HH:MM, such as mon@09:00 or 1@00:00 (got '{raw}')")))
}

fn parse_hhmm(flag: &str, raw: &str) -> Result<(u32, u32), CliError> {
    let bad = || CliError::Usage(format!("{flag} time must be HH:MM, 00:00 to 23:59 (got '{raw}')"));
    let (h, m) = raw.split_once(':').ok_or_else(bad)?;
    let h: u32 = h.parse().map_err(|_| bad())?;
    let m: u32 = m.parse().map_err(|_| bad())?;
    if h > 23 || m > 59 {
        return Err(bad());
    }
    Ok((h, m))
}

fn parse_weekday(raw: &str) -> Result<&'static str, CliError> {
    const DAYS: [&str; 7] = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
    let lower = raw.to_ascii_lowercase();
    DAYS.iter()
        .copied()
        .find(|d| *d == lower || (lower.len() >= 3 && d.starts_with(&lower)))
        .ok_or_else(|| CliError::Usage(format!("--weekly day must be a weekday, such as mon or monday (got '{raw}')")))
}

fn parse_carryover(args: &HashMap<String, String>) -> Result<Value, CliError> {
    match args::value(args, "carryover").unwrap_or("unlimited") {
        "none" => Ok(json!("CarryoverNone")),
        "limited" => Ok(json!("CarryoverLimited")),
        "unlimited" => Ok(json!("CarryoverUnlimited")),
        other => Err(CliError::Usage(format!(
            "--carryover must be one of none, limited, unlimited (got '{other}')"
        ))),
    }
}

fn parse_overflow(args: &HashMap<String, String>) -> Result<Value, CliError> {
    match args::value(args, "overflow").unwrap_or("discard") {
        "discard" => Ok(json!("OverflowDiscard")),
        "reject" => Ok(json!("OverflowReject")),
        other => Err(CliError::Usage(format!(
            "--overflow must be one of discard, reject (got '{other}')"
        ))),
    }
}

/// `--envelope subtree|children|off` into `rcEnvelope`: the scheduled refill is net of what the bucket's
/// live descendants still hold. Absent or `off` is `null`, the envelope off,
/// which is also what a `set` without the flag writes (a `set` replaces the
/// whole config). Core refuses it without a schedule
/// (`envelope_requires_schedule`); that refusal is printed as core gives it.
fn parse_envelope(args: &HashMap<String, String>) -> Result<Value, CliError> {
    match args::value(args, "envelope").unwrap_or("off") {
        "off" => Ok(Value::Null),
        "subtree" => Ok(json!({ "teScope": "EnvelopeSubtree" })),
        "children" => Ok(json!({ "teScope": "EnvelopeChildren" })),
        other => Err(CliError::Usage(format!(
            "--envelope must be one of subtree, children, off (got '{other}')"
        ))),
    }
}

/// `--reset-dimensions calls,requests` into `rcResetDimensions`
///: the dimensions that start from zero at
/// every scheduled run (not a manual replenish), whatever `--carryover` says. Comma
/// separated, blanks dropped; absent is `[]`, which is also what a `set`
/// without the flag writes. Core refuses a dimension the bucket does not
/// have (`unknown_dimension`); that refusal is printed as core gives it.
fn parse_reset_dimensions(args: &HashMap<String, String>) -> Value {
    let dims: Vec<Value> = args::value(args, "reset-dimensions")
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(|d| Value::String(d.to_string()))
        .collect();
    Value::Array(dims)
}

fn set(client: &Client, args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<String, CliError> {
    let bucket_id = resolve_bucket_id(args, bucket_id)?;
    let amounts: Value = match args::value(args, "amounts") {
        Some(raw) => serde_json::from_str(raw)
            .map_err(|e| CliError::Usage(format!("--amounts must be valid JSON, e.g. '{{\"tokens\":100}}': {e}")))?,
        None => return Err(CliError::Usage("replenish-schedule set needs --amounts '<json>'".into())),
    };
    let carryover_max: Value = match args::value(args, "carryover-max") {
        Some(raw) => serde_json::from_str(raw)
            .map_err(|e| CliError::Usage(format!("--carryover-max must be valid JSON: {e}")))?,
        None => Value::Null,
    };

    let body = json!({
        "rcSchedule": parse_schedule(args)?,
        "rcAmounts": amounts,
        "rcCarryover": parse_carryover(args)?,
        "rcCarryoverMax": carryover_max,
        "rcOverflow": parse_overflow(args)?,
        "rcEnvelope": parse_envelope(args)?,
        "rcResetDimensions": parse_reset_dimensions(args),
    });
    let updated = client.put(&format!("/buckets/{bucket_id}/replenish-config"), &body)?;
    let schedule = updated
        .get("bucketReplenishConfig")
        .cloned()
        .unwrap_or(Value::Null);
    let mut out = format!(
        "bucket {bucket_id}: replenish-config set\n{}",
        serde_json::to_string_pretty(&schedule).expect("Value always serializes")
    );
    // Core's reading of the schedule (`rcvSchedule`): what it says in words
    // and when it runs next. A failure here is said, not hidden: the PUT has
    // already landed.
    if !body["rcSchedule"].is_null() {
        match client.get(&format!("/buckets/{bucket_id}/replenish-config")) {
            Ok(view) => out.push_str(&format!("\n{}", read_back(&view))),
            Err(e) => out.push_str(&format!("\n(the schedule was saved; reading it back failed: {e})")),
        }
    }
    Ok(out)
}

/// `schedule: <text>` and `next run: <instant>` from a
/// `GET .../replenish-config` answer.
fn read_back(view: &Value) -> String {
    let sv = view.get("rcvSchedule").cloned().unwrap_or(Value::Null);
    let text = sv.get("text").and_then(Value::as_str).unwrap_or("?");
    let next = sv.get("nextRunAt").and_then(Value::as_str).unwrap_or("?");
    format!("schedule: {text}\nnext run: {next}")
}

fn delete(client: &Client, args: &HashMap<String, String>, bucket_id: &Option<String>) -> Result<String, CliError> {
    let bucket_id = resolve_bucket_id(args, bucket_id)?;
    client.delete_no_content(&format!("/buckets/{bucket_id}/replenish-config"))?;
    Ok(format!("bucket {bucket_id}: replenish-config removed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn schedule_forms() {
        assert_eq!(parse_schedule(&flags(&[])).unwrap(), Value::Null);
        assert_eq!(
            parse_schedule(&flags(&[("interval-secs", "300")])).unwrap(),
            json!({ "tag": "IntervalSecs", "contents": 300 })
        );
        assert_eq!(
            parse_schedule(&flags(&[("every", "6h"), ("from", "2026-10-12T00:00:00Z")])).unwrap(),
            json!({ "tag": "Every", "count": 6, "unit": "hours", "anchor": "2026-10-12T00:00:00Z" })
        );
        assert_eq!(
            parse_schedule(&flags(&[("daily-at", "9:30")])).unwrap(),
            json!({ "tag": "DailyAtUTC", "contents": [9, 30] })
        );
        assert_eq!(
            parse_schedule(&flags(&[("daily-at", "09:30"), ("zone", "Europe/Paris")])).unwrap(),
            json!({ "tag": "Daily", "at": "09:30", "zone": "Europe/Paris" })
        );
        assert_eq!(
            parse_schedule(&flags(&[("weekly", "Mon@09:00"), ("zone", "UTC")])).unwrap(),
            json!({ "tag": "Weekly", "weekday": "monday", "at": "09:00", "zone": "UTC" })
        );
        assert_eq!(
            parse_schedule(&flags(&[("monthly", "1@00:00"), ("zone", "UTC")])).unwrap(),
            json!({ "tag": "Monthly", "day": 1, "at": "00:00", "zone": "UTC" })
        );
        assert_eq!(
            parse_schedule(&flags(&[("monthly", "last@23:59"), ("zone", "UTC")])).unwrap(),
            json!({ "tag": "Monthly", "day": "last", "at": "23:59", "zone": "UTC" })
        );
    }

    #[test]
    fn schedule_mistakes_are_named() {
        let usage = |pairs: &[(&str, &str)]| matches!(parse_schedule(&flags(pairs)), Err(CliError::Usage(_)));
        assert!(usage(&[("every", "6h")]));                                // no --from
        assert!(usage(&[("every", "6x"), ("from", "2026-10-12T00:00:00Z")]));
        assert!(usage(&[("every", "h"), ("from", "2026-10-12T00:00:00Z")]));
        assert!(usage(&[("weekly", "mon@09:00")]));                        // no --zone
        assert!(usage(&[("monthly", "1@00:00")]));                         // no --zone
        assert!(usage(&[("weekly", "funday@09:00"), ("zone", "UTC")]));
        assert!(usage(&[("weekly", "mo@09:00"), ("zone", "UTC")]));        // too short to be sure
        assert!(usage(&[("monthly", "first@00:00"), ("zone", "UTC")]));
        assert!(usage(&[("daily-at", "25:00")]));
        assert!(usage(&[("daily-at", "09:00"), ("interval-secs", "60")])); // two forms
        assert!(usage(&[("interval-secs", "60"), ("zone", "UTC")]));       // zone without a calendar form
        assert!(usage(&[("daily-at", "09:00"), ("from", "2026-10-12T00:00:00Z")]));
    }

    #[test]
    fn read_back_says_the_text_and_the_next_run() {
        let view = json!({ "rcvSchedule": { "text": "every day at 09:00 Europe/Paris", "nextRunAt": "2026-11-15T08:00:00Z", "period": null } });
        assert_eq!(read_back(&view), "schedule: every day at 09:00 Europe/Paris\nnext run: 2026-11-15T08:00:00Z");
    }

    #[test]
    fn envelope_off_unless_asked() {
        assert_eq!(parse_envelope(&flags(&[])).unwrap(), Value::Null);
        assert_eq!(parse_envelope(&flags(&[("envelope", "off")])).unwrap(), Value::Null);
    }

    #[test]
    fn envelope_scopes() {
        assert_eq!(
            parse_envelope(&flags(&[("envelope", "subtree")])).unwrap(),
            json!({ "teScope": "EnvelopeSubtree" })
        );
        assert_eq!(
            parse_envelope(&flags(&[("envelope", "children")])).unwrap(),
            json!({ "teScope": "EnvelopeChildren" })
        );
    }

    #[test]
    fn envelope_refuses_other_words() {
        assert!(matches!(parse_envelope(&flags(&[("envelope", "all")])), Err(CliError::Usage(_))));
    }

    #[test]
    fn reset_dimensions_default_to_none() {
        assert_eq!(parse_reset_dimensions(&flags(&[])), json!([]));
        assert_eq!(parse_reset_dimensions(&flags(&[("reset-dimensions", "")])), json!([]));
    }

    #[test]
    fn reset_dimensions_are_comma_separated() {
        assert_eq!(
            parse_reset_dimensions(&flags(&[("reset-dimensions", "calls, requests,")])),
            json!(["calls", "requests"])
        );
    }
}
