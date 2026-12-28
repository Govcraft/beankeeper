//! Positioned words and lines of a PDF, independent of what they mean.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use hayro_interpret::{
    BlendMode, ClipPath, Context, Device, GlyphDrawMode, Image, InterpreterCache,
    InterpreterSettings, InterpreterWarning, Paint, PathDrawMode, SoftMask, TransformExt,
    font::Glyph,
    hayro_cmap::BfString,
    hayro_syntax::{DecryptionError, LoadPdfError, Pdf},
    interpret_page,
};
use kurbo::{Affine, BezPath, Point, Rect, Vec2};

use super::PdfStatementError;

/// Glyph space units per text space unit.
const UNITS_PER_EM: f64 = 1000.0;
/// Baselines closer than this share of the text height are one line.
const SAME_LINE: f64 = 0.35;
/// A gap wider than this share of the text height separates two words.
const WORD_GAP: f64 = 0.15;
/// A repeated glyph closer than this share of the text height imitates bold.
const OVERPRINT: f64 = 0.1;
/// An image over more than this share of the page is a picture of the page.
const PAGE_PICTURE: f64 = 0.5;
/// A page without text but with this many shapes draws its text as shapes.
const DRAWN_TEXT: usize = 50;

/// Every page of a PDF with the text found on it.
pub(super) struct Document {
    pub(super) pages: Vec<Page>,
    /// Some text uses a font that cannot be read, so it is missing here.
    pub(super) unsupported_font: bool,
}

pub(super) struct Page {
    pub(super) number: usize,
    pub(super) lines: Vec<Line>,
    /// Why some of the page's content may be missing from its lines.
    pub(super) gap: Option<&'static str>,
}

/// Words that share a baseline, from left to right.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Line {
    pub(super) words: Vec<Word>,
    pub(super) baseline: f64,
    pub(super) height: f64,
}

impl Line {
    pub(super) fn text(&self) -> String {
        join(&self.words)
    }

    /// Whether the PDF does not say which character some glyph is.
    pub(super) fn has_undecoded_text(&self) -> bool {
        self.words
            .iter()
            .any(|word| word.text.contains(char::REPLACEMENT_CHARACTER))
    }
}

/// Text without inner whitespace and its horizontal extent on the page.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Word {
    pub(super) text: String,
    pub(super) left: f64,
    pub(super) right: f64,
}

/// Words as printed, separated by single spaces.
pub(super) fn join(words: &[Word]) -> String {
    words
        .iter()
        .map(|word| word.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

impl TryFrom<&[u8]> for Document {
    type Error = PdfStatementError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let pdf = Pdf::new(bytes.to_vec()).map_err(|error| match error {
            LoadPdfError::Decryption(DecryptionError::PasswordProtected) => {
                PdfStatementError::PasswordProtected
            }
            LoadPdfError::Decryption(_) | LoadPdfError::Invalid => PdfStatementError::Unreadable,
        })?;
        let unsupported_font = Arc::new(AtomicBool::new(false));
        let sink = Arc::clone(&unsupported_font);
        let settings = InterpreterSettings {
            warning_sink: Arc::new(move |warning| {
                if matches!(warning, InterpreterWarning::UnsupportedFont) {
                    sink.store(true, Ordering::Relaxed);
                }
            }),
            // Reader notes and highlights are not part of the bank's statement.
            render_annotations: false,
            ..InterpreterSettings::default()
        };
        let cache = InterpreterCache::new();
        let pages = pdf
            .pages()
            .iter()
            .enumerate()
            .map(|(index, page)| {
                let (width, height) = page.render_dimensions();
                let mut context = Context::new(
                    page.initial_transform(true).to_kurbo(),
                    Rect::new(0.0, 0.0, f64::from(width), f64::from(height)),
                    &cache,
                    page.xref(),
                    settings.clone(),
                );
                let mut collector = Collector::default();
                interpret_page(page, &mut context, &mut collector);
                Page {
                    number: index + 1,
                    gap: collector.gap(f64::from(width) * f64::from(height)),
                    lines: lines(collector.glyphs),
                }
            })
            .collect();
        Ok(Self {
            pages,
            unsupported_font: unsupported_font.load(Ordering::Relaxed),
        })
    }
}

/// One drawn character with its position in page space, where y grows downward.
struct PlacedGlyph {
    text: String,
    left: f64,
    right: f64,
    baseline: f64,
    height: f64,
}

/// A device that keeps the characters a page draws and discards the graphics.
#[derive(Default)]
struct Collector {
    glyphs: Vec<PlacedGlyph>,
    /// Characters that do not run left to right.
    sideways: usize,
    images: usize,
    /// The area of the largest image.
    picture: f64,
    shapes: usize,
}

impl Collector {
    fn gap(&self, area: f64) -> Option<&'static str> {
        let blank = self.glyphs.iter().all(|glyph| glyph.text.trim().is_empty());
        if blank && self.images > 0 {
            Some("it is a picture without text")
        } else if self.picture > area * PAGE_PICTURE {
            Some("it is a picture, so its text may have been recognized wrongly")
        } else if blank && self.shapes >= DRAWN_TEXT {
            Some("its text is drawn as shapes")
        } else if self.sideways > self.glyphs.len() {
            Some("its text runs sideways")
        } else {
            None
        }
    }
}

impl<'a> Device<'a> for Collector {
    fn draw_glyph(
        &mut self,
        glyph: &Glyph<'a>,
        transform: Affine,
        glyph_transform: Affine,
        _: &Paint<'a>,
        _: &GlyphDrawMode,
    ) {
        let placement = transform * glyph_transform;
        let origin = placement * Point::ORIGIN;
        let along = |vector: Vec2| placement * vector.to_point() - origin;
        let height = along(Vec2::new(0.0, UNITS_PER_EM)).hypot();
        let advance = match glyph {
            Glyph::Outline(outline) => outline.advance_width().map(f64::from),
            Glyph::Type3(_) => None,
        };
        let step = along(Vec2::new(advance.unwrap_or(UNITS_PER_EM / 2.0), 0.0));
        // Statement rows run left to right. Sideways text is a form code or margin note.
        if step.x <= 0.0 || step.y.abs() > step.x {
            self.sideways += 1;
            return;
        }
        let text = match glyph.as_unicode() {
            Some(BfString::Char(character)) => character.to_string(),
            Some(BfString::String(text)) => text,
            None => char::REPLACEMENT_CHARACTER.to_string(),
        };
        self.glyphs.push(PlacedGlyph {
            text,
            left: origin.x,
            right: origin.x + step.x,
            baseline: origin.y,
            height,
        });
    }

    fn draw_image(&mut self, image: Image<'a, '_>, transform: Affine) {
        // Images are drawn one unit to a pixel before the transform.
        let pixels = f64::from(image.width()) * f64::from(image.height());
        self.images += 1;
        self.picture = self.picture.max(transform.determinant().abs() * pixels);
    }

    fn set_soft_mask(&mut self, _: Option<SoftMask<'a>>) {}
    fn set_blend_mode(&mut self, _: BlendMode) {}
    fn draw_path(&mut self, _: &BezPath, _: Affine, _: &Paint<'a>, _: &PathDrawMode) {
        self.shapes += 1;
    }
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn pop_clip_path(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

/// Group characters into lines by baseline, top to bottom.
fn lines(mut glyphs: Vec<PlacedGlyph>) -> Vec<Line> {
    glyphs.sort_by(|a, b| a.baseline.total_cmp(&b.baseline));
    let mut lines = Vec::new();
    let mut row: Vec<PlacedGlyph> = Vec::new();
    for glyph in glyphs {
        if row.last().is_some_and(|last| {
            glyph.baseline - last.baseline > last.height.max(glyph.height) * SAME_LINE
        }) {
            lines.extend(line(std::mem::take(&mut row)));
        }
        row.push(glyph);
    }
    lines.extend(line(row));
    lines
}

/// Split one line's characters into words at spaces and gaps.
fn line(mut glyphs: Vec<PlacedGlyph>) -> Option<Line> {
    glyphs.sort_by(|a, b| a.left.total_cmp(&b.left));
    let mut words: Vec<Word> = Vec::new();
    let (mut baseline, mut height) = (0.0_f64, 0.0_f64);
    let mut previous: Option<PlacedGlyph> = None;
    for glyph in glyphs {
        if previous.as_ref().is_some_and(|last| {
            last.text == glyph.text && glyph.left - last.left < glyph.height * OVERPRINT
        }) {
            continue;
        }
        if !glyph.text.trim().is_empty() {
            let joined = previous.as_ref().is_some_and(|last| {
                !last.text.trim().is_empty() && glyph.left - last.right <= glyph.height * WORD_GAP
            });
            match words.last_mut().filter(|_| joined) {
                Some(word) => {
                    word.text.push_str(glyph.text.trim());
                    word.right = word.right.max(glyph.right);
                }
                None => words.push(Word {
                    text: glyph.text.trim().to_owned(),
                    left: glyph.left,
                    right: glyph.right,
                }),
            }
            baseline = baseline.max(glyph.baseline);
            height = height.max(glyph.height);
        }
        previous = Some(glyph);
    }
    (!words.is_empty()).then_some(Line {
        words,
        baseline,
        height,
    })
}
