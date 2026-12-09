use std::collections::HashMap;

/// Reads an optional value-carrying flag, treating an empty string as "not
/// provided". Some agents-exe callers pass every optional arg with an empty
/// string rather than omitting it, and an empty path/URL/id is never a
/// meaningful value for this CLI, so this is the right place to normalize
/// that rather than at every call site.
pub fn value<'a>(args: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    args.get(key).map(String::as_str).filter(|s| !s.is_empty())
}

pub fn parse_flags(tokens: &[String]) -> Result<HashMap<String, String>, String> {
    let mut out = HashMap::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        let name = tok
            .strip_prefix("--")
            .ok_or_else(|| format!("unexpected argument '{tok}', flags must start with --"))?;
        let value = tokens
            .get(i + 1)
            .ok_or_else(|| format!("flag --{name} is missing its value"))?;
        out.insert(name.to_string(), value.clone());
        i += 2;
    }
    Ok(out)
}
