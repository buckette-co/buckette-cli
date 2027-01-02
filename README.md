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

## Installing

Each release on the [releases page](https://github.com/buckette-co/buckette-cli/releases)
has prebuilt binaries for Linux (x86_64 and aarch64, static, any
distribution), macOS (x86_64 and Apple silicon) and Windows (x86_64), each
archive with a `.sha256` checksum, and an installer script for each family:

```sh
# Linux and macOS
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/buckette-co/buckette-cli/releases/latest/download/buckette-cli-installer.sh | sh
```

```powershell
# Windows
powershell -ExecutionPolicy Bypass -c "irm https://github.com/buckette-co/buckette-cli/releases/latest/download/buckette-cli-installer.ps1 | iex"
```

The installers put the binaries in `~/.cargo/bin` (`$CARGO_HOME/bin`). Or
download the archive for your platform, check it against its `.sha256`, and
put `buckette-cli` on your `PATH`. Each archive carries `LICENSE`, `NOTICE`
and `THIRD-PARTY-LICENSES`, the licences of the crates the binary includes.

## Building

You need a Rust toolchain (stable, edition 2021) and `cargo`.

```sh
cargo build --release
./target/release/buckette-cli help
```

`cargo install --path .` puts `buckette-cli` in `~/.cargo/bin`. The build
also produces `budgetz-cli`, the same program under the product's former
name, so that older configurations that call it by that name keep working.

Releases are built by [dist](https://github.com/axodotdev/cargo-dist) from
`dist-workspace.toml`: pushing a tag `v<version>`, equal to `Cargo.toml`'s
version, runs `.github/workflows/release.yml`, which builds every target and
publishes the GitHub release. After a change to `dist-workspace.toml`, run
`dist generate` and commit the workflow it writes. After a change to
`Cargo.lock`, or to the version, regenerate the licence file and commit it (the release refuses
a stale one):

```sh
cargo about generate --locked about.hbs -o THIRD-PARTY-LICENSES
```

A new version is written in `Cargo.toml` and twice in `server.json`, the
entry in the MCP registry; `cargo test` fails when they differ. Publish to
crates.io before pushing the tag: the tag also runs
`.github/workflows/publish-mcp.yml`, which lists the version in the registry,
and the registry reads the README of the published crate.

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
buckette-cli --version               # the version, and the git revision of a source build
buckette-cli config init --api-key bk_xxxxxxxx --base-url https://<host>
buckette-cli config check            # a live call that proves the key and host work
buckette-cli list --roots-only       # find a bucket
buckette-cli status --bucket-id <id> # its balance per dimension
```

No bucket yet? Create a top-level one with the tenant's admin key; it
prints the new bucket's id:

```sh
buckette-cli create --title "agent budget" --amounts tokens=100000 --unit tok
buckette-cli consume --bucket-id <id> --dimension tokens --amount 500
```

`create --parent-id <id>` makes a child of an existing bucket instead, and
`split` carves a child out of a bucket's balance.

An async consume waits for the balance instead of failing, and can call a
URL of yours once it is settled:

```sh
buckette-cli consume --bucket-id <id> --dimension tokens --amount 500 \
  --mode async --async-timeout 3600 \
  --callback-url https://svc.example.com/tasks/42/resume --callback-secret <s>
```

The callback's host must be on the tenant's callback allowlist and covered
by a verified destination (`help --topic consume`).

### As an MCP server

`buckette-cli mcp` gives an agent the commands as tools, over stdio. Install
the binary (above, or `cargo install buckette-cli --locked` with a Rust
toolchain), then write the key and the host once, in a terminal, so that the
agent never sees the key:

```sh
buckette-cli config init --api-key bk_xxxxxxxx --base-url https://<host>
buckette-cli config check
```

Then tell your MCP client to start it. For Claude Code:

```sh
claude mcp add buckette -- buckette-cli mcp
```

For a client configured by a JSON file:

```json
{
  "mcpServers": {
    "buckette": { "command": "buckette-cli", "args": ["mcp"] }
  }
}
```

Ask the agent for the `status` of a bucket by its id to see that it works.
If the client does not find the command, give its full path
(`~/.cargo/bin/buckette-cli`, written out). Where `HOME` is not set, as on
Windows, name the config file instead: `--path <file>` on `config init` and
`config check`, and `"args": ["mcp", "--path", "<file>"]`. Give an agent a
key of its own, limited to one bucket: `buckette-cli help --topic delegate`.

In the [MCP registry](https://registry.modelcontextprotocol.io) the server is

mcp-name: io.github.buckette-co/buckette-cli

### Timing a build

`report-time` runs a command, like `time`, and records the seconds it took on
a bucket:

```sh
buckette-cli create --title "CI time" --amounts seconds=0 --unit s \
  --mode reporting --max none
buckette-cli report-time --bucket-id <id> --label tests -- make test
buckette-cli breakdown --bucket-id <id> --key command
```

It exits with the command's own status. When the time cannot be recorded it
says so in one line on stderr, and the build goes on (`--require-report`
makes that a failure). The command's arguments are never sent, only a label:
`--label`, or the program's name. In GitHub Actions:

```yaml
- name: Write the buckette key to a file
  env:
    BUCKETTE_KEY: ${{ secrets.BUCKETTE_KEY }}
  run: (umask 077 && printf '%s' "$BUCKETTE_KEY" > "$RUNNER_TEMP/buckette.key")
- name: Test
  run: |
    buckette-cli report-time --base-url https://<host> \
      --api-key-file "$RUNNER_TEMP/buckette.key" \
      --bucket-id <id> --label tests -- make test
```

On a Windows runner, add `shell: bash` to both steps: they are written for a
Unix shell, and the default there is PowerShell.

Give the job a key of its own, limited to that bucket: `buckette-cli delegate
--name ci --scopes consume --bucket-id <id>`. `help --topic report-time` has
the rest: what is recorded, retries, limits and signals.

### Listening for events

`listen` drains a notifier channel. With a hosted tenant, the Console's
Firehose page sets up the channel and shows the `buckette-cli listen
--channel-id ... --channel-token ... --notifier-url ...` command to run.
`listen --acquire` creates a channel itself and needs the notifier's admin
secret (`--admin-secret`), so it is for a notifier you run yourself.

`buckette-cli help` lists every command, and `buckette-cli help --topic
<name>` explains one (`quickstart`, `config`, `config-file`, `mcp`,
`reservations`, `pace`, `report-time`, `errors`, ...).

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
| `HOSTNAME` | Recorded by `pace` in a hold's metadata, and by `report-time` with the time, when the system call that names the host fails. On Windows, `COMPUTERNAME` is recorded instead. |
| `BUCKETTE_PACE_SOCKET`, `BUCKETTE_PACE_TRANSACTION_ID` | Set by an outer `pace`: a `pace` run inside another one nests its hold under the outer one (`help --topic pace`). |
| `GITHUB_ACTIONS`, `GITLAB_CI`, `CIRCLECI`, `BUILDKITE`, `JENKINS_URL` | Which CI this is, for `report-time`, which then records the run's address (or number) and job from that CI's own variables. |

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
