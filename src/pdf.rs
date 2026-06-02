//! PDF export: text-mode PDF that resembles terminal markdown output.
//!
//! Uses krilla (built on pdf-writer) for PDF generation. Embeds the
//! terminal's configured monospace font (Regular/Bold/Italic/BoldItalic),
//! matching the font slot strategy used for terminal rendering.
//! Falls back to fc-match when no font override is specified.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use krilla::color::rgb;
use krilla::text::Font as KrillaFont;
use krilla::geom::{Point, Size, Transform};
use krilla::image::Image as KrillaImage;
use krilla::page::PageSettings;
use krilla::paint::Fill;
use krilla::text::TextDirection;
use krilla::Document;
use ratatui::style::{Color as RatatuiColor, Modifier};
use unicode_width::UnicodeWidthStr;

use crate::font_detect::{self, ResolvedFonts};
use crate::layout::{DocumentLine, EmbeddedImage, PreRenderedDocument};

/// Font size in points for the monospace output.
const FONT_SIZE_PT: f32 = 9.0;

/// Line height in mm (kept for readability; converted to points below).
const LINE_HEIGHT_MM: f32 = 4.0;

/// Conversion factor: mm → PDF points (1pt = 1/72 inch).
const MM_TO_PT: f32 = 72.0 / 25.4;

/// Line height in PDF points.
const LINE_HEIGHT_PT: f32 = LINE_HEIGHT_MM * MM_TO_PT;

/// Page dimensions: A4 portrait in PDF points.
const PAGE_WIDTH_PT: f32 = 210.0 * MM_TO_PT;
const PAGE_HEIGHT_PT: f32 = 297.0 * MM_TO_PT;

/// Margins in PDF points.
const MARGIN_LEFT_PT: f32 = 25.0 * MM_TO_PT;
const MARGIN_RIGHT_PT: f32 = 25.0 * MM_TO_PT;
const MARGIN_TOP_PT: f32 = 20.0 * MM_TO_PT;
const MARGIN_BOTTOM_PT: f32 = 20.0 * MM_TO_PT;

/// Usable width in PDF points (page minus left and right margins).
const USABLE_WIDTH_PT: f32 = PAGE_WIDTH_PT - MARGIN_LEFT_PT - MARGIN_RIGHT_PT;

/// Usable height in PDF points (page minus top and bottom margins).
const USABLE_HEIGHT_PT: f32 = PAGE_HEIGHT_PT - MARGIN_TOP_PT - MARGIN_BOTTOM_PT;

/// Courier's em-width ratio (600/1000), used as fallback when font metrics
/// cannot be read.
const COURIER_EM_RATIO: f32 = 0.6;

/// Character width in PDF points for a given em-width ratio at the configured font size.
fn char_width_pt(ratio: f32) -> f32 {
    ratio * FONT_SIZE_PT
}

/// Number of monospace columns that fit within the printable area for a given ratio.
fn usable_columns_for_ratio(ratio: f32) -> u16 {
    let mut cw = char_width_pt(ratio);
    // Guard against a font reporting a zero/garbage advance: a zero or
    // non-finite char width divides to inf/NaN and saturating-casts to 65535
    // columns (and a 65535-char rule line). Fall back to Courier's ratio and
    // clamp to a sane maximum.
    if !cw.is_finite() || cw <= 0.0 {
        cw = char_width_pt(COURIER_EM_RATIO);
    }
    ((USABLE_WIDTH_PT / cw) as u16).clamp(1, 4096)
}

/// Number of monospace columns for PDF layout, based on the regular font's width.
///
/// Uses the regular font's glyph metrics when available, falling back to Courier's
/// 0.6 ratio. The regular font determines column count because body text dominates
/// the layout and `textwrap` wraps by character count.
pub fn usable_columns(fonts: Option<&ResolvedFonts>) -> u16 {
    let ratio = fonts
        .and_then(|f| font_detect::monospace_width_ratio(&f.regular))
        .unwrap_or(COURIER_EM_RATIO);
    usable_columns_for_ratio(ratio)
}

/// Four krilla font references used during PDF rendering, each with its own char width.
struct FontSet {
    regular: KrillaFont,
    bold: KrillaFont,
    italic: KrillaFont,
    bold_italic: KrillaFont,
    char_width_regular: f32,
    char_width_bold: f32,
    char_width_italic: f32,
    char_width_bold_italic: f32,
}

/// Loads external TTF fonts into krilla Font objects.
///
/// Computes per-slot character widths from each font file's actual glyph metrics.
/// Missing variants fall back to the regular font (both ref and width).
/// Returns `None` if the regular font cannot be loaded.
fn load_fonts(fonts: &ResolvedFonts) -> Option<FontSet> {
    let regular_data = std::fs::read(&fonts.regular).ok()?;
    let regular = KrillaFont::new(regular_data.into(), 0)?;
    let regular_ratio = font_detect::monospace_width_ratio(&fonts.regular)
        .unwrap_or(COURIER_EM_RATIO);

    let (bold, bold_ratio) = load_variant(&fonts.bold, &regular, regular_ratio);
    let (italic, italic_ratio) = load_variant(&fonts.italic, &regular, regular_ratio);
    let (bold_italic, bi_ratio) = load_variant(&fonts.bold_italic, &regular, regular_ratio);

    Some(FontSet {
        regular,
        bold,
        italic,
        bold_italic,
        char_width_regular: char_width_pt(regular_ratio),
        char_width_bold: char_width_pt(bold_ratio),
        char_width_italic: char_width_pt(italic_ratio),
        char_width_bold_italic: char_width_pt(bi_ratio),
    })
}

/// Loads a single font variant, returning the font and its width ratio.
/// Falls back to the regular font and ratio if the variant is missing or fails to load.
fn load_variant(
    path: &Option<PathBuf>,
    fallback: &KrillaFont,
    fallback_ratio: f32,
) -> (KrillaFont, f32) {
    match path {
        Some(p) => {
            let font = std::fs::read(p)
                .ok()
                .and_then(|d| KrillaFont::new(d.into(), 0));
            match font {
                Some(f) => {
                    let ratio = font_detect::monospace_width_ratio(p)
                        .unwrap_or(fallback_ratio);
                    (f, ratio)
                }
                None => (fallback.clone(), fallback_ratio),
            }
        }
        None => (fallback.clone(), fallback_ratio),
    }
}

/// Loads a fallback monospace font via `fc-match` when no TTF files are provided.
///
/// All four font slots use the same font (no bold/italic distinction).
/// Returns an error with a clear message if no monospace font can be found.
fn load_fallback_fonts() -> Result<FontSet, PdfError> {
    let output = std::process::Command::new("fc-match")
        .args(["monospace", "--format=%{file}"])
        .output()
        .map_err(|e| PdfError::Pdf(format!(
            "No fonts provided and fc-match not available: {e}. Use --pdf-font to specify a font."
        )))?;

    if !output.status.success() {
        return Err(PdfError::Pdf(
            "No monospace font found. Use --pdf-font to specify one.".into(),
        ));
    }

    let path_str = String::from_utf8_lossy(&output.stdout);
    let path = PathBuf::from(path_str.trim());

    let data = std::fs::read(&path)
        .map_err(|e| PdfError::Io(format!("Failed to read font {}: {e}", path.display())))?;

    let font = KrillaFont::new(data.into(), 0)
        .ok_or_else(|| PdfError::Pdf(format!("Failed to parse font {}", path.display())))?;

    let ratio = font_detect::monospace_width_ratio(&path).unwrap_or(COURIER_EM_RATIO);
    let cw = char_width_pt(ratio);

    Ok(FontSet {
        regular: font.clone(),
        bold: font.clone(),
        italic: font.clone(),
        bold_italic: font,
        char_width_regular: cw,
        char_width_bold: cw,
        char_width_italic: cw,
        char_width_bold_italic: cw,
    })
}

/// Selects the appropriate font and character width for a given set of style modifiers.
fn pick_font(fonts: &FontSet, mods: Modifier) -> (&KrillaFont, f32) {
    let is_bold = mods.contains(Modifier::BOLD);
    let is_italic = mods.contains(Modifier::ITALIC);
    match (is_bold, is_italic) {
        (true, true) => (&fonts.bold_italic, fonts.char_width_bold_italic),
        (true, false) => (&fonts.bold, fonts.char_width_bold),
        (false, true) => (&fonts.italic, fonts.char_width_italic),
        (false, false) => (&fonts.regular, fonts.char_width_regular),
    }
}

/// Strips OSC 8 hyperlink escape sequences from text.
///
/// Layout embeds `ESC ] 8 ; ; URL ST text ESC ] 8 ; ; ST` for terminal
/// clickable links. PDF rendering must strip these — they are invisible
/// in terminals but would be rendered as literal characters in the PDF.
fn strip_osc8(s: &str) -> String {
    if !s.contains("\x1b]8") {
        return s.to_string();
    }
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Check for `]8;`
            if chars.peek() == Some(&']') {
                chars.next(); // consume `]`
                if chars.peek() == Some(&'8') {
                    chars.next(); // consume `8`
                    // Skip until ST (String Terminator: ESC \ or BEL).
                    for c2 in chars.by_ref() {
                        if c2 == '\x1b' {
                            // ESC \ is the ST — consume the backslash and stop.
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                        if c2 == '\x07' {
                            break; // BEL as ST
                        }
                    }
                    continue;
                }
                // Not OSC 8 — emit what we consumed.
                result.push('\x1b');
                result.push(']');
            } else {
                result.push(c);
            }
        } else {
            result.push(c);
        }
    }
    result
}

/// Converts an ANSI 256-color index to (R, G, B).
///
/// - 0–15: standard ANSI colors (hardcoded to match xterm defaults)
/// - 16–231: 6×6×6 color cube
/// - 232–255: grayscale ramp
fn ansi256_to_rgb(idx: u8) -> (u8, u8, u8) {
    // Standard 16 ANSI colors (xterm defaults).
    #[rustfmt::skip]
    const ANSI16: [(u8, u8, u8); 16] = [
        (  0,   0,   0), // 0  black
        (205,   0,   0), // 1  red
        (  0, 205,   0), // 2  green
        (205, 205,   0), // 3  yellow
        (  0,   0, 238), // 4  blue
        (205,   0, 205), // 5  magenta
        (  0, 205, 205), // 6  cyan
        (229, 229, 229), // 7  white
        (127, 127, 127), // 8  bright black (gray)
        (255,   0,   0), // 9  bright red
        (  0, 255,   0), // 10 bright green
        (255, 255,   0), // 11 bright yellow
        ( 92,  92, 255), // 12 bright blue
        (255,   0, 255), // 13 bright magenta
        (  0, 255, 255), // 14 bright cyan
        (255, 255, 255), // 15 bright white
    ];

    match idx {
        0..=15 => ANSI16[idx as usize],
        16..=231 => {
            // 6×6×6 color cube: index = 16 + 36*r + 6*g + b, each 0–5.
            let i = idx - 16;
            let ri = i / 36;
            let gi = (i % 36) / 6;
            let bi = i % 6;
            let to_val = |c: u8| if c == 0 { 0 } else { 55 + 40 * c };
            (to_val(ri), to_val(gi), to_val(bi))
        }
        232..=255 => {
            // Grayscale ramp: 24 shades from dark (8) to light (238).
            let v = 8 + 10 * (idx - 232);
            (v, v, v)
        }
    }
}

/// Converts a ratatui foreground color to (R, G, B) bytes.
///
/// Returns black for `Reset`, `None`-equivalent, or unknown color variants.
/// Handles all ratatui `Color` variants: RGB, indexed (256-color),
/// and the 16 named ANSI colors.
fn ratatui_color_to_rgb(color: RatatuiColor) -> (u8, u8, u8) {
    match color {
        RatatuiColor::Rgb(r, g, b) => (r, g, b),
        RatatuiColor::Indexed(idx) => ansi256_to_rgb(idx),
        RatatuiColor::Black => (0, 0, 0),
        RatatuiColor::Red => (205, 0, 0),
        RatatuiColor::Green => (0, 205, 0),
        RatatuiColor::Yellow => (205, 205, 0),
        RatatuiColor::Blue => (0, 0, 238),
        RatatuiColor::Magenta => (205, 0, 205),
        RatatuiColor::Cyan => (0, 205, 205),
        RatatuiColor::White => (255, 255, 255),
        RatatuiColor::DarkGray => (127, 127, 127),
        RatatuiColor::LightRed => (255, 0, 0),
        RatatuiColor::LightGreen => (0, 255, 0),
        RatatuiColor::LightYellow => (255, 255, 0),
        RatatuiColor::LightBlue => (92, 92, 255),
        RatatuiColor::LightMagenta => (255, 0, 255),
        RatatuiColor::LightCyan => (0, 255, 255),
        RatatuiColor::Gray => (229, 229, 229),
        _ => (0, 0, 0), // Reset, default → black
    }
}

/// Converts a ratatui foreground color to a krilla `Fill`.
fn ratatui_fg_to_krilla_fill(color: RatatuiColor) -> Fill {
    let (r, g, b) = ratatui_color_to_rgb(color);
    Fill {
        paint: rgb::Color::new(r, g, b).into(),
        ..Fill::default()
    }
}

/// Renders a single line of styled text onto the PDF surface.
///
/// Walks each span, selecting the correct font slot based on bold/italic modifiers,
/// and advances the x cursor by character count × character width.
fn render_text_line(
    surface: &mut krilla::surface::Surface,
    line: &ratatui::text::Line,
    fonts: &FontSet,
    y: f32,
) {
    let mut x = MARGIN_LEFT_PT;
    let mut last_fg: Option<RatatuiColor> = None;

    for span in &line.spans {
        let raw = span.content.to_string();
        let text = strip_osc8(&raw);
        if text.is_empty() {
            continue;
        }

        // Set foreground color, avoiding redundant state changes.
        let fg = span.style.fg.unwrap_or(RatatuiColor::Reset);
        if last_fg != Some(fg) {
            surface.set_fill(Some(ratatui_fg_to_krilla_fill(fg)));
            last_fg = Some(fg);
        }

        let (font, cw) = pick_font(fonts, span.style.add_modifier);
        surface.draw_text(
            Point::from_xy(x, y),
            font.clone(),
            FONT_SIZE_PT,
            &text,
            false,
            TextDirection::Auto,
        );
        // Advance by DISPLAY width, not scalar count, so wide (CJK/emoji) glyphs
        // advance two columns and combining marks zero — matching the terminal
        // layout model (which wraps lines by UnicodeWidthStr width).
        x += text.width() as f32 * cw;
    }

    // Reset to black so non-colored lines default to black text.
    if last_fg.is_some() {
        surface.set_fill(Some(Fill::default()));
    }
}

/// Loads and scales an original image to fit the usable page area.
///
/// Tries PNG then JPEG. Scales (at 300 DPI) to fit within BOTH the usable page
/// width and height, preserving aspect ratio and never upscaling. Does not draw
/// — returns the krilla image, its target size, and the vertical space it will
/// consume so the caller can page-break before placing it. Returns `None` if
/// the image cannot be loaded/decoded (caller should fall back to text).
fn scale_image(path: &Path) -> Option<(KrillaImage, Size, f32)> {
    let bytes = std::fs::read(path).ok()?;
    let data: Arc<Vec<u8>> = Arc::new(bytes);
    let image = KrillaImage::from_png(Arc::clone(&data).into(), true)
        .or_else(|_| KrillaImage::from_jpeg(data.into(), true))
        .ok()?;

    let (px_w, px_h) = image.size();
    if px_w == 0 || px_h == 0 {
        return None;
    }

    // Natural size at 300 DPI, then scale to fit within usable width AND height,
    // preserving aspect ratio and never upscaling (scale capped at 1.0).
    let natural_w_pt = px_w as f32 * 72.0 / 300.0;
    let natural_h_pt = px_h as f32 * 72.0 / 300.0;
    let scale = (USABLE_WIDTH_PT / natural_w_pt)
        .min(USABLE_HEIGHT_PT / natural_h_pt)
        .min(1.0);
    let target_w_pt = natural_w_pt * scale;
    let target_h_pt = natural_h_pt * scale;

    let size = Size::from_wh(target_w_pt, target_h_pt)?;
    Some((image, size, target_h_pt))
}

/// Exports the pre-rendered document as a PDF file.
///
/// When `fonts` is `Some`, embeds the specified TTF files and computes
/// per-slot character widths from each font's glyph metrics.
/// Falls back to fc-match if font loading fails.
///
/// Images with a `source_path` in `doc.images` are embedded as native
/// PNG/JPG instead of ASCII art text.
pub fn export_pdf(
    doc: &PreRenderedDocument,
    path: &Path,
    fonts: Option<&ResolvedFonts>,
) -> Result<(), PdfError> {
    let font_set = match fonts {
        Some(f) => match load_fonts(f) {
            Some(fs) => fs,
            None => {
                eprintln!(
                    "mdink: warning: could not load PDF font '{}'; using system monospace fallback",
                    f.regular.display()
                );
                load_fallback_fonts()?
            }
        },
        None => load_fallback_fonts()?,
    };

    let page_settings = PageSettings::from_wh(PAGE_WIDTH_PT, PAGE_HEIGHT_PT)
        .ok_or_else(|| PdfError::Pdf("invalid page dimensions".into()))?;

    let cols = (USABLE_WIDTH_PT / font_set.char_width_regular) as u16;
    let rule_text = "\u{2500}".repeat(cols as usize);

    // Build a lookup from line index → embedded image metadata.
    let image_starts: HashMap<usize, &EmbeddedImage> =
        doc.images.iter().map(|img| (img.start_line, img)).collect();
    let mut skip_until: usize = 0;

    let mut pdf_doc = Document::new();
    let mut y = MARGIN_TOP_PT;

    // Start first page. Surface borrows Page, Page borrows Document.
    // Drop order: surface first, then page.
    let mut page = pdf_doc.start_page_with(page_settings.clone());
    let mut surface = page.surface();

    for (line_idx, line) in doc.lines.iter().enumerate() {
        // Skip lines covered by an already-embedded image.
        if line_idx < skip_until {
            continue;
        }

        // Page break: krilla uses Y-down, so y increases. Break when y
        // exceeds the bottom margin.
        if y > PAGE_HEIGHT_PT - MARGIN_BOTTOM_PT {
            // Must drop in order: surface first (borrows page), then page.
            surface.finish();
            page.finish();
            page = pdf_doc.start_page_with(page_settings.clone());
            surface = page.surface();
            y = MARGIN_TOP_PT;
        }

        // Image embedding: check if this line starts an embedded image.
        if let Some(img) = image_starts.get(&line_idx) {
            match scale_image(&img.path) {
                Some((image, size, height_pt)) => {
                    // Page-break before drawing if the image would overflow the
                    // bottom margin and we are not already at the top of a page.
                    // (scale_image caps height to the usable page, so at the top
                    // it always fits.)
                    if y + height_pt > PAGE_HEIGHT_PT - MARGIN_BOTTOM_PT && y > MARGIN_TOP_PT {
                        surface.finish();
                        page.finish();
                        page = pdf_doc.start_page_with(page_settings.clone());
                        surface = page.surface();
                        y = MARGIN_TOP_PT;
                    }
                    // push/pop MUST stay balanced — no early return between them.
                    surface.push_transform(&Transform::from_translate(MARGIN_LEFT_PT, y));
                    surface.draw_image(image, size);
                    surface.pop();
                    y += height_pt;
                    skip_until = line_idx + img.height_lines;
                    continue;
                }
                None => {
                    eprintln!(
                        "mdink: warning: could not embed image '{}' in PDF; rendering as text",
                        img.path.display()
                    );
                    // Fall through to ASCII art / text rendering for this line.
                }
            }
        }

        match line {
            DocumentLine::Text(l) | DocumentLine::Code(l) | DocumentLine::AsciiArt(l) => {
                render_text_line(&mut surface, l, &font_set, y);
                y += LINE_HEIGHT_PT;
            }
            DocumentLine::Empty => {
                y += LINE_HEIGHT_PT;
            }
            DocumentLine::Rule => {
                surface.draw_text(
                    Point::from_xy(MARGIN_LEFT_PT, y),
                    font_set.regular.clone(),
                    FONT_SIZE_PT,
                    &rule_text,
                    false,
                    TextDirection::Auto,
                );
                y += LINE_HEIGHT_PT;
            }
            DocumentLine::ImageStart { .. } | DocumentLine::ImageContinuation => {}
        }
    }

    // Finish last page.
    surface.finish();
    page.finish();

    let pdf_bytes = pdf_doc.finish().map_err(|e| PdfError::Pdf(format!("{e:?}")))?;
    std::fs::write(path, pdf_bytes).map_err(|e| PdfError::Io(e.to_string()))?;

    Ok(())
}

/// Errors that can occur during PDF export.
#[derive(Debug)]
pub enum PdfError {
    Io(String),
    Pdf(String),
}

impl std::fmt::Display for PdfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PdfError::Io(msg) => write!(f, "I/O error: {msg}"),
            PdfError::Pdf(msg) => write!(f, "PDF error: {msg}"),
        }
    }
}

impl std::error::Error for PdfError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::font_detect;
    use ratatui::style::Style;
    use ratatui::text::{Line, Span};
    use std::process::Command;

    /// Wraps document lines into a minimal `PreRenderedDocument` for testing.
    fn test_doc(lines: Vec<DocumentLine>) -> PreRenderedDocument {
        let total_height = lines.len();
        PreRenderedDocument {
            lines,
            total_height,
            headings: vec![],
            images: vec![],
        }
    }

    /// Build minimal document lines exercising all 4 font slots.
    fn four_slot_lines() -> Vec<DocumentLine> {
        vec![
            // Normal slot
            DocumentLine::Text(Line::from(Span::styled(
                "normal text",
                Style::default(),
            ))),
            // Bold slot
            DocumentLine::Text(Line::from(Span::styled(
                "bold text",
                Style::default().add_modifier(Modifier::BOLD),
            ))),
            // Italic slot
            DocumentLine::Text(Line::from(Span::styled(
                "italic text",
                Style::default().add_modifier(Modifier::ITALIC),
            ))),
            // Bold+Italic slot
            DocumentLine::Text(Line::from(Span::styled(
                "bold italic text",
                Style::default().add_modifier(Modifier::BOLD | Modifier::ITALIC),
            ))),
        ]
    }

    #[test]
    fn test_export_pdf_fallback_font() {
        // Skip if fc-match unavailable (no fontconfig).
        if Command::new("fc-match").arg("--version").output().is_err() {
            return;
        }

        let doc = test_doc(four_slot_lines());
        let path = std::env::temp_dir().join("mdink_test_fallback.pdf");
        let result = export_pdf(&doc, &path, None);
        assert!(result.is_ok(), "Fallback font export failed: {result:?}");

        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.starts_with(b"%PDF"),
            "Output should be a valid PDF file"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_export_pdf_with_embedded_fonts() {
        // Skip if fc-match unavailable.
        if Command::new("fc-match").arg("--version").output().is_err() {
            return;
        }

        let resolved = font_detect::detect_and_resolve(Some("DejaVu Sans Mono"));
        let Some(resolved) = resolved else {
            return; // font not installed, skip
        };

        let doc = test_doc(four_slot_lines());
        let path = std::env::temp_dir().join("mdink_test_dejavu.pdf");
        let result = export_pdf(&doc, &path, Some(&resolved));
        assert!(result.is_ok(), "Embedded font export failed: {result:?}");

        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.starts_with(b"%PDF"),
            "Output should be a valid PDF file"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_export_pdf_four_distinct_fonts() {
        // Tests PDF export with 4 different font families (one per slot).
        if Command::new("fc-match").arg("--version").output().is_err() {
            return;
        }

        let fonts = font_detect::TerminalFonts {
            normal: "JetBrains Mono".to_string(),
            bold: Some("Iosevka".to_string()),
            italic: Some("Victor Mono".to_string()),
            bold_italic: Some("Fira Code".to_string()),
        };
        let resolved = font_detect::resolve_font_family_pub(&fonts);
        let Some(resolved) = resolved else {
            return; // fonts not installed, skip
        };

        let doc = test_doc(four_slot_lines());
        let path = std::env::temp_dir().join("mdink_test_four_fonts.pdf");
        let result = export_pdf(&doc, &path, Some(&resolved));
        assert!(result.is_ok(), "Four-font export failed: {result:?}");

        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.starts_with(b"%PDF"),
            "Output should be a valid PDF file"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_strip_osc8_basic() {
        // No sequences (plain text passthrough).
        assert_eq!(strip_osc8("plain text"), "plain text");

        // Single link.
        let input = "\x1b]8;;https://example.com\x1b\\hyperlinks\x1b]8;;\x1b\\";
        assert_eq!(strip_osc8(input), "hyperlinks");

        // OSC 8 open+close with no visible text → empty result.
        let input = "\x1b]8;;https://x.com\x1b\\\x1b]8;;\x1b\\";
        assert_eq!(strip_osc8(input), "");
    }

    #[test]
    fn test_strip_osc8_complex() {
        // Mixed: text before and after link.
        let input = "before \x1b]8;;https://x.com\x1b\\link\x1b]8;;\x1b\\ after";
        assert_eq!(strip_osc8(input), "before link after");

        // Multiple links in one string.
        let input = "\x1b]8;;https://github.com\x1b\\GitHub\x1b]8;;\x1b\\ and \x1b]8;;https://crates.io\x1b\\crates.io\x1b]8;;\x1b\\ and \x1b]8;;https://docs.rs\x1b\\docs.rs\x1b]8;;\x1b\\";
        assert_eq!(strip_osc8(input), "GitHub and crates.io and docs.rs");

        // Link containing bold text: open-link, bold-text, close-link.
        let input = "\x1b]8;;https://example.com/release\x1b\\Important\x1b]8;;\x1b\\\x1b]8;;https://example.com/release\x1b\\ release notes\x1b]8;;\x1b\\";
        assert_eq!(strip_osc8(input), "Important release notes");

        // Bare URL as visible text.
        let input = "\x1b]8;;https://example.com\x1b\\https://example.com\x1b]8;;\x1b\\";
        assert_eq!(strip_osc8(input), "https://example.com");
    }

    #[test]
    fn test_strip_osc8_bel_terminated() {
        // Some terminals use BEL (0x07) as String Terminator instead of ESC\.
        let input = "\x1b]8;;https://example.com\x07link text\x1b]8;;\x07";
        assert_eq!(strip_osc8(input), "link text");
    }

    #[test]
    fn test_strip_osc8_preserves_non_osc_escapes() {
        // Non-OSC-8 escape sequences should be preserved (not stripped).
        let input = "text\x1b[31mred\x1b[0m";
        assert_eq!(strip_osc8(input), "text\x1b[31mred\x1b[0m");
    }

    #[test]
    fn test_ansi256_to_rgb() {
        // Standard colors.
        assert_eq!(ansi256_to_rgb(0), (0, 0, 0));
        assert_eq!(ansi256_to_rgb(1), (205, 0, 0));
        assert_eq!(ansi256_to_rgb(15), (255, 255, 255));

        // Color cube: index 16 = (0,0,0), index 21 = (0,0,255), index 196 = (255,0,0).
        assert_eq!(ansi256_to_rgb(16), (0, 0, 0));
        assert_eq!(ansi256_to_rgb(21), (0, 0, 255));
        assert_eq!(ansi256_to_rgb(196), (255, 0, 0));

        // Grayscale ramp.
        assert_eq!(ansi256_to_rgb(232), (8, 8, 8));
        assert_eq!(ansi256_to_rgb(255), (238, 238, 238));
    }

    #[test]
    fn test_ratatui_fg_to_pdf() {
        // Direct RGB.
        assert_eq!(ratatui_color_to_rgb(RatatuiColor::Rgb(128, 64, 32)), (128, 64, 32));

        // Named colors.
        assert_eq!(ratatui_color_to_rgb(RatatuiColor::Black), (0, 0, 0));
        assert_eq!(ratatui_color_to_rgb(RatatuiColor::Reset), (0, 0, 0));
        assert_eq!(ratatui_color_to_rgb(RatatuiColor::Red), (205, 0, 0));
    }

    #[test]
    fn test_export_pdf_with_colored_spans() {
        // Skip if fc-match unavailable.
        if Command::new("fc-match").arg("--version").output().is_err() {
            return;
        }

        use ratatui::style::Color;
        // Simulate ASCII art: each span has a single char with RGB color.
        let colored_spans: Vec<Span> = vec![
            Span::styled("R", Style::default().fg(Color::Rgb(255, 0, 0))),
            Span::styled("G", Style::default().fg(Color::Rgb(0, 255, 0))),
            Span::styled("B", Style::default().fg(Color::Rgb(0, 0, 255))),
        ];
        let doc = test_doc(vec![
            DocumentLine::AsciiArt(Line::from(colored_spans)),
            DocumentLine::Text(Line::from(Span::styled("plain", Style::default()))),
        ]);
        let path = std::env::temp_dir().join("mdink_test_colored.pdf");
        let result = export_pdf(&doc, &path, None);
        assert!(result.is_ok(), "Colored PDF export failed: {result:?}");

        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.starts_with(b"%PDF"),
            "Output should be a valid PDF file"
        );
        let _ = std::fs::remove_file(&path);
    }
}
