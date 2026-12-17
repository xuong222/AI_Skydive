//! Draw the menu-bar popover. Colours and positions come from [`crate::face`].

use freefall_client_core::protocol::Mode;

use crate::face::{self, Frame, Link, Palette, Popover, Px, Sheet, Snap, TaskFace};
use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE,
    DT_VCENTER, DT_WORDBREAK, DRAW_TEXT_FORMAT, DeleteObject, DrawTextW, Ellipse, FillRect, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, HDC,
    HGDIOBJ, PS_SOLID, RoundRect, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::core::w;

pub fn paint(hdc: HDC, snap: &Snap, scale: f64, focused: bool) {
    let colors = face::palette(dark_flag());
    let frame = face::layout(snap);
    let d = Drawer { hdc, scale, colors };
    let (w, h) = match &frame {
        Frame::Popover(view) => (view.width, view.height),
        Frame::History(view) | Frame::Settings(view) => (view.width, view.height),
    };
    d.fill(Px::new(0, 0, w, h), colors.surface);
    match &frame {
        Frame::Popover(view) => d.popover(snap, view, focused),
        Frame::History(view) => d.history(snap, view),
        Frame::Settings(view) => d.settings(snap, view),
    }
}

fn dark_slot() -> &'static std::sync::atomic::AtomicBool {
    static DARK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    &DARK
}

pub fn set_dark(dark: bool) {
    dark_slot().store(dark, std::sync::atomic::Ordering::Relaxed);
}

pub fn is_dark() -> bool {
    dark_flag()
}

fn dark_flag() -> bool {
    dark_slot().load(std::sync::atomic::Ordering::Relaxed)
}

struct Drawer {
    hdc: HDC,
    scale: f64,
    colors: Palette,
}

impl Drawer {
    fn p(&self, v: i32) -> i32 {
        (v as f64 * self.scale).round() as i32
    }

    fn rect(&self, r: Px) -> RECT {
        RECT { left: self.p(r.x), top: self.p(r.y), right: self.p(r.x + r.w), bottom: self.p(r.y + r.h) }
    }

    fn fill(&self, r: Px, rgb: u32) {
        let rect = self.rect(r);
        unsafe {
            let brush = CreateSolidBrush(cref(rgb));
            FillRect(self.hdc, &rect, brush);
            let _ = DeleteObject(HGDIOBJ(brush.0));
        }
    }

    fn round(&self, r: Px, radius: i32, fill: u32, edge: u32) {
        let rect = self.rect(r);
        let rad = self.p(radius).max(1);
        unsafe {
            let brush = CreateSolidBrush(cref(fill));
            let pen = CreatePen(PS_SOLID, 1, cref(edge));
            let old_b = SelectObject(self.hdc, HGDIOBJ(brush.0));
            let old_p = SelectObject(self.hdc, HGDIOBJ(pen.0));
            let _ = RoundRect(self.hdc, rect.left, rect.top, rect.right, rect.bottom, rad, rad);
            let _ = SelectObject(self.hdc, old_b);
            let _ = SelectObject(self.hdc, old_p);
            let _ = DeleteObject(HGDIOBJ(brush.0));
            let _ = DeleteObject(HGDIOBJ(pen.0));
        }
    }

    fn circle(&self, r: Px, fill: u32, edge: u32) {
        let rect = self.rect(r);
        unsafe {
            let brush = CreateSolidBrush(cref(fill));
            let pen = CreatePen(PS_SOLID, 1, cref(edge));
            let old_b = SelectObject(self.hdc, HGDIOBJ(brush.0));
            let old_p = SelectObject(self.hdc, HGDIOBJ(pen.0));
            let _ = Ellipse(self.hdc, rect.left, rect.top, rect.right, rect.bottom);
            let _ = SelectObject(self.hdc, old_b);
            let _ = SelectObject(self.hdc, old_p);
            let _ = DeleteObject(HGDIOBJ(brush.0));
            let _ = DeleteObject(HGDIOBJ(pen.0));
        }
    }

    fn label(&self, r: Px, text: &str, rgb: u32, size: i32, weight: i32, format: DRAW_TEXT_FORMAT) {
        if text.is_empty() || r.w <= 0 || r.h <= 0 {
            return;
        }
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let mut rect = self.rect(r);
        unsafe {
            let font = CreateFontW(
                -self.p(size).max(1),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                FONT_OUTPUT_PRECISION(0),
                FONT_CLIP_PRECISION(0),
                CLEARTYPE_QUALITY,
                0,
                w!("Segoe UI"),
            );
            let old = SelectObject(self.hdc, HGDIOBJ(font.0));
            SetTextColor(self.hdc, cref(rgb));
            SetBkMode(self.hdc, TRANSPARENT);
            let _ = DrawTextW(self.hdc, &mut wide, &mut rect, format);
            let _ = SelectObject(self.hdc, old);
            let _ = DeleteObject(HGDIOBJ(font.0));
        }
    }

    fn line(&self, r: Px, text: &str, rgb: u32, size: i32, weight: i32) {
        self.label(r, text, rgb, size, weight, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
    }

    fn wrap(&self, r: Px, text: &str, rgb: u32, size: i32) {
        self.label(r, text, rgb, size, 400, DT_WORDBREAK | DT_NOPREFIX);
    }

    fn center(&self, r: Px, text: &str, rgb: u32, size: i32, weight: i32) {
        self.label(r, text, rgb, size, weight, DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
    }

    fn right(&self, r: Px, text: &str, rgb: u32, size: i32, weight: i32) {
        self.label(r, text, rgb, size, weight, DT_SINGLELINE | DT_RIGHT | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
    }

    fn label_font(&self, r: Px, text: &str, rgb: u32, size: i32, weight: i32, format: DRAW_TEXT_FORMAT, font_name: windows::core::PCWSTR) {
        if text.is_empty() || r.w <= 0 || r.h <= 0 {
            return;
        }
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let mut rect = self.rect(r);
        unsafe {
            let font = CreateFontW(
                -self.p(size).max(1),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                FONT_OUTPUT_PRECISION(0),
                FONT_CLIP_PRECISION(0),
                CLEARTYPE_QUALITY,
                0,
                font_name,
            );
            let old = SelectObject(self.hdc, HGDIOBJ(font.0));
            SetTextColor(self.hdc, cref(rgb));
            SetBkMode(self.hdc, TRANSPARENT);
            let _ = DrawTextW(self.hdc, &mut wide, &mut rect, format);
            let _ = SelectObject(self.hdc, old);
            let _ = DeleteObject(HGDIOBJ(font.0));
        }
    }

    fn gear_icon(&self, r: Px, rgb: u32) {
        self.label_font(
            r,
            "\u{E713}",
            rgb,
            16,
            400,
            DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_NOPREFIX,
            w!("Segoe MDL2 Assets"),
        );
    }

    fn mic_icon(&self, r: Px, rgb: u32) {
        let head = Px::new(r.x + 9, r.y + 5, 10, 12);
        self.round(head, 8, rgb, rgb);
        self.fill(Px::new(r.x + 13, r.y + 16, 2, 4), rgb);
        self.fill(Px::new(r.x + 8, r.y + 19, 12, 2), rgb);
    }

    fn keycap(&self, r: Px, text: &str) {
        let c = &self.colors;
        self.round(r, 5, c.surface, c.hairline_strong);
        self.center(r, text, c.ink2, 11, 500);
    }

    fn step_glyph(&self, x: i32, y: i32, bad: bool) {
        let c = &self.colors;
        let dot = Px::new(x, y, 16, 16);
        if bad {
            self.circle(dot, c.surface, c.cutaway);
            self.center(dot, "\u{00D7}", c.cutaway, 12, 700);
        } else {
            self.circle(dot, c.surface, c.canopy);
            self.center(dot, "\u{2713}", c.canopy, 10, 700);
        }
    }

    fn caption(&self, x: i32, y: i32, text: &str) {
        self.line(Px::new(x, y, 320, 16), text, self.colors.ink3, 11, 500);
    }

    fn popover(&self, snap: &Snap, view: &Popover, focused: bool) {
        let c = &self.colors;
        self.circle(view.mark, c.canopy, c.canopy_deep);
        self.line(Px::new(view.mark.x + 22, view.header.y, 90, view.header.h), "Freefall", c.ink, 15, 600);
        let mic_open = snap.listening || snap.live;
        let busy = face::active_task(&snap.tasks).is_some();
        let word = face::status_text(snap.link, &snap.phase, snap.lang, mic_open, busy);
        let dot_color = face::status_color(c, snap.link, &snap.phase, mic_open, busy);
        self.circle(view.status_dot, dot_color, dot_color);
        self.line(view.status, &word, c.ink2, 11, 500);
        self.gear_icon(view.gear, c.ink2);

        let banner = face::banner(snap);
        if let Some(row) = view.problem {
            self.wrap(row, &banner, if snap.link == Link::Unreachable { c.cutaway } else { c.ink2 }, 12);
        }
        if let Some(row) = view.sending {
            self.circle(Px::new(row.x, row.y + 4, 6, 6), c.canopy, c.canopy);
            self.wrap(Px::new(row.x + 12, row.y, row.w - 12, row.h), &banner, c.ink2, 12);
        }

        let edge = if focused { c.canopy } else { c.hairline };
        self.round(view.field, 8, c.sunken, edge);
        if snap.listening {
            self.circle(view.mic, c.canopy, c.canopy);
            self.mic_icon(view.mic, 0xFFFFFF);
        } else {
            self.circle(view.mic, c.sunken, c.canopy);
            self.mic_icon(view.mic, c.canopy);
        }

        self.line(view.talk_hold, face::talk_hold(snap.lang), c.ink2, 11, 400);
        self.keycap(view.talk_key, face::talk_key_name(snap.lang));
        self.line(view.talk_rest, face::talk_rest(snap.lang), c.ink2, 11, 400);
        self.right(view.instant, face::instant_hint(snap.lang), c.ink3, 11, 400);

        let live_dot = if snap.live { c.canopy } else { c.ink3 };
        self.circle(Px::new(view.live.x, view.live.y + 6, 6, 6), live_dot, live_dot);
        self.line(Px::new(view.live.x + 14, view.live.y, 160, 16), face::text_live(snap.lang), c.ink, 12, 600);
        self.line(Px::new(view.live.x + 14, view.live.y + 16, 220, 16), face::live_detail(snap.live, snap.lang), c.ink2, 11, 400);
        self.toggle(view.toggle, snap.live);

        self.modes(view.track, &view.modes, snap.mode, snap.lang);
        self.wrap(view.note, face::mode_note(snap.mode, snap.lang), c.ink2, 12);

        if let Some(rule) = view.now_rule {
            self.hairline(rule);
        }
        if let Some(label) = view.now_label {
            self.line(label, face::text_now(snap.lang), c.ink3, 11, 500);
        }
        if let Some(card) = view.now {
            self.round(card, 10, c.sunken, c.sunken);
        }
        if let (Some(title_rect), Some(task)) = (view.now_title, face::active_task(&snap.tasks)) {
            self.line(title_rect, &task.title, c.ink, 13, 600);
        } else if let Some(title_rect) = view.now_title {
            self.line(title_rect, face::text_blocked(snap.lang), c.ink, 13, 600);
        }
        if let Some(stop) = view.stop {
            self.round(stop, 11, c.surface, c.hairline_strong);
            self.round(Px::new(stop.x + 8, stop.y + 7, 7, 7), 2, c.cutaway, c.cutaway);
            self.line(Px::new(stop.x + 18, stop.y, stop.w - 22, stop.h), face::text_stop(snap.lang), c.ink, 12, 600);
        }
        if let Some(task) = face::active_task(&snap.tasks) {
            for (i, note) in task.notes.iter().take(6).enumerate() {
                if let Some(row) = view.steps.get(i) {
                    self.dot_line(*row, note, false);
                }
            }
            let start = task.notes.len().min(6);
            for (i, block) in snap.blocks.iter().take(3).enumerate() {
                if let Some(row) = view.steps.get(start + i) {
                    self.dot_line(*row, face::block_reason(block), true);
                }
            }
        }

        self.hairline(view.recent_rule);
        self.line(view.recent_label, face::text_recent(snap.lang), c.ink3, 11, 500);
        self.line(view.see_all, face::text_see_all(snap.lang), c.ink2, 11, 500);
        if let Some(empty) = view.empty_recent {
            self.line(empty, face::text_empty(snap.lang), c.ink2, 12, 400);
        }
        for (i, task) in face::recent_tasks(&snap.tasks).iter().enumerate() {
            if let Some(row) = view.recent.get(i) {
                self.step_glyph(row.x, row.y + 5, face::task_warning(&task.state));
                self.line(Px::new(row.x + 22, row.y, row.w - 22, row.h), &task.title, c.ink, 13, 400);
            }
        }

        self.hairline(view.footer_rule);
        self.paint_lang_links(view.zh, view.en, snap.lang);
        self.line(view.history, face::text_history(snap.lang), c.ink2, 12, 500);
        self.line(view.settings, face::text_settings(snap.lang), c.ink2, 12, 500);
        self.line(view.quit, face::text_quit(snap.lang), c.ink2, 12, 500);
    }

    fn modes(&self, track: Px, rects: &[Px; 4], current: Mode, lang: face::Lang) {
        let c = &self.colors;
        self.round(track, 9, c.sunken, c.sunken);
        let modes = [Mode::DryRun, Mode::Background, Mode::Drive, Mode::Guide];
        for (i, mode) in modes.iter().enumerate() {
            let on = current == *mode;
            if on {
                self.round(rects[i], 7, c.surface, c.hairline);
            }
            self.center(rects[i], face::mode_title(*mode, lang), c.ink, 12, if on { 600 } else { 400 });
        }
    }

    fn dot_line(&self, row: Px, text: &str, bad: bool) {
        let c = &self.colors;
        self.step_glyph(row.x, row.y + 4, bad);
        self.line(Px::new(row.x + 22, row.y, row.w - 22, row.h), text, if bad { c.cutaway } else { c.ink }, 13, 400);
    }

    fn toggle(&self, r: Px, on: bool) {
        let c = &self.colors;
        self.round(r, 10, if on { c.canopy } else { c.sunken }, if on { c.canopy } else { c.hairline_strong });
        let knob = if on { Px::new(r.x + r.w - 18, r.y + 2, 16, 16) } else { Px::new(r.x + 2, r.y + 2, 16, 16) };
        self.circle(knob, c.surface, c.surface);
    }

    fn paint_lang(&self, zh: Px, en: Px, lang: face::Lang) {
        let c = &self.colors;
        let mark = |rect: Px, on: bool, label: &str| {
            self.round(rect, 7, if on { c.surface } else { c.sunken }, if on { c.canopy } else { c.hairline });
            self.center(rect, label, c.ink, 12, if on { 600 } else { 400 });
        };
        mark(zh, lang == face::Lang::Zh, "中文");
        mark(en, lang == face::Lang::En, "English");
    }

    fn paint_lang_links(&self, zh: Px, en: Px, lang: face::Lang) {
        let c = &self.colors;
        let mark = |rect: Px, on: bool, label: &str| {
            self.center(rect, label, if on { c.ink } else { c.ink3 }, 11, if on { 600 } else { 400 });
        };
        mark(zh, lang == face::Lang::Zh, "中文");
        mark(en, lang == face::Lang::En, "English");
    }

    fn hairline(&self, r: Px) {
        self.fill(r, self.colors.hairline);
    }

    fn history(&self, snap: &Snap, view: &Sheet) {
        let c = &self.colors;
        self.line(view.back, "\u{2039} Freefall", c.canopy, 13, 600);
        self.line(Px::new(14, 40, 300, 28), face::text_history(snap.lang), c.ink, 15, 600);
        let mut items: Vec<(String, bool)> = Vec::new();
        let tasks: Vec<&TaskFace> = snap.tasks.iter().rev().take(12).collect();
        if tasks.is_empty() && snap.blocks.is_empty() {
            if let Some(row) = view.rows.first() {
                self.line(*row, face::text_no_tasks(snap.lang), c.ink2, 13, 400);
            }
            return;
        }
        for task in &tasks {
            items.push((face::task_row_text(task), face::task_warning(&task.state)));
        }
        for block in snap.blocks.iter().take(4) {
            items.push((face::block_reason(block).to_string(), true));
        }
        for (i, (title, failed)) in items.iter().enumerate() {
            let Some(row) = view.rows.get(i) else { break };
            self.step_glyph(row.x, row.y + 9, *failed);
            self.line(Px::new(row.x + 22, row.y, row.w - 22, row.h), title, c.ink, 13, 400);
        }
    }

    fn settings(&self, snap: &Snap, view: &Sheet) {
        let c = &self.colors;
        self.line(view.back, "\u{2039} Freefall", c.canopy, 13, 600);
        self.line(Px::new(14, 44, 300, 24), face::text_settings(snap.lang), c.ink, 15, 600);

        self.caption(14, view.track.y - 38, face::text_behaviour(snap.lang));
        self.line(Px::new(14, view.track.y - 20, 200, 16), face::text_input_mode(snap.lang), c.ink, 13, 400);
        self.modes(view.track, &view.modes, snap.mode, snap.lang);
        self.wrap(view.mode_note, face::mode_note(snap.mode, snap.lang), c.ink2, 12);

        self.caption(14, view.model.y - 38, face::text_models(snap.lang));
        self.line(Px::new(14, view.model.y - 20, 300, 16), face::text_model(snap.lang), c.ink, 13, 400);
        self.line(Px::new(14, view.key.y - 20, 300, 16), face::text_key(snap.lang), c.ink, 13, 400);
        self.round(view.save, 7, c.surface, c.hairline_strong);
        self.center(view.save, face::text_save(snap.lang), c.ink, 12, 600);
        self.wrap(view.hint, face::text_model_hint(snap.lang), c.ink2, 11);

        self.caption(14, view.shortcuts.y - 20, face::text_shortcuts(snap.lang));
        self.shortcut_rows(view.shortcuts, snap.lang);

        self.caption(14, view.screen.y - 40, face::text_privacy(snap.lang));
        self.line(Px::new(14, view.screen.y - 20, 320, 16), face::text_leaves(snap.lang), c.ink2, 12, 400);
        let whole = snap.private_app.is_none();
        self.round(view.screen, 7, if whole { c.surface } else { c.sunken }, if whole { c.canopy } else { c.hairline });
        self.center(view.screen, face::text_whole_screen(snap.lang), c.ink, 12, if whole { 600 } else { 400 });
        self.round(view.choose, 7, if whole { c.sunken } else { c.surface }, if whole { c.hairline } else { c.canopy });
        let choose = face::text_choose(snap.lang, snap.private_app.as_deref());
        self.center(view.choose, &choose, c.ink, 12, if whole { 400 } else { 600 });
        self.wrap(Px::new(14, view.screen.y + view.screen.h + 6, 332, 32), &face::banner(snap), c.ink2, 12);

        self.caption(14, view.zh.y - 20, face::text_language(snap.lang));
        self.paint_lang(view.zh, view.en, snap.lang);
    }

    fn shortcut_rows(&self, block: Px, lang: face::Lang) {
        let c = &self.colors;
        let rows: [(&str, &str, i32); 2] = [
            (face::text_push_to_talk(lang), face::talk_key_name(lang), 76),
            (face::text_stop_everything(lang), face::text_esc_twice(lang), 70),
        ];
        for (i, (label, value, cap)) in rows.iter().enumerate() {
            let row = Px::new(block.x, block.y + i as i32 * 24, block.w, 24);
            self.line(Px::new(row.x, row.y, row.w - cap - 12, row.h), label, c.ink, 13, 400);
            self.keycap(Px::new(row.x + row.w - cap, row.y + 2, *cap, 20), value);
        }
        let row = Px::new(block.x, block.y + 48, block.w, 24);
        self.line(Px::new(row.x, row.y, row.w - 130, row.h), face::text_confirm_cancel(lang), c.ink, 13, 400);
        let esc = Px::new(row.x + row.w - 44, row.y + 2, 44, 20);
        let ret = Px::new(esc.x - 8 - 68, row.y + 2, 68, 20);
        self.keycap(ret, face::text_return_key(lang));
        self.keycap(esc, face::text_esc_key(lang));
    }
}

pub fn prepare_edit(hdc: HDC) -> HGDIOBJ {
    let colors = face::palette(dark_flag());
    unsafe {
        SetTextColor(hdc, cref(colors.ink));
        windows::Win32::Graphics::Gdi::SetBkColor(hdc, cref(colors.sunken));
    }
    edit_brush(colors.sunken)
}

fn edit_brush(rgb: u32) -> HGDIOBJ {
    use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
    static COLOR: AtomicU32 = AtomicU32::new(0);
    static BRUSH: AtomicIsize = AtomicIsize::new(0);
    let now = COLOR.load(Ordering::Relaxed);
    if now != rgb {
        unsafe {
            let brush = CreateSolidBrush(cref(rgb));
            let previous = BRUSH.swap(brush.0 as isize, Ordering::Relaxed);
            if previous != 0 {
                let _ = DeleteObject(HGDIOBJ(previous as *mut core::ffi::c_void));
            }
        }
        COLOR.store(rgb, Ordering::Relaxed);
    }
    HGDIOBJ(BRUSH.load(Ordering::Relaxed) as *mut core::ffi::c_void)
}

fn cref(rgb: u32) -> COLORREF {
    let r = (rgb >> 16) & 0xff;
    let g = (rgb >> 8) & 0xff;
    let b = rgb & 0xff;
    COLORREF((b << 16) | (g << 8) | r)
}

/// Re-export so the window can match a click without importing the frame twice.
pub fn hit_at(snap: &Snap, x: i32, y: i32) -> face::Hit {
    face::hit(&face::layout(snap), x, y)
}
