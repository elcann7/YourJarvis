use crate::capture::CapturedImage;
use anyhow::{Context, Result, anyhow};
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::core::HSTRING;

/// A single recognized OCR line/word with global screen center coordinates.
#[derive(Debug, Clone)]
pub struct OcrLineItem {
    pub text: String,
    pub cx: i32,
    pub cy: i32,
}

/// Runs Windows' native hardware-accelerated offline OCR (`Windows.Media.Ocr`) on an already
/// captured RGB image (~15–40 ms, 0 MB download, zero network calls) and maps every recognized
/// text line back to global screen coordinates `(cx, cy)`.
pub fn ocr_captured_image(img: &CapturedImage, max_lines: usize) -> Result<Vec<OcrLineItem>> {
    if img.width == 0 || img.height == 0 || img.src_width <= 0 || img.src_height <= 0 {
        return Ok(Vec::new());
    }
    let expected = (img.width as usize)
        .saturating_mul(img.height as usize)
        .saturating_mul(3);
    if img.rgb.len() < expected {
        return Ok(Vec::new());
    }

    let engine = OcrEngine::TryCreateFromUserProfileLanguages()
        .or_else(|_| {
            let lang = Language::CreateLanguage(&HSTRING::from("en-US"))?;
            OcrEngine::TryCreateFromLanguage(&lang)
        })
        .map_err(|e| anyhow!("Windows.Media.Ocr engine unavailable: {e}"))?;

    // Convert RGB24 -> BGRA8 for WinRT SoftwareBitmap.
    let pixel_count = (img.width as usize) * (img.height as usize);
    let mut bgra = Vec::with_capacity(pixel_count * 4);
    for chunk in img.rgb[..expected].chunks_exact(3) {
        bgra.push(chunk[2]);
        bgra.push(chunk[1]);
        bgra.push(chunk[0]);
        bgra.push(255u8);
    }

    let writer = DataWriter::new().context("DataWriter::new failed")?;
    writer
        .WriteBytes(&bgra)
        .context("DataWriter::WriteBytes failed")?;
    let ibuf = writer
        .DetachBuffer()
        .context("DataWriter::DetachBuffer failed")?;

    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
        &ibuf,
        BitmapPixelFormat::Bgra8,
        img.width as i32,
        img.height as i32,
    )
    .context("SoftwareBitmap creation failed")?;

    let ocr_res = engine
        .RecognizeAsync(&bitmap)
        .context("OcrEngine::RecognizeAsync failed")?
        .get()
        .context("OcrEngine::RecognizeAsync get failed")?;

    let scale_x = img.src_width as f64 / img.width as f64;
    let scale_y = img.src_height as f64 / img.height as f64;

    let mut out = Vec::new();
    let lines = ocr_res.Lines().context("OcrResult::Lines failed")?;
    let count = lines.Size().unwrap_or(0);
    for idx in 0..count {
        if out.len() >= max_lines {
            break;
        }
        let Ok(line) = lines.GetAt(idx) else {
            continue;
        };
        let text = line
            .Text()
            .map(|h| h.to_string())
            .unwrap_or_default()
            .trim()
            .to_string();
        if text.is_empty() {
            continue;
        }
        // Compute bounding union of the words in this line for accurate screen center.
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        if let Ok(words) = line.Words() {
            let wc = words.Size().unwrap_or(0);
            for wi in 0..wc {
                if let Ok(w) = words.GetAt(wi)
                    && let Ok(r) = w.BoundingRect()
                {
                    min_x = min_x.min(r.X);
                    min_y = min_y.min(r.Y);
                    max_x = max_x.max(r.X + r.Width);
                    max_y = max_y.max(r.Y + r.Height);
                }
            }
        }
        if min_x < max_x && min_y < max_y {
            let img_cx = ((min_x + max_x) * 0.5) as f64;
            let img_cy = ((min_y + max_y) * 0.5) as f64;
            let sx = img.origin_x + (img_cx * scale_x).round() as i32;
            let sy = img.origin_y + (img_cy * scale_y).round() as i32;
            out.push(OcrLineItem {
                text,
                cx: sx,
                cy: sy,
            });
        }
    }

    Ok(out)
}

/// Formats OCR items into a compact prompt block (`"Text" (x,y)`).
pub fn format_compact_ocr(items: &[OcrLineItem], max_chars: usize) -> String {
    let mut out = String::new();
    for item in items {
        let snippet: String = item.text.chars().take(220).collect();
        let entry = format!("\"{snippet}\" ({},{})\n", item.cx, item.cy);
        if out.len() + entry.len() > max_chars {
            break;
        }
        out.push_str(&entry);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_compact_ocr_respects_budget() {
        let items = vec![
            OcrLineItem {
                text: "Download Free 3D Model".into(),
                cx: 420,
                cy: 310,
            },
            OcrLineItem {
                text: "Sign In".into(),
                cx: 1200,
                cy: 64,
            },
        ];
        let s = format_compact_ocr(&items, 120);
        assert!(s.contains("\"Download Free 3D Model\" (420,310)"));
        assert!(s.contains("\"Sign In\" (1200,64)"));
    }
}
