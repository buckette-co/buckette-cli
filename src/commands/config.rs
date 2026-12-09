use crate::api;
use crate::args;
use crate::commands::split;
use crate::config;
use crate::error::CliError;
use serde_json::Value;
use std::collections::HashMap;

pub fn run(args: &HashMap<String, String>) -> Result<(), CliError> {
    let action = args::value(args, "action")
        .ok_or_else(|| CliError::Usage(format!("config needs --action (one of: {ACTIONS})")))?;
    match action {
        "init" => init(args),
        "check" => check(args),
        "pin" => pin(args),
        "list" => list(args),
        "use" => use_context(args),
        "remove" => remove(args),
        other => Err(CliError::Usage(format!(
            "unknown config action '{other}' (one of: {ACTIONS})"
        ))),
    }
}

const ACTIONS: &str = "init, check, pin, list, use, remove";

/// `pin --bucket-id <id>` is a field-level update of an existing context
/// file (see `config::pin_bucket_id` for why that's not just `init
/// --force`). `pin --fork` composes that with `split`: split the currently
/// pinned (or --bucket-id given) bucket, then pin the new child's id —
/// natural to build once both `split` and `pin` exist rather than as a
/// third server-side primitive.
fn pin(args: &HashMap<String, String>) -> Result<(), CliError> {
    if args.contains_key("fork") {
        return pin_fork(args);
    }
    let cp_url = args::value(args, "control-plane-url");
    let cp_key = args::value(args, "control-plane-key");
    let cp_tenant = args::value(args, "control-plane-tenant");
    if cp_url.is_some() || cp_key.is_some() || cp_tenant.is_some() {
        let (path, context) = config::pin_control_plane(args, cp_url, cp_key, cp_tenant)?;
        let mut set = Vec::new();
        if let Some(u) = cp_url {
            set.push(format!("control_plane_url={u}"));
        }
        if cp_key.is_some() {
            set.push("control_plane_key=(set)".to_string());
        }
        if let Some(t) = cp_tenant {
            set.push(format!("control_plane_tenant={t}"));
        }
        println!("pinned {} in {} of {path:?}", set.join(" "), config::context_label(context.as_deref()));
        if args::value(args, "bucket-id").is_none() {
            return Ok(());
        }
    }
    let bucket_id = args::value(args, "bucket-id").ok_or_else(|| {
        CliError::Usage(
            "config pin needs --bucket-id <id> (or --fork to split+pin), or one of \
             --control-plane-url/--control-plane-key/--control-plane-tenant"
                .into(),
        )
    })?;
    let (path, context) = config::pin_bucket_id(args, bucket_id)?;
    println!("pinned bucket_id={bucket_id} in {} of {path:?}", config::context_label(context.as_deref()));
    Ok(())
}

fn pin_fork(args: &HashMap<String, String>) -> Result<(), CliError> {
    let resolved = config::resolve(args)?;
    let bucket_id = resolved.bucket_id.clone();
    let client = api::Client::new(resolved.base_url, resolved.api_key);
    let (parent_id, resp) = split::execute(&client, args, bucket_id)?;
    let child_id = resp
        .get("srChildId")
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::Api(format!("split response missing srChildId: {resp}")))?;
    let (path, context) = config::pin_bucket_id(args, child_id)?;
    println!(
        "split bucket {parent_id}: new child {child_id}, pinned in {} of {path:?}",
        config::context_label(context.as_deref())
    );
    Ok(())
}

/// Writes one context — the selected one (`--alias`, else `BUCKETTE_ALIAS`,
/// else the current one, else the unnamed top-level one; only `--alias`
/// may name a context that doesn't exist yet) — leaving every other context in the
/// file alone. Refuses to overwrite a context that already has anything in
/// it unless `--force` is given.
fn init(args: &HashMap<String, String>) -> Result<(), CliError> {
    let path = config::write_target(args)?;
    let (label, context, unreachable) = config::with_lock(&path, || {
        let mut file = config::load_or_default(&path)?;
        let (context, target) = file.select_mut(&config::Selector::from_args(args))?;
        let label = config::context_label(context.as_deref());

        if !target.is_empty() && !args.contains_key("force") {
            return Err(CliError::Usage(format!(
                "{label} of {path:?} already has settings; pass --force <anything> to overwrite it"
            )));
        }

        let api_key = args::value(args, "api-key").unwrap_or("");
        if api_key.is_empty() {
            println!("warning: no --api-key given; writing a template with api_key left blank");
        }
        let base_url = args::value(args, "base-url").unwrap_or("http://localhost:8080");

        // A re-init only ever meant to reset the four fields spelled out below —
        // preserve a channel `listen --acquire` may have pinned into the same
        // context rather than silently dropping it as a side effect of an
        // unrelated `config init --force`.
        // Same for the control-plane fields (`config pin --control-plane-*`),
        // unless this init sets them itself.
        let notifier_channel = target.notifier_channel.take();
        let keep = |flag: &str, old: Option<String>| args::value(args, flag).map(str::to_string).or(old);
        let control_plane_url = keep("control-plane-url", target.control_plane_url.take());
        let control_plane_key = keep("control-plane-key", target.control_plane_key.take());
        let control_plane_tenant = keep("control-plane-tenant", target.control_plane_tenant.take());
        *target = config::FileConfig {
            api_key: Some(api_key.to_string()),
            base_url: Some(base_url.to_string()),
            tenant_id: args::value(args, "tenant-id").map(str::to_string),
            bucket_id: args::value(args, "bucket-id").map(str::to_string),
            notifier_channel,
            control_plane_url,
            control_plane_key,
            control_plane_tenant,
        };
        // Only a new named context in a file with nothing else selectable can't
        // be reached without --alias yet; say so rather than leave the next
        // plain `status` failing with "no API key".
        let unreachable = context.is_some()
            && file.selected_name(&config::Selector::default()).is_none()
            && file.unnamed.is_empty();
        config::write_file(&path, &file)?;
        Ok((label, context, unreachable))
    })?;

    println!("wrote {label} to {path:?}");
    let alias_flag = context.as_deref().map(|n| format!(" --alias {n}")).unwrap_or_default();
    println!("run `buckette-cli config check --path {path:?}{alias_flag}` to verify it, or `buckette-cli config check` to verify whichever tier resolves it.");
    if let (true, Some(name)) = (unreachable, &context) {
        println!("no context is current in this file yet; pass --alias {name} on each call, or run `buckette-cli config use --alias {name}` to make it the default.");
    }
    Ok(())
}

/// Lists the contexts in the discovered file (same file `check` would read),
/// marking with `*` the one a command without `--alias` runs against — in
/// this shell, so `BUCKETTE_ALIAS` (or its old name) counts.
fn list(args: &HashMap<String, String>) -> Result<(), CliError> {
    let Some(path) = config::discover(args) else {
        println!("no config file found (no --path, no sibling buckette-cli.json, no ~/.config/buckette/context.json)");
        return Ok(());
    };
    let file = config::load(&path)?;
    println!("config file: {path:?}");
    let env_only = config::Selector::env_only();
    let current = file.selected_name(&env_only);
    if let Some(name) = &env_only.env {
        println!("{}={name} is set: it overrides the file's current_context in this shell", env_only.env_name());
    }
    if let Some(name) = current {
        if !file.contexts.contains_key(name) {
            let source = if env_only.env.is_some() { env_only.env_name() } else { "current_context" };
            println!("warning: {source} is '{name}', which isn't defined below");
        }
    }
    if !file.unnamed.is_empty() {
        println!("{} (unnamed)  {}", if current.is_none() { "*" } else { " " }, summary(&file.unnamed));
    }
    for (name, ctx) in &file.contexts {
        println!("{} {name}  {}", if current == Some(name) { "*" } else { " " }, summary(ctx));
    }
    if file.unnamed.is_empty() && file.contexts.is_empty() {
        println!("(no contexts)");
    }
    Ok(())
}

/// One line per context for `list` — never the API key itself, only
/// whether one is set.
fn summary(ctx: &config::FileConfig) -> String {
    let set = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.is_empty());
    format!(
        "base_url={} bucket_id={} api_key={} notifier_channel={}{}",
        ctx.base_url.as_deref().unwrap_or("(default)"),
        ctx.bucket_id.as_deref().unwrap_or("(none)"),
        if set(&ctx.api_key) { "set" } else { "unset" },
        if ctx.notifier_channel.is_some() { "pinned" } else { "none" },
        if set(&ctx.control_plane_key) || set(&ctx.control_plane_url) {
            format!(
                " control_plane_url={} control_plane_key={} control_plane_tenant={}",
                ctx.control_plane_url.as_deref().unwrap_or("(default)"),
                if set(&ctx.control_plane_key) { "set" } else { "unset" },
                ctx.control_plane_tenant.as_deref().unwrap_or("(none)"),
            )
        } else {
            String::new()
        },
    )
}

/// Makes `--alias <name>` the context commands use when they don't pass
/// `--alias` themselves; `--clear` goes back to the unnamed one.
fn use_context(args: &HashMap<String, String>) -> Result<(), CliError> {
    let path = config::write_target(args)?;
    if !path.exists() {
        return Err(CliError::Usage(format!("{path:?} doesn't exist; create a context with `config init --alias <name>` first")));
    }
    config::with_lock(&path, || {
        let mut file = config::load(&path)?;
        if args.contains_key("clear") {
            file.current_context = None;
            config::write_file(&path, &file)?;
            println!("{path:?}: commands without --alias now use the unnamed top-level context");
            return Ok(());
        }
        let name = args::value(args, "alias")
            .ok_or_else(|| CliError::Usage("config use needs --alias <name> (or --clear yes)".into()))?;
        // select, not select_mut: switching to a context that doesn't exist
        // is a typo to report, not a context to create.
        file.select(&config::Selector::flag(name))?;
        file.current_context = Some(name.to_string());
        config::write_file(&path, &file)?;
        println!("{path:?}: commands without --alias now use context '{name}'");
        Ok(())
    })
}

fn remove(args: &HashMap<String, String>) -> Result<(), CliError> {
    let path = config::write_target(args)?;
    let name = args::value(args, "alias")
        .ok_or_else(|| CliError::Usage("config remove needs --alias <name>".into()))?;
    config::with_lock(&path, || {
        let mut file = config::load(&path)?;
        file.select(&config::Selector::flag(name))?;
        file.contexts.remove(name);
        let was_current = file.current_context.as_deref() == Some(name);
        if was_current {
            file.current_context = None;
        }
        config::write_file(&path, &file)?;
        println!("removed context '{name}' from {path:?}");
        if was_current {
            println!("it was the current context; commands without --alias now use the unnamed top-level context");
        }
        Ok(())
    })
}

fn check(args: &HashMap<String, String>) -> Result<(), CliError> {
    let resolved = config::resolve(args)?;
    match &resolved.file_source {
        Some(p) => println!("config file: {p:?} ({})", config::context_label(resolved.context.as_deref())),
        None => println!("config file: (none — resolved from explicit flags only)"),
    }
    println!("api key: {}...", resolved.api_key.chars().take(10).collect::<String>());
    println!("base url: {}", resolved.base_url);
    match &resolved.bucket_id {
        Some(b) => println!("default bucket id: {b}"),
        None => println!("default bucket id: (none pinned)"),
    }

    let client = api::Client::new(resolved.base_url, resolved.api_key);
    let listing = client.get("/buckets?limit=1")?;
    let count = listing.as_array().map(Vec::len).unwrap_or(0);
    println!("bucket-listing test: ok (GET /buckets?limit=1 returned {count} bucket(s))");
    Ok(())
}
