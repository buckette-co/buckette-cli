//! `buckette-cli pace`: run a command (an agent CLI, a build) inside a hold
//! on a buckette bucket.
//!
//! ```text
//! buckette-cli pace --base-url <url> --api-key-file <file> --bucket-id <id> \
//!   --amounts usd=2 [--class batch] [--top-up usd=2] [--usage-file <path>] \
//!   [--lease 300] [--wait 0] [--session <id>] [--metadata k=v,...] \
//!   [--settle actuals|release] [--nest auto|detach] -- <command> [args...]
//! ```
//!
//! 1. Reserve `--amounts` as `--class` (refused: wait up to `--wait`
//!    seconds, then exit 75 without running anything), with an expiry one
//!    lease away and the transaction id `pace:<host>:<session>`.
//! 2. Run the command with the hold in its environment (`BUCKETTE_PACE_*`,
//!    with `BUCKETTE_PACE_STARTED_AT` so a transcript reader can tell this
//!    run's messages from a resumed session's older ones; a usage file an
//!    earlier run left is removed first),
//!    refreshing the hold a third of a lease, and, when the usage file
//!    shows 80% of what is held spent, growing the hold by `--top-up`
//!    (`POST .../reservations/:rid/grow`). A
//!    buckette-core without that route (an older release answers an empty
//!    404) gets a second hold instead, as before. A top-up that is refused
//!    is said, never fatal: the command keeps running and its excess is
//!    booked at the end.
//! 3. When it exits, settle the hold with the actual amounts read from the
//!    usage file, in one commit: what was used, `0` for a held dimension
//!    that was not (its hold is released), and, on the last hold of a
//!    dimension, what was used past it (allowed on a `MeteredOverage`
//!    dimension, down to its overage line).
//!    Nothing used: the hold is released. When buckette-core refuses the
//!    part past the hold (past the line, another dimension mode, an older
//!    release), the hold is committed in full and that part is consumed in
//!    the class (idempotency key `<tx>:excess`; a refusal is measured as a
//!    shortfall); an older release that refuses a `0` gets the hold
//!    released and the use consumed the same way. A dimension no hold
//!    covers is consumed that way too. A dimension with `raOverrunLimit` (a
//!    buckette-core with overrun) takes the whole use in that one commit:
//!    what the line leaves is booked as overrun (`coOverrun`), nothing is
//!    consumed. Past the overrun limit (409 with how much less to commit),
//!    pace reads the bucket: a refused dimension with `raOverrunLimit` gets
//!    one more commit with that much less, the rest named in the metadata
//!    (`pastOverrunLimit`), still no consume; otherwise the old way above.
//!    No usage file, or one that cannot be
//!    read: every hold is committed in full and that is said (an unmeasured
//!    run must not look free).
//! 4. Exit with the command's status.
//!
//! `--settle release` (the heavy-ops slots of
//! `tools/claude-usage/with-slot`) makes the hold a lease: every hold is
//! released when the command exits, nothing is committed, and there is no
//! usage file, top-up or excess. A slot bucket's balance then never moves
//! and needs no refill.
//!
//! **Nested holds** (`pace/nest.rs`): a pace
//! that settles to actuals serves its books on a Unix socket named in its
//! command's environment (`BUCKETTE_PACE_SOCKET`). A pace started inside
//! it, on the same bucket, asks it for its hold instead of buckette-core:
//! the parent grants from the room in its own holds and grows them for the
//! rest (refused: the child does not start, exit 75), the child's top-ups go
//! the same way, and at its exit the child reports its use (its own and its
//! children's) and the parent settles the whole tree in one commit, in its
//! class. Another bucket (a heavy-ops slot) is held on its own, and said;
//! another class is refused; `--nest detach` holds on its own on purpose.
//!
//! The target is never read from a saved config: `--base-url`,
//! `--bucket-id` and a key (`--api-key-file`, else `--api-key`) are
//! required on the command line, so a forgotten flag fails here instead of
//! pacing against whatever deployment a context file names.

use crate::api::Client;
use crate::args;
use crate::commands::{consume, reservations};
use crate::error::CliError;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod nest;

/// Exit status when the start hold is refused (EX_TEMPFAIL: try later).
pub const EXIT_REFUSED: i32 = 75;
/// A top-up is asked for when the usage reaches this share of what is held.
const TOP_UP_AT: f64 = 0.8;

pub type Amounts = BTreeMap<String, f64>;

#[derive(Debug)]
pub struct Settings {
    pub base_url: String,
    pub api_key: String,
    pub bucket: String,
    pub class: Option<String>,
    pub amounts: Amounts,
    pub top_up: Option<Amounts>,
    pub max_top_ups: u32,
    pub lease: u64,
    pub wait: u64,
    pub session: String,
    pub host: String,
    pub usage_file: Option<PathBuf>,
    pub metadata: Option<Value>,
    pub parent: Option<String>,
    /// `--settle release`: a lease, released at the end, never committed.
    pub release_only: bool,
    /// The pace around this one (`BUCKETTE_PACE_SOCKET`), to draw on its
    /// hold; `None` with `--nest detach`, `--settle release`, or no parent.
    pub nest_socket: Option<PathBuf>,
    pub command: Vec<String>,
}

impl Settings {
    fn transaction_id(&self) -> String {
        format!("pace:{}:{}", self.host, self.session)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hold {
    pub id: String,
    pub amounts: Amounts,
}

/// What settlement does with one hold.
#[derive(Debug, Clone, PartialEq)]
pub enum Settle {
    /// Commit these amounts: every held dimension named (`0` for one that
    /// was not used, which releases its part), and possibly more than held
    /// (what was used past every hold of that dimension).
    Commit(Amounts),
    /// Commit the whole hold (no actuals known).
    CommitAll,
    /// Release it: nothing of it was used.
    Release,
}

// ─── entry point ─────────────────────────────────────────────────────────────

/// `argv` is everything after `pace`. Exits the process with the command's
/// status.
pub fn main(argv: &[String]) -> Result<(), CliError> {
    let settings = parse(argv, &|k| std::env::var(k).ok())?;
    let code = run(&settings)?;
    std::process::exit(code);
}

pub fn parse(argv: &[String], env: &dyn Fn(&str) -> Option<String>) -> Result<Settings, CliError> {
    let split = argv.iter().position(|a| a == "--").ok_or_else(|| {
        CliError::Usage("pace needs the command after `--`: buckette-cli pace [flags] -- <command> [args...]".into())
    })?;
    let command: Vec<String> = argv[split + 1..].to_vec();
    if command.is_empty() {
        return Err(CliError::Usage("pace: no command after `--`".into()));
    }
    let flags = args::parse_flags(&argv[..split]).map_err(CliError::Usage)?;
    for k in flags.keys() {
        if !KNOWN_FLAGS.contains(&k.as_str()) {
            return Err(CliError::Usage(format!("pace: unknown flag --{k} (see `buckette-cli help --topic pace`)")));
        }
    }
    let base_url = args::value(&flags, "base-url").map(str::to_string).ok_or_else(|| {
        CliError::Auth(
            "pace: no --base-url. pace never falls back to a saved config or a default host: name the buckette-core to pace against".into(),
        )
    })?;
    let api_key = match (args::value(&flags, "api-key-file"), args::value(&flags, "api-key")) {
        (Some(_), Some(_)) => return Err(CliError::Usage("pace: --api-key-file and --api-key are mutually exclusive".into())),
        (Some(path), None) => {
            let raw = std::fs::read_to_string(path)
                .map_err(|e| CliError::Auth(format!("pace: cannot read --api-key-file {path}: {e}")))?;
            let key = raw.trim().to_string();
            if key.is_empty() {
                return Err(CliError::Auth(format!("pace: --api-key-file {path} is empty")));
            }
            key
        }
        (None, Some(k)) => k.to_string(),
        (None, None) => {
            return Err(CliError::Auth(
                "pace: no key. Pass --api-key-file <file> (or --api-key); pace never reads one from a saved config".into(),
            ))
        }
    };
    let bucket = args::value(&flags, "bucket-id")
        .map(str::to_string)
        .ok_or_else(|| CliError::Usage("pace: no --bucket-id (never read from a saved config)".into()))?;
    let amounts = to_amounts(
        reservations::amounts(&flags)?.ok_or_else(|| CliError::Usage("pace: --amounts <dim>=<n>,... is required (the first hold)".into()))?,
    )?;
    let top_up = match args::value(&flags, "top-up") {
        None => None,
        Some(_) => {
            let mut f = HashMap::new();
            f.insert("amounts".to_string(), flags["top-up"].clone());
            Some(to_amounts(reservations::amounts(&f)?.unwrap_or_default())?)
        }
    };
    let whole = |name: &str, default: u64| -> Result<u64, CliError> {
        match args::value(&flags, name) {
            None => Ok(default),
            Some(v) => v.parse().map_err(|_| CliError::Usage(format!("pace: --{name} must be a whole number"))),
        }
    };
    let lease = whole("lease", 300)?;
    if lease < 30 {
        return Err(CliError::Usage("pace: --lease must be at least 30 seconds".into()));
    }
    let usage_file = args::value(&flags, "usage-file").map(PathBuf::from);
    if top_up.is_some() && usage_file.is_none() {
        return Err(CliError::Usage(
            "pace: --top-up needs --usage-file (the running total it is decided from)".into(),
        ));
    }
    let release_only = match args::value(&flags, "settle") {
        None | Some("actuals") => false,
        Some("release") => true,
        Some(other) => {
            return Err(CliError::Usage(format!("pace: --settle is actuals (the default) or release, not {other:?}")))
        }
    };
    if release_only && (usage_file.is_some() || top_up.is_some()) {
        return Err(CliError::Usage(
            "pace: --settle release holds a lease that is never committed; it takes no --usage-file or --top-up".into(),
        ));
    }
    let detach = match args::value(&flags, "nest") {
        None | Some("auto") => false,
        Some("detach") => true,
        Some(other) => {
            return Err(CliError::Usage(format!("pace: --nest is auto (the default) or detach, not {other:?}")))
        }
    };
    let nest_socket = if detach || release_only {
        None
    } else {
        env("BUCKETTE_PACE_SOCKET").filter(|s| !s.is_empty()).map(PathBuf::from)
    };
    let session = match args::value(&flags, "session") {
        Some(s) => s.to_string(),
        None => {
            let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
            format!("{ms}-{}", std::process::id())
        }
    };
    Ok(Settings {
        base_url,
        api_key,
        bucket,
        class: args::value(&flags, "class").map(str::to_string),
        amounts,
        top_up,
        max_top_ups: whole("max-top-ups", 10)? as u32,
        lease,
        wait: whole("wait", 0)?,
        session,
        host: hostname(),
        usage_file,
        metadata: reservations::metadata(&flags)?,
        parent: env("BUCKETTE_PACE_TRANSACTION_ID").filter(|s| !s.is_empty()),
        release_only,
        nest_socket,
        command,
    })
}

const KNOWN_FLAGS: [&str; 17] = [
    "base-url", "api-key", "api-key-file", "bucket-id", "amounts", "dimension", "amount", "class", "top-up",
    "max-top-ups", "lease", "wait", "session", "usage-file", "metadata", "settle", "nest",
];

fn to_amounts(v: Value) -> Result<Amounts, CliError> {
    let mut out = Amounts::new();
    for (k, n) in v.as_object().cloned().unwrap_or_default() {
        let f = n.as_f64().ok_or_else(|| CliError::Usage(format!("amount for {k} is not a number")))?;
        out.insert(k, f);
    }
    if out.is_empty() {
        return Err(CliError::Usage("pace: amounts name no dimension".into()));
    }
    Ok(out)
}

pub(super) fn hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is valid for its length; gethostname writes at
        // most that many bytes.
        if unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) } == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(s) = std::str::from_utf8(&buf[..end]) {
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
    }
    let name = if cfg!(windows) { "COMPUTERNAME" } else { "HOSTNAME" };
    std::env::var(name).unwrap_or_else(|_| "unknown-host".into())
}

fn say(msg: &str) {
    eprintln!("buckette pace: {msg}");
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn number(f: f64) -> Value {
    // Round away binary noise (0.1 + 0.2) so the server sees what was meant.
    let r = (f * 1e9).round() / 1e9;
    if r.fract() == 0.0 && r.abs() < 1e15 {
        json!(r as i64)
    } else {
        json!(r)
    }
}

fn amounts_json(a: &Amounts) -> Value {
    Value::Object(a.iter().map(|(k, v)| (k.clone(), number(*v))).collect::<Map<_, _>>())
}

// ─── the run ─────────────────────────────────────────────────────────────────

struct Shared {
    holds: Vec<Hold>,
    top_ups: u32,
    top_up_quiet_until: u64,
    /// The core answered that it has no grow route: top up with a second
    /// hold from then on.
    no_grow: bool,
    /// Nested paces drawing on this run's holds, by transaction id.
    children: BTreeMap<String, nest::Child>,
    child_grows: u32,
}

/// Reserve, run, settle. Returns the exit status to use.
pub fn run(s: &Settings) -> Result<i32, CliError> {
    let client = Client::new(s.base_url.clone(), s.api_key.clone());
    let tx = s.transaction_id();

    if let Some(p) = &s.usage_file {
        // A usage file at this path belongs to an earlier run: read now, it
        // would be this run's actuals (and a top-up decided from them).
        match std::fs::remove_file(p) {
            Ok(()) => say(&format!("removed the usage file an earlier run left at {}", p.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(CliError::Usage(format!(
                    "pace: the usage file {} exists and cannot be removed ({e}); pick another --usage-file",
                    p.display()
                )))
            }
        }
    }
    let started_at = now_unix();

    // The socket nested paces reach this run on, before anything is held. A
    // lease (--settle release) has no books to share.
    let server = if s.release_only {
        None
    } else {
        Some(nest::bind().map_err(|e| {
            CliError::Api(format!("pace: {e}. A pace started inside this one could not draw on its hold, so nothing was run"))
        })?)
    };

    let mut upstream = s.nest_socket.clone();
    let first = match upstream.clone() {
        Some(sock) => match reserve_from_parent(&sock, s, &tx)? {
            Nested::Granted(h) => h,
            Nested::Refused => return Ok(EXIT_REFUSED),
            Nested::OtherTarget(why) => {
                say(&format!("not nested: {why}; this run holds on bucket {} on its own", s.bucket));
                upstream = None;
                match reserve_start(&client, s, &tx)? {
                    Some(h) => h,
                    None => return Ok(EXIT_REFUSED),
                }
            }
        },
        None => match reserve_start(&client, s, &tx)? {
            Some(h) => h,
            None => return Ok(EXIT_REFUSED),
        },
    };
    match &upstream {
        Some(_) => say(&format!(
            "holding {} from the pace around this one (its reservation {}, in {}; transaction {tx})",
            amounts_json(&first.amounts),
            first.id,
            s.class.as_deref().unwrap_or("its key's class"),
        )),
        None => say(&format!(
            "holding {} on bucket {} as {} (reservation {}, transaction {tx})",
            amounts_json(&first.amounts),
            s.bucket,
            s.class.as_deref().unwrap_or("the key's class"),
            first.id
        )),
    }

    let shared = Arc::new(Mutex::new(Shared {
        holds: vec![first.clone()],
        top_ups: 0,
        top_up_quiet_until: 0,
        no_grow: false,
        children: BTreeMap::new(),
        child_grows: 0,
    }));
    let grow_lock = Arc::new(Mutex::new(()));
    let stop = Arc::new(AtomicBool::new(false));

    let mut cmd = std::process::Command::new(&s.command[0]);
    cmd.args(&s.command[1..])
        .env("BUCKETTE_PACE_BASE_URL", &s.base_url)
        .env("BUCKETTE_PACE_BUCKET_ID", &s.bucket)
        .env("BUCKETTE_PACE_RESERVATION_ID", &first.id)
        .env("BUCKETTE_PACE_TRANSACTION_ID", &tx)
        .env("BUCKETTE_PACE_SESSION", &s.session)
        .env("BUCKETTE_PACE_CLASS", s.class.as_deref().unwrap_or(""))
        .env("BUCKETTE_PACE_STARTED_AT", started_at.to_string());
    if let Some(p) = &s.usage_file {
        cmd.env("BUCKETTE_PACE_USAGE_FILE", p);
    }
    // A lease leaves the variable as it found it: a pace inside a heavy-job
    // slot still reaches the session's pace around both.
    if let Some(srv) = &server {
        cmd.env("BUCKETTE_PACE_SOCKET", &srv.path);
    }

    let lite = SettingsLite::from(s, upstream.clone());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            say(&format!("cannot start {}: {e}; releasing the hold", s.command[0]));
            match &upstream {
                Some(sock) => {
                    let req = json!({"op": "settle", "child": tx, "used": {}});
                    if let Err(e) = nest::ask(sock, &req) {
                        say(&format!("telling the pace around this one failed ({e}); it counts this run at its grant"));
                    }
                }
                None => {
                    if let Err(e) = client.delete_no_content(&format!("/buckets/{}/reservations/{}", s.bucket, first.id)) {
                        say(&format!("release of {} failed ({e}); it lapses at its expiry", first.id));
                    }
                }
            }
            return Ok(127);
        }
    };
    signals::forward_to(child.id() as i32);

    let keeper = {
        let (shared, stop, grow_lock, lite) = (shared.clone(), stop.clone(), grow_lock.clone(), lite.clone());
        std::thread::spawn(move || keep(&lite, &shared, &grow_lock, &stop))
    };
    let serving = server.map(|srv| {
        let (shared, stop, grow_lock, lite) = (shared.clone(), stop.clone(), grow_lock.clone(), lite.clone());
        std::thread::spawn(move || srv.serve(&stop, &mut |req| serve_child(&lite, &shared, &grow_lock, req)))
    });

    let status = child.wait().map_err(|e| CliError::Api(format!("waiting for the command failed: {e}")))?;
    signals::forward_to(0);
    stop.store(true, Ordering::SeqCst);
    let _ = keeper.join();
    if let Some(t) = serving {
        let _ = t.join();
    }

    let code = exit_code(&status);
    let (holds, children) = shared.lock().map(|g| (g.holds.clone(), g.children.clone())).unwrap_or_default();
    let ok = match &upstream {
        Some(sock) => settle_upstream(sock, s, &tx, &holds, &children),
        None => settle(&client, s, &tx, &holds, &children),
    };
    Ok(if !ok && code == 0 { 2 } else { code })
}

pub(super) fn exit_code(status: &std::process::ExitStatus) -> i32 {
    if let Some(c) = status.code() {
        return c;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

/// The first hold. `Ok(None)`: refused for longer than `--wait`, said on
/// stderr, nothing run.
fn reserve_start(client: &Client, s: &Settings, tx: &str) -> Result<Option<Hold>, CliError> {
    let deadline = Instant::now() + Duration::from_secs(s.wait);
    loop {
        match reserve(client, s, &s.amounts, tx)? {
            Ok(h) => return Ok(Some(h)),
            Err(why) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    say(&format!("not started: {why}"));
                    if let Ok(eta) = eta_line(client, s) {
                        say(&eta);
                    }
                    return Ok(None);
                }
                // At most 15 s apart: an eta is often a hold's expiry, and a slot
                // released early would otherwise sit free until then.
                let nap = eta_seconds(client, s).unwrap_or(15).clamp(5, 15).min(left.as_secs().max(1));
                say(&format!("refused ({why}); trying again in {nap}s ({}s of --wait left)", left.as_secs()));
                std::thread::sleep(Duration::from_secs(nap));
            }
        }
    }
}

/// One reserve. The outer `Err` is a failure to ask; the inner one a
/// refusal, with why.
fn reserve(client: &Client, s: &Settings, amounts: &Amounts, tx: &str) -> Result<Result<Hold, String>, CliError> {
    let body = json!({
        "rrvAmounts": amounts_json(amounts),
        "rrvMode": {"tag": "Strict"},
        "rrvExpiresAt": reservations::iso8601(now_unix() + s.lease),
        "rrvTransactionId": tx,
        "rrvClass": s.class,
        "rrvNonce": null,
    });
    let outcome = match client.post(&format!("/buckets/{}/reservations", s.bucket), &body) {
        Ok(o) => o,
        Err(CliError::Api(m)) if crate::error::is_transaction_id_used(&m) => {
            // An earlier answer was lost (or the session id was reused):
            // adopt the active hold that carries it, else say so.
            // One page of the most a page holds (a buckette-core that pages
            // the list answers 100 by default; an older one ignores it).
            let rows = client.get(&format!("/buckets/{}/reservations?limit=500", s.bucket))?;
            return match rows
                .as_array()
                .and_then(|a| a.iter().find(|r| r.get("rvTransactionId").and_then(Value::as_str) == Some(tx)))
            {
                Some(r) => Ok(Ok(hold_of(r)?)),
                None => Err(CliError::Api(format!(
                    "{m}\n  transaction id {tx} was used before and holds nothing now: pass another --session"
                ))),
            };
        }
        Err(CliError::Api(m)) if crate::error::is_idempotency_key_mismatch(&m) => {
            // The session id was used by another run, for other amounts, a
            // class or a bucket.
            return Err(CliError::Api(format!(
                "{m}\n  transaction id {tx} was used before for a different reserve: pass another --session"
            )));
        }
        // A bucket at its gate on every dimension is Depleted, and refuses
        // with a 422 rather than a shortfall: still a refusal, not a fault.
        Err(CliError::Api(m)) if m.contains("\"errCode\":\"depleted\"") => {
            return Ok(Err(format!("bucket {} is depleted (at its overage line or zero on every gated dimension)", s.bucket)))
        }
        Err(e) => return Err(e),
    };
    match outcome.get("tag").and_then(Value::as_str) {
        Some("ReserveSuccess") => Ok(Ok(hold_of(outcome.get("rsReservation").unwrap_or(&Value::Null))?)),
        Some("ReserveShortfall") => {
            let mut why = format!(
                "shortfall {}, available {}",
                outcome.get("roShortfall").unwrap_or(&Value::Null),
                outcome.get("roAvailable").unwrap_or(&Value::Null)
            );
            if let Some(p) = outcome.get("roProtection").filter(|p| p.get("cpProtected") == Some(&Value::Bool(true))) {
                why.push_str(&format!(", held back by the class floor {p}"));
            }
            Ok(Err(why))
        }
        _ => Err(CliError::Api(format!("unexpected reserve answer: {outcome}"))),
    }
}

fn hold_of(r: &Value) -> Result<Hold, CliError> {
    let id = r
        .get("rvId")
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::Api(format!("reservation without an id: {r}")))?
        .to_string();
    Ok(Hold { id, amounts: to_amounts(r.get("rvAmounts").cloned().unwrap_or(Value::Null))? })
}

fn eta_body(s: &Settings) -> Value {
    json!({ "etqAmounts": amounts_json(&s.amounts), "etqClass": s.class })
}

fn eta_seconds(client: &Client, s: &Settings) -> Option<u64> {
    let eta = client.post(&format!("/buckets/{}/eta", s.bucket), &eta_body(s)).ok()?;
    eta.get("seOverall")?.get("eaSeconds")?.as_u64()
}

fn eta_line(client: &Client, s: &Settings) -> Result<String, CliError> {
    let eta = client.post(&format!("/buckets/{}/eta", s.bucket), &eta_body(s))?;
    Ok(consume::format_eta(Some(&eta)))
}

/// The start of a nested run.
enum Nested {
    Granted(Hold),
    /// Refused for longer than `--wait` (said).
    Refused,
    /// The parent paces another bucket: hold on your own.
    OtherTarget(String),
}

/// The first hold of a nested run, from the pace around it, retried like
/// `reserve_start` while refused.
fn reserve_from_parent(sock: &std::path::Path, s: &Settings, tx: &str) -> Result<Nested, CliError> {
    let deadline = Instant::now() + Duration::from_secs(s.wait);
    let req = nest::reserve_request(tx, s.class.as_deref(), &s.base_url, &s.bucket, &s.amounts);
    loop {
        match nest::grant_of(&nest::ask(sock, &req)?)? {
            nest::Grant::Granted { reservation } => {
                return Ok(Nested::Granted(Hold { id: reservation, amounts: s.amounts.clone() }))
            }
            nest::Grant::OtherTarget(why) => return Ok(Nested::OtherTarget(why)),
            nest::Grant::Fatal(why) => return Err(CliError::Usage(format!("pace: {why}"))),
            nest::Grant::Refused(why) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    say(&format!("not started: the pace around this one could not grow its hold for it ({why})"));
                    return Ok(Nested::Refused);
                }
                let nap = left.as_secs().clamp(1, 15);
                say(&format!("refused by the pace around this one ({why}); trying again in {nap}s"));
                std::thread::sleep(Duration::from_secs(nap));
            }
        }
    }
}

/// What the keeper and serving threads need, owned.
#[derive(Clone)]
struct SettingsLite {
    base_url: String,
    api_key: String,
    bucket: String,
    class: Option<String>,
    lease: u64,
    top_up: Option<Amounts>,
    max_top_ups: u32,
    usage_file: Option<PathBuf>,
    tx: String,
    /// The pace this run draws on, if nested.
    upstream: Option<PathBuf>,
}

impl SettingsLite {
    fn from(s: &Settings, upstream: Option<PathBuf>) -> Self {
        Self {
            base_url: s.base_url.clone(),
            api_key: s.api_key.clone(),
            bucket: s.bucket.clone(),
            class: s.class.clone(),
            lease: s.lease,
            top_up: s.top_up.clone(),
            max_top_ups: s.max_top_ups,
            usage_file: s.usage_file.clone(),
            tx: s.transaction_id(),
            upstream,
        }
    }
}

/// This run's own use so far (nothing when unknown).
fn own_so_far(s: &SettingsLite) -> Amounts {
    s.usage_file.as_deref().and_then(|p| read_usage(p).ok().flatten()).unwrap_or_default()
}

/// While the command runs: refresh every hold each third of a lease (not
/// when nested: the parent refreshes), and top up when the usage nears what
/// is held for this run itself (what its children were granted aside).
fn keep(s: &SettingsLite, shared: &Mutex<Shared>, grow_lock: &Mutex<()>, stop: &AtomicBool) {
    let client = Client::new(s.base_url.clone(), s.api_key.clone());
    let refresh_every = Duration::from_secs(s.lease / 3);
    let mut last_refresh = Instant::now();
    let mut failures = 0u32;
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(500));
        if s.upstream.is_none() && last_refresh.elapsed() >= refresh_every {
            last_refresh = Instant::now();
            let ids: Vec<String> = shared.lock().map(|g| g.holds.iter().map(|h| h.id.clone()).collect()).unwrap_or_default();
            let expires = reservations::iso8601(now_unix() + s.lease);
            for id in ids {
                match client.post(
                    &format!("/buckets/{}/reservations/{id}/refresh", s.bucket),
                    &json!({ "rfrExpiresAt": expires }),
                ) {
                    Ok(_) => failures = 0,
                    Err(e) => {
                        failures += 1;
                        say(&format!(
                            "refresh of reservation {id} failed ({e}); {}",
                            if failures >= 3 {
                                "three in a row: the hold may lapse at its expiry; the command keeps running and is settled at the end"
                            } else {
                                "trying again next time"
                            }
                        ));
                    }
                }
            }
        }
        if let (Some(top_up), Some(path)) = (&s.top_up, &s.usage_file) {
            let Ok(Some(used)) = read_usage(path) else { continue };
            // One grow decision at a time: a nested pace's ask is decided
            // from the same books.
            let Ok(_decide) = grow_lock.lock() else { continue };
            let (mine, n, quiet) = match shared.lock() {
                Ok(g) => (nest::room(&total(&g.holds), &nest::claimed(&g.children), &Amounts::new()), g.top_ups, g.top_up_quiet_until),
                Err(_) => continue,
            };
            if n >= s.max_top_ups || now_unix() < quiet || !needs_top_up(&used, &mine) {
                continue;
            }
            let tx = format!("{}:top-up:{}", s.tx, n + 1);
            let answer = add(s, shared, top_up, &tx);
            let mut g = match shared.lock() {
                Ok(g) => g,
                Err(_) => continue,
            };
            match answer {
                Ok(Ok(line)) => {
                    say(&format!("used {}: {line}", amounts_json(&used)));
                    g.top_ups += 1;
                }
                Ok(Err(why)) => {
                    say(&format!(
                        "used {} of {} held; a top-up of {} was refused ({why}); the command keeps running, the excess is booked at the end",
                        amounts_json(&used),
                        amounts_json(&mine),
                        amounts_json(top_up),
                    ));
                    g.top_up_quiet_until = now_unix() + 60;
                    // A refused reserve does not use its transaction id up
                    // on every server; count it so the next try has its own.
                    g.top_ups += 1;
                }
                Err(e) => {
                    say(&format!("top-up failed ({e}); trying again in a minute"));
                    g.top_up_quiet_until = now_unix() + 60;
                    g.top_ups += 1;
                }
            }
        }
    }
}

/// Add `amounts` to what this run holds: ask the pace around it when
/// nested; else grow the last hold (`tx` is the grow's transaction id), or,
/// on a buckette-core without the grow route, take a second hold. `Ok(Ok)`
/// says what was done, `Ok(Err)` why it was refused.
fn add(s: &SettingsLite, shared: &Mutex<Shared>, amounts: &Amounts, tx: &str) -> Result<Result<String, String>, CliError> {
    if let Some(sock) = &s.upstream {
        let req = json!({"op": "grow", "child": s.tx, "amounts": amounts_json(amounts)});
        return match nest::grant_of(&nest::ask(sock, &req)?)? {
            nest::Grant::Granted { .. } => {
                let mut g = shared.lock().map_err(|_| CliError::Api("pace: lock poisoned".into()))?;
                let h = g.holds.first_mut().ok_or_else(|| CliError::Api("pace: no hold".into()))?;
                nest::add_to(&mut h.amounts, amounts);
                Ok(Ok(format!("the pace around this one granted {} more, {} in all", amounts_json(amounts), amounts_json(&h.amounts))))
            }
            nest::Grant::Refused(why) | nest::Grant::Fatal(why) | nest::Grant::OtherTarget(why) => Ok(Err(why)),
        };
    }
    let client = Client::new(s.base_url.clone(), s.api_key.clone());
    let target = match shared.lock() {
        Ok(g) if !g.no_grow => g.holds.last().map(|h| h.id.clone()),
        Ok(_) => None,
        Err(_) => return Err(CliError::Api("pace: lock poisoned".into())),
    };
    let mut grew = None;
    let answer = match target {
        Some(rid) => {
            let body = json!({ "grqAmounts": amounts_json(amounts), "grqTransactionId": tx });
            match client.post(&format!("/buckets/{}/reservations/{rid}/grow", s.bucket), &body) {
                Err(CliError::Api(m)) if reservations::route_missing(&m) => {
                    say("this buckette-core has no grow route (an older release): topping up with a second hold");
                    if let Ok(mut g) = shared.lock() {
                        g.no_grow = true;
                    }
                    reserve_top_up(&client, s, amounts, tx)
                }
                other => {
                    grew = Some(rid);
                    other
                }
            }
        }
        None => reserve_top_up(&client, s, amounts, tx),
    }?;
    if answer.get("tag").and_then(Value::as_str) != Some("ReserveSuccess") {
        return Ok(Err(match answer.get("roShortfall") {
            Some(short) => format!("shortfall {short}, available {}", answer.get("roAvailable").unwrap_or(&Value::Null)),
            None => answer.to_string(),
        }));
    }
    let h = hold_of(answer.get("rsReservation").unwrap_or(&Value::Null))?;
    let mut g = shared.lock().map_err(|_| CliError::Api("pace: lock poisoned".into()))?;
    Ok(Ok(match grew.and_then(|rid| g.holds.iter_mut().find(|x| x.id == rid)) {
        Some(held) => {
            held.amounts = h.amounts.clone();
            format!("grew reservation {} by {} to {}", h.id, amounts_json(amounts), amounts_json(&h.amounts))
        }
        None => {
            let line = format!("topped up with {} (reservation {})", amounts_json(&h.amounts), h.id);
            g.holds.push(h);
            line
        }
    }))
}

/// One request from a nested pace (`nest::answer` decides; this supplies
/// the books and the grow).
fn serve_child(s: &SettingsLite, shared: &Mutex<Shared>, grow_lock: &Mutex<()>, req: &Value) -> Value {
    let Ok(_decide) = grow_lock.lock() else { return json!({"answer": "error", "why": "lock poisoned"}) };
    let own = own_so_far(s);
    let (held, reservation, mut children) = match shared.lock() {
        Ok(mut g) => (
            total(&g.holds),
            g.holds.first().map(|h| h.id.clone()).unwrap_or_default(),
            std::mem::take(&mut g.children),
        ),
        Err(_) => return json!({"answer": "error", "why": "lock poisoned"}),
    };
    let books = nest::Books { class: s.class.as_deref(), base_url: &s.base_url, bucket: &s.bucket, held, own, reservation };
    let mut grow = |amounts: &Amounts| -> Result<Result<(), String>, CliError> {
        let n = match shared.lock() {
            Ok(mut g) => {
                g.child_grows += 1;
                g.child_grows
            }
            Err(_) => return Err(CliError::Api("pace: lock poisoned".into())),
        };
        let line = add(s, shared, amounts, &format!("{}:child:{n}", s.tx))?;
        Ok(line.map(|l| say(&format!("for a nested pace: {l}"))))
    };
    let out = nest::answer(&books, &mut children, req, &mut grow);
    let child = req.get("child").and_then(Value::as_str).unwrap_or("?");
    let op = req.get("op").and_then(Value::as_str).unwrap_or("?");
    match out.get("answer").and_then(Value::as_str) {
        Some("granted") => say(&format!("nested pace {child}: {op} {} granted", req.get("amounts").unwrap_or(&Value::Null))),
        Some("ok") => say(&format!("nested pace {child} reported {}", req.get("used").unwrap_or(&Value::Null))),
        _ => say(&format!("nested pace {child}: {op} answered {out}")),
    }
    if let Ok(mut g) = shared.lock() {
        g.children = children;
    }
    out
}

/// A top-up as a hold of its own (a core without the grow route).
fn reserve_top_up(client: &Client, s: &SettingsLite, top_up: &Amounts, tx: &str) -> Result<Value, CliError> {
    let body = json!({
        "rrvAmounts": amounts_json(top_up),
        "rrvMode": {"tag": "Strict"},
        "rrvExpiresAt": reservations::iso8601(now_unix() + s.lease),
        "rrvTransactionId": tx,
        "rrvClass": s.class,
        "rrvNonce": null,
    });
    client.post(&format!("/buckets/{}/reservations", s.bucket), &body)
}

pub fn total(holds: &[Hold]) -> Amounts {
    let mut t = Amounts::new();
    for h in holds {
        for (k, v) in &h.amounts {
            *t.entry(k.clone()).or_default() += v;
        }
    }
    t
}

pub fn needs_top_up(used: &Amounts, held: &Amounts) -> bool {
    held.iter().any(|(k, h)| used.get(k).is_some_and(|u| *u >= TOP_UP_AT * h))
}

/// The usage file: a JSON object of dimension to the run's running total.
/// `Ok(None)`: not written yet.
pub fn read_usage(path: &std::path::Path) -> Result<Option<Amounts>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let v: Value = serde_json::from_str(&raw).map_err(|e| format!("{} is not JSON: {e}", path.display()))?;
    let obj = v.as_object().ok_or_else(|| format!("{} is not a JSON object of dimension to amount", path.display()))?;
    let mut out = Amounts::new();
    for (k, n) in obj {
        match n.as_f64() {
            Some(f) if f >= 0.0 => {
                out.insert(k.clone(), f);
            }
            _ => return Err(format!("{}: the amount for {k} is not a non-negative number", path.display())),
        }
    }
    Ok(Some(out))
}

/// How to settle each hold given the actual amounts, and what is left to
/// consume (a dimension no hold covers). `None` actuals: commit every hold
/// in full, nothing left.
///
/// Each hold commits what it covers of the use, `0` for a held dimension
/// with none left; what is past every hold of a dimension goes on the last
/// hold holding it, as a commit above the hold (buckette-core accepts that
/// on a `MeteredOverage` dimension; `settle` falls back to a consume when it
/// does not). A hold with nothing to commit is released.
pub fn plan(holds: &[Hold], actual: Option<&Amounts>) -> (Vec<Settle>, Amounts) {
    let Some(actual) = actual else {
        return (holds.iter().map(|_| Settle::CommitAll).collect(), Amounts::new());
    };
    let mut left: Amounts = actual.iter().filter(|(_, v)| **v > 0.0).map(|(k, v)| (k.clone(), *v)).collect();
    let mut shares: Vec<Amounts> = Vec::new();
    for h in holds {
        let share: Amounts = h
            .amounts
            .iter()
            .map(|(k, held)| (k.clone(), left.get(k).copied().unwrap_or(0.0).min(*held).max(0.0)))
            .collect();
        for (k, v) in &share {
            if let Some(l) = left.get_mut(k) {
                *l -= v;
            }
        }
        shares.push(share);
    }
    for (k, v) in left.iter_mut() {
        if *v <= 1e-9 {
            continue;
        }
        if let Some(i) = holds.iter().rposition(|h| h.amounts.contains_key(k)) {
            *shares[i].get_mut(k).expect("the hold holds it") += *v;
            *v = 0.0;
        }
    }
    left.retain(|_, v| *v > 1e-9);
    let steps = shares
        .into_iter()
        .map(|share| if share.values().all(|v| *v <= 1e-9) { Settle::Release } else { Settle::Commit(share) })
        .collect();
    (steps, left)
}

/// `want` split at the hold: what the hold covers, and what is past it.
pub fn split_at_hold(want: &Amounts, held: &Amounts) -> (Amounts, Amounts) {
    let mut within = Amounts::new();
    let mut past = Amounts::new();
    for (k, v) in want {
        let h = held.get(k).copied().unwrap_or(0.0);
        within.insert(k.clone(), v.min(h));
        if *v - h > 1e-9 {
            past.insert(k.clone(), *v - h);
        }
    }
    (within, past)
}

/// buckette-core refused the part of a commit past its hold, and the hold
/// itself still commits: past the overage line (409), not a
/// `MeteredOverage` dimension or an older buckette-core release (400; an
/// even older one also refuses the `0`s first, "must be
/// positive"), or the bucket not active (422, which gates only the excess).
fn past_hold_refused(m: &str) -> bool {
    m.contains("exceeds held amount")
        || m.contains("must be positive")
        || m.contains("insufficient_resources")
        || m.contains("\"errCode\":\"depleted\"")
        || m.contains("\"errCode\":\"bucket_not_active\"")
}

/// What a 409 `insufficient_resources` names: per dimension, how much less
/// to commit for the commit to pass (`errDetails`). `None` for any other
/// refusal, or a body without that map.
pub fn refused_by(m: &str) -> Option<Amounts> {
    if !m.contains("insufficient_resources") {
        return None;
    }
    let body: Value = serde_json::from_str(&m[m.find('{')?..]).ok()?;
    let details = body.get("errDetails")?.as_object()?;
    let out: Amounts = details.iter().filter_map(|(k, v)| v.as_f64().map(|f| (k.clone(), f))).collect();
    (!out.is_empty()).then_some(out)
}

/// The dimensions of `bucket` that book overrun (`raOverrunLimit`, set on a
/// MeteredOverage dimension of a buckette-core that has overrun). An older
/// core never sends the key, so an empty answer is "this core, or this
/// dimension, does not overrun"; a failed read is said and counts as empty.
fn overrun_dimensions(client: &Client, bucket: &str) -> std::collections::BTreeSet<String> {
    match client.get(&format!("/buckets/{bucket}")) {
        Ok(b) => b
            .get("bucketResources")
            .and_then(Value::as_object)
            .map(|r| {
                r.iter()
                    .filter(|(_, ra)| ra.get("raOverrunLimit").is_some_and(|v| !v.is_null()))
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default(),
        Err(e) => {
            say(&format!("reading bucket {bucket} to see whether it books overrun failed ({e}); settling the old way"));
            Default::default()
        }
    }
}

/// After a commit past the hold was refused 409 with `refused` per
/// dimension: the commit to try once more, `want` less what was refused
/// (never below what the hold covers), and of what was refused, the part
/// on a dimension that books overrun (past its `raOverrunLimit`: recorded
/// in the commit's metadata, never consumed) and the rest (consumed in the
/// class, as before). `None` when no refused dimension books overrun: the
/// caller settles the old way.
pub fn past_overrun_limit(
    want: &Amounts,
    within: &Amounts,
    refused: &Amounts,
    overruns: &std::collections::BTreeSet<String>,
) -> Option<(Amounts, Amounts, Amounts)> {
    if !refused.keys().any(|k| overruns.contains(k)) {
        return None;
    }
    let mut retry = want.clone();
    let mut unrecorded = Amounts::new();
    let mut rest = Amounts::new();
    for (k, r) in refused {
        let Some(w) = retry.get_mut(k) else { continue };
        let floor = within.get(k).copied().unwrap_or(0.0);
        let cut = r.min(*w - floor).max(0.0);
        *w -= cut;
        if cut > 1e-9 {
            if overruns.contains(k) {
                unrecorded.insert(k.clone(), cut);
            } else {
                rest.insert(k.clone(), cut);
            }
        }
    }
    Some((retry, unrecorded, rest))
}

/// Commit `want` on hold `h`, falling back as `plan` says. Returns what the
/// commit said (or why it failed) and what is left to consume in the class.
///
/// A buckette-core with overrun takes the whole
/// use in that first commit on a dimension with `raOverrunLimit`: what the
/// line leaves is booked as overrun (`coOverrun`), and nothing is consumed.
/// Past the overrun limit it answers 409 with how much less to commit;
/// when the bucket shows a refused dimension carrying `raOverrunLimit`,
/// that is such a core, and the hold is committed once more with that much
/// less, the refused part named in the commit's metadata
/// (`pastOverrunLimit`) and said. Any other refusal (an older core, a
/// dimension that does not overrun) settles the old way: commit the hold,
/// consume the rest under `<tx>:excess`.
fn commit_hold(client: &Client, bucket: &str, path: &str, h: &Hold, want: &Amounts, meta: &Value) -> (Result<String, CliError>, Amounts) {
    let post_with = |a: &Amounts, meta: &Value| {
        client.post(&format!("{path}/commit"), &json!({ "crqAmounts": amounts_json(a), "crqMetadata": meta }))
    };
    let post = |a: &Amounts| post_with(a, meta);
    let (within, past) = split_at_hold(want, &h.amounts);
    let mut moved = Amounts::new();
    if !past.is_empty() {
        match post(want) {
            Ok(o) => {
                return (
                    Ok(format!(
                        "committed {} of {} ({} past the hold): {}",
                        amounts_json(want),
                        h.id,
                        amounts_json(&past),
                        overage_note(&o)
                    )),
                    moved,
                )
            }
            Err(CliError::Api(m)) if past_hold_refused(&m) => {
                let overrun = refused_by(&m).and_then(|refused| {
                    past_overrun_limit(want, &within, &refused, &overrun_dimensions(client, bucket))
                });
                if let Some((retry, unrecorded, rest)) = overrun {
                    let mut meta2 = meta.clone();
                    if let Some(o) = meta2.as_object_mut() {
                        o.insert("pastOverrunLimit".into(), amounts_json(&unrecorded));
                    }
                    say(&format!(
                        "the commit of {} on {} went past the overrun limit by {}; committing {} (that part is named in the commit's metadata as pastOverrunLimit, not booked)",
                        amounts_json(want),
                        h.id,
                        amounts_json(&unrecorded),
                        amounts_json(&retry)
                    ));
                    match post_with(&retry, &meta2) {
                        Ok(o) => {
                            return (
                                Ok(format!("committed {} of {}: {}", amounts_json(&retry), h.id, overage_note(&o))),
                                rest,
                            )
                        }
                        Err(CliError::Api(m2)) if past_hold_refused(&m2) => {
                            say(&format!("that commit was refused too ({m2}); committing the hold and consuming the rest in the class"));
                            moved = past;
                        }
                        Err(e) => return (Err(e), past),
                    }
                } else {
                    say(&format!(
                        "the commit of {} past hold {} was refused ({m}); committing the hold and consuming the rest in the class",
                        amounts_json(&past),
                        h.id
                    ));
                    moved = past;
                }
            }
            // Not answered: the hold lapses at its expiry, so book the part
            // past it as before; the failure is said by the caller.
            Err(e) => return (Err(e), past),
        }
    }
    match post(&within) {
        Ok(o) => (Ok(format!("committed {} of {}: {}", amounts_json(&within), h.id, overage_note(&o))), moved),
        // A release older than 2026-11-01 refuses a 0: release the hold and
        // consume what it covered.
        Err(CliError::Api(m)) if m.contains("must be positive") => {
            for (k, v) in within.iter().filter(|(_, v)| **v > 1e-9) {
                *moved.entry(k.clone()).or_default() += v;
            }
            let released = client.delete_no_content(path).map(|_| {
                format!("released {} (this buckette-core refuses a 0 in a commit; its use is consumed instead)", h.id)
            });
            (released, moved)
        }
        Err(e) => (Err(e), moved),
    }
}

/// Settle every hold and book the excess. `false` when a call failed in a
/// way that leaves the books wrong (said on stderr).
fn settle(client: &Client, s: &Settings, tx: &str, holds: &[Hold], children: &BTreeMap<String, nest::Child>) -> bool {
    if s.release_only {
        let mut ok = true;
        for h in holds {
            match client.delete_no_content(&format!("/buckets/{}/reservations/{}", s.bucket, h.id)) {
                Ok(_) => say(&format!("released {} (--settle release)", h.id)),
                Err(e) => {
                    ok = false;
                    say(&format!("releasing {} failed: {e}; it lapses at its expiry", h.id));
                }
            }
        }
        return ok;
    }
    let actual = with_children(own_actuals(s), children);
    let mut meta = match &s.metadata {
        Some(Value::Object(m)) => m.clone(),
        Some(other) => {
            let mut m = Map::new();
            m.insert("metadata".into(), other.clone());
            m
        }
        None => Map::new(),
    };
    meta.insert("pace".into(), json!(tx));
    meta.insert("session".into(), json!(s.session));
    meta.insert("host".into(), json!(s.host));
    if let Some(p) = &s.parent {
        meta.insert("parent".into(), json!(p));
    }
    if actual.is_none() {
        meta.insert("actuals".into(), json!("none: the hold was committed"));
    }
    if !children.is_empty() {
        let nested: Map<String, Value> =
            children.iter().map(|(k, c)| (k.clone(), amounts_json(c.settled.as_ref().unwrap_or(&c.granted)))).collect();
        meta.insert("nested".into(), Value::Object(nested));
    }
    let meta = Value::Object(meta);

    let (steps, mut excess) = plan(holds, actual.as_ref());
    let mut ok = true;
    for (h, step) in holds.iter().zip(steps) {
        let path = format!("/buckets/{}/reservations/{}", s.bucket, h.id);
        let result = match &step {
            Settle::Release => client.delete_no_content(&path).map(|_| format!("released {}", h.id)),
            Settle::CommitAll => client
                .post(&format!("{path}/commit"), &json!({ "crqMetadata": meta }))
                .map(|o| format!("committed {} in full: {}", h.id, overage_note(&o))),
            Settle::Commit(a) => {
                let (result, moved) = commit_hold(client, &s.bucket, &path, h, a, &meta);
                for (k, v) in moved {
                    *excess.entry(k).or_default() += v;
                }
                result
            }
        };
        match result {
            Ok(line) => say(&line),
            Err(e) => {
                ok = false;
                say(&format!(
                    "settling {} failed: {e}. If it is still active it lapses at its expiry, consuming nothing",
                    h.id
                ));
            }
        }
    }
    if !excess.is_empty() {
        let body = json!({
            "crAmounts": amounts_json(&excess),
            "crMode": {"tag": "Strict"},
            "crClass": s.class,
            "crIdempotencyKey": format!("{tx}:excess"),
            "crMetadata": meta,
        });
        match client.post(&format!("/buckets/{}/consume", s.bucket), &body) {
            Ok(o) if o.get("tag").and_then(Value::as_str) == Some("ConsumeSuccess") => {
                say(&format!("consumed {} past the holds in the class: {}", amounts_json(&excess), overage_note(&o)))
            }
            Ok(o) => say(&format!(
                "the excess {} was refused (shortfall {}); buckette measured it as a shortfall of this class",
                amounts_json(&excess),
                o.get("coShortfall").unwrap_or(&Value::Null)
            )),
            Err(e) => {
                ok = false;
                say(&format!("booking the excess {} failed: {e}", amounts_json(&excess)));
            }
        }
    }
    ok
}

/// This run's own use, read from the usage file at its end. `None`: no
/// actuals, and why is said (every hold then counts in full).
fn own_actuals(s: &Settings) -> Option<Amounts> {
    match &s.usage_file {
        None => {
            say("no --usage-file: every hold counts in full (the estimate stands for the actual)");
            None
        }
        Some(p) => match read_usage(p) {
            Ok(Some(a)) => Some(a),
            Ok(None) => {
                say(&format!("the usage file {} was never written: every hold counts in full", p.display()));
                None
            }
            Err(e) => {
                say(&format!("{e}: every hold counts in full"));
                None
            }
        },
    }
}

/// The run's use with what its nested paces used (their report, else their
/// grant, said).
pub fn with_children(own: Option<Amounts>, children: &BTreeMap<String, nest::Child>) -> Option<Amounts> {
    for (k, c) in children.iter().filter(|(_, c)| c.settled.is_none()) {
        say(&format!("nested pace {k} never reported its use: it counts at its grant {}", amounts_json(&c.granted)));
    }
    own.map(|mut o| {
        nest::add_to(&mut o, &nest::claimed(children));
        o
    })
}

/// A nested run's end: report its use (and its children's) to the pace
/// around it, which settles the tree. `false` when that failed.
fn settle_upstream(sock: &std::path::Path, s: &Settings, tx: &str, holds: &[Hold], children: &BTreeMap<String, nest::Child>) -> bool {
    let used = with_children(own_actuals(s), children);
    let req = json!({"op": "settle", "child": tx, "used": used.as_ref().map(amounts_json)});
    match nest::ask(sock, &req) {
        Ok(o) if o.get("answer").and_then(Value::as_str) == Some("ok") => {
            say(&format!(
                "reported {} to the pace around this one (granted {}); it settles the hold",
                used.as_ref().map(amounts_json).unwrap_or_else(|| json!("no actuals: the grant counts in full")),
                amounts_json(&total(holds))
            ));
            true
        }
        Ok(o) => {
            say(&format!("the pace around this one refused the report ({o}); it counts this run at its grant"));
            false
        }
        Err(e) => {
            say(&format!("reporting to the pace around this one failed ({e}); it counts this run at its grant"));
            false
        }
    }
}

fn overage_note(o: &Value) -> String {
    let figure = |k: &str| o.get(k).filter(|v| v.as_object().is_some_and(|m| !m.is_empty()));
    let mut note = format!("remaining {}", o.get("coRemaining").unwrap_or(&Value::Null));
    if let Some(ov) = figure("coOverage") {
        note.push_str(&format!(", overage {ov}"));
    }
    // Used past the line, recorded and never charged (a core with overrun).
    if let Some(or) = figure("coOverrun") {
        note.push_str(&format!(", overrun {or} (recorded, not charged)"));
    }
    note
}

// ─── signals ─────────────────────────────────────────────────────────────────

/// SIGTERM and SIGHUP sent to pace go to the command, and pace settles
/// after it exits. SIGINT is caught and dropped: a terminal's Ctrl-C
/// reaches the whole process group, the command included, and pace stays to
/// settle. A handler (not SIG_IGN) is used so the command does not inherit
/// an ignored signal across exec.
mod signals {
    #[cfg(unix)]
    use std::sync::atomic::{AtomicI32, Ordering};

    #[cfg(unix)]
    static CHILD: AtomicI32 = AtomicI32::new(0);

    #[cfg(unix)]
    extern "C" fn on_signal(sig: libc::c_int) {
        let pid = CHILD.load(Ordering::SeqCst);
        if pid > 0 && sig != libc::SIGINT {
            // SAFETY: kill is async-signal-safe.
            unsafe {
                libc::kill(pid, sig);
            }
        }
    }

    #[cfg(unix)]
    pub fn forward_to(pid: i32) {
        CHILD.store(pid, Ordering::SeqCst);
        if pid > 0 {
            let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            // SAFETY: installing a handler that only calls kill.
            unsafe {
                libc::signal(libc::SIGINT, handler);
                libc::signal(libc::SIGTERM, handler);
                libc::signal(libc::SIGHUP, handler);
            }
        }
    }

    #[cfg(not(unix))]
    pub fn forward_to(_pid: i32) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::receipt::tests as r;

    const BUCKET: &str = "00000005-0000-0006-0000-000700000008";

    fn argv(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    fn a(pairs: &[(&str, f64)]) -> Amounts {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn the_target_is_never_defaulted() {
        let e = parse(&argv(&["--bucket-id", BUCKET, "--amounts", "usd=1", "--api-key", "k", "--", "true"]), &no_env)
            .err()
            .unwrap();
        assert_eq!(e.exit_code(), 3);
        assert!(e.to_string().contains("--base-url"), "{e}");
        let e = parse(&argv(&["--base-url", "http://h", "--bucket-id", BUCKET, "--amounts", "usd=1", "--", "true"]), &no_env)
            .err()
            .unwrap();
        assert_eq!(e.exit_code(), 3);
        assert!(e.to_string().contains("no key"), "{e}");
        let e = parse(&argv(&["--base-url", "http://h", "--api-key", "k", "--amounts", "usd=1", "--", "true"]), &no_env)
            .err()
            .unwrap();
        assert!(e.to_string().contains("--bucket-id"), "{e}");
    }

    #[test]
    fn parse_needs_a_command_and_refuses_unknown_flags() {
        let base = ["--base-url", "http://h", "--api-key", "k", "--bucket-id", BUCKET, "--amounts", "usd=1"];
        assert!(parse(&argv(&base), &no_env).is_err());
        let mut v = base.to_vec();
        v.push("--");
        assert!(parse(&argv(&v), &no_env).is_err());
        let mut v = base.to_vec();
        v.extend(["--alias", "prod", "--", "true"]);
        assert!(parse(&argv(&v), &no_env).err().unwrap().to_string().contains("--alias"));
        let mut v = base.to_vec();
        v.extend(["--top-up", "usd=1", "--", "true"]);
        assert!(parse(&argv(&v), &no_env).err().unwrap().to_string().contains("--usage-file"));

        let mut v = base.to_vec();
        v.extend(["--class", "batch", "--session", "s1", "--", "claude", "-p", "--flag"]);
        let s = parse(&argv(&v), &|k| (k == "BUCKETTE_PACE_TRANSACTION_ID").then(|| "pace:h:parent".to_string())).unwrap();
        assert_eq!(s.command, argv(&["claude", "-p", "--flag"]));
        assert_eq!(s.amounts, a(&[("usd", 1.0)]));
        assert_eq!(s.class.as_deref(), Some("batch"));
        assert_eq!(s.parent.as_deref(), Some("pace:h:parent"));
        assert_eq!(s.transaction_id(), format!("pace:{}:s1", s.host));
    }

    #[test]
    fn nesting_follows_the_socket_unless_detached_or_a_lease() {
        let base = ["--base-url", "http://h", "--api-key", "k", "--bucket-id", BUCKET, "--amounts", "usd=1"];
        let env = |k: &str| (k == "BUCKETTE_PACE_SOCKET").then(|| "/run/p.sock".to_string());
        let with = |extra: &[&'static str]| {
            let mut v = base.to_vec();
            v.extend_from_slice(extra);
            v.extend(["--", "true"]);
            parse(&argv(&v), &env)
        };
        assert_eq!(with(&[]).unwrap().nest_socket, Some(PathBuf::from("/run/p.sock")));
        assert_eq!(with(&["--nest", "auto"]).unwrap().nest_socket, Some(PathBuf::from("/run/p.sock")));
        assert_eq!(with(&["--nest", "detach"]).unwrap().nest_socket, None);
        assert_eq!(with(&["--settle", "release"]).unwrap().nest_socket, None);
        assert!(with(&["--nest", "maybe"]).err().unwrap().to_string().contains("--nest"));
        let mut v = base.to_vec();
        v.extend(["--", "true"]);
        assert_eq!(parse(&argv(&v), &no_env).unwrap().nest_socket, None);
    }

    #[test]
    fn settle_release_is_a_lease_without_usage() {
        let base = ["--base-url", "http://h", "--api-key", "k", "--bucket-id", BUCKET, "--amounts", "slots=1"];
        let mut v = base.to_vec();
        v.extend(["--settle", "release", "--", "true"]);
        assert!(parse(&argv(&v), &no_env).unwrap().release_only);
        let mut v = base.to_vec();
        v.extend(["--", "true"]);
        assert!(!parse(&argv(&v), &no_env).unwrap().release_only);
        let mut v = base.to_vec();
        v.extend(["--settle", "commit", "--", "true"]);
        assert!(parse(&argv(&v), &no_env).err().unwrap().to_string().contains("--settle"));
        let mut v = base.to_vec();
        v.extend(["--settle", "release", "--usage-file", "/tmp/u", "--", "true"]);
        assert!(parse(&argv(&v), &no_env).err().unwrap().to_string().contains("--usage-file"));
    }

    #[test]
    fn plan_commits_what_was_used_and_puts_the_rest_on_the_last_hold() {
        let holds = vec![
            Hold { id: "h1".into(), amounts: a(&[("usd", 2.0)]) },
            Hold { id: "h2".into(), amounts: a(&[("usd", 2.0)]) },
        ];
        // under the first hold: commit part of it, release the second
        assert_eq!(plan(&holds, Some(&a(&[("usd", 1.5)]))), (vec![Settle::Commit(a(&[("usd", 1.5)])), Settle::Release], a(&[])));
        // across both
        assert_eq!(
            plan(&holds, Some(&a(&[("usd", 3.0)]))),
            (vec![Settle::Commit(a(&[("usd", 2.0)])), Settle::Commit(a(&[("usd", 1.0)]))], a(&[]))
        );
        // past both: the last hold commits past itself; a dimension nobody
        // held is left to consume
        assert_eq!(
            plan(&holds, Some(&a(&[("usd", 5.0), ("fable_usd", 1.0)]))),
            (vec![Settle::Commit(a(&[("usd", 2.0)])), Settle::Commit(a(&[("usd", 3.0)]))], a(&[("fable_usd", 1.0)]))
        );
        // nothing used: release everything
        assert_eq!(plan(&holds, Some(&a(&[]))), (vec![Settle::Release, Settle::Release], a(&[])));
        // no actuals: commit in full
        assert_eq!(plan(&holds, None), (vec![Settle::CommitAll, Settle::CommitAll], a(&[])));
    }

    #[test]
    fn plan_commits_zero_for_a_held_dimension_not_used() {
        let holds = vec![Hold { id: "h".into(), amounts: a(&[("usd", 2.0), ("fable_usd", 1.0)]) }];
        assert_eq!(plan(&holds, Some(&a(&[("usd", 1.0)]))), (vec![Settle::Commit(a(&[("usd", 1.0), ("fable_usd", 0.0)]))], a(&[])));
        assert_eq!(
            plan(&holds, Some(&a(&[("usd", 4.0), ("fable_usd", 0.5)]))),
            (vec![Settle::Commit(a(&[("usd", 4.0), ("fable_usd", 0.5)]))], a(&[]))
        );
    }

    #[test]
    fn split_at_hold_separates_the_part_past_it() {
        let held = a(&[("usd", 2.0), ("fable_usd", 1.0)]);
        assert_eq!(
            split_at_hold(&a(&[("usd", 3.5), ("fable_usd", 0.0)]), &held),
            (a(&[("usd", 2.0), ("fable_usd", 0.0)]), a(&[("usd", 1.5)]))
        );
        assert_eq!(split_at_hold(&a(&[("usd", 1.0)]), &held), (a(&[("usd", 1.0)]), a(&[])));
    }

    #[test]
    fn top_up_at_eighty_percent_of_any_dimension() {
        assert!(!needs_top_up(&a(&[("usd", 1.5)]), &a(&[("usd", 2.0)])));
        assert!(needs_top_up(&a(&[("usd", 1.6)]), &a(&[("usd", 2.0)])));
        assert!(needs_top_up(&a(&[("fable_usd", 1.0)]), &a(&[("usd", 2.0), ("fable_usd", 1.0)])));
        assert!(!needs_top_up(&a(&[("other", 9.0)]), &a(&[("usd", 2.0)])));
    }

    #[test]
    fn usage_file_is_an_object_of_non_negative_numbers() {
        let dir = std::env::temp_dir().join(format!("pace-usage-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("u.json");
        assert_eq!(read_usage(&p), Ok(None));
        std::fs::write(&p, "{\"usd\": 1.25}").unwrap();
        assert_eq!(read_usage(&p), Ok(Some(a(&[("usd", 1.25)]))));
        for bad in ["[1]", "{\"usd\": -1}", "{\"usd\": \"1\"}", "nope"] {
            std::fs::write(&p, bad).unwrap();
            assert!(read_usage(&p).is_err(), "{bad}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn numbers_lose_binary_noise() {
        assert_eq!(number(0.1 + 0.2), json!(0.3));
        assert_eq!(number(2.0), json!(2));
    }

    fn settings(core: String, usage: Option<PathBuf>, command: &[&str]) -> Settings {
        Settings {
            base_url: core,
            api_key: "k".into(),
            bucket: BUCKET.into(),
            class: Some("batch".into()),
            amounts: a(&[("usd", 2.0)]),
            top_up: None,
            max_top_ups: 0,
            lease: 300,
            wait: 0,
            session: "s1".into(),
            host: "h".into(),
            usage_file: usage,
            metadata: None,
            parent: None,
            release_only: false,
            nest_socket: None,
            command: argv(command),
        }
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "this pace needs a Unix socket")]
    fn a_refused_start_runs_nothing_and_exits_75() {
        let refused = json!({"tag": "ReserveShortfall", "roShortfall": {"usd": 1}, "roAvailable": {"usd": 1},
            "roProtection": {"cpClass": "batch", "cpProtected": true}});
        let eta = json!({"seOverall": {"tag": "EtaAt", "eaSeconds": 120, "eaAtUnix": 1_790_000_000}, "seDimensions": {}});
        let (core, seen) = r::fake_core(
            vec![
                ("POST", format!("/buckets/{BUCKET}/reservations"), 200, refused.to_string()),
                ("POST", format!("/buckets/{BUCKET}/eta"), 200, eta.to_string()),
            ],
            2,
        );
        let marker = std::env::temp_dir().join(format!("pace-ran-{}", std::process::id()));
        let cmd = format!("touch {}", marker.display());
        let code = run(&settings(core, None, &["sh", "-c", &cmd])).unwrap();
        assert_eq!(code, EXIT_REFUSED);
        assert!(!marker.exists());
        let (line, body) = seen.recv().unwrap();
        assert_eq!(line, format!("POST /buckets/{BUCKET}/reservations"));
        let b: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(b["rrvClass"], "batch");
        assert_eq!(b["rrvTransactionId"], "pace:h:s1");
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "this pace needs a Unix socket")]
    fn a_run_reserves_exports_the_hold_and_commits_the_actuals() {
        let rid = "0000000a-0000-000b-0000-000c0000000d";
        let ok = json!({"tag": "ReserveSuccess", "rsCommitToken": null, "rsReservation": {
            "rvId": rid, "rvAmounts": {"usd": 2}, "rvStatus": "active", "rvTransactionId": "pace:h:s1"}});
        let committed = json!({"tag": "ConsumeSuccess", "coConsumed": {"usd": 3}, "coRemaining": {"usd": -1}, "coOverage": {"usd": 1}});
        let (core, seen) = r::fake_core(
            vec![
                ("POST", format!("/buckets/{BUCKET}/reservations"), 200, ok.to_string()),
                ("POST", format!("/buckets/{BUCKET}/reservations/{rid}/commit"), 200, committed.to_string()),
            ],
            2,
        );
        let dir = std::env::temp_dir().join(format!("pace-run-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let usage = dir.join("usage.json");
        // An earlier run's file is removed before the command starts.
        std::fs::write(&usage, "{\"usd\": 9}").unwrap();
        // The command sees the hold, its start and no usage file yet, writes
        // its usage (3, past the hold of 2) and exits 7.
        let script = "test -n \"$BUCKETTE_PACE_RESERVATION_ID\" && test \"$BUCKETTE_PACE_STARTED_AT\" -gt 1700000000 \
            && test ! -e \"$BUCKETTE_PACE_USAGE_FILE\" && echo '{\"usd\": 3}' > \"$BUCKETTE_PACE_USAGE_FILE\"; exit 7";
        let code = run(&settings(core, Some(usage), &["sh", "-c", script])).unwrap();
        assert_eq!(code, 7);
        let _ = seen.recv().unwrap();
        let (line, body) = seen.recv().unwrap();
        assert_eq!(line, format!("POST /buckets/{BUCKET}/reservations/{rid}/commit"));
        let b: Value = serde_json::from_str(&body).unwrap();
        // One commit, past the hold (MeteredOverage takes it), no consume.
        assert_eq!(b["crqAmounts"], json!({"usd": 3}));
        assert_eq!(b["crqMetadata"]["pace"], "pace:h:s1");
        assert!(seen.try_recv().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A stand-in core answering each request with the next of `answers`,
    /// whatever its path (the order is the test's assertion).
    fn scripted_core(answers: Vec<(u16, String)>) -> (String, r::Seen) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for ((status, answer), stream) in answers.into_iter().zip(listener.incoming()) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0u8; len];
                reader.read_exact(&mut body).unwrap();
                let mut parts = first.split_whitespace();
                let line = format!("{} {}", parts.next().unwrap(), parts.next().unwrap());
                tx.send((line, String::from_utf8(body).unwrap())).unwrap();
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });
        (format!("http://{addr}"), rx)
    }

    fn next(seen: &r::Seen) -> (String, Value) {
        let (line, body) = seen.recv_timeout(Duration::from_secs(10)).unwrap();
        (line, if body.is_empty() { Value::Null } else { serde_json::from_str(&body).unwrap() })
    }

    const RID: &str = "0000000a-0000-000b-0000-000c0000000d";

    fn reserved(amounts: Value) -> String {
        json!({"tag": "ReserveSuccess", "rsCommitToken": null, "rsReservation": {
            "rvId": RID, "rvAmounts": amounts, "rvStatus": "active", "rvTransactionId": "pace:h:s1"}})
        .to_string()
    }

    const CONSUMED: &str = r#"{"tag": "ConsumeSuccess", "coConsumed": {}, "coRemaining": {"usd": 1}, "coOverage": null}"#;

    /// The command writes 1.8 of a hold of 2 (a top-up is due), waits for
    /// the keeper, then `last` and exits.
    fn growing_script(last: &str) -> String {
        format!("echo '{{\"usd\": 1.8}}' > \"$BUCKETTE_PACE_USAGE_FILE\"; sleep 2; echo '{{\"usd\": {last}}}' > \"$BUCKETTE_PACE_USAGE_FILE\"")
    }

    fn with_top_up(core: String, usage: PathBuf, last: &str) -> Settings {
        let script = growing_script(last);
        let mut s = settings(core, Some(usage), &["sh", "-c", &script]);
        s.top_up = Some(a(&[("usd", 2.0)]));
        s.max_top_ups = 1;
        s
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "this pace needs a Unix socket")]
    fn a_top_up_grows_the_hold_and_one_commit_settles_it() {
        let (core, seen) = scripted_core(vec![
            (200, reserved(json!({"usd": 2}))),
            (200, reserved(json!({"usd": 4}))),
            (200, CONSUMED.into()),
        ]);
        let dir = std::env::temp_dir().join(format!("pace-grow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(run(&with_top_up(core, dir.join("u.json"), "3.5")).unwrap(), 0);
        assert_eq!(next(&seen).0, format!("POST /buckets/{BUCKET}/reservations"));
        let (line, b) = next(&seen);
        assert_eq!(line, format!("POST /buckets/{BUCKET}/reservations/{RID}/grow"));
        assert_eq!(b, json!({"grqAmounts": {"usd": 2}, "grqTransactionId": "pace:h:s1:top-up:1"}));
        let (line, b) = next(&seen);
        assert_eq!(line, format!("POST /buckets/{BUCKET}/reservations/{RID}/commit"));
        assert_eq!(b["crqAmounts"], json!({"usd": 3.5}));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "this pace needs a Unix socket")]
    fn an_older_core_gets_a_second_hold_and_a_consume_past_the_holds() {
        let rid2 = "0000000e-0000-000b-0000-000c0000000d";
        let second = json!({"tag": "ReserveSuccess", "rsCommitToken": null, "rsReservation": {
            "rvId": rid2, "rvAmounts": {"usd": 2}, "rvStatus": "active", "rvTransactionId": "x"}});
        let exceeds = r#"{"errCode":"invalid_operation","errMessage":"commit amount exceeds held amount for: usd"}"#;
        let (core, seen) = scripted_core(vec![
            (200, reserved(json!({"usd": 2}))),
            (404, String::new()),
            (200, second.to_string()),
            (200, CONSUMED.into()),
            (400, exceeds.into()),
            (200, CONSUMED.into()),
            (200, CONSUMED.into()),
        ]);
        let dir = std::env::temp_dir().join(format!("pace-old-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 5 used of 2 + 2 held: the second hold's commit of 3 is refused
        // past the hold, so it commits 2 and the 1 left is consumed.
        assert_eq!(run(&with_top_up(core, dir.join("u.json"), "5")).unwrap(), 0);
        let lines: Vec<(String, Value)> = (0..7).map(|_| next(&seen)).collect();
        assert_eq!(lines[1].0, format!("POST /buckets/{BUCKET}/reservations/{RID}/grow"));
        assert_eq!(lines[2].0, format!("POST /buckets/{BUCKET}/reservations"));
        assert_eq!(lines[2].1["rrvTransactionId"], "pace:h:s1:top-up:1");
        assert_eq!(lines[3].0, format!("POST /buckets/{BUCKET}/reservations/{RID}/commit"));
        assert_eq!(lines[3].1["crqAmounts"], json!({"usd": 2}));
        assert_eq!(lines[4].0, format!("POST /buckets/{BUCKET}/reservations/{rid2}/commit"));
        assert_eq!(lines[4].1["crqAmounts"], json!({"usd": 3}));
        assert_eq!(lines[5].1["crqAmounts"], json!({"usd": 2}));
        assert_eq!(lines[6].0, format!("POST /buckets/{BUCKET}/consume"));
        assert_eq!(lines[6].1["crAmounts"], json!({"usd": 1}));
        assert_eq!(lines[6].1["crIdempotencyKey"], "pace:h:s1:excess");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_409_names_how_much_less_to_commit() {
        let m = r#"HTTP 409: {"errCode":"insufficient_resources","errMessage":"Insufficient resources","errDetails":{"usd":5}}"#;
        assert_eq!(refused_by(m), Some(a(&[("usd", 5.0)])));
        assert_eq!(refused_by(r#"HTTP 400: {"errCode":"invalid_operation","errMessage":"commit amount exceeds held amount for: usd"}"#), None);
        assert_eq!(refused_by(r#"HTTP 409: {"errCode":"insufficient_resources","errDetails":null}"#), None);
    }

    #[test]
    fn past_the_overrun_limit_commits_less_and_consumes_only_what_does_not_overrun() {
        let overruns: std::collections::BTreeSet<String> = ["usd".to_string()].into();
        let want = a(&[("usd", 80.0), ("tok", 9.0)]);
        let within = a(&[("usd", 30.0), ("tok", 5.0)]);
        // usd is 5 past its overrun limit, tok (no overrun) 2 past its line.
        let (retry, unrecorded, rest) =
            past_overrun_limit(&want, &within, &a(&[("usd", 5.0), ("tok", 2.0)]), &overruns).unwrap();
        assert_eq!(retry, a(&[("usd", 75.0), ("tok", 7.0)]));
        assert_eq!(unrecorded, a(&[("usd", 5.0)]));
        assert_eq!(rest, a(&[("tok", 2.0)]));
        // Never below the hold.
        let (retry, _, _) = past_overrun_limit(&want, &within, &a(&[("usd", 500.0)]), &overruns).unwrap();
        assert_eq!(retry["usd"], 30.0);
        // No refused dimension overruns: the old way.
        assert!(past_overrun_limit(&want, &within, &a(&[("tok", 2.0)]), &overruns).is_none());
        assert!(past_overrun_limit(&want, &within, &a(&[("usd", 5.0)]), &Default::default()).is_none());
    }

    fn one_hold(core: String, used: &str, dir: &std::path::Path) -> Settings {
        let script = format!("echo '{{\"usd\": {used}}}' > \"$BUCKETTE_PACE_USAGE_FILE\"");
        settings(core, Some(dir.join("u.json")), &["sh", "-c", &script])
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "this pace needs a Unix socket")]
    fn a_core_with_overrun_settles_in_one_commit() {
        let overrun = r#"{"tag": "ConsumeSuccess", "coConsumed": {"usd": 35}, "coRemaining": {"usd": 5}, "coOverage": null, "coOverrun": {"usd": 20}}"#;
        let (core, seen) = scripted_core(vec![(200, reserved(json!({"usd": 30}))), (200, overrun.into())]);
        let dir = std::env::temp_dir().join(format!("pace-overrun-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(run(&one_hold(core, "55", &dir)).unwrap(), 0);
        let _ = next(&seen);
        let (line, b) = next(&seen);
        assert_eq!(line, format!("POST /buckets/{BUCKET}/reservations/{RID}/commit"));
        assert_eq!(b["crqAmounts"], json!({"usd": 55}));
        assert!(seen.recv_timeout(Duration::from_millis(300)).is_err(), "no consume after a commit that booked overrun");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "this pace needs a Unix socket")]
    fn past_the_overrun_limit_commits_once_more_with_less_and_consumes_nothing() {
        let refused = r#"{"errCode":"insufficient_resources","errMessage":"Insufficient resources","errDetails":{"usd":5}}"#;
        let bucket = json!({"bucketResources": {"usd": {"raCurrent": 40, "raReserved": 30, "raMode": "MeteredOverage", "raOverageLimit": 20, "raOverrunLimit": 20}}});
        let (core, seen) = scripted_core(vec![
            (200, reserved(json!({"usd": 30}))),
            (409, refused.into()),
            (200, bucket.to_string()),
            (200, CONSUMED.into()),
        ]);
        let dir = std::env::temp_dir().join(format!("pace-past-limit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(run(&one_hold(core, "60", &dir)).unwrap(), 0);
        let lines: Vec<(String, Value)> = (0..4).map(|_| next(&seen)).collect();
        assert_eq!(lines[1].1["crqAmounts"], json!({"usd": 60}));
        assert_eq!(lines[2].0, format!("GET /buckets/{BUCKET}"));
        assert_eq!(lines[3].0, format!("POST /buckets/{BUCKET}/reservations/{RID}/commit"));
        assert_eq!(lines[3].1["crqAmounts"], json!({"usd": 55}));
        assert_eq!(lines[3].1["crqMetadata"]["pastOverrunLimit"], json!({"usd": 5}));
        assert!(seen.recv_timeout(Duration::from_millis(300)).is_err(), "no <tx>:excess consume");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "this pace needs a Unix socket")]
    fn a_409_on_a_dimension_without_overrun_settles_the_old_way() {
        let refused = r#"{"errCode":"insufficient_resources","errMessage":"Insufficient resources","errDetails":{"usd":25}}"#;
        let bucket = json!({"bucketResources": {"usd": {"raCurrent": 40, "raReserved": 30, "raMode": "MeteredOverage", "raOverageLimit": 20}}});
        let (core, seen) = scripted_core(vec![
            (200, reserved(json!({"usd": 30}))),
            (409, refused.into()),
            (200, bucket.to_string()),
            (200, CONSUMED.into()),
            (200, CONSUMED.into()),
        ]);
        let dir = std::env::temp_dir().join(format!("pace-no-overrun-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(run(&one_hold(core, "55", &dir)).unwrap(), 0);
        let lines: Vec<(String, Value)> = (0..5).map(|_| next(&seen)).collect();
        assert_eq!(lines[2].0, format!("GET /buckets/{BUCKET}"));
        assert_eq!(lines[3].1["crqAmounts"], json!({"usd": 30}));
        assert_eq!(lines[4].0, format!("POST /buckets/{BUCKET}/consume"));
        assert_eq!(lines[4].1["crAmounts"], json!({"usd": 25}));
        assert_eq!(lines[4].1["crIdempotencyKey"], "pace:h:s1:excess");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A parent run whose command publishes its socket, waits for `go`,
    /// then writes its own usage `own`.
    fn parent_waiting(core: String, dir: &std::path::Path, own: &str) -> Settings {
        let script = format!(
            "echo \"$BUCKETTE_PACE_SOCKET\" > {d}/sock; while [ ! -e {d}/go ]; do sleep 0.1; done; \
             echo '{{\"usd\": {own}}}' > \"$BUCKETTE_PACE_USAGE_FILE\"",
            d = dir.display()
        );
        settings(core, Some(dir.join("parent.json")), &["sh", "-c", &script])
    }

    fn socket_of(dir: &std::path::Path) -> PathBuf {
        let p = dir.join("sock");
        for _ in 0..100 {
            if let Ok(s) = std::fs::read_to_string(&p) {
                if s.ends_with('\n') {
                    return PathBuf::from(s.trim());
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("the parent never published its socket");
    }

    fn nested(sock: PathBuf, dir: &std::path::Path, class: &str, script: &str) -> Settings {
        let mut c = settings("http://unused".into(), Some(dir.join("child.json")), &["sh", "-c", script]);
        c.session = "c1".into();
        c.class = Some(class.into());
        c.amounts = a(&[("usd", 3.0)]);
        c.nest_socket = Some(sock);
        c
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "this pace needs a Unix socket")]
    fn a_nested_run_draws_on_its_parent_and_the_parent_settles_the_tree() {
        let (core, seen) = scripted_core(vec![
            (200, reserved(json!({"usd": 2}))),
            (200, reserved(json!({"usd": 3}))),
            (200, CONSUMED.into()),
        ]);
        let dir = std::env::temp_dir().join(format!("pace-nest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let parent = {
            let s = parent_waiting(core.clone(), &dir, "1");
            std::thread::spawn(move || run(&s).unwrap())
        };
        let sock = socket_of(&dir);
        // The child is on the parent's core and bucket (its own base URL is
        // the parent's), never calls core itself, and sees the parent's
        // reservation.
        let script = format!("test \"$BUCKETTE_PACE_RESERVATION_ID\" = {RID} && echo '{{\"usd\": 2.5}}' > \"$BUCKETTE_PACE_USAGE_FILE\"");
        let mut child = nested(sock.clone(), &dir, "batch", &script);
        child.base_url = core.clone();
        assert_eq!(run(&child).unwrap(), 0);
        std::fs::write(dir.join("go"), "").unwrap();
        assert_eq!(parent.join().unwrap(), 0);

        assert_eq!(next(&seen).0, format!("POST /buckets/{BUCKET}/reservations"));
        // The room was 2 (nothing used yet): the hold grew by the 1 left.
        let (line, b) = next(&seen);
        assert_eq!(line, format!("POST /buckets/{BUCKET}/reservations/{RID}/grow"));
        assert_eq!(b, json!({"grqAmounts": {"usd": 1}, "grqTransactionId": "pace:h:s1:child:1"}));
        // One commit for the tree: the parent's 1 and the child's 2.5.
        let (line, b) = next(&seen);
        assert_eq!(line, format!("POST /buckets/{BUCKET}/reservations/{RID}/commit"));
        assert_eq!(b["crqAmounts"], json!({"usd": 3.5}));
        assert_eq!(b["crqMetadata"]["nested"], json!({"pace:h:c1": {"usd": 2.5}}));
        assert!(seen.try_recv().is_err());
        assert!(!sock.exists(), "the socket is removed when the parent ends");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "this pace needs a Unix socket")]
    fn a_nested_run_in_another_class_is_refused_and_a_refused_grow_is_exit_75() {
        let refused = json!({"tag": "ReserveShortfall", "roShortfall": {"usd": 1}, "roAvailable": {"usd": 0}});
        let (core, seen) = scripted_core(vec![
            (200, reserved(json!({"usd": 2}))),
            (200, refused.to_string()),
            (200, CONSUMED.into()),
        ]);
        let dir = std::env::temp_dir().join(format!("pace-nest-no-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let parent = {
            let s = parent_waiting(core.clone(), &dir, "0.5");
            std::thread::spawn(move || run(&s).unwrap())
        };
        let sock = socket_of(&dir);
        let marker = dir.join("ran");
        let script = format!("touch {}", marker.display());
        let mut other = nested(sock.clone(), &dir, "priority", &script);
        other.base_url = core.clone();
        assert!(run(&other).err().unwrap().to_string().contains("--nest detach"));
        let mut child = nested(sock, &dir, "batch", &script);
        child.base_url = core.clone();
        assert_eq!(run(&child).unwrap(), EXIT_REFUSED);
        assert!(!marker.exists());
        std::fs::write(dir.join("go"), "").unwrap();
        assert_eq!(parent.join().unwrap(), 0);
        let _ = next(&seen);
        assert_eq!(next(&seen).0, format!("POST /buckets/{BUCKET}/reservations/{RID}/grow"));
        // Only the parent's own use is committed.
        assert_eq!(next(&seen).1["crqAmounts"], json!({"usd": 0.5}));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
