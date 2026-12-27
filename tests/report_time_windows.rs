//! `buckette-cli report-time` on Windows, run as a program against a
//! stand-in for buckette-core on 127.0.0.1. `report_time.rs` has the rest,
//! which needs a Unix shell.
#![cfg(windows)]

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

const BUCKET: &str = "00000005-0000-0006-0000-000700000008";

/// Records every request, and says so.
fn stand_in() -> (String, Receiver<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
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
            tx.send(serde_json::from_slice(&body).unwrap()).unwrap();
            let answer = r#"{"tag":"ConsumeSuccess","coConsumed":{},"coRemaining":{"seconds":-1}}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 200 X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
        }
    });
    (url, rx)
}

fn cli(url: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_buckette-cli"));
    c.env("HOME", "C:\\nonexistent")
        .args(["report-time", "--base-url", url, "--api-key", "bk_test", "--bucket-id", BUCKET, "--"]);
    c
}

#[test]
fn the_status_is_passed_on_and_the_host_is_named() {
    let (url, seen) = stand_in();
    for code in [0, 3] {
        let out = cli(&url).args(["cmd", "/c", &format!("exit {code}")]).output().unwrap();
        assert_eq!(out.status.code(), Some(code));
        let sent = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(sent["crMetadata"]["exit_status"], code);
        assert_eq!(sent["crMetadata"]["host"], std::env::var("COMPUTERNAME").unwrap());
    }
    let out = cli(&url).arg("no-such-program-here").output().unwrap();
    assert_eq!(out.status.code(), Some(127));
    assert!(seen.try_recv().is_err());
}

#[link(name = "kernel32")]
extern "system" {
    fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
    fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
}

static EVENTS: AtomicU32 = AtomicU32::new(0);

extern "system" fn count(_: u32) -> i32 {
    EVENTS.fetch_add(1, Ordering::SeqCst);
    1
}

/// This test program again, as another part of the check below.
fn part(name: &str) -> Vec<String> {
    let me = std::env::current_exe().unwrap().to_str().unwrap().to_string();
    vec![me, "--exact".into(), name.into(), "--ignored".into(), "--nocapture".into()]
}

/// Ctrl-C reaches the command, which takes its time to end; report-time
/// waits for it, records, and passes its status on.
#[test]
fn ctrl_c_and_ctrl_break_end_the_command_first_and_are_recorded() {
    // In a console of its own: the event goes to everything in the console.
    const CREATE_NEW_CONSOLE: u32 = 0x10;
    let driver = part("driver");
    for event in ["0", "1"] {
        let out = Command::new(&driver[0])
            .args(&driver[1..])
            .env("REPORT_TIME_TEST_EVENT", event)
            .creation_flags(CREATE_NEW_CONSOLE)
            .output()
            .unwrap();
        assert!(out.status.success(), "event {event}: {out:?}");
    }
}

#[test]
#[ignore = "a part of the Ctrl-C check"]
fn driver() {
    let event: u32 = std::env::var("REPORT_TIME_TEST_EVENT").unwrap().parse().unwrap();
    let ready = std::env::temp_dir().join(format!("report-time-ready-{}", std::process::id()));
    // SAFETY: the handler only touches an atomic. The first call undoes an
    // inherited "ignore Ctrl-C", which the command would inherit in turn.
    unsafe {
        SetConsoleCtrlHandler(None, 0);
        assert_ne!(SetConsoleCtrlHandler(Some(count), 1), 0);
    }
    let (url, seen) = stand_in();
    let mut child = cli(&url).args(part("command")).env("REPORT_TIME_TEST_READY", &ready).spawn().unwrap();
    while !ready.exists() {
        assert!(child.try_wait().unwrap().is_none(), "report-time ended early");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::fs::remove_file(&ready).unwrap();
    // SAFETY: a plain call; group 0 is everything in this console.
    assert_ne!(unsafe { GenerateConsoleCtrlEvent(event, 0) }, 0);
    assert_eq!(child.wait().unwrap().code(), Some(9));
    assert_eq!(seen.recv_timeout(Duration::from_secs(5)).unwrap()["crMetadata"]["exit_status"], 9);
}

/// The wrapped command: ends half a second after the event, with 9.
#[test]
#[ignore = "a part of the Ctrl-C check"]
fn command() {
    // SAFETY: the handler only touches an atomic.
    unsafe { SetConsoleCtrlHandler(Some(count), 1) };
    std::fs::write(std::env::var("REPORT_TIME_TEST_READY").unwrap(), "").unwrap();
    for _ in 0..600 {
        std::thread::sleep(Duration::from_millis(50));
        if EVENTS.load(Ordering::SeqCst) > 0 {
            std::thread::sleep(Duration::from_millis(500));
            std::process::exit(9);
        }
    }
}
