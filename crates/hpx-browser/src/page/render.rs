//! Screenshot and PDF capture helpers.

use super::Page;
use crate::dom::NodeId;
#[cfg(feature = "render")]
use crate::page::PageError;

impl Page {
    /// Bounding client rect of a DOM node, resolved through Stylo/Taffy.
    pub fn node_rect(&mut self, node: NodeId) -> crate::layout::DOMRect {
        let mut engine = crate::layout::LayoutEngine::new(self.viewport);
        engine.get_bounding_rect(&mut self.dom, node)
    }

    /// Render the page to PNG with the pure-Rust paint pipeline.
    #[cfg(feature = "render")]
    pub fn capture_png(&mut self, full_page: bool, scale: f64) -> Result<Vec<u8>, PageError> {
        crate::render::capture_png(self.dom.inner_mut(), self.viewport, full_page, scale)
            .map_err(PageError::Render)
    }

    /// Render the full page, crop `clip`, and encode the result as PNG.
    #[cfg(feature = "render")]
    pub fn capture_png_clipped(
        &mut self,
        scale: f64,
        clip: crate::render::Clip,
    ) -> Result<Vec<u8>, PageError> {
        crate::render::capture_png_clipped(self.dom.inner_mut(), self.viewport, scale, clip)
            .map_err(PageError::Render)
    }

    /// Render the page to JPEG with the pure-Rust paint pipeline.
    #[cfg(feature = "render")]
    pub fn capture_jpeg(
        &mut self,
        full_page: bool,
        scale: f64,
        quality: u8,
    ) -> Result<Vec<u8>, PageError> {
        crate::render::capture_jpeg(
            self.dom.inner_mut(),
            self.viewport,
            full_page,
            scale,
            quality,
        )
        .map_err(PageError::Render)
    }

    /// Render the full page, crop `clip`, and encode the result as JPEG.
    #[cfg(feature = "render")]
    pub fn capture_jpeg_clipped(
        &mut self,
        scale: f64,
        clip: crate::render::Clip,
        quality: u8,
    ) -> Result<Vec<u8>, PageError> {
        crate::render::capture_jpeg_clipped(
            self.dom.inner_mut(),
            self.viewport,
            scale,
            clip,
            quality,
        )
        .map_err(PageError::Render)
    }

    /// Render the page and paginate it into an A4 PDF.
    #[cfg(feature = "pdf")]
    pub fn print_to_pdf(&mut self, full_page: bool, scale: f64) -> Result<Vec<u8>, PageError> {
        self.print_to_pdf_with_options(full_page, scale, crate::render::PdfOptions::default())
    }

    /// Render the page and paginate it with explicit paper options.
    #[cfg(feature = "pdf")]
    pub fn print_to_pdf_with_options(
        &mut self,
        full_page: bool,
        scale: f64,
        options: crate::render::PdfOptions,
    ) -> Result<Vec<u8>, PageError> {
        let png = self.capture_png(full_page, scale)?;
        crate::render::png_to_pdf_with_options(&png, options).map_err(PageError::Render)
    }
}
