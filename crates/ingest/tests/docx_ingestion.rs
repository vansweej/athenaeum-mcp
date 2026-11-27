use std::io::Write;
use std::path::Path;

use athenaeum_core::{embed::FakeEmbedder, Engine, Store};
use athenaeum_ingest::{ingest, IngestError};
use zip::{write::SimpleFileOptions, ZipWriter};

/// WordprocessingML main namespace used by the synthetic document.
const NAMESPACE: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

/// Build a `w:p` paragraph, optionally tagged with a `w:pStyle` id.
fn paragraph(style: Option<&str>, text: &str) -> String {
    let props = style
        .map(|id| format!(r#"<w:pPr><w:pStyle w:val="{id}"/></w:pPr>"#))
        .unwrap_or_default();
    format!("<w:p>{props}<w:r><w:t>{text}</w:t></w:r></w:p>")
}

/// Write a minimal `.docx` (only `word/document.xml`, no `styles.xml`) to `path`.
fn write_sample_docx(path: &Path) {
    let body = [
        paragraph(Some("Heading1"), "Calibration"),
        paragraph(
            None,
            "General calibration procedures apply to every instrument.",
        ),
        paragraph(Some("Heading2"), "Tolerances"),
        paragraph(None, "All instruments must be calibrated within tolerance."),
    ]
    .concat();
    let xml = format!(r#"<w:document xmlns:w="{NAMESPACE}"><w:body>{body}</w:body></w:document>"#);
    let file = std::fs::File::create(path).unwrap();
    let mut writer = ZipWriter::new(file);
    writer
        .start_file("word/document.xml", SimpleFileOptions::default())
        .unwrap();
    writer.write_all(xml.as_bytes()).unwrap();
    writer.finish().unwrap();
}

#[tokio::test]
async fn ingest_docx_end_to_end() {
    let db = tempfile::tempdir().unwrap();
    let store = Store::open(db.path(), "passages", 768).await.unwrap();
    let engine = Engine::with_parts(FakeEmbedder { dim: 768 }, store, 768);

    let docs = tempfile::tempdir().unwrap();
    let path = docs.path().join("quality-manual.docx");
    write_sample_docx(&path);

    let summary = ingest(&engine, &path).await.expect("ingest should succeed");
    assert_eq!(summary.documents, 1);
    assert!(summary.chunks >= 2, "expected one chunk per section");

    let hits = engine
        .search("calibration tolerances", 10)
        .await
        .expect("search should succeed");
    assert!(!hits.is_empty(), "ingested data should be searchable");
    assert!(
        hits.iter().all(|h| h.source == "quality-manual"),
        "source must be the file stem, got: {:?}",
        hits
    );
    assert!(
        hits.iter()
            .any(|h| h.location == "Calibration > Tolerances"),
        "expected a 'Calibration > Tolerances' location, got: {:?}",
        hits
    );
    assert!(
        hits.iter().any(|h| h.location == "Calibration"),
        "expected a chapter-only 'Calibration' location, got: {:?}",
        hits
    );
}

#[tokio::test]
async fn ingest_legacy_doc_is_unsupported() {
    let db = tempfile::tempdir().unwrap();
    let store = Store::open(db.path(), "passages", 768).await.unwrap();
    let engine = Engine::with_parts(FakeEmbedder { dim: 768 }, store, 768);

    let docs = tempfile::tempdir().unwrap();
    let path = docs.path().join("legacy.doc");
    std::fs::write(&path, b"not a word document").unwrap();

    let result = ingest(&engine, &path).await;
    assert!(matches!(result, Err(IngestError::UnsupportedFileType(_))));
}
