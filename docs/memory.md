# Native memory (M1)

Danso's local long-term memory: an owner-only facts store with gated writes,
an in-process recall index with valid-time semantics, and injection-scanned
documents. It reimplements the audited ccc-node local-memory contract in Rust
with no Python, Node, Shell, or SQLite runtime dependency. Design source:
`jinwon-int/danso` issue #52 (§1–§13); the stage plan follows its §10.

## Status (stage plan, #52 §10)

| Stage | Scope | Status |
| --- | --- | --- |
| M1 | Storage + search core: `paths`, `scan`, `facts`, `recall`, `memory init/add/search/close/show/eval` | Done |
| M2 | Snapshot assembly + run integration (`snapshot.rs`, `--memory read`, dynamic budgets) | Done |
| M3 | Working-state + checkpoints (harness-written `working-state.md`) | Done (M1–M3) |
| M2½ | `--memory-refresh per-request` (runtime context hook) | Done |
| M4 | Distill extraction + journal + transactions (`--memory read-write`, `distill/drain/rollback`) | Done; #65 PR-1 fixed the read-write blocking defects, PR-2 unified manual add/close onto the rollback transaction, wired the audit ledger, and added the wiki-candidate queue |
| M5 | Scope diagnostics (`check`, audit ledger, legacy read) | Done. `--memory-legacy-read` and the `memory_requests` counter landed with #86; promotion landed earlier as `danso memory promote` (see Promotion below) |

## On-disk layout (§3)

```
$DANSO_MEMORY_DIR (default $DANSO_HOME/memory, i.e. ~/.danso/memory)
  <scope>/                            global | shared | private-<32 lowercase hex>
    memories/MEMORY.md, USER.md       stable, human-editable facts (0600)
    state/memory-facts.jsonl          fact records, one JSON object per line (0600)
    state/resume.md                   resume pointer (0600; written from M3)
    state/working-state.md            working state (0600; written from M3)
    state/.memory.lock                per-scope single-writer flock (0600)
```

Every directory is 0700, every file 0600, owner == euid, `st_nlink == 1`,
symlinks refused. Violations fail open on read paths (the source is skipped)
and fail closed on write paths. The one exception is the read-only legacy
lane (§9), a foreign tree Danso never created and never writes — see *Legacy
read lane* below.

## Fact records (§4.1)

One line = one canonical JSON object: sorted keys, compact separators, raw
UTF-8, trailing newline. The record is a superset of both ccc-node writer
variants; missing fields are filled with fixed defaults on load
(`schema_version` 1, `durability` volatile for task-progress else durable,
`source_rank` 1, `review` auto-local, `audience` from `privacy` else
`private`). Unparseable lines are preserved opaquely, never dropped. The file
read bound is 8 MiB; appends roll to the last 1000 lines; an append that
changes nothing never touches the file.

## Write gates (§4.2, fixed order)

1. **Mutable-ops filter** — operational state (commit SHAs, systemd counters,
   unit states, "정상 동작" claims) in `observation|context` facts is never
   stored; it is measured live, not memorized.
2. **Rank validation** — an extraction claiming rank 2/3 must cite a quote of
   ≥ 8 characters found verbatim in the transcript; otherwise it is demoted
   to rank 1 and marked `review: needs-human`. Demotion limits closing
   authority: lower-rank facts never supersede higher-rank ones.
3. **Decision reason** — `kind=decision` requires a non-empty `because`.
4. **Auto-supersede** — a completion-vocabulary fact closes exactly one
   same-subject progress-vocabulary fact (token overlap ≥ 0.4, rank
   ordering respected) via `valid_until = now` + `review: superseded` and
   records `supersedes`.
5. **Conflict review** — same-kind open facts with overlap ≥ 0.6 leave both
   facts open; the newcomer is stored as `needs-human`. Never auto-resolved.
6. **Dedup** — normalized text (ccc charset `[0-9a-z가-힣]+`) is unique,
   batch-inclusive.

## Recall (§4.3)

The index is derived in-process on every call — no on-disk index, no
index/source drift. Documents: `memory` (MEMORY.md/USER.md, boost 3.0),
`structured` (one record = one document, path `<facts>#L<n>:<id>`, boost 2.5),
`state` (resume/working-state, boost 0.5). A legacy lane contributes the
same three kinds at lower boosts (`legacy-memory` 2.0, `legacy-structured`
1.5, `legacy-state` 0.25) so a migration source never outranks the live tree.
Scoring is the ccc formula
(`token_hits×4 + phrase×3 + boosts`), the fuzzy lane is character 3-gram
containment ≥ 0.34 scored `sim×8`, and the lanes fuse with RRF (k = 60). BM25
tiebreaks and usage boosts are deliberately not ported.

Valid time: `valid_from` inclusive, `valid_until` exclusive; current mode
excludes future facts and partitions expired below still-valid (demoted,
never deleted); `--as-of` keeps only facts valid at that instant; undated and
malformed-window facts are kept conservatively with body-free signals. With
no explicit as-of, a natural-language time reference (`어제`, `N일 전`,
`지난주`, `in March 2025`, …) estimates one — absolute beats relative,
periods resolve to their end, ambiguity gives up — and the estimate is
reported in `temporal.nl_as_of`.

Retention TTLs from the ccc policy (volatile 14d, session-only 2d, week-scale
45d, durable ∞) drop stale volatile records from the index;
`decision|procedure|constraint` never age-expire; `rejected|superseded`
records stay in the file but out of the index.

## Injection scanner (§6.2)

Every memory document passes a scanner before use: invisible/control unicode,
credential shapes (GitHub/slack/AWS/JWT/bearer/key=value tokens, PEM blocks),
and imperative prompt-injection phrases are redacted in place — the block is
never dropped — and byte caps reserve the truncation marker inside the limit,
cut on a UTF-8 boundary. Audit metadata carries category names and byte
counts only (§6.4).

## Snapshot assembly (§5, M2)

With `--memory read` the run injects a managed block into the system context,
assembled once per run (per-run refresh; per-request refresh lands with a
later stage). Block order and caps follow §5.1 — resume (2000 B, omitted when
absent) → status line → `## Built-in MEMORY + USER` (4000 B, placeholder
`(memory files unavailable)`) → `## Working-state checkpoint` (2048 B, with a
`> STALE: …` first line once the file is older than 14 days, 0 disables) →
`## Local hot memory` (dynamic: `alloc = max(3000, max_bytes − 1000 − used)`,
`limit = clamp(alloc/180, 5, 25)`, placeholder `(local hot memory disabled or
no hits)`).

The local-hot block follows §4.4: a counts-only review warning header, every
open constraint first (never budget-dropped), then query matches in ranking
order and newest-first fill, assembled with skip-then-fill where the first
fact line is always kept. Observations never enter the snapshot; needs-human
facts stay visible and marked; volatile facts carry `⟳` and a single
`⟳ live-check …` guidance line.

The managed block (§5.2) wraps the snapshot with the audited markers
(`ccc-node:codex-memory:begin/end`), the body SHA-256, `materialized-at`, the
`danso-native-v1` working-state policy, and the untrusted-data policy lines.
A stored file that itself contains the markers is a forgery and aborts the
injection with a `memory` failure. The block is capped at 32768 bytes, and
the combined system context (memory + caller `--system-context-file`) is
validated against 65536 bytes. Memory OFF is byte-identical: `--memory` off
never touches the context.

`--memory-max-bytes` is a target, not a cap: the hot block keeps its 3000-byte
floor and its first fact, so a block can exceed it. Memory is the only optional
part of the combined context, so the block is fitted to the room the
instructions, the smallest complete skill catalog and caller context leave
(#258). A block that fits is injected unchanged. Otherwise the hot block is
rebuilt under a hard cap — heading, warning and live-check lines included, no
forced first fact, placeholder `(local hot memory omitted to fit the context
budget)` — and when even the fixed parts do not fit the block is left out and
the run continues. Either case emits a size-only stderr record on a
successful run, and per-request refresh applies the same rule:

```text
DANSO_MEMORY={"action":"reduced","reason":"context_budget","room_bytes":9120,"version":1}
```

`action` is `reduced` or `omitted`; the record carries no path or memory text.

## Promotion (§7 follow-up)

`danso memory promote --from private-<32 hex> --fact distill-<12 hex>` copies
one private fact into the shared store as `review: "explicit-promotion"` with
`promoted`/`private-to-shared` tags, a deterministic promotion id
(`promotion-` + `sha256("ccc-memory-promotion-v1" ‧ NUL ‧ scope ‧ NUL ‧
fact_id)[:24]`), a destination id (`promoted-` + `sha256[:16]`), and an audit
trail under the shared state. Repeats verify and report `promoted: false` —
never duplicated, never automatic.

## Distill pipeline (§4.5–§4.7, M4)

A headless run with `--memory read-write` (`danso --cwd … --session … -p …
--memory read-write`; there is no `run` subcommand, "`danso run`" on this
page means that invocation) registers a pending extraction job on a
final answer or turn-budget exhaustion (`--memory-distill queue|inline|off`;
inline drains one job after the run). `danso memory distill --session
<path>` enqueues explicitly; `danso memory drain` claims pending jobs and
runs the one-turn tool-free extraction over the production provider
(env-selected, one STRICT retry), validates the output against the ccc
`codex-distill-extraction-v1` contract plus the Danso `source`/`quote`
extensions (bounds, duplicate keys, NaN/Infinity, credential and directive
patterns, provenance identity, decision reasons), applies the §4.2 write
gates, and commits both targets through the crash-recoverable
`ccc.local-memory-rollback.v1` transaction: prepared → committed with the
pre-image retained as the single undoable head, recovery completing forward
or restoring atomically, `danso memory rollback --action <32hex>` restoring
the newest head after a full post-image CAS check. Failures classify from
the provider failure kind and HTTP status only (auth 6h, quota until
01:00 UTC, rate-limit 30 min, model 6h, exponential otherwise, capped at
4 h, dead-letter after five failures, 48 h age limit, transcript-change
dead-letter) with a scope-wide cooldown for hard classes.

### Running the queue (§4.7 (a), #87)

A run only ever enqueues; `--memory-distill inline` drains a single job right
after the run. Nothing else consumes the queue on its own — Danso has no
built-in scheduler at this stage (that is #33's service mode). The supported
way to keep the queue moving is an **external trigger** that runs
`danso memory drain` periodically.

cron:

```cron
*/30 * * * * /usr/local/bin/danso memory drain --max-jobs 3 >>~/.danso/drain.log 2>&1
```

systemd timer (`danso-drain.timer` + `danso-drain.service`):

```ini
[Timer]
OnBootSec=5min
OnUnitActiveSec=30min
```

Every 30 minutes is a reasonable default: a job is only created at the end of
a run, at most one per run, and the three-exchange gate drops trivial
sessions, so the queue grows slowly. Shorten it if runs are frequent and
recall staleness matters; lengthen it freely, because nothing expires before
the 48-hour age limit.

**Overlapping drains are safe**, which is what makes a fixed schedule usable
without a wrapper lock:

- each job is claimed under an exclusive `flock` on `<job_id>.json.lock`, so a
  second drain skips a claimed job rather than duplicating it;
- hard failure classes write a scope-wide cooldown, so a fleet of drains backs
  off together instead of each discovering the same 401 or quota exhaustion;
- a job retired by one drain is moved to `dead/`, and a concurrent retirement
  of the same job is a no-op rather than a double write.

Tests pin the first point directly (`two_concurrent_drains_cannot_claim_the_same_job`).

### Usage limits (§4.7 (b), #87)

Danso enforces **no local extraction quota**, by decision. The real ceiling is
the provider subscription, and consumption is already bounded by construction:
at most one job per run, the three-exchange gate, five failures or 48 hours to
retirement, and the §4.7 backoff table with scope-wide cooldowns for auth and
quota classes. Exhausting the subscription surfaces as 401/429, which the
existing backoff already absorbs and retries.

A local daily cap would only buy one thing — stopping background extraction
from consuming quota a foreground run wanted — and the per-run job bound
already caps the worst case. If a scheduled drain is ever observed competing
with interactive work for quota, a lightweight cap becomes worth revisiting.

### Cancellation and abnormal exit (§4.7 (d), #87)

`claim` never writes to the journal record. A drain that dies mid-extraction
— SIGINT, SIGKILL, a panic, power loss — therefore leaves:

- **the lock released**, because the kernel closes the fd; `Drop` running is
  not required. The `.lock` file itself stays on disk and is harmless: the
  next claim reopens it rather than being blocked by it;
- **the record byte-identical to when it was enqueued**. In particular
  `fail_count` does not advance.

That second point has a consequence worth stating plainly: **the five-failure
cap cannot end a crash loop.** It counts reported failures, and a crash
reports nothing. An input that reliably kills the process will be retried by
every drain until the 48-hour age limit retires it. The age limit is the only
terminator for that case. There is no lease, no claim timestamp and no stale
claim reclamation — the flock is the entire mechanism, which is sound on one
host but assumes a filesystem where `flock` means something (not NFS).

A crash *between* the commit and `journal::complete` replays the job. The
commit is idempotent, so the replay adds no duplicate facts — but it does
spend another extraction request, which `DANSO_BUDGET.memory_requests` makes
visible. A crash during the transaction's prepared stage is recovered by the
`ccc.local-memory-rollback.v1` forward/rollback path.

`DrainReport.dead` counts jobs retired during the drain. Before #87 the field
existed but was never incremented, so a drain that retired jobs still
reported `dead: 0`.

### Extraction request accounting (§4.6)

Extraction requests are ordinary provider requests: their tokens and their
request count are aggregated into `DANSO_USAGE` like any other request. On top
of that they are counted separately, so the share of a run's spend that went to
background extraction is visible.

- `DANSO_BUDGET.memory_requests` — extraction requests made during the run,
  including the STRICT re-ask, which is a second request and counts again. A
  request is counted before dispatch, so one that fails mid-flight still counts.
- `danso memory drain` reports `memory_requests` in its JSON summary. The CLI
  drain has no run to attach usage to, so this is the only place its request
  cost is visible. The value is that drain's delta, not a run-to-date total.

The counter deliberately does **not** appear in `DANSO_USAGE`. That record is
emitted verbatim as `PIRI_USAGE`, whose field set is fixed by the Piri schema
(`docs/v0.md`); widening it would break the portable contract. This matches
`summary_requests`, which is reported the same way for the same reason.

Because `memory_requests` counts a subset of `requests`, the two must never be
added together to estimate spend.

## Diagnostics (§6.4, M5)

`danso memory check` (always JSON; it takes no `--json` flag) reports
body-free scope state: record counts
(open/closed/needs-human/constraints), journal pending/dead counters, the
cooldown state, rollback head/action counts, and file presence. The audit
ledger `state/audit.jsonl` records `MemoryCommit` and `DistillJob` events
(category names and counts only, 1 MiB rotation). The session id is hashed
wherever it must appear; fact bodies and raw session ids never enter
diagnostics.

## Legacy read lane (§7–§9, #86)

`--memory-legacy-read <abs dir>` merges a read-only ccc tree into recall. It
is off by default; without it the memory paths are byte-for-byte what they
were before.

The directory is the tree root, laid out the way a ccc node lays out
`~/.claude`:

```
<dir>/state/memory-facts.jsonl    both writer variants (§4.1 defaults-fill)
<dir>/state/resume.md
<dir>/state/working-state.md
<dir>/memories/MEMORY.md, USER.md
```

That is the same shape as a Danso scope directory, so every derived path
follows without a special case.

**Read matrix (§7/§8).** Allowed for `global` (the CLI default, and the main
migration case) and for `private-*`. Refused for `shared`: the M5 completion
rule is that a shared run never opens a personal or legacy tree, so the
combination is a configuration error rather than a silently ignored flag.
Lanes merge in the order `private → shared → legacy`.

**Dedup.** The legacy tree is usually what the live tree was migrated from,
so the same fact sits in both under different ids. Documents and facts are
deduplicated on the normalized text the write gates already use, and the
earlier (live) lane wins. Legacy sources also score below their live
counterparts, so a stale copy never outranks the current one.

**`resume.md` and `working-state.md` are fallbacks, not additions.** The live
file wins outright; the legacy one is used only when the live tree has none.
Two conflicting "current" states side by side would be worse than one. A
legacy working state is marked as such in the snapshot.

**Permissions (§6.1).** Danso's own state must be exactly 0600, because
Danso created it and can promise that. A legacy tree is foreign: the ccc
hooks own it, and they do not all write 0600 — a real ccc node keeps
`working-state.md` at 0644, and it is the most frequently updated file in the
tree. Requiring 0600 there would silently drop it. What still matters for a
file Danso reads and injects is integrity, not secrecy, so the legacy lane
requires owner-owned and not group- or world-*writable*, and accepts any read
bits. Symlink, hardlink and owner checks are unchanged. Violations are
fail-open per source (§5.1): the offending file is skipped, the rest of the
lane still reads.

**Never written (§9).** The ccc hooks are still writing that tree, so it has
exactly one writer and it is not Danso. The lane refuses every write path,
and the tests prove read-only by byte and mtime comparison rather than by
inspecting the call graph.

## Working state (§5.3, M3)

The harness — not the model — records `state/working-state.md`:
- on every compaction, the checkpoint's five fields (objective / constraints
  / changes / tests / pending) are rendered into the file, after the
  previous state is preserved as a PreCompact copy under
  `state/checkpoints/working-state-YYYYMMDD_HHMMSS.md` (newest 30 kept by
  mtime);
- when a run finishes, the first 2048 bytes of the final answer are recorded
  in a `## last final answer` section, the pending list is resolved, and an
  archived copy lands in `state/session-archive/working-state-<sha256[:24]>.md`.

Writes are fail-closed (an unwritable tree fails the run), the rendered text
passes the injection scanner, and the session journal is never touched. The
STALE read-side warning lives in the snapshot (§5.1).

## CLI (§8 M1 subset)

```
danso memory init                              # create the scope tree + templates
danso memory add --kind K --text T [--because B] [--subject S] [--valid-from F] [--valid-until U]
danso memory search <query> [--as-of ISO] [--limit N] [--json]
danso memory close --fact <id>                 # valid_until = now (reversible, idempotent)
```

Manual `add`/`close` writes go through the same crash-recoverable rollback
transaction as distill commits (#65 §1.5): the memory-rollback lock
serializes them, the write leaves an undoable head, and both record
body-free `MemoryCommit` ledger events. Read mode (`--memory read`) injects
only — it never writes working state, checkpoints, session archives, or the
journal (§8).
danso memory show                              # M1 snapshot preview (fixed caps)
danso memory eval --golden | --scenario        # built-in fixture suites, pinned clock
```

Root: `--memory-dir` or `$DANSO_MEMORY_DIR` (default `$DANSO_HOME/memory`,
`~/.danso/memory` unless `DANSO_HOME` is set);
scope: `--scope global|shared|private-<32 hex>`. Configuration errors exit 2;
runtime refusals exit 1. Read rules (§7): a private scope reads its own tree
plus `shared`; `shared` and `global` never open another tree.

The headless run (`danso --cwd … --session … -p …`; `danso run` above is
shorthand for it, not a subcommand) gains `--memory off|read|read-write` (read-write registers
pending distill jobs; extraction runs via drain), `--memory-distill
queue|inline|off`, `--memory-refresh per-run|per-request` (per-request
re-assembles the context right after each compaction through a
memory-agnostic runtime hook), `--memory-dir`, `--memory-scope`,
`--memory-query` (default: task + cwd + git branch/changed paths, capped at
1400 bytes), `--memory-max-bytes` (1..=24576, default 12000),
`--memory-as-of` and `--memory-legacy-read <abs dir>` (read-only legacy ccc
tree; refused with `--memory-scope shared`). `danso memory` accepts
`--memory-legacy-read` as a global flag too, so `search`/`show` see the same
lanes a run does. Memory configuration failures are configuration errors
(exit 2, category `memory` for assembly failures such as marker forgery).

## Evaluation

`danso memory eval --scenario` (9 cases from the ccc suite) gates on
recall@5 ≥ 0.8, p@1 ≥ 0.6, and temporal-current, volatile-exclusion and
temporal-semantic accuracies of exactly 1.0; `--golden` (5 cases) gates on
recall@5 ≥ 0.8 and p@1 ≥ 0.6. Fixtures are synthetic and copied from ccc-node
(`tests/fixtures/memory/README.md` documents the origin); the evaluation
clock is pinned so the gates are deterministic.
