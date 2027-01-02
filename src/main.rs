// describe.rs's single json!{} literal enumerates every CLI arg as one
// nested macro expansion; the default recursion_limit (128) is what
// history's --kind/--offset entries tipped over; 512 since the auction
// and bid flags (and their two MCP tools) went past 256.
#![recursion_limit = "512"]

mod api;
mod args;
mod commands;
mod config;
mod describe;
mod error;

use error::CliError;
use std::collections::HashMap;

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();

    if let Err(e) = dispatch(argv) {
        eprintln!("error: {e}");
        std::process::exit(e.exit_code());
    }
}

fn dispatch(argv: Vec<String>) -> Result<(), CliError> {
    if argv.is_empty() {
        return commands::help::run(&HashMap::new());
    }

    match argv[0].as_str() {
        // `--help` / `-h` / `help` is the first thing a person or agent types.
        "--help" | "-h" => commands::help::run(&HashMap::new()),
        "--version" | "-V" | "version" => {
            println!("{}", version());
            Ok(())
        }
        "describe" => {
            println!("{}", describe::describe_json());
            Ok(())
        }
        // pace wraps another command (everything after `--`) and exits
        // with its status; its flags never fall back to a saved config.
        "pace" => commands::pace::main(&argv[1..]),
        // report-time wraps a command the same way, after the fact: it only
        // measures it.
        "report-time" => commands::report_time::main(&argv[1..]),
        "mcp" => {
            let flags = args::parse_flags(&argv[1..]).map_err(CliError::Usage)?;
            commands::mcp::run(&flags)
        }
        "run" => {
            let flags = args::parse_flags(&argv[1..]).map_err(CliError::Usage)?;
            run_command(flags)
        }
        command => {
            // Sugar: `config init` / `config check` — a lone non-flag token right
            // after the command reads as that command's --action, so the common
            // case doesn't need `--action` spelled out.
            let mut rest = &argv[1..];
            let mut flags = HashMap::new();
            if let Some(second) = rest.first() {
                if !second.starts_with("--") {
                    // `replenish` has no actions: the word after it is the
                    // bucket, `replenish <bucket> --amounts tokens=100`.
                    let as_flag = if command == "replenish" { "bucket-id" } else { "action" };
                    flags.insert(as_flag.to_string(), second.clone());
                    rest = &rest[1..];
                }
            }
            // ...and for `config`, a second one reads as --alias, so the
            // context subcommands read the way kubectl's do: `config use prod`.
            if command == "config" && flags.contains_key("action") {
                if let Some(third) = rest.first() {
                    if !third.starts_with("--") {
                        flags.insert("alias".to_string(), third.clone());
                        rest = &rest[1..];
                    }
                }
            }
            // ...and for `topup`, `depletion-warning` and `pacing-curve`, a second one reads
            // as --bucket-id, so `topup get <bucket>` needs no --bucket-id.
            if (command == "topup" || command == "depletion-warning" || command == "pacing-curve") && flags.contains_key("action") {
                if let Some(third) = rest.first() {
                    if !third.starts_with("--") {
                        flags.insert("bucket-id".to_string(), third.clone());
                        rest = &rest[1..];
                    }
                }
            }
            // ...and for `webhooks`, a second one reads as --webhook-id:
            // `webhooks edit <id> --name ...`.
            if (command == "webhooks" || command == "webhook") && flags.contains_key("action") {
                if let Some(third) = rest.first() {
                    if !third.starts_with("--") {
                        flags.insert("webhook-id".to_string(), third.clone());
                        rest = &rest[1..];
                    }
                }
            }
            // ...and for `claim-reservation`, a second one reads as
            // --claim-reservation-id: `claim-reservation commit <crId>`.
            if commands::claim_reservations::COMMANDS.contains(&command) && flags.contains_key("action") {
                if let Some(third) = rest.first() {
                    if !third.starts_with("--") {
                        flags.insert("claim-reservation-id".to_string(), third.clone());
                        rest = &rest[1..];
                    }
                }
            }
            flags.extend(args::parse_flags(rest).map_err(CliError::Usage)?);
            flags.insert("command".to_string(), command.to_string());
            run_command(flags)
        }
    }
}

/// `buckette-cli <version>`, plus the git revision it was built from when
/// the build could read one (`build.rs`; a build from the crates.io
/// package has none, and says only the version).
pub fn version() -> String {
    let name = env!("CARGO_PKG_NAME");
    let v = env!("CARGO_PKG_VERSION");
    match option_env!("BUCKETTE_CLI_GIT_REV") {
        Some(rev) if !rev.is_empty() => format!("{name} {v} ({rev})"),
        _ => format!("{name} {v}"),
    }
}

fn run_command(flags: HashMap<String, String>) -> Result<(), CliError> {
    let command = args::value(&flags, "command")
        .ok_or_else(|| CliError::Usage("missing --command (one of: status, tree, list, history, periods, breakdown, claim-value, labels, class-floors, replenishment-dry-run, create, consume, reserve, reservations, commit, release, refresh, grow, check, eta, claim-reservation, drain, freeze, unfreeze, archive, delete, metadata, limits, dimension, replenish, replenish-schedule, threshold, topup, depletion-warning, pacing-curve, webhooks, split, delegate, auction, bid, pack, attribution, columns, verify-receipt, config, listen, help)".into()))?
        .to_string();

    match command.as_str() {
        "help" => return commands::help::run(&flags),
        "config" => return commands::config::run(&flags),
        // listen talks to a notifier-fleet channel, not buckette-core, so it
        // resolves its own credentials (config::resolve_notifier) rather
        // than the buckette-core api-key/client built just below.
        "listen" => return commands::listen::run(&flags),
        // attribution talks to control-plane with a cpk_ key
        // (config::resolve_control_plane), not to buckette-core.
        "attribution" => return commands::attribution::run(&flags),
        // columns evaluates and exports through control-plane too; its
        // `propose` reads core's tree index with the core key itself.
        "columns" => return commands::columns::run(&flags),
        // verify-receipt needs no API key: the public-key routes are open.
        "verify-receipt" => return commands::receipt::run(&flags),
        _ => {}
    }

    let resolved = config::resolve(&flags)?;
    let client = api::Client::new(resolved.base_url, resolved.api_key);

    match command.as_str() {
        "status" => commands::status::run(&client, &flags, resolved.bucket_id),
        "tree" => commands::tree::run(&client, &flags, resolved.bucket_id),
        "list" => commands::list::run(&client, &flags),
        "history" => commands::history::run(&client, &flags, resolved.bucket_id),
        "periods" => commands::periods::run(&client, &flags, resolved.bucket_id),
        "breakdown" => commands::breakdown::run(&client, &flags, resolved.bucket_id),
        "claim-value" => commands::claim_value::run(&client, &flags),
        "labels" => commands::labels::run(&client, &flags),
        "class-floors" => commands::class_floors::run(&client, &flags, resolved.bucket_id),
        "replenishment-dry-run" => commands::replenishment_dry_run::run(&client, &flags, resolved.bucket_id),
        "create" => commands::create::run(&client, &flags),
        "consume" => commands::consume::run(&client, &flags, resolved.bucket_id),
        "drain" => commands::drain::run(&client, &flags, resolved.bucket_id),
        "metadata" => commands::metadata::run(&client, &flags, resolved.bucket_id),
        "freeze" => commands::freeze::freeze(&client, &flags, resolved.bucket_id),
        "unfreeze" => commands::freeze::unfreeze(&client, &flags, resolved.bucket_id),
        "archive" => commands::freeze::archive(&client, &flags, resolved.bucket_id),
        "delete" => commands::delete::run(&client, &flags, resolved.bucket_id),
        "limits" => commands::limits::run(&client, &flags, resolved.bucket_id),
        "dimension" => commands::dimension::run(&client, &flags, resolved.bucket_id),
        "replenish" => commands::replenish::run(&client, &flags, resolved.bucket_id),
        "replenish-schedule" => commands::replenish_schedule::run(&client, &flags, resolved.bucket_id),
        "threshold" => commands::threshold::run(&client, &flags, resolved.bucket_id),
        "topup" => commands::topup::run(&client, &flags, resolved.bucket_id),
        "depletion-warning" => commands::depletion_warning::run(&client, &flags, resolved.bucket_id),
        "pacing-curve" => commands::pacing_curve::run(&client, &flags, resolved.bucket_id),
        "webhooks" | "webhook" => commands::webhooks::run(&client, &flags),
        "split" => commands::split::run(&client, &flags, resolved.bucket_id),
        "delegate" => commands::delegate::run(&client, &flags, resolved.bucket_id),
        "pack" => commands::pack::run(&client, &flags),
        "auction" | "bid" | "bids" => commands::auction::run(&command, &client, &flags, resolved.bucket_id),
        c if commands::claim_reservations::COMMANDS.contains(&c) => commands::claim_reservations::run(&client, &flags),
        c if commands::reservations::COMMANDS.contains(&c) => {
            commands::reservations::run(c, &client, &flags, resolved.bucket_id)
        }
        other => Err(CliError::Usage(format!(
            "unknown command '{other}' (one of: status, tree, list, history, periods, breakdown, claim-value, labels, class-floors, replenishment-dry-run, create, consume, reserve, reservations, commit, release, refresh, grow, check, eta, claim-reservation, drain, freeze, unfreeze, archive, delete, metadata, limits, dimension, replenish, replenish-schedule, threshold, topup, depletion-warning, pacing-curve, webhooks, split, delegate, auction, bid, pack, attribution, columns, verify-receipt, config, listen, help)"
        ))),
    }
}
