//! Rasterise danmaku comments into bitmaps instead of painting glyphs per frame.
//!
//! # Why this exists
//!
//! The overlay used to hand every visible comment to the text shaper on every
//! repaint, at that frame's floating-point position. A glyph shaped at
//! `x = 812.37` and at `x = 812.81` is the same outline on two different
//! sub-pixel phases, so the platform rasteriser produced two different
//! anti-aliased bitmaps, and a Chinese glyph at 22 px is dense enough that
//! re-sampling it reads as a grey smear. The faster the preset, the more
//! distinct phases the same glyph lands on per second, which is exactly why 慢
//! looked sharp and 快 looked blurry.
//!
//! Every mature danmaku implementation (Bilibili, niconico, FlameMaster) solves
//! this the same way: rasterise the text **once**, then move the resulting
//! bitmap. This module does that. A comment is shaped and rasterised into one
//! RGBA surface the first time it is drawn, the surface is remembered under a
//! key that does not contain any position, and every later frame blits those
//! pixels at a whole device pixel offset. The glyph is rasterised once and the
//! compositor only moves pixels around.
//!
//! # Shape of the cache
//!
//! Two levels, both keyed by content rather than by time:
//!
//! * [`BitmapCache::surface`]: the finished comment surface, keyed by text,
//!   colour, alpha, font, outline width and device scale.
//! * [`BitmapCache::glyph`]: the individual glyph coverage masks inside a
//!   surface, keyed by font id, glyph id, pixel size and outline width.
//!
//! The glyph level matters because a scrolling lane keeps showing the same
//! glyphs, and the surface level matters because a re-read comment (a seek
//! backwards, a loop) must not be rasterised again. Both are bounded and evict
//! in insertion order, so a long session does not grow without limit.
//!
//! # Outline
//!
//! The ring is no longer eight offset copies of the glyph. The glyph is
//! rasterised once and its coverage is dilated by a separable max filter, which
//! is the definition of an outline: the set of pixels within `width` of the
//! glyph. One rasterisation per glyph plus a cheap box pass replaces eight.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use gpui::RenderImage;
use image::{Frame, Rgba, RgbaImage};
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Shader, Transform};

/// Largest bitmap one comment may become, in device pixels per axis.
///
/// A `Screen` comment is one lane tall but as wide as its text. A pathological
/// 400-character comment at 3x scale would be a 26 000 px surface, which is not
/// worth an allocation the driver would reject anyway.
const MAX_SURFACE_SIDE: u32 = 16_384;

/// Comment surfaces kept before the oldest is dropped.
///
/// Every comment on screen in a frame needs a live bitmap at the same time, or
/// the ones past the budget are thrown away the instant they are inserted and
/// the next repaint has to rasterise them again. What a frame needs is bounded by
/// the lane count, not by this: the budget only bounds how much history is kept
/// for a comment that scrolls back into view, so it has to stay comfortably above
/// a busy frame with a couple of seconds of travel.
pub(crate) const SURFACE_BUDGET: usize = 768;

/// Glyph masks kept before the oldest is dropped.
const GLYPH_BUDGET: usize = 2048;

/// Font bytes behind the `Arc` `fontdb` hands out, kept so a `ttf_parser` face
/// can borrow them for as long as the cache lives.
type FontBytes = Arc<dyn AsRef<[u8]> + Sync + Send>;

/// One resolved font face, kept alive with the bytes it borrows from.
pub(crate) struct Face {
    id: fontdb::ID,
    data: FontBytes,
    /// Index of the face inside its font file; a `.ttc` collection carries
    /// several faces and the primary family may not be the first one.
    index: u32,
}

/// A whole line shaped once: glyphs, pen positions and the vertical box.
///
/// The rasteriser and the width planner both consume this shape. Measuring
/// with one set of rules and painting with another is how a comment gets
/// culled while its last character is still on screen.
struct TextLine {
    glyphs: Vec<LaidGlyph>,
    ascender: f32,
    descender: f32,
    advance: f32,
}

/// Gap kept after a fallback symbol, in ems of the requested font size.
///
/// Fallback faces are chosen for coverage, and a symbol face's advance can be
/// far wider than the symbol's ink. The ink is set at the pen position and this
/// small gap follows it, so "⭐0" reads as one line instead of a heart, a hole
/// and a number.
const FALLBACK_SYMBOL_GAP_EM: f32 = 0.08;

/// Whether `ch` is written as a full-width character.
///
/// Wide scripts keep the fallback face's advance: their glyphs are designed
/// around an em-wide cell (CJK ideographs, kana, Hangul, full-width forms) and
/// packing them to their ink would squeeze normal text. Everything else coming
/// from a fallback face is a symbol or emoji and is packed to its ink.
fn is_wide_script(ch: char) -> bool {
    matches!(
        ch as u32,
        0x2e80..=0x9fff
            | 0xac00..=0xd7af
            | 0xf900..=0xfaff
            | 0xfe30..=0xfe4f
            | 0xff00..=0xffef
            | 0x20000..=0x3ffff
    )
}

/// Font database plus the face the overlay draws with.
///
/// Enumerating system families is the only expensive part of this type and it
/// happens once, on the first frame that has a comment to draw.
pub(crate) struct Fonts {
    db: fontdb::Database,
    face: Option<Face>,
    /// The family the cached face answers for, so a settings change re-resolves
    /// instead of silently drawing with the previous family.
    requested: String,
    /// The face found for a character the requested family does not map.
    /// `None` records a miss so a comment full of the same unsupported symbol
    /// scans the font database once, not once per character.
    fallbacks: HashMap<char, Option<fontdb::ID>>,
    /// Font bytes already read for the primary and fallback faces, so a
    /// fallback glyph does not re-read a multi-megabyte `.ttc` from disk for
    /// every character and every rasterised comment.
    bytes: HashMap<fontdb::ID, (FontBytes, u32)>,
}

impl Fonts {
    fn new() -> Self {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        Self {
            db,
            face: None,
            requested: String::new(),
            fallbacks: HashMap::new(),
            bytes: HashMap::new(),
        }
    }

    /// The face for `family`, resolving it on first use and on every change.
    ///
    /// A family the system does not carry falls back to the database's default
    /// sans face rather than failing: a comment in the wrong family is a
    /// cosmetic surprise, a comment that does not draw is a bug.
    fn face(&mut self, family: &str) -> Option<&Face> {
        if self.face.is_none() || self.requested != family {
            let id = self
                .db
                .query(&fontdb::Query {
                    families: &[fontdb::Family::Name(family)],
                    weight: fontdb::Weight::SEMIBOLD,
                    ..fontdb::Query::default()
                })
                .or_else(|| {
                    self.db.query(&fontdb::Query {
                        ..fontdb::Query::default()
                    })
                })?;
            let (source, index) = self.db.face_source(id)?;
            let data = source.into_font_data();
            self.bytes.insert(id, (Arc::clone(&data), index));
            self.face = Some(Face { id, data, index });
            self.requested = family.to_string();
            self.fallbacks.clear();
        }
        self.face.as_ref()
    }

    /// The bytes and face index behind `id`, cloned out of the database.
    fn face_bytes(&mut self, id: fontdb::ID) -> Option<(FontBytes, u32)> {
        if let Some((data, index)) = self.bytes.get(&id) {
            return Some((Arc::clone(data), *index));
        }
        let (source, index) = self.db.face_source(id)?;
        let data = source.into_font_data();
        self.bytes.insert(id, (Arc::clone(&data), index));
        Some((data, index))
    }

    /// Whether `id` maps `ch` to a glyph that can actually be drawn.
    ///
    /// A mapping alone is not enough: codepoint tables also map variation
    /// selectors and the joiner-like codepoints nothing draws for, and colour
    /// emoji are bitmap images rather than outlines. Accepting one of those as
    /// the fallback reserves a full advance for a glyph that paints nothing,
    /// which is what leaves a visible hole between a symbol and the text after
    /// it. Spaces are the one exception: their advance is the whitespace and is
    /// meant to be empty.
    fn covers(&self, id: fontdb::ID, ch: char) -> bool {
        self.db
            .with_face_data(id, |data, index| {
                let Ok(face) = ttf_parser::Face::parse(data, index) else {
                    return false;
                };
                let Some(glyph) = face.glyph_index(ch) else {
                    return false;
                };
                ch.is_whitespace() || face.glyph_bounding_box(glyph).is_some()
            })
            .unwrap_or(false)
    }

    /// Find another installed face that carries `ch`.
    fn find_fallback(&self, primary: fontdb::ID, ch: char) -> Option<fontdb::ID> {
        // The usual symbol and CJK faces first: a full scan checks every
        // installed face and only needs to happen for the odd character none
        // of these cover. The text-symbol face comes before the emoji face:
        // emoji glyphs have emoji-sized advances and colour bitmaps rather
        // than outlines, so using them for a monochrome heart or star puts a
        // wide blank on either side of a glyph the same size as the text.
        const PREFERRED: &[&str] = &[
            "Segoe UI Symbol",
            "Segoe UI Emoji",
            "Microsoft YaHei UI",
            "Microsoft YaHei",
            "SimSun",
            "Segoe UI",
            "Arial",
        ];
        for family in PREFERRED {
            let Some(id) = self.db.query(&fontdb::Query {
                families: &[fontdb::Family::Name(family)],
                ..fontdb::Query::default()
            }) else {
                continue;
            };
            if id != primary && self.covers(id, ch) {
                return Some(id);
            }
        }
        self.db
            .faces()
            .map(|face| face.id)
            .find(|id| *id != primary && self.covers(*id, ch))
    }

    /// A face that actually draws `ch` when the requested family does not.
    fn fallback_for_char(&mut self, family: &str, ch: char) -> Option<fontdb::ID> {
        let primary = self.face(family)?.id;
        if let Some(cached) = self.fallbacks.get(&ch) {
            return *cached;
        }
        let found = self.find_fallback(primary, ch);
        self.fallbacks.insert(ch, found);
        found
    }

    /// Shape one line with the requested face and its fallbacks.
    ///
    /// A character the requested family does not map is looked up in another
    /// installed face instead of being skipped; skipping is what made "⭐0"
    /// render as a bare "20". A character no face can outline is still skipped:
    /// a joiner, a variation selector or a bitmap-only emoji would otherwise
    /// reserve an advance and paint nothing.
    ///
    /// The pen positions and the main face's ascender/descender are in logical
    /// pixels at `font_px`. The final advance is never below a quarter em, so a
    /// line made only of skipped characters still owns a visible cell.
    fn layout_line(&mut self, family: &str, text: &str, font_px: f32) -> Option<TextLine> {
        let (primary_id, face_data, face_index) = {
            let face = self.face(family)?;
            (face.id, Arc::clone(&face.data), face.index)
        };
        let primary = ttf_parser::Face::parse(face_data.as_ref().as_ref(), face_index).ok()?;
        let primary_em = font_px / f32::from(primary.units_per_em());
        let primary_ascender = f32::from(primary.ascender()) * primary_em;
        let primary_descender = f32::from(primary.descender()) * primary_em;
        let mut ascender = primary_ascender;
        let mut descender = primary_descender;
        let mut pen = 0.0f32;
        let mut glyphs: Vec<LaidGlyph> = Vec::new();

        for ch in text.chars() {
            if let Some(glyph) = primary.glyph_index(ch) {
                let advance = primary
                    .glyph_hor_advance(glyph)
                    .map_or(0.0, |advance| f32::from(advance) * primary_em);
                glyphs.push(LaidGlyph {
                    face: primary_id,
                    glyph: glyph.0,
                    at: pen,
                });
                pen += advance;
                continue;
            }
            let Some(face_id) = self.fallback_for_char(family, ch) else {
                continue;
            };
            let Some((data, index)) = self.face_bytes(face_id) else {
                continue;
            };
            let Some(face) = ttf_parser::Face::parse(data.as_ref().as_ref(), index).ok() else {
                continue;
            };
            let Some(glyph) = face.glyph_index(ch) else {
                continue;
            };
            let Some(bbox) = face.glyph_bounding_box(glyph) else {
                continue;
            };
            let char_em = font_px / f32::from(face.units_per_em());
            ascender = ascender.max(f32::from(face.ascender()) * char_em);
            descender = descender.min(f32::from(face.descender()) * char_em);
            let font_advance = face
                .glyph_hor_advance(glyph)
                .map_or(0.0, |advance| f32::from(advance) * char_em);
            let (at, advance) = if ch.is_whitespace() || is_wide_script(ch) {
                (pen, font_advance)
            } else {
                let ink_left = f32::from(bbox.x_min) * char_em;
                let ink_width = (f32::from(bbox.x_max) - f32::from(bbox.x_min)).max(0.0) * char_em;
                (pen - ink_left, ink_width + font_px * FALLBACK_SYMBOL_GAP_EM)
            };
            glyphs.push(LaidGlyph {
                face: face_id,
                glyph: glyph.0,
                at,
            });
            pen += advance;
        }

        Some(TextLine {
            glyphs,
            ascender,
            descender,
            advance: pen.max(font_px * 0.25),
        })
    }
}

/// Text widths are planned with their own font cache.
///
/// Planning runs before a window paints anything and has no access to the
/// window's paint state, so it cannot borrow that cache. One shared cache is
/// enough: measuring only walks the font database and never builds a bitmap.
static MEASURE_FONTS: OnceLock<Mutex<Fonts>> = OnceLock::new();

/// Rendered width of `text` in logical pixels, using the same shaping rules as
/// the bitmap that will paint it.
///
/// The result is the width of the finished surface on the device-pixel grid:
/// the rasteriser rounds the advance up to whole device pixels, and the layout
/// has to know about that last pixel so the comment is culled only once the
/// last glyph has really crossed the left edge.
pub(crate) fn measured_text_width(
    family: &str,
    text: &str,
    font_px: f32,
    device_scale: f32,
) -> Option<f32> {
    let size_q = (font_px * 4.0).round().max(1.0) as u32;
    let font_px = size_q as f32 / 4.0;
    let scale = if device_scale.is_finite() && device_scale > 0.0 {
        device_scale
    } else {
        1.0
    };
    let fonts = MEASURE_FONTS.get_or_init(|| Mutex::new(Fonts::new()));
    let mut fonts = fonts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let line = fonts.layout_line(family, text, font_px)?;
    Some((line.advance * scale).ceil().max(1.0) / scale)
}

/// The `Source` a face was loaded from, as the bytes the parser reads.
///
/// `fontdb` keeps every loaded face either as shared bytes or as a memory map;
/// both end in an `Arc<dyn AsRef<[u8]>>`, which is the only thing the glyph
/// cache needs to stay alive.
trait IntoFontData {
    fn into_font_data(self) -> FontBytes;
}

impl IntoFontData for fontdb::Source {
    fn into_font_data(self) -> FontBytes {
        match self {
            fontdb::Source::Binary(data) | fontdb::Source::SharedFile(_, data) => data,
            fontdb::Source::File(path) => Arc::new(std::fs::read(path).unwrap_or_default()),
        }
    }
}

impl Default for Fonts {
    fn default() -> Self {
        Self::new()
    }
}

/// One glyph's alpha coverage, already dilated when the surface carries a ring.
pub(crate) struct GlyphMask {
    /// `width * height` bytes, one per pixel.
    width: u32,
    height: u32,
    coverage: Vec<u8>,
    /// Left edge relative to the pen position, in surface pixels.
    left: i32,
    /// Top edge relative to the baseline, in surface pixels (negative is above).
    top: i32,
}

/// What a glyph mask is cached under.
///
/// Position is deliberately absent: that is the whole point of the module.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphKey {
    face: fontdb::ID,
    glyph: u16,
    /// Pixel size in quarter-pixels, so the key is an integer instead of a float.
    size_q: u32,
    /// Outline width in surface pixels; zero is the body mask.
    outline: u32,
    /// Raster scale in quarter-units, for the same reason as `size_q`.
    scale_q: u32,
}

/// The bitmap a single comment turns into.
pub(crate) struct CommentSurface {
    /// Pixels as the compositor samples them, straight (non-premultiplied) RGBA.
    /// The bitmap is rasterised at one pixel per device pixel, so a moving
    /// comment is blitted 1:1 and the compositor's bilinear sampler reads each
    /// texel at its centre instead of interpolating between them.
    pub(crate) image: Arc<RenderImage>,
    /// Where the text's origin sits inside the surface, in surface pixels. The
    /// surface is padded by the ring width on every side, so this is what keeps
    /// the glyph landing where the layout placed it.
    pub(crate) inset_x: u32,
    pub(crate) inset_y: u32,
    /// The device scale the surface was rasterised at (at least 1.0).
    pub(crate) scale: f32,
}

/// Everything one comment's bitmap is decided by.
///
/// A change to any field is a different bitmap; a change to the comment's
/// position is not, which is what makes a cached surface reusable every frame.
#[derive(Clone, Copy)]
pub(crate) struct SurfaceRequest<'a> {
    pub(crate) text: &'a str,
    pub(crate) color: u32,
    pub(crate) alpha: u8,
    pub(crate) family: &'a str,
    pub(crate) font_px: f32,
    pub(crate) outline_px: f32,
    pub(crate) ring_rgb: (u8, u8, u8),
}

/// One positioned glyph in a comment line, possibly from a fallback face.
#[derive(Clone, Copy)]
struct LaidGlyph {
    face: fontdb::ID,
    glyph: u16,
    /// Pen position in logical pixels from the left edge of the text.
    at: f32,
}

/// What a finished surface is cached under.
#[derive(Clone, PartialEq, Eq, Hash)]
struct SurfaceKey {
    text: String,
    color: u32,
    alpha: u8,
    family: String,
    size_q: u32,
    outline: u32,
    scale_q: u32,
}

/// The bitmap pipeline: fonts, glyph masks and finished comment surfaces.
pub(crate) struct BitmapCache {
    fonts: Fonts,
    glyphs: HashMap<GlyphKey, Arc<GlyphMask>>,
    /// Insertion order of `glyphs`, oldest first.
    glyph_order: Vec<GlyphKey>,
    surfaces: HashMap<SurfaceKey, Arc<CommentSurface>>,
    surface_order: Vec<SurfaceKey>,
}

impl BitmapCache {
    pub(crate) fn new() -> Self {
        Self {
            fonts: Fonts::new(),
            glyphs: HashMap::new(),
            glyph_order: Vec::new(),
            surfaces: HashMap::new(),
            surface_order: Vec::new(),
        }
    }

    /// The comment's bitmap at `device_scale`, rasterising it if not cached yet.
    ///
    /// The surface is rasterised at `device_scale` pixels per logical pixel so
    /// the caller can blit it at whole device pixels; the compositor then samples
    /// each texel at its centre instead of interpolating a supersampled image
    /// back down to the window.
    pub(crate) fn surface(
        &mut self,
        request: &SurfaceRequest<'_>,
        device_scale: f32,
    ) -> Option<Arc<CommentSurface>> {
        let size_q = (request.font_px * 4.0).round() as u32;
        // `outline_px` is already in device pixels; the surface rasterises at
        // one pixel per device pixel, so the ring width is used as given.
        let outline = request.outline_px.round().max(0.0) as u32;
        let raster_scale = device_scale.max(1.0);
        let scale_q = (raster_scale * 4.0).round() as u32;
        let key = SurfaceKey {
            text: request.text.to_string(),
            color: request.color,
            alpha: request.alpha,
            family: request.family.to_string(),
            size_q,
            outline,
            scale_q,
        };
        if let Some(surface) = self.surfaces.get(&key) {
            return Some(Arc::clone(surface));
        }

        let surface = match self.rasterise(request, size_q, outline, scale_q) {
            Some(surface) => Arc::new(surface),
            None => {
                return None;
            }
        };
        while self.surfaces.len() >= SURFACE_BUDGET {
            let oldest = self.surface_order.remove(0);
            self.surfaces.remove(&oldest);
        }
        self.surfaces.insert(key.clone(), Arc::clone(&surface));
        self.surface_order.push(key);
        Some(surface)
    }

    /// Rasterise one comment: ring first, then the body on top of it.
    fn rasterise(
        &mut self,
        request: &SurfaceRequest<'_>,
        size_q: u32,
        outline: u32,
        scale_q: u32,
    ) -> Option<CommentSurface> {
        let font_px = size_q as f32 / 4.0;
        let scale = scale_q as f32 / 4.0;
        let line = self
            .fonts
            .layout_line(request.family, request.text, font_px)?;
        let TextLine {
            glyphs: laid,
            ascender,
            descender,
            advance,
        } = line;

        // The ring is dilated by `outline` on every side, so the surface is the
        // text box plus that much padding all round.
        let pad = outline as f32;
        let width = (advance * scale + 2.0 * pad).ceil().max(1.0) as u32;
        let height = ((ascender - descender) * scale + 2.0 * pad).ceil().max(1.0) as u32;
        let (surface_width, surface_height) =
            (width.min(MAX_SURFACE_SIDE), height.min(MAX_SURFACE_SIDE));
        let Some(mut pixmap) = Pixmap::new(surface_width, surface_height) else {
            tracing::warn!(
                target: "tiny_player::danmaku",
                stage = "surface-pixmap",
                width,
                height,
                surface_width,
                surface_height,
                advance,
                scale,
                pad,
                text = ?request.text,
                "comment surface pixmap could not be allocated"
            );
            return None;
        };

        let (r, g, b) = (
            ((request.color >> 16) & 0xff) as u8,
            ((request.color >> 8) & 0xff) as u8,
            (request.color & 0xff) as u8,
        );
        // The baseline sits one ascender below the top edge, plus the ring pad.
        let baseline = surface_baseline(ascender, scale, pad);

        if outline > 0 {
            let ring = request.ring_rgb;
            for laid in &laid {
                let Some(mask) =
                    self.glyph_for_face(laid.face, laid.glyph, size_q, outline, scale_q)
                else {
                    tracing::warn!(
                        target: "tiny_player::danmaku",
                        stage = "ring-glyph",
                        glyph = laid.glyph,
                        face = ?laid.face,
                        size_q,
                        outline,
                        scale_q,
                        text = ?request.text,
                        "a ring glyph rejected the whole comment"
                    );
                    return None;
                };
                blit(
                    &mut pixmap,
                    &mask,
                    (laid.at * scale + pad).round() as i32,
                    baseline,
                    ring,
                    request.alpha,
                );
            }
        }
        for laid in &laid {
            let Some(mask) = self.glyph_for_face(laid.face, laid.glyph, size_q, 0, scale_q) else {
                tracing::warn!(
                    target: "tiny_player::danmaku",
                    stage = "body-glyph",
                    glyph = laid.glyph,
                    face = ?laid.face,
                    size_q,
                    scale_q,
                    text = ?request.text,
                    "a body glyph rejected the whole comment"
                );
                return None;
            };
            blit(
                &mut pixmap,
                &mask,
                (laid.at * scale + pad).round() as i32,
                baseline,
                (r, g, b),
                request.alpha,
            );
        }

        if !pixmap.pixels().iter().any(|p| p.alpha() != 0) {
            tracing::warn!(
                target: "tiny_player::danmaku",
                font_px,
                scale,
                outline,
                advance,
                ascender,
                descender,
                width,
                height,
                text = ?request.text,
                "comment surface has no opaque pixels"
            );
        }

        Some(CommentSurface {
            image: Arc::new(RenderImage::new([Frame::new(to_rgba(&pixmap))])),
            inset_x: pad.round() as u32,
            inset_y: pad.round() as u32,
            scale,
        })
    }

    /// One glyph mask from whichever face carries the glyph.
    fn glyph_for_face(
        &mut self,
        face_id: fontdb::ID,
        glyph: u16,
        size_q: u32,
        outline: u32,
        scale_q: u32,
    ) -> Option<Arc<GlyphMask>> {
        let (data, index) = self.fonts.face_bytes(face_id)?;
        let parsed = ttf_parser::Face::parse(data.as_ref().as_ref(), index).ok()?;
        self.glyph(&parsed, face_id, glyph, size_q, outline, scale_q)
    }

    /// One glyph mask, dilated by `outline` surface pixels when asked.
    fn glyph(
        &mut self,
        parsed: &ttf_parser::Face<'_>,
        face_id: fontdb::ID,
        glyph: u16,
        size_q: u32,
        outline: u32,
        scale_q: u32,
    ) -> Option<Arc<GlyphMask>> {
        let key = GlyphKey {
            face: face_id,
            glyph,
            size_q,
            outline,
            scale_q,
        };
        if let Some(mask) = self.glyphs.get(&key) {
            return Some(Arc::clone(mask));
        }

        let mask = Arc::new(raster_glyph(parsed, glyph, size_q, outline, scale_q)?);
        while self.glyphs.len() >= GLYPH_BUDGET {
            let oldest = self.glyph_order.remove(0);
            self.glyphs.remove(&oldest);
        }
        self.glyphs.insert(key, Arc::clone(&mask));
        self.glyph_order.push(key);
        Some(mask)
    }
}

impl Default for BitmapCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Where the text baseline sits in a surface of `scale` pixels per logical pixel.
///
/// `ascender` is in logical pixels; the surface (glyph outlines, pen positions
/// and pad) is in surface pixels at the device scale, so the ascender has to be
/// multiplied by `scale` just like every glyph coordinate. Leaving it unscaled
/// drew the line at roughly two thirds of its height and clipped the descenders,
/// which looked like blurry, cut-off text.
fn surface_baseline(ascender: f32, scale: f32, pad: f32) -> i32 {
    (ascender * scale + pad).round() as i32
}

/// Rasterise one glyph, optionally dilated by `outline` surface pixels.
fn raster_glyph(
    parsed: &ttf_parser::Face<'_>,
    glyph: u16,
    size_q: u32,
    outline: u32,
    scale_q: u32,
) -> Option<GlyphMask> {
    let font_px = size_q as f32 / 4.0;
    let scale = scale_q as f32 / 4.0;
    let em = font_px * scale / f32::from(parsed.units_per_em());

    let mut builder = PathBuilder::new();
    {
        let mut sink = OutlineSink {
            builder: &mut builder,
            scale: em,
        };
        // A face with no outline for this glyph is not an error: `.notdef` and
        // the joiner-like codepoints nothing draws for simply have nothing to
        // add. It must not take the comment down with it, so the sink records
        // the miss and the surface keeps whatever else it drew.
        if parsed
            .outline_glyph(ttf_parser::GlyphId(glyph), &mut sink)
            .is_none()
        {
            tracing::warn!(
                target: "tiny_player::danmaku",
                stage = "outline",
                glyph,
                size_q,
                "glyph has no outline; skipped"
            );
            return Some(GlyphMask {
                width: 0,
                height: 0,
                coverage: Vec::new(),
                left: 0,
                top: 0,
            });
        }
    }
    let Some(path) = builder.finish() else {
        tracing::warn!(
            target: "tiny_player::danmaku",
            glyph,
            size_q,
            "glyph path came back empty"
        );
        return None;
    };
    if path.is_empty() {
        tracing::warn!(
            target: "tiny_player::danmaku",
            glyph,
            size_q,
            "glyph path is empty"
        );
        return None;
    }
    if !path.bounds().width().is_finite() || !path.bounds().height().is_finite() {
        tracing::warn!(
            target: "tiny_player::danmaku",
            glyph,
            size_q,
            "glyph path has no finite bounds"
        );
        return None;
    }

    let bounds = path.bounds();
    let pad = outline as f32;
    let left = (bounds.left() - pad).floor();
    let top = (bounds.top() - pad).floor();
    let width = (bounds.width() + 2.0 * pad).ceil().max(1.0) as u32;
    let height = (bounds.height() + 2.0 * pad).ceil().max(1.0) as u32;

    let Some(mut pixmap) = Pixmap::new(width, height) else {
        tracing::warn!(
            target: "tiny_player::danmaku",
            stage = "glyph-pixmap",
            glyph,
            size_q,
            outline,
            scale_q,
            em,
            width,
            height,
            "glyph mask pixmap could not be allocated"
        );
        return Some(GlyphMask {
            width: 0,
            height: 0,
            coverage: Vec::new(),
            left: 0,
            top: 0,
        });
    };
    let paint = Paint {
        shader: Shader::SolidColor(tiny_skia::Color::BLACK),
        anti_alias: true,
        ..Paint::default()
    };
    pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::from_translate(-left, -top),
        None,
    );

    let mut coverage: Vec<u8> = pixmap.pixels().iter().map(|p| p.alpha()).collect();
    if !coverage.iter().any(|c| *c != 0) {
        tracing::warn!(
            target: "tiny_player::danmaku",
            glyph,
            size_q,
            outline,
            scale_q,
            em,
            width,
            height,
            "glyph mask is empty"
        );
    }
    if outline > 0 {
        coverage = dilate(&coverage, width, height, outline);
    }
    Some(GlyphMask {
        width,
        height,
        coverage,
        left: left as i32,
        top: top as i32,
    })
}

/// `ttf_parser` outline sink that feeds a `tiny_skia` path builder.
///
/// Font outlines grow upwards and `tiny_skia` grows downwards, so `y` is
/// negated here rather than by flipping the whole pixmap later.
struct OutlineSink<'a> {
    builder: &'a mut PathBuilder,
    scale: f32,
}

impl ttf_parser::OutlineBuilder for OutlineSink<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.builder.move_to(x * self.scale, -y * self.scale);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.builder.line_to(x * self.scale, -y * self.scale);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.builder.quad_to(
            x1 * self.scale,
            -y1 * self.scale,
            x * self.scale,
            -y * self.scale,
        );
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.builder.cubic_to(
            x1 * self.scale,
            -y1 * self.scale,
            x2 * self.scale,
            -y2 * self.scale,
            x * self.scale,
            -y * self.scale,
        );
    }

    fn close(&mut self) {
        self.builder.close();
    }
}

/// Separable max filter: an outline is every pixel within `radius` of coverage.
fn dilate(source: &[u8], width: u32, height: u32, radius: u32) -> Vec<u8> {
    let radius = radius.min(width.max(height)) as usize;
    if radius == 0 {
        return source.to_vec();
    }
    let width = width as usize;
    let height = height as usize;
    let mut horizontal = vec![0u8; source.len()];
    for y in 0..height {
        let row = y * width;
        for x in 0..width {
            let from = x.saturating_sub(radius);
            let to = (x + radius).min(width - 1);
            horizontal[row + x] = source[row + from..=row + to]
                .iter()
                .copied()
                .max()
                .unwrap_or(0);
        }
    }
    let mut out = vec![0u8; source.len()];
    for x in 0..width {
        for y in 0..height {
            let from = y.saturating_sub(radius);
            let to = (y + radius).min(height - 1);
            let mut peak = 0u8;
            for yy in from..=to {
                peak = peak.max(horizontal[yy * width + x]);
            }
            out[y * width + x] = peak;
        }
    }
    out
}

/// Composite one glyph mask into the comment surface in the comment's colour.
fn blit(
    target: &mut Pixmap,
    mask: &GlyphMask,
    pen_x: i32,
    baseline: i32,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    let at_x = pen_x + mask.left;
    let at_y = baseline + mask.top;
    let target_width = target.width() as i32;
    let target_height = target.height() as i32;
    let width = target.width();
    let pixels = target.pixels_mut();
    for row in 0..mask.height as i32 {
        let y = at_y + row;
        if y < 0 || y >= target_height {
            continue;
        }
        for col in 0..mask.width as i32 {
            let x = at_x + col;
            if x < 0 || x >= target_width {
                continue;
            }
            let coverage =
                u32::from(mask.coverage[row as usize * mask.width as usize + col as usize]);
            if coverage == 0 {
                continue;
            }
            let source = (coverage * u32::from(alpha) + 127) / 255;
            let index = y as u32 * width + x as u32;
            let dst = pixels[index as usize];
            let a = u32::from(source as u8);
            let inv = 255 - a;
            let mix = |src: u8, dst: u8| -> u8 {
                ((u32::from(src) * a + u32::from(dst) * inv + 127) / 255).min(255) as u8
            };
            let out_alpha = a + u32::from(dst.alpha()) * inv / 255;
            pixels[index as usize] = tiny_skia::PremultipliedColorU8::from_rgba(
                mix(rgb.0, dst.red()),
                mix(rgb.1, dst.green()),
                mix(rgb.2, dst.blue()),
                out_alpha.min(255) as u8,
            )
            .unwrap_or(dst);
        }
    }
}

/// Pixmap to the RGBA buffer the compositor samples.
///
/// `tiny_skia` stores premultiplied RGBA; `RenderImage` samples straight RGBA.
fn to_rgba(pixmap: &Pixmap) -> RgbaImage {
    let mut image = RgbaImage::new(pixmap.width(), pixmap.height());
    for (to, from) in image.pixels_mut().zip(pixmap.pixels().iter()) {
        let a = u32::from(from.alpha());
        // Division by zero here would be a division by zero, and a transparent
        // pixel has no unpremultiplied colour to recover anyway.
        let un = |channel: u8| -> u8 {
            (u32::from(channel) * 255)
                .checked_div(a)
                .map_or(0, |value| value.min(255) as u8)
        };
        *to = Rgba([
            un(from.red()),
            un(from.green()),
            un(from.blue()),
            from.alpha(),
        ]);
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dilation_grows_a_single_pixel_into_a_square() {
        let source = vec![0u8, 0, 0, 0, 255, 0, 0, 0, 0];
        assert_eq!(dilate(&source, 3, 3, 1), vec![255u8; 9]);
    }

    #[test]
    fn dilation_without_radius_is_the_identity() {
        let source: Vec<u8> = (0..9).map(|n| n as u8).collect();
        assert_eq!(dilate(&source, 3, 3, 0), source);
    }

    #[test]
    fn dilation_reaches_every_pixel_within_the_radius() {
        // A separable max filter is a square dilation, not a diamond: with a
        // radius of one every pixel in the 3x3 block around the peak picks it
        // up, including the diagonals. That is what an outline wants (a closed
        // ring, no pinched corners), so the test pins the square.
        let mut source = vec![0u8; 25];
        source[12] = 200;
        let grown = dilate(&source, 5, 5, 1);
        assert_eq!(grown[12], 200, "the source pixel keeps its peak");
        for index in [6usize, 7, 8, 11, 13, 16, 17, 18] {
            assert_eq!(grown[index], 200, "neighbour {index} missed the peak");
        }
        assert_eq!(grown[2], 0, "two rows up is out of reach");
        assert_eq!(grown[10], 0, "two columns left is out of reach");
    }

    #[test]
    fn a_dilated_mask_is_wider_than_the_bare_glyph() {
        // Uses whichever face the platform calls default, so the assertion is
        // skipped rather than failed on a machine with no system fonts.
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        let Some(id) = db.query(&fontdb::Query::default()) else {
            return;
        };
        let Some(data) = db.face_source(id).map(|source| source.0.into_font_data()) else {
            return;
        };
        let Some(parsed) = ttf_parser::Face::parse(data.as_ref().as_ref(), 0).ok() else {
            return;
        };
        let Some(glyph) = parsed.glyph_index('中').or_else(|| parsed.glyph_index('M')) else {
            return;
        };
        let bare = raster_glyph(&parsed, glyph.0, 88, 0, 4);
        let ring = raster_glyph(&parsed, glyph.0, 88, 2, 4);
        if let (Some(bare), Some(ring)) = (bare, ring) {
            assert!(ring.width > bare.width);
            assert!(ring.height > bare.height);
        }
    }

    #[test]
    fn the_baseline_is_scaled_with_the_surface() {
        // 20 logical px ascender at 2x device scale plus 3 surface px pad.
        assert_eq!(surface_baseline(20.0, 2.0, 3.0), 43);
        // At 1x the unscaled and scaled formulas agree.
        assert_eq!(surface_baseline(20.0, 1.0, 3.0), 23);
    }

    #[test]
    fn the_surface_keeps_the_ring_at_device_pixel_width() {
        let mut cache = BitmapCache::new();
        let request = SurfaceRequest {
            text: "中",
            color: 0xffffff,
            alpha: 255,
            family: "",
            font_px: 22.0,
            outline_px: 2.0,
            ring_rgb: (0, 0, 0),
        };
        let Some(surface) = cache.surface(&request, 1.0) else {
            // No usable system font on this machine; the geometry is covered
            // by `the_baseline_is_scaled_with_the_surface`.
            return;
        };
        // The ring is requested in device pixels and the surface is now
        // rasterised one pixel per device pixel, so nothing scales it again.
        assert_eq!(surface.inset_x, 2, "the ring width must not be resampled");
        assert_eq!(surface.inset_y, 2);
        assert!((surface.scale - 1.0).abs() < 1.0e-6);
    }

    #[test]
    fn a_missing_glyph_falls_back_to_a_face_that_has_it() {
        let mut fonts = Fonts::new();
        let Some(primary) = fonts.face("").map(|face| face.id) else {
            return;
        };
        let Some(ch) = ['⭐', '中', '文', '😀']
            .into_iter()
            .find(|ch| !fonts.covers(primary, *ch))
        else {
            return;
        };
        if !fonts.db.faces().any(|face| fonts.covers(face.id, ch)) {
            // No installed face covers the character on this machine.
            return;
        }
        let Some(face) = fonts.fallback_for_char("", ch) else {
            panic!("an installed face covers {ch:?}, so the fallback must find it");
        };
        assert_ne!(face, primary);
        assert!(
            fonts.covers(face, ch),
            "the fallback face must actually draw the character"
        );
    }

    #[test]
    fn a_symbol_the_family_lacks_widens_the_line() {
        let mut cache = BitmapCache::new();
        let Some(primary) = cache.fonts.face("").map(|face| face.id) else {
            return;
        };
        if cache.fonts.covers(primary, '⭐')
            || !cache
                .fonts
                .db
                .faces()
                .any(|face| cache.fonts.covers(face.id, '⭐'))
        {
            return;
        }
        let with_symbol = SurfaceRequest {
            text: "⭐0",
            color: 0xffffff,
            alpha: 255,
            family: "",
            font_px: 22.0,
            outline_px: 0.0,
            ring_rgb: (0, 0, 0),
        };
        let without_symbol = SurfaceRequest {
            text: "20",
            ..with_symbol
        };
        let (Some(with_symbol), Some(without_symbol)) = (
            cache.surface(&with_symbol, 1.0),
            cache.surface(&without_symbol, 1.0),
        ) else {
            return;
        };
        assert!(
            with_symbol.image.size(0).width > without_symbol.image.size(0).width,
            "the symbol must reserve its advance instead of being skipped"
        );
    }

    #[test]
    fn the_measured_line_is_as_wide_as_the_painted_surface() {
        let mut cache = BitmapCache::new();
        let request = SurfaceRequest {
            text: "中♡20",
            color: 0xffffff,
            alpha: 255,
            family: "",
            font_px: 22.0,
            outline_px: 0.0,
            ring_rgb: (0, 0, 0),
        };
        let Some(surface) = cache.surface(&request, 1.0) else {
            return;
        };
        let Some(width) = measured_text_width(request.family, request.text, request.font_px, 1.0)
        else {
            return;
        };
        assert_eq!(
            width,
            surface.image.size(0).width.0 as f32,
            "the planner has to reserve the width the bitmap actually paints"
        );
    }
}
