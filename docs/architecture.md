# Extensible core

Danso separates the agent loop from its adapters. A new provider, builtin tool,
output format or storage implementation should not require editing the loop.
This is a single Rust crate with compile-time extension points; dynamic plugin
loading, a plugin ABI and additional production tools are not part of v0.

```mermaid
flowchart TD
    CLI[main + cli: flags, signals, exit codes] --> App[app: configuration and adapter selection]
    App --> Loop[runtime: agent loop and execution policy]
    Loop --> Provider[Provider]
    Loop --> Executor[ToolExecutor]
    Loop --> Store[SessionStore]
    Loop --> Sink[EventSink]
    Provider --> Anthropic[Anthropic HTTP adapter]
    Provider --> OpenAI[OpenAI Responses adapter]
    Provider --> GLM[Z.AI Chat Completions adapter]
    Executor --> Runner[Runner: sandbox and resource limits]
    Runner --> Registry[Worker registry: builtin tools]
    Store --> Session[Pi v3 JSONL journal]
    Sink --> Output[JSONL or text output]
```

## Module responsibilities

| Module | Owns | Does not own |
| --- | --- | --- |
| `main.rs`, `cli.rs` | CLI parsing, signal cancellation/graceful pause, run wall timeout, process exits | Agent policy or provider requests |
| `app.rs` | Validating configuration, resolving paths/env, choosing real adapters | Model response conversion or tool dispatch |
| `contracts.rs` | Tool definitions/calls/results, operation states, storage/executor/output interfaces | HTTP formats, clap, subprocesses |
| `capacity.rs` | Journal room reserves checked before a turn, a model request, a response and a tool call (#262) | Journal writes, the hard limit itself, or caller policy |
| `compaction.rs` | Bounded text-only checkpoint summarization and schema validation | Journal writes or tool execution |
| `runtime.rs` | History, turn budget, duplicate-call gate, durable operation order | Environment lookup, HTTP, shell spawning, output formatting |
| `long_task.rs` | Opt-in cumulative budgets, safe stage ledger, resume/repetition policy | CLI parsing, environment lookup, filesystem access, provider requests |
| `provider/` | Provider validation, request/response translation, bounded transport | Tool execution or session mutations |
| `tools/mod.rs` | One registry for definitions and worker dispatch | Agent-loop policy |
| `tools/{read,bash,edit,write}.rs` | Each builtin's definition and implementation | Provider selection or session writes |
| `tools/mcp/` | Opt-in `--mcp-config` file, one-shot stdio MCP client and its two tools (`docs/mcp.md`) | Process limits, retries or HTTP transports |
| `tools/files.rs` | Shared file-write rules | Registry or runtime selection |
| `tools/runner.rs`, `tools/supervisor.rs` | Selected execution backend, descendant lifecycle, environment clearing, resource/time/output limits | Tool implementation details |
| `session.rs` | Pi v3 persistence, locking, linear history, recovery validation | Provider I/O or replaying effects |
| `memory/` | Owner-only fact store, write gates, in-process recall, injection scanning (issue #52) | Model requests, tool execution, or session mutations |
| `context.rs` | Trust-aware discovery, trusted backend/limit execution context and context budgets | Model requests or tool execution |
| `failure.rs` | Typed failure categories and body-free CLI error records | Inferring causes from provider text or authorizing retries |
| `usage.rs`, `output.rs` | Normalized usage, event rendering, usage prefixes | Authorization or execution policy |
| `config.rs` | `$DANSO_HOME/config.toml` parsing, shape/range validation, body-free `config check` | Applying values to a run (the CLI stays flag-driven until the bridge stage) |
| `channel/` | What every chat channel shares (#213): run settings from env/`config.toml`, the in-process turn runner and its session journals, command parsing and the command replies that need only the runner, settings and session pointers (`commands`), the stop/pause/observe state of a turn in flight, turn admission through the `TurnRecord` trait and the progress line (`turn`), per-conversation state keyed by an opaque string — the turn slot, the shutdown drain, the workload count for health, follow-up queue admission (`conversation`), the private data-directory rule, per-turn usage counters | Any channel API, how progress is delivered, the layout or storage of conversation records, update cursors, launching a turn and delivering its answer, or access control |
| `telegram/` | The Telegram adapter: Bot API transport, token lock, allowlist, conversation records keyed by chat id (their layout, storage and `TurnRecord` impl), the update cursor, progress edits (the progress message id), launching turns and advancing the follow-up queue, the health document, command admission and dispatch against a chat's record | Run settings, turn execution, command parsing, or the per-conversation turn slot (it calls `channel/`) |
| `hande/` | The Hande adapter (`docs/hande.md`): the responder side of the resident JSON-line port over a Unix socket (one bot, one turn at a time), sender/room admission, conversation records keyed by actor and room, paging of long answers, command dispatch | A relay connection, an update cursor or a message queue (the bot owns those), run settings or turn execution (it calls `channel/`) |
| `crates/danso-runtime` | Provider-neutral `AgentEvent` vocabulary, `AgentSession`/`TurnRunner` traits, `ChannelSink`, in-process runner with cancel/pause | Telegram, scheduling, HTTP servers, or any change to the core loop |

The workspace split and the module plan are in [the unified design](unified-design.md).
`ToolExecutor::admit` is the only policy seam: the loop asks it before the
durable `started` marker, records a refusal as a failed tool result with both
markers, and never dispatches the call. The default admits everything, so
the CLI is unchanged; embedders wrap an executor to deny or (later) ask.

The existing Pi message envelope remains the shared message representation
(`serde_json::Value`) so unknown interchange fields survive persistence. New
tool calls, tool definitions, tool results and operation states have named Rust
types. Provider-specific field names stay inside the provider adapter. The
interfaces are a source-level contract, not a frozen external library ABI.

## State root (`DANSO_HOME`)

`DANSO_HOME` is the one root of a node. It must be absolute; unset, it is
`$HOME/.danso`. Everything a node keeps lives under it:

| Path | Owner | Override |
| --- | --- | --- |
| `config.toml` | `config.rs` | — |
| `bin/`, `state/` | `update` | — |
| `backups/` | `backup` | `DANSO_BACKUP_DIR` |
| `telegram/` | the Telegram service (`telegram::data_dir_from_env`) | `DANSO_TELEGRAM_DATA_DIR` |
| `memory/` | the memory store (`memory::MemoryConfig::resolve_root`) | `DANSO_MEMORY_DIR`, then `memory.dir` in `config.toml` |

Precedence for the two overridable roots is the service's usual one: the
dedicated variable, then the file key (memory only), then the `DANSO_HOME`
default. `doctor`, `backup`, `update`, `danso memory` and the service all
resolve the same way, so they cannot inspect, archive or update a root the
service is not writing to. A relative `DANSO_HOME` is refused everywhere
rather than resolved against a working directory. `config check` reports
`memory.dir` as `default` when neither the variable nor the file names it;
that default is `$DANSO_HOME/memory`.

### Migration (#136)

Until #136 the Telegram and memory defaults were `$HOME/.danso/telegram` and
`$HOME/.danso/memory` regardless of `DANSO_HOME`. Nodes that never set
`DANSO_HOME` are unaffected: the resolved paths are byte-identical. Nodes
that set `DANSO_HOME` **and** relied on either default (no
`DANSO_TELEGRAM_DATA_DIR`, no `DANSO_MEMORY_DIR`/`memory.dir`) now resolve
`$DANSO_HOME/{telegram,memory}` and would start from empty state while the
old trees sit under `$HOME/.danso`. Nothing is moved automatically.

`danso doctor` reports the split as the warning `home.legacy_state`,
naming both paths, whenever the root in use is the `DANSO_HOME` default and
the old location has entries. The procedure is: stop the service
(`danso service stop`), run the `mv` the report names for each root — for
example `mv $HOME/.danso/telegram $DANSO_HOME/telegram` — and start it
again. If the service already ran after the switch, the new root holds
entries too and the report says so (`both roots hold entries, reconcile by
hand`, #176): a `mv` would fail or clobber, so merge the two trees
deliberately. `update` and `backup` already followed `DANSO_HOME` for
`bin/`, `state/` and `backups/`; until the move, a backup archives only the
root the service writes, marks the omission with the `legacy_state`
component warning (#177), and prints one `backup warning:` line per old
tree on stderr (#185) — the old tree is not in the snapshot. Keeping the
old location instead is a matter of exporting `DANSO_TELEGRAM_DATA_DIR` /
`DANSO_MEMORY_DIR` explicitly.

## Adding a provider

1. Add `src/provider/<name>.rs` and implement `Provider`.
2. Validate supported history in `validate_history`; translate `ModelRequest`
   and return a validated, terminal Pi-compatible assistant message in `complete`.
   Providers that support token streaming implement `complete_streaming`; its
   text callback is output-only, while the returned terminal message remains
   the only value eligible for journaling or tool dispatch.
3. Implement `request_bytes` using the exact streaming body builder used by
   `complete_streaming`.
   Enforce request/response/time limits, protect credentials, and mark
   `Usage.attempted` only after local validation, immediately before dispatch.
   Add normalized `TokenUsage` using your provider/model name and propagate
   `Usage::add` errors (`?`) so untrusted counters cannot overflow telemetry.
4. Select the adapter in `app.rs` and add CLI/config selection if needed. Keep
   provider branching out of `runtime.rs`.
5. Add wire-format tests with a local fake server. A live canary is a separate
   operator action, never part of the default test suite.

The async traits use static dispatch. A future routing/failover adapter can
implement `Provider` and own multiple concrete providers while retaining the
same runtime contract. Retry semantics and provider errors remain adapter-owned
and require explicit tests; response-body failures never replay a partially
consumed stream.

## Adding a builtin tool

1. Add `src/tools/<name>.rs`; implement `Tool::definition` and `Tool::execute`.
   Keep the JSON parameter schema beside its handler.
2. Register it once in `tools::builtins()`. Both the parent-advertised tool list
   and child-worker dispatch read that registry; duplicate names are rejected.
3. Test schema/behavior and the actual sandbox path. If enabling a fifth tool,
   update the explicit v0 surface acceptance and document the scope change.

`Tool::execute` runs inside the selected worker boundary. Do not call it directly
from the production loop. Registering a tool does not grant extra filesystem,
network, credential or process access. Any expanded capability needs an explicit
change to the executor policy and isolation tests. Tests can use a private
registry without enabling extra production tools.

## Adding output or storage

- Implement `EventSink` to consume session/message/final-answer events and
  optional sink-only text deltas. Events are notifications, not approval
  callbacks. Keep machine-readable usage and process exit handling in the
  outer application.
- Implement `SessionStore` to change persistence. Preserve Pi interchange and
  the recovery contract: durable append before returning, exclusive writer,
  strict unresolved-operation detection, and no automatic replay. Stores enabling
  compaction must implement `supports_compaction`, `record_compaction` and
  `tool_call_ids` from the entire original journal, not just active context.
- Implement `ToolExecutor` to add another isolation backend. Preflight must
  fail before provider dispatch when isolation is unavailable. Cancellation
  must contain descendants, and execution must retain resource limits.

## Invariants every extension must preserve

The loop checks recovery and executor preflight before calling a provider.
For each returned batch it validates all call IDs before any side effect.
For each tool it asks `admit`, persists `started`, executes (or records the
refusal), persists the result, then persists `settled`. A failed journal
write prevents execution. A call whose largest possible result might not fit in
the journal is recorded as not executed, like a refusal (#262). An `Ask` verdict without an approval route is a
refusal, never an implicit allow.

Embedders drive the same loop through `danso-runtime`: the in-process runner
executes `app::run` on a dedicated thread and cancels by dropping the run
future, which is the CLI's SIGTERM path. Descendant cleanup on that path is
covered by `scripts/test_host_execution.py`; the event ordering, body-free
error mapping and cancel/recovery contract are covered by
`crates/danso-runtime/tests/conformance.rs` over a loopback fake provider. Completed
history is context, never a replay queue. Cancellation can leave an unresolved
operation and must not be turned into an implicit success or manual ACK.

Long-task SIGUSR1 handling is owned by the CLI, but the runtime receives only a
process-local pause flag and observes it after a settled provider/tool boundary.
SIGINT/SIGTERM cancellation drops the run. While awaiting only a provider
response, a scoped cancellation guard appends `provider_interrupted` before the
session lock is released. It never covers assistant append/output, tool execution,
or response settlement. Only an interruption directly adjacent to its reservation
can become a paused task; ordinary requests remain blocked until explicit
`--resume-task`. SIGINT is recorded as `user_stop`, SIGTERM/SIGHUP as
`signal_termination` (the sender/intent is unknown), deadlines as `run_deadline`,
and unclassified embedding cancellation as `unknown`. No automatic resume exists.
SIGKILL, panic, missing markers, and failed/torn journal writes stay fail-closed;
old pending journals are not upgraded, acknowledged, or replayed.

Interrupted provider requests consume a cumulative request slot and measured run
time. Their token usage remains unknown, exposed as `unknown_usage_requests`
separately from `reported_tokens`; the latter is not an upper bound on remote
billing. A provider adapter can have made multiple bounded wire attempts within
one logical request. At three interrupted logical requests the task cannot resume,
even if other budgets remain. Explicit resumes preserve this count, request,
wall, token and repetition counters. There is no automatic retry/backoff loop to
reset across restarts. A wall-deadline interruption consumes the remaining wall
budget and cannot extend the task. Remote processing may continue after local
cancellation, so an explicitly authorized provider re-request may add cost.

Status includes an additive `recovery` object and unknown-usage count. Both bundled
Python consumers accept legacy status and validate the extension atomically;
older strict consumers require an update. Status inspection and runtime share
history/compaction/binding validation, with a read lock for inspection and the
existing exclusive session lock for execution. `long_task.rs` persists the creation, request, tool-batch and
stage records; status inspection validates the same ledger without creating or
mutating a session.

Limits belong at their enforcement boundary: discovered context in `context`,
prompt/context/turn limits in `runtime`, serialized provider bytes in the
provider, worker resources in the executor, and whole-run cancellation in the
process supervisor. Embedders calling `runtime::run` supply their own whole-run
timeout and cancellation supervisor; they must not assume CLI signal handling.

## Worker request-budget guidance

Every action request receives run-local system guidance with `remaining` (including
that request), `total`, and `summary_requests`. Checkpoint fragments and their
repair attempts consume the same `max_turns` allowance. After compaction the
runtime recomputes the guidance before checking the exact serialized request
size. It does not reserve extra requests or relax the existing exhaustion gate.

The guidance asks the worker to prioritize unfinished edits, required checks and
an accurate final report, and to leave a request for inspecting tool results.
With one request left, a tool response cannot receive a follow-up model response.
This is advisory: it neither proves task completion nor authorizes skipping
validation. Token and time limits are separate. Guidance is not journaled or
summarized; a resumed run starts with its own fresh budget. Offline tests verify
accounting and provider transport; improved live task completion is unproven.

## Executable example and regression gates

[`tests/extensibility.rs`](../tests/extensibility.rs) supplies a new scripted
provider, a private `probe` tool, a test executor, a recording output sink and
a failing journal adapter, without changing production runtime code. Tests
prove substitution works and that preflight failure, uncertain recovery,
journal failure and duplicate call IDs cannot cause repeated side effects.

Run the full existing gates after changing a contract:

```sh
cargo fmt --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo build --locked
cargo build --release --locked
python3 scripts/test_e2e.py
python3 scripts/test_compaction.py
python3 scripts/test_providers.py
python3 scripts/test_live_acceptance.py
python3 scripts/test_dev_check.py
python3 scripts/test_worker_checks.py
python3 scripts/test_dev_check_host.py
python3 scripts/test_ccc_node.py
python3 scripts/test_progress.py
python3 scripts/test_harness_eval.py
python3 scripts/test_eval_case.py
python3 scripts/test_eval_dispatch.py
python3 scripts/test_host_execution.py
python3 scripts/test_chatgpt.py
python3 scripts/test_chatgpt_refresh.py
python3 scripts/test_mcp.py
```

CI additionally re-runs the E2E suite against the release artifact
(`DANSO_BIN=target/release/danso`), because `README.md` tells users to build
`--release` and that profile disables the overflow checks and debug assertions
every other suite runs under. `dev_check.py --profile host` builds `--release`
but does not repeat the suite; the CI job is the gate for that.

The real-bubblewrap E2E suite continues to cover CLI behavior and the actual
Anthropic wire adapter. The Piri fixture test covers interchange. Adapter tests
complement these tests; they do not replace isolation or protocol evidence.

## Development check environments

Use `python3 scripts/dev_check.py --profile worker` inside a restricted coding
worker or bubblewrap tool. It runs the Python safety, mocked failure-report and
development-profile unit tests, without Cargo, network listeners or nested
bubblewrap. Its PASS explicitly covers only this subset.

Use `python3 scripts/dev_check.py --profile host` on a configured host
development backend with Cargo/rustfmt/clippy and functioning bubblewrap. This
runs all required checks and stops on the first failure, with no automatic
fallback to worker mode. The worker profile does not install or expose a Rust
toolchain, and cannot validate Rust changes or replace integration gates. Root
and system mount boundaries and bubblewrap network isolation remain unchanged;
host mode intentionally uses current-user filesystem/network permissions and
its larger development limits. A real-sandbox regression verifies that the
worker profile can run where the previous nested integration attempt failed.

#### Listing planned commands (`--list`)

`--list` prints exactly one JSON object to stdout with the shape
`{"profile":str,"executed":false,"commands":[{"argv":[str,...],"cwd":str},...]}`
and exits 0 without running any check or subprocess. The `argv` lists come from
the same `commands(profile)` source used for execution, in the existing order;
`cwd` is the repository root for the host profile and the `scripts/` directory
for the worker profile, matching where each command runs. Listing does not
validate a host toolchain or sandbox and does not replace the full host gates;
it only reports what a full run would attempt.

```sh
python3 scripts/dev_check.py --profile worker --list
```

```sh
python3 scripts/dev_check.py --profile host --list
```

`--list` and `--json` are mutually exclusive for either profile; combining them
exits 2 with no stdout. Without `--list`, behavior and return codes are
unchanged.

The opt-in [ccc-node auxiliary worker](ccc-node-worker.md) owns subprocess
supervision and native ccc-node event mapping outside the Rust agent loop.

`python3 -m unittest test_dev_check -v` (from `scripts/`) runs worker-safe
unit tests only. The real-sandbox case lives in `test_dev_check_host.py`, which
both the host profile and CI execute explicitly. Broad unittest discovery still
includes host-only modules; it is not a worker check.

`test_dev_check.OutputContract` checks the wrapper's existing non-`--list`
behavior with synthetic child checks. Plain worker/host modes preserve their
stdout banner and final PASS line; worker `--json` adds neither stdout nor stderr
on success. Child stdout and stderr stay on their original streams. A nonzero
child exit or start failure returns 1, emits the fixed stderr diagnostic without
raw exception text, and stops the remaining checks, including after a prior
check succeeded. Host `--json` rejects with exit 2 and no stdout or check effects.
The contract is part of both development profiles and CI, and can run alone:

```sh
cd scripts && python3 -m unittest test_dev_check.OutputContract -v
```

The host-only `test_dev_check_host.PipedOutput` complements these mocks with
real Python children and captured OS pipes on success and nonzero exit. It checks
that a flushed plain-mode banner arrives before child output; an in-memory
stream cannot expose this buffering regression. The child environment excludes
ambient credentials and Python unbuffered-output settings. No Cargo or provider
is invoked by these synthetic children.

These output checks do not assess generated-test coverage, documentation quality,
or model efficiency. Do not infer whole-task acceptance from their PASS or alter
a measured candidate to make it pass.

Bash tools start with `pipefail`: `failing_check | tail` returns a failure even
when `tail` succeeds. This preserves pipeline failure status without enabling
`errexit` or stopping later commands. `failing_check; echo done`, explicit
`|| true`, or disabling pipefail can still return success. It is not an execution
allowlist or test-result parser. A successful tool exit does not prove all checks
passed; inspect their results and distinguish attempted, passed, failed, and
omitted checks in reports. Early-closing consumers such as `head` can cause a
producer's SIGPIPE to make the pipeline fail; prefer bounded reads at the source.

### Worker check receipts and count comparison

`dev_check.py --profile worker` runs each configured unittest selector once and
emits a `DANSO_CHECK_RESULTS=` JSON line before the wrapper's PASS/FAIL outcome.
Each suite row identifies its selector and actual `tests_run`, `failure_events`,
`error_events`, `skipped`, `expected_failures`, `unexpected_successes`, and
`successful`. Top-level `tests_run` is the sum across this invocation's suites,
not the count for any one module. Subtest failures and class-setup errors are
**events**, not distinct failed tests; do not subtract them to invent a passed
count. A zero-test suite is unsuccessful. Skips and expected failures retain
unittest semantics and remain visible. Import failures produce error results;
exceptions raised directly during loading record zero runs and one error event.

Save a plain JSON receipt (test output and diagnostics go to stderr):

```sh
python3 scripts/dev_check.py --profile worker --json > worker-results.json
```

This option is worker-only; it does not claim Rust or host-gate test totals.
The runner still exits nonzero on unsuccessful tests. If execution is interrupted
or receipt emission fails, no complete receipt can be assumed.

Compare reported per-selector counts against a saved receipt without running
checks again. For example, this claim intentionally assigns the combined total
to a unit module; replace the illustrative counts with the report being audited:

```sh
python3 scripts/worker_checks.py --compare-counts \
  '{"test_live_acceptance.Safety":5,"test_live_acceptance.FailureReporting":8,"test_dev_check":19,"test_worker_checks":8}' \
  < worker-results.json
```

Comparison requires every selector exactly once, rejects malformed or
inconsistent receipts, and returns JSON differences. Exit 0 means counts match
**and** the recorded checks were successful; exit 1 means a count mismatch or
recorded failure; exit 2 means invalid input. It compares structured count claims,
not arbitrary model prose, and does not authenticate an edited receipt or rerun
old tests. Retain the receipt with its run evidence. Cross-run totals and repeated
checks are not deduplicated automatically. The configured worker selectors are
disjoint; callers extending them must keep that property.

#### Partial count comparison (`--compare-partial-counts`)

When a report claims only a subset of the receipt's selectors, use
`--compare-partial-counts`. Claims must be a nonempty JSON object whose keys are
selectors present in the receipt with nonnegative integer counts (booleans are
rejected). Like `--compare-counts`, it reads the same bounded plain receipt JSON
from stdin, never runs tests, and is mutually exclusive with `--json`,
`--compare-counts`, and positional test selectors. Invalid claims, unknown or
duplicate keys, or an invalid receipt exit 2 with no stdout JSON. Example
(adjust the counts to the report being audited):

```sh
python3 scripts/worker_checks.py --compare-partial-counts \
  '{"test_live_acceptance.Safety":5,"test_dev_check":4}' \
  < worker-results.json
```

The result JSON has the exact shape
`{"version":1,"counts_match":bool,"checks_successful":bool,"differences":[{"selector":str,"reported":int,"actual":int},...],"unreported_selectors":[str,...]}`.
`differences` includes only claimed mismatches; both `differences` and
`unreported_selectors` follow receipt suite order. Exit 0 requires **both** that
every supplied count matches **and** that the entire receipt is successful; a
failed suite that was not reported still forces exit 1. Note that
`counts_match: true` only describes the supplied claims — it does **not** mean
all selectors were reported; check `unreported_selectors` before treating a run
as fully accounted for. The same limits apply as for strict comparison: this is
a structured-count check, not receipt authentication or arbitrary prose
parsing; retain the receipt with its run evidence.

#### Extract original receipts from a journal

```sh
python3 scripts/worker_checks.py --extract-receipts < session.jsonl > receipts.json
```

This read-only mode accepts up to 16 MiB of UTF-8 JSONL on stdin. It never opens
journal paths, modifies a session, runs tests or resumes tools. It extracts only
complete `DANSO_CHECK_RESULTS=` lines from text blocks in original `message`
entries with role `toolResult`; user/assistant text and custom checkpoints are
ignored. Plain unmarked JSON output is not treated as a receipt.

Output is `{"version":1,"receipts":[...]}`. Each row contains `entry_id`,
`tool_call_id`, a 1-based `receipt_index` within that tool result, `tool_is_error`
and the validated `receipt`. All markers are retained in journal/block/line
order, including multiple checks in one shell call and failed checks. No latest
run is chosen, no cross-run total is calculated, and no repeated run is removed.
Tool status is independent of receipt status: a shell command can mask a failed
check, so auditing must inspect `receipt.successful` too.

Exit 0 means receipts were extracted, **not** that checks passed; exit 1 returns
an empty receipts list when none were found. Invalid JSON/UTF-8, duplicate JSON
keys or tool-result identities, malformed marked receipts, missing marked-result
status, and oversized input exit 2 without partial stdout. Non-finite JSON
numbers are rejected by all receipt parsing modes.

Select a specific row using its IDs and index, then pass only its `receipt` to
`--compare-counts` or `--compare-partial-counts`. For example, with `jq` installed,
this selects the first receipt of an explicitly chosen call and rejects zero or
multiple matches before extracting it:

```sh
jq -e '[.receipts[] | select(.tool_call_id == "CALL_ID" and .receipt_index == 1)] |
  if length == 1 then .[0].receipt else error("ambiguous or absent receipt") end' \
  receipts.json > selected-receipt.json
python3 scripts/worker_checks.py --compare-partial-counts \
  '{"test_dev_check":4}' < selected-receipt.json
```

Extraction is an offline evidence aid, not journal chain/operation validation,
receipt authentication, or permission to resume. A tool can print fabricated
markers and an edited journal can contain fabricated results. Keep the original
run evidence; normal runtime recovery remains the authority for resuming a
session. Bounded checkpoint excerpts cannot replace the original receipt.

The CLI defaults to host execution; see [execution modes](execution.md) for
permissions and Linux supervisor requirements. Existing isolation suites select
bubblewrap explicitly. `test_host_execution.py` is also required by the host gate.

## Explicit caller memory

`--system-context-file /absolute/private/memory.md` reads an owner-owned 0600,
single-link UTF-8 regular file outside the workspace, capped at 32768 bytes.
Every parent and file is opened without following symlinks. Files beneath the
executor's shared system mounts (/usr, /bin, /lib, /lib64), and files already
selected by project/skill discovery, are rejected. Invalid input fails
before journal creation or provider dispatch. The caller controls audience
routing and refreshes the file before each invocation; no new dependency is
introduced. Combined discovered and explicit context retains the 65536-byte cap.
When skill descriptions would exceed that combined budget, discovery falls back
to a complete names-and-locations catalog with an explicit omission notice.
Instructions, caller memory, skill files and stored memories are never truncated
or changed by this fallback. Small catalogs retain their original descriptions.
Native memory (`--memory read`) is fitted to the room left after the
instructions, the smallest complete catalog and caller context: its local-hot
block is cut to a hard cap, or the block is left out, and the run continues
with a `DANSO_MEMORY` record (#258, see `docs/memory.md`). The same rule runs
after per-request memory refresh. If instructions, all skill names/locations
and caller context still cannot fit, startup fails before journal creation or
provider dispatch.

Such a refusal also emits a size-only `DANSO_CONTEXT=<json>` record beside the
unchanged three-field `DANSO_ERROR` record (#257), so a caller can name the
cause without reproducing the run:

```text
DANSO_CONTEXT={"version":1,"reason":"context_budget","stage":"memory","limit":65536,"instructions_bytes":23411,"catalog_bytes":17562,"catalog_compact":true,"suffix_bytes":25921}
```

`stage` is `instructions` (discovered instruction files alone), `skills`
(instructions plus the smallest complete catalog) or `memory` (that prefix plus
native memory and explicit caller context, counted together in `suffix_bytes`).
`catalog_bytes` is the smallest complete catalog form tried and
`catalog_compact` says whether it was the names-and-locations form. The record
carries no path, skill name or context text; the human-readable error line is
unchanged.

The snapshot is reference data in the run-local system context. It remains
present after compaction and is reread on resume; it is not appended to user
history or directly copied into the journal. Model responses can still quote
memory. The flag does not enable project trust or mount this file for tools.
Host tools retain normal user filesystem permissions; this is not a sandbox.
No memory extraction, storage backend, or automatic recall search is added.

## Tool-free extraction calls

`--no-tools` advertises an empty tool list and rejects any tool call returned by
the provider before journaling the assistant call or starting an operation.
Executor preflight is skipped because no tool can run. Session recovery, provider
validation, time/request limits and usage accounting still apply. This flag is
run-local and must be supplied on every invocation. It does not suppress context
discovery: isolated callers should use an empty HOME/workspace and omit
`--trust-project`. Private extraction inputs can use `--system-context-file`
without putting their contents in command arguments.

## User-facing interim progress

`--progress-jsonl` also enables run-local Rust guidance for tool-enabled action
requests. It asks for concise updates in the user's language alongside the next
tool calls at the start, meaningful findings, verified checks and substantial
next steps. It distinguishes observations from completion and discourages raw
tool output, secrets, private reasoning and repetitive narration. The guidance
survives context refresh/compaction; it is not journaled as a user request and
adds no provider calls or tool effects. `--no-tools` extraction and final-only
`-p` retain their existing prompt behavior.

JSONL already flushes durable assistant messages before their tool execution.
Short and long-task real-pipe tests now pin that timing for intermediate text as
well as body-free tool events, while checking unchanged request counts. A
consumer must forward the assistant text from a `toolUse` message as an interim
message rather than buffering the entire run; user/tool/reasoning bodies are
not user-facing progress. The CCC adapter tracks this integration in
jinwon-int/ccc-node#1673; its draft-streaming switch is separate from completed
interim bubbles. Old consumers can continue to buffer final-only output.

This is milestone reporting, not token streaming or a timer-driven model call.
A provider or tool blocked inside a request cannot produce a new model-authored
update; the caller's existing elapsed-time/status heartbeat covers that gap.

## User follow-ups at a long-task checkpoint

`--resume-task --task-followup -- "new user message"` accepts an explicit new
user instruction at a validated `ready` or `paused` checkpoint. It appends that
message to the same conversation before the next model request. The original
creation record, elapsed runtime, request/token/repetition limits, tool-call IDs,
and unknown-usage interruption count remain intact. The latest instruction can
redirect the work or ask for status; it is not discarded in favor of a no-prompt
resume. Plain `--resume-task` still requires no prompt.

The native session writer lock and recovery validation run before appending the
follow-up. Pending providers without a durable interruption record, unresolved
tool effects, torn journals and exhausted budgets remain blocked. No timer,
startup scan, signal handler or provider retry invokes this mode automatically.
Embedders must select it only for a new user message, and probe `--task-followup`
before using it with an older binary. Read-only task status remains unchanged.
