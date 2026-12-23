//! Pure-Rust page rasterisation and PDF wrapping.
//!
//! `blitz-paint` walks the resolved Blitz/Stylo/Taffy document and emits an
//! `anyrender` scene; `anyrender_vello_cpu` rasterises it on the CPU. No Skia
//! or GPU surface is involved, so this path works in a headless container and
//! keeps the `render` feature free of C++ build requirements.

#![expect(
    clippy::suboptimal_flops,
    reason = "page geometry mirrors the PDF/print reference formulas"
)]

use anyrender::{PaintScene, render_to_buffer};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{BaseDocument, util::Color};
use peniko::{Fill, kurbo::Rect};

use crate::layout::Viewport;

/// CSS-pixel region to crop from a full-page render.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Clip {
    /// Left edge in CSS pixels.
    pub x: f64,
    /// Top edge in CSS pixels.
    pub y: f64,
    /// Region width in CSS pixels.
    pub width: f64,
    /// Region height in CSS pixels.
    pub height: f64,
}

/// Render `doc` and encode the result as PNG.
pub fn capture_png(
    doc: &mut BaseDocument,
    viewport: Viewport,
    full_page: bool,
    scale: f64,
) -> Result<Vec<u8>, String> {
    let (rgba, width, height) = capture_rgba(doc, viewport, full_page, scale)?;
    encode_png(&rgba, width, height)
}

/// Render the full page, crop `clip`, and encode the result as PNG.
///
/// `clip` is interpreted in CSS pixels and multiplied by `scale`, matching
/// the coordinate space of the rendered buffer.
pub fn capture_png_clipped(
    doc: &mut BaseDocument,
    viewport: Viewport,
    scale: f64,
    clip: Clip,
) -> Result<Vec<u8>, String> {
    let (rgba, width, height) = capture_rgba(doc, viewport, true, scale)?;
    let (rgba, width, height) = crop_rgba(&rgba, width, height, clip, scale)?;
    encode_png(&rgba, width, height)
}

/// Render `doc` and encode the result as JPEG at `quality`.
pub fn capture_jpeg(
    doc: &mut BaseDocument,
    viewport: Viewport,
    full_page: bool,
    scale: f64,
    quality: u8,
) -> Result<Vec<u8>, String> {
    let (rgba, width, height) = capture_rgba(doc, viewport, full_page, scale)?;
    encode_jpeg(&rgba, width, height, quality)
}

/// Render the full page, crop `clip`, and encode the result as JPEG.
pub fn capture_jpeg_clipped(
    doc: &mut BaseDocument,
    viewport: Viewport,
    scale: f64,
    clip: Clip,
    quality: u8,
) -> Result<Vec<u8>, String> {
    let (rgba, width, height) = capture_rgba(doc, viewport, true, scale)?;
    let (rgba, width, height) = crop_rgba(&rgba, width, height, clip, scale)?;
    encode_jpeg(&rgba, width, height, quality)
}

fn encode_jpeg(rgba: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>, String> {
    let image = image::RgbaImage::from_raw(width, height, rgba.to_vec())
        .ok_or_else(|| "screenshot buffer does not match its dimensions".to_string())?;
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .encode_image(&image::DynamicImage::ImageRgba8(image))
        .map_err(|error| format!("JPEG encode failed: {error}"))?;
    Ok(out)
}

/// Crop an RGBA8 buffer to `clip`. Coordinates outside the rendered page are
/// clamped, and a zero-sized clip still yields one pixel.
fn crop_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
    clip: Clip,
    scale: f64,
) -> Result<(Vec<u8>, u32, u32), String> {
    if !scale.is_finite() || scale <= 0.0 {
        return Err("screenshot scale must be positive and finite".into());
    }
    if !clip.x.is_finite()
        || !clip.y.is_finite()
        || !clip.width.is_finite()
        || !clip.height.is_finite()
    {
        return Err("screenshot clip bounds must be finite".into());
    }

    let x = (clip.x * scale)
        .floor()
        .max(0.0)
        .min(f64::from(width.saturating_sub(1))) as u32;
    let y = (clip.y * scale)
        .floor()
        .max(0.0)
        .min(f64::from(height.saturating_sub(1))) as u32;
    let clip_width = (clip.width * scale).ceil().max(1.0) as u32;
    let clip_height = (clip.height * scale).ceil().max(1.0) as u32;
    let crop_width = clip_width.min(width - x).max(1);
    let crop_height = clip_height.min(height - y).max(1);

    let mut out = Vec::with_capacity((crop_width as usize) * (crop_height as usize) * 4);
    let row_bytes = (crop_width as usize) * 4;
    for row in y..y + crop_height {
        let start = (((row as usize) * (width as usize)) + (x as usize)) * 4;
        out.extend_from_slice(&rgba[start..start + row_bytes]);
    }
    Ok((out, crop_width, crop_height))
}

/// Render `doc` to an RGBA8 buffer plus its pixel dimensions.
pub fn capture_rgba(
    doc: &mut BaseDocument,
    viewport: Viewport,
    full_page: bool,
    scale: f64,
) -> Result<(Vec<u8>, u32, u32), String> {
    doc.set_viewport(blitz_traits::shell::Viewport {
        window_size: (viewport.width as u32, viewport.height as u32),
        ..Default::default()
    });
    doc.resolve_at_time_origin();

    let width = (f64::from(viewport.width.max(1.0)) * scale).ceil().max(1.0) as u32;
    let height = if full_page {
        let content_height = doc.root_element().final_layout().size.height;
        let css_height = if content_height.is_finite() && content_height > 0.0 {
            f64::from(content_height)
        } else {
            f64::from(viewport.height.max(1.0))
        };
        (css_height * scale).ceil().max(1.0) as u32
    } else {
        (f64::from(viewport.height.max(1.0)) * scale)
            .ceil()
            .max(1.0) as u32
    };

    if width == 0 || height == 0 {
        return Err("screenshot dimensions must be non-zero".into());
    }

    let buffer = render_to_buffer::<VelloCpuImageRenderer, _>(
        |scene| {
            scene.fill(
                Fill::NonZero,
                Default::default(),
                Color::WHITE,
                Default::default(),
                &Rect::new(0.0, 0.0, f64::from(width), f64::from(height)),
                Default::default(),
            );
            blitz_paint::paint_scene(scene, doc, scale, width, height, 0, 0);
        },
        width,
        height,
    );

    Ok((buffer, width, height))
}

/// Encode an RGBA8 buffer as PNG.
pub fn encode_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(rgba.len() / 3);
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|error| format!("PNG header failed: {error}"))?;
    writer
        .write_image_data(rgba)
        .map_err(|error| format!("PNG encode failed: {error}"))?;
    writer
        .finish()
        .map_err(|error| format!("PNG finish failed: {error}"))?;
    Ok(out)
}

/// PDF paper and margin options.
#[derive(Debug, Clone, Copy)]
pub struct PdfOptions {
    /// Paper width in millimetres.
    pub width_mm: f32,
    /// Paper height in millimetres.
    pub height_mm: f32,
    /// Uniform margin in millimetres.
    pub margin_mm: f32,
    /// Hard cap on generated pages; protects against a pathologically tall
    /// document exhausting memory.
    pub max_pages: usize,
}

impl Default for PdfOptions {
    fn default() -> Self {
        // A4 portrait with a 10 mm margin.
        Self {
            width_mm: 210.0,
            height_mm: 297.0,
            margin_mm: 10.0,
            max_pages: 100,
        }
    }
}

/// Wrap a full-page PNG in a paginated A4 PDF.
#[cfg(feature = "pdf")]
pub fn png_to_pdf(png: &[u8]) -> Result<Vec<u8>, String> {
    png_to_pdf_with_options(png, PdfOptions::default())
}

/// Wrap a long PNG in a PDF, slicing it into page-sized bands.
///
/// Each band is scaled to the printable width and placed at the top margin of
/// its own page. This keeps text legible and gives consumers a normal page
/// count instead of one arbitrarily tall page.
#[cfg(feature = "pdf")]
pub fn png_to_pdf_with_options(png: &[u8], options: PdfOptions) -> Result<Vec<u8>, String> {
    use printpdf::{Mm, Op, PdfDocument, PdfPage, Pt, RawImage, XObjectTransform};

    let image = image::load_from_memory(png)
        .map_err(|error| format!("PDF image decode failed: {error}"))?
        .to_rgba8();
    let (image_width, image_height) = image.dimensions();
    if image_width == 0 || image_height == 0 {
        return Err("PDF image dimensions must be non-zero".into());
    }

    let content_width_mm = options.width_mm - 2.0 * options.margin_mm;
    let content_height_mm = options.height_mm - 2.0 * options.margin_mm;
    if content_width_mm <= 0.0 || content_height_mm <= 0.0 {
        return Err("PDF margins leave no printable area".into());
    }

    const PT_PER_MM: f32 = 72.0 / 25.4;
    // 96 dpi → the default XObject mapping is 1 px = 0.75 pt.
    let image_width_pt = f64::from(image_width) * 0.75;
    let content_width_pt = f64::from(content_width_mm) * f64::from(PT_PER_MM);
    // Never upscale a small capture; print it at its natural 96 dpi size and
    // centre it within the printable width.
    let scale = (content_width_pt / image_width_pt).min(1.0);
    let offset_x_pt = (content_width_pt - image_width_pt * scale) / 2.0;
    let drawn_height_pt = f64::from(content_height_mm) * f64::from(PT_PER_MM);
    let rows_per_page = (drawn_height_pt / (0.75 * scale)).floor().max(1.0) as u32;
    let page_count = image_height.div_ceil(rows_per_page) as usize;
    if page_count > options.max_pages {
        return Err(format!(
            "PDF would need {page_count} pages, above the {} page limit",
            options.max_pages
        ));
    }

    let mut warnings = Vec::new();
    let mut document = PdfDocument::new("hpx-browser");
    let margin_pt = options.margin_mm * PT_PER_MM;
    for start in (0..image_height).step_by(rows_per_page as usize) {
        let rows = (image_height - start).min(rows_per_page);
        let band = image::imageops::crop_imm(&image, 0, start, image_width, rows).to_image();
        let band_png = encode_png(band.as_raw(), image_width, rows)?;
        let raw = RawImage::decode_from_bytes(&band_png, &mut warnings)
            .map_err(|error| format!("PDF image decode failed: {error}"))?;
        let image_id = document.add_image(&raw);
        let band_height_pt = f64::from(rows) * 0.75 * scale;
        let ops = vec![Op::UseXobject {
            id: image_id,
            transform: XObjectTransform {
                dpi: Some(96.0),
                translate_x: Some(Pt(margin_pt + offset_x_pt as f32)),
                translate_y: Some(Pt(options.height_mm * PT_PER_MM
                    - margin_pt
                    - band_height_pt as f32)),
                scale_x: Some(scale as f32),
                scale_y: Some(scale as f32),
                ..Default::default()
            },
        }];
        document.pages.push(PdfPage::new(
            Mm(options.width_mm),
            Mm(options.height_mm),
            ops,
        ));
    }
    Ok(document.save(&Default::default(), &mut warnings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_encoding_has_the_expected_signature() {
        let rgba = vec![255u8; 4 * 4 * 4];
        let png = encode_png(&rgba, 4, 4).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn crop_rgba_uses_scaled_clip_and_clamps_out_of_bounds() {
        let (width, height) = (4u32, 4u32);
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        let idx = ((width + 1) * 4) as usize;
        rgba[idx..idx + 4].copy_from_slice(&[255, 0, 0, 255]);

        let (out, w, h) = crop_rgba(
            &rgba,
            width,
            height,
            Clip {
                x: 1.0,
                y: 1.0,
                width: 1.0,
                height: 1.0,
            },
            1.0,
        )
        .unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(out, vec![255, 0, 0, 255]);

        // A clip past the page edge still yields a valid one-pixel image.
        let (out, w, h) = crop_rgba(
            &rgba,
            width,
            height,
            Clip {
                x: 99.0,
                y: 99.0,
                width: 1.0,
                height: 1.0,
            },
            1.0,
        )
        .unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(out.len(), 4);
    }

    #[cfg(feature = "pdf")]
    fn tall_png(width: u32, height: u32) -> Vec<u8> {
        let rgba = vec![255u8; (width * height * 4) as usize];
        encode_png(&rgba, width, height).unwrap()
    }

    #[cfg(feature = "pdf")]
    #[test]
    fn pdf_slices_a_tall_image_into_a4_pages() {
        let png = tall_png(100, 3000);
        let pdf = png_to_pdf(&png).unwrap();
        let document = lopdf::Document::load_mem(&pdf).unwrap();
        let pages: Vec<_> = document.get_pages().values().copied().collect();
        // A4 content height is 277 mm; at the fitted scale this is 1166 rows.
        assert_eq!(pages.len(), 3);
        for page_id in pages {
            let dict = document.get_dictionary(page_id).unwrap();
            let media = dict.get(b"MediaBox").unwrap().as_array().unwrap();
            let width = media[2].as_float().unwrap();
            let height = media[3].as_float().unwrap();
            assert!((width - 595.28).abs() < 0.5, "{width}");
            assert!((height - 841.89).abs() < 0.5, "{height}");
        }
    }

    #[cfg(feature = "pdf")]
    #[test]
    fn pdf_rejects_documents_above_the_page_limit() {
        let png = tall_png(100, 3000);
        let options = PdfOptions {
            max_pages: 1,
            ..Default::default()
        };
        let error = png_to_pdf_with_options(&png, options).unwrap_err();
        assert_eq!(error, "PDF would need 3 pages, above the 1 page limit");
    }

    #[cfg(feature = "pdf")]
    #[test]
    fn pdf_rejects_margins_without_printable_area() {
        let png = tall_png(10, 10);
        let options = PdfOptions {
            margin_mm: 150.0,
            ..Default::default()
        };
        let error = png_to_pdf_with_options(&png, options).unwrap_err();
        assert_eq!(error, "PDF margins leave no printable area");
    }
}
