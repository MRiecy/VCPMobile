use std::collections::HashSet;
use std::fs;

const TEXT_AND_CODE_EXTENSION_LIST: &[&str] = &[
    "txt", "md", "csv", "json", "js", "mjs", "bat", "sh", "ts", "tsx", "jsx", "vue", "rs", "py",
    "java", "c", "cpp", "h", "hpp", "cs", "go", "rb", "php", "swift", "kt", "kts", "css", "html",
    "xml", "yaml", "yml", "toml", "ini", "sql", "log", "jsonc", "dart", "lua", "r", "pl", "ex",
    "exs", "zig", "hs", "scala", "groovy", "d", "nim", "cr",
];

const STRUCTURED_DOC_EXTENSION_LIST: &[&str] = &["docx", "pdf", "xlsx", "pptx"];

const MULTIMODAL_EXTENSION_LIST: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "heic", "heif", "avif", "mp3", "wav", "ogg",
    "flac", "aac", "m4a", "opus", "amr", "wma", "aiff", "mp4", "webm", "3gp", "3g2", "mov", "mkv",
    "avi", "flv", "wmv", "ts",
];

lazy_static::lazy_static! {
    /// 统一维护的、可提取的纯文本/代码后缀列表
    pub static ref TEXT_AND_CODE_EXTENSIONS: HashSet<&'static str> =
        TEXT_AND_CODE_EXTENSION_LIST.iter().copied().collect();

    /// 统一维护的、可提取的结构化文档后缀列表
    pub static ref STRUCTURED_DOC_EXTENSIONS: HashSet<&'static str> =
        STRUCTURED_DOC_EXTENSION_LIST.iter().copied().collect();
}

/// 判定后缀是否属于可提取的纯文本/代码类文件
pub fn is_text_or_code_extension(ext: &str) -> bool {
    TEXT_AND_CODE_EXTENSIONS.contains(ext)
}

/// 判定后缀是否属于可提取的结构化文档
pub fn is_structured_doc_extension(ext: &str) -> bool {
    STRUCTURED_DOC_EXTENSIONS.contains(ext)
}

/// 判定是否是任何可提取的文档/代码格式
pub fn is_extractable_extension(ext: &str) -> bool {
    is_text_or_code_extension(ext) || is_structured_doc_extension(ext)
}

/// 判定是否是任何受支持的附件后缀格式（多模态格式 或 文本提取格式）
pub fn is_supported_attachment_extension(ext: &str) -> bool {
    let ext_lower = ext.to_lowercase();
    let ext_str = ext_lower.as_str();

    // 1. 多模态媒体支持判定 (与 vcp_client 一致，支持主流媒体及硬件预转码后格式)
    let is_multimodal = MULTIMODAL_EXTENSION_LIST.contains(&ext_str);

    is_multimodal || is_extractable_extension(ext_str)
}

/// 返回系统支持的全部小写附件扩展名（供原生选择器前置过滤复用唯一真源）
pub fn supported_attachment_extensions() -> Vec<&'static str> {
    let mut seen = HashSet::new();
    let mut all = Vec::with_capacity(
        MULTIMODAL_EXTENSION_LIST.len()
            + STRUCTURED_DOC_EXTENSION_LIST.len()
            + TEXT_AND_CODE_EXTENSION_LIST.len(),
    );
    for &ext in MULTIMODAL_EXTENSION_LIST
        .iter()
        .chain(STRUCTURED_DOC_EXTENSION_LIST.iter())
        .chain(TEXT_AND_CODE_EXTENSION_LIST.iter())
    {
        if seen.insert(ext) {
            all.push(ext);
        }
    }
    all
}

/// =================================================================
/// vcp_modules/infra/file_extractor.rs - 多模态文件文本内容提取纯函数库
/// =================================================================
/// 内存映射读取文件，自动检测编码并转换为 UTF-8
/// 1. 优先 BOM 头检测（最可靠）
/// 2. 无 BOM 时使用 chardetng 统计检测（Firefox 同款）
fn read_text_with_mmap(path: &std::path::Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mmap = unsafe { memmap2::Mmap::map(&file).ok()? };

    // 1. BOM 检测
    if let Some((encoding, _bom_len)) = encoding_rs::Encoding::for_bom(&mmap) {
        let (text, _had_errors) = encoding.decode_with_bom_removal(&mmap);
        return Some(text.into_owned());
    }

    // 2. 统计检测（无 BOM）
    let mut detector = chardetng::EncodingDetector::new();
    detector.feed(&mmap, true);
    let encoding = detector.guess(None, true);

    let (text, _had_errors) = encoding.decode_without_bom_handling(&mmap);
    Some(text.into_owned())
}

#[path = "file_extractor/office.rs"]
mod office;
#[path = "file_extractor/pdf.rs"]
pub mod pdf;

/// 物理文件多模态异步/同步提取文本主入口
pub fn try_extract_text(path: &std::path::Path, mime_type: &str) -> Option<String> {
    log::info!(
        "[FileExtractor] Starting extraction for path: {:?}, mime: {}",
        path,
        mime_type
    );

    // 硬上限：防止极端巨型文件载入内存导致 OOM（50MB 为安全阈值）
    const MAX_FILE_SIZE_BYTES: u64 = 50 * 1024 * 1024;
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > MAX_FILE_SIZE_BYTES {
            return Some(format!(
                "[文件过大（{:.2} MB），已跳过自动提取以保护内存]",
                (meta.len() as f64) / 1024.0 / 1024.0
            ));
        }
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    // 1. 识别是否属于“可直接读取”的文本/代码格式
    let is_text_type = mime_type.starts_with("text/")
        || mime_type == "application/json"
        || mime_type == "application/javascript"
        || mime_type == "application/x-javascript"
        || is_text_or_code_extension(&ext);

    if is_text_type {
        // mmap + 自动编码检测 → UTF-8
        let text = read_text_with_mmap(path)?;

        // 按提取文本长度截断（对齐 2M 上下文模型，约 8-10M 字符）
        const MAX_TEXT_CHARS: usize = 10_000_000;
        if text.chars().count() > MAX_TEXT_CHARS {
            let truncated: String = text.chars().take(MAX_TEXT_CHARS).collect();
            return Some(format!("{}……（文本过长已截断）", truncated));
        }

        return Some(text);
    }

    // 2. 结构化文档 (PDF, Docx, Xlsx, Pptx)
    let doc_text = match ext.as_str() {
        "docx" | "pptx" | "xlsx" => return office::extract(path, &ext),
        "pdf" => pdf::extract(path),
        _ if mime_type.eq_ignore_ascii_case("application/pdf") => pdf::extract(path),
        _ => {
            log::warn!(
                "[FileExtractor] No specialized extractor for extension: {}",
                ext
            );
            None
        }
    };

    if let Some(text) = doc_text {
        log::info!(
            "[FileExtractor] Successfully extracted {} chars from structured doc: {:?}",
            text.chars().count(),
            path
        );
        const MAX_TEXT_CHARS: usize = 10_000_000;
        if text.chars().count() > MAX_TEXT_CHARS {
            let truncated: String = text.chars().take(MAX_TEXT_CHARS).collect();
            return Some(format!("{}……（文本过长已截断）", truncated));
        }
        return Some(text);
    }

    log::warn!(
        "[FileExtractor] Extraction failed or returned no content for path: {:?}",
        path
    );
    None
}
