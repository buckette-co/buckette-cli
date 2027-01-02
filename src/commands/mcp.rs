use crate::api::Client;
use crate::args;
use crate::commands;
use crate::config;
use crate::error::CliError;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex, OnceLock};

const PROTOCOL_VERSION: &str = "2024-11-05";

/// `buckette-cli mcp` — a second *transport* for the same command logic the
/// plain CLI exposes: JSON-RPC 2.0 over stdio instead of the
/// one-shot `describe`/`run` the agents-exe protocol uses. See the `mcp`
/// help topic for the user-facing summary; this module is the
/// implementation.
///
/// Stdout carries JSON-RPC frames and nothing else — every tool handler
/// below builds its output as a `String` and returns it rather than
/// printing, and `send`/`send_log_notification` are the only things
/// allowed to touch the real stdout, serialized through `stdout_lock` so
/// the background `listen` poller's notifications can't interleave with a
/// request/response mid-line.
///
/// `--listen yes` starts the notifier poll loop immediately at boot,
/// instead of waiting for a client to call the `listen` tool — for MCP
/// clients that just launch the server and start reading notifications,
/// with no way to make an initial `tools/call`. Channel resolution is the
/// same `resolve_or_acquire` the `listen` tool and plain `listen` command
/// use, so it follows the same precedence as `bucket-id` everywhere else
/// in this CLI: explicit `--channel-id`/`--channel-token`/`--notifier-url`
/// (or `--acquire`) args first, then `--path`, then the sibling
/// `buckette-cli.json` next to the binary, then
/// `~/.config/buckette/context.json`. A resolution failure here is fatal —
/// the caller asked for listening explicitly, so serving tools without it
/// would silently ignore that request rather than surface the
/// misconfiguration.
///
/// `--alias` and `--path` given at boot pin the whole server to that
/// context/file: every tool call resolves as if it had passed them too,
/// unless its own arguments name different ones.
pub fn run(args: &HashMap<String, String>) -> Result<(), CliError> {
    let defaults: HashMap<String, String> = ["alias", "path"]
        .iter()
        .filter_map(|k| args::value(args, k).map(|v| (k.to_string(), v.to_string())))
        .collect();
    let listening = Arc::new(Mutex::new(false));
    if args.contains_key("listen") {
        let summary = start_listen(args, &listening)?;
        eprintln!("mcp: {summary}");
    }
    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| CliError::Api(format!("reading stdin: {e}")))?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                // No id to reply to on a body that didn't even parse as JSON —
                // stderr, never stdout, and keep the server alive for the next line.
                eprintln!("mcp: skipping unparseable request: {e}");
                continue;
            }
        };
        let id = request.get("id").cloned();
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        let params = request.get("params").cloned().unwrap_or(Value::Null);

        match method {
            "initialize" => {
                if let Some(id) = id {
                    send_result(id, initialize_result());
                }
            }
            // Client-to-server notifications: no id, no reply expected.
            "notifications/initialized" | "notifications/cancelled" => {}
            "tools/list" => {
                if let Some(id) = id {
                    send_result(id, json!({ "tools": tool_list() }));
                }
            }
            "tools/call" => {
                let Some(id) = id else { continue };
                match call_tool(&params, &defaults, &listening) {
                    Ok(result) => send_result(id, result),
                    Err(e) => send_error(id, -32000, e.to_string()),
                }
            }
            "ping" => {
                if let Some(id) = id {
                    send_result(id, json!({}));
                }
            }
            other => {
                if let Some(id) = id {
                    send_error(id, -32601, format!("method not found: {other}"));
                }
            }
        }
    }
    Ok(())
}

fn stdout_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn send(value: &Value) {
    let _guard = stdout_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut out = io::stdout();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

fn send_result(id: Value, result: Value) {
    send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
}

fn send_error(id: Value, code: i64, message: String) {
    send(&json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }));
}

/// The push half of the `listen` tool: one `notifications/message` per
/// delivered event, since MCP has no other way for a server to hand the
/// client something it didn't just ask for. `logger` names the channel so
/// a client juggling more than one buckette-cli mcp session (unlikely, but
/// unenforced) can tell notifications apart.
fn send_log_notification(logger: &str, data: Value) {
    send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": { "level": "info", "logger": logger, "data": data }
    }));
}

fn initialize_result() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": { "tools": {}, "logging": {} },
        "serverInfo": { "name": "buckette-cli", "version": env!("CARGO_PKG_VERSION") },
        "instructions": instructions()
    })
}

/// What an MCP client's model reads about this server before it has called
/// anything: what the tool is, and where the two things it cannot work
/// without come from.
fn instructions() -> String {
    format!(
        "buckette-cli reads and changes buckets on a buckette-core instance: balances per \
         dimension, create a bucket (create), consume, hold and settle reservations (reserve, refresh, grow, commit, release; \
         check and eta before starting), hold across several buckets and settle for what was used \
         (claim-reservation), split a child bucket, delegate a key scoped to it, replenishment \
         (replenish credits a bucket now, adding to its balance by default), thresholds, automatic top-ups (topup) and the projected-depletion warning \
         (depletion-warning), the pacing curve of a bucket's period (pacing-curve), the tenant's webhooks (webhooks), auctions and bids (auction, bid). Each tool takes the arguments of the command of the same name; call \
         the `help` tool with topic `quickstart` first. The server needs an API key and a base \
         URL, which it reads from its config file (`help` topic `config-file`), written by \
         `buckette-cli config init` outside this session. {}. Once you have the host, \
         GET <host>/docs/llm.md is the guide to the API.",
        crate::commands::help::KEY_AND_HOST
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_carries_instructions_naming_where_a_key_comes_from() {
        let r = initialize_result();
        let text = r["instructions"].as_str().expect("instructions is a string");
        assert!(text.contains("https://console.buckette.co"));
        assert!(text.contains("<host>/docs/llm.md"));
        // The fields a client already relied on are still there.
        assert_eq!(r["serverInfo"]["name"], "buckette-cli");
        assert!(r["protocolVersion"].is_string());
    }

    #[test]
    fn topup_is_a_tool_that_reaches_core() {
        let tools = tool_list();
        let t = tools.as_array().unwrap().iter().find(|t| t["name"] == "topup").expect("topup tool");
        assert_eq!(t["inputSchema"]["properties"]["action"]["enum"], json!(["get", "set", "remove"]));
        let bucket = "00000005-0000-0006-0000-000700000008";
        let source = "00000001-0000-0002-0000-000300000004";
        let view = json!({"tcvConfig": {"tuSource": source, "tuTrigger": {"tokens": {"tag": "PercentThreshold", "contents": 20}},
            "tuDose": {"tokens": 50}, "tuCap": null, "tuClass": null},
            "tcvState": {"tusPeriodStartedAt": null, "tusMovedInPeriod": {}, "tusShortSince": null, "tusLastTopupAt": null, "tusTopups": 0}});
        let (core, seen) = crate::commands::receipt::tests::fake_core(
            vec![("PUT", format!("/buckets/{bucket}/topup-config"), 200, view.to_string())],
            1,
        );
        // An agent passing objects rather than strings: to_flags hands them
        // over as JSON text, which the flag parsers read.
        let params = json!({"name": "topup", "arguments": {"action": "set", "bucket-id": bucket, "source-bucket-id": source,
            "trigger": {"tokens": "20%"}, "dose": {"tokens": 50}, "base-url": core, "api-key": "bk_test"}});
        let r = call_tool(&params, &HashMap::new(), &Arc::new(Mutex::new(false))).unwrap();
        let (line, body) = seen.recv().unwrap();
        assert_eq!(line, format!("PUT /buckets/{bucket}/topup-config"));
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"tuSource": source, "tuTrigger": {"tokens": {"tag": "PercentThreshold", "contents": 20}},
                   "tuDose": {"tokens": 50}, "tuCap": null, "tuClass": null})
        );
        assert_eq!(r["isError"], false);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("tokens at or below 20% of its maximum"), "{r}");
    }

    #[test]
    fn create_is_a_tool_that_makes_a_titled_top_level_bucket() {
        let created = json!({"bucketId": "00000009-0000-0000-0000-000000000001", "bucketStatus": "Active", "bucketParentId": null,
            "bucketMetadata": {"buckette/bucket-title": "agent budget"},
            "bucketResources": {"tokens": {"raCurrent": 50, "raMaximum": 50, "raReserved": 0, "raUnit": "tok", "raMode": "Locking"}}});
        let (core, seen) = crate::commands::receipt::tests::fake_core(vec![("POST", "/buckets".to_string(), 201, created.to_string())], 1);
        // A pinned bucket (here a default bucket-id) must not become the parent.
        let defaults: HashMap<String, String> = [("bucket-id".to_string(), "00000005-0000-0006-0000-000700000008".to_string())].into();
        let params = json!({"name": "create", "arguments": {"title": "agent budget", "amounts": {"tokens": 50}, "unit": "tok",
            "base-url": core, "api-key": "bk_test"}});
        let r = call_tool(&params, &defaults, &Arc::new(Mutex::new(false))).unwrap();
        let (line, body) = seen.recv().unwrap();
        assert_eq!(line, "POST /buckets");
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["cbrResources"]["tokens"]["raMaximum"], json!(50));
        assert_eq!(body["cbrMetadata"]["buckette/bucket-title"], json!("agent budget"));
        assert!(body.get("cbrParentId").is_none(), "{body}");
        assert_eq!(r["isError"], false);
        assert!(r["content"][0]["text"].as_str().unwrap().starts_with("created bucket 00000009-0000-0000-0000-000000000001 (Active)"), "{r}");
    }

    #[test]
    fn list_roots_only_false_lists_every_bucket() {
        let buckets = json!([
            {"bucketId": "00000000-0000-0000-0000-00000000000a", "bucketStatus": "Active", "bucketParentId": null},
            {"bucketId": "00000000-0000-0000-0000-00000000000b", "bucketStatus": "Active", "bucketParentId": "00000000-0000-0000-0000-00000000000a"}
        ]);
        for (roots_only, lines) in [(false, 2), (true, 1)] {
            let mut routes = vec![("GET", "/buckets?limit=200".to_string(), 200, buckets.to_string())];
            for id in ["00000000-0000-0000-0000-00000000000a", "00000000-0000-0000-0000-00000000000b"].iter().take(lines) {
                routes.push(("GET", format!("/buckets/{id}/stats"), 200, json!({"bsLastConsumedAt": null}).to_string()));
            }
            let n = routes.len();
            let (core, _seen) = crate::commands::receipt::tests::fake_core(routes, n);
            let params = json!({"name": "list", "arguments": {"roots-only": roots_only, "base-url": core, "api-key": "bk_test"}});
            let r = call_tool(&params, &HashMap::new(), &Arc::new(Mutex::new(false))).unwrap();
            let text = r["content"][0]["text"].as_str().unwrap();
            assert_eq!(text.lines().count(), lines, "roots-only {roots_only}: {text}");
        }
    }

    #[test]
    fn replenish_is_a_tool_that_keeps_the_balance_unless_told_otherwise() {
        let tools = tool_list();
        assert!(tools.as_array().unwrap().iter().any(|t| t["name"] == "replenish"));
        let bucket = "00000005-0000-0006-0000-000700000008";
        let resp = json!({"repAdded": {"tokens": 50}, "repNewBalance": {"tokens": {"raCurrent": 80}},
                          "repDiscarded": {}, "repForgiven": {}});
        for (keep, sent) in [(None, Some(true)), (Some(true), Some(true)), (Some(false), None)] {
            let (core, seen) = crate::commands::receipt::tests::fake_core(
                vec![("POST", format!("/buckets/{bucket}/replenish"), 200, resp.to_string())],
                1,
            );
            let mut args = json!({"bucket-id": bucket, "amounts": {"tokens": 50}, "base-url": core, "api-key": "bk_test"});
            if let Some(k) = keep {
                args["keep-balance"] = json!(k);
            }
            let params = json!({"name": "replenish", "arguments": args});
            let r = call_tool(&params, &HashMap::new(), &Arc::new(Mutex::new(false))).unwrap();
            let (line, body) = seen.recv().unwrap();
            assert_eq!(line, format!("POST /buckets/{bucket}/replenish"));
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["repAmounts"], json!({"tokens": 50}));
            assert_eq!(body.get("repKeepBalance").and_then(Value::as_bool), sent, "keep-balance {keep:?}");
            assert_eq!(r["isError"], false);
            assert!(r["content"][0]["text"].as_str().unwrap().contains("added:     tokens 50"), "{r}");
        }
    }

    #[test]
    fn depletion_warning_is_a_tool_that_reaches_core() {
        let tools = tool_list();
        let t = tools.as_array().unwrap().iter().find(|t| t["name"] == "depletion-warning").expect("depletion-warning tool");
        assert_eq!(t["inputSchema"]["properties"]["action"]["enum"], json!(["get", "set", "remove"]));
        let bucket = "00000005-0000-0006-0000-000700000008";
        let view = json!({"config": {"margin_share": 0.25, "window_seconds": 900}, "projection": null, "warned_for": null});
        let (core, seen) = crate::commands::receipt::tests::fake_core(
            vec![("PUT", format!("/buckets/{bucket}/depletion-warning"), 200, view.to_string())],
            1,
        );
        // Numbers as an agent passes them: to_flags hands them over as text.
        let params = json!({"name": "depletion-warning", "arguments": {"action": "set", "bucket-id": bucket,
            "margin-share": 0.25, "window-seconds": 900, "base-url": core, "api-key": "bk_test"}});
        let r = call_tool(&params, &HashMap::new(), &Arc::new(Mutex::new(false))).unwrap();
        let (line, body) = seen.recv().unwrap();
        assert_eq!(line, format!("PUT /buckets/{bucket}/depletion-warning"));
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), json!({"margin_share": 0.25, "window_seconds": 900}));
        assert_eq!(r["isError"], false);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("0.25 of the period ending at the next refill"), "{r}");
    }

    #[test]
    fn webhooks_is_a_tool_that_reaches_core() {
        let hook = json!({"whiId": "w1", "whiUrl": "https://hooks.example.com/a", "whiName": null, "whiEvents": [], "whiIsActive": true});
        let (core, seen) = crate::commands::receipt::tests::fake_core(
            vec![("PATCH", "/webhooks/w1".to_string(), 200, hook.to_string())],
            1,
        );
        let call = |more: Value| {
            let mut args = json!({"base-url": core, "api-key": "bk_test"});
            args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            call_tool(&json!({"name": "webhooks", "arguments": args}), &HashMap::new(), &Arc::new(Mutex::new(false)))
        };
        let r = call(json!({"action": "edit", "webhook-id": "w1", "clear-name": true, "all-events": true})).unwrap();
        assert_eq!(r["isError"], false);
        let (_, body) = seen.recv().unwrap();
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), json!({"pwrName": null, "pwrEvents": []}));
        assert!(call(json!({"action": "create", "url": "https://a", "secret-file": "/etc/hostname"})).is_err());
    }

    #[test]
    fn pacing_curve_is_a_tool_that_reaches_core() {
        let tools = tool_list();
        let t = tools.as_array().unwrap().iter().find(|t| t["name"] == "pacing-curve").expect("pacing-curve tool");
        assert_eq!(t["inputSchema"]["properties"]["action"]["enum"], json!(["get", "set", "remove"]));
        let bucket = "00000005-0000-0006-0000-000700000008";
        let view = json!({"curve": {"shape": "back_loaded", "exponent": 3.0}, "set": true});
        let (core, seen) = crate::commands::receipt::tests::fake_core(
            vec![("PUT", format!("/buckets/{bucket}/pacing-curve"), 200, view.to_string())],
            1,
        );
        // Numbers as an agent passes them: to_flags hands them over as text.
        let params = json!({"name": "pacing-curve", "arguments": {"action": "set", "bucket-id": bucket,
            "shape": "back-loaded", "exponent": 3, "base-url": core, "api-key": "bk_test"}});
        let r = call_tool(&params, &HashMap::new(), &Arc::new(Mutex::new(false))).unwrap();
        let (line, body) = seen.recv().unwrap();
        assert_eq!(line, format!("PUT /buckets/{bucket}/pacing-curve"));
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), json!({"shape": "back_loaded", "exponent": 3}));
        assert_eq!(r["isError"], false);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("pacing curve: back_loaded (exponent 3)"), "{r}");
        // A parameter for the wrong shape is refused before any request.
        let params = json!({"name": "pacing-curve", "arguments": {"action": "set", "bucket-id": bucket,
            "shape": "sigmoid", "exponent": 3, "base-url": "http://127.0.0.1:9", "api-key": "bk_test"}});
        let e = call_tool(&params, &HashMap::new(), &Arc::new(Mutex::new(false))).err().unwrap();
        assert!(e.to_string().contains("--exponent does not apply"), "{e}");
    }

    #[test]
    fn claim_value_and_labels_are_tools_that_reach_core() {
        let tools = tool_list();
        for name in ["claim-value", "labels"] {
            assert!(tools.as_array().unwrap().iter().any(|t| t["name"] == name), "{name}");
        }
        let cv = json!({"cvWindowDays": 30, "cvWindowLimitedBy": "request", "cvSince": "s", "cvUntil": "u",
            "cvBucketId": null, "cvLimit": 5,
            "cvOutcomes": [{"cvoOutcome": "refused", "cvoClaims": 1, "cvoUnvalued": 0}],
            "cvKinds": [{"cvkKind": "eur", "cvkOutcome": "refused", "cvkClaims": 1, "cvkValue": 9}],
            "cvAmounts": [], "cvTopRefused": []});
        let labels = json!({"blrLabels": [{"blcLabel": "team:a", "blcCount": 2}], "blrTruncated": false, "blrLimit": 200});
        let (core, seen) = crate::commands::receipt::tests::fake_core(
            vec![
                ("GET", "/buckets/claim-value?window_days=30&limit=5".to_string(), 200, cv.to_string()),
                ("GET", "/buckets/labels?status=active&with_parents=true".to_string(), 200, labels.to_string()),
            ],
            2,
        );
        // Tenant-wide: no bucket_id in the query unless bucket-id is given.
        let params = json!({"name": "claim-value", "arguments": {"window-days": 30, "limit": 5,
            "base-url": core, "api-key": "bk_test"}});
        let r = call_tool(&params, &HashMap::new(), &Arc::new(Mutex::new(false))).unwrap();
        assert_eq!(seen.recv().unwrap().0, "GET /buckets/claim-value?window_days=30&limit=5");
        assert_eq!(r["isError"], false);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("eur refused claims=1 value=9"), "{r}");

        let params = json!({"name": "labels", "arguments": {"status": "active", "with-parents": true, "format": "json",
            "base-url": core, "api-key": "bk_test"}});
        let r = call_tool(&params, &HashMap::new(), &Arc::new(Mutex::new(false))).unwrap();
        assert_eq!(seen.recv().unwrap().0, "GET /buckets/labels?status=active&with_parents=true");
        let text = r["content"][0]["text"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Value>(text).unwrap(), labels);
    }

    #[test]
    fn claim_reservation_commit_is_a_tool_that_books_less_than_the_hold() {
        let tools = tool_list();
        let t = tools.as_array().unwrap().iter().find(|t| t["name"] == "claim-reservation").expect("claim-reservation tool");
        assert_eq!(t["inputSchema"]["properties"]["action"]["enum"], json!(["list", "get", "create", "commit", "release"]));
        let (b1, cr) = ("00000001-0000-0000-0000-000000000001", "0000000c-0000-0000-0000-00000000000c");
        let ok = json!({"tag": "ClaimSuccess", "cloReceipt": null, "cloCorrelationId": cr,
            "cloGrants": [{"cgBucketId": b1, "cgConsumed": {"tokens": 12}, "cgRemaining": {"tokens": 88}}]});
        let (core, seen) = crate::commands::receipt::tests::fake_core(
            vec![("POST", format!("/claim-reservations/{cr}/commit"), 200, ok.to_string())],
            1,
        );
        // amounts as an object: to_flags hands it over as JSON text.
        let params = json!({"name": "claim-reservation", "arguments": {"action": "commit", "claim-reservation-id": cr,
            "amounts": {b1: {"tokens": 12}}, "base-url": core, "api-key": "bk_test"}});
        let r = call_tool(&params, &HashMap::new(), &Arc::new(Mutex::new(false))).unwrap();
        let (line, body) = seen.recv().unwrap();
        assert_eq!(line, format!("POST /claim-reservations/{cr}/commit"));
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"ccqTargets": [{"ctBucketId": b1, "ctAmounts": {"tokens": 12}}]})
        );
        assert_eq!(r["isError"], false);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("booked: {\"tokens\":12}"), "{r}");
    }

    #[test]
    fn auction_and_bid_are_tools_that_reach_core() {
        let tools = tool_list();
        for name in ["auction", "bid"] {
            let t = tools.as_array().unwrap().iter().find(|t| t["name"] == name).expect(name);
            assert!(t["inputSchema"]["properties"]["action"]["enum"].is_array(), "{name}");
        }
        let bucket = "00000005-0000-0006-0000-000700000008";
        let bid = json!({"id": "b1", "auctionId": "a1", "bucketId": bucket, "bidder": "k", "units": 3, "minUnits": 0,
            "remaining": 3, "unitsAwarded": 0, "price": 2, "status": "standing", "expiresAt": "t", "keyCollected": false});
        let (core, seen) = crate::commands::receipt::tests::fake_core(
            vec![("POST", format!("/buckets/{bucket}/auction/bids"), 201, bid.to_string())],
            1,
        );
        let params = json!({"name": "bid", "arguments": {"action": "place", "bucket-id": bucket, "units": 3, "price": 2,
            "base-url": core, "api-key": "bk_test"}});
        let r = call_tool(&params, &HashMap::new(), &Arc::new(Mutex::new(false))).unwrap();
        let (line, body) = seen.recv().unwrap();
        assert_eq!(line, format!("POST /buckets/{bucket}/auction/bids"));
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), json!({"units": 3, "price": 2}));
        assert_eq!(r["isError"], false);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("bid id: b1"), "{r}");
    }
}

/// Originally exactly six commands (`status`/`tree`/`consume`/`drain`/`listen`/`help`) —
/// deliberately not growing to match every CLI command until something
/// asked for one. Something did 2026-09-13: driving `buckette-cli mcp`
/// read-only from an agent session with no shell access to the plain CLI
/// found `list` and `metadata get` both unreachable, which meant no way to
/// *discover* a bucket id to work with at all. Added those two (read-only)
/// here.
///
/// Something asked again 2026-09-14: a backfill across
/// many buckets needed `replenish-schedule set` from an agent session
/// with no shell access, and the agent could only hand back a plain-CLI
/// shell script for a human to run. Added `replenish-schedule`, `limits`,
/// and a `set` action on `metadata` — the three the report asked for by
/// name.
///
/// `dimension` (add) was added with the buckette-core feature itself,
/// not after the fact: new API surface ships with its
/// CLI + MCP mirror as part of being done.
///
/// Full parity reached 2026-09-23: the
/// remaining plain-CLI-only commands — `freeze`/`unfreeze`/`archive`/
/// `delete`, `threshold`/`split`/`delegate`, and `history` — grew in the
/// CLI over time and were never mirrored here for lack of an asker, not
/// for any reason to exclude them; the CLI's own `help` text used to say
/// so explicitly.
fn tool_list() -> Value {
    json!([
        {
            "name": "status",
            "description": "Current balance for a bucket (raCurrent/raMaximum per dimension); for a MeteredOverage dimension also its overage line (line=none: unbounded) and its all-time overage and forgiven debt; plus promised/consumed/overspend per dimension when the bucket has a \"buckette/promised\" metadata key set.",
            "inputSchema": {
                "type": "object",
                "properties": { "bucket-id": { "type": "string", "description": "Target bucket id" } }
            }
        },
        {
            "name": "tree",
            "description": "A bucket's descendants (id + status), depth-first.",
            "inputSchema": {
                "type": "object",
                "properties": { "bucket-id": { "type": "string", "description": "Root bucket id" } }
            }
        },
        {
            "name": "create",
            "description": "Create a bucket (POST /buckets): a new top-level bucket by default, which needs a tenant-wide admin key; with parent-id, a child of that bucket (an admin key scoped to a subtree may only create inside it). Always give a title, what the bucket is for. Each dimension starts at its amount and is capped at it unless max says otherwise. To carve a child out of an existing bucket's balance, use split instead. Answers the new bucket's id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "What the bucket is for (buckette/bucket-title), e.g. 'run 4812: summarise inbox'" },
                    "amounts": { "type": "string", "description": "Each dimension's starting balance, <dim>=<n>,... or a JSON object (or dimension with amount)" },
                    "dimension": { "type": "string", "description": "With amount: the one dimension" },
                    "amount": { "type": "number", "description": "With dimension: its starting balance" },
                    "unit": { "type": "string", "description": "raUnit label: one for every dimension (tok), or <dim>=<unit>,... (default the dimension's name)" },
                    "max": { "type": "string", "description": "One dimension: its raMaximum (default its amount); none: uncapped (with several dimensions, only none)" },
                    "mode": { "type": "string", "description": "locking (default), reporting or metered-overage, for every dimension" },
                    "overage-limit": { "type": "string", "description": "With mode=metered-overage: the line below zero, or none" },
                    "overrun-limit": { "type": "string", "description": "With mode=metered-overage: raOverrunLimit, the most one commit of a hold may book as overrun past the line (recorded as used, never charged) instead of being refused; omit for none (a commit past the line is refused whole)" },
                    "resources": { "type": "string", "description": "Instead of amounts/unit/max/mode: the whole cbrResources JSON object, {\"<dim>\": {\"raCurrent\": n, \"raMaximum\": n, \"raUnit\": \"...\", \"raMode\": \"Locking\"}}" },
                    "labels": { "type": "string", "description": "Comma-separated labels (buckette/labels)" },
                    "description": { "type": "string", "description": "A sentence on what the bucket funds (buckette/description)" },
                    "metadata": { "type": "string", "description": "Further metadata, a JSON object (title, labels and description are added to it)" },
                    "parent-id": { "type": "string", "description": "Create the bucket under this one (omit for a top-level bucket); a pinned bucket is never used" },
                    "expires-at": { "type": "string", "description": "Optional ISO-8601 expiry" },
                    "idempotency-key": { "type": "string", "description": "cbrIdempotencyKey: a retry with the same key makes one bucket" },
                    "format": { "type": "string", "enum": ["text", "json"], "description": "json: buckette-core's answer as is" }
                },
                "required": ["title"]
            }
        },
        {
            "name": "consume",
            "description": "Consume an amount from one dimension of one bucket. Default mode 'strict': fully succeeds or is rejected as a shortfall, never partial.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Target bucket id" },
                    "dimension": { "type": "string", "description": "Dimension name" },
                    "amount": { "type": "number", "description": "Amount to consume" },
                    "metadata": { "type": "string", "description": "Optional JSON object, attached as crMetadata (not echoed back by the API)" },
                    "mode": { "type": "string", "description": "strict (default), partial, wait, or async" },
                    "timeout": { "type": "number", "description": "Seconds to poll before giving up; required when mode=wait" },
                    "async-timeout": { "type": "number", "description": "Seconds until a pending intent expires; required when mode=async" },
                    "auto-consume": { "type": "string", "description": "true (default) or false; only used when mode=async" },
                    "callback-url": { "type": "string", "description": "mode=async only: acCallbackUrl, called once when the pending intent resolves (its host must be on the tenant's callback allowlist and a verified destination)" },
                    "callback-secret": { "type": "string", "description": "With callback-url: HMAC signing secret (X-Buckette-Signature)" },
                    "callback-metadata": { "type": "string", "description": "With callback-url: JSON echoed on the delivery" },
                    "idempotency-key": { "type": "string", "description": "Optional. Reuse the same key when retrying the same consume so it runs once; a fresh one is generated when omitted" },
                    "nonce": { "type": "string", "description": "Optional. Ask for a signed receipt under this nonce; a success then carries a `receipt:` line, checkable with verify-receipt" },
                    "class": { "type": "string", "description": "Optional consume class (crClass); its floor applies" }
                },
                "required": ["dimension", "amount"]
            }
        },
        {
            "name": "reserve",
            "description": "Hold an amount on a bucket without consuming it (POST /buckets/:id/reservations): available drops by the hold, the balance does not. Settle it later with commit (actual amount, metadata) or release. isError when refused as a shortfall (with the class protection when a class floor is why).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Target bucket id" },
                    "amounts": { "type": "string", "description": "Per-dimension amounts: tokens=500,usd=2 or a JSON object (or use dimension + amount)" },
                    "dimension": { "type": "string", "description": "One dimension, with amount" },
                    "amount": { "type": "number", "description": "The amount for dimension" },
                    "class": { "type": "string", "description": "Optional consume class (rrvClass); its floor applies at reserve time" },
                    "expires-in": { "type": "number", "description": "Optional. Seconds until the hold lapses and is released by the scheduler (default: never)" },
                    "expires-at": { "type": "string", "description": "Optional. ISO-8601 expiry instead of expires-in" },
                    "transaction-id": { "type": "string", "description": "Optional caller id (rrvTransactionId), unique per tenant for 7 days; a repeat is refused (409 transaction_id_used), find the first with the reservations tool; the id with another bucket, amounts or class is 409 idempotency_key_mismatch" },
                    "mode": { "type": "string", "description": "strict (default), partial, wait, or async" },
                    "timeout": { "type": "number", "description": "Seconds to poll; required when mode=wait" },
                    "async-timeout": { "type": "number", "description": "Seconds until a pending reserve expires; required when mode=async" },
                    "nonce": { "type": "string", "description": "Optional. Ask for a commit token under this nonce, for a relying party to commit with" },
                    "format": { "type": "string", "description": "text (default) or json (the server's answer)" }
                }
            }
        },
        {
            "name": "reservations",
            "description": "A bucket's reservations (GET /buckets/:id/reservations), newest first: id, amounts, expiry, transaction id, the key that holds it, and how it ended. Active ones by default; status for the others. With transaction-id, only the one carrying it (recovers a reserve whose answer was lost). With reservation-id, that one hold whatever its status.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Target bucket id" },
                    "transaction-id": { "type": "string", "description": "Optional. Keep the reservation with this rvTransactionId" },
                    "reservation-id": { "type": "string", "description": "Optional. Read this one hold instead of a list" },
                    "status": { "type": "string", "description": "Optional. active (default), committed, cancelled, expired, released or all" },
                    "api-key-id": { "type": "string", "description": "Optional. Keep the holds this API key took" },
                    "metadata-filter": { "type": "string", "description": "Optional. key:value (several separated by ';'): the hold's metadata has that key with that string value" },
                    "limit": { "type": "number", "description": "Optional. One page of 1 to 500; its next cursor is in the answer. Without it every page is read" },
                    "cursor": { "type": "string", "description": "Optional, with limit: the next page's cursor" },
                    "format": { "type": "string", "description": "text (default) or json" }
                }
            }
        },
        {
            "name": "commit",
            "description": "Settle a reservation (POST .../reservations/:rid/commit). Without amounts the full hold is consumed; with amounts that much is consumed and the rest released: 0 for a dimension releases its whole part, and on a MeteredOverage dimension an amount above the hold is consumed too, refused (and nothing committed) when it would go past the overage line. metadata (crqMetadata, at most 1 KiB) is written in the bucket.consumed event. isError (exit 6 on the command line) when the reservation is no longer active: already committed or released, or expired.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "The reservation's bucket" },
                    "reservation-id": { "type": "string", "description": "The rvId reserve answered" },
                    "amounts": { "type": "string", "description": "Optional partial amounts: tokens=320 or a JSON object" },
                    "metadata": { "type": "string", "description": "Optional. JSON, or key=value,key=value pairs, saying what did the work (session, model...)" },
                    "transfer-to": { "type": "string", "description": "Optional. Credit the committed amounts to this other bucket of the tenant" },
                    "format": { "type": "string", "description": "text (default) or json" }
                },
                "required": ["reservation-id"]
            }
        },
        {
            "name": "release",
            "description": "End a reservation without consuming anything. With outcome (and/or metadata): POST .../reservations/:rid/release, status released, the outcome and metadata kept on the hold: the work is done and the slot comes back. Without: DELETE .../reservations/:rid, status cancelled: the work was dropped. isError when it is no longer active or not found.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "The reservation's bucket" },
                    "reservation-id": { "type": "string", "description": "The rvId reserve answered" },
                    "outcome": { "type": "string", "description": "Optional. A label of your own, 1 to 64 characters (done, failed, superseded)" },
                    "metadata": { "type": "string", "description": "Optional. JSON, or key=value pairs, at most 1 KiB, kept on the hold" },
                    "format": { "type": "string", "description": "text (default) or json" }
                },
                "required": ["reservation-id"]
            }
        },
        {
            "name": "refresh",
            "description": "Move an active reservation's expiry (POST .../reservations/:rid/refresh), an absolute replacement: keep a hold alive while the work runs. isError when it is no longer active.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "The reservation's bucket" },
                    "reservation-id": { "type": "string", "description": "The rvId reserve answered" },
                    "expires-in": { "type": "number", "description": "Seconds from now" },
                    "expires-at": { "type": "string", "description": "ISO-8601 instant, or none for never" },
                    "format": { "type": "string", "description": "text (default) or json" }
                },
                "required": ["reservation-id"]
            }
        },
        {
            "name": "grow",
            "description": "Add to an active reservation (POST .../reservations/:rid/grow): checked like a strict reserve of the added amounts under the hold's class. A refusal (shortfall) adds nothing and isError; the hold is unchanged. Use it instead of a second reservation when work needs more than it held.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "The reservation's bucket" },
                    "reservation-id": { "type": "string", "description": "The rvId reserve answered" },
                    "amounts": { "type": "string", "description": "What to add: usd=2 or a JSON object" },
                    "transaction-id": { "type": "string", "description": "Optional. grqTransactionId, unique per tenant: a repeat is refused (409 transaction_id_used) and adds nothing; the id with another reservation or amounts is 409 idempotency_key_mismatch" },
                    "format": { "type": "string", "description": "text (default) or json" }
                },
                "required": ["reservation-id", "amounts"]
            }
        },
        {
            "name": "check",
            "description": "Would a strict consume of these amounts succeed now (POST /buckets/:id/check)? Consumes and logs nothing. With class, that class's floor counts. isError when it would be refused; the answer then carries the shortfall and when it could succeed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Target bucket id" },
                    "amounts": { "type": "string", "description": "tokens=500,usd=2 or a JSON object (or use dimension + amount)" },
                    "dimension": { "type": "string", "description": "One dimension, with amount" },
                    "amount": { "type": "number", "description": "The amount for dimension" },
                    "class": { "type": "string", "description": "Optional consume class" },
                    "format": { "type": "string", "description": "text (default) or json" }
                }
            }
        },
        {
            "name": "eta",
            "description": "When could a consume of these amounts succeed, from the bucket's replenishment schedule (and, with class, the floor's release)? POST /buckets/:id/eta, read-only. 'available now' when it fits; else a lower bound in seconds, never (with the reason), or unknown (with the reason).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Target bucket id" },
                    "amounts": { "type": "string", "description": "tokens=500,usd=2 or a JSON object (or use dimension + amount)" },
                    "dimension": { "type": "string", "description": "One dimension, with amount" },
                    "amount": { "type": "number", "description": "The amount for dimension" },
                    "class": { "type": "string", "description": "Optional consume class" },
                    "format": { "type": "string", "description": "text (default) or json" }
                }
            }
        },
        {
            "name": "claim-reservation",
            "description": "Claim reservations: a hold across several buckets (AllOf: every target; FirstOf: one), committed or released later (GET <host>/help/claims). action list (default): GET /claim-reservations, filtered by status (active, committed, released, cancelled) and bucket-id. get: one by claim-reservation-id. create: POST /claim-reservations with targets; a shortfall is isError and holds nothing. commit: POST /claim-reservations/:id/commit; without amounts everything held is booked; with amounts (per held bucket, per dimension, none above the hold) that much is booked and the rest of every hold released in the same transaction (ccqTargets); the answer gives what was booked per bucket (cgConsumed). A held bucket or dimension amounts leaves out is booked in full; 0 books nothing of it. buckette-core checks the amounts and refuses a bad body with nothing written (the reservation stays active). release: DELETE, nothing booked. isError when the reservation is not active (already committed or released) or not found.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "get", "create", "commit", "release"], "description": "Default list" },
                    "claim-reservation-id": { "type": "string", "description": "get, commit, release: the crId create answered" },
                    "amounts": { "type": "string", "description": "commit: what to book, <bucket>:<dim>=<n> comma-separated (one entry per bucket and dimension), a JSON object {\"<bucket>\": {\"<dim>\": n}}, or a JSON array of {ctBucketId, ctAmounts}. Omitted: everything held is booked" },
                    "targets": { "type": "string", "description": "create (required): what to hold, in the same forms as amounts" },
                    "strategy": { "type": "string", "enum": ["all-of", "first-of"], "description": "create: all-of (default) holds every target, first-of one of them" },
                    "pick": { "type": "string", "enum": ["in-order", "most-available", "round-robin"], "description": "create with first-of: how the target is chosen (default in-order)" },
                    "mode": { "type": "string", "enum": ["strict", "partial", "wait", "async"], "description": "create: default strict" },
                    "timeout": { "type": "number", "description": "create with mode wait: seconds to poll" },
                    "async-timeout": { "type": "number", "description": "create with mode async: seconds until the queued intent expires" },
                    "auto-consume": { "type": "string", "description": "create with mode async: true (default) holds once it fits; false only notifies" },
                    "class": { "type": "string", "description": "create: the consume class the hold is made as (clrrClass)" },
                    "transaction-id": { "type": "string", "description": "create: clrrTransactionId, unique per tenant for 7 days (a repeat is refused)" },
                    "metadata": { "type": "string", "description": "create: clrrMetadata, JSON or key=value,key=value" },
                    "nonce": { "type": "string", "description": "create: ask for a commit token under this nonce (clrrNonce)" },
                    "expires-in": { "type": "number", "description": "create: seconds until the commit token lapses (clrrExpiresAt; the hold itself is never released by a sweep)" },
                    "expires-at": { "type": "string", "description": "create: the same as an ISO-8601 time" },
                    "status": { "type": "string", "description": "list: active, committed, released or cancelled" },
                    "bucket-id": { "type": "string", "description": "list: only claim reservations touching this bucket" },
                    "limit": { "type": "number", "description": "list: page size (default 50, at most 200)" },
                    "offset": { "type": "number", "description": "list: pagination offset" },
                    "format": { "type": "string", "enum": ["text", "json"], "description": "json: buckette-core's answer as is" }
                }
            }
        },
        {
            "name": "verify-receipt",
            "description": "Check a signed usage receipt (from consume with a nonce, a claim, or a bucket.consumed / claim.granted event) against its tenant's public key, fetched without an API key from the core's receipt-public-key route (proof-public-key on an older core). Accepts payload versions 1 and 2 and says which; refuses a commit token. isError when it does not verify.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "receipt": { "type": "string", "description": "The receipt token" },
                    "nonce": { "type": "string", "description": "Optional. The nonce the receipt must carry" },
                    "core": { "type": "string", "description": "Optional. buckette-core base URL to fetch the key from (default the context's base URL)" },
                    "public-key": { "type": "string", "description": "Optional. The tenant's Ed25519 public key (base64url), to verify offline instead" }
                },
                "required": ["receipt"]
            }
        },
        {
            "name": "drain",
            "description": "DESTRUCTIVE: consume whatever is currently available (Partial mode) then freeze, over a bucket's whole subtree.",
            "inputSchema": {
                "type": "object",
                "properties": { "bucket-id": { "type": "string", "description": "Root bucket id" } }
            }
        },
        {
            "name": "list",
            "description": "Bucket ids across the tenant (optionally roots only), each with status and last-consumed time. The way to discover a bucket id to work with when nothing was handed to you.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": { "type": "string", "description": "Filter by bucket status, lowercase (active/frozen/depleted/archived)" },
                    "limit": { "type": "number", "description": "Max buckets to return (default 200)" },
                    "roots-only": { "type": "boolean", "description": "Only show buckets with no parent" }
                }
            }
        },
        {
            "name": "metadata",
            "description": "Get, merge into, or replace a bucket's metadata JSON. merge changes only the keys you give (null deletes a key, nested objects merge, arrays replace) in one atomic call; prefer it to change one key. set replaces the whole object, keys left out are removed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Target bucket id" },
                    "action": { "type": "string", "description": "get (default), merge or set" },
                    "metadata": { "type": "string", "description": "For action=merge: a JSON object patch (e.g. '{\"buckette/promised\":{\"usd\":5},\"old\":null}'). For action=set: the whole replacement metadata, as a JSON object string; keys left out are removed (e.g. '{}' to clear)" }
                }
            }
        },
        {
            "name": "limits",
            "description": "Get a bucket's per-dimension maximums, or set one dimension's max (raMaximum).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Target bucket id" },
                    "action": { "type": "string", "description": "get or set" },
                    "dimension": { "type": "string", "description": "For action=set: the dimension to update" },
                    "max": { "type": "number", "description": "For action=set: the new maximum" },
                    "clear": { "type": "boolean", "description": "For action=set: remove the cap instead of passing --max" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "dimension",
            "description": "Add a new dimension to an existing bucket, flip an existing dimension's mode, or set a MeteredOverage dimension's overage line and overrun limit (PATCH pbrAddDimensions / pbrDimensionMode / pbrOverageLimits / pbrOverrunLimits). Three modes: Locking (consumption refused at zero), Reporting (never refused, balance may go negative, no gate) and MeteredOverage (gated like Locking but at minus the overage line: consumption may take the balance below zero down to the line, and the part below zero is counted as overage; with no line it is never refused). For action=add, a name already on the bucket is rejected, never overwritten. For action=mode, promoting a negative (or over-cap) balance to Locking needs reset-current; demoting Locking to Reporting needs confirm-demote=true. For action=line, overage-limit sets the line, or 'none' removes it (unbounded), and overrun-limit sets raOverrunLimit (pbrOverrunLimits), or 'none' removes it; either or both. overrun-limit is the most one commit of a hold may book as overrun past the line (recorded as used, never deducted, so the balance stops at the line) instead of the commit being refused; it may also be given with mode=metered-overage on add and mode. Existing child buckets are never changed. Needs an admin-scoped key.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Target bucket id" },
                    "action": { "type": "string", "description": "add, mode, or line" },
                    "dimension": { "type": "string", "description": "The dimension's name (new, for add; existing, for mode and line)" },
                    "unit": { "type": "string", "description": "For action=add: the new dimension's raUnit display label" },
                    "current": { "type": "number", "description": "For action=add: starting raCurrent (default 0)" },
                    "max": { "type": "number", "description": "For action=add: raMaximum (omit for uncapped)" },
                    "mode": { "type": "string", "description": "locking, reporting or metered-overage -- default locking for add, required target for mode" },
                    "overage-limit": { "type": "string", "description": "With mode=metered-overage (add, mode) or for action=line: how far below zero consumption may go, a non-negative number, or 'none' for no line (never refused). For mode, left out keeps an existing line" },
                    "overrun-limit": { "type": "string", "description": "With mode=metered-overage (add, mode) or for action=line: raOverrunLimit, the most one commit of a hold may book as overrun past the line, a non-negative number, or 'none' to remove it (a commit past the line is then refused whole). For mode, left out keeps an existing limit" },
                    "reset-current": { "type": "number", "description": "For action=mode, promoting to locking: required if raCurrent is negative or exceeds raMaximum" },
                    "confirm-demote": { "type": "boolean", "description": "For action=mode, demoting to reporting: must be true" }
                },
                "required": ["action", "dimension"]
            }
        },
        {
            "name": "replenish",
            "description": "Credit a bucket now (POST /buckets/:id/replenish; ScopeRefill). By default the amounts are ADDED to the balance whatever the bucket's carryover says (repKeepBalance: true, as the Console does); the overflow policy still applies at raMaximum. keep-balance false follows the bucket's rcCarryover instead: under CarryoverNone that SETS the balance to the amount and discards what it held. Answers what was added, the balance after, and anything discarded or forgiven; isError when a named dimension is not on the bucket (buckette-core credits nothing for it).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "The bucket to credit (falls back to the pinned bucket)" },
                    "amounts": { "type": "string", "description": "What to credit per dimension, <dim>=<n>,... or a JSON object, every amount above 0 (or dimension with amount)" },
                    "dimension": { "type": "string", "description": "With amount: one dimension to credit" },
                    "amount": { "type": "number", "description": "With dimension: the amount, above 0" },
                    "keep-balance": { "type": "boolean", "description": "Default true: add to the balance. false: follow the bucket's carryover (under CarryoverNone the balance becomes the amount)" },
                    "source": { "type": "string", "description": "repSource: what kind of thing credited the bucket, e.g. stripe (default buckette-cli)" },
                    "transaction-id": { "type": "string", "description": "repTransactionId, for idempotency: a repeat adds nothing" },
                    "metadata": { "type": "string", "description": "repMetadata, kept on the bucket.replenished event: JSON or key=value,..." },
                    "format": { "type": "string", "enum": ["text", "json"], "description": "json: buckette-core's answer as is" }
                }
            }
        },
        {
            "name": "replenish-schedule",
            "description": "Set or delete a bucket's automatic replenishment schedule (PUT/DELETE .../replenish-config). After a set with a schedule, answers core's reading of it in words and its next run.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Target bucket id" },
                    "action": { "type": "string", "description": "set or delete" },
                    "amounts": { "type": "string", "description": "For action=set: JSON object of per-dimension replenish amounts, e.g. '{\"tokens\":100}'" },
                    "interval-secs": { "type": "number", "description": "For action=set: fire every N seconds, free-running. At most one schedule field" },
                    "every": { "type": "string", "description": "For action=set: a fixed step on a grid, a count and a unit s/m/h/d/w such as 6h; needs from" },
                    "from": { "type": "string", "description": "For action=set, with every: the grid's anchor, an RFC 3339 instant such as 2026-10-12T00:00:00Z" },
                    "daily-at": { "type": "string", "description": "For action=set: fire daily at HH:MM, UTC unless zone is given" },
                    "weekly": { "type": "string", "description": "For action=set: <weekday>@HH:MM such as mon@09:00; needs zone" },
                    "monthly": { "type": "string", "description": "For action=set: <day>@HH:MM, day 1 to 31 or last, such as 1@00:00; needs zone" },
                    "zone": { "type": "string", "description": "For action=set, with daily-at, weekly or monthly: UTC or an IANA zone name such as Europe/Paris" },
                    "carryover": { "type": "string", "description": "For action=set: none, limited, or unlimited (default unlimited)" },
                    "carryover-max": { "type": "string", "description": "For action=set, with carryover=limited: JSON object of per-dimension carryover caps" },
                    "overflow": { "type": "string", "description": "For action=set: discard (default) or reject" },
                    "envelope": { "type": "string", "description": "For action=set, with a schedule: subtree, children, or off (default off). The tree envelope: each scheduled refill is net of what the bucket's live descendants (subtree) or direct children (children) still hold, so the tree never totals more than the allowance after a refill" },
                    "reset-dimensions": { "type": "string", "description": "For action=set: comma-separated dimensions that start from zero at every scheduled run (a manual replenish resets none), whatever carryover says (rcResetDimensions, default none): a Reporting meter cleared each period" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "freeze",
            "description": "Stop a bucket's consumption and replenishment (PATCH pbrStatus=Frozen). A single bucket, not a subtree -- compare drain, which freezes a whole subtree but also consumes what's left first.",
            "inputSchema": {
                "type": "object",
                "properties": { "bucket-id": { "type": "string", "description": "Target bucket id" } }
            }
        },
        {
            "name": "unfreeze",
            "description": "Resume a frozen bucket's consumption and replenishment (PATCH pbrStatus=Active).",
            "inputSchema": {
                "type": "object",
                "properties": { "bucket-id": { "type": "string", "description": "Target bucket id" } }
            }
        },
        {
            "name": "archive",
            "description": "Mark a bucket archived (PATCH pbrStatus=Archived) -- stops consumption/replenishment like freeze, but signals the bucket is done rather than temporarily paused.",
            "inputSchema": {
                "type": "object",
                "properties": { "bucket-id": { "type": "string", "description": "Target bucket id" } }
            }
        },
        {
            "name": "delete",
            "description": "DESTRUCTIVE: mark a bucket (and its subtree) for deletion.",
            "inputSchema": {
                "type": "object",
                "properties": { "bucket-id": { "type": "string", "description": "Target bucket id" } }
            }
        },
        {
            "name": "threshold",
            "description": "Set or clear a bucket's warning/critical threshold alerts. set merges one dimension's spec into the bucket's existing per-dimension config (PUT replaces the whole map, so this reads first); delete clears every dimension's thresholds on the bucket at once -- there is no per-dimension delete.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Target bucket id" },
                    "action": { "type": "string", "description": "set or delete" },
                    "dimension": { "type": "string", "description": "For action=set: the dimension to configure" },
                    "warning-abs": { "type": "number", "description": "For action=set: absolute warning level (mutually exclusive with warning-pct)" },
                    "warning-pct": { "type": "number", "description": "For action=set: warning level as a percent of max (mutually exclusive with warning-abs)" },
                    "critical-abs": { "type": "number", "description": "For action=set: absolute critical level (mutually exclusive with critical-pct)" },
                    "critical-pct": { "type": "number", "description": "For action=set: critical level as a percent of max (mutually exclusive with critical-abs)" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "topup",
            "description": "A bucket's automatic top-up (GET <host>/help/topups): whenever a trigger dimension's available balance is at or below its level, buckette-core's scheduler moves the dose to the bucket from the source bucket, as a Strict transfer (the source's class floors hold, never into overage, capped at the bucket's maximum). action get (default; ScopeRead): the policy and its state (top-ups made, the last one, what moved in the cap's period, since when the source is short). set (ScopeAdmin): PUT the whole policy, replacing any previous one and restarting its bookkeeping; source-bucket-id, trigger and dose are required. remove (ScopeAdmin): no more top-ups (idempotent).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["get", "set", "remove"], "description": "Default get" },
                    "bucket-id": { "type": "string", "description": "The bucket that receives the top-ups (falls back to the pinned bucket)" },
                    "source-bucket-id": { "type": "string", "description": "set: the bucket the top-ups come from (usually the parent; not the bucket itself)" },
                    "trigger": { "type": "string", "description": "set: per dimension, the level at or below which a top-up is due: <dim>=<n> (an amount) or <dim>=<n>% (0-100 of the dimension's maximum, which it must have), comma-separated, e.g. tokens=100,requests=10%; or a JSON object of those" },
                    "dose": { "type": "string", "description": "set: what one top-up moves, <dim>=<n>,... or a JSON object, every amount above 0, every dimension on both buckets" },
                    "cap": { "type": "string", "description": "set: the most top-ups move per period, <dim>=<n>,... or a JSON object (needs cap-period-secs)" },
                    "cap-period-secs": { "type": "number", "description": "set: the cap's period in seconds (60 to a year), e.g. 86400" },
                    "class": { "type": "string", "description": "set: the consume class the moves are made as on the source (its floors protect the source); none or omitted for no class" },
                    "format": { "type": "string", "enum": ["text", "json"], "description": "json: buckette-core's answer as is" }
                }
            }
        },
        {
            "name": "depletion-warning",
            "description": "A bucket's projected-depletion warning (GET <host>/help/depletion-warning): at each scheduler tick buckette-core divides the bucket's consumption over a trailing window by the window, per dimension, and when that rate runs the available balance out more than the margin before the next scheduled refill it sends one bucket.depletion_projected webhook per run. action get (default; ScopeRead): the setting, the projection as it stands (next refill, then per dimension spent in the window: available, consumed, rate, empty_at, seconds before the refill, short = would warn; none without a schedule) and the run last warned for; 404 when the bucket has no setting. set (ScopeAdmin): PUT the setting, replacing any previous one; exactly one of margin-seconds and margin-share. remove (ScopeAdmin): no more warnings (idempotent).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["get", "set", "remove"], "description": "Default get" },
                    "bucket-id": { "type": "string", "description": "The bucket to watch (falls back to the pinned bucket)" },
                    "margin-seconds": { "type": "number", "description": "set: warn when the bucket would run out more than this many seconds before its next refill, 0 to 31622400 (not with margin-share)" },
                    "margin-share": { "type": "number", "description": "set: the margin as a share of the period ending at the next refill, at least 0 and below 1 (not with margin-seconds)" },
                    "window-seconds": { "type": "number", "description": "set: the trailing window the rate is measured over, 60 to 2678400; omitted: a tenth of the period, at least 300" },
                    "format": { "type": "string", "enum": ["text", "json"], "description": "json: buckette-core's answer as is" }
                }
            }
        },
        {
            "name": "webhooks",
            "description": "The tenant's webhooks (admin scope; GET <host>/help/webhooks). action list (default): id, name, address, state, destination status and events of each. create: needs url, whose host must be on the callback allowlist and which must be a verified destination; events is the whole list of names, omitted means every event about a bucket; a tenant holds a fixed number of webhooks, so ask the person where alerts should go first. edit: changes the name, the events or both of webhook-id and keeps everything else (id, address, secret, metadata, state, delivery log); what is not given stays as it is. The new list counts at once, and a retry still queued for an event taken off it is not sent. A name is never sent to the receiver. Do not edit the webhook of the hosted Slack, Discord and PagerDuty integrations.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "create", "edit"], "description": "Default list" },
                    "webhook-id": { "type": "string", "description": "edit: the webhook to change" },
                    "url": { "type": "string", "description": "create: the https address to deliver to" },
                    "name": { "type": "string", "description": "create, edit: what to call it, at most 200 characters" },
                    "clear-name": { "type": "boolean", "description": "edit: remove the name" },
                    "events": { "type": "string", "description": "create, edit: comma-separated event names, the whole list (GET <host>/help/events)" },
                    "all-events": { "type": "boolean", "description": "create, edit: every event about a bucket, instead of events" },
                    "format": { "type": "string", "enum": ["text", "json"], "description": "json: buckette-core's answer as is" }
                }
            }
        },
        {
            "name": "pacing-curve",
            "description": "A bucket's pacing curve (GET <host>/help/pacing-curves): the shape of its replenishment period, how much of the period's allowance should be spent by each instant of it. Linear (an even pace) unless one is set; the Console's pacing views and the projected-depletion warning follow it. It lives in the replenish config, so set needs a schedule (409 no_replenish_config otherwise), and replenish-schedule set leaves it as it is. action get (default; ScopeRead): the curve, normalised (every parameter present), and whether one is set. set (ScopeRefill): PUT the curve; shape linear sets it back. remove (ScopeRefill): back to linear (idempotent). A parameter out of its range, or for a shape that does not take it, is refused before any request.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["get", "set", "remove"], "description": "Default get" },
                    "bucket-id": { "type": "string", "description": "The bucket whose period it shapes (falls back to the pinned bucket)" },
                    "shape": { "type": "string", "enum": ["linear", "sigmoid", "front-loaded", "back-loaded"], "description": "set (required): sigmoid is slow, fastest at the midpoint, then slow; front-loaded spends early; back-loaded spends late" },
                    "midpoint": { "type": "number", "description": "set, sigmoid only: the share of the period at which spending is fastest, 0.05 to 0.95 (default 0.5)" },
                    "steepness": { "type": "number", "description": "set, sigmoid only: how concentrated the spending is around the midpoint, 1 to 40 (default 10)" },
                    "exponent": { "type": "number", "description": "set, front-loaded or back-loaded only: above 1 and at most 8 (default 2: at mid-period front-loaded has spent 75 %, back-loaded 25 %)" },
                    "format": { "type": "string", "enum": ["text", "json"], "description": "json: buckette-core's answer as is" }
                }
            }
        },
        {
            "name": "split",
            "description": "Split an allocation off a bucket into a new child bucket (POST .../split).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Parent bucket id" },
                    "allocation": { "type": "string", "description": "JSON object of per-dimension amounts to allocate to the child, e.g. '{\"tokens\":50}'" },
                    "metadata": { "type": "string", "description": "JSON object for the new child's metadata. Always include a title: '{\"buckette/bucket-title\":\"<what it is for>\"}' (ideally also \"buckette/labels\": array of strings)" },
                    "expires-at": { "type": "string", "description": "Optional ISO-8601 expiry for the child" },
                    "child-limit-mode": { "type": "string", "description": "cap (CapAtAllocation) or inherit (InheritParentMax)" },
                    "shrink-parent-max": { "type": "boolean", "description": "Also reduce the parent's own maximum by the allocation" }
                },
                "required": ["allocation"]
            }
        },
        {
            "name": "delegate",
            "description": "Create a new API key, optionally scoped to one bucket -- provisions a delegated credential (POST /api-keys). The key is shown once in the result and cannot be retrieved again.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Scope the new key to this bucket, or comma-separated buckets for several roots (omit for a tenant-wide key)" },
                    "name": { "type": "string", "description": "A label for the new key" },
                    "scopes": { "type": "string", "description": "Comma-separated: read,consume,refill,admin,bid (bid: an auction participant)" },
                    "expires-at": { "type": "string", "description": "Optional ISO-8601 expiry (mutually exclusive with expires-in-minutes)" },
                    "expires-in-minutes": { "type": "number", "description": "Optional expiry as a duration from now (mutually exclusive with expires-at)" },
                    "rate-limit-rpm": { "type": "number", "description": "Optional per-key rate limit" },
                    "rate-limit-burst": { "type": "number", "description": "Optional per-key burst limit" },
                    "link-url": { "type": "string", "description": "Optional http(s) page about the new key (its robot's or service's dashboard); the Console links the key's row to it" },
                    "link-label": { "type": "string", "description": "Optional text of that link (needs link-url)" }
                },
                "required": ["name", "scopes"]
            }
        },
        {
            "name": "history",
            "description": "A bucket's event log and/or replenishment history, most recent first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Target bucket id" },
                    "kind": { "type": "string", "description": "events, replenishments, or all (default)" },
                    "limit": { "type": "number", "description": "Max rows per kind (default 50)" },
                    "offset": { "type": "number", "description": "Pagination offset per kind (default 0)" },
                    "before": { "type": "string", "description": "With kind=events: an event cursor (erCursor); only events older than it. A full page ends with a line giving the next page's cursor" }
                }
            }
        },
        {
            "name": "periods",
            "description": "The per-period ledger. With bucket-id (and none of window-days/sort/dimension/include-open): that bucket's periods, open one first then closed newest first, per dimension (opening, closing, low, credited, consumed, shortfall exact, shortfall-unkeyed upper bound, discarded by cause; overage and forgiven on a MeteredOverage dimension; plus, when the bucket uses consume classes, consumed and shortfall per class and the unclassed remainder, as parts of those figures). With window-days, sort, dimension or include-open: the tenant-wide window summary, one row per bucket and dimension with own and subtree figures (sort=discarded ranks forfeited allowance, sort=shortfall unmet demand).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Per-bucket form: the bucket. Window form: narrows to this bucket and its descendants" },
                    "limit": { "type": "number", "description": "Per-bucket form: max periods. Window form: max rows (default 100, max 1000)" },
                    "before": { "type": "string", "description": "Per-bucket form: ISO-8601 instant, the next-page cursor printed as 'more: --before ...'" },
                    "subtree": { "type": "string", "description": "Per-bucket form: true to add to each of the bucket's periods the flows of every bucket under it (consumed, shortfall, credited, discarded...); balances are then left out" },
                    "window-days": { "type": "number", "description": "Window form: days back (default 7, clamped to 1..365 and to history retention)" },
                    "dimension": { "type": "string", "description": "Window form: keep one dimension" },
                    "sort": { "type": "string", "description": "Window form: credited, consumed, shortfall, shortfall_unkeyed, discarded (default), low, or subtree_credited/subtree_consumed/subtree_shortfall/subtree_shortfall_unkeyed/subtree_discarded" },
                    "include-open": { "type": "string", "description": "Window form: true (default) or false, whether open periods count" }
                }
            }
        },
        {
            "name": "breakdown",
            "description": "What a bucket consumed, grouped by the value one key had in each consume's caller metadata (crMetadata, or a commit's crqMetadata): spend per session, model or worktree (GET /buckets/:id/consume-breakdown, read scope). Per value: number of consumes and amounts per dimension; other sums the values past limit, unattributed the consumes without the key. The window is a period (periods-back, 0 the open one) or the last window-days days, not both. Read from the event log, so it starts no earlier than the history-retention cutoff.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "Target bucket id" },
                    "key": { "type": "string", "description": "Required. The metadata key to group by (session, model, worktree...)" },
                    "dimension": { "type": "string", "description": "Optional. Narrow every figure to this dimension and rank the values by it" },
                    "periods-back": { "type": "number", "description": "Optional. 0 (default) the open period, 1 the last closed one... Not with window-days" },
                    "window-days": { "type": "number", "description": "Optional. The last N days (1 to 366) instead of a period" },
                    "subtree": { "type": "string", "description": "Optional. true to add the consumes of the buckets under this one" },
                    "limit": { "type": "number", "description": "Optional. Values to list (default 50, max 500)" },
                    "format": { "type": "string", "description": "text (default) or json" }
                },
                "required": ["key"]
            }
        },
        {
            "name": "claim-value",
            "description": "Value against spend (GET /buckets/claim-value, read scope): what the value recorded on claims says about what was granted and what was refused over a window. Four sections: claims per outcome (granted, partial, refused, expired) with the unvalued apart; each value kind summed per outcome; per kind and dimension the amounts consumed and short ((unvalued) for claims with no value); the refused and expired claims ranked by value, top limit per kind, with their buckets and shortfall. Tenant-wide unless bucket-id narrows to a subtree (a pinned bucket_id is not used). A claim still pending or cancelled, or a claim reservation released unused, is not counted.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window-days": { "type": "number", "description": "Optional. Days back (default 7, 1 to 365, clamped to history retention)" },
                    "bucket-id": { "type": "string", "description": "Optional. Narrow to this bucket and the buckets under it" },
                    "limit": { "type": "number", "description": "Optional. Refused/expired claims listed per kind (default 20, max 200)" },
                    "format": { "type": "string", "description": "text (default) or json" }
                }
            }
        },
        {
            "name": "labels",
            "description": "The labels in use (the buckette/labels metadata array) with how many buckets carry each, most common first (GET /buckets/labels, read scope). The filters are those of the list of buckets: the labels counted are those of every bucket that listing would match, on any page, plus the ancestors or descendants with-parents/with-descendants add.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "q": { "type": "string", "description": "Optional. The text filter of GET /buckets" },
                    "status": { "type": "string", "description": "Optional. active, frozen, depleted or archived" },
                    "used-within-hours": { "type": "number", "description": "Optional. Only buckets consumed from in the last N hours (1 to 8760)" },
                    "unused-for-hours": { "type": "number", "description": "Optional. Only buckets not consumed from for N hours (1 to 8760)" },
                    "with-parents": { "type": "string", "description": "Optional. true to count the matched buckets' ancestors too" },
                    "with-descendants": { "type": "string", "description": "Optional. true to count the matched buckets' descendants too" },
                    "limit": { "type": "number", "description": "Optional. Labels to list (default 200, max 1000)" },
                    "format": { "type": "string", "description": "text (default) or json" }
                }
            }
        },
        {
            "name": "class-floors",
            "description": "Suggested consume-class floors for a bucket, from the closed periods of the per-period ledger, with a replay of the floors against that history (read-only). Per dimension and class: the suggested floor (null for the top class), the current one, the higher classes' demand per period, and the replay (refused_by_floor, shortfall_avoided, next to the ledger's actual figures); then proposed_class_config (the body PUT /buckets/:id/class-config takes; this tool never applies it) and the assumptions (demand is assumed spread evenly over each period; protection is statistical).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "The bucket (falls back to the pinned bucket_id)" },
                    "order": { "type": "string", "description": "Classes from highest utility to lowest, comma-separated; optional when the declared floors already rank them (else order_required)" },
                    "periods": { "type": "number", "description": "Closed periods to read (default 8, max 52)" },
                    "coverage": { "type": "number", "description": "Percentile of the higher classes' per-period demand the floor protects (default 90, 50 to 100)" },
                    "dimension": { "type": "string", "description": "Keep one dimension" }
                }
            }
        },
        {
            "name": "replenishment-dry-run",
            "description": "Dry-run a replenishment policy for one dimension of a bucket against its recorded periods (GET <host>/help/replenishment; read-only). Answers the per-period demand series (oldest first), the demand at the coverage, and up to three proposals (reset, carry_over, custom when amount, cap and carryover are given), each with its policy, a replay over the record (start, supplied, served, refused, periods refused, discarded, left) and its switch: the PATCH /buckets/:id and PUT /buckets/:id/replenish-config bodies to send in that order, or switch_blocked with the reason. This tool never applies a switch; buckette-cli replenishment-dry-run --apply <rule> --confirm <bucket-id> does.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket-id": { "type": "string", "description": "The bucket (falls back to the pinned bucket_id)" },
                    "dimension": { "type": "string", "description": "Required. The dimension to dry-run, usually a Reporting one" },
                    "period": { "type": "string", "enum": ["day", "week", "month", "schedule"], "description": "The grain (default: the recommended one)" },
                    "coverage": { "type": "number", "description": "Percentile of per-period demand the policy covers (50 to 100, default 100)" },
                    "periods": { "type": "number", "description": "Closed ledger rows to read (default 120, max 400)" },
                    "amount": { "type": "string", "description": "Custom policy: the dose (with cap and carryover)" },
                    "cap": { "type": "string", "description": "Custom policy: the maximum" },
                    "carryover": { "type": "string", "enum": ["none", "unlimited"], "description": "Custom policy: the carry-over rule" },
                    "uncensored-only": { "type": "string", "description": "true to drop periods whose mode was not reporting" },
                    "subtree": { "type": "string", "description": "true to add the demand of every live bucket under this one" }
                },
                "required": ["dimension"]
            }
        },
        {
            "name": "auction",
            "description": "A bucket's auction (specs: GET <host>/help/auctions). action get (default; ScopeBid or ScopeRead): configuration, next round, standing bids. set (owner, ScopeAdmin): PUT the configuration, the given fields laid over config (JSON) and over the current auction. Two kinds: quantity (default; a round on the schedule sells units, a new one needs unit, a schedule and price-unit) and bucket (sells the bucket itself, once, at closes-at, to the highest bid at or above the reserve; a new one needs kind bucket, closes-at or closes-in, award-expires-at and price-unit). Fields of the other kind are refused (unit, schedule, lot, class, award-expires-in are quantity-only; closes-at, award-expires-at bucket-only). For a bucket auction, get also answers the catalogue: the listed bucket's balances, status, replenishment and expiry now. remove: stop it, cancelling every standing bid. bids: the auction's bids (owner: all; participant: its own). rounds: cleared rounds, or one with round-id, each with one line per bid (outcome won/partial/outbid/below_reserve/min_fill_unmet/bucket_limit/payer_unavailable).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["get", "set", "remove", "bids", "rounds"], "description": "Default get" },
                    "bucket-id": { "type": "string", "description": "The auctioned bucket (falls back to the pinned bucket)" },
                    "kind": { "type": "string", "enum": ["quantity", "bucket"], "description": "set: quantity (default, or the current auction's kind) or bucket (sell the bucket itself once)" },
                    "closes-at": { "type": "string", "description": "set, bucket kind: ISO8601 close, when the bucket is sold (future, at most 30 days ahead)" },
                    "closes-in": { "type": "number", "description": "set, bucket kind: seconds from now until the close, instead of closes-at" },
                    "award-expires-at": { "type": "string", "description": "set, bucket kind: ISO8601 expiry of the sold bucket and the winner's key (after closes-at)" },
                    "unit": { "type": "string", "description": "set: the bundle a bid buys multiples of, <dim>=<n>,... or a JSON object" },
                    "interval-secs": { "type": "number", "description": "set: a round every N seconds" },
                    "daily-at": { "type": "string", "description": "set: a round daily at HH:MM UTC" },
                    "schedule": { "type": "string", "description": "set: any replenishment schedule as JSON, instead of interval-secs/daily-at" },
                    "price-unit": { "type": "string", "description": "set: what prices are in (for a funded auction, the payer's dimension)" },
                    "lot": { "type": "string", "description": "set: available (default) or a whole number of units per round" },
                    "reserve-price": { "type": "string", "description": "set: a bid below it never wins; none clears it" },
                    "pricing": { "type": "string", "enum": ["uniform", "pay_as_bid"] },
                    "funding": { "type": "string", "enum": ["unfunded", "funded"], "description": "set: funded spends prices from each bid's payer bucket" },
                    "award-expires-in": { "type": "number", "description": "set, quantity kind: an award bucket expires this many seconds after its round (60 to 86400, default 3600)" },
                    "key-scopes": { "type": "string", "description": "set: the award key's scopes, comma-separated (default consume; never bid)" },
                    "class": { "type": "string", "description": "set: the consume class the lot is taken as (its floors stay); none clears it" },
                    "config": { "type": "string", "description": "set: a whole or partial AuctionConfig as JSON, under the other fields" },
                    "status": { "type": "string", "description": "bids: standing, filled, cancelled or expired" },
                    "round-id": { "type": "string", "description": "rounds: one round" },
                    "limit": { "type": "number" },
                    "offset": { "type": "number" },
                    "format": { "type": "string", "enum": ["text", "json"], "description": "json: buckette-core's answer as is" }
                }
            }
        },
        {
            "name": "bid",
            "description": "Bids on bucket auctions (a key with ScopeBid). action list (default): this key's bids across auctions (an admin key: every bid of its tenant), filter by status and bucket-id. place: POST a bid on bucket-id's auction, units in all at price per unit (min-units: smallest fill per round; payer-bucket-id required on a funded auction, where price x units is held as escrow; an escrow_shortfall refusal means the payer cannot hold it). On a bucket auction (auction get says kind bucket) omit units and min-units: price is for the bucket, and the bid stands until the auction closes unless it says earlier; change may then change only the price. get, change (price, units as the new total, min-units; from the next round), cancel (releases the escrow): by bid-id. key: collect the award key of a bid that won, once; the secret is in this answer only, so store it and spend the award bucket with it. Rounds are cleared by the server's scheduler, not by a call.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "place", "get", "change", "cancel", "key"], "description": "Default list" },
                    "bucket-id": { "type": "string", "description": "place: the auctioned bucket (falls back to the pinned bucket). list: filter (explicit only)" },
                    "bid-id": { "type": "string", "description": "get, change, cancel, key: the bid's id" },
                    "units": { "type": "number", "description": "place: units in all (required on a quantity auction, omitted on a bucket auction); change: the new total" },
                    "price": { "type": "number", "description": "place/change: per unit, in the auction's price unit" },
                    "min-units": { "type": "number", "description": "place/change: smallest fill accepted in one round (0 any, units all-or-nothing)" },
                    "expires-in": { "type": "number", "description": "place: seconds until the bid lapses (quantity: at most and by default 86400; bucket: at most and by default until the close)" },
                    "expires-at": { "type": "string", "description": "place: ISO8601 expiry instead of expires-in" },
                    "payer-bucket-id": { "type": "string", "description": "place on a funded auction: the bucket the price is held and spent from" },
                    "metadata": { "type": "string", "description": "place: JSON or k=v,k=v, kept on the bid" },
                    "callback-url": { "type": "string", "description": "place: one-shot callback for this bid's won/outbid/cancelled/expired (tenant callback allowlist applies)" },
                    "callback-secret": { "type": "string" },
                    "callback-metadata": { "type": "string", "description": "JSON echoed on each callback" },
                    "status": { "type": "string", "description": "list: standing, filled, cancelled or expired" },
                    "limit": { "type": "number", "description": "list: at most 200, default 50" },
                    "offset": { "type": "number" },
                    "format": { "type": "string", "enum": ["text", "json"], "description": "json: buckette-core's answer as is" }
                }
            }
        },
        {
            "name": "pack",
            "description": "Packing assistant, a dry run (read-only: debits, holds and writes nothing). Given candidate claims, each with a value, reads the current balances and holds of the buckets they target and answers which claims to submit so the set fits and is worth the most under a goal, explaining each claim left out. A value is a number or an object of utility kind -> number; an absent value means unvalued (not zero) and is left out of the comparison. The plan is stale as soon as anything else consumes or reserves on those buckets.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "candidates": { "type": "array", "description": "Candidate claims: each {\"id\", \"value\", \"claim\": <POST /claims body>} or the claim's fields (clrTargets, clrStrategy, ...) inline next to id and value", "items": { "type": "object" } },
                    "goal": { "type": "string", "description": "One utility kind, a JSON object of kind -> weight (a weighted sum), or 'order:kind1,kind2,...' (maximise the first kind, break ties on the next; a missing kind counts 0). The two forms are never mixed. Optional when every value names the same single kind" },
                    "unvalued": { "type": "string", "description": "exclude (default): unvalued claims are not in the plan; first: assume they are submitted first, in order, and pack what they leave" },
                    "format": { "type": "string", "description": "text (default) or json (with each chosen claim's body to submit under \"submit\")" },
                    "node-limit": { "type": "number", "description": "Search nodes before returning the best set found with its bound (default 200000)" }
                },
                "required": ["candidates"]
            }
        },
        {
            "name": "attribution",
            "description": "A tenant's attribution maps: tables of rates that turn bucket figures (tokens, requests...) into another unit such as EUR, stored in control-plane. list: the maps. show: one map's rules, numbered. apply: price the tenant's figures over a window with a map (read-only, stores nothing), grouped by a projection, e.g. 'what did this cost in EUR this week, per project' is action=apply, map=<name>, window-days=7, projection=metadata:project. Needs a control-plane key (cpk_..., not a tenant's bk_ key) from the config context (`config pin --control-plane-key`) or the control-plane-key argument. A figure no rule prices is listed as not priced, never counted as zero.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "description": "list, show or apply" },
                    "map": { "type": "string", "description": "For show and apply: the map's id or exact name (see list)" },
                    "tenant": { "type": "string", "description": "Which tenant: control-plane's tenant id, the core tenant id or the tenant's name. Default: the context's control_plane_tenant, else its core tenant_id, else the account's only tenant" },
                    "deleted": { "type": "boolean", "description": "For list: the deleted maps instead of the live ones" },
                    "window-days": { "type": "number", "description": "For apply: days back, 1..365 (default 7; core clamps to history retention)" },
                    "granularity": { "type": "string", "description": "For apply: total (default, one amount per group), day, week or month (a series; at most 50 matched buckets, measure consumed or credited only)" },
                    "measure": { "type": "string", "description": "For apply: consumed (default), credited, shortfall or discarded" },
                    "projection": { "type": "string", "description": "For apply: how to group. metadata:<key> (e.g. metadata:project), label-prefix:<prefix> (e.g. label-prefix:model:), class (total only), bucket, rule, or none (default: one group 'all')" },
                    "predicate": { "type": "string", "description": "For apply: which buckets, a JSON array of Monitors clauses (any one matches), e.g. '[{\"tag\":\"ByMetadata\",\"contents\":[\"project\",\"x\"]}]'. Default: every bucket" },
                    "as-of": { "type": "string", "description": "For apply with granularity total: the YYYY-MM-DD day whose rules price the window (default: its last day)" },
                    "format": { "type": "string", "description": "text (default) or json (control-plane's answer as is)" },
                    "control-plane-url": { "type": "string", "description": "Override the context's control-plane base URL" },
                    "control-plane-key": { "type": "string", "description": "Override the context's control-plane API key (cpk_...)" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "columns",
            "description": "Column families: one figure (consumed over a window, a balance now, pending claims...) in one unit (a dimension, or an attribution map's target such as EUR), folded with one monoid (sum, count, min, max, mean) into named columns that may overlap: subtrees of the bucket tree, chosen buckets, a predicate, every bucket ('/'). Evaluated by control-plane, never locally. list: the saved families (Columns widgets of the tenant's monitors). propose: candidate subtree columns from the bucket tree (reads buckette-core's tree index with the tenant's bk_ key; with write=<file> and dimension or map, writes a starter definition). evaluate: the table, for definition=<file or the JSON object> or widget=<id, title or family name>. export: a saved widget's CSV (format=csv, default) or JSON twin (format=json), returned as text or written to out=<file or directory>. E.g. 'spend by team subtree this month, in EUR' is propose with write=f.json, map=<EUR map>, window-days=30, then evaluate with definition=f.json. list, evaluate and export need a control-plane key (cpk_...). An empty cell (-) means no member had a figure, which is not zero; unpriced quantities are listed beside the value, never counted as zero.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "description": "list, propose, evaluate or export" },
                    "widget": { "type": "string", "description": "For evaluate and export: a saved Columns widget's id, title or family name (see list)" },
                    "monitor": { "type": "string", "description": "For list, evaluate and export: narrow to one monitor (id or name); with a widget id, skips the lookup" },
                    "definition": { "type": "string", "description": "For evaluate: a column family as a JSON object (or a path to a file holding one): {name, figure: {source: ledger|balance|buckets|pending, measure}, unit: {dimension}|{map}, monoid, scope: {root}, axis: {granularity: total|day|week|month, windowDays}, columns: [{label, members: {all: true}|{subtree: id}|{buckets: [ids], withDescendants}|{match: [clauses]}|{each: {metadata: key}|{labelPrefix: p}|{class: true}}}]}. See help topic columns" },
                    "scope-root": { "type": "string", "description": "For propose: only the subtree under this bucket" },
                    "leaves": { "type": "boolean", "description": "For propose: also list the leaf buckets" },
                    "write": { "type": "string", "description": "For propose: write a starter definition with the preselected (or picked) columns to this file" },
                    "pick": { "type": "string", "description": "For propose with write: comma-separated labels or bucket ids of the proposals to keep, or all (default: the preselected ones)" },
                    "dimension": { "type": "string", "description": "For propose with write: the family's unit, a dimension" },
                    "map": { "type": "string", "description": "For propose with write: the family's unit, an attribution map's id or name" },
                    "name": { "type": "string", "description": "For propose with write: the family's name" },
                    "measure": { "type": "string", "description": "For propose with write: the ledger measure (default consumed)" },
                    "window-days": { "type": "number", "description": "For propose with write: the window (default 30)" },
                    "granularity": { "type": "string", "description": "For propose with write: total (default), day, week or month" },
                    "out": { "type": "string", "description": "For export: write to this file, or into this directory under the server's filename" },
                    "tenant": { "type": "string", "description": "Which tenant: control-plane's tenant id, the core tenant id or the tenant's name. Default: the context's control_plane_tenant, else its core tenant_id, else the account's only tenant" },
                    "format": { "type": "string", "description": "For list, propose and evaluate: text (default) or json. For export: csv (default) or json" },
                    "control-plane-url": { "type": "string", "description": "Override the context's control-plane base URL" },
                    "control-plane-key": { "type": "string", "description": "Override the context's control-plane API key (cpk_...)" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "listen",
            "description": "Start draining a notifier-fleet channel in the background (long-polling by default, or SSE with sse:true). Returns immediately; each event then arrives as a notifications/message log notification, not as a tool result. Calling again while already listening is a no-op.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel-id": { "type": "string", "description": "Existing channel to poll (falls back to a pinned one)" },
                    "channel-token": { "type": "string", "description": "That channel's poll bearer token" },
                    "notifier-url": { "type": "string", "description": "Notifier base URL (default http://localhost:8095)" },
                    "acquire": { "type": "boolean", "description": "Create a fresh channel on notifier-url first, then pin and poll it. Needs the notifier's admin secret (admin-secret); with a hosted tenant, create the channel in the Console (Firehose) and pass channel-id and channel-token instead" },
                    "metadata": { "type": "string", "description": "For acquire: optional JSON object stored on the new channel" },
                    "kind": { "type": "string", "description": "For acquire: channel kind, 'none' (default) or 'buckette' ('budgetz', its name before 2026-10-05, is still accepted)" },
                    "admin-secret": { "type": "string", "description": "For acquire: the notifier's admin secret, sent as X-Notifier-Admin-Secret (its operator has it)" },
                    "path": { "type": "string", "description": "Config file to read/write the pinned channel from" },
                    "sse": { "type": "boolean", "description": "Use the SSE transport (one held-open connection) instead of long-polling" }
                }
            }
        },
        {
            "name": "help",
            "description": "This tool's own documentation (index, or one topic).",
            "inputSchema": {
                "type": "object",
                "properties": { "topic": { "type": "string", "description": "Omit for the index" } }
            }
        }
    ])
}

fn text_result(text: String, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

fn call_tool(
    params: &Value,
    defaults: &HashMap<String, String>,
    listening: &Arc<Mutex<bool>>,
) -> Result<Value, CliError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::Usage("tools/call missing name".into()))?;
    let arguments = params
        .get("arguments")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut flags = defaults.clone();
    flags.extend(to_flags(&arguments));

    match name {
        "help" => Ok(text_result(commands::help::text(&flags)?, false)),
        "status" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::status::text(&client, &flags, bucket_id)?, false))
        }
        "tree" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::tree::text(&client, &flags, bucket_id)?, false))
        }
        "drain" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::drain::text(&client, &flags, bucket_id)?, false))
        }
        "list" => {
            let (client, _bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::list::text(&client, &flags)?, false))
        }
        "metadata" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            let text = match flags.get("action").map(String::as_str).unwrap_or("get") {
                "set" => commands::metadata::set_text(&client, &flags, &bucket_id)?,
                "merge" => commands::metadata::merge_text(&client, &flags, &bucket_id)?,
                "get" => commands::metadata::get_text(&client, &flags, &bucket_id)?,
                other => return Err(CliError::Usage(format!("unknown metadata action '{other}' (one of: get, set, merge)"))),
            };
            Ok(text_result(text, false))
        }
        "limits" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::limits::text(&client, &flags, bucket_id)?, false))
        }
        "dimension" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::dimension::text(&client, &flags, bucket_id)?, false))
        }
        "replenish" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            let answer = commands::replenish::execute(&client, &flags, bucket_id)?;
            let text = commands::reservations::render(&answer, &flags)?;
            Ok(match answer.refused {
                Some(why) => text_result(format!("{text}\n{why}"), true),
                None => text_result(text, false),
            })
        }
        "replenish-schedule" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::replenish_schedule::text(&client, &flags, bucket_id)?, false))
        }
        "freeze" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::freeze::set_status_text(&client, &flags, bucket_id, "Frozen")?, false))
        }
        "unfreeze" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::freeze::set_status_text(&client, &flags, bucket_id, "Active")?, false))
        }
        "archive" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::freeze::set_status_text(&client, &flags, bucket_id, "Archived")?, false))
        }
        "delete" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::delete::text(&client, &flags, bucket_id)?, false))
        }
        "threshold" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            let text = match flags.get("action").map(String::as_str) {
                Some("set") => commands::threshold::set_text(&client, &flags, &bucket_id)?,
                Some("delete") => commands::threshold::delete_text(&client, &flags, &bucket_id)?,
                Some(other) => return Err(CliError::Usage(format!("unknown threshold action '{other}' (one of: set, delete)"))),
                None => return Err(CliError::Usage("threshold needs --action (one of: set, delete)".into())),
            };
            Ok(text_result(text, false))
        }
        "topup" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            let answer = commands::topup::execute(&client, &flags, bucket_id)?;
            Ok(text_result(commands::reservations::render(&answer, &flags)?, false))
        }
        "depletion-warning" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            let answer = commands::depletion_warning::execute(&client, &flags, bucket_id)?;
            Ok(text_result(commands::reservations::render(&answer, &flags)?, false))
        }
        "webhooks" => {
            // Not offered in the tool's schema: a model must not be able to
            // have a file of this machine read and sent.
            if flags.contains_key("secret-file") {
                return Err(CliError::Usage("secret-file is not available over MCP; run `buckette-cli webhooks create --secret-file` instead".into()));
            }
            let (client, _) = budgetz_client(&flags)?;
            let answer = commands::webhooks::execute(&client, &flags)?;
            Ok(text_result(commands::reservations::render(&answer, &flags)?, false))
        }
        "pacing-curve" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            let answer = commands::pacing_curve::execute(&client, &flags, bucket_id)?;
            Ok(text_result(commands::reservations::render(&answer, &flags)?, false))
        }
        "split" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            let (id, resp) = commands::split::execute(&client, &flags, bucket_id)?;
            Ok(text_result(commands::split::format_result(&id, &resp), false))
        }
        "delegate" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            let resp = commands::delegate::execute(&client, &flags, bucket_id)?;
            Ok(text_result(commands::delegate::format_result(&resp), false))
        }
        "history" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::history::text(&client, &flags, bucket_id)?, false))
        }
        "breakdown" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            let answer = commands::breakdown::execute(&client, &flags, bucket_id)?;
            Ok(text_result(commands::breakdown::render(&answer, &flags)?, false))
        }
        "claim-value" => {
            let (client, _) = budgetz_client(&flags)?;
            let answer = commands::claim_value::execute(&client, &flags)?;
            Ok(text_result(commands::breakdown::render(&answer, &flags)?, false))
        }
        "labels" => {
            let (client, _) = budgetz_client(&flags)?;
            let answer = commands::labels::execute(&client, &flags)?;
            Ok(text_result(commands::breakdown::render(&answer, &flags)?, false))
        }
        "periods" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::periods::text(&client, &flags, bucket_id)?, false))
        }
        "class-floors" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::class_floors::execute(&client, &flags, bucket_id, false)?, false))
        }
        "replenishment-dry-run" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::replenishment_dry_run::execute(&client, &flags, bucket_id, false)?, false))
        }
        "create" => {
            // A pinned bucket is never the parent: only parent-id names one.
            let (client, _bucket_id) = budgetz_client(&flags)?;
            let answer = commands::create::execute(&client, &flags)?;
            Ok(text_result(commands::reservations::render(&answer, &flags)?, false))
        }
        "consume" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            let (id, outcome, metadata) = commands::consume::execute(&client, &flags, bucket_id)?;
            let mut text = commands::consume::format_outcome(&id, &outcome);
            if !metadata.is_null() {
                text.push_str(&format!("\n  metadata sent: {metadata}"));
            }
            let is_shortfall = commands::consume::check_shortfall(&id, &outcome).is_err();
            Ok(text_result(text, is_shortfall))
        }
        "reserve" | "reservations" | "commit" | "release" | "refresh" | "grow" | "check" | "eta" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            match commands::reservations::execute(name, &client, &flags, bucket_id) {
                Ok(answer) => {
                    let text = commands::reservations::render(&answer, &flags)?;
                    Ok(text_result(text, answer.refused.is_some()))
                }
                // Already settled, expired or unknown: an answer the agent
                // acts on (stop retrying), not a failed call.
                Err(CliError::NotActive(why)) => Ok(text_result(why, true)),
                Err(e) => Err(e),
            }
        }
        "claim-reservation" => {
            let (client, _bucket_id) = budgetz_client(&flags)?;
            match commands::claim_reservations::execute(&client, &flags) {
                Ok(answer) => {
                    let text = commands::reservations::render(&answer, &flags)?;
                    Ok(text_result(text, answer.refused.is_some()))
                }
                Err(CliError::NotActive(why)) => Ok(text_result(why, true)),
                Err(e) => Err(e),
            }
        }
        "auction" | "bid" => {
            let (client, bucket_id) = budgetz_client(&flags)?;
            let answer = commands::auction::execute(name, &client, &flags, bucket_id)?;
            Ok(text_result(commands::reservations::render(&answer, &flags)?, false))
        }
        "pack" => {
            let (client, _bucket_id) = budgetz_client(&flags)?;
            Ok(text_result(commands::pack::text(&client, &flags)?, false))
        }
        "attribution" => Ok(text_result(commands::attribution::text(&flags)?, false)),
        "columns" => Ok(text_result(commands::columns::text(&flags)?, false)),
        // A receipt that does not verify is an answer, not a failed call.
        "verify-receipt" => match commands::receipt::text(&flags) {
            Ok(text) => Ok(text_result(text, false)),
            Err(CliError::Invalid(why)) => Ok(text_result(format!("receipt does not verify: {why}"), true)),
            Err(e) => Err(e),
        },
        "listen" => Ok(text_result(start_listen(&flags, listening)?, false)),
        other => Err(CliError::Usage(format!("unknown tool '{other}'"))),
    }
}

/// MCP tool arguments arrive as a JSON object; every command function in
/// `commands::*` takes the CLI's own `HashMap<String, String>` flag shape.
/// Stringifying here — rather than teaching each command function a second,
/// typed-JSON calling convention — is what lets every tool above reuse the
/// exact same `args::value`-based parsing the plain CLI already has.
fn to_flags(arguments: &Map<String, Value>) -> HashMap<String, String> {
    arguments
        .iter()
        .filter_map(|(k, v)| {
            let s = match v {
                Value::Null => return None,
                Value::String(s) => s.clone(),
                Value::Bool(b) => b.to_string(),
                Value::Number(n) => n.to_string(),
                other => serde_json::to_string(other).unwrap_or_default(),
            };
            Some((k.clone(), s))
        })
        .collect()
}

fn budgetz_client(flags: &HashMap<String, String>) -> Result<(Client, Option<String>), CliError> {
    let resolved = config::resolve(flags)?;
    Ok((Client::new(resolved.base_url, resolved.api_key), resolved.bucket_id))
}

/// One channel per `mcp` server process, the direction most likely
/// useful
/// (persist-for-reattachment over the notifier's channel state, same as
/// the plain `listen` command) — a second `listen` call while one is
/// already running just confirms rather than starting a second poller.
fn start_listen(flags: &HashMap<String, String>, listening: &Arc<Mutex<bool>>) -> Result<String, CliError> {
    {
        let mut guard = listening.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            return Ok(
                "already listening (one channel per mcp server process); events keep arriving as \
                 notifications/message"
                    .to_string(),
            );
        }
        *guard = true;
    }

    let resolved = commands::listen::resolve_or_acquire(flags)?;
    let sse = flags.contains_key("sse");
    let summary = format!(
        "listening on channel {} ({}, transport={}) — events will arrive as notifications/message log notifications",
        resolved.channel_id,
        resolved.notifier_base_url,
        if sse { "sse" } else { "poll" }
    );
    let logger = format!("budgetz-listen:{}", resolved.channel_id);
    let listening = Arc::clone(listening);
    std::thread::spawn(move || {
        if let Err(e) = commands::listen::stream_forever(&resolved, sse, move |event| {
            send_log_notification(&logger, event);
        }) {
            eprintln!("mcp: listen stopped: {e}");
            *listening.lock().unwrap_or_else(|e| e.into_inner()) = false;
        }
    });
    Ok(summary)
}
