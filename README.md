# athenaeum-mcp

A local-first semantic-search MCP server over a personal CS / FP / computer-graphics
library (digital books and research papers). Returns cited, multi-source passages.
Consumed by the brainstorm, spar, and planner agents in opencode as a research
companion during thinking sessions.

## What this is not

- Not a coding assistant backend — coding agents do not access the corpus.
- Not a team tool (yet).
- Not a knowledge graph or relation-extraction system (yet).
- Not proactive or always-on — all retrieval is explicitly triggered.
- Not Obsidian-dependent — books and papers are the corpus.

See [`docs/decision-brief.md`](docs/decision-brief.md) for the full scope,
architecture decisions, and deferred feature roadmap.

## Architecture (write path)

The ingestion pipeline extracts text from PDF/EPUB/Markdown/Word (.docx) files, chunks it at
sentence boundaries, embeds chunks via Ollama, and stores them in LanceDB. The
dedup-aware upsert path replaces prior chunks for a file when it is re-ingested.

```mermaid
flowchart LR
    A[Ingest file] --> B[extract + chunk]
    B --> C["Engine::upsert_passages(doc_id)"]
    C --> D[Embedder::embed]
    D --> E["Store::upsert_doc"]
    E --> F[DELETE old + ADD new]
    F --> G[(LanceDB)]
```

See `docs/ingestion.md` for the full ingestion guide and `docs/relevance-eval.md`
for the quality gate workflow.

**Supported formats:** PDF, EPUB, Markdown (`.md`/`.markdown`; headings become
chapter/section citations; YAML front matter is stripped), and Word (`.docx`; heading
styles become chapter/section citations; the title is the file stem; legacy binary
`.doc` is not supported). See `docs/ingestion.md` for extraction details per format.

## Workspace layout

| Crate | Name | Role |
|---|---|---|
| `crates/core` | `athenaeum-core` | Ollama embedding + LanceDB storage + `search(query, k)` + `upsert_passages` write path |
| `crates/ingest` | `athenaeum-ingest` | EPUB / PDF / Markdown / Word (.docx) parse, chunk, cite; CLI `<DIR> [-r] [--prune]`, `list [--json]`, `delete <PATH>` |
| `crates/mcp-server` | `athenaeum-mcp-server` | `rmcp` binary — the MCP server spine |
| `crates/parser-spike` | `athenaeum-parser-spike` | Permanent pdfium + epub version canary |

MCP tools: `search`, `ingest_file`, `list_documents`, and `delete_document` (destructive:
removes index rows only, never the file). See `docs/integration.md`.

## Prerequisites

- [Nix](https://nixos.org/) with flakes enabled
- [Ollama](https://ollama.com/) running locally with the `nomic-embed-text` model pulled:
  ```bash
  ollama pull nomic-embed-text
  ```

The book corpus lives on your local machine and is **never committed to this
repository** (see `.gitignore`).

## Development

All commands run inside the nix dev shell, which provides the Rust toolchain, pdfium,
and all other system dependencies that Cargo cannot supply.

```bash
# Enter the dev shell
nix develop

# Build
nix develop --command cargo build

# Test
nix develop --command cargo test

# Lint (zero warnings enforced)
nix develop --command cargo clippy -- -D warnings

# Format
nix develop --command cargo fmt

# Coverage (target ≥ 90%)
nix develop --command cargo tarpaulin

# Run the MCP server (exposes search, ingest_file, list_documents, delete_document over stdio)
# Requires Ollama running with nomic-embed-text
# Data directory is resolved automatically (XDG_DATA_HOME if set, else ~/.local/share),
# defaulting to ~/.local/share/athenaeum/data/athenaeum — no need to launch from the repo root.
nix develop --command cargo run -p athenaeum-mcp-server
```

## Configuration

The server has hardcoded compile-time defaults for the single-user local build.
Override any field by constructing `athenaeum_core::Config` directly (used in
tests with a `tempdir` database path).

| Field | Default | Description |
|---|---|---|
| `db_path` | `~/.local/share/athenaeum/data/athenaeum` | LanceDB database directory — resolved automatically: `$XDG_DATA_HOME/athenaeum/data/athenaeum` if `XDG_DATA_HOME` is set and non-empty, otherwise `~/.local/share/athenaeum/data/athenaeum`; always absolute, never relative to the working directory; tests override with a tempdir |
| `table_name` | `passages` | LanceDB table name |
| `ollama_url` | `http://localhost:11434` | Ollama base URL (no trailing slash) |
| `embed_model` | `nomic-embed-text` | Ollama embedding model |
| `embed_dim` | `768` | Embedding vector dimension |
| `embed_timeout` | `60s` | Total deadline for the Ollama embed request (tolerates cold model load) |
| `embed_connect_timeout` | `5s` | TCP connect deadline (fails fast when Ollama is unreachable) |

No environment-variable overrides exist in this build step.

## Documentation

Start here for comprehensive guides:

- **[architecture.md](docs/architecture.md)** — System overview with diagrams (container, crate map, data paths, schema).
- **[setup.md](docs/setup.md)** — Installation, first run, troubleshooting, build commands.
- **[ingestion.md](docs/ingestion.md)** — Detailed guide for corpus-scale ingestion; critical operational gotchas.
- **[integration.md](docs/integration.md)** — Wiring the server into opencode agents (brainstorm, spar, planner).

For historical context:

- **[decision-brief.md](docs/decision-brief.md)** — Design decisions, scope, deferred features.
- **[archive/](docs/archive/)** — Implementation records and prior documentation.

## Architecture decision records

- [ADR-0001 — Rust over TypeScript + Bun](docs/adr/0001-language-rust-over-typescript.md)
