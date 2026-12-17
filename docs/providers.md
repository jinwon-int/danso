# Model providers

Select the service with `--provider`; `--model` is always explicit. The original
Anthropic path remains the default. These adapters use the same runtime,
four builtin tools, sandbox, budgets, usage output, durable operation gates and
token-streaming output. Text deltas are delivered to the output sink only; the
completed assistant message remains the sole journal entry and source of tool
effects.

The runtime requests whole responses by default and delivers interim text at
durable message boundaries (issue #98 a). Setting `DANSO_PROVIDER_STREAM=1`
opts the runtime into provider SSE ingestion (issue #98 b): deltas stream to
the sink as they arrive, the boundary emits only the completion marker, and
the final answer is not re-printed after it was streamed.
The original three paths are tested against local HTTP fixtures. Real-account
use so far is GLM only: the ccc-node#1913 fleet canary ran `glm-5.3-flash`
(Z.AI coding endpoint, `DANSO_PROVIDER_STREAM` on) for real turns on one node
from 2026-09-22 to 2026-09-25 — 24 of 36 turns succeeded, and the canary was
judged a fail on the two causes split out into #180 (the SSE 1 MiB response cap
and Z.AI quota 429s, both addressed there). No real-account acceptance has
been recorded for `anthropic` or `openai`; no API access is inferred from a
model name.

| Provider | Wire API | Credential environment variable | Base URL environment variable | Default base (suffix appended) |
| --- | --- | --- | --- | --- |
| `anthropic` | Anthropic Messages | `ANTHROPIC_API_KEY` | `DANSO_ANTHROPIC_BASE_URL` | `https://api.anthropic.com` (`/v1/messages`) |
| `openai` | OpenAI Responses | `OPENAI_API_KEY` | `DANSO_OPENAI_BASE_URL` | `https://api.openai.com/v1` (`/responses`) |
| `glm` | Z.AI Chat Completions | `ZAI_API_KEY` | `DANSO_GLM_BASE_URL` | preset, see "GLM profiles" below (`/chat/completions`) |

Supply credentials through your existing environment mechanism. The original API-key adapters do not read login files. The separate opt-in
`openai-codex` adapter below reads an explicitly selected Codex file; no adapter
automatically discovers credentials or infers OAuth flows.
Changing a base URL authorizes that destination to receive the corresponding
key and task content. Use an API base, not the complete method URL. GPT/GLM bases
reject URL credentials, query strings and fragments; only HTTPS or literal
loopback HTTP is accepted. Redirects and automatic retries are disabled.
A GLM Coding Plan or regional service may require a different documented base
and credential; choose them explicitly, never infer them from the model name.

Example invocations (session parent must already exist and be outside the
workspace):

```sh
# OPENAI_API_KEY supplied externally; model must be available to the account.
target/debug/danso --provider openai --model gpt-5.6-luna \
  --reasoning-effort max --cwd /path/to/repo --trust-project \
  --session /path/to/sessions/gpt.jsonl -p 'Explain this repository'

# ZAI_API_KEY supplied externally; choose a supported tool-capable GLM model.
target/debug/danso --provider glm --model YOUR_GLM_MODEL \
  --cwd /path/to/repo --trust-project \
  --session /path/to/sessions/glm.jsonl -p 'Explain this repository'
```

## GLM profiles (issue #70 C)

`--glm-endpoint <general|coding>` (env `DANSO_GLM_ENDPOINT`, default
`general`) selects a documented preset: `general` →
`https://api.z.ai/api/paas/v4`, `coding` → `https://api.z.ai/api/coding/paas/v4`.
An explicit `DANSO_GLM_BASE_URL` wins, but when both are set and disagree the
invocation fails closed as a configuration error. `--glm-thinking
<enabled|disabled|omit>` (env `DANSO_GLM_THINKING`, default `enabled`) toggles the
GLM `thinking` body field. `omit` sends no `thinking` field at all: use it with
an explicit `DANSO_GLM_BASE_URL` for an OpenAI-compatible host that serves GLM
models but rejects Z.AI's vendor extension (Venice answers HTTP 400
`unrecognized_keys: thinking`). Reasoning is then steered by
`--reasoning-effort` alone, using the values that host accepts.

`DANSO_GLM_VOLATILE=<head|tail>` (default `head`; issue #217) places the
per-request budget guidance (`remaining=N`). `head` keeps today's single
leading system message `stable + "\n" + volatile`. `tail` sends only the
stable part first and the guidance as one trailing system message after the
history, so the history prefix stays byte-identical between requests and can
be a prompt-cache hit. Any other value fails closed. `tail` stays opt-in until
the A/B in [staged-context.md](staged-context.md) adopts it.

| Profile | Recommended invocation | Notes |
| --- | --- | --- |
| `glm-5.3-flash` | `scripts/danso-glm` (≡ `--provider glm --model glm-5.3-flash --glm-endpoint coding --reasoning-effort low --max-turns 48 --provider-timeout-seconds 120`) | Fast lane; the native provider/model compaction default is used unless an explicit threshold is supplied. Apply `--repeat-limit 3` when it repeats identical reads. |
| `glm-5.3` | `--provider glm --model glm-5.3 --glm-endpoint general --reasoning-effort medium` | Thinking-enabled default profile. |

## Provider/model request budgets

The native adapters select an operational token estimate before building their
HTTP transport. The request budget is `floor(context_tokens × 70%) ×
bytes_per_token`; the default compaction threshold is that budget minus 32 KiB.
The table is intentionally an estimate rather than a provider guarantee. Exact
serialized request bytes, including JSON escaping and provider fields, remain
the final admission check.

| Provider | Model prefix | Context estimate | Bytes/token | Request budget | Default compaction threshold |
| --- | --- | ---: | ---: | ---: | ---: |
| `anthropic` | `claude-opus-4*`, `claude-sonnet-4*`, `claude-3-7-sonnet*`, `claude-3-5-sonnet*` | 200,000 | 4 | 560,000 | 527,232 |
| `anthropic` | other models | 128,000 | 4 | 358,400 | 325,632 |
| `openai` | `gpt-4.1*` | 1,000,000 | 4 | 2,800,000 | 2,767,232 |
| `openai` | `gpt-5*` | 400,000 | 4 | 1,120,000 | 1,087,232 |
| `openai` | `o3*`, `o4-mini*` | 200,000 | 4 | 560,000 | 527,232 |
| `openai` | `gpt-4o*` or other models | 128,000 | 4 | 358,400 | 325,632 |
| `openai-codex` | `gpt-5*` | 400,000 | 4 | 1,120,000 | 1,087,232 |
| `openai-codex` | `o3*`, `o4-mini*` | 200,000 | 4 | 560,000 | 527,232 |
| `openai-codex` | other models | 128,000 | 4 | 358,400 | 325,632 |
| `glm` | `glm-5.3-flash*`, `glm-5.3*` | 200,000 | 4 | 560,000 | 527,232 |
| `glm` | `glm-4.5*` | 131,072 | 4 | 367,000 | 334,232 |
| `glm` | other models | 128,000 | 4 | 358,400 | 325,632 |

The 32 KiB reservation is the existing `MANAGED_BLOCK_MAX_BYTES` cap for one
fully rendered memory snapshot. The former 131,072-byte CCC default was a fixed
four-times-32-KiB heuristic, not a model context measurement; recomputing the
reservation from each selected budget keeps the snapshot injectable without
forcing every model down to roughly 32 KiB of context. An explicit
`--compact-at-bytes` value may lower the threshold, but cannot exceed the
provider/model budget after this reservation.

Context-window and maximum-output values are service claims that Danso does not
verify: out-of-range output caps surface as the provider's own 400 without
automatic adjustment (issue #69 A). Update the operational table when provider
documentation changes. The coding-plan quota windows (5h/weekly) are
operator-managed upstream. A transient 429 is retryable under the bounded wire
retry (issue #67 B); once retries are exhausted the run ends with exit code 3
and the `DANSO_PROVIDER http_status=429` record is available to the bridge for
quota bookkeeping. Pass `--provider-retries 0` where a single attempt is
preferred. Z.AI quota/subscription 429s are **not** retried at all — they fail
the turn on the first response (#180 part 2; see
[Optional Z.AI HTTP diagnostics](#optional-zai-http-diagnostics) and
[Z.AI 429 operator actions](#zai-429-operator-actions)).

`scripts/danso-glm` execs danso with the flash profile above; `ZAI_API_KEY`
must exist in the environment and `DANSO_GLM_MODEL` optionally swaps the
model. Extra arguments are forwarded, so a later `--model` in argv wins.

## Protocol details and limits

- Anthropic uses Messages SSE. Text deltas are rendered through the sink while
  tool-input JSON stays buffered; truncated, failed or incomplete streams do
  not journal an assistant message, retry the body, or dispatch a tool.
- OpenAI uses Responses SSE with `store: false`, the configured output-token cap
  (default 16384, `--max-output-tokens`; issue #69 A), and
  `include: ["reasoning.encrypted_content"]`. Validated text/refusal deltas
  are sink-only; function arguments remain buffered until the completed
  response is validated. It exposes only local
  function tools. Tool schemas use `strict: false` to preserve optional builtin
  parameters. Hosted tools are not enabled.
- The complete supported OpenAI output sequence (message, function call,
  encrypted reasoning) is kept in the assistant message's `dansoOpenAIOutput`
  field. The adapter verifies its visible content/calls match the Pi transcript
  before resending it. Responses must be completed; unsupported output items,
  missing opaque reasoning, malformed calls and incomplete batches fail before
  any tool executes. An OpenAI session missing its preserved output fails closed.
- GLM uses streaming Chat Completions with the configured output-token cap
  (default 16384, `--max-output-tokens`), `stream_options.include_usage`, and
  `thinking: {type: "enabled"|"disabled", clear_thinking: false}`
  (`--glm-thinking`; issue #70 A; `omit` leaves the field out). This targets the GLM-4.5+
  thinking/tool-capable protocol. Returned `reasoning_content` is stored in
  `dansoGlmReasoning` and forwarded verbatim. It is not rendered as final text.
  Tool arguments accept both JSON strings and the object form shown in Z.AI's
  API reference. Consistent `stop`/`tool_calls`/`length` finishes are accepted;
  a terminal `length` finish maps to the shared `max_tokens` diagnosis
  (issue #69 B).
- `--reasoning-effort` is optional for OpenAI/GLM and otherwise leaves the service
  default intact. Accepted spellings are `none`, `minimal`, `low`, `medium`,
  `high`, `xhigh`, `max`; actual support depends on the chosen model/service.
  An unsupported combination fails without fallback or retry. Anthropic rejects
  this option because its current adapter does not implement thinking.
- Resume with the same service/model to retain provider-specific reasoning
  semantics. Other providers receive only the portable text/tool context;
  cross-provider reasoning migration and automatic failover are not implemented.
  The new metadata is a Danso extension; this is not a claim of complete Pi
  reasoning interchange compatibility.
- Input usage includes cached tokens in the upstream APIs. Danso subtracts the
  cache portion from normalized `inputTokens`, counts it in `cacheReadTokens`,
  and keeps `totalTokens` free of double counting. Per-response and cumulative
  arithmetic are checked; overflow fails without changing the last valid summary. Cost remains unknown (zero
  solely for Piri schema compatibility).
- The serialized request is hard-capped at the selected provider/model budget
  above, buffered responses remain capped at 1 MiB, SSE ingestion is bounded
  to a 16 MiB transfer sanity cap (SSE framing multiplies the same decoded
  output, so the transfer bound is separate from the token contract), and
  HTTP transport is 180s by
  default. With no override, [context compaction](compaction.md) starts at the
  derived threshold and preserves the journal while starting a fresh provider
  reasoning context. The CLI run/turn/tool limits still apply.

## Offline verification

```sh
cargo build --locked
python3 scripts/test_e2e.py
python3 scripts/test_providers.py
python3 scripts/test_live_acceptance.py
```

Provider fixtures cover auth/paths, all four tools, preserved reasoning, usage,
resume without replay, malformed/incomplete batches, duplicate call IDs,
response byte caps, ordered SSE deltas, cancellation without replay, HTTP
failures, redirect rejection and pre-dispatch config/history errors. See [live
acceptance](live-acceptance.md) for the separate
operator-invoked canary.

Protocol references checked for this implementation:

- [OpenAI official function calling guide](https://developers.openai.com/api/docs/guides/function-calling)
- [OpenAI Responses create reference](https://developers.openai.com/api/reference/resources/responses/methods/create)
- [Z.AI Chat Completion reference](https://docs.z.ai/api-reference/llm/chat-completion)

## Provider transport diagnostics

All three API-key adapters use the bounded shared HTTP transport with a default
180-second total request deadline and a separate 10-second connection deadline.
The latter includes establishing the connection (DNS/TCP/TLS); it is not a
reason to retry automatically. The ChatGPT subscription adapter keeps its
explicit authentication flow while using the same selected request timeout.

Transport failures now include only static labels and measured numbers:

```text
provider request timed out: phase=before_response_headers elapsed_ms=60001 request_bytes=30502
```

- `connect`: reqwest classified the failure as connection establishment.
- `before_response_headers`: failure before complete headers without a
  connection classification; this label alone does not prove server slowness.
- `response_body`: headers arrived, but reading the body failed or timed out.

`elapsed_ms` is measured from dispatch with a monotonic clock; `request_bytes`
is the serialized JSON body length. Errors contain no URL, key, request/response
body, or underlying exception text. Redirects, byte limits and usage accounting
remain unchanged; retryable failures follow the bounded wire retry
(issue #67 B, see docs/v0.md).

For a typed HTTP transport failure, the CLI also emits one optional body-free
record alongside the unchanged `DANSO_ERROR` record:

```text
DANSO_TRANSPORT={"version":1,"phase":"response_body","elapsed_ms":60001,"request_bytes":30502,"attempts":1}
```

Its exact keys are `version`, `phase`, `elapsed_ms`, `request_bytes`, and
`attempts` (HTTP attempts including the first; the integrations adapter
validates 1..8).
`phase` is one of `connect`, `before_response_headers`, or `response_body`;
the numeric fields are nonnegative bounded integers. The record is emitted only
for typed native HTTP transport failures, never for HTTP status or response
validation errors. The ccc-node adapter treats it as optional and ignores a
missing or invalid record while preserving the terminal category and no-replay
behavior.

On 2026-09-06, two direct diagnostic requests returned HTTP 200: a small control
request in 1.96s and a 30,502-byte action request reconstructed from the saved task
context in 10.24s. DNS/TCP/TLS each took under 0.06s; header waits were 1.85s and 10.15s.
The timed probes used HTTPS/1.1 and a 180s upper bound, and executed no returned
tool calls. They did not reproduce the earlier 60s timeout, so its cause remains
unconfirmed. The current 180s default is an owner-selected usability budget;
it is not a claim that those probes established a service-side latency fix.

## Request timeout override

`--provider-timeout-seconds 120` sets the total time for each provider HTTP
request, including response-body reads. It applies to Anthropic, OpenAI and GLM,
including checkpoint summarization and its one permitted format repair. The
default is 180 seconds; accepted values are 1..300. The connection limit
remains 10 seconds, capped by the shorter total when applicable.

This is separate from `--timeout-seconds`, which bounds the entire CLI run,
and `--tool-timeout-seconds`, which bounds each tool. A longer provider timeout
does not extend either limit or add retries. The option must be passed again
on resume; sessions do not persist runtime timeout configuration.

Example for a bounded GLM experiment: add `--provider-timeout-seconds 120
--timeout-seconds 600` to the normal invocation. This enables comparison, not
a claim that extending the timeout fixes service latency or task completion.

## ChatGPT subscription

`--provider openai-codex` keeps Danso's runtime, four tools, journal and execution
backend. It does not invoke Codex or Pi to perform tasks. No additional runtime
package is required. Initial login uses the official Codex device flow; the
operator must provide `DANSO_CHATGPT_AUTH_FILE` explicitly. The ordinary Codex file path stays read-only with no refresh. Explicitly adopted
Danso stores support bounded renewal as described below. No API-key fallback,
credential discovery, token printing or model-request retry occurs. Telegram
authentication selection remains a separate integration step.

```sh
# Existing isolated Codex login completed by the operator; use its auth.json.
export DANSO_CHATGPT_AUTH_FILE=/private/codex-login/auth.json
target/debug/danso --provider openai-codex --model gpt-6-astra \
  --reasoning-effort medium --cwd /path/to/repo --trust-project \
  --session /outside/repo/session.jsonl -p 'Explain this repository'
```

The file must be a regular, single-link, current-user-owned file up to 64 KiB;
its immediate parent and file must be owner-only. All path components reject
symlinks. The adapter reads only the explicitly selected credential source (and managed
store coordination files when explicitly adopted). For read-only mode its access token
must contain an account ID matching the saved account and an expiry more than
60 seconds in the future. Decoding JWT metadata is not signature validation;
the service authenticates the bearer. An expired token stops before model
requests: renew using Codex login in that isolated home and retry explicitly.
Authentication is re-read before every model request; a changed account stops
an in-progress run. Read-only mode sends no refresh token. Keep auth outside the
workspace; host-mode tools retain the invoking user's host permissions.

Requests go to `https://chatgpt.com/backend-api/codex/responses`, using the
subscription access token and account header, with `store:false` and SSE.
`DANSO_CHATGPT_BASE_URL` permits that exact production base or literal-loopback
HTTP test fixtures only; no arbitrary HTTPS token destinations. An explicit
loopback override authorizes the local fixture to receive credentials/content.
Never use a real login in fixture tests. Ordinary `OPENAI_API_KEY` and
`DANSO_OPENAI_BASE_URL` are ignored for this adapter.

Bytes through the terminal event are bounded by the SSE transfer cap (16 MiB)
and the normal provider
timeout. The first validated `response.completed` or `response.done` response
ends the request, without waiting for the SSE connection to close. Failed,
incomplete, truncated or unknown events before completion fail before any
returned tool executes. Duplicate terminal events already in the received
buffer fail; future bytes after a terminal response are not consumed.
Completed `response.output_item.done` items are retained by output index. When
the terminal response has an empty or omitted output list, these complete items supply the
answer and opaque reasoning history. Reconstruction requires contiguous indices
from zero, and duplicate indices always fail. A nonempty terminal output list
remains authoritative and must agree with every retained completed item; it does
not require a separate done event for every terminal item.
The existing OpenAI output and opaque-reasoning validation still applies.
Validated text/refusal deltas are sink-only and no streamed delta is executed.
Usage reports `openai-codex` and
`openai-codex-responses`; terminal usage must be valid. The service's subscription
request does not use the Platform adapter's `max_output_tokens:4096`; this
adapter enforces byte, request deadline and run/turn limits, not a 4096-token
server output cap. Token-based dispatch evaluation must account for this
separately. Subscription model access/quality has not been verified by these
synthetic tests; an authenticated login alone proves neither inference access
nor availability of a particular model.

Implementation evidence (public source, not a general Platform API guarantee):
- OpenAI authentication: https://learn.chatgpt.com/docs/auth
- Codex file schema and auth management at
  https://github.com/openai/codex/tree/5ecb3afd1bf405149e2159bfda50093b0c1b5fab/codex-rs/login/src/auth
- Pi subscription transport reference at
  https://github.com/earendil-works/pi/blob/9767ba275f3e9a5ee0f5c5342249b629ab1b2282/packages/ai/src/api/openai-codex-responses.ts

Offline gate: `python3 scripts/test_chatgpt.py` (fake tokens, loopback SSE,
real native host tool execution and resume; no live requests).


### Optional managed token renewal

A dedicated isolated Codex login can be transferred to Danso with an explicit
local command. Stop every Codex CLI, IDE or app-server process using that login
home first. The command cannot revoke tokens already cached in another process;
quiescence is an operator precondition. Do not adopt a shared interactive login.
No login, token exchange or inference occurs during adoption.

```sh
# SOURCE is the isolated login's auth.json, not the normal shared Codex home.
target/debug/danso auth-adopt --source /private/isolated-codex/auth.json
export DANSO_CHATGPT_AUTH_FILE=/private/isolated-codex/danso-auth.json
# The usual --provider openai-codex run now uses managed renewal.
```

Adoption requires the private owner-only directory rules above, a file with
exact0600 permissions, and a refresh token. Managed store files and locks also
require exact0600 permissions. Under an exclusive lock it stages `danso-auth.json`, parks the
original as `codex-auth-imported-<uuid>.json`, and installs the managed file with
no overwrite. Both credentials are preserved locally; the original `auth.json`
name is retired so Codex no longer discovers it. Re-running adoption never
overwrites an existing managed store. The `danso-auth.json` basename is reserved
for adopted stores; a moved managed file is rejected. If `auth.json` is detected at inspection or after a refresh exchange,
Danso stops until ownership is resolved. The post-exchange check runs before
installing or using refreshed credentials; the pending marker remains on drift.
These checks cannot make a non-cooperating external writer obey the lock, so
the quiescent isolated-home precondition remains necessary. This prevents normal shared-file use,
not a malicious process running as the same OS user.

Each managed inspection and renewal reads under `.danso-auth.lock`. A concurrent
process fails with a body-free busy message rather than observing in-flight
credentials or rotating the token again. The caller may retry the run explicitly;
no provider request is automatically retried. Credentials with at most 60 seconds
remaining are renewed before the next model request. Fresh credentials do not
trigger auth traffic. Revoked tokens receiving HTTP401 during inference are not
blindly refreshed and replayed; explicit reauthentication is required.

The refresh endpoint is fixed to `https://auth.openai.com/oauth/token`. Loopback
fixtures use `<DANSO_CHATGPT_BASE_URL>/oauth/token`; arbitrary issuers and redirects
are forbidden. JSON refresh responses are bounded to64KiB; request/connect
limits follow `--provider-timeout-seconds` (connect max10seconds), within the
existing whole-run deadline. Auth exchange and model inference are separate
bounded requests; the per-request timeout is not a combined two-request budget.
Model usage counters exclude auth exchanges. A refreshed access token must retain
the same account and a usable expiry. A missing rotated refresh token preserves
the previous token, matching the official Codex refresh response contract; an
explicitly malformed token is rejected.

Before dispatching a refresh, `.danso-refresh-pending` is written and fsynced.
Transport errors, HTTP failures, invalid replies, account mismatch, cancellation
or local save errors leave it in place. Later runs then fail closed without
reusing the potentially consumed refresh token. The adapter does not infer that
a failed HTTP request is safe to repeat. Successful renewal writes/fsyncs the new
generation, parks the previous generation as `danso-auth-archive-<uuid>.json`,
installs the new file, then parks the pending marker as a completion receipt.
Files stay0600 under both permissive/restrictive umasks; path traversal uses
pinned directory descriptors and rejects symlinks/hardlinked files.

Replacement uses two no-overwrite renames, with a possible missing-current-file
gap on crash; it never exposes a partly written current file. A crash or fsync
failure can therefore stop the store. Original, staged and archived artifacts
are retained; there is no automatic repair, rollback, deletion or archive prune.
If adoption or renewal is interrupted, preserve the entire private directory
and inspect paths/permissions only. Reauthenticate into a **new isolated login
home**, then adopt that new home and explicitly select it. Do not restore an old
refresh token or delete a pending marker to force another exchange. Recovery
from an ambiguous remote rotation requires fresh authentication, not a guessed
local rollback. Operational adoption and rollout are separate from synthetic
fixture tests and require the operator-authorized scope.


HTTP status and ChatGPT SSE failures may additionally emit:

```text
DANSO_PROVIDER={"version":1,"reason":"http_status","http_status":429}
```

The exact keys are `version`, `reason`, and `http_status`. Reasons are the
closed native enum `http_status`, `invalid_json`, `response_too_large`,
`stream_ended`, `invalid_stream`, `unsupported_stream_event`, `response_failed`,
`response_incomplete`, and `response_error`. `http_status` is a non-2xx,
three-digit status accepted by reqwest (100..999), and is null for every other
reason. No response body, remote error code/message, URL, or credential is
copied into this record. `invalid_stream` includes malformed or inconsistent
SSE frames and terminal responses; `stream_ended` means no completed response
was present at a valid stream boundary or at `[DONE]`.

The adapter accepts exactly one valid record only with category `provider` and
exit code 3. Missing, malformed, duplicate, or inconsistent optional records
are ignored. Any reserved failure record on exit 0 is an adapter error.
Older binaries remain supported without the extra detail. Usage counts and
terminal failure behavior are unchanged; there is no automatic replay or new
retry. These fields describe the observed failure, not its underlying cause;
previous failures without this metadata cannot be diagnosed retroactively.
Auth-store errors and other response-processing failures may still carry only
the existing category.

### Optional Z.AI HTTP diagnostics

Final GLM HTTP failures retain the existing `DANSO_PROVIDER` record and add
`DANSO_HTTP={"version":1,"provider":"zai","http_status":429,"provider_code":1305,"retry_after_seconds":120}`.
Only documented numeric Z.AI codes are emitted. The body is read within 1 second
and 16 KiB; malformed, oversized, duplicate-code or incomplete bodies omit the
code while preserving HTTP failure. Retry-After accepts integer seconds 0..86400;
HTTP-date and invalid values are omitted. This reports the final response hint,
not the retry scheduler's capped delay. No prose, URL or credential is emitted.
Retry counts, scheduling, journal transitions and replay policy are unchanged.
Old consumers may ignore this optional record; update CCC before the native binary
to display it. See https://docs.z.ai/api-reference/api-code for code meanings.
The record's shape is pinned: `provider` stays `"zai"` for every GLM-lane host,
including an OpenAI-compatible one behind `DANSO_GLM_BASE_URL`, because
consumers accept only this exact key set and value. The host family is in
`DANSO_HTTP_LIMITS` (below).

Quota/subscription 429s fail closed on the first response (#180 part 2). The
official table classifies 1113 (no resource package), 1308 (usage-limit
window), 1309 (expired plan), 1310 (weekly/monthly limit), 1311 (plan lacks
the model), 1313 (fair-usage throttle), 1314/1315 (enterprise package/key),
and 1316..=1321 (5-hour/7-day windows) as limits that reset in hours or days
— or need account action — so the bounded retry schedule (waits capped at
60 s) cannot recover and the turn fails immediately with the usual records.
Transient 429s (1302 request rate, 1305 overload) and 429s without an
allowlisted code keep the normal retry schedule. `next_flush_time` appears
only inside the provider's prose and is not parsed or emitted; consumers
render the resume expectation from `provider_code` alone.

### Z.AI 429 operator actions

What to do when a turn ends with `DANSO_HTTP` `http_status=429`. The turn has
already failed (exit code 3) and nothing danso does will recover it: either
wait for the window to reset or take the account action below, then re-run.
Meanings follow the official table
(https://docs.z.ai/api-reference/api-code, checked 2026-10-02); the
"Retry in danso" column is the `HttpDiagnostic::quota_exhausted` contract.

| `provider_code` | Official meaning | Retry in danso | Recovers by | Operator action |
| --- | --- | --- | --- | --- |
| 1302 | Request rate limit | Yes (bounded schedule) | Seconds | None. If it persists past the schedule, lower concurrency on the shared key. |
| 1305 | Service temporarily overloaded | Yes (bounded schedule) | Seconds–minutes | None. Re-run later; this is provider-side. |
| 1308 | Usage limit for a `{number}{unit}` window | No — fails fast | Window reset (`next_flush_time` in the provider prose) | Wait for the reset. |
| 1310 | Weekly/monthly limit exhausted | No — fails fast | Weekly/monthly reset | Wait, or move the lane to another provider/key. Check whether other nodes share the key before re-running fleet-wide. |
| 1316 / 1318 / 1320 | 5-hour window exhausted (1316: extra-usage balance insufficient; 1318/1320: extra usage blocked by the monthly spend limit) | No — fails fast | 5-hour window reset | Wait. Inferred from the message wording (not verified against a live account): topping up the extra-usage balance may restore access sooner for 1316, and raising the monthly spend limit for 1318/1320. |
| 1317 / 1319 / 1321 | 7-day window exhausted (same balance/spend-limit split as above) | No — fails fast | 7-day window reset | As above, on a 7-day horizon — usually move the lane instead of waiting. |
| 1113 | Insufficient balance / no resource package | No — fails fast | **Account action only** | Recharge or buy a resource package. |
| 1309 | GLM Coding Plan expired | No — fails fast | **Account action only** | Renew the subscription (z.ai/subscribe). |
| 1311 | Plan does not include the requested model | No — fails fast | **Account action only** | Pick a model the plan covers (`--model`), or upgrade the plan. |
| 1313 | Fair Usage Policy throttle | No — fails fast | **Account action only** | Submit the restore request the provider message points to; review the fleet's request pattern on that key first so the throttle does not recur. |
| 1314 | Enterprise package expired | No — fails fast | **Account action only** | Contact the enterprise administrator. |
| 1315 | Key limited to enterprise coding-package scenarios | No — fails fast | **Account action only** | Replace the key with one for the matching product type. |
| (none) | 429 with no recognised code | Yes (bounded schedule) | Unknown | Treat as transient; if it repeats, capture `DANSO_HTTP` records across nodes before changing anything. |

Rules of thumb:

- "Account action only" codes never clear by waiting. Re-running the same
  lane before the action only burns another failed turn.
- `next_flush_time` is deliberately not parsed (it lives only in provider
  prose and the wire records stay body-free), so a reset *time* is not
  available from danso — render the reset *class* from `provider_code`.
- One shared key across nodes means one shared quota. When a quota code
  appears, check the same time window on the other nodes before assuming a
  per-node problem.

### GLM-lane rate-limit headers (`DANSO_HTTP_LIMITS`)

An OpenAI-compatible GLM host such as Venice answers a 429 with a prose-only
body (`{"error": "<text>"}`) and no machine-readable code, and its documented
429 causes — our key's request/token limit, the per-key failed-request
budget, and model overload — share one status (#252). Every final GLM HTTP
failure that emits `DANSO_HTTP` therefore also emits one line built only from
allowlisted numeric headers:

`DANSO_HTTP_LIMITS={"version":1,"provider":"glm-compatible","http_status":429,"rate_limit_scope":"provider","remaining_requests":195,"remaining_tokens":3900000,"reset_requests":1797470497865,"remaining_error_budget":48}`

| Field | Source | Meaning |
| --- | --- | --- |
| `provider` | request host | `zai` for `api.z.ai` (both endpoint presets), `glm-compatible` for any other host |
| `remaining_requests` | `x-ratelimit-remaining-requests` | requests left in the key's window |
| `remaining_tokens` | `x-ratelimit-remaining-tokens` | tokens left in the key's minute |
| `reset_requests` | `x-ratelimit-reset-requests` | passed through as sent, not interpreted (Venice documents a Unix timestamp in milliseconds) |
| `remaining_error_budget` | `x-ratelimit-remaining` | failed requests left in the key's 30-second window |
| `rate_limit_scope` | the above, or a Z.AI code | 429 only, `null` otherwise; see below |

Each header is accepted only once and only as ASCII digits: counters up to
10^12, the reset value up to 10^14. Absent, repeated, signed, fractional or
oversized values become `null`. No other header, no body text and no request
id is printed. Retry counts and scheduling are unchanged.

`rate_limit_scope` for a 429:

- `key` — our side. A counter above is `0`, or Z.AI returned 1302 or any
  quota/account code from the table above.
- `provider` — the host refused while our key still had room. Both
  `remaining_requests` and `remaining_tokens` are present and non-zero (and
  the error budget is not `0`), or Z.AI returned 1305.
- `unknown` — anything else: no headers, only one of the two counters, or a
  Z.AI 429 without a documented code. One counter alone cannot rule out the
  other one running out.

This is a hint from what the host reported, not proof. A request larger than
the tokens still remaining can be refused while `remaining_tokens` is
non-zero, which reads as `provider`. Whether Venice attaches the counters to
an overload 429 at all is not documented; if it does not, those failures read
as `unknown`.

`DANSO_HTTP_LIMITS` is a separate optional record so the pinned `DANSO_HTTP`
v1 shape does not change. Consumers that do not know it ignore it.
