//! Library management: list, delete, and prune stored documents.
//!
//! Every helper here operates on index rows only; files on disk are never
//! touched. A document's `doc_id` is the canonical absolute path produced by
//! [`crate::ingest`].

use std::path::{Path, PathBuf};

use athenaeum_core::embed::Embedder;
use athenaeum_core::{DocInfo, Engine};
use serde::{Deserialize, Serialize};

use crate::discovery::discover_documents;
use crate::error::IngestError;

/// Result of deleting one document from the library index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteSummary {
    /// The `doc_id` (canonical absolute path) whose rows were removed.
    pub doc_id: String,
    /// Number of stored chunks (rows) that were removed.
    pub deleted_chunks: u64,
}

/// Outcome of [`prune_missing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PruneOutcome {
    /// Prune ran; holds the removed `doc_id`s, sorted (possibly empty).
    Pruned(Vec<String>),
    /// Discovery found no supported files under the directory (empty,
    /// unmounted, or half-synced), so nothing was deleted.
    SkippedEmptyDir,
    /// More than half of the in-scope documents (and more than one) are
    /// missing, so nothing was deleted; pass `force` to override.
    SkippedOverCap {
        /// Number of in-scope documents whose files are missing.
        would_remove: usize,
        /// Number of stored documents in scope for this directory.
        in_scope: usize,
    },
}

/// Resolve `path` to the `doc_id` used as the store key.
///
/// An existing path is canonicalized exactly like [`crate::ingest`] does. A
/// missing path (the file may already be gone) is made absolute; its nearest
/// existing ancestor is canonicalized and the remaining components are
/// re-appended, so symlinked parent directories resolve to the same id that
/// was stored at ingest time.
///
/// # Errors
/// Returns `IngestError::IoFailed` if the path cannot be resolved.
pub fn resolve_doc_id(path: &Path) -> Result<String, IngestError> {
    let resolved = if path.exists() {
        path.canonicalize()
    } else {
        absolute_missing(path)
    };
    let resolved = resolved.map_err(|e| IngestError::IoFailed(e.to_string()))?;
    Ok(resolved.to_string_lossy().into_owned())
}

fn absolute_missing(path: &Path) -> std::io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    for ancestor in absolute.ancestors() {
        if matches!(ancestor.try_exists(), Ok(true)) {
            let rest = absolute
                .strip_prefix(ancestor)
                .map_err(std::io::Error::other)?;
            return Ok(ancestor.canonicalize()?.join(rest));
        }
    }
    Ok(absolute)
}

/// List every stored document, sorted by `doc_id`.
///
/// # Errors
/// Returns `IngestError::StoreFailed` if the store cannot be read.
pub async fn list_documents<E: Embedder>(engine: &Engine<E>) -> Result<Vec<DocInfo>, IngestError> {
    Ok(engine.list_docs().await?)
}

/// Remove every stored passage for the document at `path` (index rows only).
///
/// # Errors
/// Returns `IngestError::NotFound` when no rows are stored for the resolved
/// `doc_id`, `IngestError::IoFailed` if the path cannot be resolved, and
/// `IngestError::StoreFailed` on store errors.
pub async fn delete_document<E: Embedder>(
    engine: &Engine<E>,
    path: &Path,
) -> Result<DeleteSummary, IngestError> {
    let doc_id = resolve_doc_id(path)?;
    let deleted_chunks = engine.delete_doc(&doc_id).await?;
    if deleted_chunks == 0 {
        return Err(IngestError::NotFound(doc_id));
    }
    Ok(DeleteSummary {
        doc_id,
        deleted_chunks,
    })
}

/// Remove stored documents under `dir` whose files no longer exist.
///
/// Scope: a document is in scope when its `doc_id` lies under the
/// canonicalized `dir` (component-wise, so `/corpus` never matches
/// `/corpus2`); without `recursive` only direct children are in scope.
/// Documents outside `dir` are never touched.
///
/// Safety stops (no deletes happen):
/// - discovery finds no supported files under `dir` -> `SkippedEmptyDir`
///   (also when `force` is set);
/// - unless `force`, more than one and more than half of the in-scope
///   documents are missing -> `SkippedOverCap`. A single missing document is
///   never blocked, even in a tiny corpus.
///
/// A document counts as missing only when `try_exists` returns `Ok(false)`,
/// re-checked immediately before each delete; I/O errors keep the document.
/// `doc_id`s containing U+FFFD (lossy non-UTF-8 paths) are never pruned.
///
/// # Errors
/// Returns `IngestError::IoFailed` if `dir` cannot be canonicalized or read,
/// and `IngestError::StoreFailed` on store errors.
pub async fn prune_missing<E: Embedder>(
    engine: &Engine<E>,
    dir: &Path,
    recursive: bool,
    force: bool,
) -> Result<PruneOutcome, IngestError> {
    let root = dir
        .canonicalize()
        .map_err(|e| IngestError::IoFailed(e.to_string()))?;
    if discover_documents(&root, recursive)?.is_empty() {
        return Ok(PruneOutcome::SkippedEmptyDir);
    }

    let scoped: Vec<String> = engine
        .list_docs()
        .await?
        .into_iter()
        .map(|doc| doc.doc_id)
        .filter(|doc_id| is_in_scope(Path::new(doc_id), &root, recursive))
        .collect();
    let candidates: Vec<&String> = scoped.iter().filter(|doc_id| is_missing(doc_id)).collect();

    let would_remove = candidates.len();
    if !force && would_remove > 1 && would_remove * 2 > scoped.len() {
        return Ok(PruneOutcome::SkippedOverCap {
            would_remove,
            in_scope: scoped.len(),
        });
    }

    let mut removed = Vec::new();
    for doc_id in candidates {
        if !is_missing(doc_id) {
            continue;
        }
        if engine.delete_doc(doc_id).await? > 0 {
            removed.push(doc_id.clone());
        }
    }
    removed.sort();
    Ok(PruneOutcome::Pruned(removed))
}

fn is_in_scope(doc_path: &Path, root: &Path, recursive: bool) -> bool {
    if recursive {
        doc_path.starts_with(root)
    } else {
        doc_path.parent() == Some(root)
    }
}

fn is_missing(doc_id: &str) -> bool {
    !doc_id.contains('\u{FFFD}') && matches!(Path::new(doc_id).try_exists(), Ok(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use athenaeum_core::embed::FakeEmbedder;
    use athenaeum_core::Store;

    async fn test_engine(db: &Path) -> Engine<FakeEmbedder> {
        let store = Store::open(db, "passages", 768).await.unwrap();
        Engine::with_parts(FakeEmbedder { dim: 768 }, store, 768)
    }

    async fn seed(engine: &Engine<FakeEmbedder>, doc_id: &str) {
        let passage = (
            "src".to_string(),
            "p. 1".to_string(),
            format!("text {doc_id}"),
        );
        engine.upsert_passages(doc_id, &[passage]).await.unwrap();
    }

    fn id_of(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    fn write_real(path: &Path) -> String {
        std::fs::write(path, "# Real").unwrap();
        id_of(path)
    }

    async fn stored_ids(engine: &Engine<FakeEmbedder>) -> Vec<String> {
        list_documents(engine)
            .await
            .unwrap()
            .into_iter()
            .map(|doc| doc.doc_id)
            .collect()
    }

    #[test]
    fn resolve_doc_id_canonicalizes_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.md");
        std::fs::write(&file, "# A").unwrap();
        let expected = id_of(&file.canonicalize().unwrap());
        assert_eq!(resolve_doc_id(&file).unwrap(), expected);
    }

    #[test]
    fn resolve_doc_id_missing_file_uses_canonical_parent() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone.md");
        let expected = id_of(&dir.path().canonicalize().unwrap().join("gone.md"));
        assert_eq!(resolve_doc_id(&missing).unwrap(), expected);
    }

    #[test]
    fn resolve_doc_id_missing_nested_dirs_use_nearest_existing_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("a").join("b").join("gone.md");
        let canonical = dir.path().canonicalize().unwrap();
        let expected = id_of(&canonical.join("a").join("b").join("gone.md"));
        assert_eq!(resolve_doc_id(&missing).unwrap(), expected);
    }

    #[test]
    fn resolve_doc_id_missing_root_child_is_absolute() {
        let missing = Path::new("/nonexistent-athenaeum-dir/gone.md");
        let resolved = resolve_doc_id(missing).unwrap();
        assert_eq!(resolved, "/nonexistent-athenaeum-dir/gone.md");
    }

    #[tokio::test]
    async fn delete_document_removes_rows_after_file_is_gone() {
        let db = tempfile::tempdir().unwrap();
        let corpus = tempfile::tempdir().unwrap();
        let engine = test_engine(db.path()).await;
        let file = corpus.path().join("note.md");
        std::fs::write(&file, "# Note").unwrap();
        let doc_id = resolve_doc_id(&file).unwrap();
        seed(&engine, &doc_id).await;
        std::fs::remove_file(&file).unwrap();

        let summary = delete_document(&engine, &file).await.unwrap();
        assert_eq!(summary.doc_id, doc_id);
        assert_eq!(summary.deleted_chunks, 1);
        assert!(stored_ids(&engine).await.is_empty());
    }

    #[tokio::test]
    async fn delete_document_unknown_path_is_not_found() {
        let db = tempfile::tempdir().unwrap();
        let engine = test_engine(db.path()).await;
        let missing = Path::new("/nonexistent-athenaeum-dir/x.md");
        let result = delete_document(&engine, missing).await;
        assert!(matches!(result, Err(IngestError::NotFound(_))));
    }

    #[tokio::test]
    async fn prune_removes_only_missing_files_under_dir() {
        let db = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let root = base.path().canonicalize().unwrap();
        let corpus = root.join("corpus");
        std::fs::create_dir_all(&corpus).unwrap();
        std::fs::create_dir_all(root.join("corpus2")).unwrap();
        let kept = write_real(&corpus.join("kept.md"));

        let engine = test_engine(db.path()).await;
        let gone = id_of(&corpus.join("gone.md"));
        let sibling = id_of(&root.join("corpus2").join("gone.md"));
        let outside = id_of(&root.join("outside").join("gone.md"));
        for doc_id in [kept.clone(), gone.clone(), sibling.clone(), outside.clone()] {
            seed(&engine, &doc_id).await;
        }

        let outcome = prune_missing(&engine, &corpus, true, false).await.unwrap();
        assert_eq!(outcome, PruneOutcome::Pruned(vec![gone]));

        let mut expected = vec![kept, sibling, outside];
        expected.sort();
        assert_eq!(stored_ids(&engine).await, expected);
    }

    #[tokio::test]
    async fn prune_non_recursive_skips_subdirectories() {
        let db = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let root = base.path().canonicalize().unwrap();
        let engine = test_engine(db.path()).await;
        let real = write_real(&root.join("real.md"));
        let top = id_of(&root.join("top.md"));
        let nested = id_of(&root.join("sub").join("nested.md"));
        for doc_id in [real.clone(), top.clone(), nested.clone()] {
            seed(&engine, &doc_id).await;
        }

        let outcome = prune_missing(&engine, &root, false, false).await.unwrap();
        assert_eq!(outcome, PruneOutcome::Pruned(vec![top]));

        let outcome = prune_missing(&engine, &root, true, false).await.unwrap();
        assert_eq!(outcome, PruneOutcome::Pruned(vec![nested]));
        assert_eq!(stored_ids(&engine).await, vec![real]);
    }

    #[tokio::test]
    async fn prune_skips_dir_without_supported_files() {
        let db = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let root = base.path().canonicalize().unwrap();
        let engine = test_engine(db.path()).await;
        let gone = id_of(&root.join("gone.md"));
        seed(&engine, &gone).await;

        let outcome = prune_missing(&engine, &root, true, true).await.unwrap();
        assert_eq!(outcome, PruneOutcome::SkippedEmptyDir);
        assert_eq!(stored_ids(&engine).await, vec![gone]);
    }

    #[tokio::test]
    async fn prune_over_cap_skips_unless_forced() {
        let db = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let root = base.path().canonicalize().unwrap();
        let engine = test_engine(db.path()).await;
        let real = write_real(&root.join("real.md"));
        let first = id_of(&root.join("a.md"));
        let second = id_of(&root.join("b.md"));
        for doc_id in [real.clone(), first.clone(), second.clone()] {
            seed(&engine, &doc_id).await;
        }

        let outcome = prune_missing(&engine, &root, true, false).await.unwrap();
        let expected = PruneOutcome::SkippedOverCap {
            would_remove: 2,
            in_scope: 3,
        };
        assert_eq!(outcome, expected);
        assert_eq!(stored_ids(&engine).await.len(), 3);

        let outcome = prune_missing(&engine, &root, true, true).await.unwrap();
        assert_eq!(outcome, PruneOutcome::Pruned(vec![first, second]));
        assert_eq!(stored_ids(&engine).await, vec![real]);
    }

    #[tokio::test]
    async fn prune_never_removes_lossy_doc_ids() {
        let db = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let root = base.path().canonicalize().unwrap();
        let engine = test_engine(db.path()).await;
        let real = write_real(&root.join("real.md"));
        let lossy = id_of(&root.join("bad\u{FFFD}name.md"));
        seed(&engine, &real).await;
        seed(&engine, &lossy).await;

        let outcome = prune_missing(&engine, &root, true, false).await.unwrap();
        assert_eq!(outcome, PruneOutcome::Pruned(vec![]));
        assert_eq!(stored_ids(&engine).await.len(), 2);
    }

    #[tokio::test]
    async fn prune_missing_dir_is_io_error() {
        let db = tempfile::tempdir().unwrap();
        let engine = test_engine(db.path()).await;
        let missing = Path::new("/nonexistent-athenaeum-dir");
        let result = prune_missing(&engine, missing, true, false).await;
        assert!(matches!(result, Err(IngestError::IoFailed(_))));
    }
}
