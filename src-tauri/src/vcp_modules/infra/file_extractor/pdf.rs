#[path = "pdf/classifier.rs"]
pub mod classifier;
#[path = "pdf/postprocess.rs"]
pub mod postprocess;

use classifier::{page_kind_name, route_page, PdfPageRoute};
use pdf_oxide::converters::{ConversionOptions, ReadingOrderMode};
use pdf_oxide::PdfDocument;
use postprocess::clean_page_markdown;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

/// Version recorded in SQLite `attachments.extraction_version` and `multimodal_cache`.
pub const PDF_EXTRACTOR_VERSION: i32 = 2;

/// Align PDF extracted-text budget with Office extraction (`MAX_TEXT_CHARS`).
pub const PDF_EXTRACTION_MAX_CHARS: usize = 10_000_000;

/// Guard against OOM when parsing oversized PDF documents on mobile devices.
pub const PDF_MAX_FILE_SIZE_BYTES: u64 = 50 * 1024 * 1024;

/// Serializes heavy PDF parsing so large documents do not spike mobile heap usage concurrently.
static PDF_EXTRACTION_WORKER: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PdfPageAnalysis {
    /// 0-based PDF page index.
    pub page_index: usize,
    /// 1-based page number for prompts and user-facing labels.
    pub page_number: usize,
    pub route: PdfPageRoute,
    pub raw_kind: String,
    pub reason: String,
    pub confidence: f32,
    pub text_glyph_count: usize,
    pub image_area_ratio: f32,
    pub garbled_ratio: f32,
    #[serde(default)]
    pub consecutive_repeat_ratio: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
}

/// Matches `classifier::route_page_input` thresholds for garbled/repeated text layers.
pub fn has_degraded_text_layer(page: &PdfPageAnalysis) -> bool {
    page.garbled_ratio > 0.20 || page.consecutive_repeat_ratio > 0.35
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PdfDocumentAnalysis {
    pub extractor_version: i32,
    pub page_count: usize,
    pub is_encrypted: bool,
    pub is_authenticated: bool,
    pub uses_structure_tree: bool,
    pub pages: Vec<PdfPageAnalysis>,
}

impl PdfDocumentAnalysis {
    pub fn visual_page_indices(&self) -> Vec<usize> {
        self.pages
            .iter()
            .filter(|page| page.route.needs_visual_render())
            .map(|page| page.page_index)
            .collect()
    }

    pub fn non_empty_page_indices(&self) -> Vec<usize> {
        self.pages
            .iter()
            .filter(|page| page.route != PdfPageRoute::Empty)
            .map(|page| page.page_index)
            .collect()
    }
}

pub fn analyze_pdf(path: &Path) -> Result<PdfDocumentAnalysis, String> {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > PDF_MAX_FILE_SIZE_BYTES {
            return Err(format!(
                "PDF 文件过大（{:.2} MB），超过 50 MB 解析上限",
                (meta.len() as f64) / 1024.0 / 1024.0
            ));
        }
    }

    let _worker_guard = PDF_EXTRACTION_WORKER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let doc = PdfDocument::open(path).map_err(|error| format!("打开 PDF 失败: {error}"))?;
    let is_encrypted = doc.is_encrypted();
    let is_authenticated = doc.is_authenticated();
    if is_encrypted && !is_authenticated {
        return Ok(PdfDocumentAnalysis {
            extractor_version: PDF_EXTRACTOR_VERSION,
            page_count: 0,
            is_encrypted: true,
            is_authenticated: false,
            uses_structure_tree: false,
            pages: Vec::new(),
        });
    }

    let page_count = doc
        .page_count()
        .map_err(|error| format!("读取 PDF 页数失败: {error}"))?;
    let uses_structure_tree = doc.prefers_structure_reading_order();
    let reading_order_mode = if uses_structure_tree {
        ReadingOrderMode::StructureTreeFirst {
            mcid_order: Vec::new(),
        }
    } else {
        ReadingOrderMode::ColumnAware
    };

    let options = ConversionOptions {
        detect_headings: uses_structure_tree,
        extract_tables: true,
        include_images: false,
        strip_running_headers_footers: true,
        include_form_fields: true,
        reading_order_mode,
        ..ConversionOptions::default()
    };

    let mut pages = Vec::with_capacity(page_count);
    for page_index in 0..page_count {
        let classification = match doc.classify_page(page_index) {
            Ok(c) => c,
            Err(error) => {
                log::warn!(
                    "[PdfExtractor] classify_page({}) failed for {:?}: {}",
                    page_index,
                    path,
                    error
                );
                pages.push(PdfPageAnalysis {
                    page_index,
                    page_number: page_index + 1,
                    route: PdfPageRoute::VisualOnly,
                    raw_kind: "unknown".to_string(),
                    reason: format!("classify_error:{error}"),
                    confidence: 0.0,
                    text_glyph_count: 0,
                    image_area_ratio: 0.0,
                    garbled_ratio: 0.0,
                    consecutive_repeat_ratio: 0.0,
                    markdown: None,
                });
                continue;
            }
        };

        let route = route_page(&classification);
        let markdown = if route == PdfPageRoute::Empty {
            None
        } else {
            let raw = match doc.to_markdown(page_index, &options) {
                Ok(md) if !md.trim().is_empty() => Some(md),
                Ok(_) => doc
                    .extract_text(page_index)
                    .ok()
                    .filter(|t| !t.trim().is_empty()),
                Err(error) => {
                    log::debug!(
                        "[PdfExtractor] to_markdown({}) fallback to extract_text: {}",
                        page_index,
                        error
                    );
                    doc.extract_text(page_index)
                        .ok()
                        .filter(|t| !t.trim().is_empty())
                }
            };
            raw.map(|text| clean_page_markdown(&text))
                .filter(|cleaned| !cleaned.is_empty())
        };

        pages.push(PdfPageAnalysis {
            page_index,
            page_number: page_index + 1,
            route,
            raw_kind: page_kind_name(classification.kind).to_string(),
            reason: format!("{:?}", classification.reason),
            confidence: classification.confidence,
            text_glyph_count: classification.signals.text_glyph_count,
            image_area_ratio: classification.signals.image_area_ratio,
            garbled_ratio: classification.signals.garbled_ratio,
            consecutive_repeat_ratio: classification.signals.consecutive_repeat_ratio,
            markdown,
        });
    }

    Ok(PdfDocumentAnalysis {
        extractor_version: PDF_EXTRACTOR_VERSION,
        page_count,
        is_encrypted,
        is_authenticated,
        uses_structure_tree,
        pages,
    })
}

/// Formats structured page Markdown for SQLite `extracted_text` persistence and preview.
pub fn format_extracted_text(analysis: &PdfDocumentAnalysis) -> String {
    if analysis.is_encrypted && !analysis.is_authenticated {
        return "[PDF 受密码保护或禁止提取文本，请先解除加密保护]".to_string();
    }
    if analysis.page_count == 0 {
        return "[PDF 无有效页面内容]".to_string();
    }

    let mut out = String::new();
    for page in &analysis.pages {
        if page.route == PdfPageRoute::Empty {
            continue;
        }
        let header = match page.route {
            PdfPageRoute::Empty => continue,
            PdfPageRoute::TextOnly => {
                format!(
                    "--- [第 {}/{} 页] ---\n",
                    page.page_number, analysis.page_count
                )
            }
            PdfPageRoute::Hybrid => format!(
                "--- [第 {}/{} 页 · {}] ---\n",
                page.page_number,
                analysis.page_count,
                page.route.label_zh()
            ),
            PdfPageRoute::VisualOnly => format!(
                "--- [第 {}/{} 页 · {}] ---\n",
                page.page_number,
                analysis.page_count,
                page.route.label_zh()
            ),
        };
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&header);
        if let Some(md) = &page.markdown {
            if page.route == PdfPageRoute::VisualOnly && has_degraded_text_layer(page) {
                out.push_str("[该页文本层疑似乱码/扫描件，建议结合页面图像阅读]");
            } else {
                out.push_str(md);
            }
        } else {
            out.push_str("[该页未检测到可用原生文本层，需结合页面图像查看]");
        }
    }

    if out.is_empty() {
        return format!(
            "[PDF 共 {} 页，未检测到可提取文本或有效页面内容]",
            analysis.page_count
        );
    }

    truncate_at_char_boundary(out, PDF_EXTRACTION_MAX_CHARS)
}

pub fn extract(path: &Path) -> Option<String> {
    match analyze_pdf(path) {
        Ok(analysis) => Some(format_extracted_text(&analysis)),
        Err(error) => {
            log::warn!(
                "[FileExtractor] PDF v2 extraction failed for {:?}: {}",
                path,
                error
            );
            None
        }
    }
}

fn truncate_at_char_boundary(mut text: String, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text;
    }
    let byte_idx = text
        .char_indices()
        .nth(max_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    text.truncate(byte_idx);
    text.push_str("\n\n...[PDF 内容过长，已按字符上限截断]...");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_encrypted_and_mixed_analyses() {
        let encrypted = PdfDocumentAnalysis {
            extractor_version: PDF_EXTRACTOR_VERSION,
            page_count: 3,
            is_encrypted: true,
            is_authenticated: false,
            uses_structure_tree: false,
            pages: vec![],
        };
        assert!(format_extracted_text(&encrypted).contains("受密码保护"));

        let mixed = PdfDocumentAnalysis {
            extractor_version: PDF_EXTRACTOR_VERSION,
            page_count: 3,
            is_encrypted: false,
            is_authenticated: true,
            uses_structure_tree: true,
            pages: vec![
                PdfPageAnalysis {
                    page_index: 0,
                    page_number: 1,
                    route: PdfPageRoute::TextOnly,
                    raw_kind: "text_layer".into(),
                    reason: "Ok".into(),
                    confidence: 0.99,
                    text_glyph_count: 500,
                    image_area_ratio: 0.0,
                    garbled_ratio: 0.0,
                    consecutive_repeat_ratio: 0.0,
                    markdown: Some("# 摘要\n这是正文。".into()),
                },
                PdfPageAnalysis {
                    page_index: 1,
                    page_number: 2,
                    route: PdfPageRoute::Empty,
                    raw_kind: "empty".into(),
                    reason: "Ok".into(),
                    confidence: 1.0,
                    text_glyph_count: 0,
                    image_area_ratio: 0.0,
                    garbled_ratio: 0.0,
                    consecutive_repeat_ratio: 0.0,
                    markdown: None,
                },
                PdfPageAnalysis {
                    page_index: 2,
                    page_number: 3,
                    route: PdfPageRoute::VisualOnly,
                    raw_kind: "scanned".into(),
                    reason: "NoTextLayerPresent".into(),
                    confidence: 0.96,
                    text_glyph_count: 0,
                    image_area_ratio: 0.95,
                    garbled_ratio: 0.0,
                    consecutive_repeat_ratio: 0.0,
                    markdown: None,
                },
            ],
        };
        let rendered = format_extracted_text(&mixed);
        assert!(rendered.contains("--- [第 1/3 页] ---\n# 摘要\n这是正文。"));
        assert!(!rendered.contains("第 2/3 页"));
        assert!(rendered.contains("--- [第 3/3 页 · 图像/扫描页] ---"));
    }

    #[test]
    fn suppresses_degraded_garbled_and_repeated_text_layers() {
        let garbled_page = PdfPageAnalysis {
            page_index: 0,
            page_number: 1,
            route: PdfPageRoute::VisualOnly,
            raw_kind: "text_layer".into(),
            reason: "Garbled".into(),
            confidence: 0.8,
            text_glyph_count: 100,
            image_area_ratio: 0.0,
            garbled_ratio: 0.25,
            consecutive_repeat_ratio: 0.0,
            markdown: Some("broken garbled chars".into()),
        };
        let repeated_page = PdfPageAnalysis {
            page_index: 1,
            page_number: 2,
            route: PdfPageRoute::VisualOnly,
            raw_kind: "text_layer".into(),
            reason: "Repeated".into(),
            confidence: 0.8,
            text_glyph_count: 100,
            image_area_ratio: 0.0,
            garbled_ratio: 0.0,
            consecutive_repeat_ratio: 0.40,
            markdown: Some("aaaaaaa".into()),
        };
        assert!(has_degraded_text_layer(&garbled_page));
        assert!(has_degraded_text_layer(&repeated_page));

        let analysis = PdfDocumentAnalysis {
            extractor_version: PDF_EXTRACTOR_VERSION,
            page_count: 2,
            is_encrypted: false,
            is_authenticated: true,
            uses_structure_tree: false,
            pages: vec![garbled_page, repeated_page],
        };
        let rendered = format_extracted_text(&analysis);
        assert!(!rendered.contains("broken garbled chars"));
        assert!(!rendered.contains("aaaaaaa"));
        assert!(rendered.contains("疑似乱码/扫描件"));
    }
}
