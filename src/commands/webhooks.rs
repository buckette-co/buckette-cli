//! The tenant's webhooks (admin scope; buckette-core's
//! `GET <host>/help/webhooks` is the reference):
//!
//! - `webhooks list`         GET   /webhooks
//! - `webhooks create`       POST  /webhooks
//! - `webhooks edit <id>`    PATCH /webhooks/:id (its name, its events or both)
//!
//! `edit` keeps the id, the address, the secret, the metadata, the state and
//! the delivery log, and sends only what its flags name. Because an empty
//! value reads as "not provided" everywhere in this CLI (`args::value`), the
//! two things an empty value would say have a switch each: `--clear-name`
//! and `--all-events`.
//!
//! A buckette-core from before names answers `create` without a `whiName`
//! and `edit` with a 405; both are said, never passed over.
//!
//! `execute` returns an `Answer` and prints nothing, so the MCP tool reuses
//! it.

use crate::api::Client;
use crate::args;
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
    match args::value(args, "action").unwrap_or("list") {
        "list" => {
            let v = client.get("/webhooks")?;
            let hooks = v.as_array().ok_or_else(|| CliError::Api("expected a list from GET /webhooks".into()))?;
            let text = if hooks.is_empty() {
                "(no webhooks)".to_string()
            } else {
                hooks.iter().map(lines).collect::<Vec<_>>().join("\n")
            };
            Ok(Answer { text, json: v, refused: None })
        }
        "create" => {
            let body = create_body(args)?;
            let v = client.post("/webhooks", &body)?;
            let mut text = format!("webhook created\n{}", lines(&v));
            if body.get("cwrName").is_some() && v.get("whiName").is_none() {
                text.push_str("\nnote: this buckette-core is too old to keep a webhook's name; the webhook has none");
            }
            Ok(Answer { text, json: v, refused: None })
        }
        "edit" => {
            let id = args::value(args, "webhook-id")
                .ok_or_else(|| CliError::Usage("webhooks edit needs the webhook's id (after the action, or in --webhook-id; `webhooks list` shows it)".into()))?;
            let body = edit_body(args)?;
            let v = client.patch(&format!("/webhooks/{id}"), &body).map_err(explain)?;
            Ok(Answer { text: format!("webhook changed\n{}", lines(&v)), json: v, refused: None })
        }
        other => Err(CliError::Usage(format!("unknown webhooks action '{other}' (one of: list, create, edit)"))),
    }
}

/// `--events a,b` or `--all-events` (an empty list: every event about a
/// bucket), or neither.
fn events(args: &HashMap<String, String>) -> Result<Option<Value>, CliError> {
    match (args::value(args, "events"), args::switch_on(args, "all-events")) {
        (Some(_), true) => Err(CliError::Usage("give --events or --all-events, not both".into())),
        (None, true) => Ok(Some(json!([]))),
        (None, false) => Ok(None),
        (Some(raw), false) => {
            let names: Vec<&str> = raw.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
            // `--events ,` must not become the empty list, which is every event.
            if names.is_empty() {
                return Err(CliError::Usage("--events names no event (for every event about a bucket, use --all-events)".into()));
            }
            Ok(Some(json!(names)))
        }
    }
}

fn create_body(args: &HashMap<String, String>) -> Result<Value, CliError> {
    let url = args::value(args, "url")
        .ok_or_else(|| CliError::Usage("webhooks create needs --url <https address>".into()))?;
    let mut body = Map::new();
    body.insert("cwrUrl".into(), json!(url));
    body.insert("cwrEvents".into(), events(args)?.unwrap_or_else(|| json!([])));
    if let Some(name) = args::value(args, "name") {
        body.insert("cwrName".into(), json!(name));
    }
    if let Some(path) = args::value(args, "secret-file") {
        let secret = std::fs::read_to_string(path)
            .map_err(|e| CliError::Usage(format!("--secret-file {path}: {e}")))?;
        let secret = secret.trim_end_matches(['\r', '\n']);
        if secret.is_empty() {
            return Err(CliError::Usage(format!("--secret-file {path} is empty")));
        }
        body.insert("cwrSecret".into(), json!(secret));
    }
    Ok(Value::Object(body))
}

fn edit_body(args: &HashMap<String, String>) -> Result<Value, CliError> {
    let mut body = Map::new();
    match (args::value(args, "name"), args::switch_on(args, "clear-name")) {
        (Some(_), true) => return Err(CliError::Usage("give --name or --clear-name, not both".into())),
        (Some(name), false) => {
            body.insert("pwrName".into(), json!(name));
        }
        (None, true) => {
            body.insert("pwrName".into(), Value::Null);
        }
        (None, false) => {}
    }
    if let Some(events) = events(args)? {
        body.insert("pwrEvents".into(), events);
    }
    if body.is_empty() {
        return Err(CliError::Usage(
            "webhooks edit needs what to change: --name <text> or --clear-name, and/or --events a,b or --all-events".into(),
        ));
    }
    Ok(Value::Object(body))
}

/// A core from before the route has other methods on the same path, so it
/// answers 405 and not 404.
fn explain(e: CliError) -> CliError {
    match e {
        CliError::Api(m) if m.starts_with("HTTP 405") => CliError::Api(
            "this buckette-core is too old to change a webhook (it has no PATCH /webhooks/:id); nothing was changed".into(),
        ),
        other => other,
    }
}

/// One webhook: its name first when it has one, then the address.
fn lines(w: &Value) -> String {
    let text = |key: &str| w.get(key).and_then(Value::as_str);
    let events: Vec<&str> =
        w.get("whiEvents").and_then(Value::as_array).map(|es| es.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let url = text("whiUrl").unwrap_or("?");
    let mut out = vec![format!("{} {}", text("whiId").unwrap_or("?"), text("whiName").unwrap_or(url))];
    if text("whiName").is_some() {
        out.push(format!("  address: {url}"));
    }
    out.push(format!(
        "  {}, destination {}",
        if w.get("whiIsActive").and_then(Value::as_bool) == Some(false) { "disabled" } else { "active" },
        text("whiDestinationStatus").unwrap_or("unknown")
    ));
    out.push(format!(
        "  events: {}",
        if events.is_empty() { "every event about a bucket".to_string() } else { events.join(", ") }
    ));
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::receipt::tests as r;

    const ID: &str = "00000005-0000-0006-0000-000700000008";

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn hook(name: Value, events: Value) -> Value {
        json!({"whiId": ID, "whiUrl": "https://hooks.example.com/a", "whiName": name, "whiEvents": events,
               "whiIsActive": true, "whiDestinationStatus": "ok"})
    }

    #[test]
    fn edit_sends_only_what_its_flags_name() {
        for (args, want) in [
            (vec![("name", "Ops alerts 🚨")], json!({"pwrName": "Ops alerts 🚨"})),
            (vec![("clear-name", "true")], json!({"pwrName": null})),
            (vec![("events", "bucket.depleted, bucket.overage,")], json!({"pwrEvents": ["bucket.depleted", "bucket.overage"]})),
            (vec![("all-events", "true"), ("name", "")], json!({"pwrEvents": []})),
            (vec![("name", "a"), ("events", "bucket.depleted")], json!({"pwrName": "a", "pwrEvents": ["bucket.depleted"]})),
        ] {
            let answer = hook(want["pwrName"].clone(), want.get("pwrEvents").cloned().unwrap_or(json!([])));
            let (core, seen) = r::fake_core(vec![("PATCH", format!("/webhooks/{ID}"), 200, answer.to_string())], 1);
            let mut f = flags(&[("action", "edit"), ("webhook-id", ID)]);
            f.extend(flags(&args));
            let a = execute(&Client::new(core, "k".into()), &f).unwrap();
            let (line, body) = seen.recv().unwrap();
            assert_eq!(line, format!("PATCH /webhooks/{ID}"));
            assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), want, "{args:?}");
            assert!(a.text.starts_with("webhook changed\n"), "{}", a.text);
        }
    }

    #[test]
    fn mistakes_are_named_before_any_request() {
        let client = Client::new("http://127.0.0.1:9".into(), "k".into());
        for (args, want) in [
            (vec![("action", "edit"), ("name", "a")], "webhook's id"),
            (vec![("action", "edit"), ("webhook-id", ID)], "what to change"),
            // Empty is "not provided", so it must not clear anything.
            (vec![("action", "edit"), ("webhook-id", ID), ("name", ""), ("events", "")], "what to change"),
            (vec![("action", "edit"), ("webhook-id", ID), ("name", "a"), ("clear-name", "true")], "not both"),
            (vec![("action", "edit"), ("webhook-id", ID), ("events", "a"), ("all-events", "true")], "not both"),
            (vec![("action", "edit"), ("webhook-id", ID), ("events", " , ")], "--all-events"),
            (vec![("action", "create")], "--url"),
            (vec![("action", "create"), ("url", "https://a"), ("secret-file", "/nonexistent/secret")], "--secret-file"),
            (vec![("action", "delete")], "unknown webhooks action"),
        ] {
            let e = execute(&client, &flags(&args)).err().unwrap_or_else(|| panic!("{args:?} was accepted"));
            assert_eq!(e.exit_code(), 1, "{args:?}: {e}");
            assert!(e.to_string().contains(want), "{args:?}: {e}");
        }
    }

    #[test]
    fn an_older_core_is_said_not_passed_over() {
        let mut old = hook(Value::Null, json!([]));
        old.as_object_mut().unwrap().remove("whiName");
        let (core, _seen) = r::fake_core(vec![("POST", "/webhooks".to_string(), 201, old.to_string())], 1);
        let f = flags(&[("action", "create"), ("url", "https://hooks.example.com/a"), ("name", "Ops")]);
        let a = execute(&Client::new(core, "k".into()), &f).unwrap();
        assert!(a.text.contains("too old to keep a webhook's name"), "{}", a.text);

        let (core, _seen) = r::fake_core(vec![("PATCH", format!("/webhooks/{ID}"), 405, String::new())], 1);
        let f = flags(&[("action", "edit"), ("webhook-id", ID), ("name", "Ops")]);
        let e = execute(&Client::new(core, "k".into()), &f).err().unwrap();
        assert!(e.to_string().contains("nothing was changed"), "{e}");
    }

    #[test]
    fn create_sends_the_name_the_events_and_the_secret_of_a_file() {
        let path = std::env::temp_dir().join(format!("buckette-cli-webhook-secret-{}", std::process::id()));
        std::fs::write(&path, "s3cret\n").unwrap();
        let answer = hook(json!("Ops"), json!(["bucket.depleted"]));
        let (core, seen) = r::fake_core(vec![("POST", "/webhooks".to_string(), 201, answer.to_string())], 1);
        let f = flags(&[
            ("action", "create"), ("url", "https://hooks.example.com/a"), ("name", "Ops"),
            ("events", "bucket.depleted"), ("secret-file", path.to_str().unwrap()),
        ]);
        let a = execute(&Client::new(core, "k".into()), &f).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&seen.recv().unwrap().1).unwrap(),
            json!({"cwrUrl": "https://hooks.example.com/a", "cwrEvents": ["bucket.depleted"], "cwrName": "Ops", "cwrSecret": "s3cret"})
        );
        assert!(!a.text.contains("note:"), "{}", a.text);
    }

    #[test]
    fn list_puts_the_name_first_and_the_address_under_it() {
        let answer = json!([hook(json!("Ops"), json!(["bucket.depleted"])), hook(Value::Null, json!([]))]);
        let (core, _seen) = r::fake_core(vec![("GET", "/webhooks".to_string(), 200, answer.to_string())], 1);
        let a = execute(&Client::new(core, "k".into()), &HashMap::new()).unwrap();
        assert_eq!(
            a.text,
            format!(
                "{ID} Ops\n  address: https://hooks.example.com/a\n  active, destination ok\n  events: bucket.depleted\n\
                 {ID} https://hooks.example.com/a\n  active, destination ok\n  events: every event about a bucket"
            )
        );
    }
}
