# Agent and plugin ideas — 2026-12-10

Follows [AGENT_TOKEN_BACKLOG_2026-10-27.md](AGENT_TOKEN_BACKLOG_2026-10-27.md).
Written after moving the desktop app to host mode on a laptop with free LLM
tiers (Groq, Cloudflare Workers AI) and measuring the agent there. Nothing
here is built yet; each item says what it saves and what can go wrong.

## Measured baseline (2026-12-09/10)

Agent 0.1.2, `EMBED_TOP_K=10`, native tools on, ~210 allowed actions.

| Goal | Steps | Prompt tokens | Notes |
|---|---|---|---|
| "привет" (small-talk path) | 1 | 512–669 | no tools, no recall |
| "17*23" | 1 | 3.4k (Groq gpt-oss) / 5.1k (CF llama-4-scout) | |
| weather | 2 | ~11k | 2 × ~5.5k |
| calendar tomorrow | 2 | ~11k | |

- Where a step's tokens go (estimate): the overview that names every allowed
  tool (~210 names), the native schemas of the top-k tools (~630 bytes each
  on average before trimming), the persona + facts + group prompt, then
  memory recall and session history.
- Russian prompt text costs about 2–3× the tokens of the same text in
  English, more with the Llama tokenizer. Translating `prompts.d` and the
  core persona blocks to English (replies still in Russian) cut a measured
  set of goals by ~26%.
- Llama tokenizers spend ~50% more tokens than gpt-oss on the same Cyrillic
  prompt (5.1k vs 3.4k for one step).
- Free tiers bind on tokens per minute, not requests: Groq gives 8k TPM per
  model, so two agent steps a minute. Past that the call 429s and the
  fallback profile answers; when the fallback was a 3B local model it wrote
  junk (fake notes, tool JSON as text).

## 1. Usage-learned tool selection (top idea)

Today the tool filter ranks only by embedding similarity between the goal
and `name — description hint`. It never learns which tool the model
actually picked.

Proposal:

1. After a goal completes, write `{goal vector, tools that returned tool_ok,
   ts}` to a `vector-db` collection, e.g. `agent-tool-usage`. The goal vector
   is already computed once per turn (`recall.rs`), so this costs one upsert.
2. On a new goal, query the k nearest past goals (k≈20, with a similarity
   floor). If they agree (say ≥80% used the same 1–2 tools and there are ≥5
   of them), send those tools plus 2–3 embedding picks instead of top-10.
   "включи светодиод" then gets `mqtt_device_command` and never sees
   telegram.
3. For such confident goals, also drop the all-tools overview. That is the
   larger saving: a familiar goal goes from ~5k to ~1.5–2k a step.

Risks and guards:

- Self-reinforcing loop: a tool that stops being offered is never picked
  again. Always keep 2–3 pure-embedding candidates, and fall back to today's
  path when neighbours are few or disagree.
- `tool_ok` is not "right tool": count a rephrased goal within ~60 s in the
  same session as a negative for the previous pick.
- Staleness: weight by age (half-life ~30 days); drop rows whose tool is
  gone from the catalog.
- Privacy: the collection holds goal vectors, not text. Keep it per user.

Relation to learned routines: routines serve exact phrases with no LLM at
all; this covers the long tail of similar-but-not-identical goals.

## 2. More agent ideas

- **Canned small talk.** The small-talk path still makes one LLM call
  (~500 tokens). A rotating set of replies per greeting kind ("привет",
  "спасибо", "пока") makes it zero. Keep the LLM call when session history
  is non-empty (the greeting may answer a question).
- **Answer templates for read tools.** Step 2 of a read goal (weather,
  battery, sys_info) mostly rephrases the tool result yet re-sends the whole
  prompt. A per-tool template ("{temp}°C, ощущается {feels}…") answers
  directly and skips step 2. Fall back to the LLM when the result has an
  error or the goal asked for more than the read.
- **Cheap model for phrasing steps.** When the last step was a single read
  with a small result, route the phrasing step to the cheapest profile
  (`SMALL_TALK_AGENT_ID`-style setting for step 2).
- **Rate-limit aware routing.** Read `x-ratelimit-remaining-tokens` from the
  provider (Groq sends it) and pick the fallback *before* sending a 5k
  prompt that will 429, instead of after.
- **Learned parameter pruning.** Optional parameters the model has not used
  in N goals (e.g. `no_typing`, `fields`) can be dropped from the schema
  sent to the model; the dispatcher still accepts them.
- **History summary.** Replace raw prior turns with a rolling one-paragraph
  summary once a session passes 2–3 turns.
- **Tool result trimming by default.** Several tools take a `fields`
  allowlist; apply a default per tool so big results (dialog lists, email)
  do not bloat step 2.
- **Double-submit guard.** The same goal text from the same session within
  a few seconds (double tap, voice + chip) returns the running goal instead
  of starting a second one.
- **Defaults in the tool description, not only in group prompts.** Weaker
  models ignored `email.md` and called `email_list` with no account; moving
  the defaults into the tool description fixed it. Better still: plugin-side
  defaults (see email below).
- **Profiles referenced but missing.** `MEMORY_AGENT_ID=memory` and
  `ROUTINES_AGENT_ID=routines` pointed at `ai` profiles that did not exist,
  so memory extraction and routine mining failed silently. The agent should
  check at start that every profile it references exists and say so in
  `agent_status`.

## 3. Other plugins

### ai

- Providers without a `/models` endpoint (Cloudflare Workers AI) need
  hand-declared `AI_PLUGIN_MODELS`; a discovery source type with a static
  list would keep it in one place.
- A caller's explicit `base_url` is ignored when the model id is in the
  catalog (the catalog entry wins). Either honour it or reject the mismatch
  with an error; silently routing elsewhere made a local capture test hit
  Groq instead.
- Report cached prompt tokens when the provider returns them, and expose
  per-provider remaining quota (TPM/RPD, Cloudflare neurons) in
  `usage_stats` / `ai_status`.
- Prompt caching for OpenAI-compatible providers: keep the stable prefix
  (persona, tools) first and the dynamic part last so provider-side caches
  hit (`AI_PROMPT_CACHE` covers Anthropic only today).

### network

- A host missing from `NETWORK_PLUGIN_ALLOWED_HOSTS` fails with "all
  resolved IPs for api.groq.com are blocked by SSRF policy", which reads
  like a DNS or IP problem. Say "host not in NETWORK_PLUGIN_ALLOWED_HOSTS"
  when the allowlist is what rejected it.

### Read caches inside plugins (safe, unlike answer caches)

- `weather`: cache per (lat, lon) for ~10 min; open-meteo updates every
  15 min anyway.
- `rss`, `github`, `metrics` summaries: short TTL caches.
- `sys_info`, `sys_battery`: 2–5 s, enough to collapse repeated calls in
  one goal.

### weather

- Default location could come from the phone (`<device>.geo`) or the
  desktop's timezone instead of only `WEATHER_PLUGIN_DEFAULT_LAT/LON`.
  Without a default the agent guessed coordinates (New York, 0,0).

### email

- Account defaults in plugin env (`EMAIL_PLUGIN_DEFAULT_IMAP_USER`, host,
  port, credentials env) so the agent can call `email_list {}`.

### telegram

- Two kernels logged in to the same account both answer people. A lock
  (or a "primary host" flag in the session store) should stop the second
  instance from running automations.

### agent release

- The installed agent 0.1.2 has no `goal_cancel` / `goal_delete`, so a
  runaway goal can only run to `max_steps`. Ship the current agent.

### kernel CLI

- `vyn plugin list/restart/logs` answer 401 against a running kernel while
  `vyn call` works with the same config. The desktop's
  `vynkor-desktop ctl plugins restart` works; the plain CLI should too.

### desktop (vynkor-desktop repo)

- Push-to-talk says "voice is not ready: downloading 100%" while the model
  is unpacking; show "unpacking" instead.
- Host role with a config whose `plugins.d` has no `agent`/`ai` (a former
  client config) gives "action not found" in chat. Warn at start when the
  host role is set and the agent or ai plugin is missing.
