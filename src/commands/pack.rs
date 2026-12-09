//! `pack` — the packing assistant, as a dry run.
//!
//! The caller sends candidate claims, each with a value; this reads the
//! current balances and holds of the buckets they target over the public API
//! and answers which claims to submit so that the set fits and is worth the
//! most under a goal. Nothing is debited, reserved or written: the only calls
//! are `GET /buckets/:id`. What it needs is exactly what a customer's own
//! optimiser would need, which is the point of building it outside the
//! service first.
//!
//! The value shape is a map from utility kinds the caller names (revenue,
//! customers, points) to numbers, a bare number being the one-key case, and
//! an absent value meaning *unvalued*, never zero. The goal that says how
//! the kinds compare is an argument of this command, never stored on a
//! claim: a weighted sum folding them into one figure, or an order of kinds, `order:revenue,customers`, maximising the
//! first and breaking ties on the next. An unvalued claim is outside the
//! comparison: by default it is left out of the plan, and `--unvalued
//! first` assumes it is submitted before the valued ones (in the order
//! given) and packs what is left.
//!
//! The solver is a depth-first branch and bound over the claims, with one
//! branch per target for a `FirstOf` claim, bounded by the fractional
//! solution of a surrogate relaxation (every bucket dimension's constraint
//! divided by its capacity and summed into one). Scores are vectors
//! compared lexicographically (a weighted sum is the one-component case),
//! and the bound is that relaxation per component (`Search::bound` says
//! why that is valid for the lexicographic prune). It is small, pure and
//! has no dependency; it is honest for hundreds or a few thousand claims,
//! and past `--node-limit` it returns the best set found with the gap to
//! the bound instead of claiming optimality.

use crate::api::Client;
use crate::args;
use crate::error::CliError;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const EPS: f64 = 1e-9;
const DEFAULT_NODE_LIMIT: u64 = 200_000;
/// The kind a bare-number value is filed under.
pub const SCALAR_KIND: &str = "value";

pub fn run(client: &Client, args: &HashMap<String, String>) -> Result<(), CliError> {
    println!("{}", text(client, args)?);
    Ok(())
}

/// The whole command as a string, for `run` and for the MCP `pack` tool.
pub fn text(client: &Client, args: &HashMap<String, String>) -> Result<String, CliError> {
    let raw = match (args::value(args, "candidates"), args::value(args, "candidates-file")) {
        (Some(_), Some(_)) => {
            return Err(CliError::Usage("pass --candidates or --candidates-file, not both".into()))
        }
        (Some(s), None) => s.to_string(),
        (None, Some(path)) => std::fs::read_to_string(path)
            .map_err(|e| CliError::Usage(format!("cannot read --candidates-file {path}: {e}")))?,
        (None, None) => {
            return Err(CliError::Usage(
                "pack needs --candidates '<json array>' or --candidates-file <path> (see help --topic pack)".into(),
            ))
        }
    };
    let candidates = parse_candidates(&raw)?;
    let goal = parse_goal(args::value(args, "goal"), &candidates)?;
    let opts = Options {
        unvalued_first: match args::value(args, "unvalued").unwrap_or("exclude") {
            "exclude" => false,
            "first" => true,
            other => {
                return Err(CliError::Usage(format!("--unvalued must be exclude or first (got '{other}')")))
            }
        },
        node_limit: match args::value(args, "node-limit") {
            None => DEFAULT_NODE_LIMIT,
            Some(n) => n
                .parse()
                .map_err(|_| CliError::Usage("--node-limit must be a whole number".into()))?,
        },
    };
    let json_out = match args::value(args, "format").unwrap_or("text") {
        "text" => false,
        "json" => true,
        other => return Err(CliError::Usage(format!("--format must be text or json (got '{other}')"))),
    };

    let mut buckets = BTreeMap::new();
    for c in &candidates {
        for t in &c.targets {
            if !buckets.contains_key(&t.bucket) {
                let b = client.get(&format!("/buckets/{}", t.bucket))?;
                buckets.insert(t.bucket.clone(), b);
            }
        }
    }
    let supply = Supply::from_buckets(&buckets);
    let read_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let plan = plan(&candidates, &supply, &goal, &opts);
    Ok(if json_out {
        serde_json::to_string_pretty(&plan_json(&plan, &candidates, &goal, read_at))
            .expect("plan JSON always serializes")
    } else {
        render_text(&plan, &candidates, &goal, read_at)
    })
}

// ─── Input ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Target {
    pub bucket: String,
    pub amounts: BTreeMap<String, f64>,
    /// The target exactly as sent, so a `FirstOf` claim narrowed to it is
    /// submitted with the caller's own JSON.
    pub raw: Value,
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: String,
    /// `None`: unvalued. `Some`: kind -> number.
    pub value: Option<BTreeMap<String, f64>>,
    pub first_of: bool,
    pub targets: Vec<Target>,
    /// The claim request body (`POST /claims`), defaults filled in.
    pub claim: Value,
}

pub fn parse_candidates(raw: &str) -> Result<Vec<Candidate>, CliError> {
    let v: Value = serde_json::from_str(raw)
        .map_err(|e| CliError::Usage(format!("candidates must be a JSON array: {e}")))?;
    let arr = v.as_array().ok_or_else(|| CliError::Usage("candidates must be a JSON array".into()))?;
    if arr.is_empty() {
        return Err(CliError::Usage("candidates is empty".into()));
    }
    let mut out = Vec::with_capacity(arr.len());
    let mut seen = BTreeSet::new();
    for (i, item) in arr.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| CliError::Usage(format!("candidate {i} is not an object")))?;
        let id = match obj.get("id") {
            None | Some(Value::Null) => format!("#{i}"),
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(_) => return Err(CliError::Usage(format!("candidate {i}: id must be a string"))),
        };
        if !seen.insert(id.clone()) {
            return Err(CliError::Usage(format!("candidate id '{id}' appears twice")));
        }
        let own_value = parse_value(obj.get("value")).map_err(|e| CliError::Usage(format!("candidate {id}: {e}")))?;
        // Either {"claim": {...}} or the claim's own fields inline.
        let mut claim = match obj.get("claim") {
            Some(Value::Object(c)) => c.clone(),
            Some(_) => return Err(CliError::Usage(format!("candidate {id}: claim must be an object"))),
            None => {
                let mut c = obj.clone();
                c.remove("id");
                c.remove("value");
                c
            }
        };
        // The value the claim itself carries (`clrValue`, a first-class
        // field; the provisional `buckette/value`
        // metadata key was never reserved, so there is nothing to look up
        // there). The candidate's own "value" is read first; the claim's is
        // the fallback, and two that disagree are refused, not picked between.
        let claim_value = parse_value(claim.get("clrValue"))
            .map_err(|e| CliError::Usage(format!("candidate {id}: clrValue: {e}")))?;
        let value = match (own_value, claim_value) {
            (Some(a), Some(b)) if a != b => {
                return Err(CliError::Usage(format!(
                    "candidate {id}: \"value\" and the claim's clrValue differ; give one, or the same in both"
                )))
            }
            (Some(a), _) => Some(a),
            (None, b) => b,
        };
        claim.entry("clrStrategy").or_insert(json!({ "tag": "AllOf" }));
        claim.entry("clrMode").or_insert(json!({ "tag": "Strict" }));
        let first_of = match claim["clrStrategy"].get("tag").and_then(Value::as_str) {
            Some("AllOf") => false,
            Some("FirstOf") => true,
            _ => {
                return Err(CliError::Usage(format!(
                    "candidate {id}: clrStrategy must be {{\"tag\":\"AllOf\"}} or {{\"tag\":\"FirstOf\",\"contents\":<pick policy>}}"
                )))
            }
        };
        let raw_targets = claim
            .get("clrTargets")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .ok_or_else(|| CliError::Usage(format!("candidate {id}: needs a non-empty clrTargets array")))?;
        let mut targets = Vec::new();
        for t in raw_targets {
            let bucket = t
                .get("ctBucketId")
                .and_then(Value::as_str)
                .ok_or_else(|| CliError::Usage(format!("candidate {id}: every target needs ctBucketId")))?;
            if bucket.contains('/') || bucket.contains('?') {
                return Err(CliError::Usage(format!("candidate {id}: '{bucket}' is not a bucket id")));
            }
            let amounts_obj = t
                .get("ctAmounts")
                .and_then(Value::as_object)
                .ok_or_else(|| CliError::Usage(format!("candidate {id}: every target needs ctAmounts")))?;
            let mut amounts = BTreeMap::new();
            for (dim, a) in amounts_obj {
                let a = a.as_f64().filter(|a| a.is_finite() && *a >= 0.0).ok_or_else(|| {
                    CliError::Usage(format!("candidate {id}: amount for '{dim}' must be a non-negative number"))
                })?;
                amounts.insert(dim.clone(), a);
            }
            targets.push(Target { bucket: bucket.to_string(), amounts, raw: t.clone() });
        }
        out.push(Candidate { id, value, first_of, targets, claim: Value::Object(claim) });
    }
    Ok(out)
}

fn parse_value(v: Option<&Value>) -> Result<Option<BTreeMap<String, f64>>, String> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let x = n.as_f64().filter(|x| x.is_finite()).ok_or("value must be a finite number")?;
            Ok(Some(BTreeMap::from([(SCALAR_KIND.to_string(), x)])))
        }
        Some(Value::Object(m)) => {
            if m.is_empty() {
                return Err("value is an empty object; leave it out for an unvalued claim".into());
            }
            let mut out = BTreeMap::new();
            for (k, x) in m {
                let x = x
                    .as_f64()
                    .filter(|x| x.is_finite())
                    .ok_or_else(|| format!("value of kind '{k}' must be a finite number"))?;
                out.insert(k.clone(), x);
            }
            Ok(Some(out))
        }
        Some(_) => Err("value must be a number, an object of kind -> number, or absent".into()),
    }
}

/// The most kinds an order may name: what a claim's value allows.
pub const MAX_ORDER_KINDS: usize = 16;

/// How the kinds of a value compare. A score is a vector compared
/// lexicographically: one component for a weighted sum (a single kind is
/// the weight-1 case), one per kind for an order.
#[derive(Debug, Clone, PartialEq)]
pub enum Goal {
    /// `--goal <kind>` or `--goal '{"kind": weight, ...}'`: one figure.
    Weighted { weights: BTreeMap<String, f64> },
    /// `--goal 'order:k1,k2,...'`: maximise `k1`, break ties on `k2`, and so
    /// on. A value missing a kind counts 0 for it: an order says what matters first, so a claim without
    /// the first kind still competes on the next.
    Order { kinds: Vec<String> },
}

/// `a` against `b`, component by component, within `EPS`. A shorter vector
/// is never compared: every score of one goal has the same length.
pub fn lex_cmp(a: &[f64], b: &[f64]) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    for (x, y) in a.iter().zip(b) {
        if *x > y + EPS {
            return Greater;
        }
        if *x < y - EPS {
            return Less;
        }
    }
    Equal
}

impl Goal {
    /// `Ok(score)`, or `Err(kinds the weighted goal weighs that the value
    /// lacks)`. For a weighted sum a missing kind is not taken as zero, for
    /// the same reason an absent value is not: it would put a claim at the
    /// back for a forgotten field. For an order it is 0, by decision.
    pub fn score(&self, value: &BTreeMap<String, f64>) -> Result<Vec<f64>, Vec<String>> {
        match self {
            Goal::Weighted { weights } => {
                let missing: Vec<String> = weights
                    .iter()
                    .filter(|(k, w)| **w != 0.0 && !value.contains_key(*k))
                    .map(|(k, _)| k.clone())
                    .collect();
                if !missing.is_empty() {
                    return Err(missing);
                }
                Ok(vec![weights.iter().map(|(k, w)| w * value.get(k).copied().unwrap_or(0.0)).sum()])
            }
            Goal::Order { kinds } => Ok(kinds.iter().map(|k| value.get(k).copied().unwrap_or(0.0)).collect()),
        }
    }

    /// How many components a score has.
    pub fn len(&self) -> usize {
        match self {
            Goal::Weighted { .. } => 1,
            Goal::Order { kinds } => kinds.len(),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Goal::Weighted { weights } => weights
                .iter()
                .map(|(k, w)| if *w == 1.0 { k.clone() } else { format!("{w}*{k}") })
                .collect::<Vec<_>>()
                .join(" + "),
            Goal::Order { kinds } => format!("order {}", kinds.join(", ")),
        }
    }

    /// A score as text: one number for a weighted sum, `kind=n, ...` in
    /// goal order for an order.
    pub fn total_text(&self, score: &[f64]) -> String {
        match self {
            Goal::Weighted { .. } => num(score[0]),
            Goal::Order { kinds } => {
                kinds.iter().zip(score).map(|(k, x)| format!("{k}={}", num(*x))).collect::<Vec<_>>().join(", ")
            }
        }
    }

    /// A score in JSON: a number for a weighted sum (as before this goal
    /// form existed), an object of kind -> total in goal order for an order.
    pub fn score_json(&self, score: &[f64]) -> Value {
        match self {
            Goal::Weighted { .. } => json!(score[0]),
            Goal::Order { kinds } => {
                Value::Object(kinds.iter().zip(score).map(|(k, x)| (k.clone(), json!(x))).collect())
            }
        }
    }

    /// The goal in JSON: the weights (kind -> number) for a weighted sum,
    /// `{"order": [kinds]}` for an order.
    pub fn json(&self) -> Value {
        match self {
            Goal::Weighted { weights } => json!(weights),
            Goal::Order { kinds } => json!({ "order": kinds }),
        }
    }
}

/// `--goal <kind>`, `--goal '{"kind": weight, ...}'` or `--goal
/// 'order:kind1,kind2,...'`. Omitted, it is the one kind every valued
/// candidate carries, if there is exactly one. Anything else is an error:
/// an order that names no kind, a kind twice, or a kind no candidate's
/// value carries, and a goal that mixes weights with an order.
pub fn parse_goal(raw: Option<&str>, candidates: &[Candidate]) -> Result<Goal, CliError> {
    let seen_kinds = || -> BTreeSet<&String> {
        candidates.iter().filter_map(|c| c.value.as_ref()).flat_map(|v| v.keys()).collect()
    };
    match raw {
        Some(s) if s.trim_start().starts_with('{') => {
            let m: Map<String, Value> = serde_json::from_str(s)
                .map_err(|e| CliError::Usage(format!("--goal must be a kind, a JSON object of kind -> weight, or order:kind1,kind2,...: {e}")))?;
            let mut weights = BTreeMap::new();
            for (k, w) in m {
                if w.is_array() || w.is_string() || k == "order" {
                    return Err(CliError::Usage(
                        "--goal is either weights ('{\"kind\": weight, ...}') or an order ('order:kind1,kind2,...'), never both".into(),
                    ));
                }
                let w = w
                    .as_f64()
                    .filter(|w| w.is_finite())
                    .ok_or_else(|| CliError::Usage(format!("--goal weight for '{k}' must be a finite number")))?;
                weights.insert(k, w);
            }
            if weights.values().all(|w| *w == 0.0) {
                return Err(CliError::Usage("--goal needs at least one non-zero weight".into()));
            }
            Ok(Goal::Weighted { weights })
        }
        Some(s) if s.trim_start().starts_with("order:") => {
            let list = s.trim_start()["order:".len()..].trim();
            if list.is_empty() {
                return Err(CliError::Usage("--goal order: names no kind; write order:kind1,kind2,...".into()));
            }
            let mut kinds: Vec<String> = Vec::new();
            for k in list.split(',') {
                let k = k.trim();
                if k.is_empty() {
                    return Err(CliError::Usage(format!("--goal '{s}' has an empty kind; write order:kind1,kind2,...")));
                }
                if k.contains(['{', '}', ':', '=', '*', '"']) {
                    return Err(CliError::Usage(format!(
                        "--goal order kind '{k}' is not a kind name; an order is kinds only, never weights ('{{\"kind\": weight}}' is the other goal form, not to be mixed in)"
                    )));
                }
                if kinds.iter().any(|seen| seen == k) {
                    return Err(CliError::Usage(format!("--goal order names '{k}' twice")));
                }
                kinds.push(k.to_string());
            }
            if kinds.len() > MAX_ORDER_KINDS {
                return Err(CliError::Usage(format!(
                    "--goal order names {} kinds; a claim's value allows {MAX_ORDER_KINDS}",
                    kinds.len()
                )));
            }
            let seen = seen_kinds();
            if let Some(unknown) = kinds.iter().find(|k| !seen.contains(k)) {
                return Err(CliError::Usage(format!(
                    "--goal order names '{unknown}', a kind no candidate's value carries (the values name: {})",
                    if seen.is_empty() { "none".to_string() } else { seen.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(", ") }
                )));
            }
            Ok(Goal::Order { kinds })
        }
        Some(kind) if kind.contains(',') => Err(CliError::Usage(format!(
            "--goal '{kind}' is not one kind; an ordering of kinds is written order:{kind}"
        ))),
        Some(kind) => Ok(Goal::Weighted { weights: BTreeMap::from([(kind.to_string(), 1.0)]) }),
        None => {
            let kinds = seen_kinds();
            match kinds.len() {
                0 => Err(CliError::Usage(
                    "no candidate carries a value, so there is nothing to compare; give each a \"value\"".into(),
                )),
                1 => Ok(Goal::Weighted { weights: BTreeMap::from([(kinds.into_iter().next().unwrap().clone(), 1.0)]) }),
                _ => Err(CliError::Usage(format!(
                    "the values name several kinds ({}); say how to compare them with --goal, e.g. --goal '{{\"{}\": 1}}' or --goal 'order:{}'",
                    kinds.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(", "),
                    kinds.iter().next().unwrap(),
                    kinds.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(",")
                ))),
            }
        }
    }
}

// ─── Supply ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Avail {
    /// What a claim may take now: `raAvailable` (`raCurrent - raReserved`,
    /// computed when an older core omits it), plus the overage
    /// line on a `MeteredOverage` dimension.
    Finite(f64),
    /// A `Reporting` dimension, or a `MeteredOverage` one with no line:
    /// never refused.
    Unbounded,
}

#[derive(Debug, Default, Clone)]
pub struct Supply {
    /// Bucket -> status, as read.
    pub status: BTreeMap<String, String>,
    pub avail: BTreeMap<(String, String), Avail>,
}

impl Supply {
    pub fn from_buckets(buckets: &BTreeMap<String, Value>) -> Supply {
        let mut s = Supply::default();
        for (id, b) in buckets {
            let status = b.get("bucketStatus").and_then(Value::as_str).unwrap_or("?").to_string();
            s.status.insert(id.clone(), status);
            if let Some(res) = b.get("bucketResources").and_then(Value::as_object) {
                for (dim, ra) in res {
                    let available = super::status::ra_available(ra);
                    let a = match ra.get("raMode").and_then(Value::as_str).unwrap_or("Locking") {
                        "Reporting" => Avail::Unbounded,
                        "MeteredOverage" => match ra.get("raOverageLimit").and_then(Value::as_f64) {
                            None => Avail::Unbounded,
                            Some(line) => Avail::Finite((available + line).max(0.0)),
                        },
                        _ => Avail::Finite(available.max(0.0)),
                    };
                    s.avail.insert((id.clone(), dim.clone()), a);
                }
            }
        }
        s
    }
}

// ─── The plan ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Options {
    pub unvalued_first: bool,
    pub node_limit: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// Submit it; `target` is the index into `targets` a `FirstOf` claim is
    /// narrowed to (always 0 for `AllOf`, which pays every target).
    Submit { target: usize },
    /// `--unvalued first`: assumed submitted before the valued ones.
    AssumedUnvalued { target: usize },
    /// Valued and fits alone, but not in the best set.
    LeftOut { reasons: Vec<String> },
    Unvalued { missing: Vec<String> },
    /// `--unvalued first` and it did not fit what the earlier ones left.
    UnvaluedDoesNotFit { reasons: Vec<String> },
    NotWorth,
    Infeasible { reasons: Vec<String> },
}

#[derive(Debug, Clone)]
pub struct Item {
    /// The goal's score: one component for a weighted sum, one per kind of
    /// an order.
    pub score: Option<Vec<f64>>,
    pub decision: Decision,
}

#[derive(Debug, Clone)]
pub struct Usage {
    pub bucket: String,
    pub dim: String,
    pub available: Avail,
    pub used: f64,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub items: Vec<Item>,
    /// The plan's score, the same shape as an item's (`Goal::len`).
    pub total: Vec<f64>,
    /// An upper bound on the best total, per component (every set's score
    /// is below it component by component, so a fortiori lexicographically);
    /// equal to `total` when `optimal`.
    pub bound: Vec<f64>,
    pub optimal: bool,
    pub nodes: u64,
    pub usage: Vec<Usage>,
    pub unvalued_first: bool,
}

/// One way to pay a claim: the resources it takes, as (resource index, amount).
#[derive(Debug, Clone)]
struct Opt {
    target: usize,
    needs: Vec<(usize, f64)>,
    surrogate: f64,
}

struct Resources {
    keys: Vec<(String, String)>,
    index: BTreeMap<(String, String), usize>,
    /// `None`: unbounded.
    cap: Vec<Option<f64>>,
}

impl Resources {
    fn build(candidates: &[Candidate], supply: &Supply) -> Resources {
        let mut keys = Vec::new();
        let mut index = BTreeMap::new();
        let mut cap = Vec::new();
        for c in candidates {
            for t in &c.targets {
                for dim in t.amounts.keys() {
                    let k = (t.bucket.clone(), dim.clone());
                    if index.contains_key(&k) {
                        continue;
                    }
                    let active = supply.status.get(&t.bucket).map(String::as_str) == Some("Active");
                    let c = match supply.avail.get(&k) {
                        _ if !active => Some(0.0),
                        Some(Avail::Finite(a)) => Some(*a),
                        Some(Avail::Unbounded) => None,
                        None => Some(0.0),
                    };
                    index.insert(k.clone(), keys.len());
                    keys.push(k);
                    cap.push(c);
                }
            }
        }
        Resources { keys, index, cap }
    }
}

/// Why `t` cannot be paid from `rem`, one line per short dimension.
fn shortages(t: &Target, supply: &Supply, res: &Resources, rem: &[Option<f64>], after_plan: bool) -> Vec<String> {
    let status = supply.status.get(&t.bucket).map(String::as_str).unwrap_or("?");
    if status != "Active" {
        return vec![format!("bucket {} is {status}, not Active", t.bucket)];
    }
    let mut out = Vec::new();
    for (dim, need) in &t.amounts {
        let k = (t.bucket.clone(), dim.clone());
        if !supply.avail.contains_key(&k) {
            out.push(format!("bucket {} has no dimension '{dim}'", t.bucket));
            continue;
        }
        if let Some(r) = rem[res.index[&k]] {
            if *need > r + EPS {
                let left = if after_plan { "left after the plan" } else { "available" };
                out.push(format!("bucket {} {dim}: needs {}, {} {left}", t.bucket, num(*need), num(r)));
            }
        }
    }
    out
}

fn fits(o: &Opt, rem: &[Option<f64>]) -> bool {
    o.needs.iter().all(|(r, n)| rem[*r].map_or(true, |c| *n <= c + EPS))
}

fn take(o: &Opt, rem: &mut [Option<f64>], sign: f64) {
    for (r, n) in &o.needs {
        if let Some(c) = rem[*r].as_mut() {
            *c -= sign * n;
        }
    }
}

pub fn plan(candidates: &[Candidate], supply: &Supply, goal: &Goal, opts: &Options) -> Plan {
    let res = Resources::build(candidates, supply);
    let mut rem: Vec<Option<f64>> = res.cap.clone();

    let options_of = |c: &Candidate, cap: &[Option<f64>]| -> Vec<Opt> {
        let mut opts: Vec<Opt> = c
            .targets
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let mut needs: BTreeMap<usize, f64> = BTreeMap::new();
                for (dim, n) in &t.amounts {
                    if *n > 0.0 {
                        *needs.entry(res.index[&(t.bucket.clone(), dim.clone())]).or_insert(0.0) += n;
                    }
                }
                let needs: Vec<(usize, f64)> = needs.into_iter().collect();
                let surrogate = needs
                    .iter()
                    .filter_map(|(r, n)| cap[*r].filter(|c| *c > EPS).map(|c| n / c))
                    .sum();
                Opt { target: i, needs, surrogate }
            })
            .collect();
        if !c.first_of {
            // AllOf pays every target: one option, the sum.
            let mut needs: BTreeMap<usize, f64> = BTreeMap::new();
            for o in &opts {
                for (r, n) in &o.needs {
                    *needs.entry(*r).or_insert(0.0) += n;
                }
            }
            let needs: Vec<(usize, f64)> = needs.into_iter().collect();
            let surrogate = needs
                .iter()
                .filter_map(|(r, n)| cap[*r].filter(|c| *c > EPS).map(|c| n / c))
                .sum();
            opts = vec![Opt { target: 0, needs, surrogate }];
        }
        opts
    };

    let mut items: Vec<Item> = Vec::with_capacity(candidates.len());
    let mut all_opts: Vec<Vec<Opt>> = Vec::with_capacity(candidates.len());
    for c in candidates {
        let os = options_of(c, &res.cap);
        let score = c.value.as_ref().map(|v| goal.score(v));
        let feasible: Vec<Opt> = os.into_iter().filter(|o| fits(o, &res.cap)).collect();
        let infeasible_reasons = || -> Vec<String> {
            let mut rs = Vec::new();
            for (i, t) in c.targets.iter().enumerate() {
                for s in shortages(t, supply, &res, &res.cap, false) {
                    rs.push(if c.first_of { format!("target {i}: {s}") } else { s });
                }
            }
            rs
        };
        let zero = vec![0.0; goal.len()];
        let decision = match &score {
            _ if feasible.is_empty() => Decision::Infeasible { reasons: infeasible_reasons() },
            None => Decision::Unvalued { missing: vec![] },
            Some(Err(missing)) => Decision::Unvalued { missing: missing.clone() },
            // Worth nothing, or less, lexicographically: (0, 5) is worth
            // something under an order, (-1, 100) is not.
            Some(Ok(s)) if lex_cmp(s, &zero) != std::cmp::Ordering::Greater => Decision::NotWorth,
            Some(Ok(_)) => Decision::LeftOut { reasons: vec![] },
        };
        items.push(Item { score: score.and_then(Result::ok), decision });
        all_opts.push(feasible);
    }

    // `--unvalued first`: the unvalued are assumed submitted first, in order.
    if opts.unvalued_first {
        for (i, c) in candidates.iter().enumerate() {
            if !matches!(items[i].decision, Decision::Unvalued { .. }) {
                continue;
            }
            match all_opts[i].iter().find(|o| fits(o, &rem)) {
                Some(o) => {
                    take(o, &mut rem, 1.0);
                    items[i].decision = Decision::AssumedUnvalued { target: o.target };
                }
                None => {
                    let reasons = c
                        .targets
                        .iter()
                        .flat_map(|t| shortages(t, supply, &res, &rem, false))
                        .collect();
                    items[i].decision = Decision::UnvaluedDoesNotFit { reasons };
                }
            }
        }
    }

    // The search, over what the unvalued left.
    let surrogate_of = |o: &Opt| -> f64 {
        o.needs.iter().filter_map(|(r, n)| res.cap[*r].filter(|c| *c > EPS).map(|c| n / c)).sum()
    };
    let mut order: Vec<usize> = (0..candidates.len())
        .filter(|i| matches!(items[*i].decision, Decision::LeftOut { .. }))
        .filter(|i| all_opts[*i].iter().any(|o| fits(o, &rem)))
        .collect();
    let mut s_opts: Vec<Vec<Opt>> = vec![];
    for &i in &order {
        let mut os: Vec<Opt> = all_opts[i].iter().filter(|o| fits(o, &rem)).cloned().collect();
        for o in os.iter_mut() {
            o.surrogate = surrogate_of(o);
        }
        os.sort_by(|a, b| a.surrogate.total_cmp(&b.surrogate));
        s_opts.push(os);
    }
    let weight: Vec<f64> = s_opts.iter().map(|os| os[0].surrogate).collect();
    let value: Vec<Vec<f64>> = order.iter().map(|i| items[*i].score.clone().unwrap()).collect();
    let dims = goal.len();
    // A component's density: value over surrogate weight; a weightless
    // claim is first if it is worth anything, last if it costs.
    let density = |v: f64, w: f64| -> f64 {
        if w <= EPS {
            if v > 0.0 {
                f64::INFINITY
            } else if v < 0.0 {
                f64::NEG_INFINITY
            } else {
                0.0
            }
        } else {
            v / w
        }
    };
    // The search visits the claims by density of the first component,
    // then of the next (an order's tie-breaks), then in the order given.
    let mut idx: Vec<usize> = (0..order.len()).collect();
    idx.sort_by(|a, b| {
        (0..dims)
            .map(|d| density(value[*b][d], weight[*b]).total_cmp(&density(value[*a][d], weight[*a])))
            .find(|o| o.is_ne())
            .unwrap_or_else(|| a.cmp(b))
    });
    order = idx.iter().map(|k| order[*k]).collect();
    let s_opts: Vec<Vec<Opt>> = idx.iter().map(|k| s_opts[*k].clone()).collect();
    let weight: Vec<f64> = idx.iter().map(|k| weight[*k]).collect();
    let value: Vec<Vec<f64>> = idx.iter().map(|k| value[*k].clone()).collect();
    // Per component, the claims worth something on it by that component's
    // density, for the fractional fill of `Search::bound`. For a weighted
    // sum this is the search order itself.
    let by_density: Vec<Vec<usize>> = (0..dims)
        .map(|d| {
            let mut ks: Vec<usize> = (0..order.len()).filter(|k| value[*k][d] > 0.0).collect();
            ks.sort_by(|a, b| {
                density(value[*b][d], weight[*b]).total_cmp(&density(value[*a][d], weight[*a])).then(a.cmp(b))
            });
            ks
        })
        .collect();

    let mut search = Search {
        opts: &s_opts,
        weight: &weight,
        value: &value,
        by_density: &by_density,
        cap: &res.cap,
        rem: rem.clone(),
        chosen: vec![None; order.len()],
        best: vec![None; order.len()],
        best_value: vec![0.0; dims],
        nodes: 0,
        node_limit: opts.node_limit,
        cut: false,
    };
    // Greedy first, so pruning starts from something.
    {
        let mut r = rem.clone();
        let mut v = vec![0.0; dims];
        for (k, os) in s_opts.iter().enumerate() {
            if let Some((j, o)) = os.iter().enumerate().find(|(_, o)| fits(o, &r)) {
                take(o, &mut r, 1.0);
                search.best[k] = Some(j);
                add(&mut v, &value[k], 1.0);
            }
        }
        search.best_value = v;
    }
    let root_bound = search.bound(0, &vec![0.0; dims]);
    search.dfs(0, &mut vec![0.0; dims]);
    let optimal = !search.cut;
    let mut best = search.best.clone();
    let nodes = search.nodes;

    // Past the node limit: fill what is left with anything that still fits.
    let mut after = rem.clone();
    for (k, c) in best.iter().enumerate() {
        if let Some(j) = c {
            take(&s_opts[k][*j], &mut after, 1.0);
        }
    }
    if !optimal {
        for k in 0..order.len() {
            if best[k].is_none() {
                if let Some((j, o)) = s_opts[k].iter().enumerate().find(|(_, o)| fits(o, &after)) {
                    take(o, &mut after, 1.0);
                    best[k] = Some(j);
                }
            }
        }
    }

    let mut total = vec![0.0; dims];
    let mut users: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for (k, &i) in order.iter().enumerate() {
        if let Some(j) = best[k] {
            let o = &s_opts[k][j];
            items[i].decision = Decision::Submit { target: o.target };
            add(&mut total, &value[k], 1.0);
            for (r, _) in &o.needs {
                users.entry(*r).or_default().push(candidates[i].id.clone());
            }
        }
    }
    for (i, item) in items.iter().enumerate() {
        if let Decision::AssumedUnvalued { target } = item.decision {
            let c = &candidates[i];
            for t in if c.first_of { &c.targets[target..=target] } else { &c.targets[..] } {
                for dim in t.amounts.keys() {
                    users
                        .entry(res.index[&(t.bucket.clone(), dim.clone())])
                        .or_default()
                        .push(format!("{} (unvalued)", c.id));
                }
            }
        }
    }

    // Why each valued claim that fits alone was left out.
    for (i, c) in candidates.iter().enumerate() {
        if !matches!(items[i].decision, Decision::LeftOut { .. }) {
            continue;
        }
        let mut reasons = Vec::new();
        for (ti, t) in c.targets.iter().enumerate() {
            if c.first_of && !all_opts[i].iter().any(|o| o.target == ti) {
                continue;
            }
            for dim in t.amounts.keys() {
                let r = res.index[&(t.bucket.clone(), dim.clone())];
                let need = t.amounts[dim];
                if let Some(left) = after[r] {
                    if need > left + EPS {
                        let by = users.get(&r).map(|u| short_list(u)).unwrap_or_default();
                        let pre = if c.first_of { format!("target {ti}: ") } else { String::new() };
                        reasons.push(format!(
                            "{pre}bucket {} {dim}: needs {}, {} left after the plan{}",
                            t.bucket,
                            num(need),
                            num(left),
                            if by.is_empty() { String::new() } else { format!(" (taken by {by})") }
                        ));
                    }
                }
            }
        }
        items[i].decision = Decision::LeftOut { reasons };
    }

    let usage = res
        .keys
        .iter()
        .enumerate()
        .map(|(r, (b, d))| Usage {
            bucket: b.clone(),
            dim: d.clone(),
            available: supply.avail.get(&(b.clone(), d.clone())).copied().unwrap_or(Avail::Finite(0.0)),
            used: match (res.cap[r], after[r]) {
                (Some(c), Some(a)) => c - a,
                _ => {
                    // Unbounded: sum what the plan takes.
                    items
                        .iter()
                        .enumerate()
                        .filter_map(|(i, it)| match it.decision {
                            Decision::Submit { target } | Decision::AssumedUnvalued { target } => {
                                let c = &candidates[i];
                                let ts = if c.first_of { &c.targets[target..=target] } else { &c.targets[..] };
                                Some(ts.iter().filter(|t| t.bucket == *b).filter_map(|t| t.amounts.get(d)).sum::<f64>())
                            }
                            _ => None,
                        })
                        .sum()
                }
            },
        })
        .collect();

    let bound = if optimal {
        total.clone()
    } else {
        root_bound.iter().zip(&total).map(|(b, t)| b.max(*t)).collect()
    };
    Plan {
        items,
        total,
        bound,
        optimal,
        nodes,
        usage,
        unvalued_first: opts.unvalued_first,
    }
}

/// `acc += sign * v`, component by component.
fn add(acc: &mut [f64], v: &[f64], sign: f64) {
    for (a, x) in acc.iter_mut().zip(v) {
        *a += sign * x;
    }
}

struct Search<'a> {
    opts: &'a [Vec<Opt>],
    weight: &'a [f64],
    /// Scores, in search order; all of one length.
    value: &'a [Vec<f64>],
    /// Per component, the claims (search indices) worth something on it,
    /// by that component's density, descending.
    by_density: &'a [Vec<usize>],
    cap: &'a [Option<f64>],
    rem: Vec<Option<f64>>,
    chosen: Vec<Option<usize>>,
    best: Vec<Option<usize>>,
    best_value: Vec<f64>,
    nodes: u64,
    node_limit: u64,
    cut: bool,
}

impl Search<'_> {
    /// `cur` plus, per component, the fractional fill in that component's
    /// density order of the surrogate capacity left: every finite
    /// constraint divided by its capacity and summed into one. Any
    /// completion that fits the real constraints fits this one, so each
    /// component is an upper bound on what the claims from `k` on can add
    /// to it, on its own.
    ///
    /// That is enough for the lexicographic prune in `dfs`: a completion
    /// better than the incumbent matches it on the components before some
    /// `d` and beats it on `d`, and every component of this bound is at
    /// least the completion's, so the bound vector is then above the
    /// incumbent lexicographically too. The contrapositive is the prune: a
    /// bound at or below the incumbent means no completion beats it. The
    /// components are relaxed independently (the fill that reaches the
    /// bound on `d` need not be the fill that reaches it on `d - 1`), which
    /// makes the bound looser than a joint one and never invalid. The one
    /// component of a weighted sum is exactly the scalar bound this had
    /// before orders existed.
    fn bound(&self, k: usize, cur: &[f64]) -> Vec<f64> {
        let slack: f64 = self
            .rem
            .iter()
            .zip(self.cap)
            .filter_map(|(r, c)| match (r, c) {
                (Some(r), Some(c)) if *c > EPS => Some(r / c),
                _ => None,
            })
            .sum();
        let mut b = cur.to_vec();
        for (d, bd) in b.iter_mut().enumerate() {
            let mut s = slack;
            for &j in &self.by_density[d] {
                if j < k {
                    continue;
                }
                let w = self.weight[j];
                let v = self.value[j][d];
                if w <= s + EPS {
                    *bd += v;
                    s -= w;
                } else {
                    *bd += v * (s / w);
                    break;
                }
            }
        }
        b
    }

    fn dfs(&mut self, k: usize, cur: &mut Vec<f64>) {
        // A strict improvement only: on a full tie the set found first
        // stays, which is the greedy seed, then the DFS's own order (take
        // before leave, by density, cheapest target first).
        if lex_cmp(cur, &self.best_value) == std::cmp::Ordering::Greater {
            self.best_value = cur.clone();
            self.best = self.chosen.clone();
        }
        if k == self.value.len() {
            return;
        }
        self.nodes += 1;
        if self.nodes > self.node_limit {
            self.cut = true;
            return;
        }
        if lex_cmp(&self.bound(k, cur), &self.best_value) != std::cmp::Ordering::Greater {
            return;
        }
        for j in 0..self.opts[k].len() {
            if fits(&self.opts[k][j], &self.rem) {
                let o = &self.opts[k][j];
                take(o, &mut self.rem, 1.0);
                self.chosen[k] = Some(j);
                add(cur, &self.value[k], 1.0);
                self.dfs(k + 1, cur);
                add(cur, &self.value[k], -1.0);
                self.chosen[k] = None;
                let o = &self.opts[k][j];
                take(o, &mut self.rem, -1.0);
                if self.cut {
                    return;
                }
            }
        }
        self.dfs(k + 1, cur);
    }
}

// ─── Output ─────────────────────────────────────────────────────────────────

fn num(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e15 {
        format!("{}", x as i64)
    } else {
        format!("{}", (x * 1e6).round() / 1e6)
    }
}

fn short_list(ids: &[String]) -> String {
    let mut uniq: Vec<&String> = vec![];
    for i in ids {
        if !uniq.contains(&i) {
            uniq.push(i);
        }
    }
    let shown: Vec<&str> = uniq.iter().take(5).map(|s| s.as_str()).collect();
    if uniq.len() > 5 {
        format!("{} and {} more", shown.join(", "), uniq.len() - 5)
    } else {
        shown.join(", ")
    }
}

/// A score as text: the number, or `(n1, n2, ...)` for an order.
fn score_text(s: &[f64]) -> String {
    if s.len() == 1 {
        num(s[0])
    } else {
        format!("({})", s.iter().map(|x| num(*x)).collect::<Vec<_>>().join(", "))
    }
}

fn value_text(v: &Option<BTreeMap<String, f64>>) -> String {
    match v {
        None => "unvalued".into(),
        Some(m) => m.iter().map(|(k, x)| format!("{k}={}", num(*x))).collect::<Vec<_>>().join(", "),
    }
}

/// The body to `POST /claims`: the candidate's claim, with a `FirstOf`
/// narrowed to the target the plan chose, so the service cannot pick another
/// one the plan did not count.
pub fn submit_body(c: &Candidate, target: usize) -> Value {
    let mut body = c.claim.clone();
    if c.first_of {
        body["clrTargets"] = json!([c.targets[target].raw.clone()]);
    }
    body
}

fn target_text(c: &Candidate, target: usize) -> String {
    if c.first_of {
        format!("from {} (FirstOf, narrowed to this target)", c.targets[target].bucket)
    } else {
        format!(
            "from {}",
            c.targets.iter().map(|t| t.bucket.as_str()).collect::<Vec<_>>().join(" + ")
        )
    }
}

fn avail_text(a: Avail) -> String {
    match a {
        Avail::Finite(x) => num(x),
        Avail::Unbounded => "unbounded".into(),
    }
}

pub fn render_text(plan: &Plan, candidates: &[Candidate], goal: &Goal, read_at: u64) -> String {
    let buckets: BTreeSet<&str> = candidates.iter().flat_map(|c| c.targets.iter().map(|t| t.bucket.as_str())).collect();
    let mut out = format!(
        "packing dry run: {} candidate claims over {} buckets, goal: {} (balances read at unix {read_at})\n",
        candidates.len(),
        buckets.len(),
        goal.describe()
    );
    let submit: Vec<usize> =
        (0..candidates.len()).filter(|i| matches!(plan.items[*i].decision, Decision::Submit { .. })).collect();
    out.push_str(&format!(
        "plan: submit {} claims, goal total {}, {}\n",
        submit.len(),
        goal.total_text(&plan.total),
        if plan.optimal {
            format!("the best set (search nodes: {})", plan.nodes)
        } else {
            format!(
                "the best found before --node-limit; no set is worth more than {} (search nodes: {})",
                goal.total_text(&plan.bound),
                plan.nodes
            )
        }
    ));
    let line = |out: &mut String, tag: &str, i: usize, rest: String| {
        let c = &candidates[i];
        let score = plan.items[i].score.as_ref().map(|s| format!("goal {}", score_text(s))).unwrap_or_else(|| "-".into());
        out.push_str(&format!("  {tag:<9} {}  {score}  [{}]  {rest}\n", c.id, value_text(&c.value)));
    };
    for &i in &submit {
        if let Decision::Submit { target } = plan.items[i].decision {
            line(&mut out, "submit", i, target_text(&candidates[i], target));
        }
    }
    let mut first = true;
    for (i, it) in plan.items.iter().enumerate() {
        let (tag, rest) = match &it.decision {
            Decision::Submit { .. } => continue,
            Decision::AssumedUnvalued { target } => (
                "unvalued",
                format!("assumed submitted first (--unvalued first), {}", target_text(&candidates[i], *target)),
            ),
            Decision::LeftOut { reasons } => ("left out", reasons.join("; ")),
            Decision::Unvalued { missing } if missing.is_empty() => (
                "unvalued",
                if plan.unvalued_first {
                    "not compared".into()
                } else {
                    "not compared, and not in the plan: an absent value is not zero (--unvalued first counts it as submitted first)".into()
                },
            ),
            Decision::Unvalued { missing } => (
                "unvalued",
                format!("no value for {} that the goal weighs; a missing kind is not taken as zero", missing.join(", ")),
            ),
            Decision::UnvaluedDoesNotFit { reasons } => {
                ("unvalued", format!("does not fit what the earlier unvalued claims leave: {}", reasons.join("; ")))
            }
            Decision::NotWorth => (
                "not worth",
                match goal {
                    Goal::Weighted { .. } => "goal value is 0 or less: it would only spend supply".into(),
                    Goal::Order { .. } => "worth 0 or less on every kind of the order: it would only spend supply".into(),
                },
            ),
            Decision::Infeasible { reasons } => ("too big", format!("does not fit even alone: {}", reasons.join("; "))),
        };
        if first {
            out.push_str("not submitted:\n");
            first = false;
        }
        line(&mut out, tag, i, rest);
    }
    out.push_str("supply (available now = current - reserved, plus an overage line):\n");
    for u in &plan.usage {
        let left = match u.available {
            Avail::Finite(a) => num(a - u.used),
            Avail::Unbounded => "unbounded".into(),
        };
        out.push_str(&format!(
            "  {} {}: available {}, plan takes {}, left {left}\n",
            u.bucket,
            u.dim,
            avail_text(u.available),
            num(u.used)
        ));
    }
    out.push_str(
        "nothing was debited or held. The plan is stale as soon as anything else consumes or reserves on these \
         buckets. Submit each chosen claim with POST /claims (the bodies are under \"submit\" in --format json), \
         or hold them first with claim reservations. Assumed: every claim is granted in full, \
         consume-class floors are not modelled, and buckets are independent.",
    );
    out
}

pub fn plan_json(plan: &Plan, candidates: &[Candidate], goal: &Goal, read_at: u64) -> Value {
    let items: Vec<Value> = plan
        .items
        .iter()
        .zip(candidates)
        .map(|(it, c)| {
            let (decision, extra) = match &it.decision {
                Decision::Submit { target } => ("submit", json!({ "submit": submit_body(c, *target) })),
                Decision::AssumedUnvalued { target } => {
                    ("assumed_unvalued", json!({ "submit": submit_body(c, *target) }))
                }
                Decision::LeftOut { reasons } => ("left_out", json!({ "reasons": reasons })),
                Decision::Unvalued { missing } => ("unvalued", json!({ "missingKinds": missing })),
                Decision::UnvaluedDoesNotFit { reasons } => ("unvalued_does_not_fit", json!({ "reasons": reasons })),
                Decision::NotWorth => ("not_worth", json!({})),
                Decision::Infeasible { reasons } => ("infeasible", json!({ "reasons": reasons })),
            };
            let mut o = json!({
                "id": c.id,
                "decision": decision,
                "value": c.value,
                "goalValue": it.score.as_ref().map(|s| goal.score_json(s)),
            });
            if let (Some(o), Some(e)) = (o.as_object_mut(), extra.as_object()) {
                o.extend(e.clone());
            }
            o
        })
        .collect();
    json!({
        "goal": goal.json(),
        "readAtUnix": read_at,
        "optimal": plan.optimal,
        "total": goal.score_json(&plan.total),
        "bound": goal.score_json(&plan.bound),
        "nodes": plan.nodes,
        "unvaluedFirst": plan.unvalued_first,
        "items": items,
        "supply": plan.usage.iter().map(|u| json!({
            "bucketId": u.bucket,
            "dimension": u.dim,
            "available": match u.available { Avail::Finite(a) => json!(a), Avail::Unbounded => json!(null) },
            "planTakes": u.used,
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bucket(status: &str, dims: &[(&str, f64, f64)]) -> Value {
        let mut res = Map::new();
        for (d, cur, reserved) in dims {
            res.insert(d.to_string(), json!({ "raCurrent": cur, "raReserved": reserved, "raMode": "Locking" }));
        }
        json!({ "bucketStatus": status, "bucketResources": res })
    }

    fn supply(buckets: &[(&str, Value)]) -> Supply {
        Supply::from_buckets(&buckets.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
    }

    fn opts() -> Options {
        Options { unvalued_first: false, node_limit: DEFAULT_NODE_LIMIT }
    }

    fn submitted(plan: &Plan, cs: &[Candidate]) -> Vec<String> {
        cs.iter()
            .zip(&plan.items)
            .filter(|(_, it)| matches!(it.decision, Decision::Submit { .. }))
            .map(|(c, _)| c.id.clone())
            .collect()
    }

    fn goal(kind: &str) -> Goal {
        Goal::Weighted { weights: BTreeMap::from([(kind.to_string(), 1.0)]) }
    }

    fn order(kinds: &[&str]) -> Goal {
        Goal::Order { kinds: kinds.iter().map(|k| k.to_string()).collect() }
    }

    #[test]
    fn value_is_read_from_the_claims_clr_value() {
        let cs = parse_candidates(
            r#"[{"id":"a","clrValue":{"revenue":3},"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}]},
                {"id":"b","claim":{"clrValue":7,"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}]}},
                {"id":"c","value":2,"claim":{"clrValue":2,"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}]}},
                {"id":"d","clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}]}]"#,
        )
        .unwrap();
        assert_eq!(cs[0].value.as_ref().unwrap()["revenue"], 3.0);
        assert_eq!(cs[1].value.as_ref().unwrap()[SCALAR_KIND], 7.0);
        assert_eq!(cs[2].value.as_ref().unwrap()[SCALAR_KIND], 2.0);
        assert!(cs[3].value.is_none());
        assert!(cs[0].claim.get("clrValue").is_some());
    }

    #[test]
    fn disagreeing_values_are_refused() {
        let e = parse_candidates(
            r#"[{"id":"a","value":1,"clrValue":2,"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}]}]"#,
        )
        .unwrap_err();
        assert!(format!("{e}").contains("differ"));
    }

    #[test]
    fn picks_the_best_set_not_the_greedy_one() {
        // Capacity 10. Greedy by density takes a (6/5 = 1.2) then nothing
        // else fits; b + c (5 + 5 = 10) are worth 10 together.
        let cs = parse_candidates(
            r#"[
            {"id":"a","value":7,"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":6}}]},
            {"id":"b","value":5,"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":5}}]},
            {"id":"c","value":5,"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":5}}]}
        ]"#,
        )
        .unwrap();
        let s = supply(&[("B", bucket("Active", &[("t", 12.0, 2.0)]))]);
        let p = plan(&cs, &s, &goal("value"), &opts());
        assert_eq!(submitted(&p, &cs), vec!["b", "c"]);
        assert_eq!(p.total, vec![10.0]);
        assert!(p.optimal);
        match &p.items[0].decision {
            Decision::LeftOut { reasons } => {
                assert_eq!(reasons, &vec!["bucket B t: needs 6, 0 left after the plan (taken by b, c)".to_string()])
            }
            d => panic!("unexpected {d:?}"),
        }
    }

    #[test]
    fn holds_count_against_supply_and_inactive_buckets_take_nothing() {
        let cs = parse_candidates(
            r#"[
            {"id":"x","value":1,"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":5}}]},
            {"id":"y","value":1,"clrTargets":[{"ctBucketId":"F","ctAmounts":{"t":1}}]},
            {"id":"z","value":1,"clrTargets":[{"ctBucketId":"B","ctAmounts":{"nope":1}}]}
        ]"#,
        )
        .unwrap();
        let s = supply(&[
            ("B", bucket("Active", &[("t", 8.0, 4.0)])),
            ("F", bucket("Frozen", &[("t", 100.0, 0.0)])),
        ]);
        let p = plan(&cs, &s, &goal("value"), &opts());
        assert_eq!(
            p.items[0].decision,
            Decision::Infeasible { reasons: vec!["bucket B t: needs 5, 4 available".into()] }
        );
        assert_eq!(
            p.items[1].decision,
            Decision::Infeasible { reasons: vec!["bucket F is Frozen, not Active".into()] }
        );
        assert_eq!(
            p.items[2].decision,
            Decision::Infeasible { reasons: vec!["bucket B has no dimension 'nope'".into()] }
        );
    }

    #[test]
    fn all_of_needs_every_target_and_first_of_is_narrowed_to_one() {
        let cs = parse_candidates(
            r#"[
            {"id":"both","value":10,"clrTargets":[
                {"ctBucketId":"A","ctAmounts":{"t":5}},{"ctBucketId":"B","ctAmounts":{"t":5}}]},
            {"id":"either","value":4,"clrStrategy":{"tag":"FirstOf","contents":"PickInOrder"},"clrTargets":[
                {"ctBucketId":"A","ctAmounts":{"t":5}},{"ctBucketId":"B","ctAmounts":{"t":3}}]}
        ]"#,
        )
        .unwrap();
        let s = supply(&[
            ("A", bucket("Active", &[("t", 5.0, 0.0)])),
            ("B", bucket("Active", &[("t", 8.0, 0.0)])),
        ]);
        let p = plan(&cs, &s, &goal("value"), &opts());
        assert_eq!(submitted(&p, &cs), vec!["both", "either"]);
        assert_eq!(p.items[1].decision, Decision::Submit { target: 1 });
        let body = submit_body(&cs[1], 1);
        assert_eq!(body["clrTargets"], json!([{ "ctBucketId": "B", "ctAmounts": { "t": 3 } }]));
        assert_eq!(body["clrMode"], json!({ "tag": "Strict" }));
        assert_eq!(submit_body(&cs[0], 0)["clrStrategy"], json!({ "tag": "AllOf" }));
    }

    #[test]
    fn unvalued_is_not_zero_and_first_counts_it_before_the_valued() {
        let raw = r#"[
            {"id":"u","clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":6}}]},
            {"id":"v","value":3,"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":6}}]}
        ]"#;
        let cs = parse_candidates(raw).unwrap();
        let s = supply(&[("B", bucket("Active", &[("t", 10.0, 0.0)]))]);
        let p = plan(&cs, &s, &goal("value"), &opts());
        assert_eq!(p.items[0].decision, Decision::Unvalued { missing: vec![] });
        assert_eq!(p.items[1].decision, Decision::Submit { target: 0 });

        let p = plan(&cs, &s, &goal("value"), &Options { unvalued_first: true, ..opts() });
        assert_eq!(p.items[0].decision, Decision::AssumedUnvalued { target: 0 });
        assert!(matches!(p.items[1].decision, Decision::LeftOut { .. }));
        assert_eq!(p.total, vec![0.0]);
    }

    #[test]
    fn a_goal_weighs_kinds_and_a_missing_kind_is_unvalued() {
        let cs = parse_candidates(
            r#"[
            {"id":"rev","value":{"revenue":100},"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}]},
            {"id":"both","value":{"revenue":10,"customers":2},"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}]}
        ]"#,
        )
        .unwrap();
        let s = supply(&[("B", bucket("Active", &[("t", 1.0, 0.0)]))]);
        let g = parse_goal(Some(r#"{"revenue":1,"customers":50}"#), &cs).unwrap();
        let p = plan(&cs, &s, &g, &opts());
        assert_eq!(p.items[0].decision, Decision::Unvalued { missing: vec!["customers".into()] });
        assert_eq!(p.items[1].score, Some(vec![110.0]));
        assert_eq!(submitted(&p, &cs), vec!["both"]);

        let p = plan(&cs, &s, &parse_goal(Some("revenue"), &cs).unwrap(), &opts());
        assert_eq!(submitted(&p, &cs), vec!["rev"]);
    }

    #[test]
    fn the_goal_is_inferred_only_from_a_single_kind() {
        let one = parse_candidates(r#"[{"value":{"points":1},"clrTargets":[{"ctBucketId":"B","ctAmounts":{}}]}]"#).unwrap();
        assert_eq!(parse_goal(None, &one).unwrap(), goal("points"));
        let two = parse_candidates(
            r#"[{"value":{"points":1},"clrTargets":[{"ctBucketId":"B","ctAmounts":{}}]},
                {"value":{"revenue":1},"clrTargets":[{"ctBucketId":"B","ctAmounts":{}}]}]"#,
        )
        .unwrap();
        assert!(parse_goal(None, &two).is_err());
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_candidates("{}").is_err());
        assert!(parse_candidates("[]").is_err());
        assert!(parse_candidates(r#"[{"value":{},"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}]}]"#).is_err());
        assert!(parse_candidates(r#"[{"value":"high","clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}]}]"#).is_err());
        assert!(parse_candidates(r#"[{"value":1,"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":-1}}]}]"#).is_err());
        assert!(parse_candidates(r#"[{"value":1,"clrTargets":[{"ctBucketId":"../x","ctAmounts":{"t":1}}]}]"#).is_err());
        assert!(parse_candidates(
            r#"[{"id":"a","value":1,"clrTargets":[{"ctBucketId":"B","ctAmounts":{}}]},
                {"id":"a","value":1,"clrTargets":[{"ctBucketId":"B","ctAmounts":{}}]}]"#
        )
        .is_err());
    }

    #[test]
    fn a_wrapped_claim_is_submitted_as_given() {
        let cs = parse_candidates(
            r#"[{"id":"w","value":2,"claim":{"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}],
                 "clrMode":{"tag":"Partial"},"clrMetadata":{"job":"w"}}}]"#,
        )
        .unwrap();
        let body = submit_body(&cs[0], 0);
        assert_eq!(body["clrMode"], json!({ "tag": "Partial" }));
        assert_eq!(body["clrMetadata"], json!({ "job": "w" }));
        assert!(body.get("id").is_none() && body.get("value").is_none());
    }

    #[test]
    fn reporting_and_unlined_overage_dimensions_never_refuse() {
        let cs = parse_candidates(
            r#"[{"id":"a","value":1,"clrTargets":[{"ctBucketId":"B","ctAmounts":{"r":1000,"o":1000,"l":12}}]}]"#,
        )
        .unwrap();
        let b = json!({ "bucketStatus": "Active", "bucketResources": {
            "r": { "raCurrent": 0, "raReserved": 0, "raMode": "Reporting" },
            "o": { "raCurrent": 0, "raReserved": 0, "raMode": "MeteredOverage" },
            "l": { "raCurrent": 2, "raReserved": 0, "raMode": "MeteredOverage", "raOverageLimit": 10 }
        }});
        let p = plan(&cs, &supply(&[("B", b)]), &goal("value"), &opts());
        assert_eq!(p.items[0].decision, Decision::Submit { target: 0 });
    }

    /// Exhaustive check against brute force on small random instances,
    /// AllOf and FirstOf mixed, several buckets and dimensions, under a
    /// scalar goal and under an order of up to three kinds (with kinds
    /// left out of some values, counted 0, and small ranges so that the
    /// first kind ties often and the later ones decide).
    #[test]
    fn matches_brute_force_on_small_instances() {
        let mut seed: u64 = 0x9e3779b97f4a7c15;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..600 {
            let n = 1 + rnd(9) as usize;
            let vector = round % 2 == 1;
            let kinds: &[&str] = if vector { &["a", "b", "c"][..1 + rnd(3) as usize] } else { &["value"] };
            let mut cands = vec![];
            for i in 0..n {
                let first_of = rnd(3) == 0;
                let k = if first_of { 2 } else { 1 + rnd(2) as usize };
                let targets: Vec<Value> = (0..k)
                    .map(|j| {
                        let b = if first_of { ["A", "B", "C"][j] } else { ["A", "B", "C"][rnd(3) as usize] };
                        json!({ "ctBucketId": b, "ctAmounts": { ["x", "y"][rnd(2) as usize]: rnd(7) } })
                    })
                    .collect();
                let strategy = if first_of { json!({"tag":"FirstOf","contents":"PickInOrder"}) } else { json!({"tag":"AllOf"}) };
                let value = if vector {
                    let mut m = Map::new();
                    for k in kinds {
                        // One kind in four is left out: it counts 0.
                        if rnd(4) != 0 {
                            m.insert(k.to_string(), json!(rnd(4)));
                        }
                    }
                    if m.is_empty() {
                        m.insert(kinds[0].to_string(), json!(rnd(4)));
                    }
                    Value::Object(m)
                } else {
                    json!(rnd(20))
                };
                cands.push(json!({ "id": format!("c{i}"), "value": value, "clrStrategy": strategy, "clrTargets": targets }));
            }
            let cs = parse_candidates(&Value::Array(cands).to_string()).unwrap();
            let caps: Vec<(&str, Value)> = ["A", "B", "C"]
                .iter()
                .map(|b| (*b, bucket("Active", &[("x", rnd(12) as f64, 0.0), ("y", rnd(12) as f64, 0.0)])))
                .collect();
            let s = supply(&caps);
            let g = if vector { order(kinds) } else { goal("value") };
            let p = plan(&cs, &s, &g, &opts());
            assert!(p.optimal);

            // Brute force: every assignment of (none | target j) per claim,
            // the best by lexicographic comparison of the score vectors.
            let choices: Vec<usize> = cs.iter().map(|c| if c.first_of { c.targets.len() + 1 } else { 2 }).collect();
            let total: usize = choices.iter().product();
            let mut best = vec![0.0f64; g.len()];
            for mut code in 0..total {
                let mut used: BTreeMap<(String, String), f64> = BTreeMap::new();
                let mut v = vec![0.0f64; g.len()];
                for (c, &m) in cs.iter().zip(&choices) {
                    let pick = code % m;
                    code /= m;
                    if pick == 0 {
                        continue;
                    }
                    let ts = if c.first_of { &c.targets[pick - 1..pick] } else { &c.targets[..] };
                    for t in ts {
                        for (d, a) in &t.amounts {
                            *used.entry((t.bucket.clone(), d.clone())).or_insert(0.0) += a;
                        }
                    }
                    add(&mut v, &g.score(c.value.as_ref().unwrap()).unwrap(), 1.0);
                }
                let ok = used.iter().all(|(k, u)| match s.avail.get(k) {
                    Some(Avail::Finite(a)) => *u <= a + EPS,
                    _ => *u <= EPS,
                });
                if ok && lex_cmp(&v, &best) == std::cmp::Ordering::Greater {
                    best = v;
                }
            }
            assert_eq!(p.total, best, "goal: {g:?}, candidates: {cs:?}");

            // And the plan itself fits.
            let mut used: BTreeMap<(String, String), f64> = BTreeMap::new();
            for (c, it) in cs.iter().zip(&p.items) {
                if let Decision::Submit { target } = it.decision {
                    let ts = if c.first_of { &c.targets[target..=target] } else { &c.targets[..] };
                    for t in ts {
                        for (d, a) in &t.amounts {
                            *used.entry((t.bucket.clone(), d.clone())).or_insert(0.0) += a;
                        }
                    }
                }
            }
            for (k, u) in used {
                if let Some(Avail::Finite(a)) = s.avail.get(&k) {
                    assert!(u <= a + EPS);
                }
            }
        }
    }

    #[test]
    fn an_order_maximises_the_first_kind_and_breaks_ties_on_the_next() {
        // Capacity 10. On revenue alone, {a, b} = 10 and {a, c} = 10 tie;
        // customers decides for {a, c}. A weighted sum would take d (12).
        let cs = parse_candidates(
            r#"[
            {"id":"a","value":{"revenue":5,"customers":1},"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":5}}]},
            {"id":"b","value":{"revenue":5,"customers":1},"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":5}}]},
            {"id":"c","value":{"revenue":5,"customers":3},"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":5}}]},
            {"id":"d","value":{"revenue":9,"customers":12},"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":10}}]},
            {"id":"e","value":{"customers":100},"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":10}}]}
        ]"#,
        )
        .unwrap();
        let s = supply(&[("B", bucket("Active", &[("t", 10.0, 0.0)]))]);
        let g = parse_goal(Some("order:revenue,customers"), &cs).unwrap();
        assert_eq!(g, order(&["revenue", "customers"]));
        let p = plan(&cs, &s, &g, &opts());
        assert!(p.optimal);
        assert_eq!(submitted(&p, &cs), vec!["a", "c"]);
        assert_eq!(p.total, vec![10.0, 4.0]);
        // e has no revenue: it counts 0 there, and is still valued.
        assert_eq!(p.items[4].score, Some(vec![0.0, 100.0]));
        assert!(matches!(p.items[4].decision, Decision::LeftOut { .. }));

        let text = render_text(&p, &cs, &g, 0);
        assert!(text.contains("goal: order revenue, customers"));
        assert!(text.contains("goal total revenue=10, customers=4"));
        assert!(text.contains("submit    a  goal (5, 1)  [customers=1, revenue=5]"));
        let j = plan_json(&p, &cs, &g, 0);
        assert_eq!(j["goal"], json!({ "order": ["revenue", "customers"] }));
        assert_eq!(j["total"], json!({ "revenue": 10.0, "customers": 4.0 }));
        assert_eq!(j["items"][4]["goalValue"], json!({ "revenue": 0.0, "customers": 100.0 }));

        // The same candidates under the weighted sum take d.
        let w = parse_goal(Some(r#"{"revenue":1,"customers":1}"#), &cs).unwrap();
        let p = plan(&cs, &s, &w, &opts());
        assert_eq!(submitted(&p, &cs), vec!["d"]);
        assert_eq!(plan_json(&p, &cs, &w, 0)["total"], json!(21.0));
    }

    #[test]
    fn an_order_counts_a_later_kind_only_on_a_tie_of_the_first() {
        // b is worth far more customers but one less revenue: it loses.
        let cs = parse_candidates(
            r#"[
            {"id":"a","value":{"revenue":2,"customers":0},"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}]},
            {"id":"b","value":{"revenue":1,"customers":1000},"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}]},
            {"id":"z","value":{"revenue":0,"customers":0},"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}]}
        ]"#,
        )
        .unwrap();
        let s = supply(&[("B", bucket("Active", &[("t", 1.0, 0.0)]))]);
        let p = plan(&cs, &s, &order(&["revenue", "customers"]), &opts());
        assert_eq!(submitted(&p, &cs), vec!["a"]);
        assert_eq!(p.items[2].decision, Decision::NotWorth);
        let p = plan(&cs, &s, &order(&["customers", "revenue"]), &opts());
        assert_eq!(submitted(&p, &cs), vec!["b"]);
    }

    #[test]
    fn a_bad_order_is_refused_not_folded() {
        let cs = parse_candidates(
            r#"[{"id":"a","value":{"revenue":1,"customers":2},"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}]}]"#,
        )
        .unwrap();
        let err = |g: &str| match parse_goal(Some(g), &cs) {
            Err(CliError::Usage(m)) => m,
            other => panic!("{g}: expected a usage error, got {other:?}"),
        };
        assert!(err("order:").contains("names no kind"));
        assert!(err("order:revenue,").contains("empty kind"));
        assert!(err("order:revenue,points").contains("'points', a kind no candidate's value carries"));
        assert!(err("order:revenue,revenue").contains("twice"));
        assert!(err("order:revenue,customers:2").contains("never weights"));
        assert!(err(r#"{"order": ["revenue"]}"#).contains("never both"));
        assert!(err(r#"{"revenue": 1, "order": 2}"#).contains("never both"));
        assert!(err("revenue,customers").contains("order:revenue,customers"));
        let many = format!("order:{}", (0..17).map(|i| format!("k{i}")).collect::<Vec<_>>().join(","));
        assert!(err(&many).contains("17 kinds"));
        assert!(parse_goal(None, &cs).unwrap_err().to_string().contains("order:customers,revenue"));
        assert_eq!(parse_goal(Some(" order: customers , revenue "), &cs).unwrap(), order(&["customers", "revenue"]));
    }

    #[test]
    fn a_thousand_claims_stay_within_the_node_limit_and_say_so() {
        let mut cands = vec![];
        for i in 0..1000u64 {
            let b = ["A", "B", "C", "D"][(i % 4) as usize];
            cands.push(json!({ "id": format!("c{i}"), "value": (i * 37) % 101 + 1,
                "clrTargets": [{ "ctBucketId": b, "ctAmounts": { "t": (i * 13) % 17 + 1, "u": (i * 7) % 11 + 1 } }] }));
        }
        let cs = parse_candidates(&Value::Array(cands).to_string()).unwrap();
        let caps: Vec<(&str, Value)> = ["A", "B", "C", "D"]
            .iter()
            .map(|b| (*b, bucket("Active", &[("t", 600.0, 0.0), ("u", 400.0, 0.0)])))
            .collect();
        let s = supply(&caps);
        let p = plan(&cs, &s, &goal("value"), &Options { unvalued_first: false, node_limit: 20_000 });
        assert!(p.nodes <= 20_001);
        assert!(p.bound[0] + EPS >= p.total[0]);
        if !p.optimal {
            let text = render_text(&p, &cs, &goal("value"), 0);
            assert!(text.contains("the best found before --node-limit"));
        }
        for u in &p.usage {
            if let Avail::Finite(a) = u.available {
                assert!(u.used <= a + EPS);
            }
        }
    }

    #[test]
    fn the_text_says_nothing_was_debited_and_the_plan_goes_stale() {
        let cs = parse_candidates(r#"[{"id":"a","value":1,"clrTargets":[{"ctBucketId":"B","ctAmounts":{"t":1}}]}]"#).unwrap();
        let s = supply(&[("B", bucket("Active", &[("t", 1.0, 0.0)]))]);
        let t = render_text(&plan(&cs, &s, &goal("value"), &opts()), &cs, &goal("value"), 7);
        assert!(t.contains("submit    a  goal 1  [value=1]  from B"));
        assert!(t.contains("nothing was debited"));
        assert!(t.contains("stale"));
        assert!(t.contains("B t: available 1, plan takes 1, left 0"));
    }
}
