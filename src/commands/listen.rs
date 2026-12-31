use crate::args;
use crate::config;
use crate::error::CliError;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// `listen` — the CLI-native version of a shell polling
/// loop:
/// drain a notifier-fleet channel, print each delivered event as one JSON
/// line on stdout (or, with `--exec`, run a command per event instead).
/// Runs until Ctrl-C or a fatal auth error.
///
/// `--sse yes` switches the transport from long-polling (`poll_forever`,
/// the default) to `GET .../sse` (`stream_sse_forever`) — same channel,
/// same token, same event shape, just pushed over one held-open connection
/// instead of drained by repeated round trips. Feedback-driven (someone
/// wanting to wake a process on a bucket replenishment with less polling
/// overhead); the notifier already served this endpoint for browser
/// `EventSource` use before this CLI had
/// a client for it.
pub fn run(args: &HashMap<String, String>) -> Result<(), CliError> {
    let resolved = resolve_or_acquire(args)?;
    let sse = args.contains_key("sse");
    eprintln!(
        "==> {} {} on channel {} (Ctrl-C to stop)",
        if sse { "streaming (SSE)" } else { "long-polling" },
        resolved.notifier_base_url,
        resolved.channel_id
    );
    match args::value(args, "exec") {
        Some(cmd) => {
            let concurrency = parse_concurrency(args)?;
            let exec = ExecSink::spawn(cmd.to_string(), concurrency);
            stream_forever(&resolved, sse, move |event| exec.dispatch(event))
        }
        None => stream_forever(&resolved, sse, |event| println!("{event}")),
    }
}

/// Picks the transport and drains `resolved`'s channel forever — the one
/// entry point both the plain `listen` command and the MCP `listen` tool
/// (`commands::mcp::start_listen`) call, so the two stay behaviorally
/// identical rather than one silently missing a transport the other has.
pub fn stream_forever(
    resolved: &config::ResolvedNotifier,
    sse: bool,
    on_event: impl Fn(Value) + Send + 'static,
) -> Result<(), CliError> {
    if sse {
        stream_sse_forever(resolved, on_event)
    } else {
        poll_forever(resolved, on_event)
    }
}

fn parse_concurrency(args: &HashMap<String, String>) -> Result<usize, CliError> {
    match args::value(args, "concurrency") {
        Some(raw) => {
            let n: usize = raw
                .parse()
                .map_err(|_| CliError::Usage("--concurrency must be a positive whole number".into()))?;
            if n == 0 {
                return Err(CliError::Usage("--concurrency must be at least 1".into()));
            }
            Ok(n)
        }
        None => Ok(1),
    }
}

/// `--exec`'s dispatcher: a fixed-size pool of worker threads pulling
/// events off one shared `mpsc::Receiver`, so at most `concurrency`
/// `--exec` commands ever run at once regardless of how fast events
/// arrive — the rest just queue, rather than needing their own
/// backpressure on the poll/SSE loop above. Defaulting to 1 means "one
/// command at a time, in delivery order" unless the caller opts into more.
struct ExecSink {
    sender: mpsc::Sender<Value>,
}

impl ExecSink {
    fn spawn(cmd: String, concurrency: usize) -> Self {
        let (sender, receiver) = mpsc::channel::<Value>();
        let receiver = Arc::new(Mutex::new(receiver));
        for _ in 0..concurrency {
            let receiver = Arc::clone(&receiver);
            let cmd = cmd.clone();
            std::thread::spawn(move || loop {
                let next = receiver.lock().unwrap_or_else(|e| e.into_inner()).recv();
                match next {
                    Ok(event) => run_exec(&cmd, &event),
                    Err(_) => return, // every Sender dropped: process is exiting
                }
            });
        }
        Self { sender }
    }

    fn dispatch(&self, event: Value) {
        // The receiving end only goes away when this process is exiting
        // (workers never return otherwise), so a failed send here has
        // nothing useful left to report.
        let _ = self.sender.send(event);
    }
}

/// The variable `--exec` commands read the event from.
const EVENT_ENV: &str = "BUCKETTE_EVENT";

/// The name `EVENT_ENV` had before the rebrand. The CLI writes this one
/// rather than reading it, so "the old name still works" means the child
/// gets the same payload under both names: a script written against the
/// old one keeps running unchanged.
const LEGACY_EVENT_ENV: &str = "BUDGETZ_EVENT"; // rebrand:keep

/// Runs `cmd` via `sh -c` for one event: the compact JSON is both set as
/// `BUCKETTE_EVENT` (for a simple `--exec 'echo "$BUCKETTE_EVENT" | ...'`;
/// also under its pre-rebrand name, see `LEGACY_EVENT_ENV`)
/// and written to the child's stdin followed by a newline (for a command
/// that would rather read a stream, e.g. piping into `jq`). Errors and a
/// non-zero exit are logged to stderr and otherwise swallowed — one bad
/// event's command must not take down the listen loop or the other
/// workers.
fn run_exec(cmd: &str, event: &Value) {
    let payload = event.to_string();
    let mut child = match Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .env(EVENT_ENV, &payload)
        .env(LEGACY_EVENT_ENV, &payload)
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("warning: --exec failed to spawn '{cmd}': {e}");
            return;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{payload}");
    }
    match child.wait() {
        Ok(status) if !status.success() => {
            eprintln!("warning: --exec command exited with {status}: {cmd}");
        }
        Err(e) => eprintln!("warning: --exec failed to wait on '{cmd}': {e}"),
        Ok(_) => {}
    }
}

/// Shared by the plain `listen` command and the MCP `listen` tool
/// (`commands::mcp`): resolves an already-pinned/explicit channel, or —
/// with `--acquire` — creates a fresh one directly against `--notifier-url`
/// and pins it before returning. Control-plane's own Acquire endpoint
/// doesn't exist yet, so `--acquire`
/// talks to the notifier directly,
/// not through control-plane.
pub fn resolve_or_acquire(args: &HashMap<String, String>) -> Result<config::ResolvedNotifier, CliError> {
    if args.contains_key("acquire") {
        acquire(args)
    } else {
        config::resolve_notifier(args)
    }
}

/// The channel kind `--acquire` asks the notifier for. The second kind is
/// `buckette` since 2026-10-05; `budgetz`, its name before, is still accepted
/// and is sent as typed, because a notifier built before the rename knows
/// only that spelling (a current one reads both).
fn channel_kind(raw: Option<&str>) -> Result<&str, CliError> {
    match raw.unwrap_or("none") {
        kind @ ("none" | "buckette" | "budgetz") => Ok(kind), // rebrand:keep
        other => Err(CliError::Usage(format!(
            "--kind must be 'none' or 'buckette', got '{other}'"
        ))),
    }
}

fn acquire(args: &HashMap<String, String>) -> Result<config::ResolvedNotifier, CliError> {
    let notifier_base_url = args::value(args, "notifier-url")
        .unwrap_or("http://localhost:8095")
        .trim_end_matches('/')
        .to_string();
    let metadata: Value = match args::value(args, "metadata") {
        Some(raw) => serde_json::from_str(raw)
            .map_err(|e| CliError::Usage(format!("--metadata must be valid JSON: {e}")))?,
        None => Value::Null,
    };
    let kind = channel_kind(args::value(args, "kind"))?;

    let body = json!({ "ccrqMetadata": metadata, "ccrqKind": kind });
    let mut req = ureq::post(&format!("{notifier_base_url}/channels"));
    if let Some(secret) = args::value(args, "admin-secret") {
        req = req.set("X-Notifier-Admin-Secret", secret);
    }
    let resp: Value = req
        .send_json(body)
        .map_err(|e| CliError::Api(format!("creating channel on {notifier_base_url}: {e}")))?
        .into_json()
        .map_err(|e| CliError::Api(format!("bad JSON response creating channel: {e}")))?;

    let channel_id = resp
        .get("ccrChannelId")
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::Api(format!("channel-create response missing ccrChannelId: {resp}")))?
        .to_string();
    let token = resp
        .get("ccrToken")
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::Api(format!("channel-create response missing ccrToken: {resp}")))?
        .to_string();

    let (path, context) = config::save_notifier_channel(args, &channel_id, &token, &notifier_base_url)?;
    eprintln!(
        "==> created channel {channel_id} on {notifier_base_url}, pinned to {} of {path:?}",
        config::context_label(context.as_deref())
    );

    Ok(config::ResolvedNotifier {
        channel_id,
        token,
        notifier_base_url,
    })
}

/// Long-polls `resolved`'s channel forever, invoking `on_event` once per
/// delivered event — a timed-out poll (`prEvent: null`) is swallowed and
/// re-polled immediately, not passed through. Returns only on a fatal 401
/// (the channel token was rejected — deleted channel, or a wrong token);
/// any other error is logged to stderr and retried after a short backoff,
/// since this is meant to run unattended for as long as the process does.
fn poll_forever(
    resolved: &config::ResolvedNotifier,
    on_event: impl Fn(Value) + Send + 'static,
) -> Result<(), CliError> {
    let poll_url = format!(
        "{}/ch/{}/poll?maxWaitSecs=30",
        resolved.notifier_base_url.trim_end_matches('/'),
        resolved.channel_id
    );
    let auth = format!("Bearer {}", resolved.token);
    loop {
        match ureq::get(&poll_url).set("Authorization", &auth).call() {
            Ok(r) => {
                let body: Value = r
                    .into_json()
                    .map_err(|e| CliError::Api(format!("bad JSON from poll: {e}")))?;
                if let Some(event) = body.get("prEvent").filter(|v| !v.is_null()) {
                    on_event(event.clone());
                }
            }
            Err(ureq::Error::Status(401, _)) => {
                return Err(CliError::Auth(
                    "channel token rejected (401) — the channel may have been deleted, \
                     or the token is wrong"
                        .into(),
                ));
            }
            Err(ureq::Error::Status(code, r)) => {
                let body = r.into_string().unwrap_or_default();
                eprintln!("warning: poll returned HTTP {code}: {body} (retrying in 1s)");
                std::thread::sleep(Duration::from_secs(1));
            }
            Err(e) => {
                eprintln!("warning: poll request failed: {e} (retrying in 1s)");
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

/// Streams `resolved`'s channel over `GET .../sse` (`text/event-stream`)
/// forever, invoking `on_event` once per delivered event — same fatal-401 /
/// retry-everything-else posture as `poll_forever`, but the "everything
/// else" case here is usually the connection just closing rather than an
/// HTTP error, since a hand-rolled SSE parse has no framework to tell the
/// two apart the way the poll loop's per-request status code does.
///
/// The frames are read by `read_sse`.
fn stream_sse_forever(
    resolved: &config::ResolvedNotifier,
    on_event: impl Fn(Value) + Send + 'static,
) -> Result<(), CliError> {
    let sse_url = format!(
        "{}/ch/{}/sse",
        resolved.notifier_base_url.trim_end_matches('/'),
        resolved.channel_id
    );
    let auth = format!("Bearer {}", resolved.token);
    loop {
        match ureq::get(&sse_url).set("Authorization", &auth).call() {
            Ok(resp) => {
                if let Err(e) = read_sse(std::io::BufReader::new(resp.into_reader()), &on_event) {
                    eprintln!("warning: sse stream read failed: {e} (reconnecting)");
                }
                eprintln!("warning: sse stream closed (reconnecting in 1s)");
                std::thread::sleep(Duration::from_secs(1));
            }
            Err(ureq::Error::Status(401, _)) => {
                return Err(CliError::Auth(
                    "channel token rejected (401) — the channel may have been deleted, \
                     or the token is wrong"
                        .into(),
                ));
            }
            Err(ureq::Error::Status(code, r)) => {
                let body = r.into_string().unwrap_or_default();
                eprintln!("warning: sse connect returned HTTP {code}: {body} (retrying in 1s)");
                std::thread::sleep(Duration::from_secs(1));
            }
            Err(e) => {
                eprintln!("warning: sse connect failed: {e} (retrying in 1s)");
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

/// The `event:` name of the frame the notifier sends on connection and then
/// whenever 15 s pass with nothing to deliver. It has a body (`{}`), because
/// a browser drops a frame without one, so only its name tells it from an
/// event.
const KEEPALIVE: &str = "keepalive";

/// Reads one connection's `text/event-stream` to its end, invoking
/// `on_event` once per delivered event. A blank line ends a frame, whose
/// fields come in any order; a frame the connection's end cuts short is
/// dropped. `data:` lines carry the payload (one JSON value, joined with
/// `\n` if it is ever split over several). A `KEEPALIVE` frame is not an
/// event; a frame with any other name, or none, is.
fn read_sse(reader: impl BufRead, on_event: impl Fn(Value)) -> std::io::Result<()> {
    let mut name = String::new();
    let mut data_lines: Vec<String> = Vec::new();
    for line in reader.lines() {
        let line = line?; // without its LF or CRLF
        if line.is_empty() {
            let raw = std::mem::take(&mut data_lines);
            if std::mem::take(&mut name) == KEEPALIVE || raw.is_empty() {
                continue;
            }
            let raw = raw.join("\n");
            match serde_json::from_str::<Value>(&raw) {
                Ok(event) => on_event(event),
                Err(e) => eprintln!("warning: sse event body was not valid JSON: {e} (data: {raw})"),
            }
            continue;
        }
        let (field, value) = line.split_once(':').unwrap_or((&line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => name = value.to_string(),
            "data" => data_lines.push(value.to_string()),
            _ => {} // id:, retry:, and comments (an empty field name)
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The events `read_sse` finds in `stream`, read `size` bytes at a time.
    fn events(stream: &str, size: usize) -> Vec<Value> {
        let got = std::cell::RefCell::new(Vec::new());
        let reader = std::io::BufReader::with_capacity(size, stream.as_bytes());
        read_sse(reader, |event| got.borrow_mut().push(event)).unwrap();
        got.into_inner()
    }

    #[test]
    fn a_keepalive_is_told_by_its_name_however_the_frame_is_written() {
        for keepalive in [
            "event:keepalive\ndata:{}\n\n", // as the notifier writes it
            "event: keepalive\ndata: {}\n\n",
            "data:{}\nevent:keepalive\n\n",
            "event:keepalive\n\n",
        ] {
            let stream = format!("{keepalive}data:{{\"n\":1}}\n\n:\n{keepalive}data: {{}}\n\n{keepalive}");
            for stream in [stream.replace('\n', "\r\n"), stream] {
                for size in [1, 7, 8192] {
                    assert_eq!(events(&stream, size), [json!({"n": 1}), json!({})], "{stream:?} by {size}");
                }
            }
        }
    }

    #[test]
    fn a_frame_with_another_name_is_an_event() {
        let stream = "event:message\ndata:{\"n\":1}\n\nevent:keepalive2\ndata:{\"n\":\ndata:2}\n\n";
        assert_eq!(events(stream, 8192), [json!({"n": 1}), json!({"n": 2})]);
    }

    #[test]
    fn a_frame_cut_by_the_end_of_the_stream_is_dropped() {
        assert_eq!(events("data:{\"n\":1}\n\ndata:{\"n\":2}\n", 8192), [json!({"n": 1})]);
    }

    /// Runs `script` through `run_exec` with a scratch file's path in `$OUT`
    /// position (appended to the command), and returns what it wrote there.
    fn exec_into_file(tag: &str, script: &str, event: &Value) -> String {
        let out = std::env::temp_dir().join(format!("buckette-cli-exec-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_file(&out);
        run_exec(&format!("{script} > '{}'", out.display()), event);
        let got = std::fs::read_to_string(&out).expect("the --exec command wrote its output");
        let _ = std::fs::remove_file(&out);
        got
    }

    #[test]
    fn channel_kind_defaults_to_none_and_takes_the_new_name() {
        assert_eq!(channel_kind(None).unwrap(), "none");
        assert_eq!(channel_kind(Some("none")).unwrap(), "none");
        assert_eq!(channel_kind(Some("buckette")).unwrap(), "buckette");
    }

    #[test]
    fn channel_kind_still_takes_the_pre_rename_name_and_sends_it_as_typed() {
        // An older notifier only knows this spelling, so it is not rewritten.
        assert_eq!(channel_kind(Some("budgetz")).unwrap(), "budgetz"); // rebrand:keep
    }

    #[test]
    fn channel_kind_refuses_anything_else() {
        assert!(channel_kind(Some("github")).is_err());
        assert!(channel_kind(Some("Buckette")).is_err());
    }

    #[test]
    fn exec_sets_the_event_under_the_new_name() {
        let event = json!({"type": "threshold", "n": 1});
        let got = exec_into_file("new", r#"printf '%s' "$BUCKETTE_EVENT""#, &event);
        assert_eq!(got, event.to_string());
    }

    #[test]
    fn exec_still_sets_the_event_under_the_old_name() {
        let event = json!({"type": "threshold", "n": 2});
        let got = exec_into_file("old", r#"printf '%s' "$BUDGETZ_EVENT""#, &event); // rebrand:keep
        assert_eq!(got, event.to_string());
    }

    #[test]
    fn exec_gives_both_names_the_same_payload_and_stdin_too() {
        let event = json!({"type": "threshold", "n": 3});
        let script = r#"{ printf '%s\n%s\n' "$BUCKETTE_EVENT" "$BUDGETZ_EVENT"; cat; }"#; // rebrand:keep
        let got = exec_into_file("both", script, &event);
        let payload = event.to_string();
        assert_eq!(got, format!("{payload}\n{payload}\n{payload}\n"));
    }
}
