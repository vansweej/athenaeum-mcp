use crate::error::IngestError;
use epub::doc::EpubDoc;
use pdfium_render::prelude::*;
use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};
use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::path::Path;
use xml::attribute::OwnedAttribute;
use xml::reader::{EventReader, XmlEvent};
use zip::ZipArchive;

#[derive(Debug, Clone)]
pub struct ExtractedDocument {
    pub title: String,
    pub pages: Vec<ExtractedPage>,
}

#[derive(Debug, Clone)]
pub struct ExtractedPage {
    pub page_number: u32,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct EpubSection {
    pub chapter: Option<String>,
    pub section: Option<String>,
    pub text: String,
}

#[cfg(not(tarpaulin_include))]
pub async fn extract_pdf(path: &Path) -> Result<ExtractedDocument, IngestError> {
    let pdfium = Pdfium::default();
    let document = pdfium
        .load_pdf_from_file(path, None)
        .map_err(|e| IngestError::ParseFailed(format!("failed to load pdf: {}", e)))?;

    let title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();

    let mut pages = Vec::new();

    for (i, page) in document.pages().iter().enumerate() {
        let text = page
            .text()
            .map_err(|e| IngestError::ParseFailed(format!("failed to extract text: {}", e)))?
            .all();

        if !text.trim().is_empty() {
            pages.push(ExtractedPage {
                page_number: (i + 1) as u32,
                text,
            });
        }
    }

    if pages.is_empty() {
        return Err(IngestError::ParseFailed("empty document".to_string()));
    }

    Ok(ExtractedDocument { title, pages })
}

pub async fn extract_epub(path: &Path) -> Result<(String, Vec<EpubSection>), IngestError> {
    let mut doc = EpubDoc::new(path)
        .map_err(|e| IngestError::ParseFailed(format!("failed to open epub: {}", e)))?;

    let title = doc
        .mdata("title")
        .map(|m| m.value.clone())
        .unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string()
        });

    let mut sections = Vec::new();
    let mut current_chapter: Option<String> = None;
    let mut current_section: Option<String> = None;

    // Iterate through spine items
    while let Some((content, _mime)) = doc.get_current_str() {
        // Extract chapter from <h1> tags
        if let Some(h1_text) = extract_heading(&content, "h1") {
            current_chapter = Some(h1_text);
            current_section = None; // Reset section when chapter changes
        }

        // Extract section from <h2> tags
        if let Some(h2_text) = extract_heading(&content, "h2") {
            current_section = Some(h2_text);
        }

        // Strip HTML tags to get plain text
        let text = strip_html_tags(&content);

        if !text.trim().is_empty() {
            sections.push(EpubSection {
                chapter: current_chapter.clone(),
                section: current_section.clone(),
                text,
            });
        }

        // Move to next spine item
        if !doc.go_next() {
            break;
        }
    }

    if sections.is_empty() {
        return Err(IngestError::ParseFailed("empty document".to_string()));
    }

    Ok((title, sections))
}

pub async fn extract_md(path: &Path) -> Result<(String, Vec<EpubSection>), IngestError> {
    let raw = tokio::fs::read_to_string(path)
        .await
        .map_err(|e| IngestError::IoFailed(e.to_string()))?;

    let title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();

    let content = strip_front_matter(&raw);
    let sections = parse_markdown_sections(content);

    if sections.is_empty() {
        return Err(IngestError::ParseFailed("empty document".to_string()));
    }

    Ok((title, sections))
}

/// Strip a leading YAML front-matter block (`---` … `---`) from the content.
///
/// If the content does not begin with exactly `---` (followed by a newline) or
/// there is no closing `---` fence, the original slice is returned unchanged.
fn strip_front_matter(content: &str) -> &str {
    // Opening fence must be the very first line.
    let rest = if let Some(r) = content.strip_prefix("---\r\n") {
        r
    } else if let Some(r) = content.strip_prefix("---\n") {
        r
    } else {
        return content;
    };

    // Find the closing fence.
    for (offset, line) in line_offsets(rest) {
        if line == "---" {
            // Return everything after the closing fence line (including its newline).
            let after = offset + line.len();
            let after = after + rest[after..].find('\n').map_or(0, |i| i + 1);
            return &rest[after..];
        }
    }

    // No closing fence — return original unchanged.
    content
}

/// Iterate `(byte_offset_of_line_start, line_without_newline)` over `s`.
fn line_offsets(s: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0;
    s.split('\n').map(move |line| {
        let start = offset;
        // +1 for the '\n' that split consumed (may overshoot at EOF, harmless).
        offset += line.len() + 1;
        // Strip the optional '\r' so lines ending with \r\n compare cleanly.
        (start, line.trim_end_matches('\r'))
    })
}

/// Parse Markdown content into [`EpubSection`]s using pulldown-cmark.
///
/// Rules:
/// - `# H1` → flush current body, set `current_chapter`, reset `current_section`.
/// - `## H2` → flush current body, set `current_section`.
/// - `### H3+` → heading text folded into the body of the current section.
/// - Body text accumulates via `Text` and `Code` events; `SoftBreak`/`HardBreak`
///   become spaces.
/// - Each heading *Start* triggers a flush of the body accumulated under the
///   previous heading (flush-before-apply ordering).
fn parse_markdown_sections(content: &str) -> Vec<EpubSection> {
    let mut sections: Vec<EpubSection> = Vec::new();
    let mut current_chapter: Option<String> = None;
    let mut current_section: Option<String> = None;
    let mut body: Vec<String> = Vec::new();
    let mut in_heading = false;
    let mut heading_buf = String::new();
    let mut pending_level: Option<HeadingLevel> = None;

    let parser = Parser::new(content);

    for event in parser {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                // Flush whatever body accumulated before this heading.
                flush_section(&mut sections, &current_chapter, &current_section, &mut body);
                in_heading = true;
                heading_buf.clear();
                pending_level = Some(level);
            }
            Event::End(TagEnd::Heading(_)) => {
                in_heading = false;
                let h = heading_buf.trim().to_string();
                match pending_level {
                    Some(HeadingLevel::H1) => {
                        current_chapter = Some(h);
                        current_section = None;
                    }
                    Some(HeadingLevel::H2) => {
                        current_section = Some(h);
                    }
                    _ => {
                        // H3+ folded into body.
                        body.push(h);
                    }
                }
                pending_level = None;
            }
            Event::Text(t) | Event::Code(t) => {
                if in_heading {
                    heading_buf.push_str(&t);
                } else {
                    body.push(t.into_string());
                }
            }
            Event::SoftBreak | Event::HardBreak if !in_heading => {
                body.push(" ".to_string());
            }
            _ => {}
        }
    }

    // Flush any trailing body.
    flush_section(&mut sections, &current_chapter, &current_section, &mut body);

    sections
}

/// Drain `body`, normalise whitespace, and push a non-empty [`EpubSection`].
fn flush_section(
    sections: &mut Vec<EpubSection>,
    chapter: &Option<String>,
    section: &Option<String>,
    body: &mut Vec<String>,
) {
    let raw: String = body.drain(..).collect();
    let text = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if !text.is_empty() {
        sections.push(EpubSection {
            chapter: chapter.clone(),
            section: section.clone(),
            text,
        });
    }
}

/// Local element names whose whole subtree is ignored while walking a `.docx` part.
///
/// `Fallback` drops the legacy copy inside `mc:AlternateContent` (the `mc:Choice`
/// copy is kept), so text-box text is not duplicated. `pPrChange` holds the
/// pre-revision paragraph properties of a tracked change and must not override
/// the current paragraph style. `moveFrom` is the source side of a tracked move;
/// the `moveTo` destination is kept, so moved text appears once.
const DOCX_SKIPPED: [&str; 3] = ["Fallback", "pPrChange", "moveFrom"];

/// Maximum uncompressed size of a single `.docx` part (zip-bomb guard): 64 MiB.
const MAX_DOCX_PART_BYTES: u64 = 64 * 1024 * 1024;

/// Extract a Word `.docx` file into heading-scoped [`EpubSection`]s.
///
/// The title is the file stem (same as Markdown; `docProps/core.xml` is ignored).
/// Heading levels come from `word/styles.xml` (optional) via [`parse_docx_styles`]
/// and from per-paragraph outline levels: level 1 sets the chapter, level 2 the
/// section, deeper levels are folded into the body text.
///
/// # Errors
/// Returns [`IngestError::IoFailed`] when the file cannot be read, and
/// [`IngestError::ParseFailed`] when it is not a ZIP archive, lacks
/// `word/document.xml`, has a part larger than 64 MiB, or contains no text.
pub async fn extract_docx(path: &Path) -> Result<(String, Vec<EpubSection>), IngestError> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|e| IngestError::IoFailed(e.to_string()))?;

    let title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();

    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(|e| docx_error(&e))?;
    let Some(document_xml) = read_zip_part(&mut archive, "word/document.xml")? else {
        return Err(docx_error(&"missing word/document.xml"));
    };
    let styles_xml = read_zip_part(&mut archive, "word/styles.xml")?.unwrap_or_default();

    let heading_levels = parse_docx_styles(&styles_xml);
    let sections = parse_docx_sections(&document_xml, &heading_levels);

    if sections.is_empty() {
        return Err(IngestError::ParseFailed("empty document".to_string()));
    }

    Ok((title, sections))
}

/// Build the `ParseFailed` error used for any `.docx` container problem.
fn docx_error(err: &dyn std::fmt::Display) -> IngestError {
    IngestError::ParseFailed(format!("failed to open docx: {}", err))
}

/// Read the archive member `name` as UTF-8 (capped at [`MAX_DOCX_PART_BYTES`]),
/// returning `Ok(None)` when it is absent.
fn read_zip_part(
    archive: &mut ZipArchive<Cursor<Vec<u8>>>,
    name: &str,
) -> Result<Option<String>, IngestError> {
    read_zip_part_limited(archive, name, MAX_DOCX_PART_BYTES)
}

/// Read the archive member `name` as UTF-8, failing when it exceeds `limit` bytes
/// uncompressed; returns `Ok(None)` when the member is absent.
fn read_zip_part_limited(
    archive: &mut ZipArchive<Cursor<Vec<u8>>>,
    name: &str,
    limit: u64,
) -> Result<Option<String>, IngestError> {
    let mut file = match archive.by_name(name) {
        Ok(file) => file,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(e) => return Err(docx_error(&e)),
    };
    let mut content = String::new();
    file.by_ref()
        .take(limit + 1)
        .read_to_string(&mut content)
        .map_err(|e| docx_error(&e))?;
    if content.len() as u64 > limit {
        return Err(docx_error(&format!(
            "{name} exceeds the {limit}-byte part limit"
        )));
    }
    Ok(Some(content))
}

/// Map each style id in `word/styles.xml` to a heading level (1-9).
///
/// A style's level comes from its `w:outlineLvl` (`0` is level 1, `9` is body
/// text) or, when absent, from a built-in English name `heading N`, which Word
/// keeps even in localized documents (e.g. Dutch style id `Kop1`). Styles that
/// are neither, such as `Title` and `Normal`, are omitted. Parsing stops at the
/// first XML error and returns what was collected so far.
fn parse_docx_styles(styles_xml: &str) -> HashMap<String, u8> {
    let mut levels = HashMap::new();
    let mut style_id: Option<String> = None;
    let mut outline: Option<u8> = None;
    let mut name_level: Option<u8> = None;

    for event in EventReader::new(styles_xml.as_bytes()) {
        match event {
            Ok(XmlEvent::StartElement {
                name, attributes, ..
            }) => match name.local_name.as_str() {
                "style" => {
                    style_id = attr_value(&attributes, "styleId");
                    outline = None;
                    name_level = None;
                }
                "outlineLvl" => {
                    outline = attr_value(&attributes, "val").and_then(|v| v.trim().parse().ok());
                }
                "name" => {
                    name_level = attr_value(&attributes, "val").and_then(|v| heading_number(&v));
                }
                _ => {}
            },
            Ok(XmlEvent::EndElement { name }) if name.local_name == "style" => {
                let level = match outline {
                    Some(raw) => outline_to_level(raw),
                    None => name_level,
                };
                if let (Some(id), Some(level)) = (style_id.take(), level) {
                    levels.insert(id, level);
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }

    levels
}

/// Walk `word/document.xml` and split its text into heading-scoped sections.
///
/// Elements are matched on their local names (namespace-agnostic). Only `w:t`
/// text is collected, so field codes (`w:instrText`) and tracked deletions
/// (`w:delText`) are ignored; `w:tab`, `w:br` and `w:cr` become spaces,
/// `w:noBreakHyphen` becomes `-`, and paragraph and table-cell ends act as
/// separators. Paragraphs nested in text boxes are merged into their parent
/// paragraph and never act as headings. Footnotes, headers and footers live in
/// other parts and are not read. Parsing stops at the first XML error and
/// returns what was collected so far.
fn parse_docx_sections(
    document_xml: &str,
    heading_levels: &HashMap<String, u8>,
) -> Vec<EpubSection> {
    let mut walker = DocxWalker::default();

    for event in EventReader::new(document_xml.as_bytes()) {
        match event {
            Ok(XmlEvent::StartElement {
                name, attributes, ..
            }) => walker.start(&name.local_name, &attributes, heading_levels),
            Ok(XmlEvent::EndElement { name }) => walker.end(&name.local_name),
            Ok(XmlEvent::Characters(text) | XmlEvent::Whitespace(text) | XmlEvent::CData(text)) => {
                walker.characters(&text);
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }

    walker.finish()
}

/// Text and heading properties collected for one open `w:p` paragraph.
#[derive(Default)]
struct DocxParagraph {
    /// Raw `w:outlineLvl` value set directly on the paragraph.
    outline: Option<u8>,
    /// Heading level derived from the paragraph's `w:pStyle`.
    style_level: Option<u8>,
    text: String,
}

/// Streaming state while walking `word/document.xml`.
#[derive(Default)]
struct DocxWalker {
    sections: Vec<EpubSection>,
    chapter: Option<String>,
    section: Option<String>,
    body: Vec<String>,
    /// Open paragraphs; text boxes nest a `w:p` inside another `w:p`.
    paragraphs: Vec<DocxParagraph>,
    skip_depth: usize,
    text_depth: usize,
}

impl DocxWalker {
    /// Handle an opening tag identified by its namespace-agnostic `local` name.
    fn start(
        &mut self,
        local: &str,
        attributes: &[OwnedAttribute],
        heading_levels: &HashMap<String, u8>,
    ) {
        if DOCX_SKIPPED.contains(&local) {
            self.skip_depth += 1;
            return;
        }
        if self.skip_depth > 0 {
            return;
        }
        match local {
            "p" => self.paragraphs.push(DocxParagraph::default()),
            "t" => self.text_depth += 1,
            "tab" | "br" | "cr" => self.push_text(" "),
            "noBreakHyphen" => self.push_text("-"),
            "pStyle" => {
                let level = attr_value(attributes, "val").and_then(|id| {
                    heading_levels
                        .get(&id)
                        .copied()
                        .or_else(|| heading_number(&id))
                });
                if let Some(paragraph) = self.paragraphs.last_mut() {
                    paragraph.style_level = level;
                }
            }
            "outlineLvl" => {
                let raw = attr_value(attributes, "val").and_then(|v| v.trim().parse().ok());
                if let Some(paragraph) = self.paragraphs.last_mut() {
                    paragraph.outline = raw;
                }
            }
            _ => {}
        }
    }

    /// Handle a closing tag identified by its namespace-agnostic `local` name.
    fn end(&mut self, local: &str) {
        if DOCX_SKIPPED.contains(&local) {
            self.skip_depth = self.skip_depth.saturating_sub(1);
            return;
        }
        if self.skip_depth > 0 {
            return;
        }
        match local {
            "t" => self.text_depth = self.text_depth.saturating_sub(1),
            "tc" => self.push_text(" "),
            "p" => self.finish_paragraph(),
            _ => {}
        }
    }

    /// Collect character data, but only inside a `w:t` element.
    fn characters(&mut self, text: &str) {
        if self.skip_depth == 0 && self.text_depth > 0 {
            self.push_text(text);
        }
    }

    /// Append `text` to the innermost open paragraph, or to the body if none is open.
    fn push_text(&mut self, text: &str) {
        match self.paragraphs.last_mut() {
            Some(paragraph) => paragraph.text.push_str(text),
            None => self.body.push(text.to_string()),
        }
    }

    /// Close the innermost paragraph.
    ///
    /// A paragraph nested in another open paragraph (text box) is merged into
    /// its parent as plain text and never acts as a heading. A top-level
    /// paragraph at level 1 sets the chapter, level 2 the section, and anything
    /// else is appended to the body.
    fn finish_paragraph(&mut self) {
        let Some(paragraph) = self.paragraphs.pop() else {
            return;
        };
        let text = paragraph
            .text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            return;
        }
        if let Some(parent) = self.paragraphs.last_mut() {
            parent.text.push(' ');
            parent.text.push_str(&text);
            parent.text.push(' ');
            return;
        }
        let level = match paragraph.outline {
            Some(raw) => outline_to_level(raw),
            None => paragraph.style_level,
        };
        match level {
            Some(1) => {
                flush_section(
                    &mut self.sections,
                    &self.chapter,
                    &self.section,
                    &mut self.body,
                );
                self.chapter = Some(text);
                self.section = None;
            }
            Some(2) => {
                flush_section(
                    &mut self.sections,
                    &self.chapter,
                    &self.section,
                    &mut self.body,
                );
                self.section = Some(text);
            }
            _ => self.body.push(format!("{text} ")),
        }
    }

    /// Flush the trailing body and return all collected sections.
    fn finish(mut self) -> Vec<EpubSection> {
        flush_section(
            &mut self.sections,
            &self.chapter,
            &self.section,
            &mut self.body,
        );
        self.sections
    }
}

/// Return the value of the first attribute whose local name is `local`.
fn attr_value(attributes: &[OwnedAttribute], local: &str) -> Option<String> {
    attributes
        .iter()
        .find(|a| a.name.local_name == local)
        .map(|a| a.value.clone())
}

/// Parse a `heading N` style name or `HeadingN` style id (case-insensitive) into `N` (1-9).
fn heading_number(value: &str) -> Option<u8> {
    let lower = value.to_ascii_lowercase();
    let level: u8 = lower.strip_prefix("heading")?.trim().parse().ok()?;
    (1..=9).contains(&level).then_some(level)
}

/// Convert a raw `w:outlineLvl` value (0-based; `9` means body text) to a heading level.
fn outline_to_level(raw: u8) -> Option<u8> {
    (raw <= 8).then_some(raw + 1)
}

/// Extract the first heading of a given tag type from HTML content
fn extract_heading(html: &str, tag: &str) -> Option<String> {
    let open_tag = format!("<{}>", tag);
    let close_tag = format!("</{}>", tag);

    if let Some(start) = html.find(&open_tag) {
        let start_pos = start + open_tag.len();
        if let Some(end) = html[start_pos..].find(&close_tag) {
            let heading_text = &html[start_pos..start_pos + end];
            return Some(heading_text.trim().to_string());
        }
    }
    None
}

/// Strip all HTML tags from content, leaving only plain text
fn strip_html_tags(html: &str) -> String {
    let mut result = String::new();
    let mut in_tag = false;

    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => result.push(ch),
            _ => {}
        }
    }

    // Clean up whitespace
    result.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_front_matter_no_front_matter() {
        let s = "# Title\n\nSome content.\n";
        assert_eq!(strip_front_matter(s), s);
    }

    #[test]
    fn strip_front_matter_well_formed() {
        let s = "---\ntitle: Foo\n---\n# Title\n\nContent.\n";
        assert_eq!(strip_front_matter(s), "# Title\n\nContent.\n");
    }

    #[test]
    fn strip_front_matter_well_formed_crlf() {
        let s = "---\r\ntitle: Foo\r\n---\r\n# Title\r\n";
        // After the closing ---, the next char is \r\n → consume \n
        let result = strip_front_matter(s);
        assert!(result.starts_with("# Title"));
    }

    #[test]
    fn strip_front_matter_unterminated() {
        let s = "---\ntitle: Foo\n# Title\n";
        // No closing fence → return original unchanged.
        assert_eq!(strip_front_matter(s), s);
    }

    #[test]
    fn parse_markdown_h1_sets_chapter() {
        let sections = parse_markdown_sections("# Chapter One\n\nSome prose here.\n");
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].chapter.as_deref(), Some("Chapter One"));
        assert_eq!(sections[0].section, None);
        assert!(sections[0].text.contains("Some prose here"));
    }

    #[test]
    fn parse_markdown_h2_sets_section() {
        let md = "# Chapter One\n\n## Section A\n\nProse under section.\n";
        let sections = parse_markdown_sections(md);
        // Expect one section under H2 (the H1-only body is empty, flushed as nothing).
        let sec = sections.iter().find(|s| s.section.is_some()).unwrap();
        assert_eq!(sec.chapter.as_deref(), Some("Chapter One"));
        assert_eq!(sec.section.as_deref(), Some("Section A"));
        assert!(sec.text.contains("Prose under section"));
    }

    #[test]
    fn parse_markdown_second_h1_resets_section() {
        let md = "# Chapter One\n\n## Section A\n\nProse.\n\n# Chapter Two\n\nNew chapter.\n";
        let sections = parse_markdown_sections(md);
        // Last section should belong to Chapter Two with no section.
        let last = sections.last().unwrap();
        assert_eq!(last.chapter.as_deref(), Some("Chapter Two"));
        assert_eq!(last.section, None);
    }

    #[test]
    fn parse_markdown_prose_before_any_heading() {
        let md = "No heading here.\n\nJust some text.\n";
        let sections = parse_markdown_sections(md);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].chapter, None);
        assert_eq!(sections[0].section, None);
        assert!(sections[0].text.contains("No heading here"));
    }

    #[test]
    fn parse_markdown_h3_text_folded_into_body() {
        let md = "# Chapter\n\n### Sub note\n\nBody text.\n";
        let sections = parse_markdown_sections(md);
        assert_eq!(sections.len(), 1);
        let text = &sections[0].text;
        assert!(
            text.contains("Sub note"),
            "H3 heading should appear in body"
        );
        assert!(text.contains("Body text"));
    }

    #[test]
    fn parse_markdown_inline_emphasis_yields_plain_text() {
        let md = "# Title\n\n**bold** and *italic* and `code`.\n";
        let sections = parse_markdown_sections(md);
        assert_eq!(sections.len(), 1);
        let text = &sections[0].text;
        assert!(text.contains("bold"));
        assert!(text.contains("italic"));
        assert!(text.contains("code"));
        // No asterisks or backticks should remain.
        assert!(!text.contains('*'));
        assert!(!text.contains('`'));
    }

    #[test]
    fn parse_markdown_empty_content_returns_no_sections() {
        let sections = parse_markdown_sections("");
        assert!(sections.is_empty());
    }

    #[test]
    fn parse_markdown_multiline_paragraph_joins_with_spaces() {
        // A soft break (single newline within a paragraph, no heading context)
        // should be normalised to a single space.
        let md = "# Title\n\nLine one\nLine two\n";
        let sections = parse_markdown_sections(md);
        assert_eq!(sections.len(), 1);
        assert!(sections[0].text.contains("Line one Line two"));
    }

    #[tokio::test]
    async fn extract_md_reads_and_parses_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.md");
        std::fs::write(
            &path,
            "---\ntitle: Ignored\n---\n# Chapter One\n\nSome prose.\n\n## Section A\n\nMore prose.\n",
        )
        .unwrap();

        let (title, sections) = extract_md(&path).await.expect("extract_md should succeed");
        assert_eq!(title, "sample");
        assert!(sections
            .iter()
            .any(|s| s.chapter.as_deref() == Some("Chapter One")));
        assert!(sections
            .iter()
            .any(|s| s.section.as_deref() == Some("Section A")));
    }

    #[tokio::test]
    async fn extract_md_nonexistent_file_errors() {
        let dir = tempfile::tempdir().unwrap();
        let result = extract_md(&dir.path().join("nonexistent.md")).await;
        assert!(matches!(result, Err(IngestError::IoFailed(_))));
    }

    #[tokio::test]
    async fn extract_md_empty_document_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.md");
        std::fs::write(&path, "").unwrap();

        let result = extract_md(&path).await;
        assert!(matches!(result, Err(IngestError::ParseFailed(_))));
    }

    #[test]
    fn extract_heading_returns_none_for_no_match() {
        let html = "<p>no headings here</p>";
        assert!(extract_heading(html, "h1").is_none());
        assert!(extract_heading(html, "h2").is_none());
    }

    #[test]
    fn extract_heading_finds_h1() {
        let html = "<h1>Chapter One</h1><p>content</p>";
        assert_eq!(extract_heading(html, "h1").unwrap(), "Chapter One");
    }

    #[test]
    fn extract_heading_finds_h2() {
        let html = "<h2>Section A</h2><p>content</p>";
        assert_eq!(extract_heading(html, "h2").unwrap(), "Section A");
    }

    #[test]
    fn strip_html_tags_removes_all_tags() {
        let html = "<p>Hello <b>world</b>!</p>";
        assert_eq!(strip_html_tags(html), "Hello world!");
    }

    #[test]
    fn strip_html_tags_handles_empty() {
        assert_eq!(strip_html_tags(""), "");
    }

    #[test]
    fn strip_html_tags_handles_no_tags() {
        assert_eq!(strip_html_tags("plain text"), "plain text");
    }

    #[test]
    fn strip_html_tags_normalizes_whitespace() {
        let html = "<div>  lots   of   spaces  </div>";
        assert_eq!(strip_html_tags(html), "lots of spaces");
    }

    /// Namespace declarations shared by the synthetic `.docx` XML parts.
    const DOCX_NAMESPACES: &str = concat!(
        r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" "#,
        r#"xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006""#
    );

    /// Wrap `body` in a minimal `word/document.xml`.
    fn docx_document(body: &str) -> String {
        format!("<w:document {DOCX_NAMESPACES}><w:body>{body}</w:body></w:document>")
    }

    /// Wrap `styles` in a minimal `word/styles.xml`.
    fn docx_styles(styles: &str) -> String {
        format!("<w:styles {DOCX_NAMESPACES}>{styles}</w:styles>")
    }

    /// Build a `w:p` paragraph, optionally tagged with a `w:pStyle` id.
    fn docx_para(style: Option<&str>, text: &str) -> String {
        let props = style
            .map(|id| format!(r#"<w:pPr><w:pStyle w:val="{id}"/></w:pPr>"#))
            .unwrap_or_default();
        format!("<w:p>{props}<w:r><w:t>{text}</w:t></w:r></w:p>")
    }

    /// Write a `.docx` archive named `file_name` in `dir` from `(part, xml)` pairs.
    fn write_docx(dir: &Path, file_name: &str, parts: &[(&str, &str)]) -> std::path::PathBuf {
        let path = dir.join(file_name);
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        for (name, contents) in parts {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut writer, contents.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
        path
    }

    #[test]
    fn parse_docx_styles_maps_outline_and_builtin_names() {
        let styles = docx_styles(concat!(
            r#"<w:style w:type="paragraph" w:styleId="Kop1"><w:name w:val="heading 1"/></w:style>"#,
            r#"<w:style w:type="paragraph" w:styleId="PartTitle"><w:name w:val="Part Title"/>"#,
            r#"<w:pPr><w:outlineLvl w:val="1"/></w:pPr></w:style>"#,
            r#"<w:style w:type="paragraph" w:styleId="Title"><w:name w:val="Title"/></w:style>"#,
            r#"<w:style w:type="paragraph" w:styleId="Normal"><w:name w:val="Normal"/></w:style>"#,
        ));
        let levels = parse_docx_styles(&styles);
        assert_eq!(levels.get("Kop1"), Some(&1));
        assert_eq!(levels.get("PartTitle"), Some(&2));
        assert!(!levels.contains_key("Title"));
        assert!(!levels.contains_key("Normal"));
    }

    #[test]
    fn parse_docx_styles_malformed_xml_yields_empty_map() {
        assert!(parse_docx_styles("<w:styles><unclosed").is_empty());
    }

    #[test]
    fn parse_docx_sections_uses_localized_style_map() {
        let levels = HashMap::from([("Kop1".to_string(), 1), ("Kop2".to_string(), 2)]);
        let body = [
            docx_para(Some("Kop1"), "Hoofdstuk Een"),
            docx_para(None, "Inleidende tekst."),
            docx_para(Some("Kop2"), "Paragraaf A"),
            docx_para(None, "Tekst onder paragraaf."),
        ]
        .concat();
        let sections = parse_docx_sections(&docx_document(&body), &levels);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].chapter.as_deref(), Some("Hoofdstuk Een"));
        assert_eq!(sections[0].section, None);
        assert_eq!(sections[0].text, "Inleidende tekst.");
        assert_eq!(sections[1].chapter.as_deref(), Some("Hoofdstuk Een"));
        assert_eq!(sections[1].section.as_deref(), Some("Paragraaf A"));
        assert_eq!(sections[1].text, "Tekst onder paragraaf.");
    }

    #[test]
    fn parse_docx_sections_paragraph_outline_level_overrides_style() {
        let body = concat!(
            r#"<w:p><w:pPr><w:pStyle w:val="Normal"/><w:outlineLvl w:val="0"/></w:pPr>"#,
            r#"<w:r><w:t>Outlined Chapter</w:t></w:r></w:p>"#,
            r#"<w:p><w:r><w:t>Body.</w:t></w:r></w:p>"#,
        );
        let sections = parse_docx_sections(&docx_document(body), &HashMap::new());
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].chapter.as_deref(), Some("Outlined Chapter"));
        assert_eq!(sections[0].text, "Body.");
    }

    #[test]
    fn parse_docx_sections_falls_back_to_heading_style_ids() {
        let body = [
            docx_para(Some("Heading1"), "Chapter One"),
            docx_para(Some("heading2"), "Section A"),
            docx_para(Some("Heading3"), "Sub note"),
            docx_para(None, "Body text."),
            docx_para(Some("Heading1"), "Chapter Two"),
            docx_para(None, "New chapter."),
        ]
        .concat();
        let sections = parse_docx_sections(&docx_document(&body), &HashMap::new());
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].chapter.as_deref(), Some("Chapter One"));
        assert_eq!(sections[0].section.as_deref(), Some("Section A"));
        assert_eq!(sections[0].text, "Sub note Body text.");
        assert_eq!(sections[1].chapter.as_deref(), Some("Chapter Two"));
        assert_eq!(sections[1].section, None);
        assert_eq!(sections[1].text, "New chapter.");
    }

    #[test]
    fn parse_docx_sections_title_style_is_body_text() {
        let levels = parse_docx_styles(&docx_styles(
            r#"<w:style w:type="paragraph" w:styleId="Title"><w:name w:val="Title"/></w:style>"#,
        ));
        let body = [
            docx_para(Some("Title"), "Annual Report"),
            docx_para(None, "Intro."),
        ]
        .concat();
        let sections = parse_docx_sections(&docx_document(&body), &levels);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].chapter, None);
        assert_eq!(sections[0].section, None);
        assert_eq!(sections[0].text, "Annual Report Intro.");
    }

    #[test]
    fn parse_docx_sections_separates_runs_tabs_and_table_cells() {
        let body = concat!(
            r#"<w:p><w:r><w:t>Hel</w:t></w:r><w:r><w:t>lo</w:t><w:tab/><w:t>world</w:t>"#,
            r#"<w:noBreakHyphen/><w:t>wide</w:t></w:r></w:p>"#,
            "<w:tbl><w:tr>",
            r#"<w:tc><w:p><w:r><w:t>Alpha</w:t></w:r></w:p></w:tc>"#,
            r#"<w:tc><w:p><w:r><w:t>Beta</w:t></w:r></w:p></w:tc>"#,
            "</w:tr></w:tbl>",
        );
        let sections = parse_docx_sections(&docx_document(body), &HashMap::new());
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].text, "Hello world-wide Alpha Beta");
    }

    #[test]
    fn parse_docx_sections_ignores_field_codes_deletions_and_fallback() {
        let body = concat!(
            r#"<w:p><w:r><w:instrText>PAGEREF _Toc1</w:instrText></w:r>"#,
            r#"<w:del><w:r><w:delText>Removed</w:delText></w:r></w:del>"#,
            r#"<w:r><w:t>Kept</w:t></w:r></w:p>"#,
            r#"<w:p><w:r><mc:AlternateContent><mc:Choice Requires="wps">"#,
            r#"<w:t>Boxed</w:t></mc:Choice><mc:Fallback><w:t>Boxed</w:t></mc:Fallback>"#,
            r#"</mc:AlternateContent></w:r></w:p>"#,
            r#"<w:p><w:moveFrom><w:r><w:t>Moved</w:t></w:r></w:moveFrom></w:p>"#,
            r#"<w:p><w:moveTo><w:r><w:t>Moved</w:t></w:r></w:moveTo></w:p>"#,
        );
        let sections = parse_docx_sections(&docx_document(body), &HashMap::new());
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].text, "Kept Boxed Moved");
    }

    #[test]
    fn parse_docx_sections_nested_text_box_heading_is_merged_into_parent() {
        let body = concat!(
            r#"<w:p><w:r><w:t>Before</w:t></w:r>"#,
            r#"<w:r><mc:AlternateContent><mc:Choice Requires="wps"><w:txbxContent>"#,
            r#"<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Boxed</w:t></w:r></w:p>"#,
            r#"</w:txbxContent></mc:Choice></mc:AlternateContent></w:r>"#,
            r#"<w:r><w:t>After</w:t></w:r></w:p>"#,
        );
        let sections = parse_docx_sections(&docx_document(body), &HashMap::new());
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].chapter, None);
        assert_eq!(sections[0].section, None);
        assert_eq!(sections[0].text, "Before Boxed After");
    }

    #[test]
    fn parse_docx_sections_malformed_xml_keeps_text_before_error() {
        let xml = format!(
            "<w:document {DOCX_NAMESPACES}><w:body>{}<w:p><unclosed",
            docx_para(None, "Partial text.")
        );
        let sections = parse_docx_sections(&xml, &HashMap::new());
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].text, "Partial text.");
    }

    #[test]
    fn parse_docx_sections_empty_body_returns_no_sections() {
        let sections = parse_docx_sections(&docx_document(""), &HashMap::new());
        assert!(sections.is_empty());
    }

    #[test]
    fn read_zip_part_limited_enforces_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let document = docx_document(&docx_para(None, "Some body text."));
        let path = write_docx(
            dir.path(),
            "capped.docx",
            &[("word/document.xml", document.as_str())],
        );
        let mut archive = ZipArchive::new(Cursor::new(std::fs::read(&path).unwrap())).unwrap();

        let too_big = read_zip_part_limited(&mut archive, "word/document.xml", 8);
        assert!(matches!(
            too_big,
            Err(IngestError::ParseFailed(ref msg)) if msg.contains("part limit")
        ));

        let within = read_zip_part_limited(&mut archive, "word/document.xml", 1_000_000).unwrap();
        assert_eq!(within.as_deref(), Some(document.as_str()));

        let absent = read_zip_part_limited(&mut archive, "word/styles.xml", 8).unwrap();
        assert!(absent.is_none());
    }

    #[tokio::test]
    async fn extract_docx_reads_styles_and_document() {
        let dir = tempfile::tempdir().unwrap();
        let styles = docx_styles(
            r#"<w:style w:type="paragraph" w:styleId="Kop1"><w:name w:val="heading 1"/></w:style>"#,
        );
        let body = [
            docx_para(Some("Kop1"), "Calibration"),
            docx_para(None, "Procedures."),
        ]
        .concat();
        let document = docx_document(&body);
        let path = write_docx(
            dir.path(),
            "manual.docx",
            &[
                ("word/styles.xml", styles.as_str()),
                ("word/document.xml", document.as_str()),
            ],
        );

        let (title, sections) = extract_docx(&path)
            .await
            .expect("extract_docx should succeed");
        assert_eq!(title, "manual");
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].chapter.as_deref(), Some("Calibration"));
        assert_eq!(sections[0].text, "Procedures.");
    }

    #[tokio::test]
    async fn extract_docx_without_text_errors() {
        let dir = tempfile::tempdir().unwrap();
        let document = docx_document("");
        let path = write_docx(
            dir.path(),
            "empty.docx",
            &[("word/document.xml", document.as_str())],
        );
        let result = extract_docx(&path).await;
        assert!(matches!(result, Err(IngestError::ParseFailed(_))));
    }

    #[tokio::test]
    async fn extract_docx_missing_document_part_errors() {
        let dir = tempfile::tempdir().unwrap();
        let styles = docx_styles("");
        let path = write_docx(
            dir.path(),
            "partless.docx",
            &[("word/styles.xml", styles.as_str())],
        );
        let result = extract_docx(&path).await;
        assert!(matches!(
            result,
            Err(IngestError::ParseFailed(ref msg)) if msg.contains("word/document.xml")
        ));
    }

    #[tokio::test]
    async fn extract_docx_non_zip_file_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fake.docx");
        std::fs::write(&path, "this is not a zip archive").unwrap();
        let result = extract_docx(&path).await;
        assert!(matches!(result, Err(IngestError::ParseFailed(_))));
    }

    #[tokio::test]
    async fn extract_docx_nonexistent_file_errors() {
        let dir = tempfile::tempdir().unwrap();
        let result = extract_docx(&dir.path().join("missing.docx")).await;
        assert!(matches!(result, Err(IngestError::IoFailed(_))));
    }
}
