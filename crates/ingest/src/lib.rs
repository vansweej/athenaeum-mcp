pub mod chunking;
pub mod discovery;
pub mod error;
pub mod extract;
pub mod ingest;
pub mod library;

pub use chunking::{chunk_text, ChunkingConfig, TextChunk};
pub use discovery::discover_documents;
pub use error::IngestError;
pub use extract::{EpubSection, ExtractedDocument, ExtractedPage};
pub use ingest::{ingest, Chunk, IngestSummary};
pub use library::{
    delete_document, list_documents, prune_missing, resolve_doc_id, DeleteSummary, PruneOutcome,
};
