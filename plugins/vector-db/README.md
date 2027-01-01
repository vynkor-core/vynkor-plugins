# vector-db plugin

Embedding upsert + similarity search for Vynkor plugins, gated by `PERMISSION_STORAGE`.
One SQLite file per calling plugin — callers cannot see each other's collections.
Brute-force cosine on L2-normalized vectors, per-collection dimension enforcement.

## How embedding works: Ollama → ai → vector-db

**Models are installed with Ollama and called through `ai`; `vector-db` forwards the text there.**

```
operator:  ollama pull nomic-embed-text          # or mxbai-embed-large, all-minilm
           ollama serve                           # OpenAI-compatible /v1/embeddings on localhost:11434

caller → vector-db vec_upsert {collection, id, text:"hello world"}
         ↓ (if VECTOR_DB_EMBED_MODEL is set)
         vector-db → ai embedding {provider:"openai", base_url:"http://localhost:11434/v1",
                                    model:"nomic-embed-text", input:"hello world"}
                   ↓ (ai resolves the key vault-first, sends through network http_request)
                   Ollama → {embedding:[0.012,...], dim:768}
         ← ai returns the vector
         vector-db normalizes it, stores it in SQLite, answers {ok, dim}
```

Why this way: `vector-db` is storage, not inference. The model lives in Ollama, the single gateway is `ai` (it reuses `network` + `secrets` + the `AI_PLUGIN_ALLOWED_KEY_ENVS` allowlist), and `vector-db` is a thin proxy, as `notes` is for `database`. Without this every plugin would build its own HTTP client, duplicate the SSRF guard and the vault-first logic, and break T-19 (the caller of a gated action must hold its permission).

### v0.1 modes (version 0.1.0 does not change)

| Mode | How to turn it on | What happens |
|---|---|---|
| **Offline fake** (default) | do not set `VECTOR_DB_EMBED_*` | `fake_embed(text, dim)`: a deterministic hash→L2-norm inside vector-db, 0 dependencies, works without `ai`/`network`/`ollama` |
| **Through ai (recommended)** | set `VECTOR_DB_EMBED_MODEL` | on `vec_upsert {text}` without `vector`, `vector-db` calls `ai embedding` itself, gets a real embedding and stores it. The same on `vec_query {text}`. A `vector` passed directly always wins (BYO) and does not touch `ai` |
| **BYO, two steps** | call `ai embedding` explicitly | the caller does it: `ai embedding` → `vec_upsert {vector}`. Works even without configuring vector-db |

Offline fake vectors and real `ai` vectors are not compatible: the first `vec_upsert` fixes the collection's `dim` (384 for fake, 768/1536 for a real model), so a new model means a new collection.

### Why have fake at all? (and when it is not needed)

`fake` is not for production; it is a **stub for tests and offline work.** Without it `cargo test` would need a live Ollama + `ai` + `network` + keys and would fail in CI and without a network. Fake gives:

* a deterministic `vec_upsert {text}` → `vec_query {text}` with a cosine of `0.9+` for the same text (`cargo test`, 26 tests, no network);
* a `vector-db` that works without `ai`/`ollama` (a demo, `notes` without a network);
* a default `dim` of `384`, as in `all-minilm`/`bge-small`, for compatibility.

In production with Ollama **fake is not used**: if `VECTOR_DB_EMBED_MODEL` is set, `vector-db` sends `ai embedding`; when `ai` fails (Ollama down, 5xx, timeout), `VECTOR_DB_EMBED_FALLBACK` decides:

* `fallback=error` (the default when `EMBED_MODEL` is set) returns `ACTION_ERROR: ai embedding failed: ...` and does **not** fall back to fake, so that hidden degradation does not spoil the search;
* `fallback=fake` silently falls back to `fake_embed` (for a demo, or offline with an optional `ai`).

So fake stays for `cargo test` and offline mode, and in production with `ollama pull nomic-embed-text` it is not in the way: `dim` comes from the real embedding (768), and collections with `fake` (384) do not get there.

## Ollama + ai: setup in 3 commands

```bash
ollama pull nomic-embed-text   # 274M, 768 dim: the default for local search
# or ollama pull mxbai-embed-large  # 669M, 1024 dim, better quality
ollama serve &
```

```yaml
# config.yaml — kernel
plugins:
  - id: network
    binary: /opt/plugins/network
    sandbox: false
    env:
      - NETWORK_PLUGIN_ALLOWED_HOSTS=localhost,127.0.0.1  # otherwise the SSRF guard blocks loopback
  - id: ai
    binary: /opt/plugins/ai
    sandbox: true
    env:
      # no key needed: ai 0.1.4+ reaches localhost without api_key_env and allowlist
  - id: vector-db
    binary: /opt/plugins/vector-db
    sandbox: true
    env:
      - VECTOR_DB_DATA_DIR=/var/lib/vyn/vector-db
      - VECTOR_DB_EMBED_MODEL=nomic-embed-text
      - VECTOR_DB_EMBED_PROVIDER=openai
      - VECTOR_DB_EMBED_BASE_URL=http://localhost:11434/v1
      # VECTOR_DB_EMBED_API_KEY_ENV: only for a remote provider
      - VECTOR_DB_EMBED_TIMEOUT_MS=10000
      - VECTOR_DB_DEFAULT_DIM=768  # must match the model's dim, otherwise a mismatch
```

A direct call to check it:
```json
// 1) straight through ai (check that Ollama answers)
{ "action":"embedding","provider":"openai","base_url":"http://localhost:11434/v1",
  "model":"nomic-embed-text","input":"hello world" }
// → {"embedding":[0.012,...],"dim":768,"model":"nomic-embed-text","usage":{"input_tokens":2}}

// 2) through vector-db (it forwards to ai itself)
{ "action":"vec_upsert","collection":"mem","id":"1","text":"hello world" }
// vector-db → ai embedding → SQLite → {"ok":true,"id":"1","dim":768}

{ "action":"vec_query","collection":"mem","text":"hello","top_k":5 }
// → {"results":[{"id":"1","score":0.91,"text":"hello world","metadata":{}}]}
```

The two-step BYO way always stays valid (a passed `vector` wins):
```json
{ "action":"embedding","provider":"openai","model":"text-embedding-3-small",
  "base_url":"https://api.openai.com/v1","api_key_env":"OPENAI_API_KEY","input":"hello" }
// → vec_upsert {collection, id, vector, text}
```

Cloud (without Ollama) is the same, but base_url/api_key_env point to OpenAI/Voyage:
```json
{ "action":"embedding","provider":"openai","model":"text-embedding-3-small",
  "base_url":"https://api.openai.com/v1","api_key_env":"OPENAI_API_KEY","input":"hi" }
```

## Actions

| Action | Params | Result |
|---|---|---|
| `vec_upsert` | `{collection, id, text?, vector?, metadata?}` | `{ok, id, dim}` |
| `vec_query` | `{collection, text?, vector?, top_k?, include_vector?, filter?}` | `{results: [{id, score, text, metadata}]}` |
| `vec_get` | `{collection, id}` | `{found, id?, text?, vector?, metadata?, dim?}` |
| `vec_delete` | `{collection, id}` | `{deleted}` |
| `vec_list` | `{prefix?}` | `{collections: [...]}` |
| `vec_stats` | `{collection}` | `{count, dim}` |
| `vector_db_status` | `{}` | `{ok, version}` — health check for `vyn status` |

- `vec_upsert` requires at least one of `text` or `vector`. If `vector` is given it is L2-normalized and must match the collection's existing `dim` (first write defines `dim`). If only `text` is given, a fake embedding of `default_dim` is computed.
- `vec_query` requires at least one of `text` or `vector`. `top_k` default 5, cap 100. `filter` is exact match on top-level metadata keys.
- Scores are cosine similarity in `[-1, 1]` (1 = identical).
- Per-caller isolation: `caller_plugin_id` from kernel, sanitized to `[a-zA-Z0-9_-]`.

## Config

| Env var | Default | Meaning |
|---|---|---|
| `VECTOR_DB_DATA_DIR` | — (required) | directory holding per-caller `.db` files |
| `VECTOR_DB_POOL_SIZE` | `4` | connections per caller pool |
| `VECTOR_DB_BUSY_TIMEOUT_MS` | `5000` | SQLite busy timeout |
| `VECTOR_DB_MAX_RESPONSE_BYTES` | `4194304` (4 MiB) | vec_query result size cap |
| `VECTOR_DB_MAX_DB_BYTES` | `268435456` (256 MiB) | hard per-caller disk quota via PRAGMA max_page_count; 0 disables |
| `VECTOR_DB_DEFAULT_DIM` | `384` | default dim for text-only upserts |
| `VECTOR_DB_EMBED_BATCH` | `64` | texts per `ai.embedding` request when embedding a batch (1..64); an `ai` that rejects array input is detected once and fed one text at a time |
| `VECTOR_DB_CACHE_MAX_MB` | `256` | memory ceiling for cached collections (LRU eviction); a collection larger than this is never cached and is searched by streaming BLOBs from SQLite |
| `VECTOR_DB_CACHE_IDLE_SECS` | `600` | a cached collection with no queries or writes for this long is unloaded |

## Storage, cache and migration (v0.2)

- Vectors are stored as f32 little-endian BLOBs (`PRAGMA user_version = 1`). A database from v0.1 (JSON text vectors) is migrated on first open: `VACUUM INTO '<caller>.db.bak-v0'` (only if that file does not exist yet), then one transaction converts every row. Rows whose JSON vector cannot be parsed are skipped with a warning naming the id. A second start does not migrate or touch the backup.
- `vec_query` searches an in-memory copy of the collection (contiguous `Vec<f32>`, dot product on normalized vectors, top-k via a bounded heap), loaded lazily on first query and kept in sync by writes. 20 000 x 1024-d vectors: ~4 ms per query warm.
- `vec_embed {texts}` (1..64) returns `{vectors, model, dim}` (normalized) so a caller can embed a question once and pass `vector` to several `vec_query` calls.
- `collections.model` records the embedding model of a collection (set on the first write that was embedded by `ai`; fake vectors never stamp a model and are refused for a collection that has one). If the configured `VECTOR_DB_EMBED_MODEL` differs, the collection is re-embedded in the background from the stored `text`: new vectors go to a shadow table and are swapped in with `collections.dim`/`model` in one transaction (only for rows whose text is unchanged since embedding; changed rows are re-embedded first), so a failure or crash leaves the old model intact. Rows without text are deleted at the swap. Meanwhile `vec_query` and writes fail with `collection <name> is being re-embedded for model <m>`; after a failed attempt the same error is returned during an exponential backoff (60 s doubling to 30 min) instead of retrying on every request. `vec_stats` reports `model`.

## Concurrency

Hot-path plugin: drives SDK `ConcurrentHandler` + `serve_concurrent` (vynkor-sdk ≥ 0.1.4).
One task owns `VynkorClient`, spawned handler tasks push responses via mpsc.

## Status

v0.2.0 — cached brute-force search, f32 BLOB storage, batch embedding. See `ROADMAP.md` for v0.2 plan (real embeddings).
