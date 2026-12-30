use std::collections::HashMap;

/// Reads an optional value-carrying flag, treating an empty string as "not
/// provided". Some agents-exe callers pass every optional arg with an empty
/// string rather than omitting it, and an empty path/URL/id is never a
/// meaningful value for this CLI, so this is the right place to normalize
/// that rather than at every call site.
pub fn value<'a>(args: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    args.get(key).map(String::as_str).filter(|s| !s.is_empty())
}

/// The flags that may be given bare, as a switch: `--roots-only` on its
/// own reads as `--roots-only true`. Each still takes a value when one
/// follows (`--roots-only yes`, `--json false`), so the older spelling with
/// a value keeps working; a switch is bare when it is the last token or the
/// next token is another flag. Every other flag needs its value.
pub const SWITCHES: [&str; 11] =
    ["roots-only", "json", "sse", "acquire", "force", "clear", "fork", "listen", "require-report", "clear-name", "all-events"];

/// Whether a switch is on: given bare, or with any value but an empty one
/// or `false`/`no`/`0`/`off`. An empty value is "not provided" (see `value`).
pub fn switch_on(args: &HashMap<String, String>, key: &str) -> bool {
    match value(args, key) {
        None => false,
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "false" | "no" | "0" | "off"),
    }
}

pub fn parse_flags(tokens: &[String]) -> Result<HashMap<String, String>, String> {
    let mut out = HashMap::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        let name = tok
            .strip_prefix("--")
            .ok_or_else(|| format!("unexpected argument '{tok}', flags must start with --"))?;
        let next = tokens.get(i + 1);
        if SWITCHES.contains(&name) && next.is_none_or(|n| n.starts_with("--")) {
            out.insert(name.to_string(), "true".to_string());
            i += 1;
            continue;
        }
        let value = next.ok_or_else(|| format!("flag --{name} is missing its value"))?;
        out.insert(name.to_string(), value.clone());
        i += 2;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(tokens: &[&str]) -> Result<HashMap<String, String>, String> {
        parse_flags(&tokens.iter().map(|t| t.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn a_switch_may_be_bare_at_the_end_or_before_another_flag() {
        let f = parse(&["--roots-only"]).unwrap();
        assert!(switch_on(&f, "roots-only"));
        let f = parse(&["--roots-only", "--limit", "5"]).unwrap();
        assert!(switch_on(&f, "roots-only"));
        assert_eq!(f.get("limit").map(String::as_str), Some("5"));
    }

    #[test]
    fn a_switch_still_takes_a_value() {
        let f = parse(&["--roots-only", "yes", "--limit", "5"]).unwrap();
        assert!(switch_on(&f, "roots-only"));
        let f = parse(&["--roots-only", "false"]).unwrap();
        assert!(!switch_on(&f, "roots-only"));
        let f = parse(&["--roots-only", ""]).unwrap();
        assert!(!switch_on(&f, "roots-only"));
    }

    #[test]
    fn other_flags_still_need_their_value() {
        assert!(parse(&["--limit"]).is_err());
        assert!(parse(&["--limit", "5", "--status"]).is_err());
    }
}
