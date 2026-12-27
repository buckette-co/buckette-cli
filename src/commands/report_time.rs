//! `buckette-cli report-time`: run a command, then record how long it took
//! on a buckette bucket.
//!
//! ```text
//! buckette-cli report-time --bucket-id <id> [--dimension seconds] \
//!   [--label <text>] [--class <class>] [--require-report] -- <command> [args...]
//! ```
//!
//! 1. Everything that can be checked without the network is checked first
//!    (key, base URL, bucket, options): a mistake is said before the command
//!    runs, not after it.
//! 2. The command runs directly (no shell) on this process's stdin, stdout
//!    and stderr; its wall time is taken from a monotonic clock.
//! 3. The seconds are recorded with one strict consume. Every attempt
//!    carries the same idempotency key, so buckette-core records it once
//!    however many attempts reach it.
//! 4. The exit status is the command's. A report that failed is one line on
//!    stderr, and changes the status only with `--require-report`.
//!
//! `pace` is the other command that wraps one: it holds an amount first and
//! can refuse to run. This one never keeps the command from running.

use crate::api::{Client, PostFailure};
use crate::args;
use crate::commands::attribution::looks_like_uuid;
use crate::commands::consume::fresh_idempotency_key;
use crate::commands::pace::{exit_code, hostname};
use crate::config;
use crate::error::CliError;
use serde_json::{json, Map, Value};
use std::io::Write;
use std::time::{Duration, Instant};

/// How long the report may hold up the caller once the command has ended,
/// all attempts included, and how long one attempt may take.
const REPORT_WITHIN: Duration = Duration::from_secs(15);
const ATTEMPT_WITHIN: Duration = Duration::from_secs(5);

/// buckette-core takes at most 1 KiB of metadata. A label is refused past
/// this, and what the CI names is left out past `MAX_CI_BYTES`, so that the
/// whole always fits.
const MAX_LABEL_BYTES: usize = 200;
const MAX_CI_BYTES: usize = 400;

const KNOWN_FLAGS: [&str; 10] = [
    "base-url", "api-key", "api-key-file", "path", "alias", "bucket-id", "dimension", "label", "class", "require-report",
];

pub struct Settings {
    pub base_url: String,
    pub api_key: String,
    pub bucket: String,
    pub dimension: String,
    pub class: Option<String>,
    pub require_report: bool,
    /// What is recorded beside the time; the exit status joins it later.
    pub metadata: Map<String, Value>,
    pub command: Vec<String>,
    pub report_within: Duration,
    pub attempt_within: Duration,
}

/// `argv` is everything after `report-time`. Exits the process with the
/// command's status.
pub fn main(argv: &[String]) -> Result<(), CliError> {
    let settings = parse(argv, &|k| std::env::var(k).ok())?;
    let code = run(&settings)?;
    std::process::exit(code);
}

pub fn parse(argv: &[String], env: &dyn Fn(&str) -> Option<String>) -> Result<Settings, CliError> {
    let usage = |m: String| CliError::Usage(format!("report-time: {m}. The command was not run"));
    let split = argv.iter().position(|a| a == "--").ok_or_else(|| {
        usage(
            "the command goes after `--`: buckette-cli report-time --bucket-id <id> [flags] -- <command> [args...] \
             (see `buckette-cli help --topic report-time`)"
                .into(),
        )
    })?;
    let command: Vec<String> = argv[split + 1..].to_vec();
    if command.first().is_none_or(|c| c.is_empty()) {
        return Err(usage("no command after `--`".into()));
    }
    let mut flags = args::parse_flags(&argv[..split]).map_err(usage)?;
    for (k, v) in &flags {
        if !KNOWN_FLAGS.contains(&k.as_str()) {
            return Err(usage(format!("unknown flag --{k} (see `buckette-cli help --topic report-time`)")));
        }
        // Elsewhere an empty value reads as "not given". Here it is most
        // often a CI variable that is not set, and falling back to a pinned
        // bucket or another key would record the time in the wrong place.
        if v.trim().is_empty() {
            return Err(usage(format!("--{k} is empty")));
        }
    }
    if let Some(path) = flags.remove("api-key-file") {
        if flags.contains_key("api-key") {
            return Err(usage("--api-key-file and --api-key are mutually exclusive".into()));
        }
        let auth = |m: String| CliError::Auth(format!("report-time: {m}. The command was not run"));
        let raw = std::fs::read_to_string(&path).map_err(|e| auth(format!("cannot read --api-key-file {path}: {e}")))?;
        let key = raw.trim().to_string();
        if key.is_empty() {
            return Err(auth(format!("--api-key-file {path} is empty")));
        }
        flags.insert("api-key".into(), key);
    }

    let resolved = config::resolve(&flags)?;
    if resolved.api_key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(CliError::Auth(
            "report-time: the API key has a space or a line break in it. The command was not run".into(),
        ));
    }
    if resolved.base_url_defaulted {
        return Err(usage("no --base-url, and none in a saved config: name the buckette-core to report to".into()));
    }
    let host = resolved.base_url.strip_prefix("https://").or_else(|| resolved.base_url.strip_prefix("http://"));
    if host.is_none_or(|h| h.is_empty() || h.starts_with('/') || h.contains(char::is_whitespace)) {
        return Err(usage(format!("the base URL {:?} is not an http:// or https:// address", resolved.base_url)));
    }
    let bucket = resolved
        .bucket_id
        .ok_or_else(|| usage("no --bucket-id (nor a bucket_id pinned in a saved config)".into()))?;
    if !looks_like_uuid(&bucket) {
        return Err(usage(format!("the bucket id {bucket:?} is not a bucket id (a UUID)")));
    }

    let label = match args::value(&flags, "label") {
        Some(l) if l.len() > MAX_LABEL_BYTES => {
            return Err(usage(format!("--label is longer than {MAX_LABEL_BYTES} bytes")));
        }
        Some(l) if l.chars().any(char::is_control) => {
            return Err(usage("--label has a line break or another control character in it".into()));
        }
        Some(l) => l.to_string(),
        None => program_name(&command[0]),
    };
    let mut metadata = Map::new();
    metadata.insert("command".into(), json!(label));
    metadata.insert("host".into(), json!(hostname()));
    let ci = ci_run(env);
    let size: usize = ci.iter().map(|(k, v)| k.len() + v.len()).sum();
    if size > MAX_CI_BYTES {
        say(&format!("the CI run named by the environment is {size} bytes long, too long to record: it is left out"));
    } else {
        metadata.extend(ci.into_iter().map(|(k, v)| (k.to_string(), json!(v))));
    }

    Ok(Settings {
        base_url: resolved.base_url,
        api_key: resolved.api_key,
        bucket,
        dimension: args::value(&flags, "dimension").unwrap_or("seconds").to_string(),
        class: args::value(&flags, "class").map(str::to_string),
        require_report: args::switch_on(&flags, "require-report"),
        metadata,
        command,
        report_within: REPORT_WITHIN,
        attempt_within: ATTEMPT_WITHIN,
    })
}

/// The default label: the program's file name. Never its arguments (they
/// may hold a secret) nor its directory.
fn program_name(program: &str) -> String {
    let name = std::path::Path::new(program).file_name().map(|n| n.to_string_lossy().into_owned());
    let name: String = name.unwrap_or_else(|| "command".into()).chars().filter(|c| !c.is_control()).collect();
    let mut end = name.len().min(MAX_LABEL_BYTES);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_string()
}

/// What the environment says of the CI run: `ci`, `ci_run` (its address,
/// where the CI gives one) and `ci_job`. Empty outside a CI it knows.
fn ci_run(env: &dyn Fn(&str) -> Option<String>) -> Vec<(&'static str, String)> {
    let get = |k: &str| env(k).filter(|v| !v.is_empty() && !v.chars().any(char::is_control));
    let (ci, run, job) = if get("GITHUB_ACTIONS").is_some() {
        let run = get("GITHUB_RUN_ID").map(|id| match (get("GITHUB_SERVER_URL"), get("GITHUB_REPOSITORY")) {
            (Some(server), Some(repo)) => {
                let attempt = get("GITHUB_RUN_ATTEMPT").map(|n| format!("/attempts/{n}")).unwrap_or_default();
                format!("{server}/{repo}/actions/runs/{id}{attempt}")
            }
            _ => id,
        });
        ("github-actions", run, get("GITHUB_JOB"))
    } else if get("GITLAB_CI").is_some() {
        ("gitlab-ci", get("CI_PIPELINE_URL").or_else(|| get("CI_PIPELINE_ID")), get("CI_JOB_NAME"))
    } else if get("CIRCLECI").is_some() {
        ("circleci", get("CIRCLE_BUILD_URL").or_else(|| get("CIRCLE_BUILD_NUM")), get("CIRCLE_JOB"))
    } else if get("BUILDKITE").is_some() {
        ("buildkite", get("BUILDKITE_BUILD_URL").or_else(|| get("BUILDKITE_BUILD_ID")), None)
    } else if get("JENKINS_URL").is_some() {
        ("jenkins", get("BUILD_URL").or_else(|| get("BUILD_TAG")), get("JOB_NAME"))
    } else {
        return Vec::new();
    };
    let mut out = vec![("ci", ci.to_string())];
    out.extend(run.map(|r| ("ci_run", r)));
    out.extend(job.map(|j| ("ci_job", j)));
    out
}

/// One line on stderr. Not `eprintln!`, which panics when stderr is a pipe
/// nobody reads any more: that would replace the command's exit status.
fn say(msg: &str) {
    let _ = writeln!(std::io::stderr(), "buckette report-time: {msg}");
}

/// Run the command, report, and return the exit status to use.
pub fn run(s: &Settings) -> Result<i32, CliError> {
    signals::catch();
    let started = Instant::now();
    let mut child = match std::process::Command::new(&s.command[0]).args(&s.command[1..]).spawn() {
        Ok(c) => c,
        Err(e) => {
            say(&format!("cannot start {}: {e}. Nothing was recorded", s.command[0]));
            // As shells do: 127 not found, 126 found but not runnable.
            return Ok(if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 });
        }
    };
    signals::forward_to(child.id() as i32);
    let status = child.wait();
    let elapsed = started.elapsed();
    signals::forward_to(0);
    let status = status
        .map_err(|e| CliError::Api(format!("report-time: waiting for the command failed: {e}. Nothing was recorded")))?;

    let code = exit_code(&status);
    let mut metadata = s.metadata.clone();
    metadata.insert("exit_status".into(), json!(code));
    #[cfg(unix)]
    if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&status) {
        metadata.insert("signal".into(), json!(sig));
    }

    let secs = seconds(elapsed);
    let what = format!("{secs} on {} of bucket {}", s.dimension, s.bucket);
    match report(s, secs, metadata) {
        Ok(()) => say(&format!("recorded {what}")),
        Err(why) => {
            say(&format!("{what} not reported: {why}"));
            if s.require_report && code == 0 {
                return Ok(2);
            }
        }
    }
    Ok(code)
}

/// Seconds to the millisecond. At least one: buckette-core refuses a 0.
fn seconds(elapsed: Duration) -> f64 {
    (elapsed.as_secs_f64() * 1000.0).round().max(1.0) / 1000.0
}

/// Send the report on a thread of its own, so that `report_within` holds
/// even where no timeout reaches (a name lookup that hangs).
fn report(s: &Settings, secs: f64, metadata: Map<String, Value>) -> Result<(), String> {
    let client = Client::new(s.base_url.clone(), s.api_key.clone());
    let path = format!("/buckets/{}/consume", s.bucket);
    let body = json!({
        "crAmounts": { s.dimension.as_str(): secs },
        "crMode": { "tag": "Strict" },
        "crMetadata": metadata,
        "crIdempotencyKey": fresh_idempotency_key("report-time"),
        "crClass": s.class,
    });
    let (within, attempt) = (s.report_within, s.attempt_within);
    let dimension = s.dimension.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let deadline = Instant::now() + within;
        let _ = tx.send(send(&dimension, deadline, |left| client.post_within(&path, &body, left.min(attempt))));
    });
    rx.recv_timeout(within + Duration::from_millis(500)).unwrap_or_else(|_| {
        Err(format!("no answer within {} s. It is not known whether it was recorded", within.as_secs_f64()))
    })
}

/// Attempts, all with the same request, until one is answered for good or
/// the deadline leaves no room for another.
fn send(
    dimension: &str,
    deadline: Instant,
    post: impl Fn(Duration) -> Result<Value, PostFailure>,
) -> Result<(), String> {
    let mut pause = Duration::from_millis(500);
    let mut may_have_run = false;
    let mut attempts = 0;
    loop {
        attempts += 1;
        let failure = match post(deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1))) {
            Ok(outcome) => return outcome_of(&outcome, dimension),
            Err(f) => f,
        };
        may_have_run |= failure.may_have_run;
        let wait = failure.retry_after.unwrap_or(pause);
        if !failure.retry || Instant::now() + wait >= deadline {
            let times = if attempts > 1 { format!(" ({attempts} attempts)") } else { String::new() };
            let verdict = if may_have_run {
                "It is not known whether it was recorded"
            } else {
                "Nothing was recorded"
            };
            return Err(format!("{}{times}. {verdict}", failure.message.trim()));
        }
        std::thread::sleep(wait);
        pause *= 2;
    }
}

fn outcome_of(outcome: &Value, dimension: &str) -> Result<(), String> {
    match outcome.get("tag").and_then(Value::as_str) {
        // buckette-core accepts a consume of a dimension the bucket does not
        // have and writes it in the history only. `coRemaining` names every
        // dimension it does have, so a misspelt one shows here.
        Some("ConsumeSuccess")
            if outcome.get("coRemaining").and_then(Value::as_object).is_some_and(|m| !m.contains_key(dimension)) =>
        {
            Err(format!(
                "the bucket has no dimension {dimension:?}. The time is in the bucket's history under that name, and \
                 in no balance"
            ))
        }
        Some("ConsumeSuccess") => Ok(()),
        Some("ConsumeShortfall") => Err(format!(
            "refused, short by {}: the dimension has a limit and less than that left (one in reporting mode never \
             refuses). Nothing was recorded",
            outcome.get("coShortfall").and_then(|m| m.get(dimension)).unwrap_or(&Value::Null)
        )),
        _ => Err(format!("unrecognized answer {outcome}. It is not known whether it was recorded")),
    }
}

/// The signals that would end this process before it has reported. SIGTERM
/// and SIGHUP go on to the command. So do SIGINT and SIGQUIT sent by a
/// process; typed at a terminal (Ctrl-C, Ctrl-\), they have reached the
/// command already, and a second one makes many programs give up their
/// clean-up. Only Linux says which of the two it was: see `typed`. A signal that was ignored on entry (`nohup`) is left ignored,
/// for the command too; the others are caught, not ignored, so that the
/// command does not inherit an ignored one.
#[cfg(unix)]
mod signals {
    use std::sync::atomic::{AtomicI32, Ordering};

    static CHILD: AtomicI32 = AtomicI32::new(0);
    /// The terminal this process belongs to, open for `typed` (-1: none).
    #[cfg(not(target_os = "linux"))]
    static TERMINAL: AtomicI32 = AtomicI32::new(-1);
    /// One that came before the command had a pid to send it to.
    static EARLY: AtomicI32 = AtomicI32::new(0);

    extern "C" fn on_signal(sig: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
        // SAFETY: the kernel passes a valid siginfo_t (SA_SIGINFO).
        if (sig == libc::SIGINT || sig == libc::SIGQUIT) && unsafe { typed(&*info) } {
            return;
        }
        let pid = CHILD.load(Ordering::SeqCst);
        if pid > 0 {
            // SAFETY: kill is async-signal-safe.
            unsafe {
                libc::kill(pid, sig);
            }
        } else {
            EARLY.store(sig, Ordering::SeqCst);
        }
    }

    /// Whether the signal comes from the terminal, not from a process.
    #[cfg(target_os = "linux")]
    unsafe fn typed(info: &libc::siginfo_t) -> bool {
        info.si_code == libc::SI_KERNEL
    }

    /// macOS names as the sender of a typed one the process that holds the
    /// other end of the terminal, just as it names a `kill`. So one that
    /// comes while this process is in the terminal's foreground is taken as
    /// typed: a `kill -INT` of report-time alone is then not passed on, and
    /// a SIGTERM still is.
    #[cfg(not(target_os = "linux"))]
    unsafe fn typed(_: &libc::siginfo_t) -> bool {
        let fd = TERMINAL.load(Ordering::SeqCst);
        // SAFETY: both calls are async-signal-safe.
        fd >= 0 && unsafe { libc::tcgetpgrp(fd) == libc::getpgrp() }
    }

    pub fn catch() {
        #[cfg(not(target_os = "linux"))]
        {
            // SAFETY: a valid C string. The descriptor stays open for the
            // life of the process, and the command does not get it.
            let fd = unsafe { libc::open(c"/dev/tty".as_ptr(), libc::O_RDONLY | libc::O_NOCTTY | libc::O_CLOEXEC) };
            TERMINAL.store(fd, Ordering::SeqCst);
        }
        for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: both structures are valid, and the handler only
            // touches atomics and calls kill.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                libc::sigaction(sig, std::ptr::null(), &mut old);
                if old.sa_sigaction == libc::SIG_IGN {
                    continue;
                }
                let mut new: libc::sigaction = std::mem::zeroed();
                new.sa_sigaction =
                    on_signal as extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) as libc::sighandler_t;
                new.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
                libc::sigaction(sig, &new, std::ptr::null_mut());
            }
        }
    }

    /// `0`: the command has ended, and a signal has nowhere to go; the
    /// report, which is bounded, goes on.
    pub fn forward_to(pid: i32) {
        CHILD.store(pid, Ordering::SeqCst);
        let early = EARLY.swap(0, Ordering::SeqCst);
        if pid > 0 && early != 0 {
            // SAFETY: a plain kill of the child just started.
            unsafe {
                libc::kill(pid, early);
            }
        }
    }
}

/// On Windows, Ctrl-C and Ctrl-Break go to every program of the console, the
/// command included. This one lets them pass once the command has started,
/// and stays to wait for it and report. Before that, they end it. (A handler
/// is not inherited by the command; ignoring them would be.)
#[cfg(windows)]
mod signals {
    type Handler = extern "system" fn(u32) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<Handler>, add: i32) -> i32;
    }

    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;

    /// Nonzero: dealt with. The others (the console closed, the session
    /// ended) end this process as they would.
    extern "system" fn on_event(event: u32) -> i32 {
        i32::from(event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT)
    }

    pub fn catch() {}

    pub fn forward_to(pid: i32) {
        if pid != 0 {
            // SAFETY: the handler is a function of this program that
            // touches nothing.
            unsafe {
                SetConsoleCtrlHandler(Some(on_event), 1);
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod signals {
    pub fn catch() {}
    pub fn forward_to(_pid: i32) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUCKET: &str = "00000005-0000-0006-0000-000700000008";

    fn parse_with(flags: &[&str], command: &[&str], env: &[(&str, &str)]) -> Result<Settings, CliError> {
        // An empty config file, so that this machine's own is never read.
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let config = std::env::temp_dir().join(format!("report-time-{}-{n}.json", std::process::id()));
        std::fs::write(&config, "{}").unwrap();
        let mut argv: Vec<String> = flags.iter().map(|x| x.to_string()).collect();
        argv.extend(["--path".into(), config.to_str().unwrap().into(), "--".into()]);
        argv.extend(command.iter().map(|x| x.to_string()));
        let parsed = parse(&argv, &|k| env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()));
        std::fs::remove_file(&config).unwrap();
        parsed
    }

    const FLAGS: [&str; 6] = ["--base-url", "http://h", "--api-key", "k", "--bucket-id", BUCKET];

    fn failure(may_have_run: bool, retry: bool) -> PostFailure {
        PostFailure { message: "no".into(), may_have_run, retry, retry_after: None }
    }

    #[test]
    fn the_label_is_the_program_name_and_never_its_arguments_or_directory() {
        let s = parse_with(&FLAGS, &["/home/someone/bin/deploy", "--token", "hunter2"], &[]).unwrap();
        assert_eq!(s.metadata["command"], "deploy");
        assert_eq!(s.dimension, "seconds");
        let sent = Value::Object(s.metadata).to_string();
        assert!(!sent.contains("hunter2") && !sent.contains("someone"), "{sent}");

        let mut flags = FLAGS.to_vec();
        flags.extend(["--label", "nightly build", "--dimension", "build_seconds", "--require-report"]);
        let s = parse_with(&flags, &["make"], &[]).unwrap();
        assert_eq!(s.metadata["command"], "nightly build");
        assert_eq!(s.dimension, "build_seconds");
        assert!(s.require_report);
    }

    #[test]
    fn a_long_label_is_refused_and_a_long_ci_run_is_left_out() {
        let long = "x".repeat(MAX_LABEL_BYTES + 1);
        let mut flags = FLAGS.to_vec();
        flags.extend(["--label", &long]);
        assert!(parse_with(&flags, &["make"], &[]).is_err());

        let url = "u".repeat(MAX_CI_BYTES);
        let env = [("GITLAB_CI", "true"), ("CI_PIPELINE_URL", url.as_str())];
        let s = parse_with(&FLAGS, &["make"], &env).unwrap();
        assert!(!s.metadata.contains_key("ci_run"));
        assert!(!program_name(&"é".repeat(150)).is_empty());
    }

    #[test]
    fn the_ci_run_is_named_when_the_environment_names_one() {
        let s = parse_with(
            &FLAGS,
            &["make"],
            &[
                ("GITHUB_ACTIONS", "true"),
                ("GITHUB_SERVER_URL", "https://github.com"),
                ("GITHUB_REPOSITORY", "acme/app"),
                ("GITHUB_RUN_ID", "42"),
                ("GITHUB_RUN_ATTEMPT", "2"),
                ("GITHUB_JOB", "build"),
            ],
        )
        .unwrap();
        assert_eq!(s.metadata["ci"], "github-actions");
        assert_eq!(s.metadata["ci_run"], "https://github.com/acme/app/actions/runs/42/attempts/2");
        assert_eq!(s.metadata["ci_job"], "build");
        assert!(!parse_with(&FLAGS, &["make"], &[]).unwrap().metadata.contains_key("ci"));
    }

    #[test]
    fn seconds_are_to_the_millisecond_and_never_zero() {
        assert_eq!(seconds(Duration::from_micros(12_345_600)), 12.346);
        assert_eq!(seconds(Duration::ZERO), 0.001);
    }

    #[test]
    fn an_answer_for_good_is_not_retried_and_a_retry_stops_at_the_deadline() {
        let calls = std::cell::Cell::new(0);
        let far = Instant::now() + Duration::from_secs(60);
        let e = send("seconds", far, |_| {
            calls.set(calls.get() + 1);
            Err(failure(false, false))
        })
        .unwrap_err();
        assert_eq!(calls.get(), 1);
        assert!(e.ends_with("Nothing was recorded"), "{e}");

        // A lost answer, then a refused connection: the first may have run.
        calls.set(0);
        let e = send("seconds", Instant::now() + Duration::from_millis(1200), |_| {
            calls.set(calls.get() + 1);
            Err(failure(calls.get() == 1, true))
        })
        .unwrap_err();
        assert_eq!(calls.get(), 2);
        assert!(e.contains("(2 attempts)") && e.ends_with("It is not known whether it was recorded"), "{e}");

        // A Retry-After past the deadline is not waited for.
        let began = Instant::now();
        let mut f = failure(false, true);
        f.retry_after = Some(Duration::from_secs(3600));
        let f = std::cell::RefCell::new(Some(f));
        assert!(send("seconds", far, |_| Err(f.borrow_mut().take().unwrap())).is_err());
        assert!(began.elapsed() < Duration::from_secs(5));
    }

    /// A server that accepts and never answers holds the caller up no
    /// longer than the bound, and the command's own status is kept.
    #[cfg(unix)]
    #[test]
    fn a_server_that_never_answers_is_given_up_on() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mut s = parse_with(&FLAGS, &["sh", "-c", "exit 3"], &[]).unwrap();
        s.base_url = url;
        s.report_within = Duration::from_millis(1500);
        s.attempt_within = Duration::from_millis(300);
        let began = Instant::now();
        assert_eq!(run(&s).unwrap(), 3);
        let took = began.elapsed();
        assert!(took >= Duration::from_millis(300) && took < Duration::from_secs(4), "{took:?}");
        s.require_report = true;
        s.command = vec!["true".into()];
        assert_eq!(run(&s).unwrap(), 2);
    }
}
