use super::native_media::{
    check_cancelled, read_cache, read_cache_blocking, read_output_file, write_cache,
    write_cache_blocking,
};
use crate::vcp_modules::infra::file_extractor::pdf::{
    analyze_pdf, PdfDocumentAnalysis, PDF_EXTRACTOR_VERSION,
};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Runtime};
use tokio_util::sync::CancellationToken;

const PDF_CACHE_KIND: &str = "pdf-v2";
const PDF_PAGE_MAX_DIMENSION: u32 = 1280;
const PDF_PAGE_MAX_BYTES: u64 = 1024 * 1024;
const PDF_PAGE_QUALITY: f64 = 0.80;
const PDF_CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const PDF_CACHE_SAFETY_MARGIN_BYTES: u64 = 1024 * 1024;
const PDF_CACHE_ENTRY_OVERHEAD_BYTES: usize = 24;
const PDF_RENDER_BATCH_SIZE: usize = 4;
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
    /// Per-page native rendering errors (`page_index` -> message), isolated so other pages proceed.
    pub failed_pages: BTreeMap<usize, String>,
    /// Requested pages skipped before native rendering because the request's image budget was full.
    pub budget_skipped_pages: BTreeSet<usize>,
    pub render_warning: Option<String>,
}

fn cache_matches(cached: &CachedPdfArtifact) -> bool {
    cached.render_profile == current_render_profile()
        && cached.analysis.extractor_version == PDF_EXTRACTOR_VERSION
}

fn is_valid_page_data_url(url: &str) -> bool {
    url.starts_with(JPEG_DATA_URL_PREFIX) && url.len() > JPEG_DATA_URL_PREFIX.len()
}

fn cache_soft_limit_bytes() -> u64 {
    PDF_CACHE_MAX_BYTES.saturating_sub(PDF_CACHE_SAFETY_MARGIN_BYTES)
}

fn estimate_rendered_entry_bytes(page_index: usize, data_url: &str) -> u64 {
    (page_index.to_string().len() + data_url.len() + PDF_CACHE_ENTRY_OVERHEAD_BYTES) as u64
}

fn estimate_artifact_json_bytes(artifact: &CachedPdfArtifact) -> u64 {
    let analysis_bytes = serde_json::to_vec(&artifact.analysis)
        .map(|v| v.len() as u64)
        .unwrap_or(0);
    let profile_bytes = serde_json::to_vec(&artifact.render_profile)
        .map(|v| v.len() as u64)
        .unwrap_or(128);
    let pages_bytes: u64 = artifact
        .rendered_pages
        .iter()
        .map(|(idx, url)| estimate_rendered_entry_bytes(*idx, url))
        .sum();
    analysis_bytes + profile_bytes + pages_bytes + 128
}

fn try_insert_rendered_page_within_cache_limit(
    artifact: &mut CachedPdfArtifact,
    estimated_bytes: &mut u64,
    page_index: usize,
    data_url: String,
    cache_limit_bytes: u64,
) -> bool {
    if let Some(existing) = artifact.rendered_pages.get(&page_index) {
        let old_entry = estimate_rendered_entry_bytes(page_index, existing);
        let new_entry = estimate_rendered_entry_bytes(page_index, &data_url);
        let next_total = estimated_bytes
            .saturating_sub(old_entry)
            .saturating_add(new_entry);
        if next_total > cache_limit_bytes {
            return false;
        }
        *estimated_bytes = next_total;
        artifact.rendered_pages.insert(page_index, data_url);
        return true;
    }

    let entry_bytes = estimate_rendered_entry_bytes(page_index, &data_url);
    if estimated_bytes.saturating_add(entry_bytes) > cache_limit_bytes {
        return false;
    }
    *estimated_bytes = estimated_bytes.saturating_add(entry_bytes);
    artifact.rendered_pages.insert(page_index, data_url);
    true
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

    let mut artifact = CachedPdfArtifact {
        render_profile: current_render_profile(),
        analysis,
        rendered_pages: BTreeMap::new(),
    };
    let mut estimated_bytes = estimate_artifact_json_bytes(&artifact);
    let cache_limit = cache_soft_limit_bytes();
    for (idx, url) in existing.map(|item| item.rendered_pages).unwrap_or_default() {
        if idx < artifact.analysis.page_count && is_valid_page_data_url(&url) {
            let _ = try_insert_rendered_page_within_cache_limit(
                &mut artifact,
                &mut estimated_bytes,
                idx,
                url,
                cache_limit,
            );
        }
    }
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
    remaining_image_budget: usize,
    cancellation: &CancellationToken,
) -> Result<PreparedPdfDocument, String> {
    check_cancelled(cancellation)?;
    let mut artifact = load_or_analyze_pdf(app, source_path).await?;
    check_cancelled(cancellation)?;

    if artifact.analysis.is_encrypted && !artifact.analysis.is_authenticated {
        return Ok(PreparedPdfDocument {
            analysis: artifact.analysis,
            rendered_pages: BTreeMap::new(),
            failed_pages: BTreeMap::new(),
            budget_skipped_pages: BTreeSet::new(),
            render_warning: Some("PDF 受密码保护或禁止访问内容".into()),
        });
    }

    let target_pages: Vec<usize> = match mode {
        PdfRenderSelection::TextOnly => Vec::new(),
        PdfRenderSelection::Smart => artifact.analysis.visual_page_indices(),
        PdfRenderSelection::AllPages => artifact.analysis.non_empty_page_indices(),
    };

    let mut accumulated_selected_bytes = 0usize;
    let mut missing_pages = Vec::new();
    for &idx in &target_pages {
        if let Some(url) = artifact
            .rendered_pages
            .get(&idx)
            .filter(|url| is_valid_page_data_url(url))
        {
            accumulated_selected_bytes = accumulated_selected_bytes.saturating_add(url.len());
        } else {
            missing_pages.push(idx);
        }
    }

    let mut failed_pages = BTreeMap::new();
    let mut budget_skipped_pages = BTreeSet::new();
    let mut fresh_rendered_pages = BTreeMap::new();
    let mut render_warning = None;
    let mut cache_dirty = false;

    if !missing_pages.is_empty() {
        let work_dir = crate::vcp_modules::infra::file_manager::get_cache_root_dir(app)?
            .join("pdf-work")
            .join(uuid::Uuid::new_v4().to_string());
        let _cleanup = TempDirGuard(work_dir.clone());
        let cache_limit = cache_soft_limit_bytes();
        let mut estimated_cache_bytes = estimate_artifact_json_bytes(&artifact);

        for chunk_start in (0..missing_pages.len()).step_by(PDF_RENDER_BATCH_SIZE) {
            if let Err(cancel_err) = check_cancelled(cancellation) {
                if cache_dirty {
                    let _ = write_cache(app, source_path, PDF_CACHE_KIND, artifact).await;
                }
                return Err(cancel_err);
            }

            if accumulated_selected_bytes >= remaining_image_budget {
                for &skipped in &missing_pages[chunk_start..] {
                    budget_skipped_pages.insert(skipped);
                }
                break;
            }

            let chunk_end = (chunk_start + PDF_RENDER_BATCH_SIZE).min(missing_pages.len());
            let batch: Vec<usize> = missing_pages[chunk_start..chunk_end].to_vec();
            let app_c = app.clone();
            let source_str = source_path.to_string_lossy().into_owned();
            let work_dir_c = work_dir.clone();
            let cancel_c = cancellation.clone();

            type RenderedPageBatch = (BTreeMap<usize, String>, BTreeMap<usize, String>);
            let batch_result =
                tokio::task::spawn_blocking(move || -> Result<RenderedPageBatch, String> {
                    check_cancelled(&cancel_c)?;
                    std::fs::create_dir_all(&work_dir_c)
                        .map_err(|error| format!("无法创建 PDF 渲染临时目录: {error}"))?;
                    let work_dir_str = work_dir_c.to_string_lossy().into_owned();
                    let rendered = tauri_plugin_vcp_mobile::system::render_pdf_pages(
                        &app_c,
                        &source_str,
                        &work_dir_str,
                        &batch,
                        PDF_PAGE_MAX_DIMENSION,
                        PDF_PAGE_MAX_BYTES,
                        PDF_PAGE_QUALITY,
                    )?;

                    let mut encoded_pages = BTreeMap::new();
                    for page in rendered.pages {
                        check_cancelled(&cancel_c)?;
                        let page_path = PathBuf::from(&page.path);
                        let bytes = read_output_file(&work_dir_c, &page_path, PDF_PAGE_MAX_BYTES)?;
                        let _ = std::fs::remove_file(&page_path);
                        if infer::get(&bytes).is_none_or(|kind| kind.mime_type() != "image/jpeg") {
                            continue;
                        }
                        let mut data_url = String::with_capacity(
                            JPEG_DATA_URL_PREFIX.len() + bytes.len().div_ceil(3) * 4,
                        );
                        data_url.push_str(JPEG_DATA_URL_PREFIX);
                        base64::engine::general_purpose::STANDARD
                            .encode_string(&bytes, &mut data_url);
                        encoded_pages.insert(page.page_index, data_url);
                    }
                    Ok((encoded_pages, rendered.failed_pages))
                })
                .await
                .map_err(|error| format!("PDF 页面渲染任务失败: {error}"))?;

            if let Err(cancel_err) = check_cancelled(cancellation) {
                if cache_dirty {
                    let _ = write_cache(app, source_path, PDF_CACHE_KIND, artifact).await;
                }
                return Err(cancel_err);
            }

            match batch_result {
                Ok((encoded_pages, batch_failures)) => {
                    failed_pages.extend(batch_failures);
                    for (page_index, data_url) in encoded_pages {
                        accumulated_selected_bytes =
                            accumulated_selected_bytes.saturating_add(data_url.len());
                        fresh_rendered_pages.insert(page_index, data_url.clone());
                        if try_insert_rendered_page_within_cache_limit(
                            &mut artifact,
                            &mut estimated_cache_bytes,
                            page_index,
                            data_url,
                            cache_limit,
                        ) {
                            cache_dirty = true;
                        }
                    }
                }
                Err(error) => {
                    log::warn!("[PdfRenderer] render_pdf_pages unavailable or failed: {error}");
                    render_warning = Some(error);
                    break;
                }
            }
        }

        if cache_dirty {
            artifact = write_cache(app, source_path, PDF_CACHE_KIND, artifact).await?;
        }
    }

    let selected_pages = target_pages
        .into_iter()
        .filter_map(|idx| {
            let url = fresh_rendered_pages
                .remove(&idx)
                .or_else(|| artifact.rendered_pages.get(&idx).cloned())
                .filter(|url| is_valid_page_data_url(url))?;
            Some((idx, url))
        })
        .collect();

    Ok(PreparedPdfDocument {
        analysis: artifact.analysis,
        rendered_pages: selected_pages,
        failed_pages,
        budget_skipped_pages,
        render_warning,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_cached_rendered_pages_strictly_below_pdf_cache_max_bytes() {
        let mut artifact = CachedPdfArtifact {
            render_profile: current_render_profile(),
            analysis: PdfDocumentAnalysis {
                extractor_version: PDF_EXTRACTOR_VERSION,
                page_count: 100,
                is_encrypted: false,
                is_authenticated: true,
                uses_structure_tree: false,
                pages: vec![],
            },
            rendered_pages: BTreeMap::new(),
        };
        let mut estimated = estimate_artifact_json_bytes(&artifact);
        let big_url = format!("{JPEG_DATA_URL_PREFIX}{}", "A".repeat(400));
        let single_entry_bytes = estimate_rendered_entry_bytes(0, &big_url);
        let limit = estimated + single_entry_bytes * 2 + 10;

        assert!(try_insert_rendered_page_within_cache_limit(
            &mut artifact,
            &mut estimated,
            0,
            big_url.clone(),
            limit,
        ));
        assert!(try_insert_rendered_page_within_cache_limit(
            &mut artifact,
            &mut estimated,
            1,
            big_url.clone(),
            limit,
        ));
        assert!(!try_insert_rendered_page_within_cache_limit(
            &mut artifact,
            &mut estimated,
            2,
            big_url,
            limit,
        ));
        assert_eq!(artifact.rendered_pages.len(), 2);
        assert!(estimated <= limit);
        assert!(cache_soft_limit_bytes() < PDF_CACHE_MAX_BYTES);
    }
}
