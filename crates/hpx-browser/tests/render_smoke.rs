//! Deterministic render smoke tests for the pure-Rust paint path.
//!
//! These are not pixel-golden tests; they catch the common regression where a
//! layout/CSS change turns every screenshot blank.

#![cfg(feature = "render")]
#![allow(
    clippy::allow_attributes,
    clippy::expect_used,
    clippy::unwrap_used,
    missing_docs,
    unfulfilled_lint_expectations
)]

use hpx_browser::page::Page;

fn decode_rgba(png: &[u8]) -> (u32, u32, Vec<u8>) {
    let decoder = png::Decoder::new(std::io::Cursor::new(png));
    let mut reader = decoder.read_info().unwrap();
    let mut buffer = vec![0; reader.output_buffer_size().expect("png buffer size")];
    let info = reader.next_frame(&mut buffer).unwrap();
    buffer.truncate(info.buffer_size());
    (info.width, info.height, buffer)
}

fn non_white_pixels(rgba: &[u8]) -> usize {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] < 245 || pixel[1] < 245 || pixel[2] < 245)
        .count()
}

#[tokio::test]
async fn solid_block_is_painted() {
    let mut page = Page::from_html(
        "<html><body style='margin:0'><div style='width:200px;height:100px;background:#3366cc'></div></body></html>",
        false,
    )
    .await
    .unwrap();
    page.set_viewport(320.0, 240.0, 1.0);
    let png = page.capture_png(false, 1.0).unwrap();
    let (width, height, rgba) = decode_rgba(&png);
    assert_eq!((width, height), (320, 240));
    assert!(
        non_white_pixels(&rgba) > 1000,
        "expected the blue block to cover pixels, got {}",
        non_white_pixels(&rgba)
    );
}

#[tokio::test]
async fn flex_and_text_are_not_blank() {
    let mut page = Page::from_html(
        "<html><body><div style='display:flex;gap:8px'>\
           <div style='width:80px;height:40px;background:#cc3333'></div>\
           <div style='width:80px;height:40px;background:#33cc33'></div>\
         </div><p>visible text</p></body></html>",
        false,
    )
    .await
    .unwrap();
    page.set_viewport(400.0, 300.0, 1.0);
    let png = page.capture_png(false, 1.0).unwrap();
    let (_, _, rgba) = decode_rgba(&png);
    assert!(
        non_white_pixels(&rgba) > 1000,
        "flex/text fixture rendered blank"
    );
}

#[tokio::test]
async fn full_page_capture_is_taller_than_the_viewport() {
    let mut page = Page::from_html(
        "<html><body style='margin:0'><div style='height:900px;background:#eeeeee'></div></body></html>",
        false,
    )
    .await
    .unwrap();
    page.set_viewport(320.0, 200.0, 1.0);
    let png = page.capture_png(true, 1.0).unwrap();
    let (_, height, _) = decode_rgba(&png);
    assert!(height > 200, "full-page height was {height}");
}
