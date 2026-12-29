//! file_extractor 集成测试。
//!
//! 从 `src-tauri/src/vcp_modules/infra/file_extractor.rs` 内联测试迁出。
//! 原测试 `test_extract_sample_files` 使用绝对路径 `g:\VCPMobile\scripts\test`
//! （该目录不存在 → CI 必跳过）且无任何断言，仅做人工诊断。
//!
//! 本集成测试使用仓库内固定的真实附件样本：
//! - `sample.docx`：蒙特卡罗模拟实验报告
//! - `sample.xlsx`：蒙特卡洛计算π值表格
//! - `sample.pdf`：扫描件/图片型 PDF 回退提示
//! - `sample.pptx`：蒙特卡罗模拟原理与方法演示文稿
//!
//! 另覆盖文本文件 BOM/编码解码路径与超大文件 OOM 防护路径。

use std::io::Write;
use tempfile::NamedTempFile;

#[allow(dead_code)]
#[path = "../src/vcp_modules/infra/file_extractor.rs"]
mod file_extractor;
use file_extractor::try_extract_text;

/// 将内嵌的 fixture 字节写入临时文件，返回其路径。
fn write_fixture(bytes: &[u8], ext: &str) -> NamedTempFile {
    let mut file = NamedTempFile::with_suffix(format!(".{ext}")).expect("创建临时文件失败");
    file.write_all(bytes).expect("写入临时文件失败");
    file
}

fn write_office(parts: &[(&str, &str)], extension: &str) -> NamedTempFile {
    let main = match extension {
        "docx" => "word/document.xml",
        "pptx" => "ppt/presentation.xml",
        "xlsx" => "xl/workbook.xml",
        _ => panic!("unsupported test package"),
    };
    write_office_package(parts, extension, main)
}

fn xml_root(xml: &str) -> String {
    let mut reader = quick_xml::Reader::from_str(xml);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(start) | quick_xml::events::Event::Empty(start)) => {
                return start.local_name().as_ref().to_string();
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => return String::new(),
            _ => {}
        }
    }
}

// Build a minimal OPC package, including the package relationship and content
// types. Format tests supply actual namespaces and relationships explicitly.
fn write_office_package(parts: &[(&str, &str)], extension: &str, main: &str) -> NamedTempFile {
    let root_relationships = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="main" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="{main}"/></Relationships>"#
    );
    let main_type = match extension {
        "docx" => {
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"
        }
        "pptx" => {
            "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"
        }
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
        _ => panic!("unsupported test package"),
    };
    let mut types = String::from(
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/>"#,
    );
    for (name, xml) in parts
        .iter()
        .filter(|(name, _)| *name != "[Content_Types].xml" && !name.ends_with(".rels"))
    {
        let kind = if *name == main {
            main_type
        } else {
            match xml_root(xml).as_str() {
                "worksheet" => {
                    "application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"
                }
                "chartsheet" => {
                    "application/vnd.openxmlformats-officedocument.spreadsheetml.chartsheet+xml"
                }
                "sst" => {
                    "application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"
                }
                "sld" => "application/vnd.openxmlformats-officedocument.presentationml.slide+xml",
                _ => "application/xml",
            }
        };
        types.push_str(&format!(
            r#"<Override PartName="/{name}" ContentType="{kind}"/>"#
        ));
    }
    types.push_str("</Types>");
    let file = tempfile::Builder::new()
        .suffix(&format!(".{extension}"))
        .tempfile_in("tests")
        .expect("create Office fixture");
    let mut archive = zip::ZipWriter::new(file.reopen().expect("open Office fixture"));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    if !parts.iter().any(|(name, _)| *name == "_rels/.rels") {
        archive
            .start_file("_rels/.rels", options)
            .expect("start package relationships");
        archive
            .write_all(root_relationships.as_bytes())
            .expect("write package relationships");
    }
    if !parts.iter().any(|(name, _)| *name == "[Content_Types].xml") {
        archive
            .start_file("[Content_Types].xml", options)
            .expect("start content types");
        archive
            .write_all(types.as_bytes())
            .expect("write content types");
    }
    for (name, content) in parts {
        archive.start_file(*name, options).expect("start XML part");
        archive
            .write_all(content.as_bytes())
            .expect("write XML part");
    }
    archive.finish().expect("finish Office fixture");
    file
}

fn extracted(file: &NamedTempFile) -> String {
    try_extract_text(file.path(), "application/octet-stream").expect("Office extraction result")
}

#[test]
fn docx_preserves_structure_and_ignores_foreign_extensions() {
    let foreign = write_office(
        &[(
            "word/document.xml",
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:x="urn:extension"><w:body><x:p><x:t>Foreign paragraph</x:t></x:p><w:p><w:r><w:t>Actual paragraph</w:t><x:t>Foreign text</x:t></w:r></w:p></w:body></w:document>"#,
        )],
        "docx",
    );
    assert_eq!(extracted(&foreign), "Actual paragraph\n");

    let structured = write_office(
        &[(
            "word/document.xml",
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
        <w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t>Heading</w:t></w:r></w:p>
        <w:p><w:pPr><w:numPr/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t>Bold</w:t></w:r><w:r><w:t xml:space="preserve"> plain</w:t></w:r></w:p>
        <w:tbl><w:tr><w:tc><w:p><w:r><w:t>First</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Second</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
        </w:body></w:document>"#,
        )],
        "docx",
    );
    let text = try_extract_text(
        structured.path(),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    )
    .unwrap();
    assert!(text.contains("## Heading\n"), "{text}");
    assert!(text.contains("- **Bold** plain\n"), "{text}");
    assert!(
        text.contains("| First | Second |\n| --- | --- |\n"),
        "{text}"
    );
}

#[test]
fn test_extract_pdf_scanned_fallback_message() {
    let pdf_bytes = include_bytes!("fixtures/file_extractor/sample.pdf");
    let file = write_fixture(pdf_bytes, "pdf");
    let text = try_extract_text(file.path(), "application/pdf").expect("PDF 提取不应返回 None");

    assert_eq!(
        text, "[PDF 受密码保护或禁止提取文本，请先解除加密保护]",
        "受保护/加密 PDF 应稳定返回 PDF v2 加密提示"
    );
}

#[test]
fn test_extract_text_bom_and_oversized_guard() {
    // UTF-8 BOM 头的纯文本应能被 read_text_with_mmap 正确解码
    let bom_text = "\u{FEFF}Hello, 文本提取测试";
    let mut bom_file = NamedTempFile::with_suffix(".txt").expect("创建临时文件失败");
    bom_file
        .write_all(bom_text.as_bytes())
        .expect("写入临时文件失败");
    let text =
        try_extract_text(bom_file.path(), "text/plain").expect("文本文件提取不应返回 None");
    assert!(
        text.contains("Hello") && text.contains("文本提取测试"),
        "BOM 文本应被正确解码，实际: {text:?}"
    );

    // 构造一个超过 50MB 硬上限的稀疏文件，验证 OOM 防护返回提示而非崩溃
    let file = NamedTempFile::with_suffix(".txt").expect("创建临时文件失败");
    use std::io::Seek;
    let oversized = 50 * 1024 * 1024 + 1;
    let mut f = file.reopen().expect("reopen 失败");
    f.seek(std::io::SeekFrom::Start(oversized - 1))
        .expect("seek 失败");
    f.write_all(&[0u8]).expect("写入末尾字节失败");
    drop(f);

    let warn = try_extract_text(file.path(), "text/plain")
        .expect("超大文件应返回 Some(提示文本) 而非 None");
    assert!(
        warn.contains("文件过大") && warn.contains("跳过自动提取"),
        "超大文件应返回 OOM 防护提示，实际: {warn:?}"
    );
}
