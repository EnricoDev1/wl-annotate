//! Rendering: convert the frozen screencopy into a tiny-skia pixmap, draw pen
//! strokes on a transparent overlay, composite, and write back to SHM.

use std::path::Path;
use tiny_skia::{
    FilterQuality, LineCap, LineJoin, Paint, PathBuilder, Pixmap, PixmapPaint, Stroke, Transform,
};
use wayland_client::protocol::wl_shm::Format;
use wayland_client::WEnum;

/// Raw pixels captured from the screen (SHM buffer contents).
#[derive(Clone)]
pub struct CapturedImage {
    pub data: Vec<u8>,
    pub format: Format,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub y_invert: bool,
}

impl CapturedImage {
    pub fn format_value(format: WEnum<Format>) -> Option<Format> {
        match format {
            WEnum::Value(f) => Some(f),
            WEnum::Unknown(_) => None,
        }
    }

    /// Convert to a premultiplied-RGBA pixmap at native capture resolution.
    /// Returns None for unsupported formats.
    pub fn to_pixmap(&self) -> Option<Pixmap> {
        let mut pm = Pixmap::new(self.width, self.height)?;
        let dst = pm.data_mut();
        let w = self.width as usize;
        let h = self.height as usize;
        let stride = self.stride as usize;
        for y in 0..h {
            let sy = if self.y_invert { h - 1 - y } else { y };
            let src_row = &self.data[sy * stride..sy * stride + w * 4];
            let dst_row = &mut dst[y * w * 4..(y + 1) * w * 4];
            for x in 0..w {
                let s = &src_row[x * 4..x * 4 + 4];
                // wl_shm 32-bit formats, little-endian byte order in memory:
                //   argb8888/xrgb8888 -> [B, G, R, A], abgr8888/xbgr8888 -> [R, G, B, A]
                let (r, g, b, a) = match self.format {
                    Format::Argb8888 => (s[2], s[1], s[0], s[3]),
                    Format::Xrgb8888 => (s[2], s[1], s[0], 255),
                    Format::Abgr8888 => (s[0], s[1], s[2], s[3]),
                    Format::Xbgr8888 => (s[0], s[1], s[2], 255),
                    _ => return None,
                };
                let (r, g, b) = if a == 255 {
                    (r, g, b)
                } else {
                    (
                        (r as u32 * a as u32 / 255) as u8,
                        (g as u32 * a as u32 / 255) as u8,
                        (b as u32 * a as u32 / 255) as u8,
                    )
                };
                let d = &mut dst_row[x * 4..x * 4 + 4];
                d[0] = r;
                d[1] = g;
                d[2] = b;
                d[3] = a;
            }
        }
        Some(pm)
    }
}

/// A dirty rectangle in buffer pixel coordinates (x, y, w, h).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// One recorded pen segment, buffer pixel coordinates.
#[derive(Clone, Copy, Debug)]
pub struct Seg {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub pen: f32,
    pub color: [u8; 4],
}

/// One undoable action.
pub enum Action {
    /// All segments of one drag (button press -> release).
    Draw(Vec<Seg>),
    /// A full clear; undoing it restores everything drawn before it.
    Clear,
}

/// A drawing surface: the frozen background with strokes painted directly on
/// top. Segments are rendered into a small scratch pixmap bounded to the
/// stroke's bounding box and blitted back, so a pointer motion only touches a
/// handful of pixels instead of recompositing the whole frame.
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    bg: Pixmap,
    frame: Pixmap,
    history: Vec<Action>,
    /// Actions removed by undo, restored by redo.
    redo_stack: Vec<Action>,
    /// Segments of the drag in progress (since button press).
    current: Option<Vec<Seg>>,
    /// Frame as it was before the drag in progress, plus every completed
    /// pen/color group of that drag baked in. Translucent (highlighter)
    /// strokes re-composite each motion's small dirty rect from this base, so
    /// overlapping joints never darken - without re-stroking the whole drag.
    pre_drag: Option<Pixmap>,
    /// Opaque coverage of the translucent group being drawn: segment strokes
    /// at full alpha, composited onto the dirty rect once per motion.
    hl_cov: Option<Pixmap>,
    /// The (pen, color) of the group currently accumulating in `hl_cov`.
    hl_group: Option<(f32, [u8; 4])>,
}

/// Paint one segment into `frame` (buffer pixels), clipped to the canvas.
/// Paint one segment into `frame` (canvas coordinates), clipped to the canvas.
fn paint_seg(frame: &mut Pixmap, seg: &Seg, width: u32, height: u32) -> Option<DirtyRect> {
    paint_seg_at(frame, seg, width, height, 0, 0)
}

/// Paint one segment with its coordinates offset by (-ox, -oy), clipped to a
/// `width` x `height` target. Used to paint into bbox-sized scratch pixmaps.
fn paint_seg_at(
    frame: &mut Pixmap,
    seg: &Seg,
    width: u32,
    height: u32,
    ox: i32,
    oy: i32,
) -> Option<DirtyRect> {
    let margin = seg.pen.max(0.5) / 2.0 + 3.0;
    // clip in canvas space: the target holds the canvas region [ox, ox+w] x [oy, oy+h]
    let min_x = (seg.x0.min(seg.x1) - margin).floor().max(ox as f32) as i32;
    let min_y = (seg.y0.min(seg.y1) - margin).floor().max(oy as f32) as i32;
    let max_x =
        (seg.x0.max(seg.x1) + margin).ceil().min((ox + width as i32) as f32) as i32;
    let max_y =
        (seg.y0.max(seg.y1) + margin).ceil().min((oy + height as i32) as f32) as i32;
    let (bw, bh) = (max_x - min_x, max_y - min_y);
    if bw <= 0 || bh <= 0 {
        return None;
    }
    let mut scratch = Pixmap::new(bw as u32, bh as u32)?;
    let mut pb = PathBuilder::new();
    pb.move_to(seg.x0 - min_x as f32, seg.y0 - min_y as f32);
    pb.line_to(seg.x1 - min_x as f32, seg.y1 - min_y as f32);
    let path = pb.finish()?;
    let mut paint = Paint::default();
    paint.set_color_rgba8(seg.color[0], seg.color[1], seg.color[2], seg.color[3]);
    paint.anti_alias = true;
    let stroke = Stroke {
        width: seg.pen.max(0.5),
        miter_limit: 4.0,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        dash: None,
    };
    scratch
        .as_mut()
        .stroke_path(&path, &paint, &stroke, Transform::default(), None);
    frame.as_mut().draw_pixmap(
        min_x - ox,
        min_y - oy,
        scratch.as_ref(),
        &PixmapPaint::default(),
        Transform::default(),
        None,
    );
    Some(DirtyRect { x: min_x, y: min_y, w: bw as u32, h: bh as u32 })
}

/// Bounding box (canvas coordinates) of a group of segments, with the same
/// stroke margin paint_seg uses.
fn group_rect(segs: &[Seg], width: u32, height: u32) -> Option<DirtyRect> {
    let first = segs.first()?;
    let margin = first.pen.max(0.5) / 2.0 + 3.0;
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for s in segs {
        min_x = min_x.min(s.x0.min(s.x1));
        min_y = min_y.min(s.y0.min(s.y1));
        max_x = max_x.max(s.x0.max(s.x1));
        max_y = max_y.max(s.y0.max(s.y1));
    }
    let min_x = (min_x - margin).floor().max(0.0) as i32;
    let min_y = (min_y - margin).floor().max(0.0) as i32;
    let max_x = (max_x + margin).ceil().min(width as f32) as i32;
    let max_y = (max_y + margin).ceil().min(height as f32) as i32;
    let (bw, bh) = (max_x - min_x, max_y - min_y);
    if bw <= 0 || bh <= 0 {
        return None;
    }
    Some(DirtyRect { x: min_x, y: min_y, w: bw as u32, h: bh as u32 })
}

/// Composite a translucent group (one pen/color run) onto `base` with uniform
/// alpha: paint the segments OPAQUE into a scratch coverage pixmap, then blend
/// the whole coverage once at the group's alpha. Compositing once is what keeps
/// the alpha uniform where segments overlap. `base` holds the canvas region
/// [rect.x, rect.x + rect.w] x [rect.y, ...]; segments are painted at their
/// canvas coordinates offset into that region.
fn composite_group(base: &mut Pixmap, group: &[Seg], rect: &DirtyRect) {
    let Some(first) = group.first() else { return };
    let opacity = first.color[3] as f32 / 255.0;
    let Some(mut cov) = Pixmap::new(rect.w, rect.h) else { return };
    let mut cseg;
    for seg in group {
        cseg = *seg;
        cseg.color = [seg.color[0], seg.color[1], seg.color[2], 255];
        paint_seg_at(&mut cov, &cseg, rect.w, rect.h, rect.x, rect.y);
    }
    base.as_mut().draw_pixmap(
        0,
        0,
        cov.as_ref(),
        &PixmapPaint { opacity, ..PixmapPaint::default() },
        Transform::default(),
        None,
    );
}

/// Split segments into maximal runs sharing pen and color (a drag can switch
/// color or pen mode mid-way via keys).
fn split_groups(segs: &[Seg]) -> Vec<&[Seg]> {
    let mut groups = Vec::new();
    let mut start = 0;
    for i in 1..=segs.len() {
        let boundary = i == segs.len()
            || segs[i].pen != segs[start].pen
            || segs[i].color != segs[start].color;
        if boundary {
            groups.push(&segs[start..i]);
            start = i;
        }
    }
    groups
}

impl Canvas {
    /// Build a canvas of `width`x`height` (buffer pixels) from a captured image.
    /// When the sizes already match, the capture is used as-is (the common case
    /// with fractional scaling: buffer = native capture, viewport = logical
    /// size). Otherwise the image is resampled with a high-quality filter.
    pub fn new(img: &CapturedImage, width: u32, height: u32) -> Option<Canvas> {
        let src = img.to_pixmap()?;
        let frame = if width == img.width && height == img.height {
            src
        } else {
            let mut frame = Pixmap::new(width, height)?;
            let sx = width as f32 / img.width as f32;
            let sy = height as f32 / img.height as f32;
            frame.as_mut().draw_pixmap(
                0,
                0,
                src.as_ref(),
                &PixmapPaint {
                    quality: FilterQuality::Bicubic,
                    ..PixmapPaint::default()
                },
                Transform::from_scale(sx, sy),
                None,
            );
            frame
        };
        let bg = frame.clone();
        Some(Canvas {
            width,
            height,
            bg,
            frame,
            history: Vec::new(),
            redo_stack: Vec::new(),
            current: None,
            pre_drag: None,
            hl_cov: None,
            hl_group: None,
        })
    }

    /// Start a new undo step (called on button press). Any new action
    /// invalidates the redo history.
    pub fn begin_step(&mut self) {
        self.end_step(); // commit a dangling step if any
        self.redo_stack.clear();
        self.current = Some(Vec::new());
        self.pre_drag = None;
        self.hl_cov = None;
        self.hl_group = None;
    }

    /// Commit the drag in progress to the undo history (button release).
    pub fn end_step(&mut self) {
        if let Some(step) = self.current.take() {
            if !step.is_empty() {
                self.history.push(Action::Draw(step));
            }
        }
        self.pre_drag = None;
        self.hl_cov = None;
        self.hl_group = None;
    }

    /// Bake the accumulated coverage of the current translucent group into
    /// the base, so the next group composites on top of its result.
    fn bake_group(&mut self) {
        if let (Some(base), Some(cov), Some((_, color))) =
            (self.pre_drag.as_mut(), self.hl_cov.take(), self.hl_group.take())
        {
            let opacity = color[3] as f32 / 255.0;
            base.as_mut().draw_pixmap(
                0,
                0,
                cov.as_ref(),
                &PixmapPaint { opacity, ..PixmapPaint::default() },
                Transform::default(),
                None,
            );
        }
    }

    /// Draw one pen segment (buffer pixel coordinates) and return the region
    /// of the canvas that changed. Returns None if nothing was drawn.
    ///
    /// Opaque strokes paint directly into the frame. Translucent strokes
    /// (highlighter, color[3] < 255) would darken where segments overlap, so
    /// they accumulate in an opaque coverage layer and each motion blends
    /// only the new segment's dirty rect from the pre-drag base: uniform
    /// alpha at the joints, cost proportional to the new segment, not to the
    /// drag length.
    pub fn stroke_segment(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        pen: f32,
        color: [u8; 4],
    ) -> Option<DirtyRect> {
        let seg = Seg { x0, y0, x1, y1, pen, color };
        if let Some(step) = self.current.as_mut() {
            step.push(seg);
        }
        if color[3] == 255 {
            if self.pre_drag.is_some() {
                // opaque stroke inside a drag that already has translucent
                // content: it must be part of the base for later groups
                self.bake_group();
                let base = self.pre_drag.as_mut().unwrap();
                paint_seg(base, &seg, self.width, self.height);
            }
            return paint_seg(&mut self.frame, &seg, self.width, self.height);
        }
        // translucent
        if self.pre_drag.is_none() {
            self.pre_drag = Some(self.frame.clone());
        }
        if self.hl_group != Some((pen, color)) {
            self.bake_group();
            self.hl_cov = Some(Pixmap::new(self.width, self.height)?);
            self.hl_group = Some((pen, color));
        }
        let cov = self.hl_cov.as_mut().unwrap();
        let mut cseg = seg;
        cseg.color = [color[0], color[1], color[2], 255];
        let rect = paint_seg(cov, &cseg, self.width, self.height)?;
        let ir = tiny_skia::IntRect::from_xywh(rect.x, rect.y, rect.w, rect.h)?;
        let opacity = color[3] as f32 / 255.0;
        let mut region = self.pre_drag.as_ref()?.clone_rect(ir)?;
        let cov_rect = cov.clone_rect(ir)?;
        region.as_mut().draw_pixmap(
            0,
            0,
            cov_rect.as_ref(),
            &PixmapPaint { opacity, ..PixmapPaint::default() },
            Transform::default(),
            None,
        );
        self.frame.as_mut().draw_pixmap(
            rect.x,
            rect.y,
            region.as_ref(),
            &PixmapPaint::default(),
            Transform::default(),
            None,
        );
        Some(rect)
    }

    /// Erase all strokes, restoring the frozen background. Returns the region
    /// of the canvas that changed (the whole canvas). Recorded in the undo
    /// history: undo right after restores everything. A new clear invalidates
    /// the redo history.
    pub fn clear(&mut self) -> DirtyRect {
        self.end_step();
        self.redo_stack.clear();
        self.history.push(Action::Clear);
        self.frame = self.bg.clone();
        DirtyRect { x: 0, y: 0, w: self.width, h: self.height }
    }

    /// Undo the last action (one drag or one clear). Rebuilds the frame by
    /// replaying the remaining history over the frozen background. Returns
    /// the damaged region, or None if there is nothing left to undo.
    /// The undone action is kept for redo().
    pub fn undo(&mut self) -> Option<DirtyRect> {
        self.end_step();
        let popped = self.history.pop()?;
        self.redo_stack.push(popped);
        self.rebuild_from_history();
        Some(DirtyRect { x: 0, y: 0, w: self.width, h: self.height })
    }

    /// Redo the action most recently undone. Returns the damaged region, or
    /// None if there is nothing to redo.
    pub fn redo(&mut self) -> Option<DirtyRect> {
        self.end_step();
        let popped = self.redo_stack.pop()?;
        self.history.push(popped);
        self.rebuild_from_history();
        Some(DirtyRect { x: 0, y: 0, w: self.width, h: self.height })
    }

    /// Take the undo/redo history out of the canvas, leaving it empty. Used to
    /// keep annotations across a deactivate/activate cycle within the same
    /// daemon: the segments are replayed over the next fresh capture by
    /// restore().
    pub fn take_history(&mut self) -> (Vec<Action>, Vec<Action>) {
        self.end_step();
        (
            std::mem::take(&mut self.history),
            std::mem::take(&mut self.redo_stack),
        )
    }

    /// Restore a history taken by take_history() into this canvas (built over
    /// a fresh capture of the same geometry) and replay it. Undo/redo work on
    /// the restored history as usual. Returns true if anything was restored.
    pub fn restore(&mut self, history: Vec<Action>, redo: Vec<Action>) -> bool {
        if history.is_empty() && redo.is_empty() {
            return false;
        }
        self.history = history;
        self.redo_stack = redo;
        self.rebuild_from_history();
        true
    }

    /// frame = background + replay of the full history.
    fn rebuild_from_history(&mut self) {
        let mut frame = self.bg.clone();
        for action in &self.history {
            match action {
                Action::Draw(segs) => {
                    if segs.iter().any(|s| s.color[3] < 255) {
                        // mirror live drawing exactly: start from the region
                        // as it was before the drag, then composite each
                        // pen/color group once, so undo/redo and session
                        // restore are byte-identical to the live drag
                        if let Some(rect) = group_rect(segs, self.width, self.height) {
                            if let Some(ir) = tiny_skia::IntRect::from_xywh(
                                rect.x, rect.y, rect.w, rect.h,
                            ) {
                                if let Some(mut region) = frame.clone_rect(ir) {
                                    for g in split_groups(segs) {
                                        if g[0].color[3] == 255 {
                                            for seg in g {
                                                paint_seg_at(
                                                    &mut region,
                                                    seg,
                                                    rect.w,
                                                    rect.h,
                                                    rect.x,
                                                    rect.y,
                                                );
                                            }
                                        } else {
                                            composite_group(&mut region, g, &rect);
                                        }
                                    }
                                    frame.as_mut().draw_pixmap(
                                        rect.x,
                                        rect.y,
                                        region.as_ref(),
                                        &PixmapPaint::default(),
                                        Transform::default(),
                                        None,
                                    );
                                }
                            }
                        }
                    } else {
                        for seg in segs {
                            paint_seg(&mut frame, seg, self.width, self.height);
                        }
                    }
                }
                Action::Clear => {
                    frame = self.bg.clone();
                }
            }
        }
        self.frame = frame;
    }

    /// Write the given region (or the whole frame) as XRGB8888 into a SHM
    /// buffer (LE bytes [B,G,R,X]).
    pub fn write_shm_xrgb(&self, dst: &mut [u8], rect: DirtyRect) {
        let src = self.frame.data();
        let stride = self.width as usize * 4;
        for row in 0..rect.h as usize {
            let sy = rect.y as usize + row;
            let sx = rect.x as usize * 4;
            let src_row = &src[sy * stride + sx..sy * stride + sx + rect.w as usize * 4];
            let dst_row = &mut dst[sy * stride + sx..sy * stride + sx + rect.w as usize * 4];
            for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 0xff;
            }
        }
    }

    pub fn save_png(&self, path: &Path) -> std::io::Result<()> {
        let png = self
            .frame
            .encode_png()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
        std::fs::write(path, png)
    }
}

/// Pen cursor: a thin black ring with a white inner ring, transparent
/// center, so the screen content inside the pen footprint stays visible.
pub fn ring_cursor_pixmap(size: u32) -> Pixmap {
    let mut pm = Pixmap::new(size, size).expect("cursor pixmap alloc");
    let center = size as f32 / 2.0;
    // outer black ring, following the pen footprint edge
    stroke_circle(&mut pm, center, center, (size as f32 - 2.0) / 2.0, 2.0, [0, 0, 0, 255]);
    // inner white ring just inside it
    stroke_circle(&mut pm, center, center, (size as f32 - 2.0) / 2.0 - 1.0, 1.0, [255, 255, 255, 255]);
    pm
}

fn stroke_circle(pm: &mut Pixmap, cx: f32, cy: f32, radius: f32, width: f32, color: [u8; 4]) {
    let mut pb = PathBuilder::new();
    pb.push_circle(cx, cy, radius.max(0.5));
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color_rgba8(color[0], color[1], color[2], color[3]);
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            miter_limit: 4.0,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            dash: None,
        };
        pm.stroke_path(&path, &paint, &stroke, Transform::default(), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img_argb(w: u32, h: u32, px: [u8; 4]) -> CapturedImage {
        // px = [B, G, R, A] as stored in an ARGB8888 SHM buffer on LE
        let mut data = vec![0u8; (w * h * 4) as usize];
        for c in data.chunks_exact_mut(4) {
            c.copy_from_slice(&px);
        }
        CapturedImage { data, format: Format::Argb8888, width: w, height: h, stride: w * 4, y_invert: false }
    }

    #[test]
    fn argb_to_pixmap() {
        // opaque red in wl_shm ARGB8888 memory layout: B=0, G=0, R=255, A=255
        let img = img_argb(2, 2, [0, 0, 255, 255]);
        let pm = img.to_pixmap().unwrap();
        assert_eq!(&pm.data()[0..4], &[255, 0, 0, 255]); // premult RGBA
    }

    #[test]
    fn xrgb_is_opaque() {
        let img = img_argb(1, 1, [10, 20, 30, 0]); // alpha byte garbage in XRGB
        let img = CapturedImage { format: Format::Xrgb8888, ..img };
        let pm = img.to_pixmap().unwrap();
        assert_eq!(&pm.data()[0..4], &[30, 20, 10, 255]);
    }

    #[test]
    fn abgr_layout() {
        // ABGR8888 memory layout is already [R, G, B, A]
        let img = CapturedImage {
            data: vec![30, 20, 10, 255],
            format: Format::Abgr8888,
            width: 1,
            height: 1,
            stride: 4,
            y_invert: false,
        };
        let pm = img.to_pixmap().unwrap();
        assert_eq!(&pm.data()[0..4], &[30, 20, 10, 255]);
    }

    #[test]
    fn premultiply() {
        let img = img_argb(1, 1, [0, 0, 200, 128]); // half-transparent red
        let pm = img.to_pixmap().unwrap();
        assert_eq!(pm.data()[3], 128);
        assert_eq!(pm.data()[0], (200u32 * 128 / 255) as u8);
    }

    #[test]
    fn y_invert() {
        // 1x2 image, stride 4: row0 = red, row1 = green (in memory order)
        let mut data = vec![0u8; 8];
        data[0..4].copy_from_slice(&[0, 0, 255, 255]); // row 0: red
        data[4..8].copy_from_slice(&[0, 255, 0, 255]); // row 1: green
        let img = CapturedImage { data, format: Format::Argb8888, width: 1, height: 2, stride: 4, y_invert: true };
        let pm = img.to_pixmap().unwrap();
        assert_eq!(&pm.data()[0..4], &[0, 255, 0, 255]); // top row should be green
        assert_eq!(&pm.data()[4..8], &[255, 0, 0, 255]);
    }

    #[test]
    fn canvas_roundtrip() {
        let img = img_argb(4, 4, [0, 0, 255, 255]);
        let mut c = Canvas::new(&img, 4, 4).unwrap();
        let rect = c.stroke_segment(0.0, 0.0, 3.0, 3.0, 2.0, [0, 255, 0, 255]).unwrap();
        // the dirtied region must contain the stroke endpoint
        assert!(rect.x <= 3 && rect.y <= 3 && rect.x + rect.w as i32 > 3 && rect.y + rect.h as i32 > 3);
        let mut shm = vec![0u8; 4 * 4 * 4];
        c.write_shm_xrgb(&mut shm, DirtyRect { x: 0, y: 0, w: 4, h: 4 });
        // pixel (3,3) is on the stroke end: anti-aliased round cap gives partial
        // coverage, so just require it to be overwhelmingly green ([B,G,R,X])
        let p = &shm[3 * 4 * 4 + 3 * 4..3 * 4 * 4 + 3 * 4 + 4];
        assert!(p[1] > 150, "not green-dominant: {p:?}");
        assert!(p[0] + p[2] < 105, "bg bleeding through: {p:?}");
        // line from (0,0)-(3,3) doesn't cover (0,3); that pixel stays red bg
        let p = &shm[0 * 4 * 4 + 3 * 4..0 * 4 * 4 + 3 * 4 + 4];
        assert_eq!(p, &[0, 0, 255, 255]);
    }

    #[test]
    fn dirty_region_only() {
        // writing a small dirty region must leave the rest of the SHM untouched
        let img = img_argb(64, 64, [0, 0, 255, 255]);
        let mut c = Canvas::new(&img, 64, 64).unwrap();
        let mut shm = vec![0u8; 64 * 64 * 4];
        let rect = c.stroke_segment(8.0, 8.0, 8.0, 12.0, 2.0, [0, 255, 0, 255]).unwrap();
        c.write_shm_xrgb(&mut shm, rect);
        // the rect must stay away from the far corner
        assert!(rect.w < 32 && rect.h < 32, "rect too big: {rect:?}");
        // pixel (63,63) is far from the stroke; it was never written
        let idx = 63 * 64 * 4 + 63 * 4;
        assert_eq!(&shm[idx..idx + 4], &[0, 0, 0, 0]);
        // the stroke end itself was written and is green-dominant ([B,G,R,X])
        let idx = 12 * 64 * 4 + 8 * 4;
        let p = &shm[idx..idx + 4];
        assert!(p[1] > 150, "not green-dominant: {p:?}");
    }

    #[test]
    fn clear_works() {
        let img = img_argb(2, 2, [0, 0, 255, 255]);
        let mut c = Canvas::new(&img, 2, 2).unwrap();
        c.stroke_segment(0.0, 0.0, 1.0, 1.0, 2.0, [0, 255, 0, 255]).unwrap();
        let rect = c.clear();
        assert_eq!(rect, DirtyRect { x: 0, y: 0, w: 2, h: 2 });
        assert_eq!(&c.frame.data()[0..4], &[255, 0, 0, 255]);
    }

    fn pixel(pm: &Pixmap, x: usize, y: usize, w: usize) -> [u8; 4] {
        let d = pm.data();
        let i = (y * w + x) * 4;
        [d[i], d[i + 1], d[i + 2], d[i + 3]]
    }

    fn dominated_by(px: [u8; 4], c: [u8; 4]) -> bool {
        // stroke color dominates the AA-blended pixel
        let (sr, sg, sb) = (px[0] as i32, px[1] as i32, px[2] as i32);
        let (cr, cg, cb) = (c[0] as i32, c[1] as i32, c[2] as i32);
        let dist = (sr - cr).abs() + (sg - cg).abs() + (sb - cb).abs();
        dist < 160
    }

    #[test]
    fn undo_removes_last_drag() {
        let img = img_argb(64, 64, [0, 0, 255, 255]); // red bg
        let mut c = Canvas::new(&img, 64, 64).unwrap();
        // drag 1: green stroke on the left
        c.begin_step();
        c.stroke_segment(10.0, 10.0, 10.0, 14.0, 2.0, [0, 255, 0, 255]).unwrap();
        c.end_step();
        // drag 2: blue stroke on the right
        c.begin_step();
        c.stroke_segment(40.0, 40.0, 40.0, 44.0, 2.0, [0, 0, 255, 255]).unwrap();
        c.stroke_segment(40.0, 40.0, 40.0, 44.0, 2.0, [0, 0, 255, 255]).unwrap();
        c.end_step();
        assert!(dominated_by(pixel(&c.frame, 10, 12, 64), [0, 255, 0, 255]));
        assert!(dominated_by(pixel(&c.frame, 40, 42, 64), [0, 0, 255, 255]));
        // undo removes drag 2 only
        c.undo();
        assert!(dominated_by(pixel(&c.frame, 10, 12, 64), [0, 255, 0, 255]),
            "drag 1 must survive: {:?}", pixel(&c.frame, 10, 12, 64));
        assert!(!dominated_by(pixel(&c.frame, 40, 42, 64), [0, 0, 255, 255]),
            "drag 2 must be gone: {:?}", pixel(&c.frame, 40, 42, 64));
        // undo removes drag 1
        c.undo();
        assert!(dominated_by(pixel(&c.frame, 10, 12, 64), [255, 0, 0, 255]));
        // nothing left to undo
        assert!(c.undo().is_none());
    }

    #[test]
    fn undo_clear_restores() {
        let img = img_argb(64, 64, [0, 0, 255, 255]); // red bg
        let mut c = Canvas::new(&img, 64, 64).unwrap();
        c.begin_step();
        c.stroke_segment(10.0, 10.0, 10.0, 14.0, 2.0, [0, 255, 0, 255]).unwrap();
        c.end_step();
        c.clear();
        assert!(dominated_by(pixel(&c.frame, 10, 12, 64), [255, 0, 0, 255]),
            "clear must reset to bg");
        // undo the clear: the stroke comes back
        c.undo();
        assert!(dominated_by(pixel(&c.frame, 10, 12, 64), [0, 255, 0, 255]),
            "undo must restore the stroke: {:?}", pixel(&c.frame, 10, 12, 64));
    }

    #[test]
    fn undo_during_drag_commits_it_first() {
        // pressing undo while a drag is still open commits that drag, then
        // undoes it right away (net effect: nothing drawn)
        let img = img_argb(64, 64, [0, 0, 255, 255]);
        let mut c = Canvas::new(&img, 64, 64).unwrap();
        c.begin_step();
        c.stroke_segment(10.0, 10.0, 10.0, 14.0, 2.0, [0, 255, 0, 255]).unwrap();
        // no end_step(): undo called mid-drag
        c.undo();
        assert!(dominated_by(pixel(&c.frame, 10, 12, 64), [255, 0, 0, 255]),
            "mid-drag undo should leave no stroke: {:?}", pixel(&c.frame, 10, 12, 64));
    }

    #[test]
    fn click_dot_is_one_step() {
        // a plain click draws a dot; one undo removes it
        let img = img_argb(64, 64, [0, 0, 255, 255]);
        let mut c = Canvas::new(&img, 64, 64).unwrap();
        c.begin_step();
        c.stroke_segment(30.0, 30.0, 30.01, 30.0, 2.0, [0, 255, 0, 255]).unwrap();
        c.end_step();
        assert!(dominated_by(pixel(&c.frame, 30, 30, 64), [0, 255, 0, 255]));
        c.undo();
        assert!(dominated_by(pixel(&c.frame, 30, 30, 64), [255, 0, 0, 255]));
        assert!(c.undo().is_none());
    }

    #[test]
    fn redo_restores_undone() {
        let img = img_argb(64, 64, [0, 0, 255, 255]); // red bg
        let mut c = Canvas::new(&img, 64, 64).unwrap();
        c.begin_step();
        c.stroke_segment(10.0, 10.0, 10.0, 14.0, 2.0, [0, 255, 0, 255]).unwrap();
        c.end_step();
        c.undo();
        assert!(c.undo().is_none());
        assert!(dominated_by(pixel(&c.frame, 10, 12, 64), [255, 0, 0, 255]));
        // redo brings the drag back, pixel-identical
        c.redo();
        assert!(dominated_by(pixel(&c.frame, 10, 12, 64), [0, 255, 0, 255]));
        assert!(c.redo().is_none(), "nothing left to redo");
        // undo/undo/redo redo ordering stays consistent
        c.undo();
        assert!(dominated_by(pixel(&c.frame, 10, 12, 64), [255, 0, 0, 255]));
        c.redo();
        assert!(dominated_by(pixel(&c.frame, 10, 12, 64), [0, 255, 0, 255]));
    }

    #[test]
    fn new_draw_invalidates_redo() {
        let img = img_argb(64, 64, [0, 0, 255, 255]); // red bg
        let mut c = Canvas::new(&img, 64, 64).unwrap();
        c.begin_step();
        c.stroke_segment(10.0, 10.0, 10.0, 14.0, 2.0, [0, 255, 0, 255]).unwrap();
        c.end_step();
        // drag 2
        c.begin_step();
        c.stroke_segment(40.0, 40.0, 40.0, 44.0, 2.0, [0, 0, 255, 255]).unwrap();
        c.end_step();
        // undo both
        c.undo();
        c.undo();
        assert!(dominated_by(pixel(&c.frame, 40, 42, 64), [255, 0, 0, 255]));
        assert!(dominated_by(pixel(&c.frame, 10, 12, 64), [255, 0, 0, 255]));
        // draw something new: redo history is gone
        c.begin_step();
        c.stroke_segment(20.0, 20.0, 20.0, 24.0, 2.0, [255, 255, 0, 255]).unwrap();
        c.end_step();
        assert!(c.redo().is_none(), "redo must be invalid after a new draw");
        assert!(dominated_by(pixel(&c.frame, 20, 22, 64), [255, 255, 0, 255]));
        // undo still works on the new step
        c.undo();
        assert!(dominated_by(pixel(&c.frame, 20, 22, 64), [255, 0, 0, 255]));
    }

    #[test]
    fn redo_clear() {
        let img = img_argb(64, 64, [0, 0, 255, 255]); // red bg
        let mut c = Canvas::new(&img, 64, 64).unwrap();
        c.begin_step();
        c.stroke_segment(10.0, 10.0, 10.0, 14.0, 2.0, [0, 255, 0, 255]).unwrap();
        c.end_step();
        c.clear();
        c.undo(); // undo the clear
        assert!(dominated_by(pixel(&c.frame, 10, 12, 64), [0, 255, 0, 255]));
        c.redo(); // redo the clear
        assert!(dominated_by(pixel(&c.frame, 10, 12, 64), [255, 0, 0, 255]),
            "redo of a clear must wipe again");
        assert!(c.redo().is_none());
    }

    #[test]
    fn restore_replays_history_over_fresh_background() {
        // Session 1: two drags, then undo the second one, then quit.
        let img = img_argb(64, 64, [255, 0, 0, 255]); // blue background
        let mut c = Canvas::new(&img, 64, 64).unwrap();
        c.begin_step();
        c.stroke_segment(2.0, 2.0, 20.0, 20.0, 3.0, [0, 255, 0, 255]);
        c.end_step();
        c.begin_step();
        c.stroke_segment(30.0, 30.0, 40.0, 40.0, 3.0, [0, 255, 0, 255]);
        c.end_step();
        c.undo(); // second drag gone, first stays
        let (history, redo) = c.take_history();
        assert_eq!(history.len(), 1, "one draw action kept");
        assert_eq!(redo.len(), 1, "the undone drag is redoable after restore");

        // Session 2: fresh capture of the same size, different content.
        let img2 = img_argb(64, 64, [0, 0, 255, 255]); // red background
        let mut c2 = Canvas::new(&img2, 64, 64).unwrap();
        assert!(c2.restore(history, redo));
        // first drag replayed over the new background
        assert!(dominated_by(pixel(&c2.frame, 11, 11, 64), [0, 255, 0, 255]));
        // second drag still absent, but redo brings it back
        assert!(dominated_by(pixel(&c2.frame, 38, 38, 64), [255, 0, 0, 255]),
            "undone drag must not reappear");
        c2.redo();
        assert!(dominated_by(pixel(&c2.frame, 38, 38, 64), [0, 255, 0, 255]));
        // and undo still steps back within the restored history
        c2.undo();
        c2.undo();
        assert!(dominated_by(pixel(&c2.frame, 11, 11, 64), [255, 0, 0, 255]),
            "undo after restore must replay the fresh background");
    }

    #[test]
    fn take_history_empties_the_canvas() {
        let img = img_argb(32, 32, [0, 0, 255, 255]);
        let mut c = Canvas::new(&img, 32, 32).unwrap();
        c.begin_step();
        c.stroke_segment(0.0, 0.0, 10.0, 10.0, 2.0, [0, 255, 0, 255]);
        c.end_step();
        let (history, redo) = c.take_history();
        assert_eq!(history.len(), 1, "the committed drag was taken");
        assert!(redo.is_empty());
        assert!(c.undo().is_none(), "nothing left to undo after take");
        // restoring nothing is a no-op
        assert!(!c.restore(Vec::new(), Vec::new()));
    }

    #[test]
    fn translucent_strokes_keep_uniform_alpha() {
        // overlapping translucent segments must not darken at the joints
        let img = img_argb(64, 16, [0, 0, 255, 255]); // red background
        let mut c = Canvas::new(&img, 64, 16).unwrap();
        let hl = [0, 255, 0, 100];
        c.begin_step();
        c.stroke_segment(4.0, 8.0, 16.0, 8.0, 6.0, hl);
        c.stroke_segment(16.0, 8.0, 28.0, 8.0, 6.0, hl);
        c.stroke_segment(28.0, 8.0, 40.0, 8.0, 6.0, hl);
        c.end_step();
        // joint between segment 1 and 2 vs the middle of segment 1:
        // both must be the same single composite, not double-darkened
        let mid = pixel(&c.frame, 10, 8, 64);
        let joint = pixel(&c.frame, 16, 8, 64);
        assert_eq!(mid, joint, "joint must not be darker: {mid:?} vs {joint:?}");
        // and it must actually be translucent: red bg blended with green
        assert_ne!(mid, [0, 255, 0, 255], "must not be opaque green");
        assert!(mid[1] > 80, "should be greenish: {mid:?}");
    }

    #[test]
    fn translucent_replay_matches_live() {
        // undo/redo/session-restore must reproduce the live drag byte for byte
        let img = img_argb(64, 16, [0, 0, 255, 255]);
        let mut c = Canvas::new(&img, 64, 16).unwrap();
        c.begin_step();
        c.stroke_segment(4.0, 8.0, 16.0, 8.0, 6.0, [0, 255, 0, 100]);
        c.stroke_segment(16.0, 8.0, 28.0, 8.0, 6.0, [0, 255, 0, 100]);
        c.stroke_segment(28.0, 8.0, 40.0, 8.0, 6.0, [0, 255, 0, 100]);
        c.end_step();
        c.begin_step();
        c.stroke_segment(50.0, 4.0, 50.0, 12.0, 2.0, [0, 255, 0, 255]); // opaque pen too
        c.end_step();
        let live = c.frame.data().to_vec();
        // full replay via undo + redo
        c.undo();
        c.undo();
        assert!(c.redo().is_some());
        assert!(c.redo().is_some());
        assert_eq!(c.frame.data(), &live[..], "redo replay must equal live");
        // and via a fresh canvas (session restore)
        let (history, redo) = {
            let mut c2 = Canvas::new(&img, 64, 16).unwrap();
            c2.begin_step();
            c2.stroke_segment(4.0, 8.0, 16.0, 8.0, 6.0, [0, 255, 0, 100]);
            c2.stroke_segment(16.0, 8.0, 28.0, 8.0, 6.0, [0, 255, 0, 100]);
            c2.stroke_segment(28.0, 8.0, 40.0, 8.0, 6.0, [0, 255, 0, 100]);
            c2.end_step();
            c2.begin_step();
            c2.stroke_segment(50.0, 4.0, 50.0, 12.0, 2.0, [0, 255, 0, 255]);
            c2.end_step();
            c2.take_history()
        };
        let mut c3 = Canvas::new(&img, 64, 16).unwrap();
        c3.restore(history, redo);
        assert_eq!(c3.frame.data(), &live[..], "restore replay must equal live");
    }

    #[test]
    fn opaque_strokes_unchanged_by_group_path() {
        // opaque drags keep the legacy rendering; a straight line of several
        // segments must look the same as one long segment
        let img = img_argb(64, 16, [0, 0, 255, 255]);
        let mut a = Canvas::new(&img, 64, 16).unwrap();
        a.begin_step();
        a.stroke_segment(4.0, 8.0, 16.0, 8.0, 4.0, [0, 255, 0, 255]);
        a.stroke_segment(16.0, 8.0, 28.0, 8.0, 4.0, [0, 255, 0, 255]);
        a.end_step();
        let mut b = Canvas::new(&img, 64, 16).unwrap();
        b.begin_step();
        b.stroke_segment(4.0, 8.0, 28.0, 8.0, 4.0, [0, 255, 0, 255]);
        b.end_step();
        let (ha, _) = a.take_history();
        let (hb, _) = b.take_history();
        let mut ra = Canvas::new(&img, 64, 16).unwrap();
        ra.restore(ha, Vec::new());
        let mut rb = Canvas::new(&img, 64, 16).unwrap();
        rb.restore(hb, Vec::new());
        assert_eq!(ra.frame.data(), rb.frame.data(),
            "multi-segment and single-segment opaque lines must replay identically");
    }

    /// One drag mixing translucent colors, opaque strokes and angled joints:
    /// undo/redo replay must be byte-identical to the live result.
    #[test]
    fn mixed_drag_replay_matches_live() {
        let img = img_argb(96, 48, [0, 0, 255, 255]);
        let draw = |c: &mut Canvas| {
            c.begin_step();
            // translucent red, angled
            c.stroke_segment(4.0, 4.0, 20.0, 20.0, 6.0, [255, 0, 0, 115]);
            c.stroke_segment(20.0, 20.0, 36.0, 4.0, 6.0, [255, 0, 0, 115]);
            // switch to translucent blue mid-drag
            c.stroke_segment(36.0, 4.0, 52.0, 20.0, 6.0, [0, 0, 255, 115]);
            c.stroke_segment(52.0, 20.0, 68.0, 4.0, 6.0, [0, 0, 255, 115]);
            // opaque green in the middle of the drag
            c.stroke_segment(10.0, 30.0, 60.0, 40.0, 3.0, [0, 255, 0, 255]);
            // and back to translucent red crossing the opaque line
            c.stroke_segment(20.0, 36.0, 50.0, 36.0, 8.0, [255, 0, 0, 115]);
            c.end_step();
        };
        let mut c = Canvas::new(&img, 96, 48).unwrap();
        draw(&mut c);
        let live = c.frame.data().to_vec();
        c.undo();
        assert!(c.redo().is_some());
        assert_eq!(c.frame.data(), &live[..], "redo replay must equal live");
        let (history, redo) = {
            let mut c2 = Canvas::new(&img, 96, 48).unwrap();
            draw(&mut c2);
            c2.take_history()
        };
        let mut c3 = Canvas::new(&img, 96, 48).unwrap();
        c3.restore(history, redo);
        assert_eq!(c3.frame.data(), &live[..], "restore replay must equal live");
    }

    #[test]
    fn translucent_angled_joints_stay_uniform() {
        // an angled joint must not be darker than mid-segment interiors
        let img = img_argb(64, 16, [0, 0, 255, 255]);
        let mut c = Canvas::new(&img, 64, 16).unwrap();
        let hl = [0, 255, 0, 100];
        c.begin_step();
        c.stroke_segment(4.0, 4.0, 32.0, 12.0, 6.0, hl);
        c.stroke_segment(32.0, 12.0, 60.0, 4.0, 6.0, hl);
        c.end_step();
        let mid = pixel(&c.frame, 18, 8, 64);
        let joint = pixel(&c.frame, 32, 12, 64);
        let mid2 = pixel(&c.frame, 46, 8, 64);
        assert_eq!(mid, joint, "angled joint must not darken");
        assert_eq!(mid, mid2, "second segment interior must match");
    }

    #[test]
    fn translucent_drag_perf_smoke() {
        // informational: a long fast highlighter drag on a full-HD+ canvas
        // must stay cheap per motion (printed with --nocapture)
        let img = img_argb(1920, 1200, [30, 30, 30, 255]);
        let mut c = Canvas::new(&img, 1920, 1200).unwrap();
        c.begin_step();
        let hl = [255, 255, 0, 115];
        let t0 = std::time::Instant::now();
        let n = 400;
        for i in 0..n {
            // a sweeping diagonal covering most of the screen
            let x = 40.0 + i as f32 * 4.6;
            let y = 300.0 + (i as f32 * 2.2).sin() * 400.0;
            let px = 40.0 + (i - 1) as f32 * 4.6;
            let py = 300.0 + ((i - 1) as f32 * 2.2).sin() * 400.0;
            c.stroke_segment(px, py, x, y, 16.0, hl);
        }
        let dt = t0.elapsed();
        eprintln!(
            "highlighter: {n} motions on 1920x1200: {:?} total, {:.1} us/motion",
            dt,
            dt.as_micros() as f64 / n as f64
        );
        c.end_step();
    }
}
