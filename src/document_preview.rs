//! Shared bounded file decoding used by Mail attachment dialogs and Files.
use std::sync::Arc;
// Cancelling spawn_blocking does not stop an active decoder. Keep admission
// inside the worker until decoding really ends, and never queue more images.
static IMAGE_SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
static THUMBNAIL_SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
type Result<T> = std::result::Result<T, String>;
pub(crate) enum Preview {
    Text(String),
    Image(Vec<u8>, u32, u32),
    Pdf(Arc<Vec<u8>>, crate::pdf_preview::Page),
}
/// Media types that say nothing about a file's content, so its name decides.
const GENERIC_TYPES: [&str; 4] = [
    "application/octet-stream",
    "binary/octet-stream",
    "application/x-download",
    "application/force-download",
];

/// Whether a file is declared as a PDF, by its media type or, when the type is
/// missing or generic, by a `.pdf` name. Content alone never counts, so a file
/// sent as an image or any other kind of file never reaches PDFium.
pub(crate) fn declared_pdf(media: &str, name: &str) -> bool {
    let media = media.split(';').next().unwrap_or("").trim();
    let is = |kind: &str| media.eq_ignore_ascii_case(kind);
    if is("application/pdf") || is("application/x-pdf") {
        return true;
    }
    (media.is_empty() || GENERIC_TYPES.into_iter().any(is))
        && name
            .as_bytes()
            .get(name.len().saturating_sub(4)..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b".pdf"))
}

const DOCX_TYPE: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

/// Whether a file is a Word document, by its media type or, when that is
/// missing or generic, a `.docx` name.
pub(crate) fn declared_docx(media: &str, name: &str) -> bool {
    let media = media.split(';').next().unwrap_or("").trim();
    if media.eq_ignore_ascii_case(DOCX_TYPE) {
        return true;
    }
    (media.is_empty()
        || media.eq_ignore_ascii_case("application/zip")
        || GENERIC_TYPES.into_iter().any(|kind| media.eq_ignore_ascii_case(kind)))
        && name
            .as_bytes()
            .get(name.len().saturating_sub(5)..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b".docx"))
}

/// The text of a Word document: its paragraphs, with headings set apart.
/// Formatting, images and layout are left out.
fn docx_text(data: &[u8]) -> Result<String> {
    use std::io::Read;
    let unreadable = || "Could not read this document. Download it to view locally.".to_string();
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(data)).map_err(|_| unreadable())?;
    let file = archive.by_name("word/document.xml").map_err(|_| unreadable())?;
    let mut xml = String::new();
    file.take(32 * 1024 * 1024)
        .read_to_string(&mut xml)
        .map_err(|_| unreadable())?;
    let text = document_xml_text(&xml);
    if text.trim().is_empty() {
        return Ok("This document has no text to preview. Download it to view locally.".into());
    }
    Ok(text)
}

fn unescape_xml(text: &str, out: &mut String) {
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let Some(end) = rest.find(';').filter(|end| *end <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
}

/// Reads WordprocessingML's paragraphs (`w:p`), runs of text (`w:t`), tabs
/// and breaks, and paragraph styles naming a title or heading.
fn document_xml_text(xml: &str) -> String {
    const LIMIT: usize = 1024 * 1024;
    let mut out = String::new();
    let mut paragraph = String::new();
    let mut heading: Option<u8> = None;
    let mut in_text = false;
    let mut rest = xml;
    while let Some(open) = rest.find('<') {
        if in_text {
            unescape_xml(&rest[..open], &mut paragraph);
        }
        rest = &rest[open + 1..];
        let Some(close) = rest.find('>') else { break };
        let tag = &rest[..close];
        rest = &rest[close + 1..];
        let self_closing = tag.ends_with('/');
        let tag = tag.trim_end_matches('/');
        let (name, attributes) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
        match name {
            "w:p" if !self_closing => {
                paragraph.clear();
                heading = None;
            }
            "w:pStyle" => {
                let value = attributes
                    .split_once("w:val=\"")
                    .and_then(|(_, value)| value.split('"').next())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                heading = if value == "title" {
                    Some(1)
                } else {
                    value
                        .strip_prefix("heading")
                        .and_then(|level| level.trim().parse().ok())
                };
            }
            "w:t" if !self_closing => in_text = true,
            "/w:t" => in_text = false,
            "w:tab" => paragraph.push('\t'),
            "w:br" | "w:cr" => paragraph.push('\n'),
            "/w:tc" => {
                if out.ends_with('\n') {
                    out.pop();
                }
                out.push_str("\t");
            }
            "/w:tr" => {
                if out.ends_with('\t') {
                    out.pop();
                }
                out.push('\n');
            }
            "/w:p" | "w:p" => {
                let text = paragraph.trim_end();
                match heading {
                    Some(level) if !text.is_empty() => {
                        if !out.is_empty() && !out.ends_with("\n\n") {
                            out.push('\n');
                        }
                        out.push_str(text);
                        out.push('\n');
                        if level <= 2 {
                            let rule = if level == 1 { '═' } else { '─' };
                            out.extend(std::iter::repeat_n(rule, text.chars().count().min(60)));
                            out.push('\n');
                        }
                    }
                    _ => {
                        out.push_str(text);
                        out.push('\n');
                    }
                }
                paragraph.clear();
                heading = None;
                if out.len() > LIMIT {
                    out.push_str("\n…");
                    break;
                }
            }
            _ => {}
        }
    }
    out
}

/// The largest picture an image preview decodes: 64 MP, such as a 48 MP
/// phone photo, at four bytes a pixel.
const MAX_PREVIEW_PIXELS: u64 = 64_000_000;

pub(crate) async fn preview(data: Vec<u8>, media: &str, name: &str) -> Result<Preview> {
    let normalized = media
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let media = normalized.as_str();
    if declared_pdf(media, name) {
        // PDFium only parses files that are declared as PDFs and start like one.
        if !data.starts_with(b"%PDF-") {
            return Err("This file does not look like a PDF. Download it to view locally.".into());
        }
        let data = Arc::new(data);
        return crate::pdf_preview::render(data.clone(), 0, 200)
            .await
            .map(|page| Preview::Pdf(data, page));
    }
    if media.starts_with("image/") && media != "image/svg+xml" {
        if data.len() > 16 * 1024 * 1024 {
            return Ok(Preview::Text(
                "This image is too large to preview. Download it to view locally.".into(),
            ));
        }
        return decode_image(move || {
            // Phone photos run to 24 MP and more (an iPhone's 4284 × 5712
            // decodes to 73 MB), past the 64 MB the decoder was allowed, so
            // they failed as "could not decode". Bound the picture by its
            // pixels instead; previews decode one at a time.
            let (width, height) = image::ImageReader::new(std::io::Cursor::new(&data))
                .with_guessed_format()
                .map_err(|e| e.to_string())?
                .into_dimensions()
                .map_err(|_| {
                    "Could not decode this image safely. Download it to view locally.".to_string()
                })?;
            if u64::from(width) * u64::from(height) > MAX_PREVIEW_PIXELS {
                return Ok(Preview::Text(
                    "This image is too large to preview. Download it to view locally.".into(),
                ));
            }
            let mut reader = image::ImageReader::new(std::io::Cursor::new(data))
                .with_guessed_format()
                .map_err(|e| e.to_string())?;
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(16_384);
            limits.max_image_height = Some(16_384);
            limits.max_alloc = Some(MAX_PREVIEW_PIXELS * 4 + 16 * 1024 * 1024);
            reader.limits(limits);
            let image = reader
                .decode()
                .map_err(|_| {
                    "Could not decode this image safely. Download it to view locally.".to_string()
                })?
                .thumbnail(1800, 1400)
                .into_rgba8();
            let (w, h) = image.dimensions();
            Ok(Preview::Image(image.into_raw(), w, h))
        })
        .await;
    }
    if declared_docx(media, name) {
        if data.len() > 16 * 1024 * 1024 {
            return Err("This document is too large to preview. Download it to view locally.".into());
        }
        return tokio::task::spawn_blocking(move || docx_text(&data))
            .await
            .map_err(|e| e.to_string())?
            .map(Preview::Text);
    }
    if (media.starts_with("text/") || matches!(media, "application/json" | "application/xml"))
        && data.len() <= 1024 * 1024
    {
        return Ok(Preview::Text(String::from_utf8_lossy(&data).into_owned()));
    }
    Ok(Preview::Text("Preview is available for PDF, Word documents, images and text files. Download this file to view it in a local application.".into()))
}

/// Places a rendered PDF page among the document's sheets, which scroll as
/// one continuous column. Only pages near the newest one stay decoded; the
/// others go back to blank placeholders until they scroll into view again.
pub(crate) fn place_pdf_sheet(
    current: slint::ModelRc<slint::Image>,
    fresh: bool,
    page: &crate::pdf_preview::Page,
) -> slint::ModelRc<slint::Image> {
    use slint::Model;
    let count = page.count as usize;
    let index = page.index as usize;
    let model = if !fresh && current.row_count() == count {
        current
    } else {
        slint::ModelRc::new(slint::VecModel::from(vec![slint::Image::default(); count]))
    };
    for row in 0..count {
        if row.abs_diff(index) > 3 && model.row_data(row).is_some_and(|image| image.size().width > 0)
        {
            model.set_row_data(row, slint::Image::default());
        }
    }
    if index < count {
        model.set_row_data(
            index,
            slint::Image::from_rgba8(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                &page.pixels,
                page.width,
                page.height,
            )),
        );
    }
    model
}

async fn decode_image(work: impl FnOnce() -> Result<Preview> + Send + 'static) -> Result<Preview> {
    let permit = IMAGE_SLOT
        .try_acquire()
        .map_err(|_| "Another image is still being decoded. Try again shortly.".to_string())?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Decode a small attachment thumbnail on a separate, serialized lane so
/// background list decoration cannot make an explicitly requested preview
/// report that its decoder is busy.
pub(crate) async fn image_thumbnail(data: Vec<u8>) -> Result<(Vec<u8>, u32, u32)> {
    if data.len() > 4 * 1024 * 1024 {
        return Err("Image is too large for an attachment thumbnail".into());
    }
    let permit = THUMBNAIL_SLOT.acquire().await.map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut reader = image::ImageReader::new(std::io::Cursor::new(data))
            .with_guessed_format()
            .map_err(|e| e.to_string())?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(4096);
        limits.max_image_height = Some(4096);
        limits.max_alloc = Some(64 * 1024 * 1024);
        reader.limits(limits);
        let image = reader
            .decode()
            .map_err(|_| "Could not decode attachment thumbnail".to_string())?
            .thumbnail(96, 96)
            .into_rgba8();
        let (width, height) = image.dimensions();
        Ok((image.into_raw(), width, height))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    #[test]
    fn word_documents_preview_as_paragraphs_with_headings() {
        use std::io::Write;
        let xml = r#"<?xml version="1.0"?><w:document><w:body>
            <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Plan</w:t></w:r></w:p>
            <w:p><w:r><w:t xml:space="preserve">Fish &amp; </w:t></w:r><w:r><w:t>chips</w:t></w:r><w:r><w:tab/><w:t>£5</w:t></w:r></w:p>
            <w:p/>
            <w:tbl><w:tr><w:tc><w:p><w:r><w:t>A</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>B</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
            </w:body></w:document>"#;
        let mut buffer = std::io::Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(&mut buffer);
        zip.start_file(
            "word/document.xml",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated),
        )
        .unwrap();
        zip.write_all(xml.as_bytes()).unwrap();
        zip.finish().unwrap();
        let text = super::docx_text(buffer.get_ref()).unwrap();
        assert_eq!(text, "Plan\n════\nFish & chips\t£5\n\nA\tB\n");
        assert!(super::declared_docx(super::DOCX_TYPE, "x"));
        assert!(super::declared_docx("application/octet-stream", "Report.DOCX"));
        assert!(!super::declared_docx("text/plain", "Report.docx"));
        assert!(super::docx_text(b"not a zip").is_err());
    }

    use super::*;
    // Tests that decode images share IMAGE_SLOT, so they take turns.
    static IMAGE_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn only_files_declared_as_pdfs_count_as_pdfs() {
        for (media, name) in [
            ("application/pdf", "scan"),
            ("Application/PDF; name=\"scan.pdf\"", "scan.pdf"),
            ("application/x-pdf", "scan"),
            ("application/octet-stream", "Report.PDF"),
            ("binary/octet-stream", "report.pdf"),
            ("", "report.pdf"),
        ] {
            assert!(declared_pdf(media, name), "{media} {name}");
        }
        for (media, name) in [
            ("image/png", "photo.png"),
            ("image/png", "photo.pdf"),
            ("text/plain", "notes.pdf"),
            ("application/zip", "report.pdf"),
            ("application/octet-stream", "report.bin"),
            ("application/octet-stream", "pdf"),
            ("", "report.pdf.exe"),
            ("", ""),
        ] {
            assert!(!declared_pdf(media, name), "{media} {name}");
        }
    }

    #[test]
    fn pdf_content_in_a_file_declared_as_something_else_never_reaches_pdfium() {
        let _turn = IMAGE_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let pdf = b"%PDF-1.7\n1 0 obj << /Type /Catalog >> endobj\n%%EOF\n".to_vec();
        let text = |result: Result<Preview>| match result {
            Ok(Preview::Text(text)) => text,
            _ => String::new(),
        };
        runtime.block_on(async {
            // An image decoder, not PDFium, rejects it.
            let image = preview(pdf.clone(), "image/png", "photo.png").await;
            assert_eq!(
                image.err().as_deref(),
                Some("Could not decode this image safely. Download it to view locally.")
            );
            // Text is shown as text.
            let shown = text(preview(pdf.clone(), "text/plain", "notes.txt").await);
            assert!(shown.starts_with("%PDF-1.7"));
            // Other types, and generic types without a PDF name, are not previewed.
            for (media, name) in [
                ("application/zip", "report.pdf"),
                ("application/octet-stream", "report.bin"),
                ("application/octet-stream", ""),
            ] {
                let shown = text(preview(pdf.clone(), media, name).await);
                assert!(
                    shown.starts_with("Preview is available for PDF"),
                    "{media} {name}"
                );
            }
            // A declared PDF must also start like one before PDFium sees it.
            let html = b"<html>not a PDF</html>".to_vec();
            let disguised = preview(html, "application/pdf", "report.pdf").await;
            assert_eq!(
                disguised.err().as_deref(),
                Some("This file does not look like a PDF. Download it to view locally.")
            );
        });
    }

    #[test]
    fn a_full_size_phone_photo_previews() {
        let _turn = IMAGE_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // An iPhone portrait photo: 24.5 MP, over the old 64 MB decode cap.
        let source = image::RgbImage::from_pixel(4284, 5712, image::Rgb([90, 140, 60]));
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(source)
            .write_to(&mut encoded, image::ImageFormat::Jpeg)
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let shown = runtime.block_on(preview(encoded.into_inner(), "image/jpeg", "IMG_5793.jpg"));
        match shown {
            Ok(Preview::Image(pixels, width, height)) => {
                assert_eq!(height, 1400);
                assert!((1049..=1051).contains(&width), "{width}");
                assert_eq!(pixels.len(), (width * height * 4) as usize);
            }
            Ok(Preview::Text(text)) => panic!("{text}"),
            Ok(Preview::Pdf(..)) => panic!("previewed as a PDF"),
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn attachment_thumbnail_is_bounded_and_preserves_aspect_ratio() {
        let source = image::RgbaImage::from_pixel(200, 100, image::Rgba([24, 120, 176, 255]));
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(source)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (pixels, width, height) = runtime
            .block_on(image_thumbnail(encoded.into_inner()))
            .unwrap();
        assert_eq!((width, height), (96, 48));
        assert_eq!(pixels.len(), (width * height * 4) as usize);
    }

    #[test]
    fn cancelling_a_preview_does_not_admit_another_decoder_until_the_worker_exits() {
        let _turn = IMAGE_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (started, wait_started) = tokio::sync::oneshot::channel();
            let (release, wait_release) = std::sync::mpsc::channel();
            let job = tokio::spawn(decode_image(move || {
                started.send(()).unwrap();
                wait_release
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                Ok(Preview::Text("finished".into()))
            }));
            wait_started.await.unwrap();
            job.abort();
            assert!(job.await.err().unwrap().is_cancelled());
            assert!(
                decode_image(|| panic!("second decoder started"))
                    .await
                    .is_err()
            );
            release.send(()).unwrap();
            let permit =
                tokio::time::timeout(std::time::Duration::from_secs(5), IMAGE_SLOT.acquire())
                    .await
                    .unwrap()
                    .unwrap();
            drop(permit);
            assert!(
                decode_image(|| Ok(Preview::Text("next".into())))
                    .await
                    .is_ok()
            );
        });
    }
}
