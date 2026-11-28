use super::native_media::{
    check_cancelled, read_cache, read_output_file, run_native_media, write_cache, VIDEO_MAX_BYTES,
};
use base64::Engine as _;
use std::path::Path;
use tauri::{AppHandle, Runtime};
use tokio_util::sync::CancellationToken;

const FRAME_DATA_PREFIX: &str = "data:image/jpeg;base64,";
const VIDEO_CACHE_KIND: &str = "video-jpeg-dedup-v1";

#[derive(serde::Deserialize)]
struct ProcessVideoResult {
    paths: Vec<String>,
}

/// Both native adapters return bounded JPEG files. An unreadable/empty result
/// fails this attachment; frames are never silently dropped or truncated.
pub async fn process_video_for_multimodal<R: Runtime>(
    app: &AppHandle<R>,
    path: &Path,
    cancellation: &CancellationToken,
) -> Result<Vec<String>, String> {
    check_cancelled(cancellation)?;
    if let Some(cached) =
        read_cache::<_, Vec<String>>(app, path, VIDEO_CACHE_KIND, 17 * 1024 * 1024).await
    {
        check_cancelled(cancellation)?;
        if !cached.is_empty()
            && cached.len() <= 300
            && cached.iter().all(|frame| {
                frame.starts_with(FRAME_DATA_PREFIX) && frame.len() > FRAME_DATA_PREFIX.len()
            })
            && cached.iter().map(String::len).sum::<usize>()
                <= (VIDEO_MAX_BYTES as usize).div_ceil(3) * 4 + 300 * (FRAME_DATA_PREFIX.len() + 4)
        {
            return Ok(cached);
        }
    }
    let frames = run_native_media(
        app,
        path,
        "processVideo",
        VIDEO_MAX_BYTES,
        cancellation,
        |result: ProcessVideoResult, output_dir, token| {
            if result.paths.is_empty() || result.paths.len() > 300 {
                return Err("视频没有可用画面或抽帧数量超过 300 帧".into());
            }
            let mut frames = Vec::with_capacity(result.paths.len());
            let mut total_bytes = 0u64;
            let mut seen_paths = std::collections::HashSet::new();
            for path in result.paths {
                check_cancelled(token)?;
                if !seen_paths.insert(path.clone()) {
                    return Err("视频处理返回重复的帧文件".into());
                }
                let bytes = read_output_file(output_dir, Path::new(&path), VIDEO_MAX_BYTES)?;
                total_bytes = total_bytes
                    .checked_add(bytes.len() as u64)
                    .ok_or("视频帧大小溢出")?;
                if total_bytes > VIDEO_MAX_BYTES {
                    return Err("视频画面超过 12 MB 编码预算，请缩短视频后重试".into());
                }
                if infer::get(&bytes).is_none_or(|format| format.mime_type() != "image/jpeg") {
                    return Err("视频处理结果不是 JPEG 画面".into());
                }
                let prefix = FRAME_DATA_PREFIX;
                let mut data_url =
                    String::with_capacity(prefix.len() + bytes.len().div_ceil(3) * 4);
                data_url.push_str(prefix);
                base64::engine::general_purpose::STANDARD.encode_string(&bytes, &mut data_url);
                frames.push(data_url);
            }
            Ok(frames)
        },
    )
    .await?;
    check_cancelled(cancellation)?;
    let frames = write_cache(app, path, VIDEO_CACHE_KIND, frames).await?;
    check_cancelled(cancellation)?;
    Ok(frames)
}

/// 为视频附件生成有界 JPEG 封面缩略图（独立于发往模型的逐帧抽样）。
pub fn extract_video_thumbnail<R: Runtime>(
    app: &AppHandle<R>,
    source: &Path,
    output_stem: &Path,
    max_dimension: u32,
    max_bytes: u64,
    quality: f64,
) -> Result<super::image_extractor::DerivedImage, String> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        static THUMB_QUEUE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = THUMB_QUEUE
            .lock()
            .map_err(|_| "视频缩略图队列不可用".to_string())?;
        let result = tauri_plugin_vcp_mobile::system::extract_video_thumbnail(
            app,
            &source.to_string_lossy(),
            &output_stem.to_string_lossy(),
            max_dimension,
            max_bytes,
            quality,
        )?;
        let path = std::path::PathBuf::from(&result.path);
        if path == source || path != output_stem.with_extension("jpg") {
            return Err("原生视频缩略图返回了不属于本次输出的路径".into());
        }
        let validated = (|| {
            let metadata = std::fs::metadata(&path).map_err(|e| e.to_string())?;
            let actual = infer::get_from_path(&path)
                .map_err(|e| e.to_string())?
                .ok_or("无法识别视频缩略图编码")?;
            if !metadata.is_file()
                || metadata.len() != result.size
                || result.size == 0
                || result.size > max_bytes
                || result.width == 0
                || result.height == 0
                || result.width.max(result.height) > max_dimension
                || actual.mime_type() != "image/jpeg"
                || result.mime != "image/jpeg"
            {
                return Err("视频缩略图的编码、尺寸或字节预算不匹配".to_string());
            }
            Ok(())
        })();
        if let Err(error) = validated {
            let _ = std::fs::remove_file(&path);
            return Err(error);
        }
        Ok(super::image_extractor::DerivedImage {
            path: result.path,
            mime: result.mime,
            size: result.size,
            width: result.width,
            height: result.height,
        })
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = (app, source, output_stem, max_dimension, max_bytes, quality);
        Err("视频缩略图仅在移动端可用".into())
    }
}
