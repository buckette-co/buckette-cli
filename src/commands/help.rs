use crate::args;
use crate::error::CliError;
use std::collections::HashMap;

/// Where a key and a base URL come from, in one line. The exit-3 message
/// (`config::resolve`) and the MCP `initialize` instructions carry it too,
/// so the three cannot drift. It names the hosted Console's address
/// outright, and
/// still says what a self-hoster does instead.
pub const KEY_AND_HOST: &str = "A tenant's API key and its host (the base URL) come \
from the buckette Console (https://console.buckette.co), or from the operator of a \
self-hosted instance";

const INDEX: &str = "\
buckette-cli — read and mutate buckette buckets from the command line or an agent.

Commands:
  status    current balance for a bucket
  tree      a bucket's descendants
  list      bucket ids across the tenant (optionally root ones only)
  history   a bucket's recent events and/or replenishments
  periods   the per-period ledger: unspent, discarded, shortfall per period
  breakdown consumption grouped by a consume-metadata key (session, model...)
  claim-value  value against spend: what valued claims got and what was refused
  labels    the bucket labels in use, with how many buckets carry each
  class-floors  suggested consume-class floors from the ledger, with a replay
  replenishment-dry-run  a replenishment policy replayed against the ledger
  create    create a bucket: a new top-level one, or a child with --parent-id
  consume   consume an amount from one dimension of one bucket (Strict mode)
  reserve   hold amounts without consuming them; settle later (reservations topic)
  reservations  a bucket's active reservations (by transaction id too)
  commit    settle a reservation: the actual amount, with metadata
  release   release a reservation, consuming nothing (alias: cancel)
  refresh   move a reservation's expiry, to keep a hold while work runs
  grow      add to a reservation (also `reservations grow`)
  check     would a consume succeed now? (nothing consumed)
  eta       when could a consume succeed, from the replenishment schedule
  claim-reservation  hold across several buckets, then commit what was
            used (less than the hold is fine) or release: list, get,
            create, commit, release
  pace      run a command inside a hold: reserve, refresh, grow, settle
            with the actual usage, exit with its status (pace topic)
  report-time  run a command, record the seconds it took on a bucket, exit
            with its status (report-time topic)
  drain     consume+freeze over a bucket subtree (destructive, see drain topic)
  freeze    stop a bucket from accepting consumption or replenishment
  unfreeze  resume a frozen bucket
  archive   mark a bucket Archived (terminal; not managed further by this CLI)
  delete    mark a bucket (and its subtree) for deletion
  metadata  view (get), merge into (merge) or replace (set) a bucket's metadata JSON
  limits    view (get) or set/clear (set) a dimension's raMaximum cap
  dimension add a dimension, flip its mode, or set its overage line
            and overrun limit
  replenish credit a bucket now; adds to the balance unless told otherwise
  replenish-schedule  set or delete a bucket's automatic replenishment policy
  threshold           set or delete a dimension's balance-warning levels
  topup     top a bucket up from another one when it runs low: get, set, remove
  depletion-warning  be warned when spending runs a bucket out before its
            next refill: get, set, remove
  pacing-curve  the shape of a bucket's period (linear, sigmoid,
            front-loaded, back-loaded): get, set, remove
  webhooks  the tenant's webhooks: list, create, edit (name and events)
  split     allocate part of a bucket into a new child bucket
  delegate  mint a new (optionally bucket-scoped) API key
  auction   a bucket's auction (by the unit, or the bucket itself): get,
            set, remove, its bids and rounds
  bid       bids on auctions: place, list, get, change, cancel, collect
            the key of a won bid (auctions topic)
  pack      dry run: which valued candidate claims to submit, given balances
  attribution  price figures in another unit (EUR...) with a tenant's
            attribution maps: list, show, apply (talks to control-plane)
  columns   column families: figures rolled up along the bucket tree into
            named columns: list, propose, evaluate, export (control-plane)
  verify-receipt  check a signed usage receipt against its tenant's key
  listen    long-poll a notifier-fleet channel, print each event as JSON
  config    write (init), test (check), or update the pinned bucket (pin);
            manage named contexts (list, use, remove) picked with --alias
  help      this command
  --version print the version (and the git revision it was built from)
  mcp       run this binary as an MCP stdio server instead of one-shot CLI use
  describe  print this CLI's argument schema as JSON (agents-exe protocol)
  run       agents-exe protocol: run one command via --command <name> [flags]

This binary also runs as an MCP stdio server (`buckette-cli mcp`) instead of
the one-shot describe/run protocol — see the mcp topic.

New to this tool? Run `help --topic quickstart`.

You need two things first: an API key (bk_...) and the base URL of the
buckette-core instance it belongs to. Both come with a tenant: the
buckette Console (https://console.buckette.co) gives a tenant's host and,
when the tenant is created, its admin key (shown once). More about
buckette: https://buckette.co. On a self-hosted instance, ask its
operator. Once you have the host, GET <host>/docs/llm.md is the guide to
the API behind this tool.

Topics (run `help --topic <name>`):
  quickstart, status, tree, list, history, periods, breakdown, claim-value, labels, class-floors, replenishment-dry-run, create, consume, reservations, claim-reservation, pace, report-time, drain, freeze, unfreeze,
  archive, delete, metadata, limits, dimension, replenish, replenish-schedule, threshold, topup,
  depletion-warning, pacing-curve, webhooks, split,
  delegate, auctions, pack, attribution, columns, receipts, listen, mcp, describe, run, status-lifecycle, error-handling,
  config, config-file, errors
";

fn topic(name: &str) -> Option<&'static str> {
    Some(match name {
        "quickstart" => "\
quickstart — five commands to get productive.

  0. Have a tenant's API key (bk_...) and its host. Both come from the
     buckette Console, https://console.buckette.co: a tenant's host is
     shown with the tenant, its admin key once, when the tenant is created. On a
     self-hosted instance, ask its operator. GET <host>/docs/llm.md is
     the guide to the API once you have the host.

  1. buckette-cli config init --api-key bk_xxxxxxxx --base-url https://<host>
     buckette-cli config check
     (sets up and verifies credentials; see the config topic. Without
     --base-url the tool talks to http://localhost:8080, a local
     buckette-core)

  2. buckette-cli list --roots-only
     (find a bucket id to work with; see the list topic. None yet? Make
     one: buckette-cli create --title \"my first budget\" --amounts
     tokens=1000 --unit tok, with the tenant's admin key; see create)

  3. buckette-cli status --bucket-id <id>
     (see current balance per dimension before doing anything)

  4. buckette-cli consume --bucket-id <id> --dimension <name> --amount 1
     (Strict mode: fully succeeds or is rejected as a shortfall, never
     partial — see the consume topic)

  5. On shortfall: reduce the amount, wait for replenishment, or use a
     different bucket. On a depleted or bucket_not_active error: check the bucket's
     status (Frozen needs `unfreeze`; Depleted clears itself once
     replenishment tops a dimension back up) — see status-lifecycle and
     error-handling.

Common patterns built from these primitives:
  - Mutex/semaphore: a single 0/1 dimension, consume 1 to acquire,
    shortfall means \"already held\".
  - Rate limiting: consume 1 per operation against a periodically
    replenished dimension, treat shortfall as \"throttle now\".
  - Subtree teardown: `drain` a parent once all its children are done
    with their budget (see the drain topic — it's destructive).",

        "status" => "\
status — current balance for a bucket.

  buckette-cli status --bucket-id <id>

Calls GET /buckets/:id/stats and prints current balance and percent
remaining per dimension — a live read straight from the database, not
cached, so it's exact at the moment it returns (it can still be stale by
the time you act on it if something else consumes concurrently — use
consume's Strict-mode rejection as the actual atomicity guarantee for
check-then-act patterns, not a status read beforehand). Read-only, safe to
call as often as needed.

If the bucket's metadata has a \"buckette/promised\" key (see the metadata
topic; \"budgetz/promised\", the spelling from before the rename, is read
when that key is absent, until 2026-11-10) — an object of dimension name to a promised amount, e.g.
{\"usd\": 1000} — this also prints promised/consumed/overspend for each
dimension present in both. \"consumed\" there is always
bsTotalConsumedAllTime, never the replenished figure.

A MeteredOverage dimension's balance line also carries its mode, its
overage line (line=none: unbounded, never refused) and its all-time
overage (consumed below zero) and forgiven debt (written off at a reset):
`usd: current=-30 mode=MeteredOverage line=100 overage-all-time=30
forgiven-all-time=0`. With an overrun limit it also carries
`overrun-limit=<n> overrun-all-time=<n>` (bsTotalOverrunAllTime: used past
the line by commits, recorded and never charged). The period's own figures
are in `periods`.",

        "tree" => "\
tree — a bucket's descendants.

  buckette-cli tree --bucket-id <id>

Calls GET /buckets/:id/tree and prints the subtree, one line per bucket,
indented by depth, as `<id> (<status>)`. Use this to discover bucket ids
instead of hardcoding them.",

        "list" => "\
list — bucket ids across the tenant, or just root ones.

  buckette-cli list [--status <status>] [--limit <n>] [--roots-only]

--status is matched against the raw DB value, which is lowercase
(active/frozen/depleted/archived) even though bucket JSON reports it
capitalized (Active/Frozen/...) — pass the lowercase form.

Calls GET /buckets?limit=<n>[&status=<status>] (tenant-scoped by the API
key, not a hierarchy walk like `tree`) and prints one line per bucket:
`<id> (<status>) root last-consumed=<ts>` or `<id> (<status>)
parent=<parent-id> last-consumed=<ts>`. Pass --roots-only to only print
buckets with no parent (client-side filter — buckette-core has no
server-side \"parent is null\" filter, so this fetches up to --limit
buckets and filters locally; raise --limit if you have more than 200
buckets and roots aren't showing up). --roots-only is a switch; the older
spelling with a value (`--roots-only yes`) still works, and `--roots-only
false` turns it off. Use this when you don't already have a bucket id to
start `tree` from.

last-consumed is a second GET /buckets/:id/stats call per listed bucket
(there's no bulk endpoint for it) — `never` means no bucket.consumed event
has ever been recorded for it (subject to the tenant's history-retention
window, same caveat as `status`), `?` means that stats call itself
failed. Expect `list` to take noticeably longer with a large --limit as a
result.",

        "history" => "\
history — a bucket's recent events and/or replenishments.

  buckette-cli history --bucket-id <id> [--limit <n>] [--offset <n>] \\
    [--kind events|replenishments|all] [--before <cursor>]

Calls GET /buckets/:id/events?limit=&offset= and/or
GET /buckets/:id/replenishments?limit=&offset= (--kind selects which; the
default `all` calls both and interleaves them by timestamp, most-recent
first). --limit/--offset apply independently to each endpoint they're sent
to, not to the merged/interleaved output — with --kind all and a small
--limit you can see one stream but not the other if their timestamps don't
interleave evenly; narrow with --kind events or --kind replenishments to
page through just one.

To page the event log far back, use the cursor rather than --offset:
with --kind events, a full page ends with `(older events: --kind events
--before <cursor>)`; pass that cursor for the next page. A deep --offset
makes the server walk every event it skips; a cursor page costs what the
first page does. --before is refused with --kind all or replenishments.

Each event line is `<timestamp> event <event_type> actor=<actor>
details=<json>`; each replenishment line is `<timestamp> replenish
source=<source> amounts_added=<json>`. Subject to the tenant's
history-retention window, same caveat as `list`'s last-consumed and
`status` — a row older than the configured retention won't be there
even though it once happened.",

        "breakdown" => "\
breakdown — what a bucket consumed, grouped by one consume-metadata key:
spend per session, model or worktree.

  buckette-cli breakdown --bucket-id <id> --key <metadata key> [--dimension <d>] \\
    [--periods-back <n> | --window-days <n>] [--subtree true] [--limit <n>] [--format json]

Put the attribution in each consume's metadata (`consume --metadata
'{\"session\":\"s-42\",\"model\":\"opus\"}'`, or a commit's `commit --metadata
session=s-42,model=opus`), then read
it back with --key session. Any key works; nothing is declared first. Calls
GET /buckets/:id/consume-breakdown (read scope).

One line per value of the key: its number of consumes and the amounts
consumed per dimension. --dimension narrows every figure to that dimension
and ranks the values by it (else they are ranked by number of consumes).
Only the first --limit values are listed (default 50, at most 500); `other`
sums the rest, `unattributed` sums the consumes that did not carry the key
(or carried an object, array or null under it). --subtree true adds the
consumes of the buckets under this one.

The window is a period (--periods-back, 0 the open one, the default) or the
last --window-days days (1 to 366), not both (exit 1). It is read from the
event log, so it starts no earlier than the tenant's history-retention
cutoff (the `from` line says where); a period the bucket has no record of
prints `nothing read`. The read costs about half a second per 100 000
consumes in the window: ask for a period or a few days, not a year of a busy
bucket. --format json (or --json yes) prints buckette-core's answer on one
line. Exit 0 on an answer, 1 on a usage error, 2 on an API error (an unknown
bucket, a key without read scope, a bad window), 3 when no key resolves.
MCP: the tool `breakdown` takes the same arguments.",

        "claim-value" => "\
claim-value — value against spend: what the value recorded on claims says
about what was granted and what was refused, over a window.

  buckette-cli claim-value [--window-days <n>] [--bucket-id <id>] [--limit <n>] [--format json]

Calls GET /buckets/claim-value (read scope). Tenant-wide by default;
--bucket-id narrows to that bucket and the buckets under it (a pinned
bucket_id is not used here). --window-days is days back (default 7, 1 to
365, clamped to the tenant's history retention; the first line says what
decided the window). Four sections:

  claims per outcome   granted, partial, refused, expired, each with how
                       many carried no value (unvalued, never counted as 0)
  value per kind       each value kind summed per outcome
  amounts              per kind and dimension, what those claims consumed
                       and what fell short ((unvalued) for claims with no
                       value; a claim naming two kinds counts under both)
  most valuable refused or expired claims
                       the top --limit per kind (default 20, at most 200):
                       rank, outcome, the claim's whole value, its id, when,
                       its buckets and what fell short (nothing for an
                       expired claim, whose lines carry no amounts)

A claim is one request (a claim id, or a claim reservation's id); its
outcome is read from the lines it wrote in the window. A claim still
pending, or cancelled, is not counted. The id of a refused synchronous
claim is the one minted for its refusal lines and resolves nowhere.
--format json (or --json yes) prints buckette-core's answer on one line.
Exit 0 on an answer, 2 on an API error (an unknown bucket, a key without
read scope, a bad window), 3 when no key resolves.
MCP: the tool `claim-value` takes the same arguments.",

        "labels" => "\
labels — the labels in use (the buckette/labels metadata array), with how
many buckets carry each, most common first.

  buckette-cli labels [--q <text>] [--status active|frozen|depleted|archived] \\
    [--used-within-hours <h>] [--unused-for-hours <h>] \\
    [--with-parents true] [--with-descendants true] [--limit <n>] [--format json]

Calls GET /buckets/labels (read scope). The filters are GET /buckets's:
the labels counted are those of every bucket that listing would match, on
any page, plus the ancestors (--with-parents) or descendants
(--with-descendants) it would add. One line per label: the label and its
count. At most --limit labels (default 200, at most 1000); a last line says
when the least common were left out. --format json (or --json yes) prints
buckette-core's answer on one line. Exit 0 on an answer, 2 on an API error,
3 when no key resolves.
MCP: the tool `labels` takes the same arguments.",

        "periods" => "\
periods — the per-period ledger (what was credited, consumed, refused and
forfeited, period by period).

  buckette-cli periods --bucket-id <id> [--limit <n>] [--before <iso-time>] [--subtree true]
  buckette-cli periods --window-days <n> [--bucket-id <id>] [--dimension <d>] \\
    [--sort <figure>] [--limit <n>] [--include-open true|false]

The first form calls GET /buckets/:id/periods: the open period first, then
closed ones newest first, per dimension: opening, closing (closed only), low,
credited, consumed, shortfall, shortfall-unkeyed and discarded by cause
(carryover, overflow); on a MeteredOverage dimension also overage (the part
of consumed that went below zero) and forgiven (debt a reset wrote off), when
either is non-zero, and overrun (dpOverrun: used past the line by a commit,
recorded and never charged, so not a part of consumed; used = consumed +
overrun) when non-zero, per class too. The next page is printed as `more: --before <time>`.
Unspent = closing balance of a closed period, or opening - consumed on the
open one; allowance cut with no extra shortfall = opening - low. Shortfall is
exact (consumes sent with an idempotency key); shortfall-unkeyed is an upper
bound. The remainder of a bucket that expires outright is not recorded here.
--subtree true keeps the bucket's own periods and adds to each the flows of
every bucket under it: a scheduled period of theirs counts where it closed,
any other (a day) where it started. Balances have no subtree sum, so opening,
closing and low are left out; use it to size a parent whose children do the
consuming.

Consume classes: where a dimension has a consume class's figures, the line
ends with `classes: batch[consumed=.. shortfall=.. shortfall-unkeyed=..] ..
unclassed[..]`. A class's figures are parts of the dimension's consumed and
shortfall, not additions; unclassed is the remainder (consumes that named no
class, and reservation and claim-reservation commits). Nothing is printed
for a bucket that declares no class.

The second form (chosen by giving any of --window-days, --sort, --dimension,
--include-open) calls GET /buckets/periods: one row per bucket and dimension
over a window (default 7 days, clamped to history retention), with the
bucket's own figures and its subtree's. --sort ranks, largest first:
discarded (default), shortfall, low, consumed, credited, shortfall_unkeyed
and their subtree_ forms. Each own/subtree figure line is followed by its
per-class split when there is one. Here --bucket-id narrows only when given
explicitly, not when pinned in config.",

        "reservations" | "reserve" | "commit" | "release" | "cancel" | "refresh" | "grow" | "check" | "eta" => "\
reservations — hold an amount now, settle it with what was actually used.

  buckette-cli check --bucket-id <id> --amounts usd=5 [--class batch]
  buckette-cli eta   --bucket-id <id> --amounts usd=5 [--class batch]
  buckette-cli reserve --bucket-id <id> --amounts usd=5 [--class batch] \\
    [--expires-in <secs> | --expires-at <ISO-8601>] [--transaction-id <t>] \\
    [--mode strict|partial|wait|async] [--nonce <n>]
  buckette-cli refresh --bucket-id <id> --reservation-id <rid> \\
    --expires-in <secs> | --expires-at <ISO-8601>|none
  buckette-cli grow --bucket-id <id> --reservation-id <rid> --amounts usd=2 \\
    [--transaction-id <t>]                  (also: reservations grow ...)
  buckette-cli commit --bucket-id <id> --reservation-id <rid> \\
    [--amounts usd=3.2] [--metadata session=s1,model=opus] [--transfer-to <bucket>]
  buckette-cli release --bucket-id <id> --reservation-id <rid> \\
    [--outcome done [--metadata pr=https://...]]
  buckette-cli cancel --bucket-id <id> --reservation-id <rid>
  buckette-cli reservations --bucket-id <id> [--transaction-id <t>] \\
    [--status active|committed|cancelled|expired|released|all] \\
    [--api-key-id <key id>] [--metadata-filter feature:abc;team:x] \\
    [--limit <n> [--cursor <c>]] | [--reservation-id <rid>]

Every one takes --format json (or --json yes) to print buckette-core's
answer on one line instead of text, and the exit codes below either way.

Amounts are --amounts <dim>=<n>,<dim>=<n> (or a JSON object), or
--dimension <name> --amount <n> for one dimension.

check    POST /buckets/:id/check: would a strict consume succeed now?
         Consumes and logs nothing. Exit 0 if yes, 1 if it would be
         refused (the shortfall and an eta: line are printed).
eta      POST /buckets/:id/eta: when could it succeed, from the bucket's
         replenishment schedule (with --class, also the floor's release).
         `available now`, a lower bound (~2h 13m), never (reason) or
         unknown (reason). Always exit 0: it is an answer.
reserve  POST /buckets/:id/reservations: available drops by the hold, the
         balance does not. Prints the reservation id (rvId) the other
         commands take. --class holds as that consume class: its floor
         applies now, and the commit does not re-check it. Without an
         expiry the hold lasts until committed or released; with one, the
         scheduler releases it when it lapses, so a holder that dies does
         not keep it. A refusal (shortfall, or a class floor: `class
         protection:`) exits 1. --transaction-id is unique per tenant for
         seven days: a repeat is refused (exit 2) and holds nothing; if an
         earlier answer was lost, `reservations --transaction-id <t>`
         finds the hold.
refresh  POST .../reservations/:rid/refresh: replaces the expiry (absolute,
         not added to), --expires-at none clears it. Call it while the work
         runs, well inside the expiry.
grow     POST .../reservations/:rid/grow: adds --amounts to an active hold,
         checked like a strict reserve of them under the hold's class (its
         floor applies now). Refused: exit 1, the hold is unchanged. The
         expiry and a commit token minted at reserve stay as they were.
         --transaction-id (grqTransactionId) is unique per tenant: a repeat
         adds nothing. An older buckette-core has no such route (HTTP 404):
         reserve a second hold instead.
commit   POST .../reservations/:rid/commit: without --amounts the full hold
         is consumed; with them that much is, and the rest is released. 0
         for a dimension releases its whole part. Above the hold: only on a
         MeteredOverage dimension, checked like a consume of the part past
         the hold (down to the overage line, and the class floor); past
         the line the whole commit is refused (exit 2, insufficient_resources)
         and the hold stays, to commit again with less; unless the
         dimension has an overrun limit (dimension --overrun-limit): then
         the balance stops at the line and the rest, up to that limit, is
         printed as overrun: (recorded as used, never charged). Other
         dimensions refuse it (exit 2): consume the excess separately.
         --metadata (crqMetadata: JSON, or key=value pairs read as strings;
         at most 1 KiB) is written in the commit's bucket.consumed event,
         which `history` shows: say which session or model did the work.
release  with --outcome <label> (and/or --metadata): POST
         .../reservations/:rid/release, the hold is released, nothing is
         consumed, its status is released and the outcome and metadata are
         kept on it (bucket.reservation_released). What gives a slot back
         when the work is done. Without either: as cancel.
cancel   DELETE .../reservations/:rid: nothing is consumed, status
         cancelled (the work was dropped).
reservations  the bucket's holds, newest first: active by default,
         --status for the others (all: every status). Each shows the key
         that holds it (held by key:), and how it ended (outcome:,
         settlement metadata:). Every page is read unless --limit asks for
         one (then `more: --cursor <c>` names the next). --reservation-id
         reads one hold, whatever its status.

Exit 6: commit, release, refresh or grow found the reservation not active
(already committed or released, or expired and released by the
scheduler) or not found. Nothing was changed; do not retry. A settling
script treats it as \"already settled\" and checks `history` if it needs
to know which.

A pacer's loop: check or eta before starting, reserve the estimate with
an expiry, refresh while running, commit the actual amount with metadata
at the end (or cancel if the work was dropped). A slot-style bucket (one
unit per piece of concurrent work) ends with release --outcome instead
of commit, so the slot comes back.",

        "claim-reservation" | "claim-reservations" => "\
claim-reservation — hold across several buckets, then book what was used.

  buckette-cli claim-reservation create --targets <b1>:tokens=5000,<b2>:tokens=5000 \\
    [--strategy all-of|first-of [--pick in-order|most-available|round-robin]] \\
    [--mode strict|partial|wait|async] [--class <c>] [--transaction-id <t>] \\
    [--metadata job=j1] [--nonce <n> [--expires-in <secs> | --expires-at <ISO-8601>]]
  buckette-cli claim-reservation commit <crId> [--amounts <b1>:tokens=1234,<b2>:tokens=1234]
  buckette-cli claim-reservation release <crId>        (also: cancel)
  buckette-cli claim-reservation get <crId>
  buckette-cli claim-reservation [list] [--status active|committed|released|cancelled] \\
    [--bucket-id <id>] [--limit <n>] [--offset <n>]

(The word after the action is the claim reservation id; --claim-reservation-id
works too.)

create   POST /claim-reservations: holds every target (all-of), or one of
         them (first-of), as a reservation does on one bucket: available
         drops, the balance does not. Prints the id (crId) the other
         actions take, and each bucket's hold. A shortfall exits 1 and
         holds nothing. A target asked for more than its bucket can ever
         pay at once (its maximum; plus the credit line of a
         MeteredOverage dimension) is refused at once with --mode wait
         or async: 422 claim_never_fits (exit 2), with a line per bucket
         and dimension beyond reach, nothing held, queued or waited for
         (strict answers the shortfall, exit 1, as before). With --strategy first-of only when every target is. An active claim reservation is never released by a
         sweep (--expires-in/--expires-at bound only the commit token a
         --nonce asks for): keep the crId with the work and release what a
         dead worker left (list --status active).
commit   POST /claim-reservations/:id/commit. Without --amounts, everything
         held is booked (no body is sent). With --amounts, that much is
         booked per held bucket and the rest of every hold is released, in
         one transaction (ccqTargets). A held bucket or dimension --amounts
         leaves out is booked in full; 0 books nothing of it. Prints what
         was booked on each bucket (cgConsumed) and what remains.
         buckette-core checks the amounts (a held bucket at most once, a
         held dimension, not above the hold) and refuses anything else
         with 400 invalid_operation (exit 2) before writing anything: the
         reservation stays active, to commit again or release.
release  DELETE /claim-reservations/:id: nothing booked, every hold back.
get      one claim reservation, whatever its status.
list     the tenant's claim reservations (or one bucket's, --bucket-id).

--targets and --amounts take <bucket>:<dim>=<n> entries separated by
commas (one per bucket and dimension), a JSON object
{\"<bucket>\": {\"<dim>\": <n>}}, or a JSON array of
{\"ctBucketId\", \"ctAmounts\"} sent as written.

Every action takes --format json (or --json yes) for buckette-core's answer
on one line. Exit 6: commit or release found the claim reservation not
active (already committed or released) or not found; nothing was changed.
GET <host>/help/claims and docs/llm.md (\"Claim reservations\") are the
reference.",

        "pace" => "\
pace -- run a command (an agent CLI, a build) inside a hold on a bucket.

  buckette-cli pace --base-url <url> --api-key-file <file> --bucket-id <id> \\
    --amounts usd=2 [--class batch] [--usage-file <path>] [--top-up usd=2] \\
    [--max-top-ups 10] [--lease 300] [--wait 0] [--session <id>] \\
    [--metadata k=v,...] [--settle actuals|release] [--nest auto|detach] \\
    -- <command> [args...]

The target is never read from a config file or defaulted: --base-url,
--bucket-id and a key (--api-key-file, else --api-key, which other users of
the machine can see in the process list) are required, and a missing one
exits 3 before anything runs. Give each class its own key, limited to that
class and bucket (`delegate`), so the class cannot be mistyped.

1. Reserve --amounts as --class (rrvClass; its floor applies), expiring one
   --lease from now, transaction id pace:<host>:<session> (--session, else
   a fresh id). Refused: retry until --wait seconds have passed (default 0),
   then exit 75 having run nothing, with the shortfall and an eta: line.
2. Run the command. Its environment carries BUCKETTE_PACE_BASE_URL,
   BUCKETTE_PACE_BUCKET_ID, BUCKETTE_PACE_RESERVATION_ID (the first hold),
   BUCKETTE_PACE_TRANSACTION_ID, BUCKETTE_PACE_SESSION, BUCKETTE_PACE_CLASS,
   BUCKETTE_PACE_STARTED_AT (unix seconds, taken before the hold) and, with
   --usage-file, BUCKETTE_PACE_USAGE_FILE (a file left there by an earlier
   run is removed first, and that is said), and BUCKETTE_PACE_SOCKET (see
   Nested runs); never the key. Every lease/3 seconds the hold is
   refreshed.
3. With --usage-file and --top-up: whoever measures the run (a hook, a
   transcript reader) writes the running total there as a JSON object,
   {\"usd\": 1.42}. When any dimension reaches 80% of what is held, pace
   grows the hold by --top-up (grow, transaction id
   <transaction id>:top-up:<n>), at most --max-top-ups times (default 10).
   A buckette-core without grow (HTTP 404, an older release) gets a second
   hold instead, said once. A refused top-up is printed and the command
   keeps running: the excess is booked at the end.
4. When the command exits, the hold is settled from the usage file in one
   commit (crqMetadata: pace, session, host, parent, and --metadata): what
   was used, 0 for a held dimension that was not, and what was used past
   the hold on top (a MeteredOverage dimension takes it, measured as
   overage). Nothing used: released. When buckette-core refuses the part
   past the hold (past the overage line or the class floor above it, a
   dimension of another mode, an older release), the hold is committed and
   that part consumed in the class (idempotency key <transaction
   id>:excess), where a refusal is measured as the class's shortfall; so is
   a used dimension the hold does not have. A dimension with an overrun
   limit (dimension --overrun-limit, a buckette-core with overrun) takes
   the whole use in the one commit: what the line leaves is booked as
   overrun, printed, and nothing is consumed. Past that limit the core
   answers 409 with how much less to commit; pace reads the bucket, and
   when a refused dimension carries raOverrunLimit it commits once more
   with that much less and names the rest in the commit's metadata
   (pastOverrunLimit) instead of consuming it. Without raOverrunLimit (an
   older core, or the dimension did not opt in) it settles the old way. An older release that refuses
   a 0 gets the hold released and its use consumed the same way. No
   --usage-file, or one never written or unreadable: every hold is
   committed in full, and that is printed.
5. pace exits with the command's status (128+N when killed by signal N);
   2 when the command succeeded but settling failed. SIGTERM and SIGHUP go
   to the command; Ctrl-C reaches it from the terminal, and pace stays to
   settle. A pace killed outright leaves its holds to lapse at their expiry.

Nested runs. A pace that settles to actuals serves its books on a Unix
socket (a directory only its user can open), named to its command as
BUCKETTE_PACE_SOCKET. A pace started under it on the same --base-url and
--bucket-id draws on its hold instead of buckette-core's: the outer run
grants the amounts from the room in its holds (held, less its own use and
its other children's grants) and grows its hold for the rest, so the rule
is the same as a reserve in the outer run's class; refused, the inner run
exits 75 having run nothing. The inner run's top-ups go the same way. At
its exit it reports its use (its own and its nested runs') and the outer
run settles everything in its one commit (crqMetadata.nested lists each
inner run's use); an inner run that never reported counts at its grant,
and that is printed. An inner run on another bucket (a heavy-job slot)
holds on its own and says so. One whose --class differs from the outer
run's is refused (exit 1): its use would be booked in the outer class.
--nest detach holds on its own, in its own class, recording the outer
transaction id as `parent` in its commit metadata. A socket that cannot be
reached is an error (exit 2), never a hold of its own. --settle release
neither serves nor nests.

On Windows, only --settle release runs: there is no Unix socket there.

--settle release makes the hold a lease (a heavy-job slot): every hold is
released when the command exits and nothing is committed, so a slot
bucket's balance never moves; it takes no --usage-file or --top-up.

Everything pace says goes to stderr, prefixed `buckette pace:`.",

        "report-time" => "\
report-time -- run a command, then record how long it took on a bucket.

  buckette-cli report-time --bucket-id <id> [--dimension seconds] \\
    [--label <text>] [--class <class>] [--require-report] \\
    [--base-url <url>] [--api-key-file <file>] -- <command> [args...]

Runs the command as it is given (no shell), on this terminal's stdin, stdout
and stderr, measures its wall time, and consumes that many seconds (to the
millisecond) from --dimension, `seconds` unless given. Exits with the
command's own status. What report-time says is one line on stderr, prefixed
`buckette report-time:`.

Make the bucket with a dimension in reporting mode, which measures and never
refuses (its balance goes down from 0):

  buckette-cli create --title \"CI time\" --amounts seconds=0 --unit s \\
    --mode reporting --max none
  buckette-cli report-time --bucket-id <id> --label tests -- make test
  buckette-cli breakdown --bucket-id <id> --key command

On a dimension with a limit (locking mode, or metered-overage with an
overage line) buckette-core refuses a time larger than what is left, and
then none of it is recorded: the line says by how much it was short, and the
bucket counts a shortfall. To hold a budget before the command runs, and not
run it when there is none, use `pace`.

Recorded with the time (crMetadata): `command` (--label, else the program's
file name; never its arguments, which may hold a secret), `exit_status`,
`signal` when one ended it, `host`, and, in GitHub Actions, GitLab CI,
CircleCI, Buildkite and Jenkins, `ci`, `ci_run` and `ci_job`. `breakdown
--key` groups by any of them.

Before the command runs: the key, the base URL, the bucket id and the
options are checked, without calling buckette-core, and a mistake exits 1
(3 for a missing or unreadable key) having run nothing. They come from the
flags, else from a saved config, like consume's; a flag given with an empty
value (a CI variable that is not set) is refused. --api-key-file reads the
key from a file; --api-key also works, but other users of the machine can
see it in the process list. The key needs the consume scope: a consume-only
key may not send metadata, and is refused.

A failed report never changes the exit status, unless --require-report is
given: then it exits 2 where the command succeeded (a command that failed
keeps its own status). A dimension the bucket does not have counts as a
failed report: buckette-core writes the time in the bucket's history and in
no balance. A report with no answer, a 5xx or a 429 is sent again with the
same idempotency key, so the time is never counted twice; after 15 seconds
in all it is given up. When an answer was lost, the line says that it is not
known whether the time was recorded.

A command ended by signal N is recorded, and the exit status is 128+N.
Ctrl-C, SIGINT, SIGQUIT, SIGTERM and SIGHUP reach the command, and
report-time stays to record the time; killed with SIGKILL, it records
nothing. On Windows, Ctrl-C and Ctrl-Break do the same. On macOS, a SIGINT
or SIGQUIT sent by a process to report-time alone, while it runs in a
terminal's foreground, is taken as typed there and not passed on (SIGTERM
is). A command that cannot be started exits 127 (not found) or 126 (not
executable), and nothing is recorded. On Windows, name a script with its
extension: `-- npm.cmd test`, not `-- npm test`.",

        "class-floors" => "\
class-floors — suggested floors for consume classes, from what the closed
periods of the ledger show, with a replay of the floors against that history.

  buckette-cli class-floors --bucket-id <id> [--order a,b,c] [--periods <n>] \\
    [--coverage <50..100>] [--dimension <d>] [--apply yes --confirm <id>]

Calls GET /buckets/:id/class-floor-suggestion (read scope). --order lists the
classes from highest utility to lowest (optional when the declared floors
already rank them, otherwise the API answers order_required); --periods is
how many closed periods to read (default 8, at most 52); --coverage is the
percentile of the higher classes' per-period demand that the floor protects
(default 90). Per dimension and class it prints the suggested floor (null for
the top class), the current one, the higher classes' demand per period, and
the replay: refused_by_floor and shortfall_avoided next to the ledger's
actual figures. Then the proposed_class_config and the assumptions: the
ledger has totals per period, not timing, so the replay assumes demand is
spread evenly. Protection is statistical, not a guarantee.

Nothing is set by default. --apply yes PUTs the proposed_class_config to
/buckets/:id/class-config, replacing the bucket's class configuration, and
only together with --confirm <bucket-id> repeating the id; without --confirm
it prints what to run. The MCP tool never applies.",

        "replenishment-dry-run" => "\
replenishment-dry-run — what a replenishment policy would have done with the
demand the ledger recorded, for one dimension; usually the way to put a
Reporting dimension on a budget.

  buckette-cli replenishment-dry-run --bucket-id <id> --dimension <d> \\
    [--period day|week|month|schedule] [--coverage <50..100>] [--periods <n>] \\
    [--amount <a> --cap <c> --carryover none|unlimited] [--uncensored-only yes] \\
    [--subtree yes] [--apply reset|carry_over|custom --confirm <id>]

Calls GET /buckets/:id/replenishment-dry-run (read scope). --period is the
grain (default: the coarsest with three complete periods); --coverage is the
percentile of per-period demand the policy covers (default 100: refuse none
of the record); --periods is how many closed ledger rows to read (default
120, at most 400). --amount, --cap and --carryover together add a custom
policy. --uncensored-only drops periods whose mode was not reporting;
--subtree adds the demand of every live bucket under this one.

It prints the demand series (oldest first), the demand at the coverage and,
per proposal (reset, carry_over, custom), the policy, its replay over the
record (start, supplied, served, refused, discarded, left) and whether its
switch is ready or blocked (switch_blocked says why, for instance a bucket
whose existing carry-over rule only fits the other proposal).

Nothing is set by default. --apply <rule> sends that proposal's switch, in
order: PATCH /buckets/:id (the dimension's limit and mode) then PUT
/buckets/:id/replenish-config (replacing the bucket's replenishment
configuration), and only together with --confirm <bucket-id> repeating the
id; without --confirm it prints what to run. A rule with no switch is
refused with its switch_blocked reason. The two calls are not one
transaction: if the second fails, the first has already been applied. The
MCP tool never applies.",

        "consume" => "\
consume — consume an amount from one dimension of one bucket.

  buckette-cli consume --bucket-id <id> --dimension <name> --amount <n> \\
    [--metadata '<json>'] [--mode strict|partial|wait|async] [--nonce <n>] \\
    [--class <class>]

--class names the consume class (crClass), whose floor then applies;
omitted, core uses the key's one class or the bucket's default class.

Calls POST /buckets/:id/consume. --mode selects buckette-core's ConsumeMode
and defaults to strict:

  strict   the request is atomic against current availability — either the
           full amount is taken in one step, or nothing is and you get a
           shortfall, never a partial deduction. (default)
  partial  consume up to what's available in each dimension independently;
           never fails/shortfalls.
  wait     behaves like strict, but polls server-side for up to --timeout
           <secs> before giving up. Requires --timeout.
  async    behaves like strict for the initial attempt; on shortfall,
           registers a pending intent instead of failing outright, expiring
           after --async-timeout <secs> (required). --auto-consume
           true|false (default true) controls whether the scheduler deducts
           automatically once satisfiable (true) or just fires
           bucket.resources_available and leaves the follow-up consume to
           the caller (false) — AsyncConfig's acAutoConsume.
           --callback-url <url> adds a callback for this one call
           (acCallbackUrl): buckette-core POSTs to it once, when the
           pending intent resolves (fulfilled, notified or expired), on
           top of the tenant's standing webhook subscriptions.
           --callback-secret <s> signs it (X-Buckette-Signature, HMAC-SHA256
           of the body) and --callback-metadata '<json>' is echoed on it.
           The URL's host must be on the tenant's callback allowlist (PUT
           /callback-allowlist) and covered by a verified destination (POST
           /destinations); otherwise buckette-core refuses the whole call
           and nothing is queued. The callback flags are refused without
           --mode async. reserve and claim-reservation create take them
           the same way.

That atomicity is per-request, not a guarantee the balance stays
non-negative in every bucket configuration — whether a dimension can go
negative depends on that bucket's own setup on the server side, not on
this CLI. Prints the outcome: success (with what was consumed/remains),
shortfall, or pending (async queued, or a wait that timed out with a
shortfall still outstanding). A success that took a metered-overage dimension
below zero also prints `overage:`, the part of the consume past zero; a
commit that booked overrun prints `overrun:` (used past the line, recorded
and never charged).

On a shortfall, \"available\" does NOT mean the bucket's current balance
— it means \"the requested amounts for the *other* requested dimensions
that would have been fully satisfied\", so a multi-dimension request's
response shows the whole picture in one round trip. For a single-dimension
request (the common case) there's no other dimension to report, so
available is always {} even when the bucket holds a nonzero balance —
that's expected, not an empty/zero bucket. Run `status` for the actual
current balance of the dimension that was short.

Consuming the last unit auto-transitions the bucket to Depleted (see the
status-lifecycle topic) — the next consume attempt then fails with
422 depleted (older servers: bucket_not_active) rather than another shortfall.

--metadata is attached as the request's crMetadata (arbitrary JSON) — this
CLI echoes back what it sent since buckette-core does not return crMetadata
on any ConsumeOutcome variant; there is nothing to \"get\" from the server
side afterward, only bucket-level metadata (see the metadata command) is
persisted and re-fetchable.

--nonce <n> asks for a signed receipt under that nonce (sent as crNonce):
a success then prints `receipt: <token>`, which `verify-receipt` checks
(see the receipts topic). A queued async consume gets its receipt in the
bucket.consumed event instead.",

        "metadata" => "\
metadata — view, merge into, or replace a bucket's metadata JSON.

  buckette-cli metadata get --bucket-id <id>
  buckette-cli metadata merge --bucket-id <id> --metadata '<json object>'
  buckette-cli metadata set --bucket-id <id> --metadata '<json>'

`get` calls GET /buckets/:id and prints its bucketMetadata field (null if
unset). `set` calls PATCH /buckets/:id with --metadata (must be valid
JSON) as the new bucketMetadata, replacing it wholesale — there is no
merge/patch-in-place at the field level, so `set` with a partial object
drops whatever keys aren't included. Prints the metadata as stored after
the update, straight from the PATCH response.

To change one key, use `merge`: it calls PATCH /buckets/:id/metadata with
--metadata (a JSON object) as an RFC 7396 merge patch, atomically on the
server. Keys in the patch are set, keys set to null are deleted, nested
objects merge, arrays replace, other keys are untouched. Writing a
`buckette/<name>` key also sends `\"budgetz/<name>\": null`, so a bucket
stored under the old spelling is migrated rather than left with both.
Against a core older than that route (404/405), `merge` falls back to
reading the metadata, merging on the client and replacing it through
`set`'s route: same result, but not atomic, so a concurrent writer between
the read and the write is overwritten. Prints the resulting metadata.

--metadata null is rejected by this CLI rather than sent — buckette-core's
PATCH treats a null pbrMetadata as \"leave unchanged\" (the same
leave-alone-if-null convention its other optional PATCH fields use), so
sending it would silently do nothing while looking like it succeeded.
Pass --metadata '{}' to actually clear a bucket's metadata to empty.",

        "limits" => "\
limits — view or set a dimension's raMaximum cap.

  buckette-cli limits get --bucket-id <id>
  buckette-cli limits set --bucket-id <id> --dimension <name> --max <n>
  buckette-cli limits set --bucket-id <id> --dimension <name> --clear

`get` calls GET /buckets/:id and prints every dimension's current raMaximum
(null means uncapped). `set` calls PATCH /buckets/:id with pbrResourceLimits
scoped to just --dimension — other dimensions' caps are left untouched.
--max sets the cap; --clear removes it (raMaximum becomes null, i.e.
uncapped) — pass exactly one of the two. The dimension must already exist
on the bucket; the server rejects an unknown dimension name.",

        "dimension" => "\
dimension — add a new dimension to an existing bucket, flip an existing
dimension's mode, or set a MeteredOverage dimension's overage line and
overrun limit.

  buckette-cli dimension add --bucket-id <id> --dimension <name> --unit <label> \\
    [--current <n>] [--max <n>] [--mode locking|reporting|metered-overage] \\
    [--overage-limit <n>|none] [--overrun-limit <n>]
  buckette-cli dimension mode --bucket-id <id> --dimension <name> \\
    --mode locking|reporting|metered-overage [--overage-limit <n>|none] \\
    [--overrun-limit <n>|none] [--reset-current <n>] [--confirm-demote true]
  buckette-cli dimension line --bucket-id <id> --dimension <name> \\
    [--overage-limit <n>|none] [--overrun-limit <n>|none]

Three modes. locking: consumption is refused at zero. reporting: never
refused, the balance may go negative, nothing is gated. metered-overage:
gated like locking, but at minus the overage line rather than at zero, so
consumption may take the balance below zero down to the line; the part of
each consume below zero is the overage (shown by `consume`, `status` and
`periods`). --overage-limit none means no line: never refused, every unit
past zero is overage. Prefer a line; an unbounded one is allowed.

--overrun-limit (raOverrunLimit, metered-overage only, opt-in) is the most
one commit of a hold may book as overrun past the line instead of being
refused: the balance is charged down to the line and stops there, and the
rest of what the commit names, up to the limit, is recorded as used but
never charged (`commit` prints it as overrun:, `status` and `periods` show
it beside overage). Without one, a commit past the line is refused whole.

`add` calls PATCH /buckets/:id with pbrAddDimensions. --current defaults to
0, --max to uncapped, --mode to locking. A name already on the bucket is
rejected, never overwritten (use `limits set` to change an existing
dimension's cap). Adding a positive locking dimension to a depleted bucket
makes it active again.

`mode` calls PATCH /buckets/:id with pbrDimensionMode. Promoting to locking
is rejected if raCurrent is negative or exceeds raMaximum, unless
--reset-current gives the (non-negative) balance to start from; a healthy
balance needs no --reset-current, and passing one anyway is rejected as
unneeded. Demoting to reporting is rejected unless --confirm-demote true is
passed, since that direction silently stops the dimension from gating
consumption rather than risking bad data. Flipping to metered-overage takes
--overage-limit for the line and --overrun-limit for the overrun limit
(dmcOverrunLimit; left out, a dimension that already had either keeps it;
none removes it).

`line` calls PATCH /buckets/:id with pbrOverageLimits for --overage-limit
and pbrOverrunLimits for --overrun-limit, one or both: a number sets it,
none removes it. The dimension must already be metered-overage.

Both actions need an admin-scoped key, and neither cascades: existing child
buckets are not changed.",

        "replenish-schedule" => "\
replenish-schedule — set or remove a bucket's automatic replenishment policy.

  buckette-cli replenish-schedule set --bucket-id <id> \\
    --amounts '{\"tokens\":100}' \\
    [--interval-secs <n> | --every <n><s|m|h|d|w> --from <rfc3339> |
     --daily-at HH:MM [--zone <Z>] | --weekly <weekday>@HH:MM --zone <Z> |
     --monthly <1..31|last>@HH:MM --zone <Z>] \\
    [--carryover none|limited|unlimited] [--carryover-max '<json>'] \\
    [--overflow discard|reject] [--envelope subtree|children|off] \\
    [--reset-dimensions <dim>[,<dim>...]]
  buckette-cli replenish-schedule delete --bucket-id <id>

`set` calls PUT /buckets/:id/replenish-config, replacing the bucket's whole
ReplenishConfig — this is not a per-field patch, so a `set`
omitting a previously-configured option resets it to that option's default
rather than leaving it alone. --amounts is required (per-dimension amount
added on each firing). Give at most one schedule, or none for \"no automatic
firing, replenish only via the explicit `POST .../replenish` endpoint\":
  --interval-secs <n>  every n seconds, counted from the pass that last fired
  --every 6h --from 2026-10-12T00:00:00Z  on a grid of fixed steps (s, m, h,
                       d, w) from the anchor; a day is 86400 s whatever a
                       local clock does; the step is at least 30 s
  --daily-at 09:00     every day at 09:00 UTC; with --zone Europe/Paris, at
                       09:00 local time there
  --weekly mon@09:00 --zone UTC        every Monday (mon, tue, ... or the
                       whole name)
  --monthly 1@00:00 --zone UTC         every month on the 1st; a day the
                       month lacks fires on its last day; `last` says so
--zone is UTC or an IANA name and is required with --weekly and --monthly.
After a set with a schedule, the command reads the configuration back and
prints core's reading of it (`schedule: every month on the 1st at 00:00
UTC`) and the next run. --carryover controls what
happens to the existing balance before adding (default unlimited: keep it
in full); --carryover-max only matters with --carryover limited.
--overflow controls what happens if replenishing would exceed a dimension's
raMaximum cap (default discard: clamp at the cap; reject: skip that firing
entirely). --envelope turns on the tree envelope (rcEnvelope, default off):
each scheduled refill is net of what the bucket's live descendants still
hold, so a parent with a 1M allowance whose children still hold 300k gets
700k and the tree totals 1M. subtree counts every live descendant (the one
to use), children only the direct children; it needs a schedule, and a
manual `POST .../replenish` ignores it. The `bucket.replenished` event says
what was held and withheld. --reset-dimensions calls (comma-separated,
rcResetDimensions, default none) names dimensions that start from zero at
every scheduled run, catch-up included, whatever --carryover says: a
Reporting meter cleared each period next to a balance that carries over. A
listed dimension --amounts does not name is set to 0. A manual `POST
.../replenish` resets none of them. `delete` calls DELETE /buckets/:id/replenish-config, which
returns no body — this CLI does not attempt to print one.",

        "threshold" => "\
threshold — set or remove per-dimension balance-warning levels.

  buckette-cli threshold set --bucket-id <id> --dimension <name> \\
    [--warning-abs <n> | --warning-pct <n>] \\
    [--critical-abs <n> | --critical-pct <n>]
  buckette-cli threshold delete --bucket-id <id>

The server's PUT /buckets/:id/threshold-config replaces the bucket's entire
ThresholdConfig (a map of every monitored dimension to its own warning/
critical levels), not just one dimension — so `set` here first GETs the
bucket's current config and merges this dimension's entry in, rather than
wiping every other dimension's thresholds. Give at most one of
--warning-abs / --warning-pct (a fixed amount vs. a 0-100 percent of the
dimension's raMaximum — percent levels never fire on an uncapped
dimension), same for the --critical pair; omitting both for a level clears
just that level. `delete` has no per-dimension form on the server side —
it clears every dimension's thresholds on the bucket at once.",

        "replenish" => "\
replenish — credit a bucket now, by hand or from a payment.

  buckette-cli replenish <bucket-id> --amounts tokens=100,requests=5 \\
    [--source stripe] [--transaction-id ch_123] [--metadata invoice=42] \\
    [--keep-balance false]
  buckette-cli replenish --bucket-id <id> --dimension tokens --amount 100

POST /buckets/:id/replenish. The amounts are ADDED to what the bucket
holds, whatever its carryover policy says (the CLI sends repKeepBalance:
true, as the Console does); only the overflow policy at raMaximum can turn
part of it away (OverflowDiscard keeps what fits, OverflowReject adds
nothing to that dimension).

--keep-balance false leaves repKeepBalance out, and the top-up then
follows the bucket's rcCarryover, the API's default: under CarryoverNone
the balance becomes the amount and what the bucket held is discarded;
under CarryoverLimited it is first cut to rcCarryoverMax. Ask for it only
when that is what you mean, such as resetting an allowance by hand.

--amounts takes <dim>=<n>,... or a JSON object, every amount above 0 (or
--dimension with --amount). buckette-core ignores a dimension the bucket
does not have and still answers 200, so the command names it and exits 2,
whatever the other dimensions got.
--source is repSource, what kind of thing credited the bucket (default
buckette-cli). --transaction-id makes the credit idempotent: a repeat of
an id already applied adds nothing and says so. --metadata (JSON or
key=value,...) is kept on the bucket.replenished event. Needs a key with
the refill scope. An archived bucket is refused; a depleted one becomes
active again once a dimension is off its floor. The schedule is not moved:
the next scheduled run is the one already set (replenish-schedule).

Prints what was added, the balance after, and anything discarded (by
cause) or forgiven. --format json (or --json yes) prints buckette-core's
answer on one line. GET <host>/help/replenishment is the reference.",

        "topup" | "topups" => "\
topup — top a bucket up automatically from another bucket when it runs low.

  buckette-cli topup set --bucket-id <id> --source-bucket-id <source> \\
    --trigger tokens=100,requests=10% --dose tokens=500,requests=5 \\
    [--cap tokens=5000 --cap-period-secs 86400] [--class <c>|none]
  buckette-cli topup [get] --bucket-id <id>
  buckette-cli topup remove --bucket-id <id>

(`topup get <id>` works too: the word after the action is the bucket.)

The policy lives on the bucket that receives. At each buckette-core
scheduler tick (every 30 s), when one of its --trigger dimensions'
available balance (current minus reserved) is at or below its level, the
dose moves to it from the source, as a Strict transfer: never below the
source's class floors, never into overage, all of the dose or nothing,
and lowered to the room under the bucket's maximum and to what is left
of the cap. A split child is capped at its allocation unless split with
--child-limit-mode inherit, so raise its maximum or it will not grow. One
top-up per tick at most: size the level and the dose for 30 s of spend.

--trigger takes <dim>=<n> (an amount) or <dim>=<n>% (above 0 and at most
100, of the dimension's maximum, which it must then have), comma-separated;
any one dimension at its level is enough. --dose is what one top-up moves,
<dim>=<n>,... with every amount above 0 and every dimension on both
buckets. --cap with --cap-period-secs (60 to a year) bounds what top-ups
move per period. --class is the consume class the moves are made as on
the source (one the source declares; its floors protect the source).
--trigger, --dose and --cap also take a JSON object.

`set` replaces the whole policy (PUT /buckets/:id/topup-config) and starts
its bookkeeping again: every `set` names the source, trigger and dose.
`get` prints the policy and its state: top-ups made since it was set, the
last one, what moved in the cap's period, and since when the source has
been unable to pay (that shortfall is booked once on the source as
bucket.transfer_shortfall, not on every tick). `remove` stops it (DELETE,
also fine when there is none). set and remove need an admin key, get a
read key. When the policy can no longer run (the source deleted or
archived, a dimension gone, the class no longer declared) buckette-core
removes it and records bucket.topup_removed on the bucket. Refusals
(invalid_topup_config, topup_cycle when the source tops itself up from
this bucket, unknown_class, 404 for a bucket outside the key's scope) are
printed as buckette-core gives them; a flag that does not parse is refused
here, before any request.

Every action takes --format json (or --json yes) for buckette-core's
answer on one line. GET <host>/help/topups is the reference.",

        "webhooks" | "webhook" => "\
webhooks — the tenant's webhooks: list them, make one, change one.

  buckette-cli webhooks [list]
  buckette-cli webhooks create --url https://... [--name <text>] \\
    [--events bucket.depleted,bucket.overage] [--secret-file <path>]
  buckette-cli webhooks edit <webhook-id> [--name <text> | --clear-name] \\
    [--events a,b | --all-events]

All three need an admin key. A name is for you and your team: it is shown
here and in the Console, and is never sent to the receiver.

--events is the whole list, not an addition to it. Without it, create asks
for every event about a bucket, which is what --all-events says on edit; the
two events about the tenant itself (tenant.rate_limited and
tenant.rate_limit_cleared) are sent only to a webhook that names them. GET
<host>/help/events lists every name. A name buckette-core does not know is
accepted and never fires.

`edit` (PATCH /webhooks/:id) keeps the id, address, secret, metadata, state
and delivery log, and leaves alone what no flag names. The new list counts at
once; a retry still queued for an event taken off it is not sent. To disable,
enable or delete a webhook, or to test it, use the Console or the API.

create is refused unless the address's host is on the callback allowlist and
the address is a verified destination (GET <host>/help/webhook-validation).
--format json prints buckette-core's answer on one line. MCP: the tool
`webhooks` takes the same arguments, without --secret-file.",

        "depletion-warning" | "depletion" => "\
depletion-warning — be warned when spending runs a bucket out before its next refill.

  buckette-cli depletion-warning set --bucket-id <id> \\
    (--margin-seconds 300 | --margin-share 0.1) [--window-seconds 600]
  buckette-cli depletion-warning [get] --bucket-id <id>
  buckette-cli depletion-warning remove --bucket-id <id>

(`depletion-warning get <id>` works too: the word after the action is the
bucket.)

At each buckette-core scheduler tick (every 30 s), the bucket's consumption
over a trailing window is divided by the window, per dimension, and carried
forward from what the dimension has available now (current minus reserved).
When that runs it out more than the margin before the next scheduled
replenishment, one bucket.depletion_projected webhook is sent, once per run.
Example: 100 units refilled every hour and spent at 2 a minute run out
after 50 minutes, 10 minutes early, so a 300 s margin warns.

--margin-seconds is 0 to 31622400 (366 days); --margin-share is a share of
the period ending at the next refill, at least 0 and below 1; give exactly
one. --window-seconds (60 to 2678400) is the window the rate is measured
over; without it, a tenth of the period, at least 300 s.

`set` replaces the setting (PUT /buckets/:id/depletion-warning) and forgets
which run was warned about. `get` prints the setting and the projection as
it stands: the next refill, then per dimension spent in the window what is
available, what was consumed, the rate, when it empties and how long before
the refill, with [short] on each dimension that would warn; and the run a
warning was last sent for. The projection is none for a bucket with no
replenishment schedule (the setting waits for one). `remove` stops it
(DELETE, also fine when there is none). set and remove need an admin key,
get a read key. Refusals (invalid_depletion_warning, 422 for an archived
bucket, 404 for a bucket outside the key's scope or, on get, with no
setting) are printed as buckette-core gives them; a flag out of bounds is
refused here, before any request.

Every action takes --format json (or --json yes) for buckette-core's
answer on one line. GET <host>/help/depletion-warning is the reference.",

        "pacing-curve" | "pacing" => "\
pacing-curve — the shape of a bucket's replenishment period.

  buckette-cli pacing-curve [get] --bucket-id <id>
  buckette-cli pacing-curve set --bucket-id <id> --shape sigmoid \\
    [--midpoint 0.5] [--steepness 10]
  buckette-cli pacing-curve set --bucket-id <id> --shape front-loaded [--exponent 2]
  buckette-cli pacing-curve remove --bucket-id <id>

(`pacing-curve get <id>` works too: the word after the action is the
bucket.)

The curve says how much of the period's allowance should be spent by each
instant of the period. Without one it is linear: an even pace. The Console's
pacing views (ahead of or behind the curve, the projection) and the
projected-depletion warning follow it.

  linear        an even pace (set it to go back to no curve)
  sigmoid       slow, fastest at --midpoint (0.05 to 0.95, default 0.5),
                then slow; --steepness (1 to 40, default 10) is how
                concentrated the spending is around the midpoint
  front-loaded  spends early; --exponent above 1 and at most 8 (default 2:
                75 % spent at mid-period)
  back-loaded   spends late; --exponent as above (25 % at mid-period)

A parameter left out takes its default; one out of its range, or given for
a shape that does not take it, is refused here, before any request.

The curve lives in the bucket's replenish config, so `set` needs a schedule
first (409 no_replenish_config otherwise: see replenish-schedule), and
`replenish-schedule set` leaves the curve as it is. `get` prints the curve
with every parameter filled in, or linear when none is set; `status` prints
it too when one is set. `remove` goes back to linear (DELETE, also fine when
there is none). set and remove need a refill key, get a read key. Other
refusals (invalid_pacing_curve, 422 for an archived bucket, 404 for a bucket
outside the key's scope) are printed as buckette-core gives them.

Every action takes --format json (or --json yes) for buckette-core's
answer on one line. GET <host>/help/pacing-curves is the reference.",

        "split" => "\
split — allocate part of a bucket into a new child bucket.

  buckette-cli split --bucket-id <id> --allocation '{\"tokens\":50}' \\
    [--metadata '<json>'] [--expires-at <iso8601>] \\
    [--child-limit-mode cap|inherit] [--shrink-parent-max]

Calls POST /buckets/:id/split (SplitRequest). --allocation is the
per-dimension amount moved from the parent's balance into the new child —
same JSON shape as consume's --dimension/--amount, but multi-dimension in
one call. --child-limit-mode: `cap` gives the child a raMaximum equal to
exactly what it was allocated (CapAtAllocation); `inherit` (default) gives
it the parent's own raMaximum for that dimension (InheritParentMax).
--shrink-parent-max additionally lowers the parent's raMaximum by the
allocated amount for each dimension (floored at the parent's post-split
balance) — independent of --child-limit-mode. Prints the new child's id and
the parent's post-split balance.

Give every child a title: --metadata '{\"buckette/bucket-title\":\"<what it is for>\"}'
(required by convention; ideally also \"buckette/labels\": [\"k:v\"]). A bucket
without one shows as a bare id in the Console.",

        "create" => "\
create — create a bucket: a new top-level bucket, or a child of one.

  buckette-cli create --title \"<what it is for>\" --amounts tokens=100000 \\
    [--unit tok | --unit tokens=tok,usd=EUR] [--max <n>|none] \\
    [--mode locking|reporting|metered-overage [--overage-limit <n>|none] \\
      [--overrun-limit <n>]] [--labels a,b] [--description \"...\"] [--metadata '<json>'] \\
    [--parent-id <id>] [--expires-at <iso8601>] [--idempotency-key <k>]

  buckette-cli create --title \"...\" --dimension tokens --amount 100000
  buckette-cli create --title \"...\" --resources '{\"tokens\": {\"raCurrent\": 100,
    \"raMaximum\": 1000, \"raUnit\": \"tok\", \"raMode\": \"Locking\"}}'

Calls POST /buckets (cbrResources, cbrMetadata, cbrParentId, ...). Each
dimension starts at its amount and is capped at it (raMaximum) unless
--max says otherwise (--max <n> with one dimension, --max none for
uncapped); its unit label defaults to its name; --mode applies to every
dimension (locking by default). For anything else (a different maximum
per dimension, mixed modes) pass the whole cbrResources object with
--resources instead; raReserved defaults to 0 and raUnit to the name.

--title is required (buckette/bucket-title): a bucket without one shows as
a bare id in the Console. --labels and --description write
buckette/labels and buckette/description; --metadata adds other keys.

Without --parent-id the bucket is top-level, which needs a tenant-wide
admin key (a key scoped to a subtree gets 403 forbidden). With
--parent-id it is created under that bucket, with its own resources (it
takes nothing from the parent: to carve a child out of a parent's
balance, use split). A bucket pinned in the config is never used as the
parent. Prints the new bucket's id on the first line (`created bucket
<id> (<status>)`); --json prints buckette-core's answer instead. Pin it
with `config pin --bucket-id <id>` to make it the default bucket.",

        "delegate" => "\
delegate — mint a new API key, optionally confined to one bucket's subtree.

  buckette-cli delegate --name <label> --scopes read,consume \\
    [--bucket-id <id>] [--expires-at <iso8601> | --expires-in-minutes <n>] \\
    [--rate-limit-rpm <n>] [--rate-limit-burst <n>] \\
    [--link-url <https://...> [--link-label <text>]]

Calls POST /api-keys. --scopes is comma-separated from: read, consume,
refill, admin, bid (ScopeBid: an auction participant's scope, see the
auctions topic). --bucket-id (falling back to whatever bucket-id this CLI has
pinned, same as every other command) confines the new key to that bucket's
own subtree (`--bucket-id a,b` for several roots: a funded auction's
bidder reaches the auctioned bucket and its payer) — requires the *calling* key to already carry ScopeAdmin, no
new server-side auth logic beyond what /api-keys already enforces. Omit
--bucket-id for a tenant-wide key (only a caller with an unscoped key may
do this). Prints the new key's id and its plaintext key exactly once —
buckette-core stores only a SHA-256 hash, so this is the only time it is
ever shown; store it immediately. --link-url (an http:// or https://
address) and --link-label set the key's buckette/link-url and
buckette/link-label metadata: the Console links the key's row to that page,
such as the dashboard of the robot or service the key is for.",

        "auctions" | "auction" | "bid" | "bids" => "\
auctions — sell a bucket's resources by the unit, or the bucket itself,
to the highest bidders.

  buckette-cli auction set --bucket-id <id> --unit tokens=1000,requests=10 \\
    --interval-secs 300 --price-unit points [--lot available|<n>] \\
    [--reserve-price <p>|none] [--pricing uniform|pay_as_bid] \\
    [--funding unfunded|funded] [--award-expires-in <secs>] \\
    [--key-scopes consume,read] [--class <c>|none] [--config '<json>']
  buckette-cli auction set --bucket-id <id> --kind bucket \\
    --closes-at <iso8601> | --closes-in <secs> \\
    --award-expires-at <iso8601> --price-unit points \\
    [--reserve-price <p>|none] [--pricing uniform|pay_as_bid] \\
    [--funding unfunded|funded] [--key-scopes consume,read]
  buckette-cli auction [get] --bucket-id <id>
  buckette-cli auction bids --bucket-id <id> [--status standing] [--limit n --offset n]
  buckette-cli auction rounds --bucket-id <id> [--round-id <rid>] [--limit n --offset n]
  buckette-cli auction remove --bucket-id <id>

  buckette-cli bid place --bucket-id <auctioned> [--units 40] --price 7 \\
    [--min-units <n>] [--expires-in <secs> | --expires-at <iso8601>] \\
    [--payer-bucket-id <id>] [--metadata k=v,...] \\
    [--callback-url <url> [--callback-secret s] [--callback-metadata '<json>']]
  buckette-cli bid [list] [--status standing|filled|cancelled|expired] \\
    [--bucket-id <auctioned>] [--limit n --offset n]
  buckette-cli bid get --bid-id <id>
  buckette-cli bid change --bid-id <id> [--price p] [--units total] [--min-units n]
  buckette-cli bid cancel --bid-id <id>
  buckette-cli bid key --bid-id <id>

The owner of a bucket (a key with ScopeAdmin on it) opens a quantity
auction: at each round, on the schedule, the whole units the bucket can
supply (or --lot units, if fewer) go to the standing bids, highest price
per unit first. Each winner gets a child bucket split off the auctioned
one (units x unit), expiring --award-expires-in seconds after the round,
and collects a key on it once with `bid key`. --pricing uniform (the
default): every winner pays the round's lowest winning price; pay_as_bid:
each pays its own. --funding unfunded (the default): the price is a number
that is compared and recorded, nothing is spent; funded: every bid names
--payer-bucket-id, a bucket of the bidder's carrying a dimension named
--price-unit, where price x units is held (the escrow, a reservation) and
what a round says is owed is spent.

`auction set` lays the flags given over --config, and both over the
auction's current configuration, so `auction set --reserve-price 3`
changes only that. On a bucket with no auction, --unit, a schedule
(--interval-secs, --daily-at HH:MM UTC, or --schedule with any
replenishment schedule's JSON) and --price-unit are required. While bids
stand, the kind, unit, price unit and funding cannot change (409
auction_has_bids). `auction remove` cancels every standing bid.

Selling a bucket (--kind bucket, a listing): the bucket itself is sold
once, at --closes-at (in the future, at most 30 days ahead), to the
highest bid at or above --reserve-price. Nothing is split: the winner
collects a key on the listed bucket with `bid key`, and the bucket and the
key expire at --award-expires-at (required, after the close). Under
uniform pricing the winner pays the next bid that could have won, else
the reserve, else 0: set a reserve. A bucket auction has no unit,
schedule, lot, class or --award-expires-in, and a quantity one no
--closes-at or --award-expires-at: `auction set` refuses a flag of the
other kind and drops the other kind's fields from the configuration it
carries over. While bids stand, --closes-at and --award-expires-at cannot
change either. `auction get` on a listing also prints the catalogue: the
bucket's balances, status, replenishment and expiry, read live (a bid-only
key's one view of them). A bid on a listing has no --units: --price is the
bucket's, it stands until the close unless it says earlier, and `bid
change` may change only the price. A sold bucket cannot be auctioned again
(409 bucket_sold); list a new sub-bucket instead.

A participant needs a key with ScopeBid whose roots are the auctioned
bucket and, for a funded auction, its own payer: `delegate --name <who>
--scopes bid --bucket-id <auctioned>,<payer>`.
It sees its own bids and, in rounds, its own lines and the public figures.
A bid on a quantity auction stands until filled, cancelled or expired
(24 h at most, the default); `bid change` counts from the next round. Rounds are cleared by
buckette-core's scheduler; nothing here runs one. `bid key` answers the
award key's secret once (409 key_already_collected afterwards): store it,
spend the award with it. What is left can be given back early with POST
/buckets/<award>/reclaim, from a key on the auctioned bucket (the award key
can only when the auction's award.keyScopes includes ScopeAdmin). A bid
that wins again tops up the same award bucket.

Every action takes --format json (or --json yes) for buckette-core's
answer on one line. Open visibility is not in buckette-core yet. GET <host>/help/auctions is the
reference for the routes, the round's walk and the events.",

        "drain" => "\
drain — consume+freeze over a bucket subtree. DESTRUCTIVE.

  buckette-cli drain --bucket-id <id>

Walks the bucket's tree (GET /buckets/:id/tree) and, for every bucket in
it, consumes whatever is currently available (Partial mode, so a race
can't turn this into a rejection) and then freezes the bucket so
replenishment stops. Mutating and composite — review --bucket-id before
running this against anything but a leaf/test subtree; it applies to the
whole subtree at once, with no per-bucket confirmation.

Use when: a project/allocation is being retired and its remaining budget
should be reclaimed and replenishment permanently paused, not for a
temporary stop — for that, use `freeze` on just the bucket(s) you mean
instead (drain also mutates balances; freeze does not).

The freeze drain leaves behind is not permanent: `buckette-cli unfreeze
--bucket-id <id>` reverses it per-bucket (drain doesn't have a bulk
undo — unfreeze each bucket you want back).",

        "pack" => "\
pack — the packing assistant, as a dry run: given candidate claims, each
with a value, which ones to submit so that the set fits the buckets' current
balances and holds and is worth the most under a goal. Debits, holds and
writes nothing.

  buckette-cli pack --candidates '<json array>' \\
    [--goal <kind> | --goal '{\"<kind>\": <weight>, ...}' | --goal 'order:<kind1>,<kind2>,...'] \\
    [--unvalued exclude|first] [--format text|json] [--node-limit <n>]
  buckette-cli pack --candidates-file plan.json ...

Each candidate is an object with an optional \"id\" and \"value\", and the
claim: either under \"claim\" (the body POST /claims takes) or its fields
inline (clrTargets, clrStrategy, clrMode, clrMetadata, ...). clrStrategy
defaults to AllOf (pay every target) and clrMode to Strict. For example:

  [{\"id\": \"job-1\", \"value\": {\"revenue\": 120, \"customers\": 1},
    \"clrTargets\": [{\"ctBucketId\": \"<id>\", \"ctAmounts\": {\"tokens\": 500}}]},
   {\"id\": \"job-2\", \"value\": 40,
    \"clrStrategy\": {\"tag\": \"FirstOf\", \"contents\": \"PickInOrder\"},
    \"clrTargets\": [{\"ctBucketId\": \"<a>\", \"ctAmounts\": {\"tokens\": 50}},
                    {\"ctBucketId\": \"<b>\", \"ctAmounts\": {\"tokens\": 80}}]}]

When \"value\" is absent, the claim's own clrValue (the field a claim carries
its value in; inline or under \"claim\") is used, so a claim keeps its value
from planning to the events it writes. If both are given they must agree.
A value is yours: a map from utility kinds you name (revenue, customers,
points) to numbers; a bare number is the kind \"value\". buckette never
computes one. An absent value means unvalued, which is not zero: such a
claim is outside the comparison and, by default, not in the plan;
--unvalued first assumes the unvalued claims are submitted first (in the
order given) and packs the valued ones into what they leave. --goal says
how the kinds compare, in one of two forms, never mixed: a weighted sum
(a kind, or kind -> weight), which folds them into one figure, where a
claim missing a kind the goal weighs is unvalued for that goal, not worth
zero; or an order ('order:revenue,customers', up to 16 kinds), which
maximises the total of the first kind and breaks a tie on the next, and so
on, where a claim missing a kind counts 0 for it. An order naming a kind
no value carries, naming one twice, or naming none is refused. --goal can
be left out when every value names the same single kind. A full tie on
every kind keeps the set the search found first.

Reads GET /buckets/:id for every bucket a candidate targets (read scope):
what a claim may take is raCurrent - raReserved (holds count), plus the
overage line on a MeteredOverage dimension; a Reporting dimension, or a
MeteredOverage one with no line, never refuses; a bucket that is not
Active takes nothing. Then it searches for the most valuable set that fits
(branch and bound; a FirstOf claim branches on each target) and prints,
per claim: submit (with the target a FirstOf claim is narrowed to), or why
not (does not fit even alone; left out, naming the bucket dimension that
ran short and the chosen claims that took it; unvalued; goal value 0 or
less). The plan's total is printed per kind, in goal order, for an order
(and so are \"total\", \"bound\" and each item's \"goalValue\" in --format
json: objects of kind -> number where a weighted sum has one number). Past
--node-limit (default 200000) it answers with the best set found and an
upper bound on what any set is worth (per kind, for an order), instead of
calling it the best. It is sized for hundreds or a few thousand claims.

The plan is stale as soon as anything else consumes or reserves on these
buckets. To act on it, submit each chosen claim with POST /claims; with
--format json each chosen item carries the body to send under \"submit\",
a FirstOf claim narrowed to the chosen target so the service cannot pick
another. To hold the set before running the work, submit them as claim
reservations instead. Assumed: every claim is granted in full, consume-class
floors are not modelled, and buckets are independent of each other.",

        "listen" => "\
listen — drain a notifier-fleet channel, print each event as one JSON line
on stdout (or run a command per event with --exec). Runs forever (Ctrl-C to
stop).

  buckette-cli listen --channel-id <id> --channel-token <token> \\
      --notifier-url http://localhost:8095

  buckette-cli listen --acquire --admin-secret <secret> \\
      --notifier-url http://localhost:8095
      (creates a fresh channel first, pins it into the resolved config
      file, then starts polling it — reuse the same config file on later
      `listen` calls to resume the same channel instead of minting a new
      one every run)

Where a channel comes from. --acquire creates one on the notifier
directly, and that needs the notifier's admin secret (--admin-secret,
sent as X-Notifier-Admin-Secret), which only the notifier's operator has:
use it with a notifier you run yourself. With a hosted tenant, open the
tenant in the buckette Console, go to Firehose, set up the feed, and copy
the command under \"Listen from the CLI\": it carries the channel's
--channel-id, --channel-token and --notifier-url.

  buckette-cli listen --sse ...
      (stream over GET .../sse — one held-open connection — instead of
      the default long-poll loop; same channel, same events, same
      reconnect-on-drop behavior)

  buckette-cli listen --exec './wake-worker.sh' --concurrency 4 ...
      (run a command per event instead of printing it — e.g. wake a
      process on a bucket replenishment)

Channel id/token/notifier-url resolve the same way bucket-id does
elsewhere in this tool: explicit flags first, then whatever a prior
`listen --acquire` pinned into the config file (see the config topic) —
except this pins under a `notifier_channel` key, separate from the
api-key/tenant/bucket fields `config init` writes. The channel belongs to
a context, not the file: `listen --acquire yes --alias <name>` pins it
into that named context, so one file can hold a channel per context.
--acquire and --sse are switches; the older spelling with a value
(`--acquire yes`) still works.

This talks to a notifier instance directly,
not to buckette-core or control-plane — there is no --api-key/--base-url
involved. `--acquire`'s optional --metadata (JSON) and --kind (none/buckette)
map onto POST /channels' own fields; --admin-secret is sent as
X-Notifier-Admin-Secret, and a notifier that requires one refuses
--acquire without it.

`--sse` switches transport only — everything else about the command is
unchanged. Long-polling (the default) makes one HTTP round trip per drain
attempt; SSE holds one connection open and has the notifier push each
event down it as it's queued, with a periodic keepalive frame so
intermediary proxies don't time the connection out. Pick SSE for lower
per-event overhead on a long-running listener; the poll default remains
simplest for a short-lived or occasional one.

`--exec <cmd>` runs `sh -c <cmd>` once per event instead of printing the
event to stdout: the event's compact JSON is set as the child's
$BUCKETTE_EVENT environment variable and also written to its stdin followed
by a newline, so a command can use whichever is more convenient (a small
shell one-liner reading $BUCKETTE_EVENT, or a script piping stdin through
jq). The variable's former name, $BUDGETZ_EVENT, is still set to the same
value, so a command written against it keeps working. The command's own stdout/stderr are inherited, not captured. A
non-zero exit or a spawn failure is logged to stderr and otherwise
swallowed — one bad event's command never stops the listen loop or any
other in-flight command. `--concurrency <n>` (default 1) bounds how many
--exec commands run at once via a fixed worker pool; events beyond that
just queue in delivery order rather than piling up unbounded child
processes. Concurrency 1 is the right default for anything that mutates
shared state on wake (e.g. re-checking one downstream queue) — raise it
only for handlers that are safe to run in parallel.

A 401 from the notifier (channel deleted, or a wrong token) is fatal —
this exits rather than retrying forever, since there's no channel left to
resume. Any other request error is logged to stderr and retried after a
short delay instead of exiting, since this is meant to run unattended.",

        "attribution" => "\
attribution — price a tenant's figures in another unit (EUR, USD, ...) with
an attribution map: list the maps, show one's rules, apply one.

  buckette-cli attribution list [--deleted yes] [--tenant <t>] [--format json]
  buckette-cli attribution show --map <id or name> [--tenant <t>] [--format json]
  buckette-cli attribution apply --map <id or name> [--tenant <t>]
      [--window-days <1..365, default 7>]
      [--granularity total|day|week|month]   (default total)
      [--measure consumed|credited|shortfall|discarded]   (default consumed)
      [--projection metadata:<key>|label-prefix:<prefix>|class|bucket|rule|none]
      [--predicate '<JSON array of Monitors clauses>']
      [--as-of YYYY-MM-DD] [--format json]   (--json yes works too)

Example: \"what did this cost in EUR this week, per project?\"

  buckette-cli attribution list
  buckette-cli attribution apply --map 'Anthropic list prices' \\
      --window-days 7 --projection metadata:project

A map is a list of rules, each a rate (target units per one unit of a
dimension), the buckets it applies to (metadata key=value, label, consume
class, under a bucket; none means every bucket) and the day from which it
is in force. For one figure the most specific rule wins: more clauses,
then the later `from`. `show` numbers the rules; `apply` cites them as
\"(rule N)\" on every part, so an amount can be checked by hand:
quantity x rate = amount. Amounts are exact decimals rounded once per group
to the map's decimals, so the parts may differ from the total by less than
the last place.

`apply` is read-only: it reads the tenant's ledger on buckette-core through
control-plane, prices it and stores nothing. What it prints:
- one line per group (the projection's value; `(none)` collects buckets
  without the key, `all` is the single group without a projection), or per
  day/week/month and group with --granularity;
- \"not priced: ...\": quantities no rule matched. They are not zero; say so
  when you report a total, or add a rule in the Console;
- \"source truncated\": core cut a read short, so amounts are lower
  bounds. Narrow --predicate or --window-days.
A series (--granularity day/week/month) prices each matched bucket's day
series, at most 500 buckets (422 too_many_buckets: narrow --predicate, or
ask for a total), and only for consumed or credited; --projection class
works for a series too. A total over a window is priced on one day (--as-of, else
the window's last); quantities whose rule changed in the window are listed
as \"priced at one day\".

--predicate is a JSON array of a Monitors widget's clauses (any one
matching selects a bucket), e.g.
  '[{\"tag\":\"ByMetadata\",\"contents\":[\"project\",\"kitchensink\"]}]'
  '[{\"tag\":\"ByDescendantOf\",\"contents\":\"<bucket id>\"}]'

Credentials: this command talks to control-plane, not to buckette-core,
and needs a control-plane API key (cpk_...). A tenant key (bk_...) is
refused with wrong_key_kind. Mint a cpk_ key in the buckette Console
(https://console.buckette.co, Account > Account keys) and store it with
  buckette-cli config pin --control-plane-key cpk_... \\
      --control-plane-url <control-plane base URL> [--control-plane-tenant <t>]
or pass --control-plane-key/--control-plane-url on each call. The URL
defaults to http://localhost:8090 (a local control-plane).

--tenant is control-plane's tenant id, the buckette-core tenant id, or the
tenant's name. Without it: the context's control_plane_tenant, else its
tenant_id (the core one `config init --tenant-id` records), else the
account's only tenant; with several and nothing to choose by, the error
lists them. Applying needs a tenant provisioned by the Console (409
attribution_needs_provisioned_tenant for an external one).

Maps are created and edited in the Console (Monitors > Prices), which also
previews a draft.",

        "columns" => "\
columns — column families: one figure folded into named columns that may
overlap (subtrees of the bucket tree, chosen buckets, a predicate, every
bucket), evaluated by control-plane and exported as CSV or JSON.

  buckette-cli columns list [--monitor <id or name>] [--format json]
  buckette-cli columns propose [--scope-root <bucket>] [--leaves yes] [--format json]
      [--write <file> (--dimension <d> | --map <map id or name>)
       [--pick '<label or bucket id>,...' | all] [--name <family name>]
       [--measure consumed] [--window-days 30] [--granularity total|day|week|month]]
  buckette-cli columns evaluate (--definition <file | - | JSON> | --widget <w> [--monitor <m>])
      [--format json]
  buckette-cli columns export --widget <w> [--monitor <m>] [--format csv|json]
      [--out <file or directory>]
  (every action also takes --tenant <t>; --json yes works like --format json)

Example: \"spend by team subtree over the last 30 days, in EUR\"

  buckette-cli columns propose                       # what the tree offers
  buckette-cli columns propose --write team.json --map 'Anthropic list prices' \\
      --window-days 30 --pick '/,/eng,/eng/search,/sales'
  buckette-cli columns evaluate --definition team.json
  # once saved as a Columns widget in the Console:
  buckette-cli columns list
  buckette-cli columns export --widget 'Spend by team' --out .

A family (the definition file) is:
  {\"name\": \"Spend by team\",
   \"figure\": {\"source\": \"ledger\", \"measure\": \"consumed\"},
   \"unit\": {\"map\": \"<attribution map id>\"},     (or {\"dimension\": \"tokens\"})
   \"monoid\": \"sum\",
   \"scope\": {\"root\": null},                     (or a bucket id: only its subtree)
   \"axis\": {\"granularity\": \"total\", \"windowDays\": 30},
   \"columns\": [{\"label\": \"/\", \"members\": {\"all\": true}},
               {\"label\": \"/eng\", \"members\": {\"subtree\": \"<bucket id>\"}}]}
- figure: source ledger with measure credited, consumed, shortfall,
  shortfall_unkeyed, overage, forgiven, discarded (optional cause) or low,
  over the axis window; balance with measure current, maximum or reserved
  (now); buckets (now, a count); pending (claims waiting, now).
- monoid: sum, count, min, max or mean; a figure allows only some of them
  (the server's monoid_not_allowed error lists which).
- unit: a dimension, or an attribution map (see `help --topic attribution`):
  amounts are converted by its rules, and what no rule prices is shown
  beside the value as unpriced, never as zero.
- axis: granularity total (one row over windowDays) or day, week, month
  (one row per point; at most 92 days, 53 weeks or 24 months). The figures
  of now ignore it.
- members: {\"all\": true}, {\"subtree\": id} (the bucket and everything
  under it), {\"buckets\": [ids]} (exactly these; add
  \"withDescendants\": true for their subtrees), {\"match\": [Monitors
  clauses]}, or {\"each\": {\"metadata\": key} | {\"labelPrefix\": p} |
  {\"class\": true}} (one column per value, at most 20 plus (other)).
  Columns overlap on purpose: /eng holds /eng/search too. Never add
  columns up; / is already the total. At most 50 columns.

propose reads the bucket tree (buckette-core's tree index, with the
tenant's bk_ key and base URL from the context, like `tree`) and offers one
column per bucket that has children, labelled by the path of bucket titles
(/eng/search; an untitled bucket is the first 8 characters of its id, a
repeated title gets #2), plus /. * marks the preselected ones: / and the
top two levels, at most 12. It computes no figure; --write turns the
preselected (or --pick'ed) columns into a definition to edit and evaluate.

evaluate and export compute nothing locally: control-plane reads the
figures with the tenant's stored key and folds them. evaluate takes a
draft (--definition: a path, - for stdin, or the JSON; a saved widget's
kind or an export's JSON are accepted too, so an export can be edited and
evaluated again) or a saved widget (--widget: its id, title or family
name; `columns list` shows them). export takes a saved widget only; it
prints to stdout unless --out names a file, or a directory, where the
server's filename (<family>-<since>-<until>.csv) is used.

Reading the table:
- one line per column, a subtree indented under its parent; a series has
  one block per point;
- \"-\" means no member had a figure (an empty CSV cell); 0 means the
  members added up to zero. Report \"no data\", not zero;
- \"+ unpriced: 25000 output_tokens\": quantities the map does not price.
  Report them with the amount;
- mean shows (sum / members), min and max the bucket that holds it;
- \"truncated\" (the tree index stopped at 5000 buckets) and \"source
  truncated\" (core cut a read short): the figures are lower bounds; set
  scope.root to a smaller subtree;
- every CSV row starts with the definition's sha256, also printed here, so
  a spreadsheet figure can be traced to its definition (export --format
  json returns the definition with the rows).

Credentials: list, evaluate and export talk to control-plane with a
control-plane key (cpk_...), like attribution: `config pin
--control-plane-key cpk_... --control-plane-url <url>
[--control-plane-tenant <t>]`. Only tenants provisioned by the Console can
be evaluated (409 column_families_need_provisioned_tenant for an external
one). propose talks to buckette-core with the tenant key (bk_...).",

        "describe" => "\
describe — print this CLI's argument schema as JSON.

  buckette-cli describe

Prints a single JSON document (slug, description, and every flag this
binary recognizes across all commands, each with its own description/type)
to stdout and exits. This is the discovery half of the agents-exe protocol:
an agent reads this once to learn what `run --command <name> [--flag
value ...]` accepts, without needing this help text or the source. Takes no
flags of its own. See the run topic for the other half, and the mcp topic
for the alternative (interactive, tool-call-based) way an agent can drive
this binary.",

        "run" => "\
run — agents-exe protocol: run one command via --command <name> [flags].

  buckette-cli run --command status --bucket-id <id>
  buckette-cli run --command consume --bucket-id <id> --dimension tokens --amount 1

Equivalent to `buckette-cli <name> [flags]` (e.g. `buckette-cli status
--bucket-id <id>`) — the ordinary command-line form already works and is
shorter to type by hand; `run --command <name>` exists so a caller that
only knows how to fill in `--flag value` pairs from the describe topic's
schema (rather than choosing the CLI's first positional argument) has a
uniform way to invoke any command, including `help` itself
(`buckette-cli run --command help --topic listen`). See the describe topic
for where the schema of --command and its flags comes from.",

        "mcp" => "\
mcp — run this binary as an MCP server over stdio, instead of the one-shot
describe/run request-response the agents-exe protocol above uses.

  buckette-cli mcp
  buckette-cli mcp --listen yes [--channel-id <id> --channel-token <tok> --notifier-url <url>]
  buckette-cli mcp --listen yes --acquire yes [--notifier-url <url> --kind none|budgetz --metadata '<json>' --admin-secret <secret>]

`--listen yes` starts the notifier poll loop immediately at boot instead of
waiting for a client to call the `listen` tool — for MCP clients that just
launch the server and read notifications, with no way to make an initial
tools/call. Channel resolution is the same `resolve_or_acquire` the listen
tool and plain `listen` command use, so it follows bucket-id's own
precedence: explicit --channel-id/--channel-token/--notifier-url (or
--acquire) args first, then --path, then the sibling buckette-cli.json next
to the binary, then ~/.config/buckette/context.json. If resolution fails
(no channel pinned and none of channel-id/token given), the server refuses
to start rather than silently serving tools without a listener — you asked
for `--listen yes` explicitly. A `listen` tool call later in the session is
then a no-op confirmation, same as calling it twice.

`--alias <name>` (and `--path <file>`) given to `mcp` itself pin the
whole server to that context: every tool call resolves as if it had
passed them too, unless its own arguments name different ones. See the
config-file topic for what a context is.

A second *transport* for the same logic, not a second CLI: every CLI command
becomes an MCP tool -- status, tree, consume, reserve, reservations,
commit, release, refresh, grow, check, eta, drain, list, metadata (get and
set), limits (get and set), dimension (add), replenish-schedule (set and
delete), replenish, freeze, unfreeze, archive, delete, threshold (set and delete),
topup (get, set, remove), depletion-warning (get, set,
remove), pacing-curve (get, set, remove), webhooks (list, create, edit), split, delegate, auction, bid, history, periods, breakdown,
claim-value, labels, class-floors, replenishment-dry-run, pack, listen, and help -- taking the same arguments (as
a JSON object) that their command-line flags do — e.g. the consume tool
takes {\"bucket-id\":..., \"dimension\":..., \"amount\":...}. Reads
JSON-RPC requests from stdin, one per line, writes responses to stdout the
same way — nothing else
is allowed to touch that stream, which is why every tool here builds its
output as a string and hands it back rather than printing directly (unlike
the plain CLI commands above).

Calling the listen tool starts a background poll loop for that call's
resolved channel (same resolution as the listen command, `--acquire`
included) and returns immediately with a short confirmation; each event it
receives after that arrives as an unsolicited `notifications/message`
log notification rather than a second tool response, since MCP has no
other way for a server to push something the client didn't just ask for.
The listen tool's `sse: true` picks the same SSE transport the plain
`listen --sse yes` command has — everything past resolving the channel and
picking a transport is unchanged, still ending in a `notifications/message`
per event. There is no `--exec` equivalent here: an MCP client already
gets each event pushed to it directly, so there is nothing for a local
`--exec` to add — use the plain `listen --exec` command outside MCP for
that instead.
Calling listen again while already polling is a no-op confirmation, not a
second poller. The loop stops only when the mcp process itself exits.",

        "freeze" | "unfreeze" => "\
freeze / unfreeze — stop or resume a bucket's consumption and replenishment.

  buckette-cli freeze --bucket-id <id>
  buckette-cli unfreeze --bucket-id <id>

PATCH /buckets/:id with pbrStatus set to Frozen or Active — a single
bucket, not a subtree (compare `drain`, which freezes a whole subtree but
also consumes their balances first; `freeze` only changes status). While
Frozen, `consume` and `drain` on that bucket fail with a 422
bucket_not_active error, and the replenishment scheduler skips it. Use for
maintenance windows, emergency stops, or investigating anomalous
consumption without losing the balance.",

        "archive" => "\
archive — mark a bucket Archived.

  buckette-cli archive --bucket-id <id>

PATCH /buckets/:id with pbrStatus set to Archived — same primitive as
`freeze`/`unfreeze` (see the status-lifecycle topic), but Archived is
terminal: there is no `unarchive` command, and this CLI doesn't manage a
bucket any further once it's Archived. For actually removing a bucket
(and stopping it from counting against anything), use `delete` instead —
`archive` alone does not deallocate or hide it from `list`.",

        "delete" => "\
delete — mark a bucket (and its subtree) for deletion.

  buckette-cli delete --bucket-id <id>

Calls DELETE /buckets/:id — user-facing, two-phase deletion: the subtree
becomes invisible and its balance rolls up to the nearest live ancestor
(or is dropped, if there is none) essentially immediately; the scheduler
then drains its event history in the background before the rows are
physically removed. Prints the subtree size marked. There is no undo.

This is not the same route as the low-level \"hard\" teardown primitive
used internally by control-plane's tenant-teardown DAG — that one 409s
until history is already purged and isn't exposed by this CLI.",

        "config" => "\
config — write (init), test (check), or update the pinned bucket (pin) in
a context/config file, and manage the named contexts in it (list, use,
remove).

  buckette-cli config init --api-key <key> [--base-url <url>] [--path <file>] [--alias <name>]
  buckette-cli config check [--path <file>] [--alias <name>]
  buckette-cli config pin --bucket-id <id> [--path <file>] [--alias <name>]
  buckette-cli config pin [--control-plane-url <url>] [--control-plane-key cpk_...] \\
    [--control-plane-tenant <id or name>] [--path <file>] [--alias <name>]
  buckette-cli config pin --fork --allocation '{\"tokens\":50}' [--path <file>] \\
    [--metadata '<json>'] [--expires-at <iso8601>] \\
    [--child-limit-mode cap|inherit] [--shrink-parent-max]
  buckette-cli config list [--path <file>]
  buckette-cli config use <name> [--path <file>]      (or --alias <name>)
  buckette-cli config use --clear yes [--path <file>]
  buckette-cli config remove <name> [--path <file>]   (or --alias <name>)

`config init` writes one context into a context file (default
~/.config/buckette/context.json; --path to write the sibling-config-file
tier instead, e.g. next to this binary in an agents-exe tools folder).
With --alias it writes that named context, leaving the file's other
contexts alone. Refuses to overwrite a context that already has settings
unless --force is also given. Omitting --api-key writes a template with
the key left blank.

Where the two values come from: --api-key is a tenant's key (bk_...) and
--base-url the host of the buckette-core instance that tenant lives on.
The buckette Console (https://console.buckette.co) gives both (the
host with the tenant, the admin key once, when the tenant is created); on a self-hosted
instance, ask its operator. --base-url defaults to http://localhost:8080,
which is right only for a buckette-core running on this machine. Once you
have the host, GET <host>/docs/llm.md is the guide to the API.

`config check` resolves credentials the normal way (see the config-file
topic for precedence — --path pins it to one specific file instead of
following that precedence) and does a live bucket-listing test
(GET /buckets?limit=1) to confirm the API key and base URL actually work,
not just that the file parses. Prints which config file (if any), and
which context in it, contributed to the resolution first, so a precedence
mixup is diagnosable instead of just \"it worked\" / \"it didn't\".

`config pin --bucket-id <id>` is a field-level update — reads the existing
context (default path, or --path; the selected context in it) and
overwrites only bucket_id, unlike `config init --force` which needs every
field re-supplied or it goes blank. `config pin --fork` composes this with
`split` (see the split topic): splits the currently pinned bucket (or
--bucket-id, if given) with the same flags `split` takes, then pins the
new child's id in one step — useful right after `tree`/`list` finds the
subtree to actually work in.

`config pin --control-plane-url/--control-plane-key/--control-plane-tenant`
stores the control-plane side of the context, used by `attribution` and `columns`:
control-plane's base URL, a control-plane API key (cpk_..., not the
tenant's bk_ key) and the tenant it acts on. Only the fields given change;
`config init --force` keeps them unless it is given them too.

Named contexts (kubectl-style): one file can hold several contexts — say
staging and prod — and --alias <name> on any command picks which one
that command runs against. One context per command; nothing runs a
command across several. `config use <name>` makes one the default for
commands that don't pass --alias (BUCKETTE_ALIAS=<name> does the same for
one shell only); `config use --clear yes` goes back to
the file's unnamed top-level context. `config list` shows every context in
the file that would be read, `*` marking the one used without --alias
(BUCKETTE_ALIAS counts; never printing API keys). `config remove <name>` deletes one. Writes
(init, pin, `listen --acquire`) land in the same context a read would
use, so `config pin --alias prod ...` pins prod's bucket only.",

        "config-file" => "\
config-file — where credentials and defaults come from.

Precedence, highest first:
  1. Explicit flags on this invocation (--api-key, --base-url, --bucket-id).
  2. --path, if given — pins resolution to exactly that file, skipping the
     two auto-discovery tiers below. Mainly useful with `config check` to
     test a file before deploying it.
  3. A sibling config file named buckette-cli.json, colocated with this
     binary. This is the agents-exe deployment tier: drop the binary into
     an agent's tools folder alongside this file to pin an API key and a
     default tenant/bucket for that deployment, with no credentials ever
     passed by the calling agent.
  4. ~/.config/buckette/context.json — the human/interactive default.

Tiers 2-4 pick a *file*; within it, the context used is, highest first:
  a. --alias <name> — that named context (an error if the file has none by
     that name, never a fallback to another one).
  b. The BUCKETTE_ALIAS environment variable — same, for one shell or
     process, without rewriting the file's shared default (kubectl's
     --context vs KUBECONFIG split). Also an error if the context doesn't
     exist; unlike --alias, it never creates one on a write (init, pin).
     Its former name, BUDGETZ_ALIAS, is still read when BUCKETTE_ALIAS is
     unset; when both are set, BUCKETTE_ALIAS wins.
  c. current_context, if the file sets one (`config use <name>`).
  d. The unnamed context: the fields at the file's top level.
An empty --alias or BUCKETTE_ALIAS counts as unset.

Both config files share this shape:
  {
    \"api_key\": \"bk_...\",
    \"base_url\": \"http://localhost:8080\",
    \"tenant_id\": \"...\",
    \"bucket_id\": \"...\",
    \"notifier_channel\": {
      \"channel_id\": \"...\",
      \"token\": \"...\",
      \"notifier_base_url\": \"http://localhost:8095\"
    },
    \"current_context\": \"prod\",
    \"contexts\": {
      \"prod\":    { \"api_key\": \"bk_...\", \"base_url\": \"...\", \"bucket_id\": \"...\" },
      \"staging\": { \"api_key\": \"bk_...\", \"notifier_channel\": { ... } }
    }
  }
Every field is optional. The top-level fields are the unnamed context — a
file with no `contexts` is exactly the single-context file this CLI has
always read. Each named context takes the same five fields, and nothing
is inherited from the top level into a named context.
tenant_id is informational only (the API key is already tenant-scoped);
bucket_id fills in --bucket-id when omitted. notifier_channel is separate
from the rest — it's for `listen`, not buckette-core, and is only ever
written by `listen --acquire` (see the listen topic), never by `config
init` (which preserves an existing one across a re-init rather than
touching it).",

        "status-lifecycle" => "\
status-lifecycle — a bucket's state machine.

  Active    accepts consume, replenishment runs on schedule
  Frozen    rejects consume (422 bucket_not_active), replenishment paused
  Depleted  rejects consume (422 depleted; older servers said bucket_not_active);
            every dimension is at 0
  Archived  terminal; not managed by this CLI

Transitions:
  Active   -> Frozen     manual, via `freeze` (or as a side effect of `drain`)
  Frozen   -> Active     manual, via `unfreeze` only — nothing does this
                          automatically, a Frozen bucket stays Frozen
  Active   -> Depleted   automatic, when the last dimension hits 0
  Depleted -> Active     automatic, the next time replenishment tops any
                          dimension back up above 0 — no CLI action needed,
                          just wait (or check with `status`)

A bucket that ran out is answered 422 depleted; a Frozen or Archived one 422
bucket_not_active (servers before 2026-10-31 said bucket_not_active for all
three: branch on the error code). The message
reads 'has run out' (Depleted), 'is frozen' (Frozen) or 'is archived', and
details.status / details.reason carry the same. Older servers answer only
'Bucket is not active'; there, run `status` or `list` (its output line
includes the status) to tell Frozen (needs `unfreeze`) apart from Depleted
(wait, or check the bucket's replenishment config).",

        "error-handling" => "\
error-handling — what each failure means and what to do about it.

  Exit 1, ConsumeShortfall  Requested amount exceeds Strict-mode
                            availability. Reduce the amount, wait for
                            replenishment, or treat it as \"resource busy\"
                            for a mutex-style dimension.

  Exit 2, HTTP 422 depleted or bucket_not_active
                            Bucket is Depleted (depleted) or Frozen/Archived
                            (bucket_not_active), not Active — see
                            the status-lifecycle topic for how to tell
                            which and what to do next.

  Exit 2, HTTP 401          API key is invalid, expired, or missing from
                            wherever it should have resolved from. Run
                            `config check` to confirm which key is being
                            used and whether it actually authenticates. A
                            key comes from the buckette Console
                            (https://console.buckette.co), or from your
                            instance's operator, and
                            works only against its own tenant's host.

  Exit 2, HTTP 404          Bucket id doesn't exist (or isn't visible to
                            this API key's tenant/scope). Run `list` to
                            find a valid one instead of guessing.

  Exit 2, connection error  buckette-core is unreachable at --base-url —
                            wrong port, server not running, or a typo in
                            an explicit --base-url override.

  Exit 3                   No API key resolved from any tier (explicit
                            flag, sibling config file, or
                            ~/.config/buckette/context.json). Run `config
                            check` to see what would have resolved.

  Exit 4                   Unknown `help --topic` name; run `help` with
                            no --topic for the current list.

  Exit 5                   `verify-receipt`: the receipt does not verify
                            — see the receipts topic.

  Exit 6                   commit / release / refresh / grow: the reservation is
                            not active (already committed or released, or
                            expired) or not found. Nothing changed; don't
                            retry. See the reservations topic.

Note: ConsumeShortfall itself is exit 1 (a usage-shaped outcome — the
request was well-formed but the amount wasn't available) rather than
exit 2, since it isn't an HTTP failure: the call succeeded, the answer was
just \"no\".",

        "errors" => "\
errors — non-zero exit codes. See also the error-handling topic for what
to actually do about each one.

  1   usage / validation error (bad or missing arguments), or a
      refusal: a ConsumeShortfall from `consume`, a refused `reserve`, a
      `check` that would be refused
  2   buckette-core API error (HTTP error status, or unreachable)
  3   config/auth error (no API key resolved from any tier)
  4   unknown help topic
  5   `verify-receipt`: the receipt does not verify (bad signature, wrong
      key, not a receipt, unknown payload version, or another nonce)
  6   commit / release / refresh / grow: the reservation is not active (already
      committed or released, or expired) or not found",

        "receipts" | "verify-receipt" => "\
receipts — signed usage receipts, and checking one (`verify-receipt`).

A receipt is what buckette-core signs when a consume (or a claim, or the
commit of a reservation) carried a nonce chosen by whoever relies on it: an
Ed25519 signature over what was consumed, from which bucket, when, under
that nonce. Anyone can check it offline against the tenant's public key,
with no API key.

  buckette-cli consume --bucket-id <id> --dimension <name> --amount <n> \\
    --nonce <n>
      prints the receipt on its `receipt:` line (from coReceipt; from
      coProofToken, its name before the rename, on an older core)

  buckette-cli verify-receipt --receipt <token> [--nonce <expected>] \\
    [--core <url> | --public-key <base64url>]
      verifies it and prints what it attests and its payload version

verify-receipt reads the tenant from the payload, fetches
GET <core>/tenants/<tenant>/receipt-public-key (or, on a core older than
that route, /proof-public-key, which answers the same key), checks the
signature over the payload bytes, then reads the payload by its version:

  version 2  \"v\": 2, typ \"receipt\" (consume, reservation commit) or
             \"claim_receipt\"; keys tenantId, nonce, occurredAt, ...
  version 1  ppV 1 with ppTyp \"proof\", or clpV 1 with clpTyp
             \"claim_proof\"; keys ppTenantId, ppNonce, ... (clp* for a claim)

Anything else is refused. One tenant key verifies both versions; which one
an instance signs is its operator's setting. Version 1 receipts keep
verifying with no end date. --nonce makes a receipt with another nonce
fail. --core defaults to --base-url, else the selected context's base URL.

A commit token (the reservation's rsCommitToken) is signed the same way but
is a capability to present to buckette-core, not a receipt; verify-receipt
refuses it. Exit 5 when a receipt does not verify.",

        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every entry point a newcomer reads says
    /// where a key and a host come from, and names the guide.
    #[test]
    fn entry_points_say_where_a_key_and_a_host_come_from() {
        for (name, body) in [
            ("index", INDEX),
            ("quickstart", topic("quickstart").unwrap()),
            ("config", topic("config").unwrap()),
        ] {
            assert!(body.contains("Console"), "{name}");
            assert!(body.contains("self-hosted"), "{name}");
            assert!(body.contains("<host>/docs/llm.md"), "{name}");
        }
        assert!(topic("error-handling").unwrap().contains("Console"));
        assert!(KEY_AND_HOST.contains("buckette Console"));
    }

    /// The hosted Console is named by its address.
    #[test]
    fn help_names_the_hosted_console() {
        assert!(INDEX.contains("https://console.buckette.co"));
        assert!(KEY_AND_HOST.contains("https://console.buckette.co"));
        for t in ["quickstart", "config", "error-handling"] {
            assert!(topic(t).unwrap().contains("https://console.buckette.co"), "{t}");
        }
    }
}

pub fn run(args: &HashMap<String, String>) -> Result<(), CliError> {
    println!("{}", text(args)?);
    Ok(())
}

/// Same lookup as `run`, but returns the index/topic body instead of
/// printing it — the shape `commands::mcp`'s `help` tool needs, since it
/// can't let this write to the process's real stdout (that stream carries
/// only JSON-RPC frames in MCP mode).
pub fn text(args: &HashMap<String, String>) -> Result<String, CliError> {
    match args::value(args, "topic") {
        None => Ok(INDEX.trim_end().to_string()),
        Some(name) => topic(name).map(str::to_string).ok_or_else(|| {
            CliError::UnknownTopic(format!(
                "unknown help topic '{name}' (see `help` with no --topic for the list)"
            ))
        }),
    }
}
