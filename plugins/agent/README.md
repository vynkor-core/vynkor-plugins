# agent plugin

Multi-step goal loop for vynkor plugins: takes a natural-language goal,
plans and acts by calling other plugins' kernel-routed actions as tools
(through `ai`'s `chat_completion`), and persists every goal as a JSON
document in its own `database` namespace.

This is the integration point the root `ROADMAP.md` reserves: no business
primitives of its own — LLM traffic routes through `ai`, state through
`database`, tools through the kernel to whichever plugin owns the action.

Tool calling is dual-path. **Native passthrough** (default): the catalog is
sent as `ai`'s `tools` param and the model's invocations come back as
structured `tool_calls` — parsed without text heuristics. The text protocol
below stays as a permanent fallback: models that ignore `tools`, providers
without tool support, or a provider rejecting the param mid-goal (the goal
degrades to text-only and remembers it) all keep working through the same
forgiving prompt-side parser (`{"tool": ..., "params": {...}}`, fenced
blocks unwrapped, qwen-style `<tool_call>` and DeepSeek's `DSML` tags read).
Only a request the provider turned down degrades the goal. A passing failure
(no answer in time, 408/425/429/5xx, network) is asked once more unchanged, and
a refused key or an empty balance ends the goal at once. Asking again never
repeats an action: tools run only after an answer has arrived.

## Time

Plugins keep time as unix milliseconds in UTC. The agent ends every question
with the local date, time and UTC offset of its computer, adds `start_local`
next to every `start_ms` in a tool result (`created_at_ms` and other `*_at_ms`
become `created_at`), and turns a local `"2027-01-02 15:00"` the model gives for
a `*_ms` parameter back into milliseconds. Only what the model reads changes:
events, traces and answers of plugins keep the numbers.

## Operator note

`agent` declares three kernel permissions: `PERMISSION_STORAGE`,
`PERMISSION_EVENT_PUBLISH` and `PERMISSION_NETWORK` (since 0.1.19; weather, maps,
exchange rates, GitHub and RSS ask it of their caller). It holds
`PERMISSION_STORAGE` because it calls `database`'s gated actions directly
(T-19 anti-laundering).

**Other permissions for dispatched tools are NOT declared in this manifest** —
they come from the operator's JWT grant for `agent`. T-19 requires the
*caller* of a gated action to hold that action's permission, so if you put
`notify_send` on the allowlist, mint the agent's token with
`PERMISSION_NOTIFY` too; a gated call without it fails into the loop as an
ordinary tool error (`last_error` style) — never laundered. Undeclared
ungated actions (`media`, most of `system`) need nothing extra.

Requires `network` + `ai` registered (LLM leg); `database` registered
(state). The key named by `AGENT_PLUGIN_AI_API_KEY_ENV` must be on `ai`'s
own `AI_PLUGIN_ALLOWED_KEY_ENVS` allowlist and resolves vault-first via
`secrets`.

## Actions

### `goal_start`

```json
{ "goal": "Find the loudest tab and duck it to 30%", "max_steps": 6 }
```

Runs the loop synchronously and returns when the goal reaches a terminal
or halting status:

```json
{
  "id": "7", "status": "completed", "title": "…",
  "final_answer": "Ducked Chrome to 30%.",
  "error": "", "steps": [{"n": 1, "kind": "tool_ok", "detail": {"tool": "sys_volume_set"}}],
  "pending_tool": "", "max_steps": 6
}
```

Statuses: `completed` | `needs_confirmation` | `declined` |
`max_steps_reached` | `error`. Optional overrides per goal: `context`,
`title`, `max_steps` (1..=16), `provider`/`base_url`/`model`/
`api_key_env`/`agent_id`/`max_tokens` (LLM routing; explicit fields beat
env defaults, `agent_id` switches `ai` into profile mode).

Errors: malformed params (`ERR_AGENT_BAD_PARAMS` naming the field),
storage failures, `ai` transport errors (land as status `error`, not
`ACTION_ERROR`, once the goal exists).

### Tools of the calling device

A phone may send what it can do itself:

```json
{ "goal": "Turn on the flashlight",
  "device_tools": [{"name": "flashlight", "description": "…", "parameters": {"type": "object"}}],
  "device_note": "Not allowed on the phone yet: SMS." }
```

For this goal the model gets them as `<device id>.flashlight` next to the
operator's catalog, without an allowlist entry. The device id comes from the
kernel, so a device can only offer itself, never a host plugin or another
device. An entry the operator lists under the same name keeps its rules
(`requires_confirmation`, description). Calls and SMS are approved on the phone.
At most 32 tools; `AGENT_PLUGIN_DEVICE_TOOLS=off` ignores them.

### Background goals and progress

`goal_start {"goal": "…", "background": true}` returns at once with the
summary and `status: "running"`. The goal is persisted before the reply, so
`goal_get` and `goal_cancel {id}` work immediately. When it ends, the agent
publishes `plugin.agent.changed {op: <final status>, id}`. Use this for goals
that may outlive the caller's action timeout (30 s by default).

Every goal, background or not, publishes `plugin.agent.step` after each
persisted step:

```json
{"id": "7", "status": "running", "n": 1, "kind": "tool_ok", "tool": "notify_send"}
```

`kind` is the step kind (`tool_ok`, `tool_error`, `final`, `halt_confirm`,
`cancelled`, …); `tool` is present when the step names one. Events are best
effort: a full channel drops them, and `n` lets consumers skip repeats.
Subscribers on kernel 0.1.4+ need `plugin.agent.step` in their own
`events` or `allowed_events`.

### `goal_get` / `goal_list`

```json
{"id": "7"}        // → {"found": true, "goal": {full doc incl. transcript}}
{}                 // list: {"total": 2, "goals": [newest first, summaries]}
```

`goal_get` is the detail view — a single id, full document, transcript and
all. `goal_list` is a light projection per goal — `id`, `title`, `goal`,
`status`, `final_answer`, `error`, `pending_tool`, `step_count`,
`max_steps`, `created_at_ms`, `updated_at_ms` — and never returns
`transcript` or the full `steps` array; those are what make a goal doc
large enough to blow `database`'s per-call response cap once a few dozen
goals have accumulated. Missing reads are `{found: false}`; corrupt stored
docs fail loudly.

### `goal_resume`

A goal halts in `needs_confirmation` when the model proposes a tool whose
spec marks `requires_confirmation: true`. The engine never self-confirms:

```json
{"id": "7", "approve": true}
```

`approve: true` dispatches exactly the pending call (with the exact pending
params) and continues the loop; `approve: false` declines the goal
(`status: declined`, final answer names the declined tool). Resuming a goal
that isn't awaiting confirmation is an error.

### `goal_prepare`

`{"agent_id"?}`: a goal is about to come, for example the person has just
said the agent's name. Opens the connection to the model through `ai`'s
`connection_warm`, which saves the next goal about a second. Starts nothing.

### `tools_list`

Returns the effective catalog the model sees:
`{tools: [{name, description, parameters, requires_confirmation,
timeout_ms}], allowed_actions, tools_file_set}`.

### `routine_list` / `routine_delete` / `routine_mine` (opt-in)

With `AGENT_PLUGIN_ROUTINES=on`, the agent learns repeated device commands
and serves them without the LLM. Nightly (`AGENT_PLUGIN_ROUTINES_AT`,
default 03:30 local) it scans recent goals for ones solved by exactly one
call of an allowlisted tool (`AGENT_PLUGIN_ROUTINE_TOOLS`); a call repeated
at least twice is shown to a **local** model (`AGENT_PLUGIN_ROUTINES_AGENT_ID`,
else `AGENT_PLUGIN_MEMORY_AGENT_ID`; mining refuses without one), which
judges whether the phrase stands on its own and writes paraphrases and
in-character replies. `routines/guard.rs` then vetoes anything that would act
or answer wrongly (opposite on/off, another device, read-only calls,
failure wording, mixed scripts), topping replies up from a fixed set. A later goal whose normalized text matches a phrase
dispatches the tool directly and answers with the next reply in rotation.

A routine disables itself when its tool errors, its tool spec changes, or
the next goal within 120 s is a correction ("не тот", "отмена", …). The set
lives in the `database` key `routines`. Design:
`docs/superpowers/specs/2026-10-26-learned-routines-design.md`.

```json
{}            // routine_list → {"total": n, "routines": [...]}
{"id": "r…"}  // routine_delete → {"deleted": true}
{}            // routine_mine → {"candidates": 1, "created": 1, "updated": 0, "dropped": 0, "skipped": 0}
```

### Tools by name, opened when needed

A declared tool sends its whole schema with every request. When
`AGENT_PLUGIN_AI_BASE_URL` is a service on the internet and there are many
tools (0.1.21), or with `AGENT_PLUGIN_TOOL_OPEN=on`, a goal gets the nearest
tools in full (see `AGENT_PLUGIN_EMBEDDING_FILTER`); the others, and big ones
that are not among the five nearest, are only named. The model calls
`tool_open {"names": [...]}` and their parameters come with the next step.
Only tools the operator allows can be opened, and opening asks for no
permission of its own: confirmation and quotas apply to the call.

`AGENT_PLUGIN_CORE_TOOLS` names the tools every goal gets in full, best the
ones used most; not set, a short built-in list of daily ones. Providers cache
a request by its unchanged beginning, so these and the list of names are sent
first and only the picked tools change. The whole request is ordered that way,
by how seldom a part changes: the rules and the names of all tools, what the
person told about themselves, the tools, the agent's name and character, the
conversation, and last what was found for this question.

The filter's index is built in the background, soon after the start and only
for tools whose text changed. Until it is ready, and on computers without an
embedding model, tools are picked by the words of the goal
(`src/tool_words.rs`, Russian and English).

Measured on 152 past goals with 136 tools: 36 600 characters of tools a goal
before, about 17 600 with the switch, and the tool that was called was among
the declared ones more often. `off` puts the old way back; it stays the
default for a model on this computer or in the home network, where a request
costs nothing and small models get lost in one tool more.

### Addresses the person named

`web_read` (search 0.1.6) opens only pages a search found or the person named. The
agent takes the addresses from the person's own messages of the conversation and adds
them to the call as `named_by_user`, replacing whatever the model wrote there. A goal
that a schedule, an e-mail or another outside source started names nothing.

### Short commands without the LLM (opt-in)

With the `reflex` plugin installed, `AGENT_PLUGIN_REFLEX` decides what happens
to phrases like "сделай потише" or "how much battery is left":

- `off` (default): nothing changes;
- `shadow`: reflex is asked, its decision is written to the goal as a step of
  kind `reflex`, and the LLM answers as usual, so the two can be compared;
- `on`: a sure decision is carried out and answered from a template. The calls
  are limited to the list in `src/reflex.rs` (sound, screen, player, lights and
  plugs, Bluetooth, and reading lists and states), never high risk or needing
  confirmation.

If reflex is missing, slow or unsure, or a call fails, the LLM takes the goal.
Goals from a phone that brings its own tools always go to the LLM.

### Start-up self-check

A few seconds after start the agent checks that every `ai` profile it is set
to use exists (`AGENT_PLUGIN_AI_AGENT_ID`, `_FALLBACK_AGENT_ID`,
`_MEMORY_AGENT_ID`, `_ROUTINES_AGENT_ID`, `_SMALL_TALK_AGENT_ID`) and that
the JSON files and prompts directory it points at load. Problems are logged
as `self-check:` lines and returned by `agent_status` as `warnings`.

### Token watchdog

Every goal step's prompt size (ai's `usage.input_tokens`) feeds a rolling
average over the last 8 steps. Past `AGENT_PLUGIN_TOKEN_ALERT` (default
12000; normal steps are ~4–5k) the agent logs `TOKEN ALERT` and sends a
`notify_send`, at most once per 6 h. `off` disables it. It exists because a
broken embedding filter once ran every step at ~22k unnoticed for a month.

### The user's profile and the memory (AGT-01)

What the user told about themselves (`owner_set`: `name`, `about`, `remember`)
goes with every role message. Facts live in this plugin's `database` key
`memory:index` with their text and, for the search, in `vector-db`
(`AGENT_PLUGIN_MEMORY_COLLECTION`, default `agent-memory`). While all facts
together are under 2000 characters a goal gets all of them as `[KNOWN CONTEXT]`;
past that, the 12 nearest.

Learning from conversations is off until `remember` is set (or
`AGENT_PLUGIN_MEMORY=on` while it never was). It is one short extra
`chat_completion` after a completed goal of three words or more. It reads the
user's message only, never the answer, and skips goals started by a schedule or
by somebody's message. What it learns is announced as `plugin.agent.remembered`.

The model has two tools of its own for "remember that…" and "forget that…":
`memory_save` and `memory_drop`. With learning off, `memory_save` works only when
the message itself asks to remember (Russian, English and Uzbek wording).

`memory_list` returns the facts and the profile; `memory_add`, `memory_edit`
and `memory_remove` change one fact by hand. The model cannot reach these.

```json
{"query": "which server does the user run"}  // → {"forgotten": true, "id": "f1787…-0"}
{}                                           // clear → {"cleared": 12}; list → {"total": n, "facts": [...]}
```

`forget` deletes the top semantic match above the score floor; `clear`
wipes every indexed fact deterministically (vector-db has no collection
wipe, so ids live in our own `database` key `memory:index`). Extraction/
recall failures log loudly and never fail a goal. Memory is **off** by
default — turning it on is a privacy decision; all state stays in this
plugin's per-caller namespaces.

### Chat sessions (`chats` integration)

Every `goal_start` is bound to a session in the `chats` plugin (`0.1.5`+):

- `goal_start` accepts optional `session_id`, `kind` (`chat` | `voice`, default
  `voice`) and `source`. The device comes from the kernel-stamped caller:
  `<device>.<plugin>` (relayed from a device) gives that device and source
  `<plugin>`; a local plugin gives `AGENT_PLUGIN_LOCAL_DEVICE` (default `host`)
  and source = the plugin. The reply carries `session_id` (`null` when `chats`
  is unavailable).
- The last `AGENT_PLUGIN_HISTORY_TURNS` (6) successful turns of the session go to
  the model as separate user/assistant messages between the role message and the
  goal (each text cut to 2000 chars, 8000 bytes total, oldest dropped first).
  When history exists the caller's `context` is not used.
- After a finished goal (`completed`, `declined`, `error`, `max_steps_reached`)
  the turn is appended to `chats` in the background, with a `tool_trace`
  (`tool`, `args`, `result`, `error?`, `ms`; texts cut to 200 chars). Goals
  waiting for confirmation write nothing until `goal_resume`. Secrets are redacted
  before the cut: tools named like `secret`/`password`/`token`/`credential` keep
  only argument key names and a `[redacted]` result, and values under keys such
  as `value`, `password`, `token`, `api_key`, `authorization`, `cookie` are
  masked recursively in args, JSON results and errors.
- `chats` never breaks a goal: a missing plugin (`... failed: action not found`,
  logged once per process), an error or a timeout
  (`AGENT_PLUGIN_CHATS_TIMEOUT_MS`, 2000) just means no session. The model
  cannot call `chat_turn_append`, `chat_session_resolve`, `chat_sync`,
  `chat_session_update`, `chat_delete`, `chat_recall` or `chat_review_apply`, nor the agent's own `goal_start`,
  `goal_resume`, `goal_delete`, `goal_cancel`, `memory_forget_session` or `memory_clear`, even
  if allowlisted (`memory_forget` / `memory_list` remain allowlistable).
- Tool filtering by goal keywords also looks at the session history (or the
  caller's `context` without history), so a follow-up keeps the previous tools;
  the transcript alternates `user`/`assistant` (the first history question is
  folded into the role message). Turns with an empty question or answer are skipped.
- Trace redaction also scrubs plain text (`Bearer ...`, `NAME=value`/`name: value`
  with secret-like names, 32+ char token-like runs) and omits the result of
  `fs_*`, `exec*` and `shell*` tools (`[omitted]`).
- Facts remembered by long-term memory are tagged with the session.
- One embedding per turn: a fresh goal calls `vec_embed {texts:[goal]}` once (in
  parallel with session resolve + history, timeout `AGENT_PLUGIN_EMBED_TIMEOUT_MS`).
  The vector is reused for the tool filter, the facts memory (`vec_query {vector}`)
  and `chats`' `chat_recall`. If a vector query fails (e.g. the collection has
  another `dim`) the same collection is queried once more by text. Without a
  vector (`vec_embed` missing, failing, empty, or model `fake`) everything works
  as before A2: text `vec_query`, and no `chat_recall`.
- Past sessions: with a vector and `AGENT_PLUGIN_RECALL=on`, `chat_recall`
  (top `AGENT_PLUGIN_RECALL_TOP_K`, `AGENT_PLUGIN_RECALL_MIN_SCORE`, the current
  session excluded) runs in parallel with the facts lookup under
  `AGENT_PLUGIN_RECALL_BUDGET_MS`. The result is appended to the goal message
  (the last `user` message) as a `[PAST SESSIONS]` block (one JSON object per session, `{date,title,summary}`, between `<<<PAST_SESSIONS_DATA_<nonce>` / `PAST_SESSIONS_DATA_<nonce>>>>` fences with a random per-call nonce; control, format and line-separator characters are dropped), after the facts block
  if there is one; the role message and message alternation are not touched. A
  timeout, an error or a missing `chat_recall` means no block (a missing one is
  logged once per process). Blended session ids are stored on the goal as
  `recalled_sessions`; the log has `[agent] recall: N sessions in M ms`.
- `goal_delete {id}` -> `{deleted}` and `memory_forget_session {session_id}` ->
  `{deleted}` (facts removed) exist for the history delete cascade; both are
  idempotent. Facts stored before sessions existed are not matched.
- `goal_cancel {id? | cancel_key?}` -> `{cancelled, ids}` stops a running goal.
  The caller does not know the goal id while `goal_start` is in flight, so
  `goal_start` takes an optional `cancel_key` (`[0-9A-Za-z_-]{1,64}`, chosen by
  the caller, e.g. one per chat turn). The engine is dropped at its next await
  point; the goal ends as `cancelled` (returned by the pending `goal_start` /
  `goal_resume`) and its chat turn is recorded with status `cancelled`. A tool
  call already sent finishes on its plugin, its result is discarded. A cancel
  that arrives before the engine starts (catalog load, session resolve) still
  stops it. Nothing running → `{cancelled: false, ids: []}`, not an error.

## Tool catalog (operator-gated, manifest-discovered)

The catalog is built from three layers, merged per allowlisted action name
with this precedence:

1. **Operator tools file** (`AGENT_PLUGIN_TOOLS_FILE`, optional) — wins
   **per field, not per tool**: every field the operator actually wrote
   stands, and only the gaps are filled from layer 2. So an entry may be
   as small as `{"name": ..., "description": ...}` and still reach the
   model with the owning plugin's schema and risk label attached. The
   description is the field worth keeping here: it is what the embedding
   filter matches goals against, and it is written in the operator's
   language, which a shipped plugin cannot know. The one field that is
   never lowered is `requires_confirmation` — it is OR-ed, so a plugin
   demanding confirmation always gets it.
2. **Kernel manifests** — on every goal start the agent calls the kernel's
   read-only `list_plugins` + `get_manifest` commands and fills, from the
   owning plugin's registered manifest, every field the file entry left
   empty: description, `params_schema` (decoded into a JSON object for the
   prompt), `risk`, and `requires_confirmation`. A tool with no file entry
   at all is taken wholesale. This is the default path; no file is needed.
   These commands are exempt from
   `PERMISSION_KERNEL_ADMIN` (read-only, public distribution data) — see
   the kernel's `READONLY_COMMANDS` — so the agent holds no admin.
3. **Minimal spec** — an allowlisted name with neither source still
   dispatches, with empty description and no schema.

`AGENT_PLUGIN_ALLOWED_ACTIONS` stays the security boundary regardless of
source: comma-separated exact action names, default-deny, and nothing
outside it is ever dispatched whatever the manifests say. `tools_list`
reports each tool's `source` so operators can see exactly what the model
sees: `file` (the entry needed nothing), `merged` (operator entry plus
manifest fill-in), `kernel` (no file entry), `minimal` (neither). On older kernels without the commands
the agent logs loudly and degrades to layers 1+3; `AGENT_PLUGIN_DISCOVERY=off`
skips the round-trips entirely.

## Configuration

Env vars set in the kernel's config under this plugin's `env:` list — see
`config.example.yaml`.

| Variable | Default | Meaning |
|---|---|---|
| `AGENT_PLUGIN_ALLOWED_ACTIONS` | *(unset = deny-all)* | Comma-separated action names the model may dispatch. |
| `AGENT_PLUGIN_TOOLS_FILE` | *(unset)* | Path to the tool description JSON. |
| `AGENT_PLUGIN_NATIVE_TOOLS` | `auto` | Native tool-use passthrough: `auto` sends `ai` a `tools` param when the catalog is non-empty; `on` forces it; `off` is text-protocol only. |
| `AGENT_PLUGIN_AI_MAX_RETRIES` | `0` | Provider 429/5xx retries delegated to `ai`. Keep 0 for interactive goals: the agent itself asks once more after a passing failure (no answer in time, 408/425/429/5xx, network), or switches to `AGENT_PLUGIN_FALLBACK_AGENT_ID` when it is set. |
| `AGENT_PLUGIN_AI_TIMEOUT_MS` | `30000` | Per-completion timeout (clamped 1s..300s). Raise it for local CPU models — and raise the kernel watchdog (`watchdog_interval_secs` + `watchdog_timeout_secs`) to match, since ai stays blocked for the duration. |
| `AGENT_PLUGIN_AI_PROVIDER` | `openai` | `anthropic` \| `openai` for `ai.chat_completion`. |
| `AGENT_PLUGIN_AI_BASE_URL` | *(ai default)* | OpenAI-compatible base URL override. |
| `AGENT_PLUGIN_AI_MODEL` | *(none)* | Default model id. |
| `AGENT_PLUGIN_AI_API_KEY_ENV` | *(none)* | Env-var-style key handle (never a literal key). |
| `AGENT_PLUGIN_AI_AGENT_ID` | *(none)* | Named `ai` profile; overrides the explicit defaults above. |
| `AGENT_PLUGIN_AI_MAX_TOKENS` | `1024` | Per-completion token cap. |
| `AGENT_PLUGIN_MAX_STEPS` | `6` | Default loop budget (1..=16). |
| `AGENT_PLUGIN_DB_TIMEOUT_MS` | `5000` | Per-call timeout for `database` round-trips. |
| `AGENT_PLUGIN_LOCAL_DEVICE` | `host` | Device name recorded for goals started by local plugins. |
| `AGENT_PLUGIN_HISTORY_TURNS` | `6` | Recent session turns fed to the model; `0` disables history. |
| `AGENT_PLUGIN_CHATS_TIMEOUT_MS` | `2000` | Per-call timeout for `chats` round-trips. |
| `AGENT_PLUGIN_HISTORY_OLD_CHARS` | `300` | Older session turns are cut to this many characters a text; only the latest keeps 2000. `0` = no cut. |
| `AGENT_PLUGIN_SMALL_TALK_CANNED` | `off` | `on`: a bare greeting, thanks, goodbye or how-are-you (small talk must be on) is answered from fixed replies with no LLM call, unless the session has history. |
| `AGENT_PLUGIN_SMALL_TALK_REPLIES` | *(unset)* | JSON file `{"greeting": [...], "thanks": [...], "bye": [...], "how": [...]}` replacing the built-in replies per kind. |
| `AGENT_PLUGIN_QUICK_ANSWERS` | `on` | The plainest requests ("what is the battery at?", "make it quieter", "set a timer for 5 minutes") are answered in Russian or English from the result of the tool, without a second call to the model. Anything that asks for more goes to the model. `off` turns it off. |
| `AGENT_PLUGIN_ANSWER_TEMPLATES` | *(unset)* | JSON file `{"<tool>": "text with {path.into.result}"}`. A short single-purpose goal whose first tool call returns ok is answered from the template, skipping the phrasing step. Any unresolved placeholder falls back to the model. |
| `AGENT_PLUGIN_PARAM_PRUNE_MIN_CALLS` | `20` | After this many calls of a tool, optional parameters the model never passed are left out of the schema it sees (dispatch still accepts them). Usage is saved in `database` under `agent:param_usage`. `0` = off. |
| `AGENT_PLUGIN_DEDUPE_MS` | `5000` | The same goal text from the same caller, session and source within this window joins the goal already started. `0` = off. |
| `AGENT_PLUGIN_RECALL` | `on` | `off` skips the past-session lookup (the goal embedding is still computed). |
| `AGENT_PLUGIN_RECALL_TOP_K` | `3` | Max past sessions blended into a turn (1..=10). |
| `AGENT_PLUGIN_RECALL_MIN_SCORE` | `0.72` | Minimum similarity of a past session. |
| `AGENT_PLUGIN_RECALL_BUDGET_MS` | `150` | Time budget of the lookup; over it, the turn runs without the block. |
| `AGENT_PLUGIN_EMBED_TIMEOUT_MS` | `5000` | Timeout of the goal's `vec_embed`. |
| `AGENT_PLUGIN_PROMPTS_DIR` | *(unset)* | Directory of prompt files. Group prompts at `<dir>/<group>.md` (`/` in a group name becomes `-`, so `audio/voice` → `audio-voice.md`). Reserved stems: `_identity.md`, `_personality.md`, `_channel.md` override the built-in persona constants; `_facts.md` supplies the facts block. A missing or blank file falls through to the next layer, never to an empty prompt. |
| `AGENT_PLUGIN_FACTS` | *(unset)* | Literal facts text; overrides `_facts.md`. |
| `AGENT_PLUGIN_GOAL_RETENTION_LIMIT` | *(unset = unlimited)* | Max goal docs kept in the store. Checked (best-effort, never fails `goal_start`) after each new goal; when the store exceeds the limit, the oldest-by-`updated_at_ms` goals beyond it are deleted — but a goal still `running` or `needs_confirmation` is never pruned, even past the limit, so the store can stay above the cap while goals are in flight. Unset or empty is a true no-op: no keys are even listed. |

Group-prompt precedence: `AGENT_PLUGIN_PLUGIN_PROMPTS` (wins) >
`<prompts dir>/<group>.md` > built-in default. Each layer replaces the
next; there is no append.

## Security

- Allowlist-gated dispatch, exact-match, default-deny.
- Confirmation-marked tools halt the goal until an approved resume; the
  engine never confirms its own calls (D-09 spirit).
- Every mutation publishes best-effort `plugin.agent.changed`
  `{op, id}` after the response (never blocks/fails the caller); every
  persisted step publishes `plugin.agent.step`.
- Transcript and single tool results are size-capped (256 KB / 8 KB chars)
  so one chatty plugin can't blow the context or the storage doc.
- `max_steps` bounds the loop; runaway goals end in
  `max_steps_reached`, not infinite spend.
- No exec surface of its own: everything routes through kernel-routed
  actions under their own permissions.

## Testing

`cargo test -p agent-plugin --manifest-path plugins/agent/Cargo.toml` —
35 unit + 13 fake-kernel e2e tests over `UnixStream::pair` (scripted
`chat_completion` replies — text-protocol and native `tool_calls` shapes —,
fake `database`, dispatch recorder): happy path, native dispatch + tools
param forwarding, unknown-tool feedback, confirmation halt +
approve/decline, max-steps budget, LLM failure, persistence/listing,
validation errors.
