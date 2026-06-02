//! Image loading and terminal graphics protocol management.
//!
//! This is a **leaf module** — it never imports from other mdink modules.
//! The rest of the codebase interacts with images exclusively through
//! `ImageManager`, which owns the `Picker` and `StatefulProtocol` instances.

use std::fs;
use std::path::{Path, PathBuf};

use color_eyre::eyre::{self, eyre};
use image::imageops::FilterType;
use image::ImageReader;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui_image::picker::Picker;
use ratatui_image::protocol::StatefulProtocol;

/// Maximum image file size (10 MB). Prevents OOM during decode.
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

/// Maximum sane font cell width in pixels. Values above this indicate
/// a broken `Picker::from_query_stdio()` result (common under Windows DPI scaling on WSL).
const FONT_WIDTH_MAX: u16 = 50;

/// Maximum sane font cell height in pixels.
const FONT_HEIGHT_MAX: u16 = 100;

/// Default font cell size in pixels (width, height) when no picker is available.
/// Typical terminal fonts are 8px wide × 16px tall. Used by ASCII art rendering
/// to compute natural image dimensions in cell units.
const DEFAULT_FONT_SIZE: (u16, u16) = (8, 16);

/// Character ramp ordered by visual density (fraction of cell filled).
/// Combines braille, block shades, and ASCII into one 18-level gradient.
const DENSITY_RAMP: &[char] = &[
    ' ', '.', '·', '⠂', ':', '⠒', '-', '░', '=', '+', '⠿', '▒', '*', '#', '⣿', '▓', '@', '█',
];

/// Owns the terminal graphics picker and all loaded image protocols.
///
/// Created once at startup, passed to the parser (for loading images)
/// and to the renderer (for drawing them). When `picker` is `None` and
/// `no_images` is false, images are rendered as colored ASCII art.
/// When `no_images` is true, all images degrade to alt-text fallback.
pub struct ImageManager {
    picker: Option<Picker>,
    protocols: Vec<StatefulProtocol>,
    base_path: PathBuf,
    max_width: u16,
    no_images: bool,
    force_ascii: bool,
}

impl ImageManager {
    /// Creates a new `ImageManager`.
    ///
    /// - `base_path`: directory of the markdown file (for resolving relative image paths).
    /// - `picker`: terminal graphics picker, or `None` when terminal lacks graphics.
    /// - `max_width`: terminal width in columns (images are scaled to fit).
    /// - `no_images`: when true, all images degrade to alt-text (user passed `--no-images`).
    /// - `force_ascii`: when true, always use ASCII art instead of native graphics.
    pub fn new(
        base_path: PathBuf,
        picker: Option<Picker>,
        max_width: u16,
        no_images: bool,
        force_ascii: bool,
    ) -> Self {
        Self {
            picker,
            protocols: Vec::new(),
            base_path,
            max_width,
            no_images,
            force_ascii,
        }
    }

    /// Returns true if the terminal supports a graphics protocol (Sixel/Kitty/iTerm2/halfblocks).
    pub fn has_graphics_support(&self) -> bool {
        self.picker.is_some()
    }

    /// Returns true if the user explicitly disabled images via `--no-images`.
    pub fn images_disabled(&self) -> bool {
        self.no_images
    }

    /// Returns true if ASCII art rendering should be preferred over native graphics.
    pub fn prefer_ascii(&self) -> bool {
        self.force_ascii
    }

    /// Returns the base directory used for resolving relative image paths.
    pub fn base_path(&self) -> &Path {
        &self.base_path
    }

    /// Updates the maximum width (e.g. after terminal resize or refresh).
    pub fn update_max_width(&mut self, width: u16) {
        self.max_width = width;
    }

    /// Returns the font cell size in pixels (width, height).
    ///
    /// Uses the picker's detected font size when available, otherwise falls
    /// back to `DEFAULT_FONT_SIZE`. Used by ASCII art rendering to compute
    /// natural image dimensions in cell units.
    fn font_size(&self) -> (u16, u16) {
        self.picker
            .as_ref()
            .map(|p| p.font_size())
            .unwrap_or(DEFAULT_FONT_SIZE)
    }

    /// Clears all loaded protocols so indices start fresh on re-parse.
    ///
    /// Must be called before re-parsing to avoid unbounded growth of the
    /// protocols vec (each `load_image` call pushes a new entry).
    pub fn clear_protocols(&mut self) {
        self.protocols.clear();
    }

    /// Loads an image and returns its protocol index and cell dimensions.
    ///
    /// The image is decoded, scaled to fit `max_width` columns (maintaining
    /// aspect ratio), and a `StatefulProtocol` is created for terminal rendering.
    ///
    /// Returns `(protocol_index, width_cells, height_cells)` on success.
    /// Returns `Err` if the image can't be loaded, is too large, or there
    /// is no graphics support.
    pub fn load_image(&mut self, src: &str) -> eyre::Result<(usize, u16, u16)> {
        let picker = self.picker.as_ref().ok_or_else(|| eyre!("no graphics support"))?;

        // Reject if the picker's font size is outside a sane range. DPI scaling
        // on WSL can cause wildly inaccurate values that amplify image dimensions.
        let (fw, fh) = picker.font_size();
        if fw == 0 || fh == 0 || fw > FONT_WIDTH_MAX || fh > FONT_HEIGHT_MAX {
            return Err(eyre!(
                "detected font size {}x{} outside safe range; use --ascii-images",
                fw, fh
            ));
        }

        let path = self.base_path.join(src);

        // Size guard: reject images that could OOM during decode.
        let file_size = fs::metadata(&path)
            .map_err(|e| eyre!("cannot read image '{}': {}", path.display(), e))?
            .len();
        if file_size > MAX_IMAGE_BYTES {
            return Err(eyre!(
                "image '{}' too large ({} bytes; limit is {} bytes)",
                path.display(),
                file_size,
                MAX_IMAGE_BYTES
            ));
        }

        let dyn_img = ImageReader::open(&path)
            .map_err(|e| eyre!("cannot open image '{}': {}", path.display(), e))?
            .with_guessed_format()
            .map_err(|e| eyre!("cannot detect format for '{}': {}", path.display(), e))?
            .decode()
            .map_err(|e| eyre!("cannot decode image '{}': {}", path.display(), e))?;

        // Compute cell dimensions from pixel dimensions and font size.
        let (px_w, px_h) = (dyn_img.width(), dyn_img.height());
        let (font_w, font_h) = picker.font_size();
        let font_w = font_w.max(1) as u32;
        let font_h = font_h.max(1) as u32;

        // Compute cell counts in u32 and clamp BEFORE casting to u16. Casting a
        // very wide image's cell count straight to u16 wraps (e.g. 65600 -> 64),
        // which can slip past the max_width clamp and hand an unscaled bitmap to
        // the protocol. (load_ascii_image stays in u32 for the same reason.)
        let mut w_cells_u32 = px_w.div_ceil(font_w);
        let mut h_cells_u32 = px_h.div_ceil(font_h);

        // Scale down to fit terminal width, maintaining aspect ratio.
        let max_w = self.max_width.max(1) as u32;
        if w_cells_u32 > max_w {
            let scale = max_w as f64 / w_cells_u32 as f64;
            w_cells_u32 = max_w;
            h_cells_u32 = (h_cells_u32 as f64 * scale).ceil() as u32;
        }

        let w_cells = w_cells_u32.clamp(1, u16::MAX as u32) as u16;
        let mut h_cells = h_cells_u32.clamp(1, u16::MAX as u32) as u16;
        // Cap height to prevent extreme vertical allocation from wrong font_size.
        let max_h = self.max_width.saturating_mul(2).max(1);
        h_cells = h_cells.min(max_h);

        let protocol = picker.new_resize_protocol(dyn_img);
        let index = self.protocols.len();
        self.protocols.push(protocol);

        Ok((index, w_cells, h_cells))
    }

    /// Loads an image and converts it to colored ASCII art lines.
    ///
    /// Each pixel is mapped to a density character colored with its RGB value.
    /// The image is sized using font metrics (pixel dimensions ÷ font cell size)
    /// to match its natural size in terminal cells, then scaled down only if it
    /// exceeds `max_width`.
    ///
    /// Returns `Vec<Line<'static>>` on success, one `Line` per row of the image.
    pub fn load_ascii_image(&self, src: &str) -> eyre::Result<Vec<Line<'static>>> {
        let path = self.base_path.join(src);

        let file_size = fs::metadata(&path)
            .map_err(|e| eyre!("cannot read image '{}': {}", path.display(), e))?
            .len();
        if file_size > MAX_IMAGE_BYTES {
            return Err(eyre!(
                "image '{}' too large ({} bytes; limit is {} bytes)",
                path.display(),
                file_size,
                MAX_IMAGE_BYTES
            ));
        }

        let dyn_img = ImageReader::open(&path)
            .map_err(|e| eyre!("cannot open image '{}': {}", path.display(), e))?
            .with_guessed_format()
            .map_err(|e| eyre!("cannot detect format for '{}': {}", path.display(), e))?
            .decode()
            .map_err(|e| eyre!("cannot decode image '{}': {}", path.display(), e))?;

        // Compute natural cell dimensions from pixel size and font metrics.
        let (px_w, px_h) = (dyn_img.width(), dyn_img.height());
        let (font_w, font_h) = self.font_size();
        let font_w = font_w.max(1) as u32;
        let font_h = font_h.max(1) as u32;

        let mut w = px_w.div_ceil(font_w);
        let mut h = px_h.div_ceil(font_h);

        // Scale down to fit terminal width, maintaining aspect ratio.
        let max_w = self.max_width.max(1) as u32;
        if w > max_w && w > 0 {
            let scale = max_w as f64 / w as f64;
            w = max_w;
            h = (h as f64 * scale).ceil() as u32;
        }
        let w = w.max(1);
        // Cap height (mirrors load_image) so a very tall image cannot allocate
        // an enormous line/span vector.
        let max_h = (self.max_width.max(1) as u32).saturating_mul(2);
        let h = h.max(1).min(max_h);

        let rgb = dyn_img.resize_exact(w, h, FilterType::Triangle).to_rgb8();

        let ramp_len = DENSITY_RAMP.len();
        let mut lines = Vec::with_capacity(h as usize);
        for y in 0..h {
            let mut spans = Vec::with_capacity(w as usize);
            for x in 0..w {
                let pixel = rgb.get_pixel(x, y);
                let [r, g, b] = pixel.0;
                let luminance = 0.299 * r as f64 + 0.587 * g as f64 + 0.114 * b as f64;
                // Gamma-expand before ramp lookup. A linear luma→index mapping causes
                // mid-tones to select sparse characters whose black background bleed
                // darkens the image; raising to 1/2.2 biases toward denser characters
                // and recovers perceived brightness.
                let idx = ((luminance / 255.0).powf(1.0 / 2.2) * (ramp_len - 1) as f64).round()
                    as usize;
                let ch = DENSITY_RAMP[idx.min(ramp_len - 1)];
                spans.push(Span::styled(
                    ch.to_string(),
                    Style::default().fg(Color::Rgb(r, g, b)),
                ));
            }
            lines.push(Line::from(spans));
        }

        Ok(lines)
    }

    /// Returns a mutable reference to a protocol by index.
    ///
    /// Used by the renderer at draw time. `StatefulProtocol` needs `&mut`
    /// because it lazily encodes the image on first render.
    pub fn get_protocol(&mut self, index: usize) -> &mut StatefulProtocol {
        &mut self.protocols[index]
    }
}

#[cfg(test)]
mod tests;
