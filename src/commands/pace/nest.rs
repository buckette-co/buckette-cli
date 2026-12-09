//! Nested holds: a pace started inside another
//! one, on the same bucket, draws on its parent's hold instead of holding on
//! the bucket at large.
//!
//! Every pace that settles to actuals serves its run's books on a Unix
//! socket in a directory only its user can open
//! (`$XDG_RUNTIME_DIR/buckette-pace/`, else `<tmp>/buckette-pace-<uid>/`),
//! named in its command's environment as `BUCKETTE_PACE_SOCKET`. A pace that
//! finds that variable asks the parent instead of buckette-core:
//!
//! - `reserve`: the parent grants the amounts from the room left in its own
//!   holds (what it holds, less its own use so far and what its children
//!   were granted), and grows its hold by the part the room does not cover:
//!   the same `grow` it uses for a top-up, so the same rule as a new Strict
//!   reserve of that amount in the parent's class. A refused grow is a
//!   refused start for the child (exit 75), as at the top.
//! - `grow`: a child's top-up, decided the same way.
//! - `settle`: the child's actual use (its own plus its children's), or
//!   `null` for "no actuals" (its grant counts in full).
//!
//! The parent settles its one set of holds at its exit with its own use plus
//! what each child reported, so one reservation is committed for the whole
//! tree, in the parent's class, and a child's spend is bounded by what the
//! parent can grow. A child that never reported (killed, or still running
//! when the parent exits) is counted at its grant, and that is said.
//!
//! What is not nested, on purpose:
//! - a child on another base URL or bucket (`with-slot`'s heavy-ops bucket
//!   inside a session): the parent answers `other-target` and the child holds
//!   on its own, and says so;
//! - `--settle release` (a lease): it neither asks nor serves;
//! - `--nest detach`: a hold of its own, as before this feature.
//!
//! A child whose `--class` differs from the parent's is refused (exit 1):
//! its spend would be booked in the parent's class. Pass `--nest detach` to
//! hold in its own class with its own key. A `BUCKETTE_PACE_SOCKET` that
//! cannot be reached is an error, never a silent hold of its own.

use super::{amounts_json, say, Amounts};
use crate::error::CliError;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What a parent knows of one child run.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Child {
    pub granted: Amounts,
    /// What it reported at its exit (`None`: still running, or never said).
    pub settled: Option<Amounts>,
}

pub fn add_to(a: &mut Amounts, b: &Amounts) {
    for (k, v) in b {
        *a.entry(k.clone()).or_default() += v;
    }
}

/// What the children count for: their report, else their grant.
pub fn claimed(children: &BTreeMap<String, Child>) -> Amounts {
    let mut t = Amounts::new();
    for c in children.values() {
        add_to(&mut t, c.settled.as_ref().unwrap_or(&c.granted));
    }
    t
}

/// What is held and not yet spoken for, per held dimension.
pub fn room(held: &Amounts, claimed: &Amounts, own: &Amounts) -> Amounts {
    held.iter()
        .map(|(k, h)| (k.clone(), h - claimed.get(k).copied().unwrap_or(0.0) - own.get(k).copied().unwrap_or(0.0)))
        .collect()
}

/// The part of `want` the room does not cover (the grow it needs).
pub fn short_of(room: &Amounts, want: &Amounts) -> Amounts {
    want.iter()
        .filter_map(|(k, w)| {
            let r = room.get(k).copied().unwrap_or(0.0).max(0.0);
            (w - r > 1e-9).then(|| (k.clone(), w - r))
        })
        .collect()
}

/// How a parent adds to its holds: `Ok(Ok(()))` done, `Ok(Err(why))`
/// refused, `Err` failed.
pub type Grow<'a> = dyn FnMut(&Amounts) -> Result<Result<(), String>, CliError> + 'a;

/// A parent's answer to `reserve` or `grow`.
#[derive(Debug, Clone, PartialEq)]
pub enum Grant {
    /// Granted; the parent's first hold (the reservation the tree settles on).
    Granted { reservation: String },
    Refused(String),
    /// The parent paces another base URL or bucket: hold on your own.
    OtherTarget(String),
    /// Not to be retried (another class, an unknown child).
    Fatal(String),
}

pub fn grant_of(answer: &Value) -> Result<Grant, CliError> {
    let why = || answer.get("why").and_then(Value::as_str).unwrap_or("").to_string();
    match answer.get("answer").and_then(Value::as_str) {
        Some("granted") => Ok(Grant::Granted {
            reservation: answer.get("reservation").and_then(Value::as_str).unwrap_or("").to_string(),
        }),
        Some("refused") => Ok(Grant::Refused(why())),
        Some("other-target") => Ok(Grant::OtherTarget(why())),
        Some("fatal") => Ok(Grant::Fatal(why())),
        Some("error") => Err(CliError::Api(format!("the parent pace failed: {}", why()))),
        _ => Err(CliError::Api(format!("unexpected answer from the parent pace: {answer}"))),
    }
}

pub fn reserve_request(child: &str, class: Option<&str>, base_url: &str, bucket: &str, amounts: &Amounts) -> Value {
    json!({"op": "reserve", "child": child, "class": class, "baseUrl": base_url, "bucket": bucket,
           "amounts": amounts_json(amounts)})
}

pub fn same_base_url(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// What the parent knows when it answers one request.
pub struct Books<'a> {
    pub class: Option<&'a str>,
    pub base_url: &'a str,
    pub bucket: &'a str,
    pub held: Amounts,
    pub own: Amounts,
    pub reservation: String,
}

pub fn answer(
    books: &Books,
    children: &mut BTreeMap<String, Child>,
    req: &Value,
    grow: &mut Grow,
) -> Value {
    let child = req.get("child").and_then(Value::as_str).unwrap_or("").to_string();
    if child.is_empty() {
        return json!({"answer": "fatal", "why": "no child transaction id"});
    }
    let amounts = || -> Result<Amounts, Value> {
        let mut out = Amounts::new();
        for (k, v) in req.get("amounts").and_then(Value::as_object).cloned().unwrap_or_default() {
            match v.as_f64() {
                Some(f) if f >= 0.0 => {
                    out.insert(k, f);
                }
                _ => return Err(json!({"answer": "fatal", "why": format!("amount for {k} is not a non-negative number")})),
            }
        }
        Ok(out)
    };
    match req.get("op").and_then(Value::as_str) {
        Some("reserve") => {
            let base_url = req.get("baseUrl").and_then(Value::as_str).unwrap_or("");
            let bucket = req.get("bucket").and_then(Value::as_str).unwrap_or("");
            if !same_base_url(base_url, books.base_url) || bucket != books.bucket {
                return json!({"answer": "other-target",
                    "why": format!("the pace around this one holds on bucket {} at {}", books.bucket, books.base_url)});
            }
            let class = req.get("class").and_then(Value::as_str);
            if class != books.class {
                return json!({"answer": "fatal", "why": format!(
                    "this run asks for class {}, the pace around it holds in {}: a nested run is booked in its parent's class. \
                     Pass --nest detach to hold in its own class with its own key",
                    class.unwrap_or("(the key's)"), books.class.unwrap_or("(its key's)"))});
            }
            if children.contains_key(&child) {
                // The answer to an earlier ask was lost: it holds already.
                return json!({"answer": "granted", "reservation": books.reservation});
            }
            let want = match amounts() {
                Ok(a) => a,
                Err(e) => return e,
            };
            let out = give(books, children, &want, grow);
            if out.get("answer").and_then(Value::as_str) == Some("granted") {
                children.insert(child, Child { granted: want, settled: None });
            }
            out
        }
        Some("grow") => {
            match children.get(&child) {
                Some(c) if c.settled.is_none() => {}
                Some(_) => return json!({"answer": "fatal", "why": format!("{child} has settled already")}),
                None => return json!({"answer": "fatal", "why": format!("{child} holds nothing here")}),
            }
            let want = match amounts() {
                Ok(a) => a,
                Err(e) => return e,
            };
            let out = give(books, children, &want, grow);
            if out.get("answer").and_then(Value::as_str) == Some("granted") {
                if let Some(c) = children.get_mut(&child) {
                    add_to(&mut c.granted, &want);
                }
            }
            out
        }
        Some("settle") => {
            let used = match req.get("used") {
                None | Some(Value::Null) => None,
                Some(_) => match amounts_of(req.get("used")) {
                    Ok(a) => Some(a),
                    Err(why) => return json!({"answer": "fatal", "why": why}),
                },
            };
            match children.get_mut(&child) {
                Some(c) => {
                    c.settled = Some(used.unwrap_or_else(|| c.granted.clone()));
                    json!({"answer": "ok"})
                }
                None => json!({"answer": "fatal", "why": format!("{child} holds nothing here")}),
            }
        }
        other => json!({"answer": "fatal", "why": format!("unknown op {other:?}")}),
    }
}

fn amounts_of(v: Option<&Value>) -> Result<Amounts, String> {
    let mut out = Amounts::new();
    for (k, n) in v.and_then(Value::as_object).cloned().unwrap_or_default() {
        match n.as_f64() {
            Some(f) if f >= 0.0 => {
                out.insert(k, f);
            }
            _ => return Err(format!("amount for {k} is not a non-negative number")),
        }
    }
    Ok(out)
}

fn give(
    books: &Books,
    children: &BTreeMap<String, Child>,
    want: &Amounts,
    grow: &mut Grow,
) -> Value {
    let short = short_of(&room(&books.held, &claimed(children), &books.own), want);
    if !short.is_empty() {
        match grow(&short) {
            Ok(Ok(())) => {}
            Ok(Err(why)) => return json!({"answer": "refused", "why": why}),
            Err(e) => return json!({"answer": "error", "why": e.to_string()}),
        }
    }
    json!({"answer": "granted", "reservation": books.reservation})
}

// ─── the socket ──────────────────────────────────────────────────────────────

#[cfg(unix)]
pub use unix::{ask, bind};

#[cfg(unix)]
mod unix {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::Duration;

    /// A directory only this user can open, for the sockets.
    fn socket_dir() -> Result<PathBuf, String> {
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        let dir = match std::env::var("XDG_RUNTIME_DIR") {
            Ok(d) if !d.is_empty() => PathBuf::from(d).join("buckette-pace"),
            _ => std::env::temp_dir().join(format!("buckette-pace-{uid}")),
        };
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("cannot create {}: {e}", dir.display())),
        }
        let m = std::fs::symlink_metadata(&dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
        if !m.is_dir() || m.uid() != uid || m.mode() & 0o077 != 0 {
            return Err(format!(
                "{} is not a directory of this user's that only it can open (mode 0700): refusing to put a socket there",
                dir.display()
            ));
        }
        Ok(dir)
    }

    pub struct Server {
        pub path: PathBuf,
        pub listener: UnixListener,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// The socket this run serves its children on.
    pub fn bind() -> Result<Server, String> {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = socket_dir()?.join(format!("{}-{n}.sock", std::process::id()));
        // A file at this path is a dead run's whose pid this one reuses.
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).map_err(|e| format!("cannot listen on {}: {e}", path.display()))?;
        listener.set_nonblocking(true).map_err(|e| format!("cannot listen on {}: {e}", path.display()))?;
        Ok(Server { path, listener })
    }

    impl Server {
        /// Answer requests until `stop`, then the ones already waiting.
        pub fn serve(&self, stop: &std::sync::atomic::AtomicBool, handle: &mut dyn FnMut(&Value) -> Value) {
            loop {
                let stopping = stop.load(std::sync::atomic::Ordering::SeqCst);
                match self.listener.accept() {
                    Ok((stream, _)) => {
                        if let Err(e) = one(stream, handle) {
                            say(&format!("a nested pace's request failed: {e}"));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if stopping {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Err(e) => {
                        say(&format!("the socket for nested paces failed ({e}); they cannot reach this run any more"));
                        return;
                    }
                }
            }
        }
    }

    fn one(stream: UnixStream, handle: &mut dyn FnMut(&Value) -> Value) -> std::io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut line = String::new();
        BufReader::new(stream.try_clone()?).read_line(&mut line)?;
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(req) => handle(&req),
            Err(e) => json!({"answer": "fatal", "why": format!("not JSON: {e}")}),
        };
        let mut w = stream;
        w.write_all(format!("{reply}\n").as_bytes())
    }

    /// One request to the parent pace at `path`.
    pub fn ask(path: &Path, req: &Value) -> Result<Value, CliError> {
        let fail = |e: std::io::Error| {
            CliError::Api(format!(
                "cannot reach the pace around this one at {} (BUCKETTE_PACE_SOCKET): {e}. \
                 If it is gone, unset BUCKETTE_PACE_SOCKET or pass --nest detach to hold on your own",
                path.display()
            ))
        };
        let stream = UnixStream::connect(path).map_err(fail)?;
        // A grow on the parent's side is one call to buckette-core.
        stream.set_read_timeout(Some(Duration::from_secs(120))).map_err(fail)?;
        let mut w = stream.try_clone().map_err(fail)?;
        w.write_all(format!("{req}\n").as_bytes()).map_err(fail)?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).map_err(fail)?;
        serde_json::from_str(&line).map_err(|e| CliError::Api(format!("the parent pace answered {line:?}: {e}")))
    }
}

#[cfg(not(unix))]
pub struct Server {
    pub path: PathBuf,
}

#[cfg(not(unix))]
impl Server {
    pub fn serve(&self, _stop: &std::sync::atomic::AtomicBool, _h: &mut dyn FnMut(&Value) -> Value) {}
}

#[cfg(not(unix))]
pub fn bind() -> Result<Server, String> {
    Err("nested holds need a Unix socket".into())
}

#[cfg(not(unix))]
pub fn ask(_path: &Path, _req: &Value) -> Result<Value, CliError> {
    Err(CliError::Api("nested holds need a Unix socket; pass --nest detach".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(pairs: &[(&str, f64)]) -> Amounts {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    fn books(held: Amounts, own: Amounts) -> Books<'static> {
        Books { class: Some("batch"), base_url: "http://h/", bucket: "b", held, own, reservation: "r1".into() }
    }

    fn reserve(child: &str, class: Option<&str>, amounts: Amounts) -> Value {
        reserve_request(child, class, "http://h", "b", &amounts)
    }

    #[test]
    fn a_child_is_granted_from_the_room_and_the_rest_is_grown() {
        let b = books(a(&[("usd", 5.0)]), a(&[("usd", 2.0)]));
        let mut kids = BTreeMap::new();
        let mut grown: Vec<Amounts> = vec![];
        // room 3: a child of 2 needs no grow
        let out = answer(&b, &mut kids, &reserve("c1", Some("batch"), a(&[("usd", 2.0)])), &mut |x| {
            grown.push(x.clone());
            Ok(Ok(()))
        });
        assert_eq!(grant_of(&out).unwrap(), Grant::Granted { reservation: "r1".into() });
        assert!(grown.is_empty());
        // room 1 left: a second child of 3 grows the hold by 2
        let out = answer(&b, &mut kids, &reserve("c2", Some("batch"), a(&[("usd", 3.0)])), &mut |x| {
            grown.push(x.clone());
            Ok(Ok(()))
        });
        assert_eq!(grant_of(&out).unwrap(), Grant::Granted { reservation: "r1".into() });
        assert_eq!(grown, vec![a(&[("usd", 2.0)])]);
        assert_eq!(claimed(&kids), a(&[("usd", 5.0)]));
    }

    #[test]
    fn a_refused_grow_refuses_the_child_and_grants_nothing() {
        let b = books(a(&[("usd", 2.0)]), a(&[("usd", 2.0)]));
        let mut kids = BTreeMap::new();
        let out = answer(&b, &mut kids, &reserve("c1", Some("batch"), a(&[("usd", 1.0)])), &mut |_| {
            Ok(Err("held back by the class floor".into()))
        });
        assert_eq!(grant_of(&out).unwrap(), Grant::Refused("held back by the class floor".into()));
        assert!(kids.is_empty());
    }

    #[test]
    fn another_class_is_fatal_and_another_bucket_holds_on_its_own() {
        let b = books(a(&[("usd", 2.0)]), Amounts::new());
        let mut kids = BTreeMap::new();
        let mut never = |_: &Amounts| -> Result<Result<(), String>, CliError> { panic!("no grow") };
        let out = answer(&b, &mut kids, &reserve("c1", Some("priority"), a(&[("usd", 1.0)])), &mut never);
        assert!(matches!(grant_of(&out).unwrap(), Grant::Fatal(w) if w.contains("--nest detach")));
        let req = reserve_request("c1", Some("batch"), "http://h", "other", &a(&[("slots", 1.0)]));
        assert!(matches!(grant_of(&answer(&b, &mut kids, &req, &mut never)).unwrap(), Grant::OtherTarget(_)));
        assert!(kids.is_empty());
    }

    #[test]
    fn grow_and_settle_change_what_a_child_counts_for() {
        let b = books(a(&[("usd", 10.0)]), Amounts::new());
        let mut kids = BTreeMap::new();
        let mut ok = |_: &Amounts| -> Result<Result<(), String>, CliError> { Ok(Ok(())) };
        answer(&b, &mut kids, &reserve("c1", Some("batch"), a(&[("usd", 2.0)])), &mut ok);
        let g = json!({"op": "grow", "child": "c1", "amounts": {"usd": 2}});
        assert!(matches!(grant_of(&answer(&b, &mut kids, &g, &mut ok)).unwrap(), Grant::Granted { .. }));
        assert_eq!(claimed(&kids), a(&[("usd", 4.0)]));
        // settled with actuals: it counts for what it used
        let s = json!({"op": "settle", "child": "c1", "used": {"usd": 3.5}});
        assert_eq!(answer(&b, &mut kids, &s, &mut ok), json!({"answer": "ok"}));
        assert_eq!(claimed(&kids), a(&[("usd", 3.5)]));
        // no actuals: at its grant
        answer(&b, &mut kids, &reserve("c2", Some("batch"), a(&[("usd", 1.0)])), &mut ok);
        answer(&b, &mut kids, &json!({"op": "settle", "child": "c2", "used": null}), &mut ok);
        assert_eq!(claimed(&kids), a(&[("usd", 4.5)]));
        // a settled child cannot grow; an unknown one cannot settle
        assert!(matches!(grant_of(&answer(&b, &mut kids, &g, &mut ok)).unwrap(), Grant::Fatal(_)));
        let s = json!({"op": "settle", "child": "zz", "used": {}});
        assert_eq!(answer(&b, &mut kids, &s, &mut ok)["answer"], "fatal");
    }

    #[test]
    fn a_repeated_reserve_is_the_same_grant() {
        let b = books(a(&[("usd", 2.0)]), Amounts::new());
        let mut kids = BTreeMap::new();
        let mut ok = |_: &Amounts| -> Result<Result<(), String>, CliError> { Ok(Ok(())) };
        answer(&b, &mut kids, &reserve("c1", Some("batch"), a(&[("usd", 2.0)])), &mut ok);
        answer(&b, &mut kids, &reserve("c1", Some("batch"), a(&[("usd", 2.0)])), &mut ok);
        assert_eq!(claimed(&kids), a(&[("usd", 2.0)]));
    }

    #[test]
    fn room_and_short_of() {
        let r = room(&a(&[("usd", 5.0), ("fable_usd", 1.0)]), &a(&[("usd", 1.0)]), &a(&[("usd", 3.0), ("fable_usd", 2.0)]));
        assert_eq!(r, a(&[("usd", 1.0), ("fable_usd", -1.0)]));
        assert_eq!(short_of(&r, &a(&[("usd", 1.0), ("fable_usd", 0.5), ("other", 1.0)])), a(&[("fable_usd", 0.5), ("other", 1.0)]));
    }

    #[cfg(unix)]
    #[test]
    fn the_socket_answers_and_is_removed() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let server = bind().unwrap();
        let path = server.path.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let t = std::thread::spawn(move || {
            server.serve(&stop2, &mut |req| json!({"answer": "granted", "reservation": req["child"]}));
        });
        let out = ask(&path, &json!({"op": "reserve", "child": "x"})).unwrap();
        assert_eq!(grant_of(&out).unwrap(), Grant::Granted { reservation: "x".into() });
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        t.join().unwrap();
        assert!(!path.exists());
        assert!(ask(&path, &json!({})).err().unwrap().to_string().contains("--nest detach"));
    }
}
