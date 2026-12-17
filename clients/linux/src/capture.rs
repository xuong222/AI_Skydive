//! Building a frame from X11 pixels.
//!
//! Full screen is the root window. Private mode paints only the bound
//! process's windows, each from that window's own pixels, back to front on
//! black. A window with no pid, or a pid with no start time, has no owner and
//! is left out. The bytes are a JPEG [`Frame`], the same shape the Windows
//! client sends, so the session loop stays free of a Linux-specific protocol.
//! The canvas pixels stay with that frame. The session reads the dirty
//! rectangle from them, so a small change is the box around those pixels.
//!
//! Pure: [`capture_frame`] takes a root-window pixel buffer and window
//! pictures. [`crate::x11`] reads those with `GetImage` when a display is open.

use freefall_client_core::backend::{Frame, FrameDiff};
use freefall_client_core::privacy::{CapturePlan, TargetBinding};

/// Longest edge of a frame sent to the brain, the same limit as the other clients.
pub(crate) const MAX_EDGE: u32 = 1280;
/// No display or window is larger than this on a side. A larger size is refused
/// rather than allocated.
pub(crate) const MAX_SIDE: i32 = 16384;
/// Matches the Windows client's 0.7 JPEG quality.
const JPEG_QUALITY: u8 = 70;

/// `[x, y, w, h]` in root-window pixels.
pub(crate) type Rect = [i32; 4];

/// How a ZPixmap is packed. `scanline_pad` is in bits, as the X setup reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PixmapLayout {
    pub bits_per_pixel: u8,
    pub scanline_pad: u8,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
    pub little_endian: bool,
}

/// Pixels as an X image hands them over, converted to BGRA. Rows are `stride`
/// bytes apart.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Picture {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub bgra: Vec<u8>,
}

impl Picture {
    pub(crate) fn empty() -> Picture {
        Picture { width: 0, height: 0, stride: 0, bgra: Vec::new() }
    }

    /// The whole picture as a frame, its long edge at most `max_edge`. None
    /// when the buffer is shorter than it claims.
    fn scaled(&self, max_edge: u32) -> Option<Canvas> {
        let (w, h) = (self.width as usize, self.height as usize);
        let whole = w > 0 && h > 0 && self.stride >= w * 4 && self.bgra.len() >= self.stride * (h - 1) + w * 4;
        whole.then(|| {
            let (to_w, to_h) = fit(self.width, self.height, max_edge);
            shrink(&self.bgra, self.stride, 4, [self.width, self.height], [to_w, to_h])
        })
    }
}

/// A frame being built: BGR, three bytes a pixel, rows packed. It starts black.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Canvas {
    pub width: u32,
    pub height: u32,
    pub bgr: Vec<u8>,
}

impl Canvas {
    fn black(width: u32, height: u32) -> Canvas {
        Canvas { width, height, bgr: vec![0; width as usize * height as usize * 3] }
    }

    #[cfg(test)]
    fn pixel(&self, x: u32, y: u32) -> [u8; 3] {
        let i = (y as usize * self.width as usize + x as usize) * 3;
        [self.bgr[i], self.bgr[i + 1], self.bgr[i + 2]]
    }

    /// Draw a window that sits at `rect` on the root into this canvas, which
    /// shows `region`. Only the overlap is copied, and alpha is dropped.
    fn draw(&mut self, region: Rect, rect: Rect, pic: &Picture) -> bool {
        if (region[2], region[3]) != (self.width as i32, self.height as i32) {
            return false;
        }
        let Some(part) = intersect(rect, region) else { return false };
        let (sx, sy) = ((part[0] - rect[0]) as usize, (part[1] - rect[1]) as usize);
        let cols = (part[2] as usize).min((pic.width as usize).saturating_sub(sx));
        let rows = (part[3] as usize).min((pic.height as usize).saturating_sub(sy));
        if cols == 0 || rows == 0 {
            return false;
        }
        let (dx, dy) = ((part[0] - region[0]) as usize, (part[1] - region[1]) as usize);
        for row in 0..rows {
            let from = (sy + row) * pic.stride + sx * 4;
            let Some(src) = pic.bgra.get(from..from + cols * 4) else { return row > 0 };
            let to = ((dy + row) * self.width as usize + dx) * 3;
            for (out, px) in self.bgr[to..to + cols * 3].chunks_exact_mut(3).zip(src.chunks_exact(4)) {
                out.copy_from_slice(&px[..3]);
            }
        }
        true
    }

    /// Draw `rect` into a canvas whose long edge is already at most [`MAX_EDGE`].
    /// One canvas pixel averages the source pixels under it. A picture smaller
    /// than its window is not stretched, and nothing is painted outside the window.
    fn draw_scaled(&mut self, region: Rect, rect: Rect, pic: &Picture) -> bool {
        let (rw, rh) = (region[2], region[3]);
        if rw <= 0 || rh <= 0 || self.width == 0 || self.height == 0 {
            return false;
        }
        if self.width > rw as u32 || self.height > rh as u32 {
            return false;
        }
        if (self.width, self.height) == (rw as u32, rh as u32) {
            return self.draw(region, rect, pic);
        }
        let Some(part) = intersect(rect, region) else { return false };
        let (sx0, sy0) = ((part[0] - rect[0]) as usize, (part[1] - rect[1]) as usize);
        let cols = (part[2] as usize).min((pic.width as usize).saturating_sub(sx0));
        let rows = (part[3] as usize).min((pic.height as usize).saturating_sub(sy0));
        if cols == 0 || rows == 0 {
            return false;
        }
        let (lx, ly) = ((part[0] - region[0]) as usize, (part[1] - region[1]) as usize);
        let x_spans = spans(rw as u32, self.width);
        let y_spans = spans(rh as u32, self.height);
        let mut drew = false;
        for (oy, &(y1, y2)) in y_spans.iter().enumerate() {
            let src_y = y1.max(ly)..y2.min(ly + rows);
            if src_y.is_empty() {
                continue;
            }
            for (ox, &(x1, x2)) in x_spans.iter().enumerate() {
                let src_x = x1.max(lx)..x2.min(lx + cols);
                if src_x.is_empty() {
                    continue;
                }
                let mut sum = [0u64; 3];
                let mut n = 0u64;
                let x0 = sx0 + (src_x.start - lx);
                for y in src_y.start..src_y.end {
                    let from = (sy0 + (y - ly)) * pic.stride + x0 * 4;
                    let Some(src) = pic.bgra.get(from..from + (src_x.end - src_x.start) * 4) else { continue };
                    for px in src.chunks_exact(4) {
                        sum[0] += u64::from(px[0]);
                        sum[1] += u64::from(px[1]);
                        sum[2] += u64::from(px[2]);
                        n += 1;
                    }
                }
                if n == 0 {
                    continue;
                }
                let half = n / 2;
                let at = (oy * self.width as usize + ox) * 3;
                self.bgr[at..at + 3].copy_from_slice(&[
                    ((sum[0] + half) / n) as u8,
                    ((sum[1] + half) / n) as u8,
                    ((sum[2] + half) / n) as u8,
                ]);
                drew = true;
            }
        }
        drew
    }
}

/// The root window's pixels. `(origin_x, origin_y)` is the root coordinate of
/// the buffer's top-left pixel.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RootImage {
    pub origin_x: i32,
    pub origin_y: i32,
    pub picture: Picture,
}

impl RootImage {
    pub(crate) fn empty() -> RootImage {
        RootImage { origin_x: 0, origin_y: 0, picture: Picture::empty() }
    }
}

/// One top-level window's own pixels.
///
/// The slice [`capture_frame`] takes is front-first, the same order as the X11
/// window list. `owner` is `None` when the window has no pid or that pid has
/// no start time. Those windows are not painted.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WindowShot {
    pub owner: Option<TargetBinding>,
    pub on_screen: bool,
    /// Root `[x, y, w, h]`.
    pub rect: [f64; 4],
    pub pixels: Picture,
}

/// A rectangle in whole pixels, or None when it is empty, not finite, or too large.
pub(crate) fn to_px(r: [f64; 4]) -> Option<Rect> {
    if !r.iter().all(|v| v.is_finite() && v.abs() < 1e7) {
        return None;
    }
    let (x, y) = (r[0].round() as i32, r[1].round() as i32);
    let (w, h) = ((r[0] + r[2]).round() as i32 - x, (r[1] + r[3]).round() as i32 - y);
    (w > 0 && h > 0 && w <= MAX_SIDE && h <= MAX_SIDE).then_some([x, y, w, h])
}

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let (x1, y1) = (a[0].max(b[0]), a[1].max(b[1]));
    let (x2, y2) = ((a[0] + a[2]).min(b[0] + b[2]), (a[1] + a[3]).min(b[1] + b[3]));
    (x2 > x1 && y2 > y1).then_some([x1, y1, x2 - x1, y2 - y1])
}

/// A size with the longer edge at most `max_edge`, aspect kept, never enlarged.
pub(crate) fn fit(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let long = width.max(height);
    if long <= max_edge || long == 0 {
        return (width, height);
    }
    let s = f64::from(max_edge) / f64::from(long);
    (((f64::from(width) * s).round() as u32).max(1), ((f64::from(height) * s).round() as u32).max(1))
}

fn downscale(c: Canvas, max_edge: u32) -> Canvas {
    let (w, h) = fit(c.width, c.height, max_edge);
    if (w, h) == (c.width, c.height) {
        return c;
    }
    shrink(&c.bgr, c.width as usize * 3, 3, [c.width, c.height], [w, h])
}

/// Output `i` covers `[i * from / to, (i + 1) * from / to)`, at least one pixel.
fn spans(from: u32, to: u32) -> Vec<(usize, usize)> {
    (0..to)
        .map(|i| {
            let a = (u64::from(i) * u64::from(from) / u64::from(to)) as usize;
            let b = (u64::from(i + 1) * u64::from(from) / u64::from(to)) as usize;
            (a, b.max(a + 1).min(from as usize))
        })
        .collect()
}

/// Resample `from` pixels (`bpp` bytes each, blue, green, red first) to `to`
/// pixels of BGR. Each output pixel is the average of the source pixels under it.
fn shrink(data: &[u8], stride: usize, bpp: usize, from: [u32; 2], to: [u32; 2]) -> Canvas {
    let (xs, ys) = (spans(from[0], to[0]), spans(from[1], to[1]));
    let width = to[0] as usize;
    let mut out = Canvas::black(to[0], to[1]);
    let mut sums = vec![[0u32; 3]; width];
    for (oy, &(y1, y2)) in ys.iter().enumerate() {
        sums.fill([0; 3]);
        for y in y1..y2 {
            let row = &data[y * stride..y * stride + from[0] as usize * bpp];
            for (sum, &(x1, x2)) in sums.iter_mut().zip(&xs) {
                for px in row[x1 * bpp..x2 * bpp].chunks_exact(bpp) {
                    sum[0] += u32::from(px[0]);
                    sum[1] += u32::from(px[1]);
                    sum[2] += u32::from(px[2]);
                }
            }
        }
        for ((px, sum), &(x1, x2)) in out.bgr[oy * width * 3..(oy + 1) * width * 3].chunks_exact_mut(3).zip(&sums).zip(&xs) {
            let n = ((x2 - x1) * (y2 - y1)) as u32;
            let half = n / 2;
            px.copy_from_slice(&[((sum[0] + half) / n) as u8, ((sum[1] + half) / n) as u8, ((sum[2] + half) / n) as u8]);
        }
    }
    out
}

fn channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let bits = mask.count_ones();
    let value = (pixel & mask) >> shift;
    if bits >= 8 {
        return (value >> (bits - 8)) as u8;
    }
    let max = (1u32 << bits) - 1;
    ((value * 255 + max / 2) / max) as u8
}

fn read_pixel(px: &[u8], bpp: u8, little: bool) -> u32 {
    match (bpp, little) {
        (32, true) => u32::from_le_bytes([px[0], px[1], px[2], px[3]]),
        (32, false) => u32::from_be_bytes([px[0], px[1], px[2], px[3]]),
        (24, true) => u32::from(px[0]) | (u32::from(px[1]) << 8) | (u32::from(px[2]) << 16),
        (24, false) => (u32::from(px[0]) << 16) | (u32::from(px[1]) << 8) | u32::from(px[2]),
        (16, true) => u32::from(u16::from_le_bytes([px[0], px[1]])),
        (16, false) => u32::from(u16::from_be_bytes([px[0], px[1]])),
        (8, _) => u32::from(px[0]),
        _ => 0,
    }
}

/// Decode one ZPixmap into packed BGRA. `data` is the `GetImage` bytes.
pub(crate) fn decode_zpixmap(data: &[u8], width: u32, height: u32, layout: PixmapLayout) -> Result<Picture, String> {
    if width == 0 || height == 0 || width > MAX_SIDE as u32 || height > MAX_SIDE as u32 {
        return Err("capture: the image has no size".into());
    }
    let bpp = layout.bits_per_pixel;
    if !matches!(bpp, 8 | 16 | 24 | 32) {
        return Err(format!("capture: {bpp} bits per pixel is not a pixmap this client reads"));
    }
    if layout.scanline_pad == 0 || layout.scanline_pad % 8 != 0 {
        return Err("capture: the pixmap pad is not a whole number of bytes".into());
    }
    let pad_bytes = usize::from(layout.scanline_pad / 8);
    let row_bytes = (width as usize)
        .checked_mul(usize::from(bpp / 8))
        .ok_or("capture: the image is too large")?;
    let stride = row_bytes.div_ceil(pad_bytes) * pad_bytes;
    let need = stride.checked_mul(height as usize).ok_or("capture: the image is too large")?;
    if data.len() < need {
        return Err("capture: the image is shorter than its size".into());
    }
    let mut bgra = vec![0u8; width as usize * height as usize * 4];
    let step = usize::from(bpp / 8);
    for y in 0..height as usize {
        let row = &data[y * stride..y * stride + row_bytes];
        for x in 0..width as usize {
            let pixel = read_pixel(&row[x * step..x * step + step], bpp, layout.little_endian);
            let i = (y * width as usize + x) * 4;
            bgra[i] = channel(pixel, layout.blue_mask);
            bgra[i + 1] = channel(pixel, layout.green_mask);
            bgra[i + 2] = channel(pixel, layout.red_mask);
            bgra[i + 3] = 255;
        }
    }
    Ok(Picture { width, height, stride: width as usize * 4, bgra })
}

fn full_screen(root: &RootImage, region: Rect) -> Result<Canvas, String> {
    let rw = i32::try_from(root.picture.width).map_err(|_| "capture: the root window is too large".to_string())?;
    let rh = i32::try_from(root.picture.height).map_err(|_| "capture: the root window is too large".to_string())?;
    let root_rect = [root.origin_x, root.origin_y, rw, rh];
    if root_rect == region && (root.picture.width, root.picture.height) == (region[2] as u32, region[3] as u32) {
        return root.picture.scaled(MAX_EDGE).ok_or_else(|| "capture: the frame could not be read".into());
    }
    let mut canvas = Canvas::black(region[2] as u32, region[3] as u32);
    if !canvas.draw(region, root_rect, &root.picture) {
        return Err("capture: the root window is outside the captured area".into());
    }
    Ok(downscale(canvas, MAX_EDGE))
}

/// Front-first windows, drawn back to front. Only `target`'s on-screen windows.
fn private_frame(windows: &[WindowShot], region: Rect, target: TargetBinding) -> Result<Canvas, String> {
    let (width, height) = fit(region[2] as u32, region[3] as u32, MAX_EDGE);
    if width == 0 || height == 0 {
        return Err("capture: nothing to capture in that area".into());
    }
    let mut canvas = Canvas::black(width, height);
    let mut drawn = false;
    for shot in windows.iter().rev() {
        if shot.owner != Some(target) || !shot.on_screen {
            continue;
        }
        let Some(rect) = to_px(shot.rect) else { continue };
        if canvas.draw_scaled(region, rect, &shot.pixels) {
            drawn = true;
        }
    }
    if !drawn {
        return Err("capture: the target's windows delivered no frame".into());
    }
    Ok(canvas)
}

fn compose(root: &RootImage, windows: &[WindowShot], plan: &CapturePlan) -> Result<(Canvas, Option<TargetBinding>), String> {
    let region = to_px(plan.region).ok_or_else(|| "capture: nothing to capture in that area".to_string())?;
    if plan.keep.is_none() {
        return Ok((full_screen(root, region)?, None));
    }
    let target = plan.target.ok_or_else(|| "capture: private mode has no target".to_string())?;
    Ok((private_frame(windows, region, target)?, Some(target)))
}

/// Canvas pixels of grabs this backend has seen.
///
/// The first frame is the whole rectangle. After [`Self::commit`], which the
/// session calls once the frame has been sent, an identical frame is empty
/// and any other frame is the bounding box of the pixels that differ. A grab
/// that was not committed is not the baseline.
#[derive(Debug, Default)]
pub(crate) struct PixelDiff {
    diff: FrameDiff,
    /// BGR of the grab that has not been sent yet.
    pending: Option<(u32, u32, Vec<u8>)>,
    changed: Option<Vec<i64>>,
}

impl PixelDiff {
    /// Remember `canvas`. The rectangle is against the last [`Self::commit`].
    fn note(&mut self, canvas: Canvas) {
        let rect = self.diff.preview(&canvas.bgr, canvas.width, canvas.height);
        self.pending = Some((canvas.width, canvas.height, canvas.bgr));
        self.changed = Some(rect);
    }

    /// `[x, y, w, h]` in the last grab's pixels, empty when nothing changed,
    /// or None before any grab.
    pub(crate) fn last_changed_rect(&self) -> Option<Vec<i64>> {
        self.changed.clone()
    }

    /// The last grab was sent. The next rectangle is against those pixels.
    pub(crate) fn commit(&mut self) {
        if let Some((width, height, pixels)) = self.pending.take() {
            self.diff.commit(pixels, width, height);
        }
    }
}

fn encode_jpeg(canvas: &Canvas) -> Result<Vec<u8>, String> {
    let pixels = canvas.width as usize * canvas.height as usize * 3;
    if canvas.width == 0 || canvas.height == 0 || canvas.bgr.len() != pixels {
        return Err("capture: nothing to encode".into());
    }
    let (Some(width), Some(height)) = (u16::try_from(canvas.width).ok(), u16::try_from(canvas.height).ok()) else {
        return Err("capture: the frame is too large".into());
    };
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, JPEG_QUALITY)
        .encode(&canvas.bgr, width, height, jpeg_encoder::ColorType::Bgr)
        .map_err(|err| format!("capture: {err}"))?;
    Ok(jpeg)
}

/// The frame a non-fake session sends.
///
/// `plan.keep == None` is full screen: the root buffer, and `Frame.owner` is
/// `None`. Otherwise only `plan.target`'s on-screen windows are composited, and
/// `Frame.owner` is that process. `pixels` keeps the canvas, so the rectangle
/// is the pixels that differ and not the whole frame whenever the JPEG changes.
pub(crate) fn capture_frame(
    root: &RootImage,
    windows: &[WindowShot],
    plan: &CapturePlan,
    pixels: &mut PixelDiff,
) -> Result<Frame, String> {
    let (canvas, owner) = compose(root, windows, plan)?;
    let (width, height) = (canvas.width, canvas.height);
    let jpeg = encode_jpeg(&canvas)?;
    pixels.note(canvas);
    Ok(Frame { jpeg, width, height, owner })
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::privacy::{CaptureScope, WindowInfo, plan_capture};

    const APP: TargetBinding = TargetBinding { pid: 42, start_time: 1000 };
    const OTHER: TargetBinding = TargetBinding { pid: 7, start_time: 5 };
    const REUSED: TargetBinding = TargetBinding { pid: 42, start_time: 2000 };
    const BLUE: [u8; 3] = [255, 0, 0];
    const GREEN: [u8; 3] = [0, 255, 0];
    const RED: [u8; 3] = [0, 0, 255];
    const WHITE: [u8; 3] = [255, 255, 255];
    const YELLOW: [u8; 3] = [0, 255, 255];
    const MAGENTA: [u8; 3] = [255, 0, 255];
    const BLACK: [u8; 3] = [0, 0, 0];

    fn solid(width: u32, height: u32, bgr: [u8; 3]) -> Picture {
        buffer(width, height, |_, _| bgr)
    }

    fn buffer(width: u32, height: u32, paint: impl Fn(u32, u32) -> [u8; 3]) -> Picture {
        let stride = width as usize * 4;
        let mut bgra = vec![0u8; stride * height as usize];
        for y in 0..height {
            for x in 0..width {
                let [b, g, r] = paint(x, y);
                let i = (y as usize * width as usize + x as usize) * 4;
                bgra[i..i + 4].copy_from_slice(&[b, g, r, 255]);
            }
        }
        Picture { width, height, stride, bgra }
    }

    fn shot(owner: Option<TargetBinding>, rect: [f64; 4], on_screen: bool, bgr: [u8; 3]) -> WindowShot {
        let pixels = solid(rect[2] as u32, rect[3] as u32, bgr);
        WindowShot { owner, on_screen, rect, pixels }
    }

    /// Front-first, as the X11 list is. The no-pid window is first, so it would
    /// cover the screen if capture forgot to drop it.
    fn stack() -> Vec<WindowShot> {
        vec![
            shot(None, [0.0, 0.0, 8.0, 4.0], true, GREEN),
            shot(Some(OTHER), [0.0, 0.0, 4.0, 4.0], true, RED),
            shot(Some(REUSED), [0.0, 0.0, 2.0, 2.0], true, MAGENTA),
            shot(Some(APP), [4.0, 0.0, 4.0, 4.0], true, YELLOW),
            shot(Some(APP), [0.0, 0.0, 8.0, 4.0], false, BLUE),
            shot(Some(APP), [0.0, 0.0, 8.0, 4.0], true, WHITE),
        ]
    }

    fn listed(shots: &[WindowShot]) -> Vec<WindowInfo> {
        shots.iter().filter_map(|s| {
            Some(WindowInfo { owner: s.owner?, rect: s.rect, on_screen: s.on_screen })
        }).collect()
    }

    fn jpeg_size(jpeg: &[u8]) -> Option<(u32, u32)> {
        let mut i = 2;
        while i + 9 < jpeg.len() {
            if jpeg[i] != 0xFF {
                return None;
            }
            let (marker, len) = (jpeg[i + 1], usize::from(jpeg[i + 2]) << 8 | usize::from(jpeg[i + 3]));
            if (0xC0..=0xC2).contains(&marker) {
                return Some((u32::from(jpeg[i + 7]) << 8 | u32::from(jpeg[i + 8]), u32::from(jpeg[i + 5]) << 8 | u32::from(jpeg[i + 6])));
            }
            i += 2 + len;
        }
        None
    }

    #[test]
    fn a_root_window_buffer_is_the_full_screen_frame() {
        let root = RootImage {
            origin_x: 0,
            origin_y: 0,
            picture: buffer(8, 4, |x, _| if x < 4 { BLUE } else { YELLOW }),
        };
        let display = [0.0, 0.0, 8.0, 4.0];
        let plan = plan_capture(&CaptureScope::FullScreen { display: 1 }, display, &listed(&stack())).unwrap();
        assert!(plan.keep.is_none() && plan.target.is_none());
        let (canvas, owner) = compose(&root, &stack(), &plan).unwrap();
        assert_eq!(owner, None, "full screen is not a process");
        assert_eq!((canvas.width, canvas.height), (8, 4));
        assert_eq!((canvas.pixel(0, 0), canvas.pixel(3, 3)), (BLUE, BLUE));
        assert_eq!((canvas.pixel(4, 0), canvas.pixel(7, 3)), (YELLOW, YELLOW));
        // The bound window is white and the no-pid window is green. Neither replaces the root.
        assert_ne!(canvas.pixel(0, 0), WHITE);
        assert_ne!(canvas.pixel(0, 0), GREEN);

        let frame = capture_frame(&root, &stack(), &plan, &mut PixelDiff::default()).unwrap();
        assert_eq!(frame.owner, None);
        assert_eq!((frame.width, frame.height), (8, 4));
        assert_eq!(&frame.jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&frame.jpeg[frame.jpeg.len() - 2..], &[0xFF, 0xD9]);
        assert_eq!(jpeg_size(&frame.jpeg), Some((8, 4)));
    }

    #[test]
    fn full_screen_shrinks_the_long_edge() {
        let root = RootImage { origin_x: 0, origin_y: 0, picture: solid(2000, 1, WHITE) };
        let plan = CapturePlan { region: [0.0, 0.0, 2000.0, 1.0], keep: None, windows: None, target: None };
        let (canvas, owner) = compose(&root, &[], &plan).unwrap();
        assert_eq!(owner, None);
        assert_eq!((canvas.width, canvas.height), (1280, 1));
        assert!(canvas.width <= MAX_EDGE);
        assert_eq!(canvas.pixel(0, 0), WHITE);
        assert_eq!(canvas.pixel(1279, 0), WHITE);
        assert_eq!(fit(2560, 1440, MAX_EDGE), (1280, 720));
        assert_eq!(fit(800, 600, MAX_EDGE), (800, 600));
    }

    #[test]
    fn private_mode_composites_only_the_bound_pid_and_leaves_a_window_with_no_pid_out() {
        let shots = stack();
        let display = [0.0, 0.0, 8.0, 4.0];
        let scope = CaptureScope::Private { display: 1, binding: APP, name: "app".into() };
        let plan = plan_capture(&scope, display, &listed(&shots)).unwrap();
        assert_eq!(plan.target, Some(APP));
        assert_eq!(plan.windows, Some(2), "the minimized window is not in the plan");
        // A root that is none of the window colours. Private mode must not sample it.
        let root = RootImage { origin_x: 0, origin_y: 0, picture: solid(8, 4, [1, 2, 3]) };
        let (canvas, owner) = compose(&root, &shots, &plan).unwrap();
        assert_eq!(owner, Some(APP));
        assert_eq!((canvas.width, canvas.height), (8, 4));
        // The target's back window, not the no-pid green, the other app's red,
        // the reused pid's magenta, or the minimized blue.
        assert_eq!(canvas.pixel(0, 0), WHITE);
        assert_eq!(canvas.pixel(1, 1), WHITE);
        assert_eq!(canvas.pixel(3, 3), WHITE);
        // The target's front window covers the right half.
        assert_eq!(canvas.pixel(4, 0), YELLOW);
        assert_eq!(canvas.pixel(7, 3), YELLOW);
        assert!(canvas.bgr.chunks_exact(3).all(|px| px != GREEN && px != RED && px != MAGENTA && px != BLUE));

        let mut pixels = PixelDiff::default();
        let frame = capture_frame(&root, &shots, &plan, &mut pixels).unwrap();
        assert_eq!(frame.owner, Some(APP));
        assert_eq!((frame.width, frame.height), (8, 4));
        assert_eq!(&frame.jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(jpeg_size(&frame.jpeg), Some((8, 4)));
        // First frame of this composite: the whole canvas, still only the target.
        assert_eq!(pixels.last_changed_rect(), Some(vec![0, 0, 8, 4]));
    }

    #[test]
    fn the_dirty_rectangle_is_the_pixels_that_differ() {
        let plan = CapturePlan { region: [0.0, 0.0, 8.0, 6.0], keep: None, windows: None, target: None };
        let black = RootImage { origin_x: 0, origin_y: 0, picture: solid(8, 6, BLACK) };
        let changed = RootImage {
            origin_x: 0,
            origin_y: 0,
            picture: buffer(8, 6, |x, y| if (x, y) == (2, 1) || (x, y) == (3, 4) { WHITE } else { BLACK }),
        };
        let mut pixels = PixelDiff::default();
        let first = capture_frame(&black, &[], &plan, &mut pixels).unwrap();
        assert_eq!((first.width, first.height), (8, 6));
        assert_eq!(pixels.last_changed_rect(), Some(vec![0, 0, 8, 6]));
        // Sent. The next rectangle is against this frame, not against a grab that never left.
        pixels.commit();

        capture_frame(&black, &[], &plan, &mut pixels).unwrap();
        assert_eq!(pixels.last_changed_rect(), Some(vec![]));
        pixels.commit();

        // (2, 1) and (3, 4): x 2..=3, y 1..=4. Not the whole 8 by 6 frame.
        capture_frame(&changed, &[], &plan, &mut pixels).unwrap();
        assert_eq!(pixels.last_changed_rect(), Some(vec![2, 1, 2, 4]));

        // Not committed, so the changed pixels are not the baseline. The next
        // look is still the whole frame.
        let mut held = PixelDiff::default();
        capture_frame(&black, &[], &plan, &mut held).unwrap();
        capture_frame(&changed, &[], &plan, &mut held).unwrap();
        assert_eq!(held.last_changed_rect(), Some(vec![0, 0, 8, 6]));
    }

    #[test]
    fn a_window_with_no_pid_never_becomes_the_frame() {
        let only = vec![shot(None, [0.0, 0.0, 8.0, 4.0], true, GREEN)];
        let plan = CapturePlan {
            region: [0.0, 0.0, 8.0, 4.0],
            keep: Some(vec![[0.0, 0.0, 8.0, 4.0]]),
            windows: Some(1),
            target: Some(APP),
        };
        let err = compose(&RootImage::empty(), &only, &plan).unwrap_err();
        assert!(err.contains("no frame"), "{err}");
        assert!(!err.contains("not built"), "{err}");
    }

    #[test]
    fn a_zpixmap_decodes_to_the_root_buffer() {
        // 32-bit little-endian, the layout a typical X server uses: B, G, R, pad.
        let le = PixmapLayout {
            bits_per_pixel: 32,
            scanline_pad: 32,
            red_mask: 0x00FF_0000,
            green_mask: 0x0000_FF00,
            blue_mask: 0x0000_00FF,
            little_endian: true,
        };
        let bytes = [10, 20, 30, 0xAA, 1, 2, 3, 0xBB];
        let picture = decode_zpixmap(&bytes, 2, 1, le).unwrap();
        assert_eq!(&picture.bgra[..4], &[10, 20, 30, 255]);
        assert_eq!(&picture.bgra[4..], &[1, 2, 3, 255]);
        let root = RootImage { origin_x: 0, origin_y: 0, picture };
        let plan = CapturePlan { region: [0.0, 0.0, 2.0, 1.0], keep: None, windows: None, target: None };
        let (canvas, owner) = compose(&root, &[], &plan).unwrap();
        assert_eq!(owner, None);
        assert_eq!((canvas.pixel(0, 0), canvas.pixel(1, 0)), ([10, 20, 30], [1, 2, 3]));

        // The same pixel big-endian, and a 24-bit row whose pad byte is not a pixel.
        let be = PixmapLayout { little_endian: false, ..le };
        let be_bytes = [0x00, 0x1E, 0x14, 0x0A];
        let one = decode_zpixmap(&be_bytes, 1, 1, be).unwrap();
        assert_eq!(&one.bgra[..3], &[10, 20, 30]);
        let wide = PixmapLayout { bits_per_pixel: 24, ..le };
        let padded = decode_zpixmap(&[7, 8, 9, 0xFF], 1, 1, wide).unwrap();
        assert_eq!(padded.width, 1);
        assert_eq!(&padded.bgra[..3], &[7, 8, 9]);

        // 16-bit 5-6-5, red channel scaled up to 8 bits.
        let rgb565 = PixmapLayout {
            bits_per_pixel: 16,
            scanline_pad: 32,
            red_mask: 0xF800,
            green_mask: 0x07E0,
            blue_mask: 0x001F,
            little_endian: true,
        };
        let red = decode_zpixmap(&[0x00, 0xF8, 0, 0], 1, 1, rgb565).unwrap();
        assert_eq!(&red.bgra[..3], &[0, 0, 255]);

        assert!(decode_zpixmap(&[0, 0, 0], 1, 1, le).is_err(), "a short buffer is refused");
        assert!(decode_zpixmap(&[], 0, 1, le).is_err());
    }

    #[test]
    fn the_front_window_of_the_target_covers_the_one_behind_it() {
        // Area mapping: one blue pixel and three black ones under a single canvas pixel.
        let pic = Picture {
            width: 2,
            height: 2,
            stride: 8,
            bgra: vec![255, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255],
        };
        let mut tiny = Canvas::black(2, 1);
        assert!(tiny.draw_scaled([0, 0, 4, 2], [0, 0, 2, 2], &pic));
        assert_eq!((tiny.pixel(0, 0), tiny.pixel(1, 0)), ([64, 0, 0], BLACK));
    }
}
