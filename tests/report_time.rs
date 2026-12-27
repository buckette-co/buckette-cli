//! `buckette-cli report-time`, run as a program against a stand-in for
//! buckette-core on 127.0.0.1.
#![cfg(unix)]

use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BUCKET: &str = "00000005-0000-0006-0000-000700000008";

/// What the stand-in does with one request.
#[derive(Clone, Copy)]
enum Step {
    /// Record, answer.
    Record,
    /// Record, then hang up without an answer: a lost answer.
    RecordAndHangUp,
    /// Record nothing, answer this.
    Answer(u16, &'static str),
}

#[derive(Default)]
struct Books {
    /// What was recorded, by idempotency key: a key seen again is replayed.
    recorded: BTreeMap<String, Value>,
    requests: Vec<Value>,
}

/// Answers the requests with `steps`, the last one for every request after.
fn stand_in(steps: Vec<Step>) -> (String, Arc<Mutex<Books>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let books = Arc::new(Mutex::new(Books::default()));
    let kept = books.clone();
    std::thread::spawn(move || {
        for (n, stream) in listener.incoming().enumerate() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            assert_eq!(first.trim_end(), format!("POST /buckets/{BUCKET}/consume HTTP/1.1"));
            let mut len = 0;
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                if h == "\r\n" {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            let step = steps[n.min(steps.len() - 1)];
            let mut b = kept.lock().unwrap();
            b.requests.push(body.clone());
            if !matches!(step, Step::Answer(..)) {
                let key = body["crIdempotencyKey"].as_str().unwrap().to_string();
                b.recorded.entry(key).or_insert(body);
            }
            drop(b);
            let (status, answer) = match step {
                Step::RecordAndHangUp => continue,
                Step::Record => (200, r#"{"tag":"ConsumeSuccess","coConsumed":{},"coRemaining":{"seconds":-1}}"#),
                Step::Answer(status, answer) => (status, answer),
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
        }
    });
    (url, books)
}

/// The program with nothing of this machine's configuration or CI.
fn cli(url: &str, flags: &[&str], command: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_buckette-cli"));
    c.env_clear()
        .env("PATH", std::env::var("PATH").unwrap())
        .env("HOME", "/nonexistent")
        .args(["report-time", "--base-url", url, "--api-key", "bk_test", "--bucket-id", BUCKET])
        .args(flags)
        .arg("--")
        .args(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

fn stderr(o: &Output) -> String {
    String::from_utf8(o.stderr.clone()).unwrap()
}

#[test]
fn passes_the_streams_and_the_status_and_records_the_time() {
    let (url, books) = stand_in(vec![Step::Record]);
    let mut child = cli(&url, &[], &["sh", "-c", "cat; echo oops >&2; sleep 0.3; exit 7", "sh", "s3cret"])
        .env("GITHUB_ACTIONS", "true")
        .env("GITHUB_RUN_ID", "42")
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"hello").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(out.stdout, b"hello");
    assert!(stderr(&out).starts_with("oops\nbuckette report-time: recorded "), "{}", stderr(&out));

    let books = books.lock().unwrap();
    assert_eq!(books.requests.len(), 1);
    let sent = &books.requests[0];
    let secs = sent["crAmounts"]["seconds"].as_f64().unwrap();
    assert!((0.3..10.0).contains(&secs), "{secs}");
    let meta = &sent["crMetadata"];
    assert_eq!(meta["command"], "sh");
    assert_eq!(meta["exit_status"], 7);
    assert_eq!(meta["ci_run"], "42");
    assert!(meta["host"].is_string());
    assert!(!sent.to_string().contains("s3cret") && !sent.to_string().contains("sleep"), "{sent}");
}

#[test]
fn a_command_ended_by_a_signal_is_recorded() {
    let (url, books) = stand_in(vec![Step::Record]);
    let out = cli(&url, &[], &["sh", "-c", "kill -9 $$"]).output().unwrap();
    assert_eq!(out.status.code(), Some(128 + 9));
    let meta = books.lock().unwrap().requests[0]["crMetadata"].clone();
    assert_eq!((meta["exit_status"].as_i64(), meta["signal"].as_i64()), (Some(137), Some(9)));
}

#[test]
fn a_signal_sent_to_it_reaches_the_command_and_the_time_is_recorded() {
    for (sig, name) in [(libc::SIGTERM, "TERM"), (libc::SIGINT, "INT"), (libc::SIGHUP, "HUP")] {
        let (url, books) = stand_in(vec![Step::Record]);
        let script = format!("trap 'echo got {name}; exit 9' {name}; echo ready; while :; do sleep 0.05; done");
        // In a group of its own, so in no terminal's foreground: macOS would
        // take the signal as typed there.
        let mut child = cli(&url, &[], &["sh", "-c", &script]).process_group(0).spawn().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(lines.next().unwrap().unwrap(), "ready");
        // SAFETY: a plain kill of a child this test started.
        unsafe { libc::kill(child.id() as i32, sig) };
        assert_eq!(lines.next().unwrap().unwrap(), format!("got {name}"));
        assert_eq!(child.wait().unwrap().code(), Some(9), "{name}");
        assert_eq!(books.lock().unwrap().recorded.len(), 1, "{name}");
    }
}

static INTERRUPTS: AtomicU32 = AtomicU32::new(0);

extern "C" fn count(_: libc::c_int) {
    INTERRUPTS.fetch_add(1, Ordering::SeqCst);
}

/// The command of the test below: says how many interrupts it got, a second
/// after the first, and exits 9.
#[test]
#[ignore = "a part of the Ctrl-C test"]
fn counts_interrupts() {
    // SAFETY: the handler only touches an atomic.
    unsafe { libc::signal(libc::SIGINT, count as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    println!("ready");
    for _ in 0..600 {
        std::thread::sleep(Duration::from_millis(50));
        if INTERRUPTS.load(Ordering::SeqCst) > 0 {
            let first = Instant::now();
            while first.elapsed() < Duration::from_secs(1) {
                std::thread::sleep(Duration::from_millis(50));
            }
            println!("got {}", INTERRUPTS.load(Ordering::SeqCst));
            std::process::exit(9);
        }
    }
}

/// The terminal sends a Ctrl-C to the command too: report-time must not send
/// it a second one.
#[test]
fn a_ctrl_c_typed_at_a_terminal_reaches_the_command_once() {
    let (mut master, mut slave) = (0, 0);
    // SAFETY: both pointers are valid, and the null ones are optional.
    let made = unsafe {
        libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
    };
    assert_eq!(made, 0);
    // SAFETY: openpty gave both to this function.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };

    let (url, books) = stand_in(vec![Step::Record]);
    // Not a shell, whose trap runs once for two that come close together.
    let me = std::env::current_exe().unwrap();
    let count = [me.to_str().unwrap(), "--exact", "counts_interrupts", "--ignored", "--nocapture"];
    let mut command = cli(&url, &[], &count);
    command.stdin(Stdio::from(slave));
    // SAFETY: setsid and ioctl are async-signal-safe. The terminal on stdin
    // becomes the one of a new session, with this child in its foreground.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop(command);
    // Read what the terminal shows (`^C`): on macOS a program does not end
    // while its terminal has output that nobody has read.
    let mut shown = std::fs::File::from(master.try_clone().unwrap());
    std::thread::spawn(move || while shown.read(&mut [0; 64]).is_ok_and(|n| n > 0) {});
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines().map(Result::unwrap);
    assert!(lines.any(|l| l.ends_with("ready")));
    for _ in 0..3 {
        // SAFETY: one byte from a valid buffer.
        assert_eq!(unsafe { libc::write(master.as_raw_fd(), b"\x03".as_ptr().cast(), 1) }, 1);
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(lines.collect::<Vec<_>>(), ["got 3"]);
    assert_eq!(child.wait().unwrap().code(), Some(9));
    assert_eq!(books.lock().unwrap().recorded.len(), 1);
}

#[test]
fn a_command_that_cannot_start_records_nothing() {
    let (url, books) = stand_in(vec![Step::Record]);
    let out = cli(&url, &[], &["no-such-program-here"]).output().unwrap();
    assert_eq!(out.status.code(), Some(127));
    assert!(stderr(&out).contains("cannot start no-such-program-here"), "{}", stderr(&out));
    let out = cli(&url, &[], &["/dev/null"]).output().unwrap();
    assert_eq!(out.status.code(), Some(126));
    assert!(stderr(&out).contains("Nothing was recorded"), "{}", stderr(&out));
    assert!(books.lock().unwrap().requests.is_empty());
}

#[test]
fn a_refused_report_is_said_and_fails_only_when_asked() {
    let shortfall = r#"{"tag":"ConsumeShortfall","coShortfall":{"seconds":0.001},"coAvailable":{}}"#;
    for (status, answer, says) in
        [(200, shortfall, "refused, short by"), (403, r#"{"errCode":"forbidden"}"#, "HTTP 403")]
    {
        let (url, books) = stand_in(vec![Step::Answer(status, answer)]);
        let out = cli(&url, &[], &["true"]).output().unwrap();
        assert_eq!(out.status.code(), Some(0));
        let said = stderr(&out);
        assert!(said.contains(says) && said.trim_end().ends_with("Nothing was recorded"), "{said}");
        assert_eq!(said.lines().count(), 1, "{said}");
        let out = cli(&url, &["--require-report"], &["true"]).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        let out = cli(&url, &["--require-report"], &["sh", "-c", "exit 5"]).output().unwrap();
        assert_eq!(out.status.code(), Some(5));
        assert_eq!(books.lock().unwrap().requests.len(), 3, "a refusal is not retried");
    }
}

/// buckette-core answers success for a dimension the bucket does not have.
#[test]
fn a_misspelt_dimension_is_said() {
    let (url, _) = stand_in(vec![Step::Record]);
    let out = cli(&url, &["--dimension", "second"], &["true"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(stderr(&out).contains("no dimension \"second\""), "{}", stderr(&out));
    let out = cli(&url, &["--dimension", "second", "--require-report"], &["true"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn a_retry_does_not_count_the_time_twice() {
    let (url, books) = stand_in(vec![Step::RecordAndHangUp, Step::Answer(503, "{}"), Step::Record]);
    let out = cli(&url, &["--require-report"], &["true"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let books = books.lock().unwrap();
    assert_eq!(books.requests.len(), 3);
    assert!(books.requests.iter().all(|r| r == &books.requests[0]), "every attempt is the same request");
    assert_eq!(books.recorded.len(), 1);
}

#[test]
fn a_mistake_is_refused_before_the_command_runs() {
    let dir = std::env::temp_dir().join(format!("report-time-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (mark, empty) = (dir.join("ran"), dir.join("empty.key"));
    std::fs::write(&empty, "\n").unwrap();
    let empty = empty.to_str().unwrap();
    let url = ["--base-url", "http://127.0.0.1:9"];
    let key = ["--api-key", "k"];
    let bucket = ["--bucket-id", BUCKET];
    let cases: Vec<(Vec<&str>, i32, &str)> = vec![
        ([url, bucket].concat(), 3, "no API key"),
        ([url, bucket, ["--api-key-file", empty]].concat(), 3, "is empty"),
        ([url, bucket, ["--api-key-file", "/nonexistent/key"]].concat(), 3, "cannot read"),
        ([url, key].concat(), 1, "no --bucket-id"),
        ([url, key, ["--bucket-id", ""]].concat(), 1, "--bucket-id is empty"),
        ([url, key, ["--bucket-id", "builds"]].concat(), 1, "not a bucket id"),
        ([key, bucket].concat(), 1, "no --base-url"),
        ([key, bucket, ["--base-url", "core.example.com"]].concat(), 1, "not an http"),
        ([url, key, bucket, ["--dimention", "seconds"]].concat(), 1, "unknown flag --dimention"),
    ];
    for (flags, code, says) in cases {
        let out = Command::new(env!("CARGO_BIN_EXE_buckette-cli"))
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", "/nonexistent")
            .arg("report-time")
            .args(&flags)
            .args(["--", "touch"])
            .arg(&mark)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{flags:?}: {}", stderr(&out));
        assert!(stderr(&out).contains(says), "{flags:?}: {}", stderr(&out));
        assert!(!mark.exists(), "{flags:?} ran the command");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_closed_stderr_does_not_change_the_status() {
    let (url, _) = stand_in(vec![Step::Record]);
    let mut child = cli(&url, &[], &["sh", "-c", "sleep 0.3; exit 4"]).spawn().unwrap();
    drop(child.stderr.take());
    let began = Instant::now();
    assert_eq!(child.wait().unwrap().code(), Some(4));
    assert!(began.elapsed() < Duration::from_secs(10));
}
