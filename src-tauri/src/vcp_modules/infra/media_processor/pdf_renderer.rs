use super::native_media::{
    check_cancelled, read_cache, read_cache_blocking, read_output_file, write_cache,
    write_cache_blocking,
};
use crate::vcp_modules::infra::file_extractor::pdf::{
    analyze_pdf, PdfDocumentAnalysis, PDF_EXTRACTOR_VERSION,
};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Runtime};
use tokio_util::sync::CancellationToken;

const PDF_CACHE_KIND: &str = "pdf-v2";
const PDF_PAGE_MAX_DIMENSION: u32 = 1280;
const PDF_PAGE_MAX_BYTES: u64 = 1024 * 1024;
const PDF_PAGE_QUALITY: f64 = 0.80;
const PDF_CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const JPEG_DATA_URL_PREFIX: &str = "data:image/jpeg;base64,";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfRenderSelection {
    TextOnly,
    Smart,
    AllPages,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PdfRenderProfile {
    pub extractor_version: i32,
    pub max_dimension: u32,
    pub max_bytes_per_page: u64,
    pub quality_pct: u32,
}

fn current_render_profile() -> PdfRenderProfile {
    PdfRenderProfile {
        extractor_version: PDF_EXTRACTOR_VERSION,
        max_dimension: PDF_PAGE_MAX_DIMENSION,
        max_bytes_per_page: PDF_PAGE_MAX_BYTES,
        quality_pct: (PDF_PAGE_QUALITY * 100.0).round() as u32,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedPdfArtifact {
    pub render_profile: PdfRenderProfile,
    pub analysis: PdfDocumentAnalysis,
    /// Map of 0-based `page_index` -> `data:image/jpeg;base64,...`
    #[serde(default)]
    pub rendered_pages: BTreeMap<usize, String>,
}

#[derive(Debug, Clone)]
pub struct PreparedPdfDocument {
    pub analysis: PdfDocumentAnalysis,
    /// Map of 0-based `page_index` -> `data:image/jpeg;base64,...` for requested pages that rendered.
    pub rendered_pages: BTreeMap<usize, String>,
    pub render_warning: Option<String>,
}

fn cache_matches(cached: &CachedPdfArtifact) -> bool {
    cached.render_profile == current_render_profile()
        && cached.analysis.extractor_version == PDF_EXTRACTOR_VERSION
}

fn is_valid_page_data_url(url: &str) -> bool {
    url.starts_with(JPEG_DATA_URL_PREFIX) && url.len() > JPEG_DATA_URL_PREFIX.len()
}

/// Saves fresh PDF analysis into `multimodal_cache/<hash>.json` while preserving valid rendered pages.
pub(crate) fn save_pdf_analysis_cache<R: Runtime>(
    app: &AppHandle<R>,
    source_path: &Path,
    analysis: PdfDocumentAnalysis,
) {
    let existing = read_cache_blocking::<R, CachedPdfArtifact>(
        app,
        source_path,
        PDF_CACHE_KIND,
        PDF_CACHE_MAX_BYTES,
    )
    .filter(cache_matches);

    let rendered_pages = existing
        .map(|item| {
            item.rendered_pages
                .into_iter()
                .filter(|(idx, url)| *idx < analysis.page_count && is_valid_page_data_url(url))
                .collect()
        })
        .unwrap_or_default();

    let artifact = CachedPdfArtifact {
        render_profile: current_render_profile(),
        analysis,
        rendered_pages,
    };
    let _ = write_cache_blocking(app, source_path, PDF_CACHE_KIND, artifact);
}

pub async fn load_or_analyze_pdf<R: Runtime>(
    app: &AppHandle<R>,
    source_path: &Path,
) -> Result<CachedPdfArtifact, String> {
    if let Some(cached) =
        read_cache::<R, CachedPdfArtifact>(app, source_path, PDF_CACHE_KIND, PDF_CACHE_MAX_BYTES)
            .await
            .filter(cache_matches)
    {
        return Ok(cached);
    }

    let path = source_path.to_path_buf();
    let analysis = tokio::task::spawn_blocking(move || analyze_pdf(&path))
        .await
        .map_err(|error| format!("PDF 解析任务失败: {error}"))??;

    let artifact = CachedPdfArtifact {
        render_profile: current_render_profile(),
        analysis,
        rendered_pages: BTreeMap::new(),
    };
    write_cache(app, source_path, PDF_CACHE_KIND, artifact).await
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub async fn prepare_pdf_for_multimodal<R: Runtime>(
    app: &AppHandle<R>,
    source_path: &Path,
    mode: PdfRenderSelection,
    cancellation: &CancellationToken,
) -> Result<PreparedPdfDocument, String> {
    check_cancelled(cancellation)?;
    let mut artifact = load_or_analyze_pdf(app, source_path).await?;
    check_cancelled(cancellation)?;

    if artifact.analysis.is_encrypted && !artifact.analysis.is_authenticated {
        return Ok(PreparedPdfDocument {
            analysis: artifact.analysis,
            rendered_pages: BTreeMap::new(),
            render_warning: Some("PDF 受密码保护或禁止访问内容".into()),
        });
    }

    let target_pages: Vec<usize> = match mode {
        PdfRenderSelection::TextOnly => Vec::new(),
        PdfRenderSelection::Smart => artifact.analysis.visual_page_indices(),
        PdfRenderSelection::AllPages => artifact.analysis.non_empty_page_indices(),
    };

    let missing_pages: Vec<usize> = target_pages
        .iter()
        .copied()
        .filter(|idx| {
            !artifact
                .rendered_pages
                .get(idx)
                .is_some_and(|url| is_valid_page_data_url(url))
        })
        .collect();

    let mut render_warning = None;
    if !missing_pages.is_empty() {
        let work_dir = crate::vcp_modules::infra::file_manager::get_cache_root_dir(app)?
            .join("pdf-work")
            .join(uuid::Uuid::new_v4().to_string());
        let app_c = app.clone();
        let source_str = source_path.to_string_lossy().into_owned();
        let cancel_c = cancellation.clone();

        let rendered_map = tokio::task::spawn_blocking(move || -> Result<BTreeMap<usize, String>, String> {
            check_cancelled(&cancel_c)?;
            std::fs::create_dir_all(&work_dir)
                .map_err(|error| format!("无法创建 PDF 渲染临时目录: {error}"))?;
            let _cleanup = TempDirGuard(work_dir.clone());
            let work_dir_str = work_dir.to_string_lossy().into_owned();
            let rendered = tauri_plugin_vcp_mobile::system::render_pdf_pages(
                &app_c,
                &source_str,
                &work_dir_str,
                &missing_pages,
                PDF_PAGE_MAX_DIMENSION,
                PDF_PAGE_MAX_BYTES,
                PDF_PAGE_QUALITY,
            )?;

            let mut encoded_pages = BTreeMap::new();
            for page in rendered.pages {
                check_cancelled(&cancel_c)?;
                let bytes = read_output_file(&work_dir, Path::new(&page.path), PDF_PAGE_MAX_BYTES)?;
                if infer::get(&bytes).is_none_or(|kind| kind.mime_type() != "image/jpeg") {
                    continue;
                }
                let mut data_url =
                    String::with_capacity(JPEG_DATA_URL_PREFIX.len() + bytes.len().div_ceil(3) * 4);
                data_url.push_str(JPEG_DATA_URL_PREFIX);
                base64::engine::general_purpose::STANDARD.encode_string(&bytes, &mut data_url);
                encoded_pages.insert(page.page_index, data_url);
            }
            Ok(encoded_pages)
        })
        .await
        .map_err(|error| format!("PDF 页面渲染任务失败: {error}"))?;

        check_cancelled(cancellation)?;
        match rendered_map {
            Ok(new_pages) if !new_pages.is_empty() => {
                artifact.rendered_pages.extend(new_pages);
                artifact = write_cache(app, source_path, PDF_CACHE_KIND, artifact).await?;
            }
            Ok(_) => {
                render_warning = Some("原生 PDF 渲染器未生成可用页面图像".into());
            }
            Err(error) => {
                log::warn!("[PdfRenderer] render_pdf_pages unavailable or failed: {error}");
                render_warning = Some(error);
            }
        }
    }

    let selected_pages = target_pages
        .into_iter()
        .filter_map(|idx| {
            artifact
                .rendered_pages
                .get(&idx)
                .filter(|url| is_valid_page_data_url(url))
                .map(|url| (idx, url.clone()))
        })
        .collect();

    Ok(PreparedPdfDocument {
        analysis: artifact.analysis,
        rendered_pages: selected_pages,
        render_warning,
    })
}
