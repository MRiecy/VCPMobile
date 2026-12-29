use pdf_oxide::extractors::auto::{PageClassification, PageKind};
use serde::{Deserialize, Serialize};

/// Four-quadrant page classification used for routing extraction vs. visual page rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PdfPageRoute {
    /// Blank or near-empty page: skip both text injection and image rendering.
    Empty,
    /// Clean born-digital text layer: inject Markdown text only.
    TextOnly,
    /// Native text combined with significant charts, figures, tables, or dense vector paths.
    Hybrid,
    /// Scanned, garbled, or visually-dominated page without usable text: render page image.
    VisualOnly,
}

impl PdfPageRoute {
    pub fn needs_visual_render(self) -> bool {
        matches!(self, Self::Hybrid | Self::VisualOnly)
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Empty => "空白页",
            Self::TextOnly => "纯文本页",
            Self::Hybrid => "图文混排页",
            Self::VisualOnly => "图像/扫描页",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PageRouteInput {
    pub kind: PageKind,
    pub page_is_empty: bool,
    pub text_glyph_count: usize,
    pub image_area_ratio: f32,
    pub vector_path_density: f32,
    pub garbled_ratio: f32,
    pub invisible_text_ratio: f32,
    pub consecutive_repeat_ratio: f32,
}

impl From<&PageClassification> for PageRouteInput {
    fn from(classification: &PageClassification) -> Self {
        let s = &classification.signals;
        Self {
            kind: classification.kind,
            page_is_empty: s.page_is_empty,
            text_glyph_count: s.text_glyph_count,
            image_area_ratio: s.image_area_ratio,
            vector_path_density: s.vector_path_density,
            garbled_ratio: s.garbled_ratio,
            invisible_text_ratio: s.invisible_text_ratio,
            consecutive_repeat_ratio: s.consecutive_repeat_ratio,
        }
    }
}

/// Maps `pdf_oxide`'s per-page signals and gate classification to VCPMobile's four-quadrant route.
///
/// NOTE: Do NOT re-check `fragmented_word_ratio` here — `pdf_oxide::classify_page` already runs its
/// CJK-aware quality gate and overrides broken Latin/CMap pages to `PageKind::Scanned`.
pub(crate) fn route_page_input(input: &PageRouteInput) -> PdfPageRoute {
    if input.kind == PageKind::Empty || input.page_is_empty {
        return PdfPageRoute::Empty;
    }

    if input.kind == PageKind::Scanned {
        return PdfPageRoute::VisualOnly;
    }

    // Script-agnostic degraded native text layer signals.
    if input.garbled_ratio > 0.20 || input.consecutive_repeat_ratio > 0.35 {
        return PdfPageRoute::VisualOnly;
    }

    // OCR sidecar (invisible text layer over scanned raster): keep usable searchable text + visual.
    if input.invisible_text_ratio >= 0.50 {
        return if input.text_glyph_count >= 24 {
            PdfPageRoute::Hybrid
        } else {
            PdfPageRoute::VisualOnly
        };
    }

    let visual_heavy = input.image_area_ratio >= 0.18 || input.vector_path_density >= 0.35;
    if matches!(input.kind, PageKind::ImageText | PageKind::Mixed) || visual_heavy {
        return PdfPageRoute::Hybrid;
    }

    if input.text_glyph_count == 0 && input.image_area_ratio > 0.02 {
        return PdfPageRoute::VisualOnly;
    }

    PdfPageRoute::TextOnly
}

pub fn route_page(classification: &PageClassification) -> PdfPageRoute {
    route_page_input(&PageRouteInput::from(classification))
}

pub fn page_kind_name(kind: PageKind) -> &'static str {
    match kind {
        PageKind::TextLayer => "text_layer",
        PageKind::Scanned => "scanned",
        PageKind::ImageText => "image_text",
        PageKind::Mixed => "mixed",
        PageKind::Empty => "empty",
        _ => "unknown",
    }
}
