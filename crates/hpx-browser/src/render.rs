//! Pure-Rust page rasterisation and PDF wrapping.
//!
//! `blitz-paint` walks the resolved Blitz/Stylo/Taffy document and emits an
//! `anyrender` scene; `anyrender_vello_cpu` rasterises it on the CPU. No Skia
//! or GPU surface is involved, so this path works in a headless container and
//! keeps the `render` feature free of C++ build requirements.

use anyrender::{PaintScene, render_to_buffer};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{BaseDocument, util::Color};
use peniko::{Fill, kurbo::Rect};

use crate::layout::Viewport;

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

/// Render `doc` and encode the result as JPEG at `quality`.
pub fn capture_jpeg(
    doc: &mut BaseDocument,
    viewport: Viewport,
    full_page: bool,
    scale: f64,
    quality: u8,
) -> Result<Vec<u8>, String> {
    let (rgba, width, height) = capture_rgba(doc, viewport, full_page, scale)?;
    let image = image::RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| "screenshot buffer does not match its dimensions".to_string())?;
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .encode_image(&image::DynamicImage::ImageRgba8(image))
        .map_err(|error| format!("JPEG encode failed: {error}"))?;
    Ok(out)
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
    doc.resolve(0.0);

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

/// Wrap a PNG in a single-page PDF whose page has the image's aspect ratio.
#[cfg(feature = "pdf")]
pub fn png_to_pdf(png: &[u8]) -> Result<Vec<u8>, String> {
    use printpdf::{Mm, Op, PdfDocument, PdfPage, RawImage, XObjectTransform};

    let mut warnings = Vec::new();
    let image = RawImage::decode_from_bytes(png, &mut warnings)
        .map_err(|error| format!("PDF image decode failed: {error}"))?;
    let (image_width, image_height) = (image.width, image.height);
    let mut document = PdfDocument::new("hpx-browser");
    let image_id = document.add_image(&image);
    // 96 dpi → 1 CSS px ≈ 0.2646 mm.
    let mm_per_px = 0.264_583_33_f32;
    let page = PdfPage::new(
        Mm(image_width as f32 * mm_per_px),
        Mm(image_height as f32 * mm_per_px),
        vec![Op::UseXobject {
            id: image_id,
            transform: XObjectTransform {
                dpi: Some(96.0),
                ..Default::default()
            },
        }],
    );
    document.pages.push(page);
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
}
