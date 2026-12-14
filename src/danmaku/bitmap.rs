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
use std::sync::Arc;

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
const SURFACE_BUDGET: usize = 512;

/// Glyph masks kept before the oldest is dropped.
const GLYPH_BUDGET: usize = 2048;

/// Font bytes behind the `Arc` `fontdb` hands out, kept so a `ttf_parser` face
/// can borrow them for as long as the cache lives.
type FontBytes = Arc<dyn AsRef<[u8]> + Sync + Send>;

/// One resolved font face, kept alive with the bytes it borrows from.
pub(crate) struct Face {
    id: fontdb::ID,
    data: FontBytes,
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
}

impl Fonts {
    fn new() -> Self {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        Self {
            db,
            face: None,
            requested: String::new(),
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
            let data = self.db.face_source(id)?.0.into_font_data();
            self.face = Some(Face { id, data });
            self.requested = family.to_string();
        }
        self.face.as_ref()
    }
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
    /// Left edge relative to the pen position, in device pixels.
    left: i32,
    /// Top edge relative to the baseline, in device pixels (negative is above).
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
    /// Outline width in device pixels; zero is the body mask.
    outline: u32,
    /// Device scale in quarter-units, for the same reason as `size_q`.
    scale_q: u32,
}

/// The bitmap a single comment turns into.
pub(crate) struct CommentSurface {
    /// Pixels as the compositor samples them, straight (non-premultiplied) RGBA.
    pub(crate) image: Arc<RenderImage>,
    /// Where the text's origin sits inside the surface, in device pixels. The
    /// surface is padded by the ring width on every side, so this is what keeps
    /// the glyph landing where the layout placed it.
    pub(crate) inset_x: u32,
    pub(crate) inset_y: u32,
}

/// Everything one comment's bitmap is decided by.
///
/// A change to any field is a different bitmap; a change to the comment's
/// position is not, which is what makes a cached surface reusable every frame.
pub(crate) struct SurfaceRequest<'a> {
    pub(crate) text: &'a str,
    pub(crate) color: u32,
    pub(crate) alpha: u8,
    pub(crate) family: &'a str,
    pub(crate) font_px: f32,
    pub(crate) outline_px: f32,
    pub(crate) ring_rgb: (u8, u8, u8),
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
    /// The surface is rasterised at device resolution and blitted 1:1, so a
    /// 150% window gets 1.5x pixels instead of a stretched 1x bitmap.
    pub(crate) fn surface(
        &mut self,
        request: &SurfaceRequest<'_>,
        device_scale: f32,
    ) -> Option<Arc<CommentSurface>> {
        let size_q = (request.font_px * 4.0).round() as u32;
        let outline = request.outline_px.round().max(0.0) as u32;
        let scale_q = (device_scale.max(1.0) * 4.0).round() as u32;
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

        let surface = Arc::new(self.rasterise(request, size_q, outline, scale_q)?);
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
        let (face_id, face_data) = {
            let face = match self.fonts.face(request.family) {
                Some(face) => face,
                None => {
                    super::probe::font_miss(request.family);
                    return None;
                }
            };
            (face.id, Arc::clone(&face.data))
        };
        let parsed = ttf_parser::Face::parse(face_data.as_ref().as_ref(), 0).ok()?;

        let units = f32::from(parsed.units_per_em());
        let em = font_px / units;
        let ascender = f32::from(parsed.ascender()) * em;
        let descender = f32::from(parsed.descender()) * em;

        // Lay the line out once: glyph id plus pen position in logical pixels.
        // The ring copy is the same list, so the two passes stay in step.
        let mut pen = 0.0f32;
        let mut laid: Vec<(u16, f32)> = Vec::new();
        for ch in request.text.chars() {
            let advance = parsed
                .glyph_index(ch)
                .and_then(|id| {
                    laid.push((id.0, pen));
                    parsed.glyph_hor_advance(id)
                })
                .map_or(font_px * 0.5, |adv| f32::from(adv) * em);
            pen += advance;
        }
        let advance = pen.max(font_px * 0.25);

        // The ring is dilated by `outline` on every side, so the surface is the
        // text box plus that much padding all round.
        let pad = outline as f32;
        let width = (advance * scale + 2.0 * pad).ceil().max(1.0) as u32;
        let height = ((ascender - descender) * scale + 2.0 * pad).ceil().max(1.0) as u32;
        let mut pixmap = Pixmap::new(width.min(MAX_SURFACE_SIDE), height.min(MAX_SURFACE_SIDE))?;

        let (r, g, b) = (
            ((request.color >> 16) & 0xff) as u8,
            ((request.color >> 8) & 0xff) as u8,
            (request.color & 0xff) as u8,
        );
        // The baseline sits one ascender below the top edge, plus the ring pad.
        let baseline = (ascender + pad).round() as i32;

        if outline > 0 {
            let ring = request.ring_rgb;
            for &(glyph, at) in &laid {
                let mask = self.glyph(&parsed, face_id, glyph, size_q, outline, scale_q)?;
                blit(
                    &mut pixmap,
                    &mask,
                    (at * scale + pad).round() as i32,
                    baseline,
                    ring,
                    request.alpha,
                );
            }
        }
        for &(glyph, at) in &laid {
            let mask = self.glyph(&parsed, face_id, glyph, size_q, 0, scale_q)?;
            blit(
                &mut pixmap,
                &mask,
                (at * scale + pad).round() as i32,
                baseline,
                (r, g, b),
                request.alpha,
            );
        }

        if !pixmap.pixels().iter().any(|p| p.alpha() != 0) {
            super::probe::surface_none();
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
        })
    }

    /// One glyph mask, dilated by `outline` device pixels when asked.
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

/// Rasterise one glyph, optionally dilated by `outline` device pixels.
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
        parsed.outline_glyph(ttf_parser::GlyphId(glyph), &mut sink)?;
    }
    let Some(path) = builder.finish() else {
        super::probe::glyph_none();
        tracing::warn!(
            target: "tiny_player::danmaku",
            glyph,
            size_q,
            "glyph path came back empty"
        );
        return None;
    };
    if path.is_empty() {
        super::probe::glyph_none();
        tracing::warn!(
            target: "tiny_player::danmaku",
            glyph,
            size_q,
            "glyph path is empty"
        );
        return None;
    }
    if !path.bounds().width().is_finite() || !path.bounds().height().is_finite() {
        super::probe::glyph_none();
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

    let mut pixmap = Pixmap::new(width, height)?;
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
        super::probe::mask_empty();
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
}
