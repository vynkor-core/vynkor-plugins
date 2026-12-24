# indexer plugin

Makes the folders you choose searchable by meaning. The agent can then
answer from your own notes, documents, PDFs and saved pages
(`index_search`), not just from keywords or its training.

```
INDEXER_PLUGIN_ROOTS ─walk─▶ changed files ─extract─▶ chunks ─vec_upsert_batch─▶ vector-db ─▶ ai embedding (Ollama…)
                                                                index_search ─vec_query─┘
```

## Actions

| Action | Risk | What it does |
|---|---|---|
| `index_search` | low | best passages for a natural-language query: path, title, score, text; optional `path_prefix` |
| `index_status` | low | roots, files and passages indexed, scan running, last scan counts, recent errors |
| `index_rescan` | medium | scan now in the background (`full: true` re-embeds everything) |
| `indexer_status` | low | alias of `index_status`, for `vyn status` |

## How it works

- **Scan.** Walks the roots without following symlinks and skips excluded
  directory names (`.git`, `node_modules`, …). A file is re-embedded only
  when its mtime or size changed. Files that disappeared lose their
  passages. The first scan runs ~15 s after start, then every
  `INDEXER_PLUGIN_INTERVAL_S`.
- **Extract.**
  - Text formats are read as UTF-8 (binary files are refused).
  - HTML loses its markup, scripts and styles.
  - PDF goes through `pdftotext` from poppler, or PDFKit on a Mac without it (argv-only, 60 s and 8 MiB
    caps); without it PDFs are skipped with an error in `index_status`.
  - Titles come from the first `# ` heading, `<title>`, or the file name.
- **Chunk.** About 1200 characters, cut at paragraph/line/sentence
  boundaries, with 200 characters of overlap. Counted in characters, so
  Cyrillic gets the same size as ASCII. At most 400 chunks per file.
- **Store.** Chunks go into this plugin's own `vector-db` collection
  `files`; vector-db namespaces collections per caller, so only `indexer`
  reads them. Chunk ids are a hash of the path plus the index, and the
  path itself is metadata. `vector-db` embeds through `ai`, so configure
  `VECTOR_DB_EMBED_*` there (e.g. Ollama `nomic-embed-text`). Without it,
  vector-db's offline fake embeddings only match near-identical text.
- **State.** What is indexed (path → mtime, size, chunk count) lives in
  `$VYN_DATA_DIR/index.json` (0600). It is saved after every file, so a
  restart or an interrupted scan doesn't re-embed finished work.
- **Failures.** If embedding fails (model down), the scan stops and the
  file stays unindexed; the next scan retries. Unreadable files are
  counted as `failed` and listed in `index_status.errors`.

## Config

```yaml
# plugins.d/indexer.yaml
sandbox: true
env:
  - INDEXER_PLUGIN_ROOTS=~/Documents,~/Notes
```

| Env | Default |
|---|---|
| `INDEXER_PLUGIN_ROOTS` | none (required): comma-separated absolute folders, `~/` allowed |
| `INDEXER_PLUGIN_EXTENSIONS` | `md,markdown,txt,text,rst,org,adoc,html,htm,pdf` |
| `INDEXER_PLUGIN_EXCLUDE` | `.git,node_modules,target,.cache,.venv,venv,__pycache__,.trash,.Trash` |
| `INDEXER_PLUGIN_INTERVAL_S` | `600` (min 30; `0` = once at start and on `index_rescan`) |
| `INDEXER_PLUGIN_MAX_FILE_MB` | `10` |
| `INDEXER_PLUGIN_MAX_FILES` | `20000` |

Requires `vector-db`. Permissions: `PERMISSION_FILES_READ` (it reads the
roots) and `PERMISSION_STORAGE` (vector-db's actions are gated on it).

## Privacy

Whatever is under the roots becomes searchable by the agent, and every
passage is sent to the embedding model `vector-db` uses. With a remote
provider, that means the text leaves the machine. Keep roots to what you
want the agent to read, and prefer a local model (Ollama).
