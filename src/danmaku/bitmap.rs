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
//!   surface, keyed by font id, glyph id, pixel size and device scale.
//!
//! The glyph level matters because a scrolling lane keeps showing the same
//! glyphs, and the surface level matters because a re-read comment (a seek
//! backwards, a loop) must not be rasterised again. Both are bounded and evict
//! in insertion order, so a long session does not grow without limit.
//!
//! # Outline
//!
//! The outline is a thin outer frame drawn from the same hinted glyph masks as
//! the body. It is not a dilation used as a filled silhouette: only the ring
//! immediately outside the body is painted, behind the body, so dense CJK
//! counters stay open and the glyph keeps its full shape. Deriving the ring
//! from the body mask also keeps it pixel-aligned with GDI hinting and with a
//! synthetic bold face, unlike a separately rasterised vector contour.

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

/// Guard pixels on every side of a comment surface.
///
/// Hinted glyphs can overhang their advance by a pixel, so the raster should
/// never be clipped by the tight measured box. The inset keeps the text origin
/// where the layout put it while the extra pixels stay transparent slack.
const GUARD_PAD: u32 = 1;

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
    /// Whether the cached face is the bold or regular face of that family.
    requested_bold: bool,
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
            requested_bold: false,
            fallbacks: HashMap::new(),
            bytes: HashMap::new(),
        }
    }

    /// The face for `family`, resolving it on first use and on every change.
    ///
    /// A family the system does not carry falls back to the database's default
    /// sans face rather than failing: a comment in the wrong family is a
    /// cosmetic surprise, a comment that does not draw is a bug.
    fn face(&mut self, family: &str, bold: bool) -> Option<&Face> {
        if self.face.is_none() || self.requested != family || self.requested_bold != bold {
            let weight = if bold {
                fontdb::Weight::BOLD
            } else {
                fontdb::Weight::NORMAL
            };
            let id = self
                .db
                .query(&fontdb::Query {
                    families: &[fontdb::Family::Name(family)],
                    weight,
                    ..fontdb::Query::default()
                })
                .or_else(|| {
                    self.db.query(&fontdb::Query {
                        weight,
                        ..fontdb::Query::default()
                    })
                })?;
            let (source, index) = self.db.face_source(id)?;
            let data = source.into_font_data();
            self.bytes.insert(id, (Arc::clone(&data), index));
            self.face = Some(Face { id, data, index });
            self.requested = family.to_string();
            self.requested_bold = bold;
            self.fallbacks.clear();
        }
        self.face.as_ref()
    }

    /// On Windows, resolve the installed family for the GDI hinted rasteriser.
    ///
    /// The requested weight is separate from the face's stored weight: families
    /// without a real bold face (SimHei, SimSun, KaiTi, FangSong and variable
    /// Noto Sans SC among them) resolve to the same face id for both requests,
    /// and GDI only emboldens them when asked for weight 700. A stored weight of
    /// 100 on the variable face also has to be overridden to the 400 the UI
    /// calls regular.
    #[cfg(windows)]
    fn gdi_face(&self, id: fontdb::ID) -> Option<(String, u32)> {
        let info = self.db.face(id)?;
        let family = info.families.first()?.0.clone();
        let italic = u32::from(matches!(
            info.style,
            fontdb::Style::Italic | fontdb::Style::Oblique
        ));
        Some((family, italic))
    }

    /// Whether the selected face is already a real bold face.
    fn face_is_bold(&self, id: fontdb::ID) -> bool {
        self.db.face(id).is_some_and(|info| info.weight.0 >= 600)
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
    fn find_fallback(&self, primary: fontdb::ID, ch: char, bold: bool) -> Option<fontdb::ID> {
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
        let weight = if bold {
            fontdb::Weight::BOLD
        } else {
            fontdb::Weight::NORMAL
        };
        for family in PREFERRED {
            let Some(id) = self.db.query(&fontdb::Query {
                families: &[fontdb::Family::Name(family)],
                weight,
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
    fn fallback_for_char(&mut self, family: &str, bold: bool, ch: char) -> Option<fontdb::ID> {
        let primary = self.face(family, bold)?.id;
        if let Some(cached) = self.fallbacks.get(&ch) {
            return *cached;
        }
        let found = self.find_fallback(primary, ch, bold);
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
    fn layout_line(
        &mut self,
        family: &str,
        bold: bool,
        text: &str,
        font_px: f32,
    ) -> Option<TextLine> {
        let (primary_id, face_data, face_index) = {
            let face = self.face(family, bold)?;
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
            let Some(face_id) = self.fallback_for_char(family, bold, ch) else {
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
    bold: bool,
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
    let line = fonts.layout_line(family, bold, text, font_px)?;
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

/// One glyph's alpha coverage.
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
    /// Whether the mask was rasterised for a bold request. Families without a
    /// separate bold face share one face id between regular and bold, so the
    /// face id alone would make both requests reuse the first mask.
    bold: bool,
    /// Pixel size in quarter-pixels, so the key is an integer instead of a float.
    size_q: u32,
    /// Raster scale in quarter-units, for the same reason as `size_q`.
    scale_q: u32,
}

/// The bitmap a single comment turns into.
pub(crate) struct CommentSurface {
    /// Pixels as the compositor samples them, straight (non-premultiplied)
    /// BGRA. The bitmap is rasterised at one pixel per device pixel, so a moving
    /// comment is blitted 1:1 and the compositor's bilinear sampler reads each
    /// texel at its centre instead of interpolating between them.
    pub(crate) image: Arc<RenderImage>,
    /// Where the text's origin sits inside the surface, in surface pixels. The
    /// surface is padded by the ring width and the guard pixels on every side,
    /// so this is what keeps the glyph landing where the layout placed it.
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
    pub(crate) bold: bool,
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
    bold: bool,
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
            bold: request.bold,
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
            .layout_line(request.family, request.bold, request.text, font_px)?;
        let TextLine {
            glyphs: laid,
            ascender,
            descender,
            advance,
        } = line;

        // The outer frame overhangs the glyph contours, so the surface keeps
        // a margin plus a transparent guard on all sides.
        let pad = outline as f32;
        let guard = GUARD_PAD as f32;
        let width =
            ((advance * scale + 2.0 * pad).ceil().max(1.0) as u32).saturating_add(2 * GUARD_PAD);
        let height = (((ascender - descender) * scale + 2.0 * pad).ceil().max(1.0) as u32)
            .saturating_add(2 * GUARD_PAD);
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
        // The baseline sits one ascender below the top edge, plus the outline
        // margin and the guard.
        let baseline = surface_baseline(ascender, scale, pad);

        let mut masks = Vec::with_capacity(laid.len());
        for laid in &laid {
            let Some(mask) =
                self.glyph_for_face(laid.face, laid.glyph, request.bold, size_q, scale_q)
            else {
                tracing::warn!(
                    target: "tiny_player::danmaku",
                    stage = "body-glyph",
                    glyph = laid.glyph,
                    face = ?laid.face,
                    bold = request.bold,
                    size_q,
                    scale_q,
                    text = ?request.text,
                    "a body glyph rejected the whole comment"
                );
                return None;
            };
            masks.push((laid, mask));
        }

        let pen_x = |laid: &LaidGlyph| (laid.at * scale + pad + guard).round() as i32;

        if outline > 0 {
            // Paint only the outer ring of the same hinted body mask, then put
            // the body on top. The ring has the body pixels cleared, so a
            // semi-transparent comment is not darkened from underneath, and the
            // frame follows GDI hinting and synthetic bold exactly.
            for (laid, mask) in &masks {
                let ring = outline_mask(mask, outline);
                blit(
                    &mut pixmap,
                    &ring,
                    pen_x(laid),
                    baseline,
                    request.ring_rgb,
                    request.alpha,
                );
            }
        }
        for (laid, mask) in &masks {
            blit(
                &mut pixmap,
                mask,
                pen_x(laid),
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
            image: Arc::new(RenderImage::new([Frame::new(to_bgra(&pixmap))])),
            inset_x: pad.round() as u32 + GUARD_PAD,
            inset_y: pad.round() as u32 + GUARD_PAD,
            scale,
        })
    }

    /// One glyph mask from whichever face carries the glyph.
    ///
    /// Windows asks GDI for a hinted grayscale mask at the exact pixel height;
    /// unhinted outline rasterisation stays as the fallback elsewhere and when
    /// GDI does not carry the face.
    fn glyph_for_face(
        &mut self,
        face_id: fontdb::ID,
        glyph: u16,
        bold: bool,
        size_q: u32,
        scale_q: u32,
    ) -> Option<Arc<GlyphMask>> {
        let key = GlyphKey {
            face: face_id,
            glyph,
            bold,
            size_q,
            scale_q,
        };
        if let Some(mask) = self.glyphs.get(&key) {
            return Some(Arc::clone(mask));
        }

        #[cfg(windows)]
        let hinted = self.fonts.gdi_face(face_id).and_then(|(family, italic)| {
            let font_px = size_q as f32 / 4.0;
            let scale = scale_q as f32 / 4.0;
            let pixel_height = (font_px * scale).round().max(1.0) as i32;
            // Ask GDI for the weight the user selected, not the weight the
            // sampled face happens to store. GDI selects a real bold face
            // where one exists and emboldens the same face where it does
            // not; passing the stored 400 made both requests identical.
            let weight = if bold { 700 } else { 400 };
            gdi_glyph_mask(&family, weight, italic, glyph, pixel_height)
        });
        #[cfg(not(windows))]
        let hinted: Option<GlyphMask> = None;

        let mask = match hinted {
            Some(mask) => Arc::new(mask),
            None => {
                let (data, index) = self.fonts.face_bytes(face_id)?;
                let parsed = ttf_parser::Face::parse(data.as_ref().as_ref(), index).ok()?;
                let mask = raster_glyph(&parsed, glyph, size_q, scale_q)?;
                if bold && !self.fonts.face_is_bold(face_id) {
                    // No GDI to synthesise a bold face: thicken the unhinted
                    // mask horizontally by one pixel, like GDI's synthetic bold.
                    Arc::new(embolden_mask(&mask))
                } else {
                    Arc::new(mask)
                }
            }
        };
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
    (ascender * scale + pad + GUARD_PAD as f32).round() as i32
}

/// Build one glyph's outline path, scaled to surface pixels relative to the
/// baseline. `None` means the face has no outline for this glyph (`.notdef`,
/// bitmap glyphs, or joiner-like codepoints); the caller skips it.
fn glyph_path(parsed: &ttf_parser::Face<'_>, glyph: u16, em: f32) -> Option<tiny_skia::Path> {
    let mut builder = PathBuilder::new();
    let mut sink = OutlineSink {
        builder: &mut builder,
        scale: em,
    };
    parsed.outline_glyph(ttf_parser::GlyphId(glyph), &mut sink)?;
    let path = builder.finish()?;
    if path.is_empty() {
        return None;
    }
    Some(path)
}

/// A glyph's outer frame: the body mask dilated by `radius`, with the body
/// pixels cleared so the outline never darkens the glyph from underneath.
fn outline_mask(mask: &GlyphMask, radius: u32) -> GlyphMask {
    if radius == 0 || mask.width == 0 || mask.height == 0 {
        return GlyphMask {
            width: if radius == 0 { mask.width } else { 0 },
            height: if radius == 0 { mask.height } else { 0 },
            coverage: if radius == 0 {
                mask.coverage.clone()
            } else {
                Vec::new()
            },
            left: mask.left - radius as i32,
            top: mask.top - radius as i32,
        };
    }
    let r = radius as i32;
    // A slightly rounded dilation: for 1 px this is the eight neighbours, for
    // 2 px it omits the diagonal corners, which reads as a rounder frame.
    let reach = radius * radius + radius;
    let mut offsets = Vec::new();
    for dy in -r..=r {
        for dx in -r..=r {
            if (dx * dx + dy * dy) as u32 <= reach {
                offsets.push((dx, dy));
            }
        }
    }
    let width = mask.width + 2 * radius;
    let height = mask.height + 2 * radius;
    let mut coverage = vec![0u8; (width * height) as usize];
    for y in 0..mask.height as i32 {
        for x in 0..mask.width as i32 {
            let value = mask.coverage[y as usize * mask.width as usize + x as usize];
            if value == 0 {
                continue;
            }
            for &(dx, dy) in &offsets {
                let nx = x + r + dx;
                let ny = y + r + dy;
                let index = ny as usize * width as usize + nx as usize;
                coverage[index] = coverage[index].max(value);
            }
        }
    }
    // Keep the body itself transparent in the ring layer; the body is painted
    // on top with its own colour and opacity.
    for y in 0..mask.height as i32 {
        for x in 0..mask.width as i32 {
            let value = mask.coverage[y as usize * mask.width as usize + x as usize];
            if value != 0 {
                coverage[(y + r) as usize * width as usize + (x + r) as usize] = 0;
            }
        }
    }
    GlyphMask {
        width,
        height,
        coverage,
        left: mask.left - r,
        top: mask.top - r,
    }
}

/// Synthesise a bold weight by spreading each coverage pixel one pixel to the
/// right. Used only when no GDI and no real bold face is available.
fn embolden_mask(mask: &GlyphMask) -> GlyphMask {
    if mask.width == 0 || mask.height == 0 {
        return GlyphMask {
            width: mask.width,
            height: mask.height,
            coverage: mask.coverage.clone(),
            left: mask.left,
            top: mask.top,
        };
    }
    let width = mask.width + 1;
    let mut coverage = vec![0u8; (width * mask.height) as usize];
    for y in 0..mask.height {
        for x in 0..mask.width {
            let value = mask.coverage[y as usize * mask.width as usize + x as usize];
            if value == 0 {
                continue;
            }
            let index = y as usize * width as usize + x as usize;
            coverage[index] = coverage[index].max(value);
            coverage[index + 1] = coverage[index + 1].max(value);
        }
    }
    GlyphMask {
        width,
        height: mask.height,
        coverage,
        left: mask.left,
        top: mask.top,
    }
}

/// Rasterise one glyph into an alpha coverage mask.
fn raster_glyph(
    parsed: &ttf_parser::Face<'_>,
    glyph: u16,
    size_q: u32,
    scale_q: u32,
) -> Option<GlyphMask> {
    let font_px = size_q as f32 / 4.0;
    let scale = scale_q as f32 / 4.0;
    let em = font_px * scale / f32::from(parsed.units_per_em());

    let Some(path) = glyph_path(parsed, glyph, em) else {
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
    };
    let bounds = path.bounds();
    if !bounds.width().is_finite() || !bounds.height().is_finite() {
        tracing::warn!(
            target: "tiny_player::danmaku",
            glyph,
            size_q,
            "glyph path has no finite bounds"
        );
        return None;
    }

    let left = bounds.left().floor();
    let top = bounds.top().floor();
    let width = bounds.width().ceil().max(1.0) as u32;
    let height = bounds.height().ceil().max(1.0) as u32;

    let Some(mut pixmap) = Pixmap::new(width, height) else {
        tracing::warn!(
            target: "tiny_player::danmaku",
            stage = "glyph-pixmap",
            glyph,
            size_q,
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

    let coverage: Vec<u8> = pixmap.pixels().iter().map(|p| p.alpha()).collect();
    if !coverage.iter().any(|c| *c != 0) {
        tracing::warn!(
            target: "tiny_player::danmaku",
            glyph,
            size_q,
            scale_q,
            em,
            width,
            height,
            "glyph mask is empty"
        );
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

/// Pixmap to the straight BGRA buffer the compositor samples.
///
/// `tiny_skia` stores premultiplied RGBA; GPUI's `RenderImage` samples straight
/// BGRA, so the colour channels are reversed as well as unpremultiplied.
fn to_bgra(pixmap: &Pixmap) -> RgbaImage {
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
            un(from.blue()),
            un(from.green()),
            un(from.red()),
            from.alpha(),
        ]);
    }
    image
}

#[cfg(windows)]
fn gdi_glyph_mask(
    family: &str,
    weight: i32,
    italic: u32,
    glyph: u16,
    pixel_height: i32,
) -> Option<GlyphMask> {
    use windows::Win32::Graphics::Gdi::{
        ANTIALIASED_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateFontW, DEFAULT_CHARSET,
        DeleteDC, DeleteObject, FF_DONTCARE, FIXED, GET_GLYPH_OUTLINE_FORMAT, GGO_GLYPH_INDEX,
        GGO_GRAY8_BITMAP, GLYPHMETRICS, GetGlyphOutlineW, MAT2, OUT_TT_PRECIS, SelectObject,
    };
    use windows::core::PCWSTR;

    unsafe {
        let dc = CreateCompatibleDC(None);
        let name: Vec<u16> = family.encode_utf16().chain(std::iter::once(0)).collect();
        let font = CreateFontW(
            -pixel_height,
            0,
            0,
            0,
            weight,
            italic,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_TT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            FF_DONTCARE.0 as u32,
            PCWSTR(name.as_ptr()),
        );
        let previous = SelectObject(dc, font.into());
        let identity = FIXED { fract: 0, value: 1 };
        let mat2 = MAT2 {
            eM11: identity,
            eM12: FIXED::default(),
            eM21: FIXED::default(),
            eM22: identity,
        };
        let mut metrics = GLYPHMETRICS::default();
        let format = GET_GLYPH_OUTLINE_FORMAT(GGO_GRAY8_BITMAP.0 | GGO_GLYPH_INDEX.0);
        let size = GetGlyphOutlineW(dc, u32::from(glyph), format, &mut metrics, 0, None, &mat2);
        if size == 0 {
            let _ = SelectObject(dc, previous);
            let _ = DeleteObject(font.into());
            let _ = DeleteDC(dc);
            return Some(GlyphMask {
                width: 0,
                height: 0,
                coverage: Vec::new(),
                left: 0,
                top: 0,
            });
        }
        if size == u32::MAX {
            let _ = SelectObject(dc, previous);
            let _ = DeleteObject(font.into());
            let _ = DeleteDC(dc);
            return None;
        }
        let mut buffer = vec![0u8; size as usize];
        let copied = GetGlyphOutlineW(
            dc,
            u32::from(glyph),
            format,
            &mut metrics,
            size,
            Some(buffer.as_mut_ptr().cast()),
            &mat2,
        );
        let _ = SelectObject(dc, previous);
        let _ = DeleteObject(font.into());
        let _ = DeleteDC(dc);
        if copied == u32::MAX || copied != size {
            return None;
        }
        let width = metrics.gmBlackBoxX;
        let height = metrics.gmBlackBoxY;
        let stride = ((width + 3) & !3) as usize;
        if buffer.len() < stride * height as usize {
            return None;
        }
        let mut coverage = vec![0u8; (width * height) as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                coverage[y * width as usize + x] =
                    (u32::from(buffer[y * stride + x]) * 255 / 64).min(255) as u8;
            }
        }
        Some(GlyphMask {
            width,
            height,
            coverage,
            left: metrics.gmptGlyphOrigin.x,
            top: -metrics.gmptGlyphOrigin.y,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surfaces_are_straight_bgra() {
        let mut pixmap = Pixmap::new(1, 1).unwrap();
        pixmap.pixels_mut()[0] =
            tiny_skia::PremultipliedColorU8::from_rgba(51, 102, 204, 255).unwrap();
        let image = to_bgra(&pixmap);
        assert_eq!(image.as_raw(), &[204, 102, 51, 255]);
    }

    #[test]
    fn the_baseline_is_scaled_with_the_surface() {
        // 20 logical px ascender at 2x device scale plus 3 surface px pad and
        // the one-pixel guard.
        assert_eq!(surface_baseline(20.0, 2.0, 3.0), 44);
        // At 1x the unscaled and scaled formulas agree.
        assert_eq!(surface_baseline(20.0, 1.0, 3.0), 24);
    }

    #[test]
    fn bold_requests_paint_a_heavier_face() {
        use crate::danmaku::settings::FONT_FAMILIES;
        let mut cache = BitmapCache::new();
        let families = std::iter::once("").chain(FONT_FAMILIES.iter().map(|preset| preset.name));
        for family in families {
            let regular = SurfaceRequest {
                text: "弹幕",
                color: 0xffffff,
                alpha: 255,
                family,
                bold: false,
                font_px: 22.0,
                outline_px: 0.0,
                ring_rgb: (0, 0, 0),
            };
            let bold = SurfaceRequest {
                bold: true,
                ..regular
            };
            let (Some(regular), Some(bold)) =
                (cache.surface(&regular, 1.0), cache.surface(&bold, 1.0))
            else {
                return;
            };
            assert_ne!(
                regular.image.as_bytes(0),
                bold.image.as_bytes(0),
                "the bold switch has to reach the face the glyphs are rasterised from for {family:?}"
            );
        }
    }

    #[test]
    fn the_surface_keeps_the_ring_at_device_pixel_width() {
        let mut cache = BitmapCache::new();
        let request = SurfaceRequest {
            text: "中",
            color: 0xffffff,
            alpha: 255,
            family: "",
            bold: false,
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
        // One guard pixel is added on every side.
        assert_eq!(
            surface.inset_x,
            2 + GUARD_PAD,
            "the ring width must not be resampled"
        );
        assert_eq!(surface.inset_y, 2 + GUARD_PAD);
        assert!((surface.scale - 1.0).abs() < 1.0e-6);
    }

    #[test]
    fn an_outline_draws_a_contour_while_keeping_the_body_visible() {
        let mut cache = BitmapCache::new();
        let bare = SurfaceRequest {
            text: "中",
            color: 0xffffff,
            alpha: 255,
            family: "",
            bold: true,
            font_px: 22.0,
            outline_px: 0.0,
            ring_rgb: (0, 0, 0),
        };
        let outlined = SurfaceRequest {
            outline_px: 1.0,
            ..bare
        };
        let (Some(bare), Some(outlined)) =
            (cache.surface(&bare, 1.0), cache.surface(&outlined, 1.0))
        else {
            return;
        };
        let count = |surface: &CommentSurface| -> (usize, usize) {
            let raw = surface.image.as_bytes(0).expect("frame 0 exists");
            let mut dark = 0;
            let mut light = 0;
            for pixel in raw.as_chunks::<4>().0 {
                let luma = (u16::from(pixel[0]) + u16::from(pixel[1]) + u16::from(pixel[2])) / 3;
                if pixel[3] >= 64 && luma < 64 {
                    dark += 1;
                } else if pixel[3] >= 180 && luma > 180 {
                    light += 1;
                }
            }
            (dark, light)
        };
        let (bare_dark, bare_light) = count(&bare);
        let (outlined_dark, outlined_light) = count(&outlined);
        assert_eq!(
            bare_dark, 0,
            "the bare white glyph should have no dark pixels"
        );
        assert!(bare_light > 0, "the bare glyph should paint its body");
        assert!(
            outlined_dark > 0,
            "the outline must draw a dark contour around the glyph"
        );
        assert!(
            outlined_light > 0,
            "the outline must not swallow the outlined glyph's body"
        );
    }

    #[test]
    fn a_missing_glyph_falls_back_to_a_face_that_has_it() {
        let mut fonts = Fonts::new();
        let Some(primary) = fonts.face("", false).map(|face| face.id) else {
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
        let Some(face) = fonts.fallback_for_char("", false, ch) else {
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
        let Some(primary) = cache.fonts.face("", false).map(|face| face.id) else {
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
            bold: false,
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
            bold: false,
            font_px: 22.0,
            outline_px: 0.0,
            ring_rgb: (0, 0, 0),
        };
        let Some(surface) = cache.surface(&request, 1.0) else {
            return;
        };
        let Some(width) = measured_text_width(
            request.family,
            request.bold,
            request.text,
            request.font_px,
            1.0,
        ) else {
            return;
        };
        assert_eq!(
            width + 2.0 * GUARD_PAD as f32,
            surface.image.size(0).width.0 as f32,
            "the planner has to reserve the width the bitmap actually paints"
        );
    }

    #[test]
    fn outline_mask_keeps_the_body_clear_and_frames_it() {
        let mask = GlyphMask {
            width: 3,
            height: 3,
            coverage: vec![0, 0, 0, 0, 255, 0, 0, 0, 0],
            left: 5,
            top: 7,
        };
        let ring = outline_mask(&mask, 1);
        assert_eq!((ring.width, ring.height), (5, 5));
        assert_eq!((ring.left, ring.top), (4, 6));
        // The body pixel stays transparent in the ring layer.
        assert_eq!(ring.coverage[2 * 5 + 2], 0);
        // Its four edge neighbours and corners are part of the outer frame.
        assert_eq!(ring.coverage[2 * 5 + 1], 255);
        assert_eq!(ring.coverage[7], 255);
        assert_eq!(ring.coverage[6], 255);
        // The frame does not extend past the requested one-pixel distance.
        assert_eq!(ring.coverage[0], 0);
    }

    #[test]
    fn embolden_mask_spreads_coverage_one_pixel_right() {
        let mask = GlyphMask {
            width: 2,
            height: 1,
            coverage: vec![10, 80],
            left: 0,
            top: 0,
        };
        let bold = embolden_mask(&mask);
        assert_eq!((bold.width, bold.height), (3, 1));
        assert_eq!(bold.coverage, vec![10, 80, 80]);
    }
}
