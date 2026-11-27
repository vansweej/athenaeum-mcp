# Ingestion Guide — Loading Your Corpus

Detailed guidance for ingesting a considerable library of PDF, EPUB, Markdown, and Word (.docx) files into the personal knowledge engine.

---

## Overview: Entry Points

| Method | Use Case | Scale |
|--------|----------|-------|
| **CLI: `athenaeum-ingest`** | Bulk directory ingestion | 10–1000+ documents |
| **MCP tool: `ingest_file`** | Single file via agent | 1–5 documents per session |
| **CLI: `athenaeum-ingest list` / `delete <PATH>` / `--prune`** | Inspect and remove stored documents | Any |
| **MCP tools: `list_documents` / `delete_document`** | Inspect and remove via agent (delete is destructive) | Any |

**Recommendation:** Use the CLI for corpus-scale loading. Use the MCP tool for ad-hoc ingestion during agent sessions.

---

## Document dedup via upsert (since v0.2)

Ingestion is now dedup-aware. When you re-ingest a file, its prior chunks are
replaced rather than duplicated. This is a document-level upsert (delete-then-add)
keyed on `doc_id` — the canonicalized absolute file path.

```mermaid
flowchart TD
    A[ingest file] --> B[canonicalize path = doc_id]
    B --> C[extract + chunk]
    C --> D[embed chunks]
    D --> E["upsert_doc(doc_id)"]
    E --> F["DELETE WHERE doc_id = sql_quote(path)"]
    F --> G["add(vectors, passages)"]
    G --> H[(LanceDB table)]
```

The delete predicate is SQL-quoted (`'` → `''`) so paths containing apostrophes
(e.g. `O'Reilly - SICP.pdf`) are safe. The chunking logic (`chunking.rs`) is
unchanged — upsert replaces the storage layer only.

### Schema change (v0.2)

A `doc_id` column was added to the LanceDB schema (breaking change). If you
have an existing store from a prior version, delete it before running the new
binary:

```bash
rm -rf ~/.local/share/athenaeum/data/athenaeum
```

Then re-ingest your corpus. This is a one-time migration; subsequent ingests
will use the upsert path and re-ingestion of the same file will replace its
prior chunks rather than duplicate them.

---

## Supported Formats & Extraction Behavior

### PDF Files

**Supported:** Text-based PDFs (searchable text).

**Not supported:** Scanned PDFs or image-only PDFs (no OCR).

**Extraction:**
- Text extracted page-by-page using `pdfium-render`.
- Title derived from filename stem (e.g., `my-book.pdf` → title `my-book`).
- Location metadata: `page N` (1-indexed).

**Example:**
```
File: algorithms.pdf
Extracted: 
  - title: "algorithms"
  - page 1: "Introduction to algorithms..."
  - page 2: "Chapter 1: Foundations..."
  - ...
```

### EPUB Files

**Supported:** Standard EPUB 2/3 with HTML spine items.

**Extraction:**
- Spine items iterated in order.
- Chapters detected via `<h1>` HTML tags.
- Sections detected via `<h2>` HTML tags.
- HTML tags stripped; plain text extracted.
- Title from EPUB metadata, or filename stem if metadata missing.
- Location metadata: `chapter > section` (or just chapter/section if only one present).

**Example:**
```
File: book.epub
Extracted:
  - title: "The Art of Computer Programming"
  - chapter: "Chapter 1", section: "Basics": "In this chapter..."
  - chapter: "Chapter 1", section: "Advanced": "Moving to advanced topics..."
  - chapter: "Chapter 2", section: None: "Chapter 2 begins..."
  - ...
```

**Limitations:**
- Simple HTML tag matching (not a full HTML parser); malformed HTML may yield incomplete text.
- Chapters and sections detected only via `<h1>` and `<h2>` tags; other heading levels ignored.

### Word (.docx) Files

**Supported:** `.docx` files (Office Open XML; case-insensitive extension matching). Legacy binary `.doc` files are not supported and are rejected as an unsupported file type.

**Extraction:**
- Title derived from filename stem (e.g., `quality-manual.docx` -> title `quality-manual`), same convention as Markdown. The built-in document title (`docProps/core.xml`) is deliberately ignored because it is often stale (e.g. `Document1` or a template name).
- Read with pure-Rust crates (`zip` + `xml-rs`, already used by the EPUB path); no system dependencies.
- Heading levels come from paragraph styles in `word/styles.xml`: a style's outline level (`w:outlineLvl`, 0 = level 1) or its built-in name `heading 1` ... `heading 9`. This works for localized Word (e.g. the Dutch style id `Kop1` keeps the built-in name `heading 1`). A paragraph's own outline level overrides its style; documents without `word/styles.xml` fall back to the style ids `Heading1` ... `Heading9`.
- Level 1 headings become the **chapter**; level 2 headings become the **section** (resets on each new chapter); level 3 and deeper are folded into the body text, exactly like Markdown (see below).
- The `Title` style is not treated as a heading; its text goes into the body.
- Tabs and line breaks become spaces, non-breaking hyphens become `-`, and table cells are separated by spaces (tables are flattened to plain text).
- Field codes, tracked deletions, and the source side of tracked moves are skipped, so moved text appears once. Text boxes stored as `mc:AlternateContent` are read from the `mc:Choice` branch only, so their text is not duplicated.
- Paragraphs inside text boxes are merged into the surrounding paragraph's text; a heading style inside a text box never starts a chapter or section.
- Table-of-contents entries (content controls, `w:sdt`) are indexed as ordinary body text.
- Location metadata: `chapter > section`, same format as EPUB and Markdown.

**Limitations:**
- Footnotes, endnotes, comments, headers, and footers are not read.
- List numbering (e.g. `1.` or `a)`) is lost; only the item text is kept.
- Heading styles that only inherit their level through `w:basedOn` are not detected as headings.
- Each part read from the archive (`word/document.xml`, `word/styles.xml`) is capped at 64 MiB uncompressed (zip-bomb guard); a larger part fails with a parse error.
- Password-protected (encrypted) `.docx` files are not ZIP archives and fail with a parse error.
- Embedded images are ignored (no OCR).

### Markdown Files

**Supported:** `.md` and `.markdown` files (case-insensitive extension matching).

**Extraction:**
- Title derived from filename stem (e.g., `quality-manual.md` -> title `quality-manual`), same convention as PDF and Word (.docx).
- Leading YAML front matter (`---` ... `---`) is stripped unconditionally — it is not parsed into fields.
- `#` headings become the **chapter**; `##` headings become the **section** (resets on each new `#`).
- `###` and deeper headings are folded into the surrounding body text (not used for citations), mirroring how EPUB ignores heading levels beyond `<h2>`.
- Inline formatting (bold, italic, links) and code spans are reduced to their visible plain text by the Markdown parser (pulldown-cmark) — no manual stripping needed.
- Fenced code blocks and tables are flattened to plain text; this may split awkwardly under sentence-boundary chunking (see Known Limitations).
- Location metadata: `chapter > section`, same format as EPUB.

**Example:**
```
File: quality-manual.md
Extracted:
  - title: "quality-manual"
  - chapter: "Calibration", section: "Tolerances": "All instruments must be calibrated..."
  - chapter: "Calibration", section: None: "General calibration procedures..."
  - ...
```

```mermaid
flowchart TD
    A[read .md file] --> B[strip_front_matter]
    B --> C["pulldown-cmark Parser (event stream)"]
    C --> D{event}
    D -->|Start Heading| E[flush current body -> EpubSection]
    D -->|Text / Code| F[append to body or heading buffer]
    D -->|End Heading H1| G[set chapter, reset section]
    D -->|End Heading H2| H[set section]
    D -->|End Heading H3plus| I[append heading text to body]
    E --> J[sections]
    J --> K[chunk_text per section]
    K --> L["Chunk (title, chapter, section, text)"]
```

```mermaid
flowchart LR
    H1["# Calibration"] --> CH["chapter = Calibration"]
    H2["## Tolerances"] --> SE["section = Tolerances"]
    H3["### Notes"] --> BODY["folded into body text"]
    CH --> LOC["citation: Calibration &gt; Tolerances"]
    SE --> LOC
```

---

## Chunking Model

Text is split at **sentence boundaries** with configurable overlap:

| Parameter | Default | Description |
|-----------|---------|-------------|
| `min_tokens` | 500 | Target minimum tokens per chunk |
| `max_tokens` | 1000 | Target maximum tokens per chunk |
| `overlap_tokens` | 100 | Overlap between consecutive chunks |

**Token estimation:** `word_count × 1.3` (standard LLM approximation, rounded up).

**Algorithm:**
1. Split text into sentences (boundaries: `.`, `!`, `?` followed by space and uppercase letter).
2. Group sentences into chunks, targeting `min_tokens` to `max_tokens`.
3. When a chunk reaches `max_tokens`, start a new chunk.
4. Add overlap from the previous chunk to preserve context.

**Example:**
```
Text: "Sentence 1. Sentence 2. Sentence 3. Sentence 4. Sentence 5."
Tokens: [50, 60, 55, 70, 65] (hypothetical)

Chunk 1: "Sentence 1. Sentence 2. Sentence 3." (165 tokens)
Chunk 2: "Sentence 3. Sentence 4." (125 tokens, with overlap from Chunk 1)
Chunk 3: "Sentence 4. Sentence 5." (135 tokens, with overlap from Chunk 2)
```

**Reasoning about chunk counts:**
- A 100-page book with ~250 words per page = ~25,000 words.
- At 1.3 tokens/word = ~32,500 tokens.
- With 500–1000 token chunks = ~32–65 chunks per book.
- Adjust `min_tokens` and `max_tokens` in `crates/ingest/src/chunking.rs` if needed.

---

## Recommended Corpus Workflow

Follow the decision brief's validated build sequence:

```mermaid
flowchart TD
    A["1. Pick 5–10 representative<br/>books/papers"] --> B["2. Create test directory<br/>corpus-test/"]
    B --> C["3. athenaeum-ingest corpus-test/"]
    C --> D["4. Run real queries<br/>via search tool"]
    D --> E{Result quality<br/>good?}
    E -->|no| F["Investigate:<br/>- Embedding quality<br/>- Chunking params<br/>- Corpus selection"]
    F --> D
    E -->|yes| G["5. Ingest remaining library<br/>in batches"]
    G --> H["6. Spot-check citations<br/>and coverage"]
    H --> I["✓ Corpus ready"]
```

**Why validate first?**
- Embedding quality on technical/code-heavy content is unproven with a general text model.
- Chunking parameters may need tuning for your corpus.
- Early validation prevents wasting time on a full ingest that yields poor results.

---

## CLI Reference: `athenaeum-ingest`

### Usage

```bash
athenaeum-ingest <DIR> [OPTIONS]
athenaeum-ingest list [--json]
athenaeum-ingest delete <PATH>

Options (ingest form):
  -r, --recursive    Recursively ingest files in subdirectories
  -v, --verbose      Verbose output with detailed logging
      --prune        After ingesting, remove stored documents under DIR whose files no longer exist
      --force-prune  With --prune, allow removing more than half of the documents under DIR
  -h, --help         Print help information
```

### Examples

**Ingest a single directory:**
```bash
nix develop --command cargo run -p athenaeum-ingest -- /path/to/documents
```

**Recursively ingest subdirectories:**
```bash
nix develop --command cargo run -p athenaeum-ingest -- /path/to/documents --recursive
```

**Verbose output:**
```bash
nix develop --command cargo run -p athenaeum-ingest -- /path/to/documents --recursive --verbose
```

### Library management: list, delete, prune

- `athenaeum-ingest list` prints `CHUNKS  DOC_ID` for every stored document; `--json` prints
  an array of `{doc_id, source, chunks}`.
- `athenaeum-ingest delete <PATH>` removes that document's passages from the index. The path
  may already be gone from disk. An unknown path exits non-zero; run `athenaeum-ingest list`
  to see the exact stored ids (canonical absolute paths).
- A directory literally named `list` or `delete` must be written as `./list` / `./delete`.
- `--prune` (opt-in, off by default) runs after the ingest loop. It removes stored documents
  whose `doc_id` lies under DIR (only direct children without `--recursive`) and whose file
  no longer exists. Documents ingested from outside DIR are never touched, and a parse
  failure never prunes a file that still exists.
- Prune safety stops (both print a message and exit 0, so a watcher never fails):
  - If DIR contains no supported files (empty, unmounted, or half-synced folder), prune is
    skipped entirely.
  - If more than one and more than half of the in-scope documents are missing, prune is
    skipped; re-run with `--prune --force-prune` to remove them. A single missing document
    is always removed, even in a tiny corpus.
- Renaming or moving a folder that holds more than half of the in-scope documents makes
  every watcher run report the over-cap skip (search then returns duplicates under the old
  and new ids) until `athenaeum-ingest <DIR> -r --prune --force-prune` is run once by hand.
  The prune messages appear in the watcher's log.
- For the watcher, append `--prune` to the existing command:
  `athenaeum-ingest ~/Documents/corpus --recursive --verbose --prune`.
- Delete and prune remove index rows only, never files. Every re-ingest, delete, and prune
  leaves LanceDB tombstones; a watcher that re-ingests on every change accumulates them, and
  compaction is not implemented yet.
- The CLI and the MCP server are separate writers on one LanceDB table with optimistic
  commits; a concurrent write may fail with a store error - just retry.
- Known limitations: a document reached through a symlinked subdirectory is stored under
  its resolved real path (outside DIR) and is never pruned by a prune of DIR; `doc_id`s are
  case-sensitive; discovery follows directory symlinks, so a symlink loop inside DIR makes
  discovery (ingest and prune) recurse until it fails.

### Output Example

```
Found 5 file(s) to ingest in /path/to/documents
[1/5] Ingesting book1.pdf... ✓ (45 chunks)
[2/5] Ingesting book2.epub... ✓ (38 chunks)
[3/5] Ingesting paper.pdf... ✓ (12 chunks)
[4/5] Ingesting chapter.epub... ✓ (28 chunks)
[5/5] Ingesting invalid.txt... ✗ Error: unsupported file type: txt

============================================================
Ingestion Summary
============================================================
Total files processed: 5
Successful: 4
Failed: 1
Total documents: 4
Total chunks: 123
```

### File Discovery

- Recursively discovers `.pdf`, `.epub`, `.md`, `.markdown`, and `.docx` files (case-insensitive); legacy `.doc` files are skipped.
- Skips all other file types silently (or reports error if `--verbose`).
- Files are processed in sorted order for consistent runs.
- Progress is printed per-file with chunk count.

---

## Operating at Scale: Critical Gotchas

### ⚠️ Gotcha 1: Re-running Without Upsert Creates Duplicates (pre-v0.2 only)

**Note:** Since v0.2 the ingestion path is dedup-aware (upsert by `doc_id`). Re-ingesting the same file replaces its prior chunks rather than duplicating them. This gotcha applies only if you are running a pre-v0.2 binary.

**To reset the store entirely:**
```bash
rm -rf ~/.local/share/athenaeum/data/athenaeum
```

### ⚠️ Gotcha 2: Per-Document Single Embed Call

**The Problem:**
`Engine::add_passages()` sends **all chunks of a document in one Ollama request**. Large documents mean large requests.

**Example:**
```
Book: 500 pages, 50 chunks
Ollama request: POST /api/embed with 50 text strings
Response: 50 × 768-dim vectors
```

**Impact:**
- Memory usage on the Ollama instance scales with document size.
- Latency per document is higher (but fewer round-trips).
- Very large PDFs (1000+ pages) may hit Ollama memory limits.

**Mitigation:**
- Ingest large documents in batches (split into multiple files).
- Monitor Ollama memory usage during ingestion.
- If Ollama crashes, reduce document size or increase Ollama's memory allocation.

### ⚠️ Gotcha 3: Sequential Processing, No Resume

**The Problem:**
Files are processed one at a time. If the CLI is interrupted (Ctrl+C, crash, network failure), there is **no checkpoint**. Since v0.2 uses upsert, re-running is safe (no duplicates), but any partially-ingested file will be re-processed from scratch.

**Mitigation:**
- Ingest in smaller batches (e.g., 10–20 files per run).
- Future enhancement: Checkpoint/resume support (not yet implemented).

---

## Throughput & Sizing Guidance

### Typical Performance

- **Embedding rate:** ~100–500 chunks per minute (depends on Ollama hardware and text size).
- **Bottleneck:** Ollama embedding latency (network + model inference).

### Estimating Ingestion Time

```
Total chunks = (total words in corpus / 1.3) / avg_tokens_per_chunk
Time ≈ total_chunks / embedding_rate

Example:
- Corpus: 10 books × 100,000 words each = 1,000,000 words
- Chunks: 1,000,000 / 1.3 / 750 (avg) ≈ 1,026 chunks
- At 300 chunks/min: ~3.4 minutes
```

### Batching Strategy

For a large library (1000+ documents):

1. **Organize into subdirectories** by category or size:
   ```
   corpus/
     ├── cs-fundamentals/
     ├── fp-theory/
     ├── graphics/
   ```

2. **Ingest incrementally:**
   ```bash
   athenaeum-ingest corpus/cs-fundamentals
   athenaeum-ingest corpus/fp-theory
   athenaeum-ingest corpus/graphics
   ```

3. **Verify after each batch:**
   ```bash
   # Run a few test queries to confirm quality
   ```

4. **If quality is poor, delete and restart:**
   ```bash
   rm -rf ~/.local/share/athenaeum/data/athenaeum
   # Adjust chunking params or corpus selection
   ```

---

## Verifying Ingestion

### 1. Check Chunk Count

After ingestion, the summary shows total chunks:

```
Total chunks: 123
```

### 2. Query Known Content

Use the `search` tool to query for content you know is in the corpus:

```json
{
  "query": "machine learning",
  "k": 5
}
```

### 3. Verify Citations

Each result includes `source` and `location`:

```json
{
  "source": "algorithms.pdf",
  "location": "page 42",
  "text": "Machine learning is the study of...",
  "score": 0.87
}
```

Confirm that:
- `source` matches the document you ingested.
- `location` is reasonable (e.g., page number is within the document).
- `text` is the actual passage from the document.

### 4. Spot-Check Coverage

Query for different topics to ensure diverse coverage:

```bash
search("functional programming", k=5)
search("graphics rendering", k=5)
search("type systems", k=5)
```

If any query returns no results or low scores, investigate:
- Is the content actually in the corpus?
- Is the embedding model capturing the semantics?
- Do the chunks need different parameters?

---

## Known Limitations & Future Improvements

### Current Limitations

1. **PDF text extraction** — Works only with text-based PDFs (not scanned images). No OCR support.
2. **EPUB chapter detection** — Simple HTML tag matching (not a full HTML parser). Malformed HTML may yield incomplete text.
3. **Markdown code/table flattening** — Fenced code blocks and tables are reduced to plain text; sentence-boundary chunking may split them awkwardly (v1 limitation).
4. **Token estimation** — Approximate (1 word ≈ 1.3 tokens). Not a real tokenizer.
5. **Sentence splitting** — Simple heuristic (may not work for all languages or punctuation styles).
6. **No compaction** - Re-ingest is a whole-document upsert, but deletes and upserts leave LanceDB tombstones until a compaction (not implemented yet).
7. **No resume** — Interrupted runs must be restarted from scratch.

8. **Word (.docx) coverage** - Footnotes, headers, footers, and list numbering are not extracted; tables are flattened; parts over 64 MiB are rejected; legacy `.doc` is unsupported.

### Potential Future Improvements

1. **OCR support** — Add image-based PDF support via OCR.
2. **Advanced HTML parsing** — Use a proper HTML parser for more robust EPUB extraction.
3. **Language-specific chunking** — Support for different languages and punctuation.
4. **Real tokenizer** — Use the actual `nomic-embed-text` tokenizer for precise counts.
5. **Progress persistence** — Resume interrupted ingestion jobs.
6. **Parallel processing** — Process multiple files concurrently.
7. **Metadata extraction** — Extract author, publication date, etc. from documents.
8. **Upsert mode** — Replace existing passages instead of appending.

---

## Troubleshooting

### CLI Hangs or Crashes

**Symptom:** `athenaeum-ingest` stops responding or crashes mid-run.

**Likely cause:** Ollama out of memory or network timeout.

**Fix:**
- Check Ollama logs: `ollama serve` (in another terminal).
- Increase Ollama memory allocation (see Ollama docs).
- Reduce document size or chunk size.
- Restart Ollama and retry.

### "Unsupported file type" for `.pdf` or `.epub`

**Symptom:** CLI reports `✗ Error: unsupported file type: pdf` for a valid PDF.

**Likely cause:** File extension is uppercase (`.PDF`) or has extra characters.

**Fix:**
- Rename to lowercase: `mv MyBook.PDF mybook.pdf`
- Check for hidden characters: `ls -la`

### Search Returns No Results After Ingestion

**Symptom:** CLI reports successful ingestion, but `search(query, k)` returns `[]`.

**Likely causes:**
1. Ollama not running or model not loaded.
2. Query is too specific or semantically distant from corpus.

**Fix:**
- Verify Ollama: `curl http://localhost:11434/api/tags`
- Try a broader query: `search("book", k=5)`

### "Empty document" Error

**Symptom:** CLI reports `✗ Error: empty document` for a file.

**Likely cause:** PDF has no text (scanned image) or EPUB has no spine items.

**Fix:**
- For PDFs: Use OCR or convert to text-based PDF.
- For EPUBs: Verify the file is valid (try opening in an EPUB reader).

---

## Next Steps

- **[setup.md](setup.md)** — Verify your environment is ready.
- **[integration.md](integration.md)** — Wire the server into opencode agents.
- **[architecture.md](architecture.md)** — Understand the system design.
