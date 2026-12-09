# buckette-cli

`buckette-cli` is the command-line client for [buckette](https://buckette.co),
an API for bucket-based resource budgets: buckets that hold amounts of several
dimensions (tokens, requests, euros...), are consumed and reserved
atomically, split into child buckets, and replenished on a schedule.

One binary, three ways to use it:

- **a CLI** for people and scripts: `buckette-cli status --bucket-id <id>`;
- **an MCP stdio server** for agents: `buckette-cli mcp`;
- **an agents-exe tool**: `buckette-cli describe` prints the argument schema
  and `buckette-cli run --command <name> ...` runs one command.

It talks to a buckette-core instance over HTTPS: the hosted service, or one
you run yourself.

## Building

You need a Rust toolchain (stable, edition 2021) and `cargo`.

```sh
cargo build --release
./target/release/buckette-cli help
```

`cargo install --path .` puts `buckette-cli` in `~/.cargo/bin`. The build
also produces `budgetz-cli`, the same program under the product's former
name, so that older configurations that call it by that name keep working.

Run the tests with `cargo test`. They need no network and no running
buckette-core: the ones that make HTTP calls start a fake server on
`127.0.0.1`.

## Getting started

You need two things: an API key (`bk_...`) and the base URL of the
buckette-core instance its tenant lives on. On the hosted service, the
[buckette Console](https://console.buckette.co) shows a tenant's host, and
its admin key once, when the tenant is created. On a self-hosted instance,
ask its operator.

```sh
buckette-cli config init --api-key bk_xxxxxxxx --base-url https://<host>
buckette-cli config check            # a live call that proves the key and host work
buckette-cli list --roots-only       # find a bucket
buckette-cli status --bucket-id <id> # its balance per dimension
```

`buckette-cli help` lists every command, and `buckette-cli help --topic
<name>` explains one (`quickstart`, `config`, `config-file`, `mcp`,
`reservations`, `pace`, `errors`, ...).

## Configuration

Credentials and defaults come from, highest first:

1. flags on the command line (`--api-key`, `--base-url`, `--bucket-id`);
2. `--path <file>`, a config file named explicitly;
3. `buckette-cli.json` next to the binary (for an agent's tools folder);
4. `~/.config/buckette/context.json` (written by `config init`).

A file can hold several named contexts, kubectl style; one is picked by
`--alias <name>`, then `BUCKETTE_ALIAS`, then the file's `current_context`.
`buckette-cli help --topic config-file` has the details.

Environment variables the CLI reads:

| Variable | What it does |
| --- | --- |
| `BUCKETTE_ALIAS` | The named context to use when `--alias` is not given. `BUDGETZ_ALIAS`, its former name, is read when it is unset. |
| `HOME` | Where `~/.config/buckette/context.json` is. |
| `XDG_RUNTIME_DIR` | Where `pace` puts the socket a nested `pace` finds its parent's hold by (the system temporary directory when unset). |
| `HOSTNAME` | Recorded by `pace` in a hold's metadata when the system call that names the host fails. |
| `BUCKETTE_PACE_SOCKET`, `BUCKETTE_PACE_TRANSACTION_ID` | Set by an outer `pace`: a `pace` run inside another one nests its hold under the outer one (`help --topic pace`). |

Environment variables the CLI sets for the commands it runs:

- `listen --exec` runs a command per event, with the event in
  `BUCKETTE_EVENT` (and on its stdin; `BUDGETZ_EVENT`, the former name,
  carries the same value);
- `pace` runs a command inside a hold, with `BUCKETTE_PACE_BASE_URL`,
  `BUCKETTE_PACE_BUCKET_ID`, `BUCKETTE_PACE_RESERVATION_ID`,
  `BUCKETTE_PACE_TRANSACTION_ID`, `BUCKETTE_PACE_SESSION`,
  `BUCKETTE_PACE_CLASS`, `BUCKETTE_PACE_STARTED_AT`, and when asked,
  `BUCKETTE_PACE_USAGE_FILE` and `BUCKETTE_PACE_SOCKET` (see `help --topic
  pace`).

An API key is never read from the environment and never printed.

## Documentation

- [buckette.co](https://buckette.co): what buckette is.
- [Getting started](https://www.buckette.co/getting-started.html) and
  [buckette for agents](https://www.buckette.co/for-agents.html).
- Every buckette-core instance documents its own API: `GET <host>/help`,
  `GET <host>/help/<topic>`, `GET <host>/openapi.json`, and
  `GET <host>/docs/llm.md`, a guide written for an LLM or an integrator.

## Licence

Apache License 2.0: see [LICENSE](LICENSE) and [NOTICE](NOTICE).
