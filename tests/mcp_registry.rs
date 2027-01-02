//! `server.json` is this server's entry in the MCP registry. The registry
//! refuses an entry whose crate version is not on crates.io or whose crate's
//! README does not name the server, and an accepted entry can never be
//! changed: so what has to agree is checked here, before a release.

use serde_json::Value;

const README: &str = include_str!("../README.md");

fn entry() -> Value {
    serde_json::from_str(include_str!("../server.json")).expect("server.json is JSON")
}

#[test]
fn versions_are_the_crates() {
    let e = entry();
    assert_eq!(e["version"], env!("CARGO_PKG_VERSION"), "server.json: version");
    let packages = e["packages"].as_array().expect("packages");
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0]["registryType"], "cargo");
    assert_eq!(packages[0]["identifier"], env!("CARGO_PKG_NAME"));
    assert_eq!(packages[0]["version"], env!("CARGO_PKG_VERSION"), "server.json: packages[0].version");
}

/// On a line of its own and visible: crates.io drops HTML comments, and the
/// registry looks for the name in what crates.io shows.
#[test]
fn readme_names_the_server() {
    let line = format!("mcp-name: {}", entry()["name"].as_str().expect("name"));
    assert!(README.lines().any(|l| l == line), "README.md has no line `{line}`");
}

#[test]
fn description_fits_the_registry() {
    let n = entry()["description"].as_str().expect("description").chars().count();
    assert!((1..=100).contains(&n), "{n} characters, the registry takes 100");
}

/// The registry keeps an entry without its `false` and empty fields, and a
/// second run of the publish workflow compares this file with what it kept:
/// written out, such a field makes that run fail.
#[test]
fn nothing_is_written_that_the_registry_drops() {
    fn walk(v: &Value, at: &str) {
        let empty = match v {
            Value::Null | Value::Bool(false) => true,
            Value::String(s) => s.is_empty(),
            Value::Array(a) => a.is_empty(),
            Value::Object(o) => o.is_empty(),
            _ => false,
        };
        assert!(!empty, "server.json: leave {at} out instead of writing {v}");
        match v {
            Value::Array(a) => a.iter().enumerate().for_each(|(i, v)| walk(v, &format!("{at}[{i}]"))),
            Value::Object(o) => o.iter().for_each(|(k, v)| walk(v, &format!("{at}.{k}"))),
            _ => {}
        }
    }
    walk(&entry(), "$");
}

/// Not the registry's: the release's first step compares this file with a
/// fresh one, and it lists this crate with its version. A tag pushed with the
/// old version in it builds no Linux binary.
#[test]
fn licence_file_has_this_version() {
    let line = format!("- buckette-cli {} <", env!("CARGO_PKG_VERSION"));
    let text = include_str!("../THIRD-PARTY-LICENSES");
    assert!(
        text.lines().any(|l| l.starts_with(&line)),
        "THIRD-PARTY-LICENSES is stale: cargo about generate --locked about.hbs -o THIRD-PARTY-LICENSES"
    );
}
