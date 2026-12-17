//! Building a frame from captured pixels: which windows go in, where each one
//! lands, what stays black, and how large the frame is.
//!
//! Pure and tested on any OS. The Windows.Graphics.Capture, Direct3D and JPEG
//! calls live in `capture_win`.

use freefall_client_core::privacy::TargetBinding;

use crate::wnd::Window;

/// `[x, y, w, h]` in physical pixels of the virtual screen.
pub type Rect = [i32; 4];

/// Longest edge of a frame sent to the brain, like the other clients.
pub const MAX_EDGE: u32 = 1280;
/// A window narrower or shorter than this shows nothing worth a capture
/// (the helper windows some apps keep on screen): it is not captured.
pub const MIN_WINDOW: i32 = 8;
/// No display or window is larger than this on a side; a larger size is a
/// mistake and is refused rather than allocated.
pub const MAX_SIDE: i32 = 16384;

/// A rectangle in whole pixels, or None when it is empty, not finite or absurdly large.
pub fn to_px(r: [f64; 4]) -> Option<Rect> {
    if !r.iter().all(|v| v.is_finite() && v.abs() < 1e7) {
        return None;
    }
    let (x, y) = (r[0].round() as i32, r[1].round() as i32);
    let (w, h) = ((r[0] + r[2]).round() as i32 - x, (r[1] + r[3]).round() as i32 - y);
    (w > 0 && h > 0 && w <= MAX_SIDE && h <= MAX_SIDE).then_some([x, y, w, h])
}

pub fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let (x1, y1) = (a[0].max(b[0]), a[1].max(b[1]));
    let (x2, y2) = ((a[0] + a[2]).min(b[0] + b[2]), (a[1] + a[3]).min(b[1] + b[3]));
    (x2 > x1 && y2 > y1).then_some([x1, y1, x2 - x1, y2 - y1])
}

/// Pixels as Direct3D hands them over: BGRA, rows `stride` bytes apart.
#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub bgra: Vec<u8>,
}

impl Picture {
    /// The whole picture as a frame, its long edge at most `max_edge`: what a
    /// full-screen frame is. None when the buffer is shorter than it claims.
    pub fn scaled(&self, max_edge: u32) -> Option<Canvas> {
        let (w, h) = (self.width as usize, self.height as usize);
        let whole = w > 0 && h > 0 && self.stride >= w * 4 && self.bgra.len() >= self.stride * (h - 1) + w * 4;
        whole.then(|| {
            let (to_w, to_h) = fit(self.width, self.height, max_edge);
            shrink(&self.bgra, self.stride, 4, [self.width, self.height], [to_w, to_h])
        })
    }
}

/// A frame being built: BGR, three bytes a pixel, rows packed. It starts
/// black, and only [`Canvas::draw`] and [`Canvas::draw_scaled`] put pixels
/// into it.
#[derive(Debug, Clone, PartialEq)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub bgr: Vec<u8>,
}

impl Canvas {
    pub fn black(width: u32, height: u32) -> Canvas {
        Canvas { width, height, bgr: vec![0; width as usize * height as usize * 3] }
    }

    /// `[b, g, r]` at a pixel.
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 3] {
        let i = (y as usize * self.width as usize + x as usize) * 3;
        [self.bgr[i], self.bgr[i + 1], self.bgr[i + 2]]
    }

    /// Draw a window (or a monitor) that sits at `rect` on screen into this
    /// canvas, which shows `region`. `pic` is its picture, top-left pixel at
    /// the rect's top-left corner.
    ///
    /// Only the part of the rect inside the region is drawn, and never a
    /// pixel outside the rect, even when the picture is larger than the
    /// window. Where the picture is smaller the canvas stays black: nothing
    /// is stretched. Returns whether anything was drawn.
    pub fn draw(&mut self, region: Rect, rect: Rect, pic: &Picture) -> bool {
        if (region[2], region[3]) != (self.width as i32, self.height as i32) {
            return false; // not this canvas's region
        }
        let Some(part) = intersect(rect, region) else { return false };
        // The part's offset in the picture, clipped to the pixels the picture has.
        let (sx, sy) = ((part[0] - rect[0]) as usize, (part[1] - rect[1]) as usize);
        let cols = (part[2] as usize).min((pic.width as usize).saturating_sub(sx));
        let rows = (part[3] as usize).min((pic.height as usize).saturating_sub(sy));
        if cols == 0 || rows == 0 {
            return false;
        }
        let (dx, dy) = ((part[0] - region[0]) as usize, (part[1] - region[1]) as usize);
        for row in 0..rows {
            let from = (sy + row) * pic.stride + sx * 4;
            let Some(src) = pic.bgra.get(from..from + cols * 4) else { return row > 0 }; // a short buffer
            let to = ((dy + row) * self.width as usize + dx) * 3;
            for (out, px) in self.bgr[to..to + cols * 3].chunks_exact_mut(3).zip(src.chunks_exact(4)) {
                out.copy_from_slice(&px[..3]); // alpha is dropped: a frame is opaque
            }
        }
        true
    }

    /// Draw `pic` over this canvas. `pic` is premultiplied BGRA, the order
    /// Windows.Graphics.Capture uses. An opaque pixel replaces what is there.
    /// A transparent pixel stays as it was, so a layered window does not paint
    /// black over the window behind it. Returns whether any pixel was covered.
    pub fn draw_over(&mut self, region: Rect, rect: Rect, pic: &Picture) -> bool {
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
        let mut drew = false;
        for row in 0..rows {
            let from = (sy + row) * pic.stride + sx * 4;
            let Some(src) = pic.bgra.get(from..from + cols * 4) else { return drew };
            let to = ((dy + row) * self.width as usize + dx) * 3;
            for (out, px) in self.bgr[to..to + cols * 3].chunks_exact_mut(3).zip(src.chunks_exact(4)) {
                let a = u16::from(px[3]);
                if a == 0 {
                    continue;
                }
                if a == 255 {
                    out.copy_from_slice(&px[..3]);
                } else {
                    let inv = 255 - a;
                    for c in 0..3 {
                        out[c] = (u16::from(px[c]) + (u16::from(out[c]) * inv + 127) / 255) as u8;
                    }
                }
                drew = true;
            }
        }
        drew
    }

    /// Draw the window at `rect` into this canvas. The canvas is `region`
    /// already fitted so its long edge is at most [`MAX_EDGE`], and screen
    /// coordinates map into canvas pixels at one scale, output size / region
    /// size, on each axis (the fitted scale, apart from a pixel of rounding).
    ///
    /// Area mapping, the same spans and rounding as `shrink`: a canvas pixel
    /// averages the window's pixels that fall under it. Pixels outside the
    /// window are not sampled, so the black around a window is not mixed into
    /// its colour, nothing is painted outside the window or the canvas, and a
    /// pixel the window misses stays as it was. A picture smaller than its
    /// window is not stretched. When the region already fits, the scale is 1
    /// and the pixels match [`Canvas::draw`].
    pub fn draw_scaled(&mut self, region: Rect, rect: Rect, pic: &Picture) -> bool {
        let (rw, rh) = (region[2], region[3]);
        if rw <= 0 || rh <= 0 || self.width == 0 || self.height == 0 {
            return false;
        }
        // A fitted frame is never larger than the region it shows.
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
        // The visible window, in region-local pixels.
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

/// A size with the longer edge at most `max_edge`, aspect kept, never enlarged.
pub fn fit(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let long = width.max(height);
    if long <= max_edge || long == 0 {
        return (width, height);
    }
    let s = f64::from(max_edge) / f64::from(long);
    (((f64::from(width) * s).round() as u32).max(1), ((f64::from(height) * s).round() as u32).max(1))
}

/// Shrink a frame to at most `max_edge` on its long side.
pub fn downscale(c: Canvas, max_edge: u32) -> Canvas {
    let (w, h) = fit(c.width, c.height, max_edge);
    if (w, h) == (c.width, c.height) {
        return c;
    }
    shrink(&c.bgr, c.width as usize * 3, 3, [c.width, c.height], [w, h])
}

/// The source columns (or rows) under each output column (or row). Output `i`
/// covers `[i * from / to, (i + 1) * from / to)`, at least one pixel, never
/// past `from`. [`shrink`] and [`Canvas::draw_scaled`] sample on this grid.
fn spans(from: u32, to: u32) -> Vec<(usize, usize)> {
    (0..to)
        .map(|i| {
            let a = (u64::from(i) * u64::from(from) / u64::from(to)) as usize;
            let b = (u64::from(i + 1) * u64::from(from) / u64::from(to)) as usize;
            (a, b.max(a + 1).min(from as usize))
        })
        .collect()
}

/// Resample `from` pixels (`bpp` bytes each, blue, green, red first, rows
/// `stride` bytes apart) to `to` pixels of BGR. Each output pixel is the
/// average of the source pixels under it, so small text stays legible.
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

/// The windows capture can show: not the tiny ones, and not those Windows
/// would not let us capture (`refused`, each with the owner it had then). A
/// frame is planned from these only, so an app with nothing else on screen
/// has no frame, like an app with no window.
pub fn capturable(listing: &[Window], refused: &[(isize, TargetBinding)]) -> Vec<Window> {
    listing
        .iter()
        .filter(|w| !w.info.on_screen || to_px(w.info.rect).is_some_and(|r| r[2] >= MIN_WINDOW && r[3] >= MIN_WINDOW))
        .filter(|w| !refused.contains(&(w.hwnd, w.info.owner)))
        .cloned()
        .collect()
}

/// The windows a Private-mode plan lets into a frame: the target's on-screen
/// windows on the display, front to back, each with its handle and its whole
/// rectangle. The rule is the core's `plan_capture`, applied to the listing
/// the plan was made from.
///
/// None when that does not give exactly the plan's `keep` rectangles: the
/// plan belongs to another listing, and nothing is captured on a guess.
pub fn kept_windows(listing: &[Window], target: TargetBinding, bounds: [f64; 4], keep: &[[f64; 4]]) -> Option<Vec<(isize, Rect)>> {
    let bounds_px = to_px(bounds)?;
    let mine: Vec<(isize, Rect)> = listing
        .iter()
        .filter(|w| w.info.owner == target && w.info.on_screen)
        .filter_map(|w| Some((w.hwnd, to_px(w.info.rect)?)))
        .filter(|(_, rect)| intersect(*rect, bounds_px).is_some())
        .collect();
    let same = mine.len() == keep.len()
        && mine.iter().zip(keep).all(|((_, rect), kept)| intersect(*rect, bounds_px) == to_px(*kept));
    same.then_some(mine)
}

/// The one process whose on-screen windows are exactly `keep`.
///
/// `CapturePlan` on main names the rectangles and not the process they belong
/// to (`target` is not a field). The session plans those rectangles for one
/// process, so the process is the one listing entry that reproduces them.
/// More than one process with the same rectangles is an error: capturing
/// either would be a guess.
pub fn owner_of_keep(listing: &[Window], bounds: [f64; 4], keep: &[[f64; 4]]) -> Result<TargetBinding, String> {
    let mut seen = Vec::new();
    let mut matched = Vec::new();
    for w in listing {
        if seen.contains(&w.info.owner) {
            continue;
        }
        seen.push(w.info.owner);
        if kept_windows(listing, w.info.owner, bounds, keep).is_some() {
            matched.push(w.info.owner);
        }
    }
    match matched.as_slice() {
        [one] => Ok(*one),
        [] => Err("capture: the windows changed since this frame was planned".into()),
        _ => Err("capture: more than one app has these rectangles, and the plan does not name a target".into()),
    }
}

/// A display as Windows lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct Monitor {
    pub handle: isize,
    pub rect: Rect,
    pub primary: bool,
}

/// Display ids for the session: 1 is the primary monitor (the default
/// display), the others follow left to right, then top to bottom.
pub fn number(mut monitors: Vec<Monitor>) -> Vec<(u32, Monitor)> {
    monitors.sort_by_key(|m| (!m.primary, m.rect[0], m.rect[1]));
    monitors.into_iter().enumerate().map(|(i, m)| (i as u32 + 1, m)).collect()
}

/// The display that shows most of `rect`, or None when it is on none of them.
pub fn display_of(rect: Rect, displays: &[(u32, Monitor)]) -> Option<u32> {
    displays
        .iter()
        .filter_map(|(id, m)| intersect(rect, m.rect).map(|part| (i64::from(part[2]) * i64::from(part[3]), *id)))
        .max_by_key(|(area, id)| (*area, std::cmp::Reverse(*id)))
        .map(|(_, id)| id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::backend::FrameDiff;
    use freefall_client_core::privacy::{CaptureScope, WindowInfo, plan_capture};

    const BLACK: [u8; 3] = [0, 0, 0];
    const WHITE: [u8; 3] = [255, 255, 255];
    const YELLOW: [u8; 3] = [0, 255, 255]; // b, g, r

    /// A picture of one colour, with row padding like a mapped texture has.
    fn solid(width: u32, height: u32, bgr: [u8; 3]) -> Picture {
        let stride = width as usize * 4 + 12;
        let mut bgra = vec![0x55; stride * height as usize]; // padding bytes are never read
        for y in 0..height as usize {
            for x in 0..width as usize {
                bgra[y * stride + x * 4..y * stride + x * 4 + 4].copy_from_slice(&[bgr[0], bgr[1], bgr[2], 255]);
            }
        }
        Picture { width, height, stride, bgra }
    }

    #[test]
    fn a_frame_holds_the_windows_and_black_everywhere_else() {
        let (main, dialog) = ([100, 100, 400, 300], [450, 350, 200, 100]);
        let region = [92, 92, 566, 366];
        let mut c = Canvas::black(566, 366);
        assert!(c.draw(region, main, &solid(400, 300, WHITE))); // back to front
        assert!(c.draw(region, dialog, &solid(200, 100, YELLOW)));
        assert_eq!(c.pixel(0, 0), BLACK, "padding");
        assert_eq!(c.pixel(565, 20), BLACK, "right of the main window");
        assert_eq!(c.pixel(8, 8), WHITE);
        assert_eq!((c.pixel(407, 200), c.pixel(8, 307)), (WHITE, WHITE), "the main window's last column and row");
        assert_eq!((c.pixel(400, 300), c.pixel(407, 307)), (YELLOW, YELLOW), "the window in front covers the one behind");
        assert_eq!(c.pixel(560, 300), BLACK, "right of the dialog");
        assert_eq!(c.pixel(408, 100), BLACK, "right of the main window, above the dialog");
    }

    #[test]
    fn a_picture_never_paints_outside_its_own_window() {
        let (target, region) = ([100, 100, 200, 100], [50, 50, 400, 300]);
        // A picture larger than the window (a resize in flight): only the window's rectangle is drawn.
        let mut c = Canvas::black(400, 300);
        assert!(c.draw(region, target, &solid(900, 900, WHITE)));
        assert_eq!((c.pixel(49, 49), c.pixel(250, 150)), (BLACK, BLACK));
        assert_eq!((c.pixel(50, 50), c.pixel(249, 149)), (WHITE, WHITE));
        // A smaller picture leaves the rest black instead of stretching.
        let mut c = Canvas::black(400, 300);
        assert!(c.draw(region, target, &solid(20, 20, WHITE)));
        assert_eq!((c.pixel(60, 60), c.pixel(80, 80)), (WHITE, BLACK));
        // A window partly off the region is clipped to it, and its picture is read from the right offset.
        let mut c = Canvas::black(400, 300);
        let mut half = solid(200, 100, WHITE);
        half.bgra[..4].copy_from_slice(&[0, 255, 255, 255]); // its top-left pixel is yellow
        assert!(c.draw(region, [-50, 20, 200, 100], &half));
        assert_eq!((c.pixel(0, 0), c.pixel(99, 69), c.pixel(100, 0)), (WHITE, WHITE, BLACK), "the yellow corner is off the region");
        // Outside the region, or a region that is not this canvas's: nothing.
        assert!(!c.draw(region, [900, 900, 10, 10], &solid(10, 10, WHITE)));
        assert!(!Canvas::black(10, 10).draw(region, target, &solid(200, 100, WHITE)));
        // A buffer shorter than it claims is not read past its end.
        let mut short = solid(200, 100, WHITE);
        short.bgra.truncate(short.stride * 10);
        let mut c = Canvas::black(400, 300);
        c.draw(region, target, &short);
        assert_eq!((c.pixel(50, 55), c.pixel(50, 140)), (WHITE, BLACK));
    }

    #[test]
    fn a_transparent_pixel_leaves_the_pixel_behind_it() {
        let region = [0, 0, 4, 2];
        let mut back = Canvas::black(4, 2);
        assert!(back.draw(region, [0, 0, 4, 2], &solid(4, 2, WHITE)));
        // Premultiplied: opaque red, fully clear, and a half-covered red over white.
        let mut pic = solid(4, 1, [0, 0, 255]);
        pic.bgra[4..8].copy_from_slice(&[0, 0, 0, 0]);
        pic.bgra[8..12].copy_from_slice(&[0, 0, 128, 128]);
        assert!(back.draw_over(region, [0, 0, 4, 1], &pic));
        assert_eq!(back.pixel(0, 0), [0, 0, 255], "opaque replaces");
        assert_eq!(back.pixel(1, 0), WHITE, "alpha 0 does not paint black");
        assert_eq!(back.pixel(2, 0), [127, 127, 255], "premultiplied red over white");
        assert_eq!(back.pixel(0, 1), WHITE, "the row below is untouched");
        assert!(!Canvas::black(2, 2).draw_over(region, [0, 0, 4, 1], &pic));
    }

    #[test]
    fn frames_are_shrunk_to_the_long_edge_and_never_enlarged() {
        assert_eq!(fit(2560, 1440, 1280), (1280, 720));
        assert_eq!(fit(1080, 1920, 1280), (720, 1280));
        assert_eq!(fit(800, 600, 1280), (800, 600));
        assert_eq!(fit(3000, 1, 1280), (1280, 1));
        let mut c = Canvas::black(400, 200);
        c.draw([0, 0, 400, 200], [0, 0, 200, 200], &solid(200, 200, WHITE)); // left half white
        let small = downscale(c.clone(), 100);
        assert_eq!((small.width, small.height, small.bgr.len()), (100, 50, 100 * 50 * 3));
        assert_eq!((small.pixel(0, 0), small.pixel(49, 49), small.pixel(50, 0), small.pixel(99, 49)), (WHITE, WHITE, BLACK, BLACK));
        // An edge that does not divide evenly: every pixel is still an average of real ones.
        let odd = downscale(c.clone(), 150);
        assert_eq!((odd.width, odd.height), (150, 75));
        assert_eq!((odd.pixel(0, 0), odd.pixel(149, 74)), (WHITE, BLACK));
        assert_eq!(downscale(c.clone(), 1280), c, "small frames are sent as they are");
        // A checkerboard averages to mid grey.
        let mut board = Canvas::black(4, 4);
        for (i, px) in board.bgr.chunks_exact_mut(3).enumerate() {
            px.fill(if (i % 4 + i / 4) % 2 == 0 { 255 } else { 0 });
        }
        assert_eq!(downscale(board, 2).pixel(1, 1), [128, 128, 128]);
    }

    #[test]
    fn a_fitted_canvas_keeps_each_window_inside_the_long_edge() {
        // Area mapping: one blue pixel and three black ones under a single canvas pixel.
        // The average rounds half up, the same way shrink does.
        let pic = Picture {
            width: 2,
            height: 2,
            stride: 8,
            bgra: vec![255, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255],
        };
        let mut tiny = Canvas::black(2, 1);
        assert!(tiny.draw_scaled([0, 0, 4, 2], [0, 0, 2, 2], &pic));
        assert_eq!((tiny.pixel(0, 0), tiny.pixel(1, 0)), ([64, 0, 0], BLACK));

        // A display larger than MAX_EDGE. The frame is the fitted size, and a window
        // that sat inside the region still lands inside that canvas.
        let region = [-1920, -100, 2560, 1440];
        let (width, height) = fit(region[2] as u32, region[3] as u32, MAX_EDGE);
        assert!(region[2] as u32 > MAX_EDGE);
        assert_eq!((width, height), (1280, 720));
        assert!(width.max(height) <= MAX_EDGE);
        let window = [-1820, 100, 400, 300]; // region-local (100, 200)
        let mut window_pic = solid(400, 300, WHITE);
        window_pic.bgra[..3].copy_from_slice(&YELLOW);
        let mut canvas = Canvas::black(width, height);
        assert!(canvas.draw_scaled(region, window, &window_pic));
        assert_eq!(canvas.bgr.len(), width as usize * height as usize * 3);
        assert!(canvas.width.max(canvas.height) <= MAX_EDGE);
        // Half scale: local (100, 200) is canvas (50, 100). That pixel averages the
        // yellow corner with the three white pixels beside it; the window's far corner is white.
        assert_eq!((canvas.pixel(50, 100), canvas.pixel(51, 100), canvas.pixel(249, 249)), ([191, 255, 255], WHITE, WHITE));
        assert_eq!(canvas.pixel(0, 0), BLACK, "outside every window");
        assert_eq!(canvas.pixel(49, 100), BLACK, "left of the window");
        assert_eq!(canvas.pixel(250, 249), BLACK, "right of the window");
        assert_eq!(canvas.pixel(50, 99), BLACK, "above the window");
        assert_eq!(canvas.pixel(249, 250), BLACK, "below the window");

        // Off a pixel boundary the window still stays inside, and the black beside it is not mixed in.
        let mut edge = Canvas::black(width, height);
        assert!(edge.draw_scaled(region, [-1821, -100, 40, 40], &solid(40, 40, WHITE)));
        assert_eq!(
            (edge.pixel(48, 0), edge.pixel(49, 0), edge.pixel(69, 0), edge.pixel(70, 0)),
            (BLACK, WHITE, WHITE, BLACK)
        );
        assert_eq!((edge.pixel(49, 19), edge.pixel(49, 20)), (WHITE, BLACK));

        // A picture larger than its window does not paint outside the window.
        let mut wide = Canvas::black(width, height);
        assert!(wide.draw_scaled(region, [-1920, -100, 100, 100], &solid(300, 300, WHITE)));
        assert_eq!(
            (wide.pixel(0, 0), wide.pixel(49, 49), wide.pixel(50, 0), wide.pixel(0, 50)),
            (WHITE, WHITE, BLACK, BLACK)
        );

        // A smaller picture is not stretched.
        let mut narrow = Canvas::black(width, height);
        assert!(narrow.draw_scaled(region, [-1920, -100, 200, 200], &solid(50, 50, WHITE)));
        assert_eq!((narrow.pixel(0, 0), narrow.pixel(24, 24), narrow.pixel(25, 0)), (WHITE, WHITE, BLACK));

        // A window hanging off the region is clipped, and its picture is read
        // from the visible corner: the yellow outside the region never appears.
        let mut hung = solid(100, 80, YELLOW);
        for y in 20..80 {
            for x in 40..100 {
                let i = y * hung.stride + x * 4;
                hung.bgra[i..i + 3].copy_from_slice(&WHITE);
            }
        }
        let mut clipped_off = Canvas::black(width, height);
        assert!(clipped_off.draw_scaled(region, [-1960, -120, 100, 80], &hung));
        assert_eq!((clipped_off.pixel(0, 0), clipped_off.pixel(29, 29), clipped_off.pixel(30, 0)), (WHITE, WHITE, BLACK));

        // The front window covers the one behind where they share a canvas pixel.
        let mut stacked = Canvas::black(width, height);
        assert!(stacked.draw_scaled(region, [-1920, -100, 400, 400], &solid(400, 400, WHITE)));
        assert!(stacked.draw_scaled(region, [-1820, 0, 200, 200], &solid(200, 200, YELLOW)));
        assert_eq!((stacked.pixel(50, 50), stacked.pixel(149, 149), stacked.pixel(150, 50), stacked.pixel(0, 0)), (YELLOW, YELLOW, WHITE, WHITE));

        // Rows the buffer does not have are not read.
        let mut short = window_pic.clone();
        short.bgra.truncate(short.stride * 2);
        let mut partial = Canvas::black(width, height);
        assert!(partial.draw_scaled(region, window, &short));
        assert_eq!((partial.pixel(50, 100), partial.pixel(50, 101)), ([191, 255, 255], BLACK));

        let mut missed = Canvas::black(width, height);
        assert!(!missed.draw_scaled(region, [8000, 8000, 20, 20], &solid(20, 20, WHITE)));
        assert!(missed.bgr.iter().all(|&b| b == 0));

        // The region already fits: scale is 1, and the pixels are draw's, including a clipped corner.
        let fitted = [50, 50, 400, 300];
        let clipped = [-10, 20, 120, 80];
        let mut clip_pic = solid(120, 80, WHITE);
        clip_pic.bgra[..3].copy_from_slice(&YELLOW);
        let mut plain = Canvas::black(400, 300);
        let mut scaled = Canvas::black(400, 300);
        assert!(plain.draw(fitted, clipped, &clip_pic));
        assert!(scaled.draw_scaled(fitted, clipped, &clip_pic));
        assert_eq!(scaled, plain);

        // A canvas larger than its region would enlarge. A fitted frame never does.
        let mut bigger = Canvas::black(800, 600);
        assert!(!bigger.draw_scaled([0, 0, 400, 300], [10, 10, 20, 20], &solid(20, 20, WHITE)));
        assert!(bigger.bgr.iter().all(|&b| b == 0));
    }

    #[test]
    fn a_whole_picture_becomes_a_frame_without_its_padding_or_alpha() {
        // A full-screen picture: left half white, right half yellow, rows padded.
        let mut pic = solid(400, 200, WHITE);
        for y in 0..200 {
            for x in 200..400 {
                pic.bgra[y * pic.stride + x * 4..y * pic.stride + x * 4 + 3].copy_from_slice(&YELLOW);
            }
        }
        let same = pic.scaled(1280).unwrap();
        assert_eq!((same.width, same.height, same.bgr.len()), (400, 200, 400 * 200 * 3));
        assert_eq!((same.pixel(0, 0), same.pixel(199, 199), same.pixel(200, 0), same.pixel(399, 199)), (WHITE, WHITE, YELLOW, YELLOW));
        let small = pic.scaled(100).unwrap();
        assert_eq!((small.width, small.height), (100, 50));
        assert_eq!((small.pixel(49, 49), small.pixel(50, 0)), (WHITE, YELLOW), "the padding bytes are in neither");
        // The same pixels drawn onto a canvas and shrunk give the same frame.
        let mut canvas = Canvas::black(400, 200);
        canvas.draw([0, 0, 400, 200], [0, 0, 400, 200], &pic);
        assert_eq!(downscale(canvas, 100), small);
        // A buffer shorter than it claims is refused, not read past its end.
        pic.bgra.truncate(pic.stride * 150);
        assert_eq!(pic.scaled(100), None);
        assert_eq!(Picture { width: 0, height: 0, stride: 0, bgra: vec![] }.scaled(100), None);
    }

    const APP: TargetBinding = TargetBinding { pid: 42, start_time: 1000 };
    const OTHER: TargetBinding = TargetBinding { pid: 7, start_time: 5 };
    const DISPLAY: [f64; 4] = [0.0, 0.0, 1920.0, 1080.0];

    fn win(hwnd: isize, owner: TargetBinding, rect: [f64; 4], on_screen: bool) -> Window {
        Window { hwnd, ax_root: hwnd, info: WindowInfo { owner, rect, on_screen } }
    }

    fn plan(listing: &[Window], target: TargetBinding) -> Vec<[f64; 4]> {
        let infos: Vec<WindowInfo> = listing.iter().map(|w| w.info.clone()).collect();
        let scope = CaptureScope::Private { display: 1, binding: target, name: "app".into() };
        plan_capture(&scope, DISPLAY, &infos).unwrap().keep.unwrap()
    }

    #[test]
    fn only_the_targets_windows_are_captured_even_under_an_identical_rectangle() {
        let maximized = [0.0, 0.0, 1920.0, 1040.0];
        let listing = [
            win(1, OTHER, maximized, true), // another app, maximized, in front
            win(2, APP, maximized, true),   // the target, the very same rectangle
            win(3, APP, [1800.0, 900.0, 400.0, 300.0], true), // partly off the display
            win(4, APP, [-32000.0, -32000.0, 160.0, 28.0], false), // minimized
            win(5, APP, [5000.0, 100.0, 300.0, 200.0], true), // on another display
        ];
        let keep = plan(&listing, APP);
        let kept = kept_windows(&listing, APP, DISPLAY, &keep).unwrap();
        assert_eq!(kept, vec![(2, [0, 0, 1920, 1040]), (3, [1800, 900, 400, 300])], "front to back, whole rectangles");
        assert_eq!(owner_of_keep(&listing, DISPLAY, &keep).unwrap(), APP, "the second window tells the apps apart");
        assert_eq!(owner_of_keep(&listing, DISPLAY, &plan(&listing, OTHER)).unwrap(), OTHER);
        let twins = [win(1, OTHER, maximized, true), win(2, APP, maximized, true)];
        assert!(owner_of_keep(&twins, DISPLAY, &plan(&twins, APP)).unwrap_err().contains("does not name a target"));
        assert!(owner_of_keep(&listing, DISPLAY, &[]).is_err());
        assert_eq!(kept_windows(&listing, OTHER, DISPLAY, &plan(&listing, OTHER)).unwrap(), vec![(1, [0, 0, 1920, 1040])]);
        // A plan made from another listing is not acted on.
        assert_eq!(kept_windows(&listing[..2], APP, DISPLAY, &keep), None, "a window is missing");
        let mut moved = listing.to_vec();
        moved[2].info.rect[0] += 10.0;
        assert_eq!(kept_windows(&moved, APP, DISPLAY, &keep), None, "a window moved");
        assert_eq!(kept_windows(&listing, APP, DISPLAY, &[]), None);
    }

    #[test]
    fn tiny_and_refused_windows_are_not_planned_for() {
        let listing = [
            win(1, APP, [0.0, 0.0, 1.0, 1.0], true),       // a helper window, on screen
            win(2, APP, [100.0, 100.0, 800.0, 600.0], true),
            win(3, APP, [300.0, 300.0, 400.0, 300.0], true), // Windows would not capture this one
            win(4, APP, [-32000.0, -32000.0, 160.0, 28.0], false),
            win(3, OTHER, [0.0, 0.0, 500.0, 500.0], true), // the same handle value, another owner: not the refused one
        ];
        let hwnds = |ws: &[Window]| ws.iter().map(|w| (w.hwnd, w.info.owner.pid)).collect::<Vec<_>>();
        assert_eq!(hwnds(&capturable(&listing, &[(3, APP)])), vec![(2, 42), (4, 42), (3, 7)]);
        // The plan made from them asks for the large window only, and its region is not stretched to the others.
        let usable = capturable(&listing, &[(3, APP)]);
        assert_eq!(plan(&usable, APP), vec![[100.0, 100.0, 800.0, 600.0]]);
        assert_eq!(kept_windows(&usable, APP, DISPLAY, &plan(&usable, APP)).unwrap(), vec![(2, [100, 100, 800, 600])]);
        // Nothing but a helper window on screen: no plan, so no frame.
        let infos: Vec<WindowInfo> = capturable(&listing[..1], &[]).iter().map(|w| w.info.clone()).collect();
        let scope = CaptureScope::Private { display: 1, binding: APP, name: "app".into() };
        assert!(plan_capture(&scope, DISPLAY, &infos).is_err());
    }

    #[test]
    fn rectangles_become_whole_pixels_or_nothing() {
        assert_eq!(to_px([10.4, 20.6, 100.0, 50.0]), Some([10, 21, 100, 50]));
        assert_eq!(to_px([-1920.0, 0.0, 1920.0, 1080.0]), Some([-1920, 0, 1920, 1080]));
        for bad in [[0.0, 0.0, 0.0, 10.0], [0.0, 0.0, 10.0, -1.0], [0.0, 0.0, f64::NAN, 1.0], [0.0, 0.0, 1e9, 1.0], [0.0, 0.0, 20000.0, 10.0]] {
            assert_eq!(to_px(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn display_one_is_the_primary_and_a_window_belongs_to_the_display_showing_most_of_it() {
        let m = |handle, x, primary| Monitor { handle, rect: [x, 0, 1920, 1080], primary };
        let displays = number(vec![m(30, -1920, false), m(10, 1920, false), m(20, 0, true)]);
        assert_eq!(displays.iter().map(|(id, m)| (*id, m.handle)).collect::<Vec<_>>(), vec![(1, 20), (2, 30), (3, 10)]);
        assert_eq!(display_of([100, 100, 800, 600], &displays), Some(1));
        assert_eq!(display_of([1700, 100, 800, 600], &displays), Some(3), "580 of its 800 columns are on the right-hand display");
        assert_eq!(display_of([-500, 100, 800, 600], &displays), Some(2));
        assert_eq!(display_of([9000, 100, 800, 600], &displays), None);
    }

    #[test]
    fn canvas_bgr_is_the_dirty_rectangle() {
        let mut diff = FrameDiff::default();
        let first = Canvas::black(8, 6);
        assert_eq!(diff.observe(first.bgr.clone(), first.width, first.height), vec![0, 0, 8, 6]);
        assert_eq!(diff.observe(first.bgr.clone(), first.width, first.height), Vec::<i64>::new());
        let mut next = first.clone();
        let w = next.width;
        let at = |x: u32, y: u32| ((y * w + x) * 3) as usize;
        next.bgr[at(2, 1)] = 200;
        next.bgr[at(3, 4)] = 200;
        let h = next.height;
        // (2, 1) and (3, 4): x 2..=3, y 1..=4. Not the whole 8 by 6 canvas.
        assert_eq!(diff.observe(next.bgr, w, h), vec![2, 1, 2, 4]);
    }
}
