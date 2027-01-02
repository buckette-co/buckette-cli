//! `buckette-cli listen --sse`, run as a program against a stand-in for the
//! notifier on 127.0.0.1 that writes the frames the notifier writes.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// The notifier's keepalive, byte for byte: sent on connection, then after
/// every 15 s with nothing to deliver.
const KEEPALIVE: &str = "event:keepalive\ndata:{}\n\n";
/// The comment line it writes after a batch of events, to notice a client
/// that left.
const PROBE: &str = ":\n";
const FIRST: &str = "data:{\"n\":1}\n\n";
const LAST: &str = "data:{\"last\":true}\n\n";

/// Serves one list of chunks per connection, each chunk a write of its own,
/// closing every connection but the last, which stays open.
fn notifier(connections: Vec<Vec<&'static str>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut open = Vec::new();
        let count = connections.len();
        for (n, chunks) in connections.into_iter().enumerate() {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_nodelay(true).unwrap();
            let mut request = BufReader::new(stream.try_clone().unwrap()).lines();
            assert_eq!(request.next().unwrap().unwrap(), "GET /ch/chan/sse HTTP/1.1");
            while !request.next().unwrap().unwrap().is_empty() {}
            let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: text/event-stream\r\n\r\n";
            stream.write_all(head.as_bytes()).unwrap();
            for chunk in chunks {
                write!(stream, "{:x}\r\n{chunk}\r\n", chunk.len()).unwrap();
                std::thread::sleep(Duration::from_millis(20));
            }
            if n + 1 == count {
                open.push(stream);
            }
        }
        std::thread::sleep(Duration::from_secs(60));
        drop(open);
    });
    url
}

/// The program with nothing of this machine's configuration.
fn cli(args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_buckette-cli"));
    c.env_clear()
        .env("PATH", std::env::var("PATH").unwrap())
        .env("HOME", "/nonexistent")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    c
}

/// Stops the program when the test ends, whichever way it ends.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The JSON lines the program writes, up to the first that `is_last`.
fn lines_until(running: &mut Running, is_last: impl Fn(&Value) -> bool) -> Vec<Value> {
    let mut got = Vec::new();
    for line in BufReader::new(running.0.stdout.take().unwrap()).lines() {
        let v: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let last = is_last(&v);
        got.push(v);
        if last {
            return got;
        }
    }
    panic!("the program ended early, after {got:?}");
}

/// What `listen --sse` hands on, up to the `LAST` event.
fn listen(connections: Vec<Vec<&'static str>>, extra: &[&str]) -> Vec<Value> {
    let url = notifier(connections);
    let mut args = vec!["listen", "--sse", "--channel-id", "chan", "--channel-token", "t", "--notifier-url", &url];
    args.extend(extra);
    let mut running = Running(cli(&args).spawn().unwrap());
    lines_until(&mut running, |v| v["last"] == true)
}

fn between_keepalives() -> Vec<Vec<&'static str>> {
    vec![vec![KEEPALIVE, FIRST, PROBE, PROBE, KEEPALIVE, KEEPALIVE, LAST]]
}

#[test]
fn a_keepalive_is_not_printed() {
    assert_eq!(listen(between_keepalives(), &[]), [json!({"n": 1}), json!({"last": true})]);
}

#[test]
fn a_keepalive_does_not_run_the_exec_command() {
    let got = listen(between_keepalives(), &["--exec", r#"printf '%s\n' "$BUCKETTE_EVENT""#]);
    assert_eq!(got, [json!({"n": 1}), json!({"last": true})]);
}

#[test]
fn an_event_that_is_an_empty_object_is_kept() {
    let got = listen(vec![vec![KEEPALIVE, "data:{}\n\n", KEEPALIVE, LAST]], &[]);
    assert_eq!(got, [json!({}), json!({"last": true})]);
}

#[test]
fn frames_split_over_several_writes_are_read_whole() {
    let chunks = vec!["event:keep", "alive\nda", "ta:{}\n", "\ndata:{\"n\"", ":1}\n", "\n", LAST];
    assert_eq!(listen(vec![chunks], &[]), [json!({"n": 1}), json!({"last": true})]);
}

#[test]
fn a_connection_cut_inside_a_frame_leaves_nothing_for_the_next() {
    let connections = vec![vec![KEEPALIVE, FIRST, "event:keepalive\n"], vec![KEEPALIVE, LAST]];
    assert_eq!(listen(connections, &[]), [json!({"n": 1}), json!({"last": true})]);
}

#[test]
fn the_mcp_listen_tool_does_not_notify_of_a_keepalive() {
    let url = notifier(between_keepalives());
    let mut running = Running(cli(&["mcp"]).spawn().unwrap());
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "listen", "arguments": {
        "sse": "yes", "channel-id": "chan", "channel-token": "t", "notifier-url": url,
    }}});
    writeln!(running.0.stdin.as_mut().unwrap(), "{call}").unwrap();
    let got = lines_until(&mut running, |v| v["params"]["data"]["last"] == true);
    let events: Vec<&Value> =
        got.iter().filter(|v| v["method"] == "notifications/message").map(|v| &v["params"]["data"]).collect();
    assert_eq!(events, [&json!({"n": 1}), &json!({"last": true})]);
}
