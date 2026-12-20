// SPDX-License-Identifier: GPL-3.0-or-later

//! The one text editor used by every editable field in the app. It keeps the logical text, shapes
//! and reorders each line through `arabic::layout_line`, and maps caret, selection, clicks and
//! arrow keys through that same layout, so Arabic, English and numbers can be mixed freely.

use crate::arabic::{self, Lay};
use eframe::egui::{self, Align2, Color32, Event, FontId, Id, Key, Pos2, Rect, Response, Sense, Stroke, Ui, Vec2};
use std::rc::Rc;

pub struct Opts<'a> {
    pub multiline: bool,
    pub width: f32,
    pub min_rows: usize,
    pub font: FontId,
    pub color: Color32,
    pub hint: &'a str,
    pub hint_color: Color32,
    /// The interface language is right to left: empty fields and numbers lean right.
    pub ui_rtl: bool,
    pub max_chars: usize,
    pub margin: Vec2,
    pub fill: Option<Color32>,
    pub stroke: Option<Stroke>,
    pub focus_stroke: Option<Stroke>,
    /// WinUI text box: 4 px corners and a 2 px bottom line in this colour while focused
    pub fluent: Option<Color32>,
    /// Fluent fills for hover / focus and the 1 px bottom edge at rest (WinUI TextBox states).
    pub fill_hover: Option<Color32>,
    pub fill_focus: Option<Color32>,
    pub bottom: Option<Color32>,
    /// Draw into this rect instead of allocating one.
    pub rect: Option<Rect>,
    pub request_focus: bool,
    /// Right-hand space kept free (for a clear button, say).
    pub pad_end: f32,
}

impl<'a> Opts<'a> {
    pub fn new(font: FontId, color: Color32) -> Self {
        Opts { multiline: false, width: 200.0, min_rows: 1, font, color, hint: "", hint_color: Color32::GRAY, ui_rtl: false, max_chars: 0, margin: Vec2::new(8.0, 6.0), fill: None, stroke: None, focus_stroke: None, fluent: None, fill_hover: None, fill_focus: None, bottom: None, rect: None, request_focus: false, pad_end: 0.0 }
    }
}

pub struct Out {
    pub response: Response,
    pub enter: bool,
}

#[derive(Clone, Default)]
struct St {
    cur: usize,
    anc: usize,
    px: Option<f32>,
    scroll: f32,
}

struct Ln {
    start: usize,
    end: usize,
    soft: bool,
    rtl: bool,
    lay: Rc<Lay>,
    w: f32,
    gx: Vec<f32>,
}

fn gw(ui: &egui::Context, font: &FontId, c: char) -> f32 {
    ui.fonts(|f| f.glyph_width(font, c))
}

fn make_ln(ui: &egui::Context, font: &FontId, chars: &[char], start: usize, end: usize, soft: bool, rtl: bool) -> Ln {
    let t: String = chars[start..end].iter().collect();
    let lay = arabic::layout_line(&t, rtl);
    let mut gx = Vec::with_capacity(lay.vis.len() + 1);
    let mut x = 0.0f32;
    gx.push(0.0);
    for g in &lay.vis {
        x += gw(ui, font, g.ch);
        gx.push(x);
    }
    Ln { start, end, soft, rtl, lay, w: x, gx }
}

fn word_w(ui: &egui::Context, font: &FontId, w: &[char], rtl: bool) -> f32 {
    let t: String = w.iter().collect();
    arabic::layout_line(&t, rtl).vis.iter().map(|g| gw(ui, font, g.ch)).sum()
}

fn lines_of(ui: &egui::Context, o: &Opts, chars: &[char], avail: f32) -> Vec<Ln> {
    let mut out = Vec::new();
    let mut ps = 0usize;
    loop {
        let pe = chars[ps..].iter().position(|c| *c == '\n').map_or(chars.len(), |p| ps + p);
        let ptxt: String = chars[ps..pe].iter().collect();
        let rtl = arabic::first_strong_rtl(&ptxt).unwrap_or(o.ui_rtl);
        if !o.multiline {
            out.push(make_ln(ui, &o.font, chars, ps, pe, false, rtl));
        } else {
            let space = gw(ui, &o.font, ' ');
            let mut ls = ps;
            let mut cw = 0.0f32;
            let mut i = ps;
            let mut first = true;
            while i <= pe {
                // word: chars[i..j], then its trailing space
                let j = chars[i..pe].iter().position(|c| *c == ' ').map_or(pe, |p| i + p);
                let ww = word_w(ui, &o.font, &chars[i..j], rtl);
                let add = if first { ww } else { space + ww };
                if !first && cw + add > avail && i > ls {
                    out.push(make_ln(ui, &o.font, chars, ls, i, true, rtl));
                    ls = i;
                    cw = ww;
                } else {
                    cw += add;
                }
                first = false;
                i = j + 1;
            }
            out.push(make_ln(ui, &o.font, chars, ls, pe, false, rtl));
        }
        if pe >= chars.len() {
            break;
        }
        ps = pe + 1;
    }
    out
}

fn caret_rel(ln: &Ln, k: usize) -> f32 {
    let lay = &ln.lay;
    let k = k.min(lay.bmap.len() - 1);
    let s = lay.bmap[k];
    if s < lay.m {
        let i = lay.vpos[s];
        if !lay.vis[i].rtl { ln.gx[i] } else { ln.gx[i + 1] }
    } else if lay.m == 0 {
        if ln.rtl { ln.w } else { 0.0 }
    } else {
        let i = lay.vpos[lay.m - 1];
        if !lay.vis[i].rtl { ln.gx[i + 1] } else { ln.gx[i] }
    }
}

fn last_k(ln: &Ln) -> usize {
    let len = ln.end - ln.start;
    if ln.soft && len > 0 { len - 1 } else { len }
}

fn line_of(lines: &[Ln], idx: usize) -> usize {
    let mut li = 0;
    for (i, l) in lines.iter().enumerate() {
        if l.start <= idx {
            li = i;
        }
    }
    li
}

fn hit_k(ln: &Ln, x_rel: f32) -> usize {
    let mut best = (f32::MAX, 0usize);
    for k in 0..=last_k(ln) {
        let d = (caret_rel(ln, k) - x_rel).abs();
        if d < best.0 - 0.01 {
            best = (d, k);
        }
    }
    best.1
}

fn origin_x(ln: &Ln, left: f32, right: f32, scroll: f32) -> f32 {
    (if ln.rtl { right - ln.w } else { left }) + scroll
}

fn byte_of(s: &str, ci: usize) -> usize {
    s.char_indices().nth(ci).map_or(s.len(), |(b, _)| b)
}

fn del_range(text: &mut String, a: usize, b: usize) {
    if a < b {
        let (ba, bb) = (byte_of(text, a), byte_of(text, b));
        text.replace_range(ba..bb, "");
    }
}

fn move_h(lines: &[Ln], idx: usize, right: bool, total: usize) -> usize {
    let li = line_of(lines, idx);
    let ln = &lines[li];
    let k = (idx - ln.start).min(last_k(ln));
    let cx = caret_rel(ln, k);
    let mut best: Option<(f32, usize)> = None;
    for kk in 0..=last_k(ln) {
        let x = caret_rel(ln, kk);
        let ok = if right { x > cx + 0.5 } else { x < cx - 0.5 };
        if ok {
            let d = (x - cx).abs();
            if best.map_or(true, |b| d < b.0) {
                best = Some((d, kk));
            }
        }
    }
    if let Some((_, kk)) = best {
        return ln.start + kk;
    }
    // nothing further on this line: continue on the neighbouring line in reading order
    let forward = right != ln.rtl;
    if forward {
        if li + 1 < lines.len() { lines[li + 1].start } else { total.min(ln.end) }
    } else if li > 0 {
        let p = &lines[li - 1];
        p.start + last_k(p)
    } else {
        ln.start
    }
}

fn word_bounds(chars: &[char], idx: usize) -> (usize, usize) {
    let i = idx.min(chars.len());
    let is_w = |c: char| !c.is_whitespace();
    let mut a = i;
    while a > 0 && is_w(chars[a - 1]) {
        a -= 1;
    }
    let mut b = i;
    while b < chars.len() && is_w(chars[b]) {
        b += 1;
    }
    (a, b)
}

pub fn edit(ui: &mut Ui, id: Id, text: &mut String, o: &Opts) -> Out {
    let ctx = ui.ctx().clone();
    let lh = ui.fonts(|f| f.row_height(&o.font)).ceil() + 2.0;
    let mut st: St = ctx.data_mut(|d| d.get_temp(id)).unwrap_or_default();
    let mut chars: Vec<char> = text.chars().collect();
    let width = o.rect.map_or(o.width, |r| r.width());
    let avail = (width - 2.0 * o.margin.x - o.pad_end - 4.0).max(20.0);
    let mut lines = lines_of(&ctx, o, &chars, avail);
    let rect = match o.rect {
        Some(r) => r,
        None => {
            let rows = if o.multiline { lines.len().max(o.min_rows) } else { 1 };
            let h = if o.fluent.is_some() && !o.multiline { 32.0 } else { rows as f32 * lh + 2.0 * o.margin.y };
            let (_, r) = ui.allocate_space(Vec2::new(width, h));
            r
        }
    };
    let resp = ui.interact(rect, id, Sense::click_and_drag());
    if o.request_focus {
        resp.request_focus();
    }
    if resp.hovered() {
        ctx.set_cursor_icon(egui::CursorIcon::Text);
    }
    let mut changed = false;
    let mut enter = false;
    let top = if o.fluent.is_some() && !o.multiline { rect.min.y + ((rect.height() - lh) / 2.0).max(0.0) } else { rect.min.y + o.margin.y };
    let left = rect.min.x + o.margin.x + if o.ui_rtl { o.pad_end } else { 0.0 };
    let right = rect.max.x - o.margin.x - if o.ui_rtl { 0.0 } else { o.pad_end };
    let total = chars.len();
    st.cur = st.cur.min(total);
    st.anc = st.anc.min(total);

    let pos_to_idx = |lines: &[Ln], p: Pos2, scroll: f32| -> usize {
        let li = (((p.y - top) / lh).floor().max(0.0) as usize).min(lines.len() - 1);
        let ln = &lines[li];
        ln.start + hit_k(ln, p.x - origin_x(ln, left, right, scroll))
    };

    // pointer
    if resp.hovered() && ctx.input(|i| i.pointer.primary_pressed()) {
        resp.request_focus();
        if let Some(p) = ctx.input(|i| i.pointer.interact_pos()) {
            let idx = pos_to_idx(&lines, p, st.scroll);
            st.cur = idx;
            if !ctx.input(|i| i.modifiers.shift) {
                st.anc = idx;
            }
            st.px = None;
        }
    } else if resp.dragged() {
        if let Some(p) = ctx.input(|i| i.pointer.interact_pos()) {
            st.cur = pos_to_idx(&lines, p, st.scroll);
            st.px = None;
        }
    }
    if resp.double_clicked() {
        let (a, b) = word_bounds(&chars, st.cur);
        st.anc = a;
        st.cur = b;
    }

    let focused = ctx.memory(|m| m.has_focus(id));
    if focused {
        ctx.memory_mut(|m| {
            m.set_focus_lock_filter(id, egui::EventFilter { tab: false, horizontal_arrows: true, vertical_arrows: o.multiline, escape: false })
        });
        let events = ctx.input(|i| i.events.clone());
        for ev in events {
            let sel = (st.cur.min(st.anc), st.cur.max(st.anc));
            let mut insert: Option<String> = None;
            let is_key = matches!(ev, Event::Key { .. });
            let is_cut = matches!(ev, Event::Cut);
            match ev {
                Event::Text(t) => insert = Some(t),
                Event::Ime(egui::ImeEvent::Commit(t)) => insert = Some(t),
                Event::Paste(t) => insert = Some(t),
                Event::Copy | Event::Cut => {
                    if sel.0 < sel.1 {
                        let s: String = chars[sel.0..sel.1].iter().collect();
                        ctx.copy_text(s);
                        if is_cut {
                            del_range(text, sel.0, sel.1);
                            st.cur = sel.0;
                            st.anc = sel.0;
                            changed = true;
                        }
                    }
                }
                Event::Key { key, pressed: true, modifiers, .. } => {
                    let shift = modifiers.shift;
                    let mut moved: Option<usize> = None;
                    let mut keep_px = false;
                    match key {
                        Key::ArrowLeft | Key::ArrowRight => {
                            let right_dir = key == Key::ArrowRight;
                            if sel.0 < sel.1 && !shift {
                                // collapse to the side the arrow points to
                                let ln = &lines[line_of(&lines, st.cur)];
                                moved = Some(if right_dir != ln.rtl { sel.1 } else { sel.0 });
                            } else {
                                moved = Some(move_h(&lines, st.cur, right_dir, total));
                            }
                        }
                        Key::ArrowUp | Key::ArrowDown if o.multiline => {
                            let li = line_of(&lines, st.cur);
                            let ln = &lines[li];
                            let k = (st.cur - ln.start).min(last_k(ln));
                            let px = st.px.unwrap_or_else(|| origin_x(ln, left, right, 0.0) + caret_rel(ln, k));
                            let nl = if key == Key::ArrowUp { li.checked_sub(1) } else if li + 1 < lines.len() { Some(li + 1) } else { None };
                            moved = Some(match nl {
                                Some(nl) => lines[nl].start + hit_k(&lines[nl], px - origin_x(&lines[nl], left, right, 0.0)),
                                None => if key == Key::ArrowUp { 0 } else { total },
                            });
                            st.px = Some(px);
                            keep_px = true;
                        }
                        Key::Home => {
                            moved = Some(if modifiers.command { 0 } else { lines[line_of(&lines, st.cur)].start });
                        }
                        Key::End => {
                            moved = Some(if modifiers.command { total } else {
                                let ln = &lines[line_of(&lines, st.cur)];
                                ln.start + last_k(ln)
                            });
                        }
                        Key::A if modifiers.command => {
                            st.anc = 0;
                            st.cur = total;
                        }
                        Key::Backspace => {
                            if sel.0 < sel.1 {
                                del_range(text, sel.0, sel.1);
                                st.cur = sel.0;
                            } else if st.cur > 0 {
                                del_range(text, st.cur - 1, st.cur);
                                st.cur -= 1;
                            }
                            st.anc = st.cur;
                            changed = true;
                        }
                        Key::Delete if !modifiers.shift => {
                            if sel.0 < sel.1 {
                                del_range(text, sel.0, sel.1);
                                st.cur = sel.0;
                            } else if st.cur < total {
                                del_range(text, st.cur, st.cur + 1);
                            }
                            st.anc = st.cur;
                            changed = true;
                        }
                        Key::Enter => {
                            if o.multiline {
                                insert = Some("\n".to_string());
                            } else {
                                enter = true;
                            }
                        }
                        _ => {}
                    }
                    if let Some(m) = moved {
                        st.cur = m.min(total);
                        if !shift {
                            st.anc = st.cur;
                        }
                        if !keep_px {
                            st.px = None;
                        }
                    }
                }
                _ => {}
            }
            if let Some(mut t) = insert {
                if !o.multiline {
                    t = t.chars().filter(|c| *c != '\n' && *c != '\r').collect();
                } else {
                    t = t.replace('\r', "");
                }
                t = t.chars().filter(|c| !c.is_control() || *c == '\n').collect();
                if !t.is_empty() {
                    let sel = (st.cur.min(st.anc), st.cur.max(st.anc));
                    del_range(text, sel.0, sel.1);
                    let mut ins = t;
                    if o.max_chars > 0 {
                        let have = text.chars().count();
                        let room = o.max_chars.saturating_sub(have);
                        ins = ins.chars().take(room).collect();
                    }
                    let n_ins = ins.chars().count();
                    let b = byte_of(text, sel.0);
                    text.insert_str(b, &ins);
                    st.cur = sel.0 + n_ins;
                    st.anc = st.cur;
                    st.px = None;
                    changed = true;
                }
            }
            if changed || is_key {
                chars = text.chars().collect();
                lines = lines_of(&ctx, o, &chars, avail);
            }
            let total2 = chars.len();
            st.cur = st.cur.min(total2);
            st.anc = st.anc.min(total2);
        }
    }

    // keep the caret in view (single line fields scroll sideways)
    let li = line_of(&lines, st.cur);
    if !o.multiline {
        let ln = &lines[0];
        let vw = right - left;
        if ln.w <= vw {
            st.scroll = 0.0;
        } else {
            let cx = origin_x(ln, left, right, 0.0) + caret_rel(ln, (st.cur - ln.start).min(last_k(ln)));
            if cx + st.scroll < left {
                st.scroll = left - cx;
            } else if cx + st.scroll > right {
                st.scroll = right - cx;
            }
        }
    }

    // paint
    let painter = ui.painter().clone();
    let rad = if o.fluent.is_some() { 4.0 } else { 8.0 };
    let fill = if o.fluent.is_some() {
        if focused { o.fill_focus.or(o.fill) } else if resp.hovered() { o.fill_hover.or(o.fill) } else { o.fill }
    } else {
        o.fill
    };
    if let Some(f) = fill {
        painter.rect_filled(rect, egui::Rounding::same(rad), f);
    }
    let sk = if focused && o.fluent.is_none() { o.focus_stroke.or(o.stroke) } else { o.stroke };
    if let Some(s) = sk {
        painter.rect_stroke(rect.shrink(0.5), egui::Rounding::same(rad), s);
    }
    if let Some(ac) = o.fluent {
        // bottom edge that follows the rounded corners: 2 px accent while focused, 1 px stronger stroke at rest
        let (col, wd) = if focused { (Some(ac), 2.0) } else { (o.bottom, 1.0) };
        if let Some(col) = col {
            bottom_edge(&painter, rect, rad, col, wd);
        }
    }
    let clip = painter.with_clip_rect(rect.shrink(1.0).intersect(ui.clip_rect()));
    let sel = (st.cur.min(st.anc), st.cur.max(st.anc));
    if chars.is_empty() && !o.hint.is_empty() {
        let hs = o.hint.to_string(); // hints come from tr(), already shaped
        let hr = arabic::first_strong_rtl(o.hint).unwrap_or(o.ui_rtl) || o.ui_rtl;
        if hr {
            clip.text(Pos2::new(right, top), Align2::RIGHT_TOP, hs, o.font.clone(), o.hint_color);
        } else {
            clip.text(Pos2::new(left, top), Align2::LEFT_TOP, hs, o.font.clone(), o.hint_color);
        }
    }
    for (i, ln) in lines.iter().enumerate() {
        let y = top + i as f32 * lh;
        let ox = origin_x(ln, left, right, st.scroll);
        let (a, b) = (sel.0.max(ln.start), sel.1.min(ln.end));
        if a < b {
            let mut on = vec![false; ln.lay.m];
            for k in (a - ln.start)..(b - ln.start) {
                for j in ln.lay.bmap[k]..ln.lay.bmap[(k + 1).min(ln.lay.bmap.len() - 1)] {
                    if j < on.len() {
                        on[j] = true;
                    }
                }
            }
            let mut v = 0;
            while v < ln.lay.vis.len() {
                if on[ln.lay.vis[v].sj] {
                    let v0 = v;
                    while v < ln.lay.vis.len() && on[ln.lay.vis[v].sj] {
                        v += 1;
                    }
                    let r = Rect::from_min_max(Pos2::new(ox + ln.gx[v0], y), Pos2::new(ox + ln.gx[v], y + lh));
                    clip.rect_filled(r, egui::Rounding::ZERO, ui.visuals().selection.bg_fill);
                } else {
                    v += 1;
                }
            }
        }
        if ln.lay.vis.iter().any(|g| g.rtl) {
            // Arabic lines: place every glyph at the x used for wrapping and carets, so the drawn width can
            // never differ from the measured width (font kerning would otherwise push text past the box).
            let mut buf = [0u8; 4];
            for (v, g) in ln.lay.vis.iter().enumerate() {
                if g.ch != ' ' {
                    let (mut gxv, mut dy) = (ln.gx[v], 0.0f32);
                    if arabic::is_mark(g.ch) {
                        // a mark has no width and this drawing has no mark positioning: centre it over its letter;
                        // a second mark above the same letter (shadda, then fatha) goes one step higher
                        if let Some(b) = (0..v).rev().find(|&k| !arabic::is_mark(ln.lay.vis[k].ch)) {
                            gxv = ln.gx[b] + (ln.gx[b + 1] - ln.gx[b] - 0.2 * o.font.size) * 0.5;
                            if !arabic::mark_below(g.ch) {
                                let up = (b + 1..v).filter(|&k| { let c = ln.lay.vis[k].ch; arabic::is_mark(c) && !arabic::mark_below(c) }).count();
                                dy = -(up as f32) * 0.17 * o.font.size;
                            }
                        }
                    }
                    clip.text(Pos2::new(ox + gxv, y + 1.0 + dy), Align2::LEFT_TOP, g.ch.encode_utf8(&mut buf).to_string(), o.font.clone(), o.color);
                }
            }
        } else {
            let s: String = ln.lay.vis.iter().map(|g| g.ch).collect();
            if !s.is_empty() {
                clip.text(Pos2::new(ox, y + 1.0), Align2::LEFT_TOP, s, o.font.clone(), o.color);
            }
        }
    }
    if focused {
        let ln = &lines[li];
        let k = (st.cur - ln.start).min(last_k(ln));
        let x = origin_x(ln, left, right, st.scroll) + caret_rel(ln, k);
        let y = top + li as f32 * lh;
        let on = ((ctx.input(|i| i.time) * 2.0) as i64) % 2 == 0;
        if on {
            clip.line_segment([Pos2::new(x, y + 1.0), Pos2::new(x, y + lh - 1.0)], Stroke::new(1.5_f32, o.color));
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
    }
    ctx.data_mut(|d| d.insert_temp(id, st));
    let _ = changed;
    Out { response: resp, enter }
}

// Helpers for text drawn elsewhere (the text box tool) that still must use the same layout.

fn seg_ln(ctx: &egui::Context, font: &FontId, seg: &str, rtl: bool) -> Ln {
    let chars: Vec<char> = seg.chars().collect();
    make_ln(ctx, font, &chars, 0, chars.len(), false, rtl)
}

/// Caret offset from the left edge of a line drawn from the left (as the text box tool draws it).
pub fn seg_caret(ctx: &egui::Context, font: &FontId, seg: &str, rtl: bool, col: usize) -> f32 {
    let ln = seg_ln(ctx, font, seg, rtl);
    caret_rel(&ln, col.min(ln.end))
}

/// Column nearest to an offset from the line anchor.
pub fn seg_hit(ctx: &egui::Context, font: &FontId, seg: &str, rtl: bool, dx: f32) -> usize {
    let ln = seg_ln(ctx, font, seg, rtl);
    hit_k(&ln, dx)
}

/// Column after one visual step left or right, or None when the line has nothing further that way.
pub fn seg_step(ctx: &egui::Context, font: &FontId, seg: &str, rtl: bool, col: usize, right: bool) -> Option<usize> {
    let ln = seg_ln(ctx, font, seg, rtl);
    let cx = caret_rel(&ln, col.min(ln.end));
    let mut best: Option<(f32, usize)> = None;
    for k in 0..=ln.end {
        let x = caret_rel(&ln, k);
        let ok = if right { x > cx + 0.5 } else { x < cx - 0.5 };
        if ok {
            let d = (x - cx).abs();
            if best.map_or(true, |b| d < b.0) {
                best = Some((d, k));
            }
        }
    }
    best.map(|b| b.1)
}

/// Bottom edge of a rounded box that follows the corner radius (WinUI TextBox focus line).
pub fn bottom_edge(painter: &egui::Painter, rect: Rect, rad: f32, col: Color32, wd: f32) {
    let ins = wd * 0.5;
    let rr = (rad - ins).max(1.0);
    let (l, rt, b) = (rect.min.x + ins, rect.max.x - ins, rect.max.y - ins);
    let mut pts: Vec<Pos2> = Vec::new();
    let steps = 8;
    for s in 0..=steps {
        let t = std::f32::consts::PI - (s as f32 / steps as f32) * std::f32::consts::FRAC_PI_2;
        pts.push(Pos2::new(l + rr + rr * t.cos(), b - rr + rr * t.sin()));
    }
    for s in 0..=steps {
        let t = std::f32::consts::FRAC_PI_2 - (s as f32 / steps as f32) * std::f32::consts::FRAC_PI_2;
        pts.push(Pos2::new(rt - rr + rr * t.cos(), b - rr + rr * t.sin()));
    }
    painter.add(egui::Shape::line(pts, Stroke::new(wd, col)));
}
