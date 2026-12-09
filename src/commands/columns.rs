//! `columns list|propose|evaluate|export`: column families
//! A family is one figure
//! (consumed over a window, a balance now, ...) in one unit (a dimension or
//! an attribution map's target), folded with one monoid into named columns
//! that may overlap: subtrees, chosen buckets, a predicate, every bucket.
//! It is saved as a Monitors `ColumnsWidget`.
//!
//! Everything is evaluated by control-plane: `evaluate` posts a definition file or names a saved
//! widget, `export` downloads the widget's CSV or its JSON twin. This CLI
//! never folds figures itself.
//!
//! `propose` is the exception that is not one: it reads the tree index
//! from buckette-core (`GET /buckets/tree-index`, the tenant's `bk_` key)
//! and turns its *structure* into candidate columns, the same rules as
//! control-plane's proposer, held to the same corpus (its `propose`
//! cases are `tests/data/column-families-propose.json`) in the tests below. No figure is read or computed, so the candidates are
//! ordered by depth and then by label (control-plane orders by the last
//! evaluation's values too; there is none here).

use crate::api::Client;
use crate::args;
use crate::commands::attribution::{looks_like_uuid, pick_map, pretty, tenant_id, wants_json};
use crate::config;
use crate::error::CliError;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

pub const ACTIONS: &str = "list, propose, evaluate, export";

/// Preselected proposals, `/` included (`maxPreselected`).
const MAX_PRESELECTED: usize = 12;
/// Rows offered per list, internal nodes and leaves each (`pickerCap`).
const PICKER_CAP: usize = 200;

pub fn run(args: &HashMap<String, String>) -> Result<(), CliError> {
    let out = text(args)?;
    if out.ends_with('\n') {
        print!("{out}");
    } else {
        println!("{out}");
    }
    Ok(())
}

/// The whole command as a string (the MCP tool's shape too).
pub fn text(args: &HashMap<String, String>) -> Result<String, CliError> {
    let action = args::value(args, "action")
        .ok_or_else(|| CliError::Usage(format!("columns needs an action (one of: {ACTIONS})")))?
        .to_string();
    match action.as_str() {
        "propose" => propose_action(args),
        "list" | "evaluate" | "export" => {
            let resolved = config::resolve_control_plane(args)?;
            let client = Client::new(resolved.base_url.clone(), resolved.api_key.clone());
            let tenant = tenant_id(&client, &resolved)?;
            match action.as_str() {
                "list" => list_action(&client, &tenant, args),
                "evaluate" => evaluate_action(&client, &tenant, args),
                _ => export_action(&client, &tenant, args),
            }
        }
        other => Err(CliError::Usage(format!("unknown columns action '{other}' (one of: {ACTIONS})"))),
    }
}

// * Saved families -----------------------------------------------------------

/// A saved `ColumnsWidget` of one of the tenant's monitors.
#[derive(Debug, Clone)]
pub struct SavedFamily {
    pub monitor_id: String,
    pub monitor_name: String,
    pub widget_id: String,
    pub title: String,
    pub definition: Value,
}

fn s(v: &Value, k: &str) -> String {
    match v.get(k) {
        Some(Value::String(x)) => x.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// The `ColumnsWidget`s of a monitor's dashboard answer.
pub fn families_of(monitor_id: &str, monitor_name: &str, dashboard: &Value) -> Vec<SavedFamily> {
    dashboard
        .get("mdrWidgets")
        .and_then(Value::as_array)
        .map(|ws| {
            ws.iter()
                .filter(|w| w.pointer("/rwKind/tag").and_then(Value::as_str) == Some("ColumnsWidget"))
                .map(|w| SavedFamily {
                    monitor_id: monitor_id.to_string(),
                    monitor_name: monitor_name.to_string(),
                    widget_id: s(w, "rwId"),
                    title: s(w, "rwTitle"),
                    definition: w.pointer("/rwKind/contents").cloned().unwrap_or(Value::Null),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Every saved family of the tenant, or of the monitors `--monitor` names
/// (an id or an exact name): one `GET` for the monitors, one per monitor.
fn saved_families(client: &Client, tenant: &str, monitor: Option<&str>) -> Result<Vec<SavedFamily>, CliError> {
    let monitors = client.get(&format!("/tenants/{tenant}/monitors"))?;
    let rows: Vec<&Value> = monitors.as_array().map(|a| a.iter().collect()).unwrap_or_default();
    let chosen: Vec<&Value> = match monitor {
        Some(m) => rows.iter().copied().filter(|r| s(r, "miId") == m || s(r, "miName") == m).collect(),
        None => rows.clone(),
    };
    if let (Some(m), true) = (monitor, chosen.is_empty()) {
        let names: Vec<String> = rows.iter().map(|r| format!("  {}  {}", s(r, "miId"), s(r, "miName"))).collect();
        return Err(CliError::Usage(format!(
            "no monitor of this tenant is '{m}' (by id or name). Its monitors:\n{}",
            if names.is_empty() { "  (none)".to_string() } else { names.join("\n") }
        )));
    }
    let mut out = Vec::new();
    for r in chosen {
        let mid = s(r, "miId");
        let dashboard = client.get(&format!("/tenants/{tenant}/monitors/{mid}"))?;
        out.extend(families_of(&mid, &s(r, "miName"), &dashboard));
    }
    Ok(out)
}

/// `--widget` (an id, the widget's title or the family's name) among the
/// saved families, optionally narrowed by `--monitor`.
pub fn pick_family<'a>(families: &'a [SavedFamily], wanted: &str) -> Result<&'a SavedFamily, CliError> {
    let by_id: Vec<&SavedFamily> = families.iter().filter(|f| f.widget_id == wanted).collect();
    let found: Vec<&SavedFamily> = if by_id.is_empty() {
        families
            .iter()
            .filter(|f| f.title == wanted || f.definition.get("name").and_then(Value::as_str) == Some(wanted))
            .collect()
    } else {
        by_id
    };
    let listing = || {
        if families.is_empty() {
            "  (none: add a Columns widget to a monitor in the Console)".to_string()
        } else {
            families.iter().map(family_line).collect::<Vec<_>>().join("\n")
        }
    };
    match found.as_slice() {
        [one] => Ok(one),
        [] => Err(CliError::Usage(format!("no column family is '{wanted}' (by widget id, title or family name). Saved families:\n{}", listing()))),
        _ => Err(CliError::Usage(format!(
            "several column families are '{wanted}'; pass --widget <id> (and --monitor):\n{}",
            found.iter().map(|f| family_line(f)).collect::<Vec<_>>().join("\n")
        ))),
    }
}

/// `(monitor id, widget id)` for `--widget`/`--monitor`; two ids are used
/// as given, without a lookup.
fn resolve_widget(client: &Client, tenant: &str, args: &HashMap<String, String>) -> Result<(String, String), CliError> {
    let wanted = args::value(args, "widget").ok_or_else(|| {
        CliError::Usage("this action needs --widget <id, title or family name> (see `columns list`)".into())
    })?;
    let monitor = args::value(args, "monitor");
    if let Some(m) = monitor {
        if looks_like_uuid(m) && looks_like_uuid(wanted) {
            return Ok((m.to_string(), wanted.to_string()));
        }
    }
    let families = saved_families(client, tenant, monitor)?;
    let f = pick_family(&families, wanted)?;
    Ok((f.monitor_id.clone(), f.widget_id.clone()))
}

fn family_line(f: &SavedFamily) -> String {
    let d = &f.definition;
    let columns = d.get("columns").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    let title = if f.title.is_empty() { "(untitled)".to_string() } else { format!("'{}'", f.title) };
    format!(
        "  {}  {title}  family '{}': {} of {} in {}, {}, {columns} column(s)  [monitor {} '{}']",
        f.widget_id,
        s(d, "name"),
        s(d, "monoid"),
        figure_text(d.get("figure").unwrap_or(&Value::Null)),
        unit_text(d.get("unit").unwrap_or(&Value::Null)),
        axis_text(d.get("axis").unwrap_or(&Value::Null), d.get("figure").unwrap_or(&Value::Null)),
        f.monitor_id,
        f.monitor_name,
    )
}

fn list_action(client: &Client, tenant: &str, args: &HashMap<String, String>) -> Result<String, CliError> {
    let families = saved_families(client, tenant, args::value(args, "monitor"))?;
    if wants_json(args)? {
        let rows: Vec<Value> = families
            .iter()
            .map(|f| {
                json!({"monitorId": f.monitor_id, "monitorName": f.monitor_name, "widgetId": f.widget_id,
                       "title": f.title, "definition": f.definition})
            })
            .collect();
        return Ok(pretty(&Value::Array(rows)));
    }
    if families.is_empty() {
        return Ok("(no column families: add a Columns widget to a monitor in the Console, or evaluate a \
                   definition file with `columns evaluate --definition <file>`)"
            .to_string());
    }
    let mut lines: Vec<String> = families.iter().map(family_line).collect();
    lines.push(format!(
        "{} family(ies). `columns evaluate --widget <id>` for the table, `columns export --widget <id> [--format json]` for the file.",
        families.len()
    ));
    Ok(lines.join("\n"))
}

// * Describing a definition --------------------------------------------------

fn figure_text(f: &Value) -> String {
    match f.get("source").and_then(Value::as_str) {
        Some("ledger") => {
            let cause = f.get("cause").and_then(Value::as_str).map(|c| format!(" ({c})")).unwrap_or_default();
            format!("{}{cause}", s(f, "measure"))
        }
        Some("balance") => format!("balance {}", s(f, "measure")),
        Some("buckets") => "buckets".to_string(),
        Some("pending") => "pending claims".to_string(),
        _ => f.to_string(),
    }
}

fn unit_text(u: &Value) -> String {
    if let Some(d) = u.get("dimension").and_then(Value::as_str) {
        return d.to_string();
    }
    if let Some(m) = u.get("map").and_then(Value::as_str) {
        return format!("map {m}");
    }
    "no unit".to_string()
}

fn is_now(figure: &Value) -> bool {
    matches!(figure.get("source").and_then(Value::as_str), Some("balance") | Some("pending") | Some("buckets"))
}

fn axis_text(axis: &Value, figure: &Value) -> String {
    if is_now(figure) {
        return "now".to_string();
    }
    let g = axis.get("granularity").and_then(Value::as_str).unwrap_or("total");
    let days = axis.get("windowDays").and_then(Value::as_i64).unwrap_or(30);
    if g == "total" { format!("total over {days} days") } else { format!("per {g} over {days} days") }
}

// * The tree's proposals ------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Proposal {
    pub label: String,
    /// `None` for `/`.
    pub bucket: Option<String>,
    pub depth: Option<i64>,
    pub children: usize,
    pub preselected: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Proposals {
    pub columns: Vec<Proposal>,
    pub leaves: Vec<Proposal>,
    pub truncated: bool,
}

impl Proposal {
    pub fn to_json(&self) -> Value {
        json!({"label": self.label, "bucket": self.bucket, "depth": self.depth,
               "children": self.children, "preselected": self.preselected})
    }

    /// The proposal as a definition's column: `/` is every bucket, a node
    /// its subtree.
    pub fn column(&self) -> Value {
        match &self.bucket {
            None => json!({"label": self.label, "members": {"all": true}}),
            Some(b) => json!({"label": self.label, "members": {"subtree": b}}),
        }
    }
}

impl Proposals {
    pub fn to_json(&self) -> Value {
        json!({
            "columns": self.columns.iter().map(Proposal::to_json).collect::<Vec<_>>(),
            "leaves": self.leaves.iter().map(Proposal::to_json).collect::<Vec<_>>(),
            "truncated": self.truncated,
        })
    }
}

struct Entry {
    id: String,
    parent: Option<String>,
    ancestors: Vec<String>,
    depth: i64,
    title: Option<String>,
}

fn entries_of(index: &Value) -> Vec<Entry> {
    index
        .get("tiBuckets")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|e| Entry {
                    id: s(e, "tieId"),
                    parent: e.get("tieParentId").and_then(Value::as_str).map(str::to_string),
                    ancestors: e
                        .get("tieAncestors")
                        .and_then(Value::as_array)
                        .map(|x| x.iter().filter_map(Value::as_str).map(str::to_string).collect())
                        .unwrap_or_default(),
                    depth: e.get("tieDepth").and_then(Value::as_i64).unwrap_or(0),
                    title: e.get("tieTitle").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// control-plane's proposer, rule for rule: one candidate per
/// internal node of the tree in scope plus `/`, ordered by depth, then by
/// `values` (largest first, none last), then by label; preselected are `/`
/// and the internal nodes of the top two levels in scope, at most 12.
pub fn propose(scope: Option<&str>, values: &HashMap<String, f64>, index: &Value) -> Proposals {
    let all = entries_of(index);
    let in_scope = |e: &Entry| match scope {
        None => true,
        Some(r) => e.id == r || e.ancestors.iter().any(|a| a == r),
    };
    let entries: Vec<&Entry> = all.iter().filter(|e| in_scope(e)).collect();
    let ids: HashSet<&str> = entries.iter().map(|e| e.id.as_str()).collect();
    let mut children: HashMap<&str, usize> = HashMap::new();
    for e in &entries {
        if let Some(p) = e.parent.as_deref() {
            if ids.contains(p) {
                *children.entry(p).or_insert(0) += 1;
            }
        }
    }
    let top = entries.iter().map(|e| e.depth).min().unwrap_or(0);

    // Path segments over the whole index, in its order: the title, else the
    // id's first eight characters; a repeated (parent, name) gets #2, #3.
    let mut seen: HashMap<(Option<&str>, String), usize> = HashMap::new();
    let mut segments: HashMap<&str, String> = HashMap::new();
    for e in &all {
        let base = e.title.clone().unwrap_or_else(|| short_id(&e.id));
        let n = seen.entry((e.parent.as_deref(), base.clone())).or_insert(0);
        *n += 1;
        let name = if *n == 1 { base } else { format!("{base}#{n}") };
        segments.insert(e.id.as_str(), name);
    }
    let segment = |id: &str| segments.get(id).cloned().unwrap_or_else(|| short_id(id));
    let label = |e: &Entry| {
        let mut parts: Vec<String> = e.ancestors.iter().map(|a| segment(a)).collect();
        parts.push(segment(&e.id));
        format!("/{}", parts.join("/"))
    };

    let mut ordered: Vec<(&Entry, String)> = entries.iter().map(|e| (*e, label(e))).collect();
    ordered.sort_by(|(a, la), (b, lb)| {
        let key = |e: &Entry| values.get(&e.id).copied();
        a.depth
            .cmp(&b.depth)
            .then_with(|| match (key(a), key(b)) {
                (Some(x), Some(y)) => y.partial_cmp(&x).unwrap_or(std::cmp::Ordering::Equal),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
            .then_with(|| la.cmp(lb))
    });
    let candidate = |e: &Entry, l: &str| Proposal {
        label: l.to_string(),
        bucket: Some(e.id.clone()),
        depth: Some(e.depth),
        children: children.get(e.id.as_str()).copied().unwrap_or(0),
        preselected: false,
    };
    let mut internal: Vec<Proposal> = Vec::new();
    let mut leaves: Vec<Proposal> = Vec::new();
    for (e, l) in &ordered {
        if children.contains_key(e.id.as_str()) {
            internal.push(candidate(e, l));
        } else {
            leaves.push(candidate(e, l));
        }
    }
    let mut budget = MAX_PRESELECTED - 1;
    for p in internal.iter_mut() {
        if budget > 0 && p.depth.is_some_and(|d| d - top <= 1) {
            p.preselected = true;
            budget -= 1;
        }
    }
    let truncated = internal.len() > PICKER_CAP || leaves.len() > PICKER_CAP;
    internal.truncate(PICKER_CAP);
    leaves.truncate(PICKER_CAP);
    let roots = entries.iter().filter(|e| e.parent.as_deref().is_none_or(|p| !ids.contains(p))).count();
    let mut columns = vec![Proposal { label: "/".into(), bucket: None, depth: None, children: roots, preselected: true }];
    columns.extend(internal);
    Proposals { columns, leaves, truncated }
}

/// The columns `--pick` names (labels or bucket ids, comma-separated;
/// `all` for every internal node and `/`), else the preselected ones.
pub fn picked(p: &Proposals, pick: Option<&str>) -> Result<Vec<Proposal>, CliError> {
    let Some(pick) = pick else {
        return Ok(p.columns.iter().filter(|c| c.preselected).cloned().collect());
    };
    if pick.trim() == "all" {
        return Ok(p.columns.clone());
    }
    let every: Vec<&Proposal> = p.columns.iter().chain(p.leaves.iter()).collect();
    let mut out = Vec::new();
    for w in pick.split(',').map(str::trim).filter(|w| !w.is_empty()) {
        match every.iter().find(|c| c.label == w || c.bucket.as_deref() == Some(w)) {
            Some(c) => out.push((*c).clone()),
            None => return Err(CliError::Usage(format!("--pick: '{w}' is not a proposed column (see `columns propose`)"))),
        }
    }
    Ok(out)
}

fn starter_definition(
    args: &HashMap<String, String>,
    scope: Option<&str>,
    columns: &[Proposal],
) -> Result<Value, CliError> {
    let unit = match (args::value(args, "dimension"), args::value(args, "map")) {
        (Some(d), None) => json!({"dimension": d}),
        (None, Some(m)) => {
            let id = if looks_like_uuid(m) {
                m.to_string()
            } else {
                let resolved = config::resolve_control_plane(args)?;
                let client = Client::new(resolved.base_url.clone(), resolved.api_key.clone());
                let tenant = tenant_id(&client, &resolved)?;
                pick_map(&client.get(&format!("/tenants/{tenant}/attribution-maps"))?, m)?
            };
            json!({"map": id})
        }
        _ => {
            return Err(CliError::Usage(
                "--write needs the family's unit: --dimension <name> or --map <attribution map id or name>".into(),
            ))
        }
    };
    let days: i64 = match args::value(args, "window-days") {
        Some(d) => d.parse().map_err(|_| CliError::Usage(format!("--window-days must be a whole number (got '{d}')")))?,
        None => 30,
    };
    let granularity = args::value(args, "granularity").unwrap_or("total");
    if !["total", "day", "week", "month"].contains(&granularity) {
        return Err(CliError::Usage(format!("--granularity must be total, day, week or month (got '{granularity}')")));
    }
    Ok(json!({
        "name": args::value(args, "name").unwrap_or("Proposed from the tree"),
        "figure": {"source": "ledger", "measure": args::value(args, "measure").unwrap_or("consumed")},
        "unit": unit,
        "monoid": "sum",
        "scope": {"root": scope},
        "axis": {"granularity": granularity, "windowDays": days},
        "columns": columns.iter().map(Proposal::column).collect::<Vec<_>>(),
    }))
}

fn propose_action(args: &HashMap<String, String>) -> Result<String, CliError> {
    let resolved = config::resolve(args)?;
    let client = Client::new(resolved.base_url, resolved.api_key);
    let scope = args::value(args, "scope-root");
    let path = match scope {
        Some(r) => format!("/buckets/tree-index?scope_root={r}"),
        None => "/buckets/tree-index".to_string(),
    };
    let index = client.get(&path)?;
    let p = propose(scope, &HashMap::new(), &index);
    let mut wrote = None;
    if let Some(file) = args::value(args, "write") {
        let chosen = picked(&p, args::value(args, "pick"))?;
        let def = starter_definition(args, scope, &chosen)?;
        std::fs::write(file, pretty(&def) + "\n").map_err(|e| CliError::Usage(format!("cannot write {file}: {e}")))?;
        wrote = Some((file.to_string(), chosen.len()));
    }
    if wants_json(args)? {
        let mut v = p.to_json();
        v["sourceTruncated"] = json!(index.get("tiTruncated").and_then(Value::as_bool).unwrap_or(false));
        return Ok(pretty(&v));
    }
    let show_leaves = args::value(args, "leaves").is_some_and(|v| v != "false");
    Ok(format_proposals(&p, &index, scope, show_leaves, wrote))
}

fn proposal_line(p: &Proposal, width: usize) -> String {
    let mark = if p.preselected { "*" } else { " " };
    let what = match (&p.bucket, p.depth) {
        (None, _) => format!("every bucket in scope ({} top-level)", p.children),
        (Some(b), Some(d)) if p.children > 0 => format!("subtree of {b}, depth {d}, {} child(ren)", p.children),
        (Some(b), Some(d)) => format!("bucket {b}, depth {d} (a leaf)"),
        (Some(b), None) => format!("subtree of {b}"),
    };
    format!("{mark} {:<width$}  {what}", p.label)
}

pub fn format_proposals(
    p: &Proposals,
    index: &Value,
    scope: Option<&str>,
    show_leaves: bool,
    wrote: Option<(String, usize)>,
) -> String {
    let buckets = index.get("tiBuckets").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    let under = scope.map(|r| format!(" under {r}")).unwrap_or_default();
    let mut lines = vec![format!(
        "Proposed columns from the tree ({buckets} bucket(s){under}); * = preselected. Each is a subtree sum (`sum at`), ordered by depth then label:"
    )];
    let shown: Vec<&Proposal> = p.columns.iter().chain(if show_leaves { p.leaves.iter() } else { [].iter() }).collect();
    let width = shown.iter().map(|c| c.label.chars().count()).max().unwrap_or(1).min(48);
    for c in &p.columns {
        lines.push(proposal_line(c, width));
    }
    if show_leaves {
        if !p.leaves.is_empty() {
            lines.push("Leaves (a leaf column is a single bucket):".to_string());
        }
        for c in &p.leaves {
            lines.push(proposal_line(c, width));
        }
    } else if !p.leaves.is_empty() {
        lines.push(format!("  ... and {} leaf bucket(s); --leaves yes lists them.", p.leaves.len()));
    }
    if p.truncated {
        lines.push(format!("truncated: at most {PICKER_CAP} internal nodes and {PICKER_CAP} leaves are listed; narrow with --scope-root."));
    }
    if index.get("tiTruncated").and_then(Value::as_bool) == Some(true) {
        let limit = index.get("tiLimit").and_then(Value::as_i64).unwrap_or(5000);
        lines.push(format!("source truncated: the tree index holds the first {limit} buckets only; narrow with --scope-root."));
    }
    match wrote {
        Some((file, n)) => lines.push(format!(
            "Wrote a definition with {n} column(s) to {file}. Edit it (figure, monoid, columns), then `columns evaluate --definition {file}`."
        )),
        None => lines.push(
            "`columns propose --write family.json --dimension <d> [--pick '/,/a,...']` writes these as a definition; `columns evaluate --definition family.json` evaluates it."
                .to_string(),
        ),
    }
    lines.join("\n")
}

// * Evaluate -------------------------------------------------------------------

/// `--definition`: a file path, `-` for stdin, or the JSON itself. A
/// saved widget's kind (`{"tag":"ColumnsWidget","contents":...}`) and an
/// export's JSON (`{"definition":...}`) are unwrapped, so an export can be
/// edited and evaluated again.
pub fn load_definition(spec: &str) -> Result<Value, CliError> {
    let raw = if spec.trim_start().starts_with('{') {
        spec.to_string()
    } else if spec == "-" {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
            .map_err(|e| CliError::Usage(format!("cannot read the definition from stdin: {e}")))?;
        buf
    } else {
        std::fs::read_to_string(spec).map_err(|e| CliError::Usage(format!("cannot read --definition {spec}: {e}")))?
    };
    let v: Value = serde_json::from_str(&raw).map_err(|e| CliError::Usage(format!("--definition is not JSON: {e}")))?;
    if v.get("tag").and_then(Value::as_str) == Some("ColumnsWidget") {
        return Ok(v.get("contents").cloned().unwrap_or(Value::Null));
    }
    if v.get("figure").is_none() {
        if let Some(d) = v.get("definition") {
            return Ok(d.clone());
        }
    }
    if !v.is_object() {
        return Err(CliError::Usage("--definition must be a JSON object (a column family)".into()));
    }
    Ok(v)
}

fn evaluate_action(client: &Client, tenant: &str, args: &HashMap<String, String>) -> Result<String, CliError> {
    let body = match (args::value(args, "definition"), args::value(args, "widget")) {
        (Some(d), None) => json!({"ecfDefinition": load_definition(d)?}),
        (None, Some(_)) => {
            let (mid, wid) = resolve_widget(client, tenant, args)?;
            json!({"ecfMonitorId": mid, "ecfWidgetId": wid})
        }
        _ => {
            return Err(CliError::Usage(
                "evaluate needs --definition <file, - or JSON> or --widget <id, title or family name>, not both".into(),
            ))
        }
    };
    let answer = client.post(&format!("/tenants/{tenant}/column-families/evaluate"), &body)?;
    Ok(if wants_json(args)? { pretty(&answer) } else { format_evaluation(&answer) })
}

fn day(ts: &str) -> &str {
    ts.get(..10).unwrap_or(ts)
}

fn cell_text(c: &Value, monoid: &str) -> String {
    let mut out = match c.get("value").and_then(Value::as_str) {
        Some(v) => v.to_string(),
        None => "-".to_string(),
    };
    match monoid {
        "mean" => {
            if let Some(sum) = c.get("sum").and_then(Value::as_str) {
                out.push_str(&format!("  (sum {sum} / {} member(s))", s(c, "count")));
            }
        }
        "min" | "max" => {
            if let Some(arg) = c.get("arg").and_then(Value::as_str) {
                out.push_str(&format!("  (at {arg})"));
            }
        }
        _ => {}
    }
    let unpriced: Vec<String> = c
        .get("unpriced")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|q| format!("{} {}", s(q, "quantity"), s(q, "dimension"))).collect())
        .unwrap_or_default();
    if !unpriced.is_empty() {
        out.push_str(&format!("  + unpriced: {}", unpriced.join(", ")));
    }
    out
}

/// The evaluation as text: one line per column, indented by depth for
/// subtree columns; one block per point for a series.
pub fn format_evaluation(a: &Value) -> String {
    let def = a.get("definition").cloned().unwrap_or(Value::Null);
    let figure = def.get("figure").cloned().unwrap_or(Value::Null);
    let monoid = s(a, "monoid");
    let when = match a.get("window") {
        Some(w) if w.is_object() => format!(
            "{} to {} (until excluded), {}",
            day(&s(w, "since")),
            day(&s(w, "until")),
            s(a, "granularity")
        ),
        _ => format!("now (read at {})", s(a, "readAt")),
    };
    let mut lines = vec![format!("{}: {monoid} of {} in {}, {when}", s(a, "family"), figure_text(&figure), s(a, "unit"))];
    let columns = a.get("columns").and_then(Value::as_array).cloned().unwrap_or_default();
    let top = columns.iter().filter_map(|c| c.get("depth").and_then(Value::as_i64)).min().unwrap_or(0);
    let names: Vec<String> = columns
        .iter()
        .map(|c| {
            let indent = c.get("depth").and_then(Value::as_i64).map(|d| (d - top + 1) as usize).unwrap_or(0);
            let gone = if c.get("gone").and_then(Value::as_bool) == Some(true) { " (bucket gone)" } else { "" };
            format!("{}{}{gone}", "  ".repeat(indent), s(c, "label"))
        })
        .collect();
    let width = names.iter().map(|n| n.chars().count()).max().unwrap_or(1).min(56);
    let rows = a.get("rows").and_then(Value::as_array).cloned().unwrap_or_default();
    if rows.is_empty() {
        lines.push("(no rows)".to_string());
    }
    let series = rows.len() > 1 || rows.first().is_some_and(|r| r.get("start").is_some_and(Value::is_string));
    for r in &rows {
        let indent = if series {
            let start = r.get("start").and_then(Value::as_str).map(day).unwrap_or("?");
            let end = r.get("end").and_then(Value::as_str).map(day).unwrap_or("?");
            lines.push(format!("{start} to {end}:"));
            "  "
        } else {
            ""
        };
        let cells = r.get("cells").and_then(Value::as_array).cloned().unwrap_or_default();
        for (i, n) in names.iter().enumerate() {
            let cell = cells.get(i).map(|c| cell_text(c, &monoid)).unwrap_or_else(|| "-".to_string());
            lines.push(format!("{indent}{n:<width$}  {cell}"));
        }
    }
    lines.push("- = no member had a figure (not zero); 0 = the members added up to zero.".to_string());
    if a.get("truncated").and_then(Value::as_bool) == Some(true) {
        lines.push("truncated: the tree index stopped at its cap, so members beyond it are missing; narrow the scope root.".to_string());
    }
    if a.get("eachTruncated").and_then(Value::as_bool) == Some(true) {
        lines.push("each truncated: a generator had more than 20 values; the rest are in (other).".to_string());
    }
    if a.get("sourceTruncated").and_then(Value::as_bool) == Some(true) {
        lines.push("source truncated: buckette-core cut a read short, so these figures are lower bounds.".to_string());
    }
    if let Some(m) = a.get("mapVersion").filter(|m| m.is_object()) {
        lines.push(format!("map: {} ({}), as updated {}", s(m, "name"), s(m, "id"), s(m, "updatedAt")));
    }
    if a.get("shortcut").and_then(Value::as_bool) == Some(true) {
        lines.push("read through core's subtree sums (the lrSubtree shortcut).".to_string());
    }
    lines.push(format!("definition sha256: {} (the CSV export's first column)", s(a, "definitionSha256")));
    lines.join("\n")
}

// * Export -----------------------------------------------------------------------

fn slug(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let t = out.trim_matches('-').to_string();
    if t.is_empty() { "column-family".to_string() } else { t }
}

/// The filename of a `Content-Disposition: attachment; filename="..."`.
pub fn disposition_filename(d: &str) -> Option<String> {
    let rest = d.split("filename=").nth(1)?;
    let name = rest.trim().trim_matches('"').split('"').next()?.to_string();
    // Never let a server-chosen name leave the directory it is written to.
    let name = name.rsplit(['/', '\\']).next()?.to_string();
    if name.is_empty() || name == ".." || name == "." { None } else { Some(name) }
}

fn export_action(client: &Client, tenant: &str, args: &HashMap<String, String>) -> Result<String, CliError> {
    let format = if args.contains_key("json") && args::value(args, "json") != Some("false") {
        "json"
    } else {
        args::value(args, "format").unwrap_or("csv")
    };
    if !["csv", "json"].contains(&format) {
        return Err(CliError::Usage(format!("--format must be csv or json for export (got '{format}')")));
    }
    let (mid, wid) = resolve_widget(client, tenant, args)?;
    let base = format!("/tenants/{tenant}/monitors/{mid}/widgets/{wid}");
    let (body, filename) = if format == "csv" {
        let (body, disposition) = client.get_text(&format!("{base}/export.csv"))?;
        let name = disposition.as_deref().and_then(disposition_filename).unwrap_or_else(|| format!("{wid}.csv"));
        (body, name)
    } else {
        let v = client.get(&format!("{base}/export.json"))?;
        let since = v.pointer("/window/since").and_then(Value::as_str).map(|d| format!("-{}", day(d))).unwrap_or_default();
        let until = v.pointer("/window/until").and_then(Value::as_str).map(|d| format!("-{}", day(d))).unwrap_or_default();
        (pretty(&v) + "\n", format!("{}{since}{until}.json", slug(&s(&v, "family"))))
    };
    let Some(out) = args::value(args, "out") else {
        return Ok(body);
    };
    let mut path = std::path::PathBuf::from(out);
    if path.is_dir() {
        path.push(&filename);
    }
    std::fs::write(&path, &body).map_err(|e| CliError::Usage(format!("cannot write {}: {e}", path.display())))?;
    let rows = if format == "csv" { body.lines().count().saturating_sub(1).to_string() } else { "-".into() };
    Ok(if format == "csv" {
        format!("wrote {} ({rows} data row(s), {} bytes)", path.display(), body.len())
    } else {
        format!("wrote {} ({} bytes)", path.display(), body.len())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// The `propose` cases of control-plane's column-family corpus, the
    /// cases its proposer and the Console's twin are held to (a copy, which
    /// the developing repository checks against the full corpus).
    const CORPUS: &str = include_str!("../../tests/data/column-families-propose.json");

    /// The proposer against every `propose` case of the corpus.
    #[test]
    fn proposals_match_the_corpus() {
        let corpus: Value = serde_json::from_str(CORPUS).unwrap();
        let mut n = 0;
        for case in corpus["cases"].as_array().unwrap() {
            if case["kind"] != "propose" {
                continue;
            }
            n += 1;
            let input = &case["input"];
            let scope = input.get("scopeRoot").and_then(Value::as_str);
            let values: HashMap<String, f64> = input
                .get("values")
                .and_then(Value::as_object)
                .map(|o| o.iter().map(|(k, v)| (k.clone(), v.as_f64().unwrap())).collect())
                .unwrap_or_default();
            let got = propose(scope, &values, &input["index"]).to_json();
            assert_eq!(got, case["expect"]["proposals"], "{}", case["name"]);
        }
        assert!(n >= 3, "the corpus lost its propose cases");
    }

    fn index() -> Value {
        let e = |id: &str, parent: Option<&str>, anc: &[&str], depth: i64, title: Option<&str>| {
            json!({"tieId": id, "tieParentId": parent, "tieAncestors": anc, "tieDepth": depth, "tieTitle": title,
                   "tieLabels": [], "tieMetadata": {}, "tieResources": null})
        };
        json!({"tiBuckets": [
            e("a0000000-0000-4000-8000-000000000000", None, &[], 0, Some("a")),
            e("a1000000-0000-4000-8000-000000000000", Some("a0000000-0000-4000-8000-000000000000"), &["a0000000-0000-4000-8000-000000000000"], 1, Some("aa")),
            e("a2000000-0000-4000-8000-000000000000", Some("a1000000-0000-4000-8000-000000000000"), &["a0000000-0000-4000-8000-000000000000", "a1000000-0000-4000-8000-000000000000"], 2, Some("aaa")),
            e("b0000000-0000-4000-8000-000000000000", None, &[], 0, None)
        ], "tiTruncated": false, "tiLimit": 5000, "tiScopeRoot": null, "tiBalances": false})
    }

    #[test]
    fn picking_and_the_starter_definition() {
        let p = propose(None, &HashMap::new(), &index());
        let labels: Vec<&str> = p.columns.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, vec!["/", "/a", "/a/aa"]);
        assert_eq!(p.leaves.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(), vec!["/b0000000", "/a/aa/aaa"]);
        assert_eq!(picked(&p, None).unwrap().len(), 3);
        let chosen = picked(&p, Some("/, a1000000-0000-4000-8000-000000000000")).unwrap();
        assert_eq!(chosen.len(), 2);
        assert!(picked(&p, Some("/zz")).is_err());
        let def = starter_definition(&flags(&[("dimension", "output_tokens"), ("window-days", "7")]), None, &chosen).unwrap();
        assert_eq!(def["unit"], json!({"dimension": "output_tokens"}));
        assert_eq!(def["axis"], json!({"granularity": "total", "windowDays": 7}));
        assert_eq!(
            def["columns"],
            json!([{"label": "/", "members": {"all": true}},
                   {"label": "/a/aa", "members": {"subtree": "a1000000-0000-4000-8000-000000000000"}}])
        );
        assert!(starter_definition(&flags(&[]), None, &chosen).is_err());
        let t = format_proposals(&p, &index(), None, false, None);
        assert!(t.contains("* /a/aa"), "{t}");
        assert!(t.contains("2 leaf bucket(s)"), "{t}");
    }

    #[test]
    fn a_definition_is_read_from_json_a_widget_kind_or_an_export() {
        let d = json!({"name": "f", "figure": {"source": "ledger", "measure": "consumed"}, "monoid": "sum", "columns": []});
        assert_eq!(load_definition(&d.to_string()).unwrap(), d);
        assert_eq!(load_definition(&json!({"tag": "ColumnsWidget", "contents": d}).to_string()).unwrap(), d);
        assert_eq!(load_definition(&json!({"definition": d, "rows": []}).to_string()).unwrap(), d);
        assert!(load_definition("/no/such/file.json").is_err());
    }

    #[test]
    fn a_disposition_filename_stays_in_its_directory() {
        assert_eq!(disposition_filename("attachment; filename=\"spend-2026-10-01-2026-10-31.csv\"").unwrap(), "spend-2026-10-01-2026-10-31.csv");
        assert_eq!(disposition_filename("attachment; filename=\"../../etc/passwd\"").unwrap(), "passwd");
        assert!(disposition_filename("attachment").is_none());
    }

    fn evaluation() -> Value {
        json!({
            "family": "Spend by team", "unit": "EUR", "monoid": "sum", "granularity": "total",
            "window": {"since": "2026-09-24T00:00:00Z", "until": "2026-10-24T00:00:00Z"},
            "columns": [
                {"label": "/", "kind": "all", "source": 0, "value": null, "depth": null, "rootId": null, "size": 4, "gone": false, "members": {"all": true}},
                {"label": "/a", "kind": "subtree", "source": 1, "value": null, "depth": 0, "rootId": "a0", "size": 3, "gone": false, "members": {"subtree": "a0"}},
                {"label": "/a/aa", "kind": "subtree", "source": 2, "value": null, "depth": 1, "rootId": "a1", "size": 2, "gone": false, "members": {"subtree": "a1"}}
            ],
            "rows": [{"start": null, "end": null, "cells": [
                {"value": "41.27", "count": 4, "unpriced": [{"dimension": "output_tokens", "quantity": 25000, "buckets": 1}]},
                {"value": "10.76", "count": 3, "unpriced": []},
                {"value": null, "count": 0, "unpriced": []}
            ]}],
            "truncated": false, "eachTruncated": false,
            "definition": {"name": "Spend by team", "figure": {"source": "ledger", "measure": "consumed"}},
            "definitionSha256": "abc123", "mapVersion": {"id": "m1", "name": "List prices", "updatedAt": "2026-10-20T00:00:00Z"},
            "shortcut": false, "sourceTruncated": true, "readAt": "2026-10-24T10:00:00Z"
        })
    }

    #[test]
    fn evaluation_text_indents_subtrees_and_keeps_empty_apart_from_zero() {
        let t = format_evaluation(&evaluation());
        assert!(t.starts_with("Spend by team: sum of consumed in EUR, 2026-09-24 to 2026-10-24"), "{t}");
        assert!(t.contains("\n/          41.27  + unpriced: 25000 output_tokens"), "{t}");
        assert!(t.contains("\n  /a       10.76"), "{t}");
        assert!(t.contains("\n    /a/aa  -"), "{t}");
        assert!(t.contains("lower bounds"));
        assert!(t.contains("map: List prices (m1)"));
        assert!(t.contains("definition sha256: abc123"));
    }

    #[test]
    fn evaluation_text_groups_a_series_by_point() {
        let mut a = evaluation();
        a["granularity"] = json!("week");
        a["rows"] = json!([
            {"start": "2026-10-05T00:00:00Z", "end": "2026-10-12T00:00:00Z", "cells": [{"value": "1", "count": 1, "unpriced": []}]},
            {"start": "2026-10-12T00:00:00Z", "end": "2026-10-19T00:00:00Z", "cells": [{"value": "2", "count": 1, "unpriced": []}]}
        ]);
        let t = format_evaluation(&a);
        assert!(t.contains("2026-10-05 to 2026-10-12:\n  /          1"), "{t}");
        assert!(t.contains("2026-10-12 to 2026-10-19:\n  /          2"), "{t}");
    }

    const T1: &str = "11111111-1111-1111-1111-111111111111";
    const MON: &str = "55555555-5555-5555-5555-555555555555";
    const WID: &str = "66666666-6666-6666-6666-666666666666";

    fn tenants() -> Value {
        json!([{"ptiId": T1, "ptiTenantId": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "ptiTenantName": "prod"}])
    }

    fn dashboard() -> Value {
        json!({"mdrId": MON, "mdrName": "Costs", "mdrWidgets": [
            {"rwId": "77777777-7777-7777-7777-777777777777", "rwTitle": "Balances", "rwKind": {"tag": "BalancesWidget", "contents": []}, "rwPredicate": [], "rwResult": {}},
            {"rwId": WID, "rwTitle": "Spend by team", "rwKind": {"tag": "ColumnsWidget", "contents":
                {"name": "Spend by team", "figure": {"source": "ledger", "measure": "consumed"}, "unit": {"dimension": "output_tokens"},
                 "monoid": "sum", "scope": {"root": null}, "axis": {"granularity": "total", "windowDays": 30},
                 "columns": [{"label": "/", "members": {"all": true}}]}}, "rwPredicate": [], "rwResult": {}}
        ]})
    }

    /// A test double for control-plane (and buckette-core): answers each
    /// request from `routes` (method, path) with a content type, and records
    /// what it was sent.
    type Seen = std::sync::mpsc::Receiver<(String, String, String)>;
    /// Method, path, content type, body, extra headers.
    type Route = (&'static str, String, &'static str, String, Vec<(&'static str, String)>);
    fn fake_server(routes: Vec<Route>, requests: usize) -> (String, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(requests) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut len = 0usize;
                let mut auth = String::new();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if lower.starts_with("authorization:") {
                        auth = h.trim().to_string();
                    }
                }
                let mut body = vec![0u8; len];
                reader.read_exact(&mut body).unwrap();
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap().to_string();
                let path = parts.next().unwrap().to_string();
                let (ctype, answer, headers) = routes
                    .iter()
                    .find(|(m, p, _, _, _)| *m == method && *p == path)
                    .map(|(_, _, c, a, h)| (*c, a.clone(), h.clone()))
                    .unwrap_or(("application/json", "{}".to_string(), vec![]));
                tx.send((format!("{method} {path}"), String::from_utf8(body).unwrap(), auth)).unwrap();
                let extra: String = headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });
        (format!("http://{addr}"), rx)
    }

    fn context_file(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("buckette-cli-columns-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("context.json");
        std::fs::write(&path, "{}").unwrap();
        path
    }

    #[test]
    fn evaluate_a_saved_widget_by_title_with_the_cpk_key() {
        let routes = vec![
            ("GET", "/tenants".to_string(), "application/json", tenants().to_string(), vec![]),
            ("GET", format!("/tenants/{T1}/monitors"), "application/json",
             json!([{"miId": MON, "miName": "Costs", "miCreatedAt": "2026-10-01T00:00:00Z", "miDeletedAt": null}]).to_string(), vec![]),
            ("GET", format!("/tenants/{T1}/monitors/{MON}"), "application/json", dashboard().to_string(), vec![]),
            ("POST", format!("/tenants/{T1}/column-families/evaluate"), "application/json", evaluation().to_string(), vec![]),
        ];
        let (url, rx) = fake_server(routes, 4);
        let path = context_file("eval");
        let out = text(&flags(&[
            ("action", "evaluate"),
            ("path", path.to_str().unwrap()),
            ("control-plane-url", &url),
            ("control-plane-key", "cpk_test"),
            ("widget", "Spend by team"),
        ]))
        .unwrap();
        assert!(out.contains("Spend by team: sum of consumed in EUR"), "{out}");
        let seen: Vec<_> = rx.try_iter().collect();
        assert_eq!(seen.len(), 4);
        assert!(seen.iter().all(|(_, _, auth)| auth == "Authorization: Bearer cpk_test"));
        assert_eq!(serde_json::from_str::<Value>(&seen[3].1).unwrap(), json!({"ecfMonitorId": MON, "ecfWidgetId": WID}));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn evaluate_a_definition_file_sends_it_inline() {
        let routes = vec![
            ("GET", "/tenants".to_string(), "application/json", tenants().to_string(), vec![]),
            ("POST", format!("/tenants/{T1}/column-families/evaluate"), "application/json", evaluation().to_string(), vec![]),
        ];
        let (url, rx) = fake_server(routes, 2);
        let path = context_file("def");
        let def = json!({"name": "draft", "figure": {"source": "balance", "measure": "current"}, "unit": {"dimension": "tokens"},
                         "monoid": "min", "columns": [{"label": "/", "members": {"all": true}}]});
        let file = path.parent().unwrap().join("family.json");
        std::fs::write(&file, def.to_string()).unwrap();
        let out = text(&flags(&[
            ("action", "evaluate"),
            ("path", path.to_str().unwrap()),
            ("control-plane-url", &url),
            ("control-plane-key", "cpk_test"),
            ("definition", file.to_str().unwrap()),
            ("json", "yes"),
        ]))
        .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["definitionSha256"], "abc123");
        let seen: Vec<_> = rx.try_iter().collect();
        assert_eq!(serde_json::from_str::<Value>(&seen[1].1).unwrap(), json!({"ecfDefinition": def}));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn export_writes_the_csv_under_the_servers_filename() {
        let csv = "definition_sha256,period_start,period_end,unit,/\r\nabc123,2026-09-24,2026-10-24,EUR,41.27\r\n".to_string();
        let routes = vec![
            ("GET", "/tenants".to_string(), "application/json", tenants().to_string(), vec![]),
            ("GET", format!("/tenants/{T1}/monitors/{MON}/widgets/{WID}/export.csv"), "text/csv", csv.clone(),
             vec![("Content-Disposition", "attachment; filename=\"spend-by-team-2026-09-24-2026-10-24.csv\"".to_string())]),
        ];
        let (url, rx) = fake_server(routes, 2);
        let path = context_file("export");
        let dir = path.parent().unwrap().to_path_buf();
        let out = text(&flags(&[
            ("action", "export"),
            ("path", path.to_str().unwrap()),
            ("control-plane-url", &url),
            ("control-plane-key", "cpk_test"),
            ("monitor", MON),
            ("widget", WID),
            ("out", dir.to_str().unwrap()),
        ]))
        .unwrap();
        let written = dir.join("spend-by-team-2026-09-24-2026-10-24.csv");
        assert_eq!(std::fs::read_to_string(&written).unwrap(), csv);
        assert!(out.contains("1 data row(s)"), "{out}");
        // Two ids: no monitor lookup.
        assert_eq!(rx.try_iter().count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn propose_reads_the_tree_index_from_core_with_the_tenant_key() {
        let routes = vec![(
            "GET",
            "/buckets/tree-index?scope_root=a0000000-0000-4000-8000-000000000000".to_string(),
            "application/json",
            index().to_string(),
            vec![],
        )];
        let (url, rx) = fake_server(routes, 1);
        let path = context_file("propose");
        let out_file = path.parent().unwrap().join("family.json");
        let out = text(&flags(&[
            ("action", "propose"),
            ("path", path.to_str().unwrap()),
            ("base-url", &url),
            ("api-key", "bk_test"),
            ("scope-root", "a0000000-0000-4000-8000-000000000000"),
            ("write", out_file.to_str().unwrap()),
            ("dimension", "output_tokens"),
        ]))
        .unwrap();
        assert!(out.contains("* /a/aa"), "{out}");
        assert!(!out.contains("/b0000000"), "out of scope: {out}");
        let def: Value = serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
        assert_eq!(def["scope"], json!({"root": "a0000000-0000-4000-8000-000000000000"}));
        assert_eq!(def["columns"].as_array().unwrap().len(), 3);
        let seen: Vec<_> = rx.try_iter().collect();
        assert_eq!(seen[0].2, "Authorization: Bearer bk_test");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn list_shows_only_columns_widgets() {
        let fams = families_of(MON, "Costs", &dashboard());
        assert_eq!(fams.len(), 1);
        assert_eq!(pick_family(&fams, WID).unwrap().title, "Spend by team");
        assert!(pick_family(&fams, "nope").unwrap_err().to_string().contains(WID));
        assert!(family_line(&fams[0]).contains("sum of consumed in output_tokens, total over 30 days, 1 column(s)"));
    }
}
