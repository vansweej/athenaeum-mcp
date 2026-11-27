//! athenaeum-mcp-server - MCP server exposing search, ingest_file, list_documents and
//! delete_document over the personal library.

use std::path::PathBuf;
use std::sync::Arc;

use athenaeum_core::{Config, Embedder, Engine};
use athenaeum_ingest::{ingest, IngestError};
use rmcp::{
    handler::server::router::tool::ToolRouter,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, Content, ServerCapabilities, ServerInfo},
    tool, tool_handler, tool_router, ServerHandler, ServiceExt,
};
use schemars::JsonSchema;
use serde::Deserialize;

// ─── Tool input schema ────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchArgs {
    /// Natural-language query sent to the embedding model.
    query: String,
    /// Maximum number of passages to return.
    k: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct IngestArgs {
    /// Path to the PDF, EPUB, Markdown, or Word (.docx) file to ingest.
    path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DeleteArgs {
    /// Absolute path of the document to remove from the index (the doc_id shown by
    /// list_documents; the file itself may already be gone).
    path: String,
}

// ─── Server struct ────────────────────────────────────────────────────────────

#[derive(Clone)]
struct AthenaeumServer<E: Embedder + 'static> {
    engine: Arc<Engine<E>>,
    // The router is accessed by the rmcp macro-generated code, not directly.
    #[allow(dead_code)]
    tool_router: ToolRouter<AthenaeumServer<E>>,
}

#[tool_router]
impl<E: Embedder + 'static> AthenaeumServer<E> {
    fn new(engine: Engine<E>) -> Self {
        Self {
            engine: Arc::new(engine),
            tool_router: Self::tool_router(),
        }
    }

    #[tool(description = "Search the personal library for cited passages")]
    async fn search(
        &self,
        Parameters(SearchArgs { query, k }): Parameters<SearchArgs>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let hits = self
            .engine
            .search(&query, k)
            .await
            .map_err(|e| rmcp::ErrorData::internal_error(e.to_string(), None))?;

        let json = serde_json::to_string(&hits)
            .map_err(|e| rmcp::ErrorData::internal_error(e.to_string(), None))?;

        Ok(CallToolResult::success(vec![Content::text(json)]))
    }

    #[tool(
        description = "Ingest a PDF, EPUB, Markdown, or Word (.docx) file into the personal library"
    )]
    async fn ingest_file(
        &self,
        Parameters(IngestArgs { path }): Parameters<IngestArgs>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let path_buf = PathBuf::from(&path);
        let summary = ingest(&self.engine, &path_buf)
            .await
            .map_err(|e| rmcp::ErrorData::internal_error(e.to_string(), None))?;

        let json = serde_json::to_string(&summary)
            .map_err(|e| rmcp::ErrorData::internal_error(e.to_string(), None))?;

        Ok(CallToolResult::success(vec![Content::text(json)]))
    }

    #[tool(
        description = "List every document stored in the personal library index as a JSON array of {doc_id, source, chunks}. doc_id is the canonical absolute path accepted by delete_document."
    )]
    async fn list_documents(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let docs = self
            .engine
            .list_docs()
            .await
            .map_err(|e| rmcp::ErrorData::internal_error(e.to_string(), None))?;

        let json = serde_json::to_string(&docs)
            .map_err(|e| rmcp::ErrorData::internal_error(e.to_string(), None))?;

        Ok(CallToolResult::success(vec![Content::text(json)]))
    }

    #[tool(
        description = "DESTRUCTIVE: remove a document's passages from the personal library index. Only index rows are deleted; the file on disk is never touched, and a file still present in a watched corpus directory will be re-ingested by the watcher. Pass the absolute doc_id from list_documents."
    )]
    async fn delete_document(
        &self,
        Parameters(DeleteArgs { path }): Parameters<DeleteArgs>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let path_buf = PathBuf::from(&path);
        if path_buf.is_relative() {
            return Err(rmcp::ErrorData::invalid_params(
                "path must be absolute; pass the absolute doc_id from list_documents",
                None,
            ));
        }

        let summary = athenaeum_ingest::delete_document(&self.engine, &path_buf)
            .await
            .map_err(|e| match e {
                IngestError::NotFound(doc_id) => rmcp::ErrorData::invalid_params(
                    format!(
                        "no document stored for {doc_id}; call list_documents to see stored ids"
                    ),
                    None,
                ),
                other => rmcp::ErrorData::internal_error(other.to_string(), None),
            })?;

        let json = serde_json::to_string(&summary)
            .map_err(|e| rmcp::ErrorData::internal_error(e.to_string(), None))?;

        Ok(CallToolResult::success(vec![Content::text(json)]))
    }
}

#[tool_handler]
impl<E: Embedder + 'static> ServerHandler for AthenaeumServer<E> {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "Personal library semantic search over CS, FP, and computer-graphics books and papers.",
        )
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use athenaeum_core::{embed::FakeEmbedder, DocInfo, SearchHit, Store};
    use rmcp::model::RawContent;

    async fn seed(server: &AthenaeumServer<FakeEmbedder>) {
        server
            .engine
            .upsert_passages(
                "book-a.epub",
                &[(
                    "book-a.epub".to_string(),
                    "p. 1".to_string(),
                    "the quick brown fox".to_string(),
                )],
            )
            .await
            .unwrap();
        server
            .engine
            .upsert_passages(
                "book-b.epub",
                &[(
                    "book-b.epub".to_string(),
                    "p. 2".to_string(),
                    "pack my box with five dozen liquor jugs".to_string(),
                )],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn search_tool_returns_hits_as_json() {
        // Keep `dir` alive for the entire test so LanceDB can access the path.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "passages", 768).await.unwrap();
        let engine = Engine::with_parts(FakeEmbedder { dim: 768 }, store, 768);
        let server = AthenaeumServer::new(engine);

        seed(&server).await;

        let result = server
            .search(Parameters(SearchArgs {
                query: "the quick brown fox".to_string(),
                k: 2,
            }))
            .await;

        let ok = result.expect("search should succeed");
        let text = match &ok.content[0].raw {
            RawContent::Text(t) => &t.text,
            _ => panic!("expected text content"),
        };
        let hits: Vec<SearchHit> = serde_json::from_str(text).unwrap();
        assert!(!hits.is_empty());
        assert_eq!(hits[0].source, "book-a.epub");
        assert!(
            hits[0].score >= 0.0 && hits[0].score <= 1.0,
            "score out of range: {}",
            hits[0].score
        );
    }

    #[tokio::test]
    async fn search_tool_empty_query_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "passages", 768).await.unwrap();
        let engine = Engine::with_parts(FakeEmbedder { dim: 768 }, store, 768);
        let server = AthenaeumServer::new(engine);

        let result = server
            .search(Parameters(SearchArgs {
                query: "".to_string(),
                k: 5,
            }))
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn ingest_file_tool_returns_summary_json() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "passages", 768).await.unwrap();
        let engine = Engine::with_parts(FakeEmbedder { dim: 768 }, store, 768);
        let server = AthenaeumServer::new(engine);

        let result = server
            .ingest_file(Parameters(IngestArgs {
                path: "../parser-spike/tests/fixtures/sample.epub".to_string(),
            }))
            .await;

        let ok = result.expect("ingest_file should succeed");
        let text = match &ok.content[0].raw {
            RawContent::Text(t) => &t.text,
            _ => panic!("expected text content"),
        };
        let summary: athenaeum_ingest::IngestSummary = serde_json::from_str(text).unwrap();
        assert_eq!(summary.documents, 1);
        assert!(summary.chunks > 0);
    }

    #[tokio::test]
    async fn ingest_file_tool_error_on_bad_path() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "passages", 768).await.unwrap();
        let engine = Engine::with_parts(FakeEmbedder { dim: 768 }, store, 768);
        let server = AthenaeumServer::new(engine);

        let result = server
            .ingest_file(Parameters(IngestArgs {
                path: "/nonexistent/file.epub".to_string(),
            }))
            .await;

        assert!(result.is_err(), "expected error for non-existent path");
    }

    #[tokio::test]
    async fn router_registers_all_tools() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "passages", 768).await.unwrap();
        let engine = Engine::with_parts(FakeEmbedder { dim: 768 }, store, 768);
        let server = AthenaeumServer::new(engine);

        for name in ["search", "ingest_file", "list_documents", "delete_document"] {
            assert!(
                server.tool_router.has_route(name),
                "tool {name} must be registered"
            );
        }
    }

    #[tokio::test]
    async fn list_and_delete_document_tools_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "passages", 768).await.unwrap();
        let engine = Engine::with_parts(FakeEmbedder { dim: 768 }, store, 768);
        let server = AthenaeumServer::new(engine);
        let fixture = "../parser-spike/tests/fixtures/sample.epub";

        server
            .ingest_file(Parameters(IngestArgs {
                path: fixture.to_string(),
            }))
            .await
            .expect("ingest_file should succeed");
        let doc_id = PathBuf::from(fixture)
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let listed = server
            .list_documents()
            .await
            .expect("list_documents should succeed");
        let text = match &listed.content[0].raw {
            RawContent::Text(t) => &t.text,
            _ => panic!("expected text content"),
        };
        let docs: Vec<DocInfo> = serde_json::from_str(text).unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].doc_id, doc_id);
        assert!(docs[0].chunks > 0);

        let deleted = server
            .delete_document(Parameters(DeleteArgs {
                path: doc_id.clone(),
            }))
            .await
            .expect("delete_document should succeed");
        let text = match &deleted.content[0].raw {
            RawContent::Text(t) => &t.text,
            _ => panic!("expected text content"),
        };
        let summary: athenaeum_ingest::DeleteSummary = serde_json::from_str(text).unwrap();
        assert_eq!(summary.doc_id, doc_id);
        assert!(summary.deleted_chunks > 0);

        let listed = server
            .list_documents()
            .await
            .expect("list_documents should succeed");
        let text = match &listed.content[0].raw {
            RawContent::Text(t) => &t.text,
            _ => panic!("expected text content"),
        };
        let docs: Vec<DocInfo> = serde_json::from_str(text).unwrap();
        assert!(docs.is_empty());
    }

    #[tokio::test]
    async fn delete_document_tool_unknown_path_errors() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "passages", 768).await.unwrap();
        let engine = Engine::with_parts(FakeEmbedder { dim: 768 }, store, 768);
        let server = AthenaeumServer::new(engine);

        let err = server
            .delete_document(Parameters(DeleteArgs {
                path: "/nonexistent/file.epub".to_string(),
            }))
            .await
            .expect_err("expected error for unknown document");
        assert!(err.message.contains("list_documents"));
    }

    #[tokio::test]
    async fn delete_document_tool_rejects_relative_path() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "passages", 768).await.unwrap();
        let engine = Engine::with_parts(FakeEmbedder { dim: 768 }, store, 768);
        let server = AthenaeumServer::new(engine);

        let err = server
            .delete_document(Parameters(DeleteArgs {
                path: "relative/file.epub".to_string(),
            }))
            .await
            .expect_err("expected error for relative path");
        assert!(err.message.contains("absolute"));
    }

    #[tokio::test]
    async fn get_info_advertises_tools() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "passages", 768).await.unwrap();
        let engine = Engine::with_parts(FakeEmbedder { dim: 768 }, store, 768);
        let server = AthenaeumServer::new(engine);

        let info = server.get_info();
        assert!(
            info.capabilities.tools.is_some(),
            "tools capability must be advertised"
        );
        assert!(
            info.instructions.as_ref().is_some_and(|s| !s.is_empty()),
            "instructions must be present and non-empty"
        );
    }
}

// ─── Entry point ─────────────────────────────────────────────────────────────

#[cfg(not(tarpaulin_include))]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let engine = Engine::new(Config::default()).await?;
    let server = AthenaeumServer::new(engine);
    let service = server.serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}
