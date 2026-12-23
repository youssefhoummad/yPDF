#![windows_subsystem = "windows"]
mod arabic;
mod defapp;
mod pdfinc;
mod aredit;
mod emoji;
mod sigtrace;
#[cfg(test)]
mod tests;

mod print;
mod print_modern;

use eframe::egui::{self, Align, Align2, Color32, FontId, Pos2, Rect, Rounding, Sense, Stroke, Vec2};
use pdfium_render::prelude::*;
use std::collections::HashMap;
use std::sync::{mpsc, Arc};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_UID: AtomicU64 = AtomicU64::new(1);
fn next_uid() -> u64 { NEXT_UID.fetch_add(1, Ordering::Relaxed) }

enum Src { Bytes(Arc<Vec<u8>>) }

impl Src {
    /// The one owner of a document's bytes. Everything that needs them takes an `Arc` clone, which copies nothing.
    fn bytes(v: Vec<u8>) -> Arc<Src> { Self::shared(Arc::new(v)) }

    /// The same, when the bytes are already behind an `Arc`.
    fn shared(v: Arc<Vec<u8>>) -> Arc<Src> { Arc::new(Src::Bytes(v)) }
}

/// A document the render thread reads from the bytes the tab already holds. pdfium only needs the buffer to stay
/// alive and unchanged while the document is open, so loading it this way copies nothing; the owning `Vec` would be
/// a second full copy of the file for every open document.
struct SharedDoc {
    /// declared before `_bytes`: the document is dropped before the buffer it points into is released
    doc: PdfDocument<'static>,
    _bytes: Arc<Vec<u8>>,
}

impl SharedDoc {
    fn load(p: &'static Pdfium, bytes: &Arc<Vec<u8>>) -> Option<Self> {
        let doc = p.load_pdf_from_byte_slice(bytes.as_slice(), None).ok()?;
        // SAFETY: `doc` points into the buffer behind `bytes`. That buffer is behind an `Arc` moved into this
        // struct, so it stays alive as long as the document, never moves, and is never written to. The document is
        // declared first, so it is closed before the `Arc` is released.
        let doc: PdfDocument<'static> = unsafe { std::mem::transmute(doc) };
        Some(SharedDoc { doc, _bytes: bytes.clone() })
    }
}

type Queue = Arc<(std::sync::Mutex<Vec<Job>>, std::sync::Condvar)>;
type Inflight = Arc<std::sync::Mutex<Option<(u64, usize, u32, bool)>>>;

struct SearchJob { uid: u64, next: usize, qc: Vec<char> }
struct Job { uid: u64, src: Arc<Src>, page: usize, w: u32, thumb: bool, paper: [u32; 3], prio: u8 }
struct Res { uid: u64, page: usize, w: u32, thumb: bool, paper: [u32; 3], img: Option<egui::ColorImage> }

fn render_img(pdf: &PdfDocument<'static>, page: usize, width_px: u32, paper: [u32; 3]) -> Option<egui::ColorImage> {
    let _one = print::PDF_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let pg = pdf.pages().get(page as i32).ok()?;
    let bmp = pg
        .render_with_config(&PdfRenderConfig::new().set_target_width(width_px as i32).rotate_if_landscape(PdfPageRenderRotation::None, false))
        .ok()?;
    let rgba = bmp.as_image().ok()?.to_rgba8();
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    let mut px = rgba.into_raw();
    for c in px.chunks_exact_mut(4) {
        if paper == [0, 0, 0] {
            for k in 0..3 { c[k] = (235 - (c[k] as u32 * 235) / 255) as u8; }
        } else {
        for k in 0..3 {
            c[k] = ((c[k] as u32 * paper[k]) / 255) as u8;
        }
        }
    }
    Some(egui::ColorImage::from_rgba_unmultiplied([w, h], &px))
}

/// Renders pages on a background thread so scrolling never waits for pdfium.
/// The UI publishes the full list of wanted renders every frame (replacing the old list), so a
/// render that was dropped or failed is simply asked for again on the next frame.
fn spawn_worker(p: &'static Pdfium, ctx: egui::Context) -> (Queue, Inflight, mpsc::Receiver<Res>) {
    let queue: Queue = Arc::new((std::sync::Mutex::new(vec![]), std::sync::Condvar::new()));
    let inflight: Inflight = Arc::new(std::sync::Mutex::new(None));
    let (rtx, rrx) = mpsc::channel::<Res>();
    let (q2, f2) = (queue.clone(), inflight.clone());
    let _ = std::thread::Builder::new().name("render".into()).stack_size(8 << 20).spawn(move || {
        let mut docs: HashMap<u64, Option<SharedDoc>> = HashMap::new();
        loop {
            let j = {
                let (m, cv) = &*q2;
                let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                while g.is_empty() {
                    g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                }
                // visible pages first (prio 0), then in the order the UI listed them
                let idx = (0..g.len()).min_by_key(|&i| (g[i].prio, i)).unwrap();
                let j = g.remove(idx);
                *f2.lock().unwrap_or_else(|e| e.into_inner()) = Some((j.uid, j.page, j.w, j.thumb));
                j
            };
            if docs.len() > 4 && !docs.contains_key(&j.uid) {
                docs.clear();
            }
            let d = docs.entry(j.uid).or_insert_with(|| match &*j.src {
                // a panic while loading a damaged file must not end the render thread (pages would stay blank for good)
                Src::Bytes(b) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| SharedDoc::load(p, b))).ok().flatten(),
            });
            let tr0 = std::time::Instant::now();
            let img = d.as_ref().and_then(|d| std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| render_img(&d.doc, j.page, j.w, j.paper))).ok().flatten());
            if tlog_on() && tr0.elapsed().as_millis() > 120 { tlog(&format!("slow render: page {} w {} thumb {} took {:?}", j.page, j.w, j.thumb, tr0.elapsed())); }
            let ok = rtx.send(Res { uid: j.uid, page: j.page, w: j.w, thumb: j.thumb, paper: j.paper, img }).is_ok();
            *f2.lock().unwrap_or_else(|e| e.into_inner()) = None;
            if !ok {
                return;
            }
            ctx.request_repaint();
        }
    });
    (queue, inflight, rrx)
}
use std::path::{Path, PathBuf};

// Design system v6: cool neutral greys, one accent, 3 radii (6/10/14), 4px spacing grid.
const R_S: f32 = 4.0;
const R_M: f32 = 8.0;
const R_L: f32 = 8.0;
const PAPERS: [(&str, [u32; 3]); 6] = [("Cream", [247, 239, 220]), ("White", [255, 255, 255]), ("Grey", [234, 234, 238]), ("Sepia", [240, 224, 192]), ("Green", [226, 238, 222]), ("Black", [0, 0, 0])];
thread_local! {
    static THEME: std::cell::Cell<u8> = std::cell::Cell::new(0);
    static THEME_AUTO: std::cell::Cell<bool> = std::cell::Cell::new(false);
    static NOTE_FONT: std::cell::Cell<f32> = std::cell::Cell::new(14.0);
    static NOTE_FAM: std::cell::Cell<usize> = std::cell::Cell::new(0);
    static FAMS: std::cell::RefCell<Vec<(String, String)>> = std::cell::RefCell::new(vec![("Default".to_string(), String::new())]);
    static PAPER_IX: std::cell::Cell<usize> = std::cell::Cell::new(0);
    static LANG: std::cell::Cell<u8> = std::cell::Cell::new(0); // 0 English, 1 Arabic
}

fn lang() -> u8 {
    LANG.with(|l| l.get())
}

// App data folder is "ypdf". The first run after the rename copies everything from the old "BacaPDF" folder
// (the old folder is left untouched, so nothing can be lost).
fn app_dir() -> PathBuf {
    let base = std::env::var("APPDATA").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("."));
    let new = base.join("ypdf");
    let old = base.join("BacaPDF");
    if !new.exists() && old.is_dir() {
        if std::fs::create_dir_all(&new).is_ok() {
            if let Ok(rd) = std::fs::read_dir(&old) {
                for e in rd.flatten() {
                    if e.path().is_file() {
                        let _ = std::fs::copy(e.path(), new.join(e.file_name()));
                    }
                }
            }
        }
    }
    new
}

/// Writes a small settings file so that a crash or a full disk never leaves it half written: the new content goes to
/// a side file first and replaces the old one in a single rename.
fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e
    })
}

fn settings_file() -> PathBuf {
    app_dir().join("settings.txt")
}

fn bm_file() -> PathBuf {
    settings_file().with_file_name("bookmarks.txt")
}

/// Bookmarks the user added or hid in this app: (kind 'a' added / 'h' hidden, pdf path, page, title).
fn read_bm() -> Vec<(char, String, usize, String)> {
    let Ok(t) = std::fs::read_to_string(bm_file()) else { return vec![] };
    parse_bm(&t)
}

fn parse_bm(t: &str) -> Vec<(char, String, usize, String)> {
    t.lines().filter_map(|l| {
        let mut it = l.splitn(4, '\t');
        let k = it.next()?.chars().next()?;
        let p = it.next()?.to_string();
        let pg = it.next()?.parse().ok()?;
        let ti = it.next()?.to_string();
        Some((k, p, pg, ti))
    }).collect()
}

fn write_bm(v: &[(char, String, usize, String)]) {
    let f = bm_file();
    if let Some(d) = f.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let t: String = v.iter().map(|(k, p, pg, ti)| format!("{k}\t{p}\t{pg}\t{}\n", ti.replace(['\t', '\n', '\r'], " "))).collect();
    let _ = write_atomic(&f, t.as_bytes());
}

// ---- bookmark order and pins (kept in the same side file; kinds 'o' = display order, 'p' = pinned).
// Old files only have 'a' and 'h' lines: no 'o' lines means the old order, no 'p' lines means nothing pinned.
type BmItem = (String, Option<usize>, usize);
type BmKey = (usize, String);

fn bm_key(t: &str, pg: Option<usize>) -> BmKey {
    (pg.unwrap_or(0), t.to_string())
}

/// Puts `base` in the saved order. Items the order does not mention keep their old relative order at the end.
fn bm_reorder(base: Vec<BmItem>, order: &[BmKey]) -> Vec<BmItem> {
    if order.is_empty() {
        return base;
    }
    let mut left: Vec<Option<BmItem>> = base.into_iter().map(Some).collect();
    let mut out = vec![];
    for k in order {
        if let Some(i) = left.iter().position(|x| x.as_ref().map_or(false, |(t, p, _)| bm_key(t, *p) == *k)) {
            out.push(left[i].take().unwrap());
        }
    }
    out.extend(left.into_iter().flatten());
    out
}

/// Pinned bookmarks first (in list order), everything else after, in list order.
fn bm_pin_first(list: Vec<BmItem>, pins: &[BmKey]) -> Vec<BmItem> {
    if pins.is_empty() {
        return list;
    }
    let (mut a, b): (Vec<BmItem>, Vec<BmItem>) = list.into_iter().partition(|(t, p, _)| pins.contains(&bm_key(t, *p)));
    a.extend(b);
    a
}

#[derive(Clone, Copy, PartialEq)]
enum BmPos { Top, AfterSel, Bottom }

/// Inserts `item` into `base` at the wanted place. After-selected falls back to the bottom when the selection is gone.
fn bm_insert(base: &mut Vec<BmItem>, item: BmItem, pos: BmPos, sel: Option<&BmKey>) {
    match pos {
        BmPos::Top => base.insert(0, item),
        BmPos::Bottom => base.push(item),
        BmPos::AfterSel => match sel.and_then(|k| base.iter().position(|(t, p, _)| bm_key(t, *p) == *k)) {
            Some(i) => base.insert(i + 1, item),
            None => base.push(item),
        },
    }
}

fn bm_state(all: &[(char, String, usize, String)], me: &str) -> (Vec<BmKey>, Vec<BmKey>) {
    let pick = |c: char| all.iter().filter(|(k, fp, _, _)| *k == c && fp == me).map(|(_, _, p, t)| (*p, t.clone())).collect::<Vec<_>>();
    (pick('o'), pick('p'))
}

fn bm_set_state(all: &mut Vec<(char, String, usize, String)>, me: &str, order: Option<&[BmKey]>, pins: Option<&[BmKey]>) {
    if let Some(o) = order {
        all.retain(|(k, fp, _, _)| !(*k == 'o' && fp == me));
        all.extend(o.iter().map(|(p, t)| ('o', me.to_string(), *p, t.clone())));
    }
    if let Some(pn) = pins {
        all.retain(|(k, fp, _, _)| !(*k == 'p' && fp == me));
        all.extend(pn.iter().map(|(p, t)| ('p', me.to_string(), *p, t.clone())));
    }
}

fn parse_settings(t: &str) -> Vec<(String, String)> {
    t.lines().filter_map(|l| l.split_once('=').map(|(k, v)| (k.trim().to_string(), v.trim_end_matches('\r').to_string()))).collect()
}

/// Saved theme value -> (effective theme 0 dark / 1 light / 2 black, follows the system). 3 = Automatic.
/// Old files only hold 0..=2; anything unreadable falls back to dark like before.
fn parse_theme_pref(v: &str) -> (u8, bool) {
    match v.trim().parse::<u8>() {
        Ok(3) => (0, true),
        Ok(n) => (n.min(2), false),
        Err(_) => (0, false),
    }
}
/// Automatic theme: light when the system says light, otherwise dark.
fn resolve_auto_theme(system_light: Option<bool>) -> u8 {
    if system_light == Some(true) { 1 } else { 0 }
}
fn theme_auto() -> bool { THEME_AUTO.with(|t| t.get()) }

fn read_settings() -> Vec<(String, String)> {
    let Ok(t) = std::fs::read_to_string(settings_file()) else { return vec![] };
    parse_settings(&t)
}

fn setting<'a>(kv: &'a [(String, String)], key: &str) -> Option<&'a str> {
    kv.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// Settings that live in thread-local globals (language, theme, paper colour, comment font).
fn load_settings() {
    let kv = read_settings();
    if let Some(v) = setting(&kv, "lang") {
        LANG.with(|c| c.set(v.trim().parse::<u8>().unwrap_or(0).min(1)));
    }
    if let Some(v) = setting(&kv, "theme") {
        let (t, a) = parse_theme_pref(v);
        THEME.with(|c| c.set(t));
        THEME_AUTO.with(|c| c.set(a));
    }
    if let Some(v) = setting(&kv, "paper") {
        let n = v.trim().parse::<usize>().unwrap_or(0);
        PAPER_IX.with(|c| c.set(if n < PAPERS.len() { n } else { 0 }));
    }
    if let Some(v) = setting(&kv, "accent") {
        set_accent_mode(v.trim().parse::<u8>().unwrap_or(0));
    }
    SYS_ACCENT.with(|c| c.set(defapp::system_accent()));
    reset_accent_cache();
    if let Some(v) = setting(&kv, "anim") {
        ANIM_LV.with(|c| c.set(v.trim().parse::<u8>().unwrap_or(1).min(2)));
    }
    if let Ok(v) = std::env::var("YPDF_ANIM") { ANIM_LV.with(|c| c.set(v.trim().parse::<u8>().unwrap_or(1).min(2))); }
    if let Some(v) = setting(&kv, "note_font") {
        NOTE_FONT.with(|c| c.set(v.trim().parse::<f32>().unwrap_or(14.0).clamp(10.0, 32.0)));
    }
    if let Some(v) = setting(&kv, "note_fam") {
        let ix = FAMS.with(|f| f.borrow().iter().position(|(n, _)| n == v));
        if let Some(ix) = ix {
            NOTE_FAM.with(|c| c.set(ix));
        }
    }
}

thread_local! {
    static LAST_SAVED: std::cell::RefCell<String> = std::cell::RefCell::new(String::new());
}

/// Forces the next frame to write the settings file again.
fn save_settings() {
    LAST_SAVED.with(|l| l.borrow_mut().clear());
}

// ---- animations: one central place. Level 0 = off, 1 = short (default), 2 = normal. Only repaints while a motion runs.
thread_local! {
    static ANIM_LV: std::cell::Cell<u8> = std::cell::Cell::new(1);
    static ANIM_ST: std::cell::RefCell<HashMap<egui::Id, f64>> = std::cell::RefCell::new(HashMap::new());
    static ANIM_CUR: std::cell::RefCell<std::collections::HashSet<egui::Id>> = std::cell::RefCell::new(std::collections::HashSet::new());
}
fn anim_secs() -> f32 {
    thread_local!(static SLOW: f32 = std::env::var("YPDF_ANIM_SLOW").ok().and_then(|v| v.parse::<f32>().ok()).unwrap_or(1.0)); // test only: stretches motion so a screenshot can catch it
    let base = match ANIM_LV.with(|c| c.get()) { 0 => 0.0, 1 => 0.12, _ => 0.20 };
    base * SLOW.with(|c| *c)
}
/// Called once per frame: forgets the start time of everything that was not drawn last frame, so a reopened popup animates again.
fn anim_frame_begin() {
    let cur = ANIM_CUR.with(|c| std::mem::take(&mut *c.borrow_mut()));
    ANIM_ST.with(|m| m.borrow_mut().retain(|k, _| cur.contains(k)));
}
/// 0..1 (ease-out) progress of an open animation for `id`; 1.0 when animations are off or finished.
fn anim_open(ctx: &egui::Context, id: egui::Id) -> f32 {
    let d = anim_secs();
    if d <= 0.0 { return 1.0; }
    ANIM_CUR.with(|c| c.borrow_mut().insert(id));
    let now = ctx.input(|i| i.time);
    let st = ANIM_ST.with(|m| *m.borrow_mut().entry(id).or_insert(now));
    let x = (((now - st) / d as f64).clamp(0.0, 1.0)) as f32;
    if x < 1.0 { ctx.request_repaint(); }
    1.0 - (1.0 - x).powi(3)
}
/// Hover / press transition value 0..1 (no repaint once settled).
fn hov_t(ctx: &egui::Context, id: egui::Id, on: bool) -> f32 {
    let d = anim_secs() * 0.7;
    if d <= 0.0 { return if on { 1.0 } else { 0.0 }; }
    ctx.animate_bool_with_time(id, on, d)
}
fn mixc(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()), l(a.a(), b.a()))
}
/// egui::Area that fades in and slides up a few pixels when it opens.
struct AnimArea { id: egui::Id, a: egui::Area, slide: f32 }
impl AnimArea {
    fn new(id: impl std::hash::Hash) -> Self { let id = egui::Id::new(id); Self { id, a: egui::Area::new(id), slide: 8.0 } }
    fn fixed_pos(mut self, p: Pos2) -> Self { self.a = self.a.fixed_pos(p); self }
    fn pivot(mut self, p: Align2) -> Self { self.a = self.a.pivot(p); self }
    fn order(mut self, o: egui::Order) -> Self { self.a = self.a.order(o); self }
    fn anchor(mut self, al: Align2, off: Vec2) -> Self { self.a = self.a.anchor(al, off); self }
    fn constrain(mut self, c: bool) -> Self { self.a = self.a.constrain(c); self }
    fn show<R>(self, ctx: &egui::Context, f: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<R> {
        let t = anim_open(ctx, self.id);
        let r = self.a.show(ctx, |ui| { if t < 1.0 { ui.set_opacity(t); } f(ui) });
        let dy = if t < 1.0 { (1.0 - t) * self.slide } else { 0.0 };
        ctx.set_transform_layer(r.response.layer_id, egui::emath::TSTransform::from_translation(Vec2::new(0.0, dy)));
        r
    }
}

// ---- central right-to-left layer: every layout, panel and anchor goes through these helpers, so the
// Arabic UI is mirrored in one place instead of widget by widget.
fn rtl() -> bool {
    lang() == 1
}
thread_local! {
    static CUR_W: std::cell::Cell<f32> = std::cell::Cell::new(0.0);
}
fn note_w(w: f32) {
    CUR_W.with(|c| c.set(c.get().max(w)));
}
fn hz<R>(ui: &mut egui::Ui, f: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<R> {
    if rtl() {
        let sz = Vec2::new(ui.available_width(), ui.spacing().interact_size.y);
        ui.allocate_ui_with_layout(sz, egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let r = f(ui);
            note_w(ui.min_rect().width());
            r
        })
    } else {
        ui.horizontal(f)
    }
}
fn hzc<R>(ui: &mut egui::Ui, f: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<R> {
    if rtl() {
        let sz = Vec2::new(ui.available_width(), ui.available_height());
        ui.allocate_ui_with_layout(sz, egui::Layout::right_to_left(egui::Align::Center), f)
    } else {
        ui.horizontal_centered(f)
    }
}
fn hzw<R>(ui: &mut egui::Ui, f: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<R> {
    if rtl() {
        let mut l = egui::Layout::right_to_left(egui::Align::Center);
        l.main_wrap = true;
        let sz = Vec2::new(ui.available_width(), ui.spacing().interact_size.y);
        ui.allocate_ui_with_layout(sz, l, f)
    } else {
        ui.horizontal_wrapped(f)
    }
}
/// Layout that puts items at the end side (right in English, left in Arabic).
fn lay_end() -> egui::Layout {
    if rtl() { egui::Layout::left_to_right(egui::Align::Center) } else { egui::Layout::right_to_left(egui::Align::Center) }
}
/// Vertical layout whose children start at the reading side.
fn lay_v() -> egui::Layout {
    egui::Layout::top_down(if rtl() { egui::Align::RIGHT } else { egui::Align::LEFT })
}
/// Run the contents of a panel or window with the reading direction applied.
fn vroot<R>(ui: &mut egui::Ui, f: impl FnOnce(&mut egui::Ui) -> R) -> R {
    if rtl() {
        ui.with_layout(lay_v(), f).inner
    } else {
        f(ui)
    }
}
/// Floating areas shrink to their content: in Arabic the content width of the last frame caps the
/// width, so right-to-left rows do not stretch across the whole screen.
fn vid<R>(ui: &mut egui::Ui, f: impl FnOnce(&mut egui::Ui) -> R) -> R {
    vid_p(ui, 0.0, f)
}
/// Same as `vid`, with the horizontal frame margins added: the measured width is the row inside the
/// frame, so without this a mirrored pill overflows its anchor by its own margins.
fn vid_p<R>(ui: &mut egui::Ui, pad: f32, f: impl FnOnce(&mut egui::Ui) -> R) -> R {
    if !rtl() {
        return f(ui);
    }
    let key = ui.id().with("lastw");
    let ctx = ui.ctx().clone();
    if let Some(w) = ctx.data(|d| d.get_temp::<f32>(key)) {
        ui.set_max_width(w + 1.0 + pad);
    }
    CUR_W.with(|c| c.set(0.0));
    let r = f(ui);
    let w = CUR_W.with(|c| c.get());
    if w > 0.0 {
        let old = ctx.data(|d| d.get_temp::<f32>(key));
        if old.map_or(true, |o| (o - w).abs() > 0.5) {
            ctx.data_mut(|d| d.insert_temp(key, w));
            ctx.request_repaint();
        }
    }
    r
}
fn side_panel(id: &'static str) -> egui::SidePanel {
    if rtl() { egui::SidePanel::right(id) } else { egui::SidePanel::left(id) }
}
/// Mirror an x anchor: left/right swap in Arabic.
fn ax(a: Align2) -> Align2 {
    if !rtl() { return a; }
    let x = match a.x() { Align::Min => Align::Max, Align::Max => Align::Min, c => c };
    Align2([x, a.y()])
}
fn mr(r: Rect, x: Rect) -> Rect {
    if rtl() { Rect::from_min_max(Pos2::new(r.min.x + r.max.x - x.max.x, x.min.y), Pos2::new(r.min.x + r.max.x - x.min.x, x.max.y)) } else { x }
}
fn sx(dx: f32) -> f32 {
    if rtl() { -dx } else { dx }
}
/// Mirror a point within a rect (reflect x about the rect centre line).
fn mx(r: Rect, p: Pos2) -> Pos2 {
    if rtl() { Pos2::new(r.min.x + r.max.x - p.x, p.y) } else { p }
}

/// UI string in the current language. Arabic comes back shaped for left-to-right drawing.
fn tr(s: &str) -> String { tr_inner(s, true) }

/// UI text. `shaped` = false gives the LOGICAL Arabic (for wrapping before shaping). Harakat are dropped here, once,
/// because the text engine draws them as separate marks.
fn tr_inner(s: &str, shaped: bool) -> String {
    if lang() == 0 {
        return s.to_string();
    }
    let ar = match s {
        "Home" => "الرئيسية",
        "View as list" => "عرض كقائمة",
        "View as thumbnails" => "عرض كمصغرات",
        "Search files" => "ابحث في الملفات",
        "Open a PDF" => "افتح ملف PDF",
        "Thumbnails" => "المصغرات",
        "Search" => "بحث",
        "Bookmarks" => "الإشارات",
        "Comments" => "التعليقات",
        "Organize pages" => "ترتيب الصفحات",
        "Preferences" => "التفضيلات",
        "Undo" => "تراجع",
        "Cannot undo this page change." => "تعذّر التراجع عن تغيير الصفحات.",
        "Save as" => "حفظ باسم",
        "Animations" => "الحركات",
        "Unit" => "الوحدة",
        "Color" => "اللون",
        "Coming in a later stage." => "ستتوفر في مرحلة لاحقة.",
        "Off: one page at a time. On: continuous scrolling." => "متوقف: صفحة واحدة في كل مرة. مفعل: تمرير متواصل.",
        "In two-page view, page 1 is shown alone." => "في عرض الصفحتين تظهر الصفحة الأولى وحدها.",
        "Application Startup" => "بدء التطبيق",
        "%s is your default PDF editor" => "%s هو محرر PDF الافتراضي لديك",
        "%s is not your default PDF editor" => "%s ليس محرر PDF الافتراضي لديك",
        "All PDF files on this computer open in %s by default." => "كل ملفات PDF على هذا الحاسوب تفتح افتراضيا في %s.",
        "Make %s the default app to open PDF files." => "اجعل %s التطبيق الافتراضي لفتح ملفات PDF.",
        "Notify me if %s is not the default PDF application" => "نبهني إذا لم يكن %s تطبيق PDF الافتراضي",
        "Make default" => "جعله الافتراضي",
        "%s is not the default PDF application." => "%s ليس تطبيق PDF الافتراضي.",
        "Windows opened Default apps. Choose %s for .pdf there." => "فتح Windows صفحة التطبيقات الافتراضية. اختر %s لملفات pdf هناك.",
        "Checking..." => "جار التحقق...",
        "Off" => "إيقاف",
        "Short" => "قصيرة",
        "Normal" => "عادية",
        "Don't save" => "عدم الحفظ",
        "OK" => "موافق",
        "Sets the Title in the file properties. Nothing is written to the file until you save it (Save or Save as)." => "يضبط العنوان في خصائص الملف. لا يُكتب شيء في الملف حتى تحفظه (حفظ أو حفظ باسم).",
        "Nothing is written to the file until you save it (Save or Save as). The pages are not changed." => "لا يُكتب شيء في الملف حتى تحفظه (حفظ أو حفظ باسم). لا تتغير الصفحات.",
        "Save writes the page changes into the original file." => "حفظ يكتب تغييرات الصفحات في الملف الأصلي.",
        "Save as writes a new file." => "حفظ باسم يكتب ملفا جديدا.",
        "Undo of the deleted pages is not available (no space for the temporary copy)." => "التراجع عن الصفحات المحذوفة غير متاح (لا توجد مساحة للنسخة المؤقتة).",
        "Page changes are saved as a new file. The original file is not changed." => "تغييرات الصفحات تُحفظ في ملف جديد. الملف الأصلي لا يتغير.",
        "Choose a different file name. Page changes are never saved into the original file." => "اختر اسم ملف مختلفا. تغييرات الصفحات لا تُحفظ أبدا في الملف الأصلي.",
        "Choose a different file name. Use Save to save into the same file." => "اختر اسم ملف مختلفا. استخدم حفظ للحفظ في نفس الملف.",
        "Cannot edit the properties of this file." => "تعذّر تعديل خصائص هذا الملف.",
        "File information" => "معلومات الملف",
        "Title" => "العنوان",
        "Subject" => "الموضوع",
        "Keywords" => "الكلمات المفتاحية",
        "Changes the name shown in ypdf only. The file on disk is not changed. Leave it empty to show the file name again." => "يغيّر الاسم الظاهر داخل البرنامج فقط. لا يتغير الملف على القرص. اتركه فارغا لإظهار اسم الملف.",
        "Saved inside the PDF as an added update at the end of the file. The pages are not changed." => "يُحفظ داخل ملف PDF كتحديث مضاف في نهاية الملف. لا تتغير الصفحات.",
        "Cannot read this file. It may be open in another program, moved, or protected." => "تعذّرت قراءة الملف. قد يكون مفتوحًا في برنامج آخر أو تم نقله أو محميًا.",
        "This file is empty." => "الملف فارغ.",
        "This file is not a PDF." => "هذا الملف ليس PDF.",
        "Redo" => "إعادة",
        "Eraser" => "الممحاة",
        "Erase the whole stroke" => "مسح الرسمة كاملة",
        "Erase only the part touched" => "مسح الجزء الملموس فقط",
        "Save annotations" => "حفظ التعليقات",
        "Save changes" => "حفظ التعديلات",
        "Saved" => "تم الحفظ",
        "Red" => "أحمر",
        "Green" => "أخضر",
        "Blue" => "أزرق",
        "Hue" => "التدرج",
        "Saturation" => "التشبع",
        "Value" => "السطوع",
        "Open" => "فتح",
        "Rename" => "تسمية",
        "Show in folder" => "إظهار في المجلد",
        "Add to favorites" => "إضافة للمفضلة",
        "Remove from favorites" => "إزالة من المفضلة",
        "Remove from recent" => "مسح من الأخيرة",
        "Close the file in its tab first" => "أغلق الملف من تبويبه أولاً.",
        "Invalid name, or a file with this name exists" => "اسم غير صالح أو موجود مسبقا",
        "Do you want to save your work?" => "هل ترغب في حفظ عملك؟",
        "You have unsaved changes in" => "هناك تغييرات غير محفوظة في",
        "Save as new copy" => "حفظ نسخة جديدة",
        "Cancel" => "إلغاء",
        "Annotations are written as standard PDF annotations, added at the end of the file." => "تكتب التعليقات كتعليقات PDF قياسية تضاف في نهاية الملف.",
        "stickers or stamps are not written in this version." => "ملصقات أو أختام لا تكتب في هذه النسخة.",
        "Add bookmark here" => "أضف علامة هنا",
        "Save a copy with annotations" => "احفظ نسخة مع الملاحظات",
        "Previous page" => "الصفحة السابقة",
        "Next page" => "الصفحة التالية",
        "Zoom in" => "تكبير",
        "Zoom out" => "تصغير",
        "Partial" => "جزئي",
        "Whole" => "كامل",
        "Pan" => "تحريك",
        "Select / move annotations" => "تحديد ونقل التعليقات",
        "Highlight" => "تظليل",
        "All" => "الكل",
        "Notes" => "الملاحظات",
        "Highlights" => "التظليل",
        "Underline" => "تسطير",
        "Strikethrough" => "تشطيب",
        "Clear search" => "مسح البحث",
        "Underline and strikethrough colour" => "لون التسطير والتشطيب",
        "Text Box" => "مربع نص",
        "Sticky Note" => "ملاحظة لاصقة",
        "Pencil" => "قلم رصاص",
        "Shapes" => "أشكال",
        "Measure" => "قياس",
        "Stickers" => "ملصقات",
        "Stamp" => "ختم",
        "Signature" => "توقيع",
        "Comment tools" => "أدوات التعليق",
        "Close" => "إغلاق",
        "Copy" => "نسخ",
        "Outline" => "الفهرس",
        "Print" => "طباعة",
        "Print (Ctrl+P)" => "طباعة (Ctrl+P)",
        "No printer found." => "لم يُعثر على طابعة.",
        "The printer could not be opened." => "تعذّر فتح الطابعة.",
        "The printer refused the job." => "رفضت الطابعة المهمة.",
        "The printer stopped accepting pages." => "توقفت الطابعة عن استقبال الصفحات.",
        "The print dialog could not be opened." => "تعذّر فتح نافذة الطباعة.",
        "A page could not be rendered." => "تعذّر تجهيز إحدى الصفحات.",
        "A page did not reach the printer." => "لم تصل إحدى الصفحات إلى الطابعة.",
        "Printing is available in the Windows build." => "الطباعة متاحة في نسخة ويندوز.",
        "Not used while «Always close all tabs» is on." => "لا يُستخدم عند تفعيل «إغلاق كل التبويبات دائماً».",
        "Printer" => "الطابعة",
        "The default printer" => "الطابعة الافتراضية",
        "From page" => "من صفحة",
        "To page" => "إلى صفحة",
        "Copies" => "عدد النسخ",
        "Orientation" => "الاتجاه",
        "Portrait" => "عمودي",
        "Landscape" => "أفقي",
        "Resolution" => "الدقة",
        "Draft" => "مسودة",
        "Sheets" => "الأوراق",
        "Printing needs the Windows build." => "الطباعة تتطلب نسخة ويندوز.",
        "Sent to the printer" => "أُرسل إلى الطابعة",
        "Print dialog opened" => "فُتح مربع الطباعة",
        "A print job is already open" => "هناك مهمة طباعة مفتوحة بالفعل",
        "The print job failed." => "فشلت مهمة الطباعة.",
        "The print job was abandoned." => "أُلغيت مهمة الطباعة.",
        "The print job could not be prepared." => "تعذّر تحضير مهمة الطباعة.",
        "The modern print dialog did not answer. Using the older one." => "لم يستجب مربع الطباعة الحديث. نستخدم المربع الأقدم.",
        "The preview could not be drawn in the modern dialog." => "تعذّر رسم المعاينة في مربع الطباعة الحديث.",
        "Modern print path: available." => "مسار الطباعة الحديث: متاح.",
        "Modern print path: no interop." => "مسار الطباعة الحديث: غير متاح.",
        "Modern print path: no manager." => "مسار الطباعة الحديث: فشل التهيئة.",
        "This file has no outline" => "لا يوجد فهرس في هذا الملف.",
        "Copied" => "تم النسخ",
        "General" => "عام",
        "View" => "العرض",
        "Commenting" => "التعليق",
        "Recent" => "الأخيرة",
        "Starred" => "المفضلة",
        "Measuring" => "القياس",
        "Border Color" => "لون الإطار",
        "Background Color" => "لون الخلفية",
        "Text Color" => "لون النص",
        "Font" => "الخط",
        "Line Style" => "نمط الخط",
        "Create" => "إنشاء",
        "Type your name" => "اكتبي اسمك",
        "Choose image..." => "اختيار صورة...",
        "Could not read this picture." => "تعذّرت قراءة الصورة.",
        "Cannot draw this text with this font." => "لا يمكن رسم هذا النص بهذا الخط.",
        "Pick a PNG or JPG picture of your signature on white paper." => "اختاري صورة PNG أو JPG لتوقيعك على ورق أبيض.",
        "Create Signature" => "إنشاء توقيع",
        "Please sign here" => "وقّعي هنا",
        "Mouse" => "الفأرة",
        "Keyboard" => "لوحة المفاتيح",
        "Image" => "صورة",
        "No saved signatures yet." => "لا توجد تواقيع محفوظة.",
        "Pick a signature, then click the page." => "اختاري توقيعًا ثم انقري على الصفحة.",
        "Distance Tool" => "أداة المسافة",
        "Start" => "البداية",
        "End" => "النهاية",
        "Open Arrow" => "سهم مفتوح",
        "Closed Arrow" => "سهم مغلق",
        "Circle" => "دائرة",
        "Diamond" => "معين",
        "Butt" => "عارضة",
        "Slash" => "شرطة مائلة",
        "None" => "بدون",
        "Solid" => "متصل",
        "Dashed" => "متقطع",
        "Dotted" => "منقط",
        "Appearance" => "المظهر",
        "Accent color" => "لون التمييز",
        "System accent" => "نظام",
        "Purple" => "بنفسجي",
        "Basic Tools" => "الأدوات الأساسية",
        "Application Language" => "لغة التطبيق",
        "Page View" => "عرض الصفحة",
        "Author" => "الكاتب",
        "Note text size" => "حجم نص الملاحظة",
        "Note font" => "خط الملاحظة",
        "These options are not connected to anything yet." => "هذه الخيارات غير مفعّلة بعد.",
        "Arabic is being translated section by section; untranslated parts stay in English for now." => "الترجمة العربية تكتمل قسماً قسماً؛ الأجزاء غير المترجمة تبقى بالإنجليزية حالياً.",
        "Name used for comments (kept while the app is open; not written into the PDF yet)" => "الاسم المستعمل في التعليقات (يُحفظ ما دام التطبيق مفتوحاً؛ لا يُكتب في الملف بعد)",
        "The Measure tool does not create items yet, so there is nothing to set here." => "أداة القياس لا تنشئ عناصر بعد، فلا شيء هنا للضبط.",
        "Fill Color" => "لون التعبئة",
        "Click the page and type. Arabic is shaped and written right to left. Use the arrow tool to move or resize a box." => "انقر على الصفحة واكتب. العربية تُشكَّل وتُكتب من اليمين لليسار. استعمل أداة السهم لنقل مربع النص أو تغيير حجمه.",
        "Drag on the page to measure a distance (real size of the printed page). The eraser removes a measurement." => "اسحبي على الصفحة لقياس مسافة (الحجم الحقيقي للصفحة المطبوعة). الممحاة تحذف القياس.",
        "Pick a stamp, then click the page. The eraser removes it." => "اختاري ختماً ثم انقري على الصفحة. الممحاة تحذفه.",
        "Draw your signature on the page with the mouse or a finger. The eraser removes it." => "ارسمي توقيعك على الصفحة بالفأرة أو بإصبعك. الممحاة تحذفه.",
        "Not available yet" => "غير متوفر بعد",
        "This file has no bookmarks" => "هذا الملف بلا إشارات",
        "No comments or notes in this file" => "لا تعليقات ولا ملاحظات في هذا الملف",
        "Open File" => "افتح ملف",
        "Cloud Files" => "الملفات السحابية",
        "Dark" => "داكن",
        "Light" => "فاتح",
        "Black" => "أسود",
        "Auto" => "تلقائي",
        "Mode" => "الوضع",
        "Comment" => "تعليق",
        "Edit" => "تحرير",
        "Form" => "نموذج",
        "Redact" => "تنقيح",
        "Always close all tabs" => "أغلق كل التبويبات دائماً",
        "Do you want to close all tabs?" => "هل تريد إغلاق كل التبويبات؟",
        "Close all" => "أغلق الكل",
        "Close this one" => "أغلق الحالي",
        "Clear invalid document history from Recent List when restarting" => "امسح سجل المستندات غير الصالحة من قائمة الأخيرة عند إعادة التشغيل",
        "When this is on, closing the app shuts every tab at once without asking. When it is off, it asks first." => "ملي يكون مفعّل، ملي كتسد التطبيق كيتسد كلشي مرة وحدة بلا ما يسولك. وملي يكون مطفي، كيسول قبل.",
        "English (English)" => "English (English)",
        "Arabic (Arabic)" => "العربية (العربية)",
        "{} pages, {} selected" => "{} صفحة، {} محددة",
        "A print window is open. Close it before opening another file." => "نافذة الطباعة مفتوحة. أغلقها قبل فتح ملف آخر.",
        "A print window is open. Close it before closing a tab." => "نافذة الطباعة مفتوحة. أغلقها قبل إغلاق تبويب.",
        "Printing" => "الطباعة",
        "Print comments and highlights" => "طباعة التعليقات والتظليل",
        "When this is on, comments, highlights, pen marks, signatures and stamps are printed on the page." => "عند تفعيله، تُطبع التعليقات والتظليل وخطوط القلم والتواقيع والأختام على الورقة.",
        "Print window" => "واجهة الطباعة",
        "Modern" => "الحديثة",
        "Classic" => "القديمة",
        "Restore the tabs from the last session" => "استعد تبويبات آخر جلسة",
        "When this is on, the tabs that were open come back the next time the app starts." => "ملي يكون مفعّل، التبويبات اللي كانت محلولة كترجع ملي كتحل التطبيق من جديد.",
        "Enable area capture with right-click drag" => "فعّل التقاط منطقة بالسحب بالزر الأيمن",
        "Enable hardware acceleration to improve performance" => "فعّل تسريع العتاد لتحسين الأداء",
        "No recent files. Use Open File." => "لا ملفات أخيرة. استعملي فتح ملف.",
        "No starred files." => "لا ملفات مفضلة.",
        "Save" => "حفظ",
        "MOOD" => "المزاج",
        "Emoji stickers (experimental)" => "ملصقات إيموجي (تجريبي)",
        "Uses the emoji font already on this PC (Segoe UI Emoji)." => "يستعمل خط الإيموجي الموجود في الجهاز",
        "Not tested on real Windows yet." => "لم تُجرَّب بعد على ويندوز حقيقي",
        "Emoji font not found on this PC." => "لم يُعثر على خط الإيموجي في هذا الجهاز.",
        "Pick an emoji, then click the page." => "اختر إيموجي ثم انقر على الصفحة.",
        "Insert" => "إدراج",
        "Rotate" => "تدوير",
        "Sticker" => "ملصق",
        "Attachment" => "مرفق",
        "Select all" => "حدد الكل",
        "Delete" => "حذف",
        "Insert blank" => "أدخل صفحة فارغة",
        "Insert PDF" => "إدراج",
        "Insert pages" => "إدراج صفحات",
        "From image" => "من صورة",
        "From PDF file" => "من ملف PDF",
        "Blank page" => "صفحة فارغة",
        "Choose images" => "اختر صورة أو أكثر",
        "Clear" => "مسح",
        "No image chosen yet" => "لم يتم اختيار صور بعد",
        "Page size" => "حجم الصفحة",
        "Image size" => "حسب حجم الصورة",
        "Specific size" => "قياس محدد",
        "Paper size" => "حجم الورقة",
        "Choose PDF file" => "اختر ملف PDF",
        "Loading..." => "جارٍ التحميل...",
        "Pages in the file:" => "عدد صفحات الملف:",
        "All pages" => "كل الصفحات",
        "Page range" => "مجال الصفحات",
        "From" => "من",
        "To" => "إلى",
        "Enter a valid range" => "أدخل مجالاً صحيحاً",
        "No file chosen yet" => "لم يتم اختيار ملف بعد",
        "Position" => "الموقع",
        "Before the selected page" => "قبل الصفحة المحددة",
        "After the selected page" => "بعد الصفحة المحددة",
        "With no page selected: start or end of the file." => "إن لم تحدد صفحة: بداية الملف (قبل) أو نهايته (بعد).",
        "Move earlier" => "قدّم",
        "Move later" => "أخّر",
        "Save copy" => "احفظ نسخة",
        "Done" => "تم",
        "Oldest first" => "الأقدم أولاً",
        "Newest first" => "الأحدث أولاً",
        "Write a note" => "اكتب ملاحظة",
        "Search text, then Enter" => "ابحث في النص ثم Enter",
        "Cannot open this file. It may be damaged or not a PDF." => "تعذّر فتح الملف. قد يكون تالفًا أو ليس PDF.",
        "This PDF is password protected and cannot be opened." => "ملف PDF محمي بكلمة مرور ولا يمكن فتحه.",
        "Searches the text layer only (not scanned images)" => "يبحث في طبقة النص فقط (ليس في الصور الممسوحة)",
        "Page" => "صفحة",
        "(in file)" => "(في الملف)",
        "Rectangle" => "مستطيل",
        "Square" => "مربع",
        "Oval" => "بيضاوي",
        "Triangle" => "مثلث",
        "Pentagon" => "خماسي",
        "Line" => "خط",
        "Arrow" => "سهم",
        "Connected Lines" => "خطوط متصلة",
        "Cloud" => "سحابة",
        "Enable Scrolling" => "تمرير مستمر",
        "Show Cover Page in Two Page View" => "أظهر صفحة الغلاف في عرض الصفحتين",
        "Background & Display" => "الخلفية والعرض",
        "Small" => "صغير",
        "Medium" => "وسط",
        "Large" => "كبير",
        "Add bookmark" => "إضافة إشارة",
        "Pin bookmark" => "تثبيت الإشارة",
        "Delete bookmark" => "حذف الإشارة",
        "Unpin bookmark" => "إلغاء التثبيت",
        "At the Top of List" => "في أعلى القائمة",
        "After Selected Bookmark" => "بعد الإشارة المحددة",
        "At the Bottom of List" => "في أسفل القائمة",
        "Opacity is shared with the border" => "الشفافية مشتركة مع الحد",
        "A file needs at least one page" => "الملف يحتاج صفحة واحدة على الأقل",
        "Could not open that PDF" => "تعذر فتح ملف PDF هذا",
        "ON" => "مفعّل",
        "OFF" => "معطّل",
        "Single Page" => "صفحة واحدة",
        "Two Pages" => "صفحتان",
        "This file does not say its reading direction. Which way do its pages read?" => "هذا الملف لا يحدد اتجاه القراءة. في أي اتجاه تُقرأ صفحاته؟",
        "Right to left" => "من اليمين إلى اليسار",
        "Toolbar" => "الشريط",
        "Options" => "خيارات",
        "Page layout" => "تخطيط الصفحة",
        "Default" => "افتراضي",
        "Fit width" => "ملاءمة العرض",
        "Fit height" => "ملاءمة الارتفاع",
        "Actual size" => "الحجم الفعلي",
        "Always open the document at this scale" => "افتح المستند دائماً بهذا المقياس",
        "When off, a document opens at the zoom it had when you closed it." => "عند التعطيل: يُفتح المستند بآخر تكبير كان عليه عند إغلاقه.",
        "Default (96 pixels per inch)" => "افتراضي (96 بكسل لكل بوصة)",
        "System settings" => "إعدادات النظام",
        "Custom" => "مخصص",
        "Custom: 50 to 300 pixels per inch. Affects the Actual size scale only." => "مخصص: من 50 إلى 300 بكسل لكل بوصة. يؤثر على مقياس الحجم الفعلي فقط.",
        "Keep the comment tools selected" => "إبقاء أدوات التعليق محددة",
        "Open the comment toolbar when a document opens" => "فتح شريط أدوات التعليق عند فتح المستند",
        "Don't keep the comment tools selected" => "عدم إبقاء أدوات التعليق محددة",
        "Single click on a comment tool to add once, or double-click to keep it selected." => "انقرة واحدة على أداة التعليق للإضافة مرة واحدة، أو انقرتان لإبقائها محددة.",
        "Align elements automatically" => "محاذاة العناصر تلقائيا",
        "Hold the Ctrl key to turn automatic alignment on or off temporarily." => "اضغط مع الاستمرار على Ctrl لتفعيل أو تعطيل المحاذاة التلقائية مؤقتا.",
        "Name used for comments" => "الاسم المستخدم في التعليقات",
        "Reading direction" => "اتجاه القراءة",
        "Not specified" => "غير محدد",
        "File size" => "حجم الملف",
        "Pages" => "الصفحات",
        "Creator" => "المنشئ",
        "Producer" => "المنتج",
        "CreationDate" => "تاريخ الإنشاء",
        "ModDate" => "تاريخ التعديل",
        "Left to right" => "من اليسار إلى اليمين",
        "Shape" => "شكل",
        "Cancel changes" => "إلغاء التعديلات",
        "Discard page changes?" => "تجاهل تغييرات الصفحات؟",
        "All page changes made in the organizer will be discarded." => "ستُتجاهل جميع تغييرات الصفحات التي أجريتها في المنظم.",
        "Discard changes" => "تجاهل التعديلات",
        "Press Done first to apply the page changes." => "اضغط تم أولا لتطبيق تغييرات الصفحات.",
        "Pending page changes. They are applied when you save." => "تغييرات الصفحات معلّقة، وتُطبَّق عند الحفظ.",
        "Page changes discarded." => "تم تجاهل تغييرات الصفحات.",
        _ => return s.to_string(),
    };
    let ar: String = ar.chars().filter(|c| !arabic::is_mark(*c)).collect();
    if shaped { arabic::shape(&ar) } else { ar } // shape-entry-point
}
static NASKH: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/NotoNaskh.ttf"));

/// Font for a Text-tool box: the family picked in its options, falling back to the default chain.
fn text_fid(size: f32, fam: usize) -> FontId {
    FAMS.with(|f| {
        let f = f.borrow();
        match f.get(fam) {
            Some((_, name)) if !name.is_empty() => FontId::new(size, egui::FontFamily::Name(name.clone().into())),
            _ => FontId::proportional(size),
        }
    })
}

fn note_font_id(size: f32) -> FontId {
    let ix = NOTE_FAM.with(|t| t.get());
    FAMS.with(|f| {
        let f = f.borrow();
        match f.get(ix) {
            Some((_, name)) if !name.is_empty() => FontId::new(size, egui::FontFamily::Name(name.clone().into())),
            _ => FontId::proportional(size),
        }
    })
}
fn theme() -> u8 { THEME.with(|t| t.get()) }
fn paper() -> [u32; 3] { PAPERS[PAPER_IX.with(|t| t.get())].1 }
fn pick3(d: (u8, u8, u8), l: (u8, u8, u8), k: (u8, u8, u8)) -> Color32 {
    let c = match theme() { 1 => l, 2 => k, _ => d };
    Color32::from_rgb(c.0, c.1, c.2)
}
// ---- accent colour: 0 = Windows accent (falls back to the WinUI blue), 1 = the original purple, 2 = red
thread_local! {
    static ACCENT_MODE: std::cell::Cell<u8> = std::cell::Cell::new(0);
    static SYS_ACCENT: std::cell::Cell<Option<[u8; 3]>> = std::cell::Cell::new(None);
    /// (mode, theme, colour) of the last answer, so the many accent() calls of a frame are a compare and a copy.
    static ACC_CACHE: std::cell::Cell<(u8, u8, [u8; 3], [u8; 3])> = std::cell::Cell::new((255, 255, [0; 3], [0; 3]));
}
fn accent_mode() -> u8 { ACCENT_MODE.with(|c| c.get()) }
fn set_accent_mode(m: u8) { ACCENT_MODE.with(|c| c.set(m.min(2))); }
fn lum(c: [u8; 3]) -> f32 {
    let f = |v: u8| { let x = v as f32 / 255.0; if x <= 0.03928 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) } };
    0.2126 * f(c[0]) + 0.7152 * f(c[1]) + 0.0722 * f(c[2])
}
fn contrast(a: [u8; 3], b: [u8; 3]) -> f32 {
    let (x, y) = (lum(a), lum(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}
/// The accent for a mode and theme. The Windows accent is nudged so it stays readable: darker in the light theme
/// (white text needs 4.5:1), lighter in the dark themes (it must stand out from the dark surfaces).
fn accent_rgb(mode: u8, dark: bool, sys: Option<[u8; 3]>) -> [u8; 3] {
    match mode {
        1 => if dark { [143, 152, 255] } else { [108, 120, 255] },
        2 => if dark { [0xFF, 0x6B, 0x6B] } else { [0xE5, 0x39, 0x35] },
        _ => match sys {
            None => if dark { [0x5F, 0xCD, 0xFE] } else { [0x00, 0x5E, 0xB8] },
            Some(mut c) => {
                for _ in 0..16 {
                    if dark && lum(c) < 0.25 { for v in c.iter_mut() { *v = (*v as f32 + (255.0 - *v as f32) * 0.15).round() as u8; } }
                    else if !dark && contrast(c, [255, 255, 255]) < 4.5 { for v in c.iter_mut() { *v = (*v as f32 * 0.92).round() as u8; } }
                    else { break; }
                }
                c
            }
        },
    }
}
/// Text colour on the accent: white when it reads well enough (4:1, the labels are bold 13 px), else the better of black and white.
fn on_acc_rgb(acc: [u8; 3]) -> [u8; 3] {
    let (w, b) = (contrast(acc, [255, 255, 255]), contrast(acc, [0, 0, 0]));
    if w >= 4.0 || w >= b { [255, 255, 255] } else { [0, 0, 0] }
}
fn acc_pair() -> ([u8; 3], [u8; 3]) {
    let (m, t) = (accent_mode(), theme());
    let c = ACC_CACHE.with(|c| c.get());
    if c.0 == m && c.1 == t { return (c.2, c.3); }
    let a = accent_rgb(m, t != 1, SYS_ACCENT.with(|s| s.get()));
    // the purple in the light theme keeps white text (the user's choice, 3.64:1); every other case is picked by contrast
    let o = if m == 1 && t == 1 { [255, 255, 255] } else { on_acc_rgb(a) };
    ACC_CACHE.with(|c| c.set((m, t, a, o)));
    (a, o)
}
fn reset_accent_cache() { ACC_CACHE.with(|c| c.set((255, 255, [0; 3], [0; 3]))); }
fn accent() -> Color32 { let a = acc_pair().0; Color32::from_rgb(a[0], a[1], a[2]) }
fn on_acc() -> Color32 { let a = acc_pair().1; Color32::from_rgb(a[0], a[1], a[2]) }
// Fluent (WinUI 3) neutral ramp; light = Windows 11 light, dark = Windows 11 dark, 2 = black
fn c_bar() -> Color32 { pick3((32, 32, 32), (243, 243, 243), (10, 10, 12)) }
fn c_tab_on() -> Color32 { pick3((44, 44, 44), (255, 255, 255), (30, 30, 34)) }
fn c_tab_off() -> Color32 { pick3((32, 32, 32), (234, 234, 234), (18, 18, 21)) }
fn c_rail() -> Color32 { pick3((28, 28, 28), (249, 249, 249), (16, 16, 19)) }
fn c_panel() -> Color32 { pick3((28, 28, 28), (249, 249, 249), (16, 16, 19)) }
fn c_pill() -> Color32 { pick3((43, 43, 43), (255, 255, 255), (24, 24, 28)) }
fn c_pop() -> Color32 { pick3((44, 44, 44), (249, 249, 249), (26, 26, 30)) }
fn c_border() -> Color32 { pick3((58, 58, 58), (229, 229, 229), (48, 49, 56)) }
fn c_hover() -> Color32 { pick3((50, 50, 50), (246, 246, 246), (42, 43, 50)) }
fn c_float() -> Color32 { pick3((44, 44, 44), (252, 252, 252), (16, 16, 19)) }
fn c_txt() -> Color32 { pick3((255, 255, 255), (27, 27, 27), (255, 255, 255)) }
fn c_muted() -> Color32 { pick3((197, 197, 197), (97, 97, 97), (197, 197, 197)) }
fn c_canvas() -> Color32 {
    let p = paper();
    let m = |v: u32, f: f32| -> u8 { (v as f32 * f).round().clamp(0.0, 255.0) as u8 };
    match theme() {
        1 => {
            let l = |v: u32| -> u8 { (v as f32 + (246.0 - v as f32) * 0.5).round().clamp(0.0, 255.0) as u8 };
            Color32::from_rgb(l(p[0]).min(246), l(p[1]).min(246), l(p[2]).min(246))
        }
        2 => Color32::from_rgb(m(p[0], 0.2), m(p[1], 0.2), m(p[2], 0.2)),
        _ => Color32::from_rgb(m(p[0], 0.93), m(p[1], 0.92), m(p[2], 0.89)),
    }
}
fn bar_shadow() -> egui::epaint::Shadow {
    egui::epaint::Shadow { offset: Vec2::new(0.0, 4.0), blur: 16.0, spread: 0.0, color: Color32::from_black_alpha(if theme() == 1 { 32 } else { 96 }) }
}

// ---- Fluent (WinUI 3) controls: slider, check box, toggle ----
fn c_strong() -> Color32 { pick3((139, 139, 139), (114, 114, 114), (139, 139, 139)) }
fn fl_slider(ui: &mut egui::Ui, v: &mut f32, range: std::ops::RangeInclusive<f32>) -> egui::Response {
    fl_slider_res(ui, v, range, 64.0)
}

/// Slider that takes the rest of the row, leaving `reserve` px for what follows it (value label or combo).
fn fl_slider_res(ui: &mut egui::Ui, v: &mut f32, range: std::ops::RangeInclusive<f32>, reserve: f32) -> egui::Response {
    let w = (ui.available_width() - reserve).max(60.0);
    fl_slider_w(ui, v, range, w)
}

/// WinUI slider with a fixed width plus its value label (floating selection toolbars). True when changed.
fn fl_slider_val(ui: &mut egui::Ui, v: &mut f32, range: std::ops::RangeInclusive<f32>, dec: usize, suffix: &str) -> bool {
    let mut ch = false;
    hz(ui, |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ch = fl_slider_w(ui, v, range, 140.0).changed();
        let (r, _) = ui.allocate_exact_size(Vec2::new(54.0, 32.0), Sense::hover());
        let txt = format!("{:.*}{}", dec, *v, suffix);
        let (pos, al) = if rtl() { (Pos2::new(r.max.x, r.center().y), Align2::RIGHT_CENTER) } else { (Pos2::new(r.min.x, r.center().y), Align2::LEFT_CENTER) };
        ui.painter().text(pos, al, txt, FontId::proportional(13.0), c_txt());
    });
    ch
}

fn fl_slider_w(ui: &mut egui::Ui, v: &mut f32, range: std::ops::RangeInclusive<f32>, w: f32) -> egui::Response {
    let (lo, hi) = (*range.start(), *range.end());
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click_and_drag());
    let pad = 10.0;
    let (x0, x1) = (rect.min.x + pad, rect.max.x - pad);
    if let Some(p) = resp.interact_pointer_pos() {
        if resp.is_pointer_button_down_on() || resp.dragged() {
            let t = ((p.x - x0) / (x1 - x0).max(1.0)).clamp(0.0, 1.0);
            let nv = lo + t * (hi - lo);
            if (nv - *v).abs() > f32::EPSILON { *v = nv; resp.mark_changed(); }
        }
    }
    let t = ((*v - lo) / (hi - lo).max(1e-6)).clamp(0.0, 1.0);
    let cy = rect.center().y;
    let kx = x0 + t * (x1 - x0);
    let en = ui.is_enabled();
    let sl_ht = hov_t(ui.ctx(), resp.id.with("hv"), resp.hovered());
    let pr = ui.painter();
    pr.rect_filled(Rect::from_min_max(Pos2::new(x0, cy - 2.0), Pos2::new(x1, cy + 2.0)), Rounding::same(2.0), if en { c_strong() } else { c_border() });
    let ac = if !en { c_strong() } else if resp.is_pointer_button_down_on() { accent().gamma_multiply(0.8) } else if resp.hovered() { accent().gamma_multiply(0.9) } else { accent() };
    pr.rect_filled(Rect::from_min_max(Pos2::new(x0, cy - 2.0), Pos2::new(kx, cy + 2.0)), Rounding::same(2.0), ac);
    // thumb: 20 px ring (control surface) with an accent dot that grows on hover and shrinks when pressed
    let ring = if theme() == 1 { Color32::WHITE } else { Color32::from_rgb(69, 69, 69) };
    pr.circle_filled(Pos2::new(kx, cy + 0.5), 10.5, Color32::from_black_alpha(if theme() == 1 { 22 } else { 70 }));
    pr.circle_filled(Pos2::new(kx, cy), 10.0, ring);
    pr.circle_stroke(Pos2::new(kx, cy), 10.0, Stroke::new(1.0_f32, c_border()));
    let dot = if resp.is_pointer_button_down_on() { 5.0 } else { 6.0 + sl_ht };
    pr.circle_filled(Pos2::new(kx, cy), dot, ac);
    resp
}
/// WinUI 3 TextBox look: 32 px, 4 px corners, 1 px control stroke, fill that changes on hover and focus,
/// 10 px side padding, 2 px accent bottom edge while focused.
fn fluent_box(o: &mut aredit::Opts) {
    let dark = theme() != 1;
    o.fluent = Some(accent());
    // opaque equivalents of the WinUI alpha tokens (alpha fills blend wrongly with the GL backend)
    o.fill = Some(if dark { Color32::from_rgb(45, 45, 45) } else { Color32::from_rgb(253, 253, 253) });
    o.fill_hover = Some(if dark { Color32::from_rgb(50, 50, 50) } else { Color32::from_rgb(249, 249, 249) });
    o.fill_focus = Some(if dark { Color32::from_rgb(31, 31, 31) } else { Color32::WHITE });
    o.stroke = Some(Stroke::new(1.0_f32, if dark { Color32::from_rgb(64, 64, 64) } else { Color32::from_rgb(229, 229, 229) }));
    o.bottom = Some(if dark { Color32::from_rgb(152, 152, 152) } else { Color32::from_rgb(134, 134, 134) });
    o.hint_color = c_muted();
    if o.margin.x < 10.0 { o.margin.x = 10.0 }
}
/// WinUI search box for the side panels (bookmarks, comments).
fn side_filter(ui: &mut egui::Ui, id: &str, q: &mut String) {
    hz(ui, |ui| {
        ui.add_space(10.0);
        let hint = tr("Search");
        let mut so = aredit::Opts::new(FontId::proportional(13.0), c_txt());
        so.width = (ui.available_width() - 12.0).max(120.0);
        so.margin = Vec2::new(34.0, 6.0);
        so.fluent = Some(accent());
        so.hint = &hint;
        so.hint_color = c_muted();
        so.ui_rtl = rtl();
        so.fill = Some(c_panel());
        so.stroke = Some(Stroke::new(1.0_f32, c_border()));
        so.focus_stroke = Some(Stroke::new(1.0_f32, accent()));
        fluent_box(&mut so);
        let out = aredit::edit(ui, egui::Id::new(id), q, &so);
        let rr = out.response.rect;
        paint_icon(ui.painter(), Pos2::new(if rtl() { rr.max.x - 17.0 } else { rr.min.x + 17.0 }, rr.center().y), 6.0, Icon::Search, c_muted());
    });
    ui.add_space(6.0);
}

/// WinUI combo box: 32 px field with a chevron; the list opens below it with 40 px items.
fn fl_combo(ui: &mut egui::Ui, id: impl std::hash::Hash, w: f32, text: String, add: impl FnOnce(&mut egui::Ui)) {
    let pid = ui.make_persistent_id(id);
    let tw = ui.painter().layout_no_wrap(text.clone(), FontId::proportional(14.0), c_txt()).size().x;
    let w = w.max(tw + 12.0 + 44.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click());
    let open = ui.memory(|mm| mm.is_popup_open(pid));
    let fill = if resp.hovered() || open { c_hover() } else { c_pop() };
    ui.painter().rect_filled(rect, Rounding::same(R_S), fill);
    ui.painter().rect_stroke(rect, Rounding::same(R_S), Stroke::new(1.0_f32, c_border()));
    let (tx, ta, cx) = if rtl() { (rect.max.x - 12.0, Align2::RIGHT_CENTER, rect.min.x + 18.0) } else { (rect.min.x + 12.0, Align2::LEFT_CENTER, rect.max.x - 18.0) };
    let clipped = ui.painter().with_clip_rect(if rtl() { Rect::from_min_max(Pos2::new(rect.min.x + 36.0, rect.min.y), rect.max) } else { Rect::from_min_max(rect.min, Pos2::new(rect.max.x - 36.0, rect.max.y)) });
    clipped.text(Pos2::new(tx, rect.center().y), ta, text, FontId::proportional(14.0), c_txt());
    let cy = rect.center().y;
    if !seg_glyph(ui.painter(), Pos2::new(cx, cy), 12.0, char::from_u32(0xE70D).unwrap(), c_muted()) {
    ui.painter().add(egui::Shape::line(vec![Pos2::new(cx - 4.0, cy - 2.0), Pos2::new(cx, cy + 2.0), Pos2::new(cx + 4.0, cy - 2.0)], Stroke::new(1.3_f32, c_muted())));
    }
    if resp.clicked() { ui.memory_mut(|mm| mm.toggle_popup(pid)); }
    if open {
        let ctx = ui.ctx().clone();
        let pw = w.max(120.0);
        let pos = if rtl() { Pos2::new(rect.max.x - pw, rect.max.y + 4.0) } else { Pos2::new(rect.min.x, rect.max.y + 4.0) };
        let ar = AnimArea::new(pid.with("area")).order(egui::Order::Tooltip).fixed_pos(pos).constrain(true).show(&ctx, |ui| {
            egui::Frame::popup(ui.style()).rounding(Rounding::same(R_L)).inner_margin(egui::Margin::same(4.0)).show(ui, |ui| {
                ui.set_width(pw - 8.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| add(ui));
            });
        });
        let clicked = ctx.input(|i| i.pointer.any_click());
        if clicked {
            let p = ctx.input(|i| i.pointer.interact_pos());
            let inside = p.map_or(false, |p| ar.response.rect.contains(p));
            let on_field = p.map_or(false, |p| rect.contains(p));
            if inside || !on_field { ui.memory_mut(|mm| mm.close_popup()); }
        }
    }
}

/// One 40 px entry of a WinUI list: the chosen one has a small accent pill on its edge.
fn fl_item(ui: &mut egui::Ui, on: bool, text: impl ToString) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 40.0), Sense::click());
    let inner = rect.shrink2(Vec2::new(4.0, 2.0));
    let ht = hov_t(ui.ctx(), resp.id.with("hv"), resp.hovered());
    if on {
        ui.painter().rect_filled(inner, Rounding::same(R_S), mixc(c_hover(), c_strong().gamma_multiply(0.35), ht));
    } else if ht > 0.01 {
        ui.painter().rect_filled(inner, Rounding::same(R_S), c_hover().gamma_multiply(ht));
    }
    if on {
        let px = if rtl() { inner.max.x - 3.0 } else { inner.min.x + 3.0 };
        ui.painter().rect_filled(Rect::from_center_size(Pos2::new(px, inner.center().y), Vec2::new(3.0, 16.0)), Rounding::same(1.5), accent());
    }
    let (tx, ta) = if rtl() { (inner.max.x - 14.0, Align2::RIGHT_CENTER) } else { (inner.min.x + 14.0, Align2::LEFT_CENTER) };
    ui.painter().text(Pos2::new(tx, inner.center().y), ta, text.to_string(), FontId::proportional(14.0), c_txt());
    resp
}

fn fl_val<V: PartialEq>(ui: &mut egui::Ui, cur: &mut V, v: V, text: impl ToString) -> egui::Response {
    let resp = fl_item(ui, *cur == v, text);
    if resp.clicked() { *cur = v; }
    resp
}

/// WinUI "filter" chips: fully rounded pills, the chosen one filled with the accent.
fn fl_chips(ui: &mut egui::Ui, sel: &mut usize, labels: &[String]) -> bool {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 32.0), Sense::hover());
    let mut changed = false;
    let mut x = if rtl() { rect.max.x } else { rect.min.x };
    for (k, lb) in labels.iter().enumerate() {
        let g = ui.painter().layout_no_wrap(lb.clone(), FontId::proportional(14.0), c_txt());
        let w = g.size().x + 28.0;
        let cr = if rtl() { Rect::from_min_size(Pos2::new(x - w, rect.min.y), Vec2::new(w, 32.0)) } else { Rect::from_min_size(Pos2::new(x, rect.min.y), Vec2::new(w, 32.0)) };
        x = if rtl() { x - w - 8.0 } else { x + w + 8.0 };
        let resp = ui.interact(cr, egui::Id::new(("fl_chip", lb.as_str(), k)), Sense::click());
        let on = *sel == k;
        let rr = Rounding::same(16.0);
        if on {
            ui.painter().rect_filled(cr, rr, accent());
        } else {
            ui.painter().rect_filled(cr, rr, if resp.hovered() { c_hover() } else { pick3((43, 43, 43), (246, 246, 246), (43, 43, 43)) });
            ui.painter().rect_stroke(cr, rr, Stroke::new(1.0_f32, c_border()));
        }
        ui.painter().text(cr.center(), Align2::CENTER_CENTER, lb, FontId::proportional(14.0), if on { on_acc() } else { c_txt() });
        if resp.clicked() && !on { *sel = k; changed = true; }
    }
    changed
}

/// WinUI segmented control: equal segments in one 1 px frame, the selected one raised with a short accent underline.
fn fl_seg(ui: &mut egui::Ui, sel: &mut usize, labels: &[String]) -> bool {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 36.0), Sense::hover());
    let n = labels.len().max(1);
    let sw = rect.width() / n as f32;
    let rad = Rounding::same(R_S);
    let flat = pick3((27, 27, 27), (243, 243, 243), (27, 27, 27));
    ui.painter().rect_filled(rect, rad, flat);
    let mut changed = false;
    for (k, lb) in labels.iter().enumerate() {
        let k_vis = if rtl() { n - 1 - k } else { k };
        let sr = Rect::from_min_size(Pos2::new(rect.min.x + sw * k_vis as f32, rect.min.y), Vec2::new(sw, rect.height()));
        let resp = ui.interact(sr, egui::Id::new(("fl_seg", lb.as_str(), k)), Sense::click());
        let on = *sel == k;
        if on {
            ui.painter().rect_filled(sr, rad, c_pop());
            ui.painter().rect_stroke(sr, rad, Stroke::new(1.0_f32, c_border()));
            let ul = Rect::from_center_size(Pos2::new(sr.center().x, sr.max.y - 5.0), Vec2::new(16.0, 3.0));
            ui.painter().rect_filled(ul, Rounding::same(1.5), accent());
        } else if resp.hovered() {
            ui.painter().rect_filled(sr, rad, c_hover());
        }
        ui.painter().text(Pos2::new(sr.center().x, sr.center().y - 2.0), Align2::CENTER_CENTER, lb, FontId::proportional(14.0), c_txt());
        if resp.clicked() && !on { *sel = k; changed = true; }
    }
    ui.painter().rect_stroke(rect, rad, Stroke::new(1.0_f32, c_border()));
    changed
}

/// Windows 11 "Lite Filter": separate pills, each fully rounded, the active one filled with the accent and
/// its label on the accent's own text colour, the rest on a quiet surface with a hairline edge. All the same
/// height and the same horizontal padding, 8 px apart, and the first label sits on the right when the UI is
/// right to left.
fn lite_filter(ui: &mut egui::Ui, sel: &mut usize, labels: &[String]) -> bool {
    let h = 30.0;
    let gap = 8.0;
    let fnt = FontId::proportional(13.0);
    let texts: Vec<f32> = labels.iter().map(|l| ui.painter().layout_no_wrap(l.clone(), fnt.clone(), c_txt()).size().x).collect();
    let n = labels.len().max(1);
    let gaps = gap * (n.saturating_sub(1)) as f32;
    // the padding is the same on every pill; it only gives way when the panel is too narrow to hold the row
    let sum: f32 = texts.iter().sum();
    let pad = 12.0f32.min(((ui.available_width() - gaps - sum) / (2.0 * n as f32)).max(6.0));
    let widths: Vec<f32> = texts.iter().map(|t| t + pad * 2.0).collect();
    let total: f32 = widths.iter().sum::<f32>() + gaps;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(total, h), Sense::hover());
    let mut x = if rtl() { rect.max.x } else { rect.min.x };
    let mut changed = false;
    for (k, lb) in labels.iter().enumerate() {
        let w = widths[k];
        let sr = if rtl() { Rect::from_min_size(Pos2::new(x - w, rect.min.y), Vec2::new(w, h)) } else { Rect::from_min_size(Pos2::new(x, rect.min.y), Vec2::new(w, h)) };
        x = if rtl() { x - w - gap } else { x + w + gap };
        let resp = ui.interact(sr, egui::Id::new(("lite_filter", lb.as_str(), k)), Sense::click());
        let on = *sel == k;
        let rad = Rounding::same(h * 0.5);
        if on {
            ui.painter().rect_filled(sr, rad, accent());
        } else {
            ui.painter().rect_filled(sr, rad, if resp.hovered() { c_hover() } else { pick3((45, 45, 45), (246, 246, 246), (26, 26, 30)) });
            ui.painter().rect_stroke(sr, rad, Stroke::new(1.0_f32, pick3((56, 56, 56), (226, 226, 226), (44, 44, 50))));
        }
        ui.painter().text(sr.center(), Align2::CENTER_CENTER, lb, fnt.clone(), if on { on_acc() } else { c_txt() });
        if resp.clicked() && !on { *sel = k; changed = true; }
    }
    changed
}

/// Accent picker: one row of colour circles, each with its name beside it.
fn accent_rows(ui: &mut egui::Ui, sel: &mut usize, items: &[(String, Color32)]) -> bool {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 42.0), Sense::hover());
    let mut changed = false;
    let isr = rtl();
    let n = items.len().max(1);
    let gals: Vec<_> = items.iter().map(|(lb, _)| ui.painter().layout_no_wrap(lb.clone(), FontId::proportional(13.0), c_txt())).collect();
    let item_w: Vec<f32> = gals.iter().map(|g| 30.0 + 6.0 + g.size().x).collect();
    let gap = 30.0;
    let total: f32 = item_w.iter().sum::<f32>() + gap * (n - 1) as f32;
    // right-aligned in Arabic, left-aligned in English: the row starts at the reading edge
    let pad = 10.0;
    let mut x = if isr { rect.max.x - pad } else { rect.min.x + pad };
    let _ = total;
    for (k, (lb, col)) in items.iter().enumerate() {
        let w = item_w[k];
        let (x0, x1) = if isr { (x - w, x) } else { (x, x + w) };
        let sr = Rect::from_min_max(Pos2::new(x0, rect.min.y), Pos2::new(x1, rect.max.y));
        let resp = ui.interact(sr, egui::Id::new(("acc_seg", lb.as_str(), k)), Sense::click());
        if resp.hovered() {
            ui.painter().rect_filled(sr.shrink2(Vec2::new(1.0, 4.0)), Rounding::same(R_S), c_hover());
        }
        let on = *sel == k;
        let cx = if isr { x1 - 14.0 } else { x0 + 14.0 };
        let cc = Pos2::new(cx, rect.center().y);
        ui.painter().circle_filled(cc, 13.0, *col);
        ui.painter().circle_stroke(cc, 13.0, Stroke::new(1.0_f32, c_border()));
        if on {
            ui.painter().circle_stroke(cc, 15.8, Stroke::new(2.0_f32, accent()));
        }
        let g = &gals[k];
        let gx = if isr { x1 - 36.0 - g.size().x } else { x0 + 36.0 };
        ui.painter().galley(Pos2::new(gx, rect.center().y - g.size().y / 2.0), g.clone(), c_txt());
        if resp.clicked() && !on {
            *sel = k;
            changed = true;
        }
        x = if isr { x0 - gap } else { x1 + gap };
    }
    changed
}

fn fl_check(ui: &mut egui::Ui, on: &mut bool, label: &str) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(label.to_string(), FontId::proportional(13.0), c_txt());
    let w = 20.0 + 8.0 + galley.size().x + 4.0;
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(w.max(32.0), 32.0), Sense::click());
    if resp.clicked() { *on = !*on; resp.mark_changed(); }
    let b = Rect::from_center_size(Pos2::new(if rtl() { rect.max.x - 10.0 } else { rect.min.x + 10.0 }, rect.center().y), Vec2::splat(20.0));
    let ck_ht = hov_t(ui.ctx(), resp.id.with("hv"), resp.hovered());
    let ck_on = hov_t(ui.ctx(), resp.id.with("on"), *on);
    let pr = ui.painter();
    if *on {
        let ac = if resp.is_pointer_button_down_on() { accent().gamma_multiply(0.8) } else if resp.hovered() { accent().gamma_multiply(0.9) } else { accent() };
        pr.rect_filled(b, Rounding::same(4.0), mixc(c_pill(), ac, ck_on));
        let c = b.center();
        if !seg_glyph(&pr, c, 12.0, char::from_u32(0xE73E).unwrap(), on_acc()) {
    pr.add(egui::Shape::line(vec![c + Vec2::new(-4.5, 0.5), c + Vec2::new(-1.5, 3.5), c + Vec2::new(4.5, -3.0)], Stroke::new(1.6_f32, on_acc())));
        }
    } else {
        pr.rect_filled(b, Rounding::same(4.0), mixc(c_pill(), c_hover(), ck_ht));
        pr.rect_stroke(b, Rounding::same(4.0), Stroke::new(1.0_f32, c_strong()));
    }
    let gx = if rtl() { rect.max.x - 28.0 - galley.size().x } else { rect.min.x + 28.0 };
    pr.galley(Pos2::new(gx, rect.center().y - galley.size().y / 2.0), galley, c_txt());
    resp
}

/// WinUI button (accent when primary): fixed width, 32 px, hover fade.
fn fl_button(ui: &mut egui::Ui, label: &str, primary: bool, w: f32) -> egui::Response {
    let (rc, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click());
    let ht = hov_t(ui.ctx(), resp.id.with("hv"), resp.hovered());
    let (base, hov, txt, stroke) = if primary { (accent(), accent().gamma_multiply(0.9), on_acc(), Stroke::NONE) } else { (pick3((52, 52, 52), (254, 254, 254), (42, 43, 48)), pick3((60, 60, 60), (246, 246, 246), (50, 51, 57)), c_txt(), Stroke::new(1.0_f32, c_border())) };
    let fill = if resp.is_pointer_button_down_on() { hov.gamma_multiply(0.9) } else { mixc(base, hov, ht) };
    ui.painter().rect_filled(rc, Rounding::same(R_S), fill);
    if stroke.width > 0.0 { ui.painter().rect_stroke(rc, Rounding::same(R_S), stroke); }
    ui.painter().text(rc.center(), Align2::CENTER_CENTER, label, FontId::proportional(13.5), txt);
    resp
}
fn fl_toggle_paint(pr: &egui::Painter, tg: Rect, on: bool, hov: bool, down: bool, t: f32) {
    // 40 x 20 track, 12 px knob (14 on hover, wider when pressed)
    let r = tg.height() / 2.0;
    if on {
        let ac = if down { accent().gamma_multiply(0.8) } else if hov { accent().gamma_multiply(0.9) } else { accent() };
        pr.rect_filled(tg, Rounding::same(r), ac);
    } else {
        pr.rect_filled(tg, Rounding::same(r), if hov { c_hover() } else { c_pill() });
        pr.rect_stroke(tg, Rounding::same(r), Stroke::new(1.0_f32, c_strong()));
    }
    let (kw, kh) = if down { (17.0, 14.0) } else if hov { (14.0, 14.0) } else { (12.0, 12.0) };
    let (x_off, x_on) = (tg.min.x + 10.0 + kw / 2.0 - 4.0, tg.max.x - 10.0 - kw / 2.0 + 4.0);
    let cx = x_off + (x_on - x_off) * t;
    let k_off = if theme() == 1 { Color32::from_rgb(96, 96, 96) } else { Color32::from_rgb(207, 207, 207) };
    let kc = mixc(k_off, on_acc(), t);
    pr.rect_filled(Rect::from_center_size(Pos2::new(cx, tg.center().y), Vec2::new(kw, kh)), Rounding::same(kh / 2.0), kc);
}

fn apply_theme(ctx: &egui::Context) {
    if theme_auto() { THEME.with(|t| t.set(resolve_auto_theme(ctx.system_theme().map(|s| s == egui::Theme::Light)))); }
    let mut vis = if theme() == 1 { egui::Visuals::light() } else { egui::Visuals::dark() };
    vis.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, c_border());
    vis.window_stroke = Stroke::new(1.0_f32, c_border());
    vis.window_rounding = Rounding::same(8.0);
    vis.menu_rounding = Rounding::same(8.0);
    vis.popup_shadow = bar_shadow();
    vis.window_shadow = bar_shadow();
    vis.panel_fill = c_bar();
    vis.window_fill = c_pop();
    let btn = if theme() == 1 { Color32::from_rgb(251, 251, 251) } else { Color32::from_rgb(45, 45, 45) };
    vis.widgets.inactive.bg_fill = btn;
    vis.widgets.inactive.weak_bg_fill = btn;
    vis.widgets.hovered.bg_fill = c_hover();
    vis.widgets.hovered.weak_bg_fill = c_hover();
    vis.widgets.active.bg_fill = accent();
    vis.widgets.active.weak_bg_fill = accent();
    vis.selection.bg_fill = accent().linear_multiply(0.6);
    for w in [&mut vis.widgets.inactive, &mut vis.widgets.hovered, &mut vis.widgets.active] {
        w.rounding = Rounding::same(R_S);
        w.bg_stroke = Stroke::NONE;
    }
    vis.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, c_border());
    vis.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, c_border());
    vis.widgets.active.fg_stroke = Stroke::new(1.0_f32, on_acc());
    vis.widgets.noninteractive.rounding = Rounding::same(R_S);
    ctx.set_theme(if theme() == 1 { egui::Theme::Light } else { egui::Theme::Dark });
    ctx.set_visuals(vis);
    ctx.style_mut(|st| { st.spacing.item_spacing = Vec2::new(8.0, 8.0); st.spacing.button_padding = Vec2::new(12.0, 5.0); st.spacing.slider_width = 160.0; st.spacing.interact_size.y = 32.0; st.spacing.combo_height = 320.0; st.interaction.selectable_labels = false; st.interaction.tooltip_delay = 0.4; });
}

/// Why a file would not open, in words she can act on. Only used after pdfium has already failed,
/// so it never blocks a file pdfium can open.
fn open_fail_msg(path: &Path, pdfium_err: &str) -> &'static str {
    use std::io::Read;
    if pdfium_err.contains("Password") {
        return "This PDF is password protected and cannot be opened.";
    }
    let mut head = [0u8; 1024];
    let n = match std::fs::File::open(path).and_then(|mut f| f.read(&mut head)) {
        Ok(n) => n,
        Err(_) => return "Cannot read this file. It may be open in another program, moved, or protected.",
    };
    if n == 0 {
        return "This file is empty.";
    }
    if !head[..n].windows(5).any(|w| w == b"%PDF-") {
        return "This file is not a PDF.";
    }
    "Cannot open this file. It may be damaged or not a PDF."
}

/// Save errors from the incremental writer, translated. Falls back to the raw text.
fn save_fail_text(e: &str) -> String {
    let l = e.to_lowercase();
    if l.contains("encrypted") {
        "Save failed: this PDF is password protected, so it cannot be edited.".into()
    } else if l.contains("startxref") || l.contains("xref") || l.contains("inflate") || l.contains("trailer") || l.contains("root") {
        "Save failed: this PDF's structure cannot be edited safely. You can still read it. Your original file was not changed.".into()
    } else if l.contains("read failed") || l.contains("write failed") || l.contains("replace failed") {
        format!("Save failed: {e}. Check that the file is not open in another program and that the folder can be written to.")
    } else {
        format!("Save failed: {e}")
    }
}

#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn MessageBoxW(h: *mut core::ffi::c_void, text: *const u16, caption: *const u16, kind: u32) -> i32;
}

/// A windowed app has no console: when the window cannot start (for example no usable OpenGL),
/// tell her why instead of closing silently.
#[cfg(windows)]
fn startup_failed(msg: &str) {
    let w = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    unsafe { MessageBoxW(std::ptr::null_mut(), w(msg).as_ptr(), w("ypdf").as_ptr(), 0x10); }
}
#[cfg(not(windows))]
fn startup_failed(msg: &str) { eprintln!("{msg}"); }

fn pdfium() -> Result<&'static Pdfium, String> {
    let mut dirs = vec![];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            dirs.push(d.to_path_buf());
        }
    }
    dirs.push(PathBuf::from("."));
    for d in dirs {
        let name = Pdfium::pdfium_platform_library_name_at_path(&d);
        if let Ok(b) = Pdfium::bind_to_library(name) {
            return Ok(Box::leak(Box::new(Pdfium::new(b))));
        }
    }
    Err("pdfium.dll not found next to ypdf.exe".into())
}

#[derive(Clone, Copy, PartialEq)]
enum Tool {
    Pan,
    Select,
    /// select text on the page and copy it (logical order, standard letters)
    TextSel,
    Highlight,
    Text,
    Sticky,
    Pencil,
    Eraser,
    Shape,
    Sticker,
    Measure,
    Stamp,
    Sign,
}

#[derive(Clone)]
struct Ink {
    color: Color32,
    base: [u8; 3],
    w: f32,
    pts: Vec<Pos2>,
    fill: Option<Color32>,
    dash: u8,
    hl: bool,
    raw: Vec<Pos2>,
    smooth: f32,
}

#[derive(Clone, Copy, PartialEq)]
enum ShapeKind {
    Rectangle,
    Square,
    Triangle,
    Oval,
    Polygon,
    Line,
    Arrow,
    Connected,
    Cloud,
}

const SHAPES: [(ShapeKind, &str, &str); 9] = [
    (ShapeKind::Rectangle, "Rectangle", ""),
    (ShapeKind::Square, "Square", ""),
    (ShapeKind::Oval, "Oval", ""),
    (ShapeKind::Triangle, "Triangle", ""),
    (ShapeKind::Polygon, "Pentagon", ""),
    (ShapeKind::Line, "Line", "\u{2571}"),
    (ShapeKind::Arrow, "Arrow", "\u{2197}"),
    (ShapeKind::Connected, "Connected Lines", "\u{25B3}"),
    (ShapeKind::Cloud, "Cloud", "\u{2601}"),
];

#[derive(Clone)]
struct Recent {
    path: PathBuf,
    starred: bool,
    page: usize,
    total: usize,
    size: u64,
}

fn recents_file() -> PathBuf {
    app_dir().join("recents.txt")
}

fn load_recents() -> Vec<Recent> {
    let Ok(t) = std::fs::read_to_string(recents_file()) else { return vec![] };
    t.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            if f.len() < 5 {
                return None;
            }
            Some(Recent { path: PathBuf::from(f[0]), starred: f[1] == "1", page: f[2].parse().ok()?, total: f[3].parse().ok()?, size: f[4].parse().ok()? })
        })
        .collect()
}

fn save_recents(list: &[Recent]) {
    let f = recents_file();
    if let Some(d) = f.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let t: String = list.iter().map(|r| format!("{}\t{}\t{}\t{}\t{}\n", r.path.display(), r.starred as u8, r.page, r.total, r.size)).collect();
    let _ = write_atomic(&f, t.as_bytes());
}

/// A usable display name: trimmed, no control characters, at most 120 characters. None = empty (back to the file name).
fn clean_display_name(t: &str) -> Option<String> {
    let t: String = t.chars().filter(|c| !c.is_control()).collect();
    let t = t.trim();
    if t.is_empty() { None } else { Some(t.chars().take(120).collect()) }
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Thumbs,
    Search,
    Bookmarks,
    Outline,
    Comments,
    None,
}

/// One line of the document's own outline (/Outlines), flattened depth-first.
#[derive(Clone)]
struct OutlineNode {
    title: String,
    /// usize::MAX for a heading the file gives no destination for (kept as a label)
    page: usize,
    /// where on the page, as a fraction of the page height
    y: Option<f32>,
    level: usize,
}

/// Where a link annotation points.
#[derive(Clone)]
enum LinkTarget {
    Page(usize, Option<f32>),
    Uri(String),
}

#[derive(Clone)]
struct PageLink {
    /// page-relative 0..1 rectangle: x0, y0, x1, y1
    rect: [f32; 4],
    target: LinkTarget,
}

struct Hit {
    page: usize,
    snippet: String,
    rects: Vec<[f32; 4]>,
}

#[derive(Clone, PartialEq)]
enum Plan {
    Old { idx: usize, rot: i32 },
    Blank { w: f32, h: f32 },
    Ext { doc: usize, idx: i32, rot: i32 },
}

/// A PDF added with "Insert PDF" while the organizer is open: kept as bytes, only read again when Done is pressed.
struct ExtDoc {
    uid: u64,
    src: Arc<Src>,
    sizes: Vec<(f32, f32)>,
    /// Deleted pages of an earlier save, kept on disk only (read back while the organizer is open). Removed with the struct.
    tmp: Option<PathBuf>,
}

impl Drop for ExtDoc {
    fn drop(&mut self) { if let Some(p) = &self.tmp { let _ = std::fs::remove_file(p); } }
}

fn undo_dir() -> PathBuf { std::env::temp_dir().join("ypdf-undo") }

/// Removes temp copies that an earlier run left behind: two hours is longer than any session that could still
/// recover from them, and the copies hold whole pages of her document.
fn undo_cleanup_stale() {
    let Ok(rd) = std::fs::read_dir(undo_dir()) else { return };
    for e in rd.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|a| a.as_secs() > 2 * 3600).unwrap_or(false);
        let mine = e.file_name().to_string_lossy().starts_with(&format!("{}-", std::process::id()));
        if old && !mine { let _ = std::fs::remove_file(e.path()); }
    }
}

type OrgBase = (Vec<Vec<Plan>>, Vec<Vec<Plan>>, usize);

/// Rewrites a staged list that was made over the document as it was before a save so that it is a list over the saved document.
fn plan_translate(s: &[Plan], fin: &[Plan], del_ext: Option<usize>, del_idx: &HashMap<usize, usize>) -> Vec<Plan> {
    let mut so: HashMap<usize, (usize, i32)> = HashMap::new();
    let mut se: HashMap<(usize, i32), (usize, i32)> = HashMap::new();
    for (j, p) in fin.iter().enumerate() {
        match p {
            Plan::Old { idx, rot } => { so.insert(*idx, (j, *rot)); }
            Plan::Ext { doc, idx, rot } => { se.insert((*doc, *idx), (j, *rot)); }
            _ => {}
        }
    }
    s.iter().filter_map(|p| match p {
        Plan::Old { idx, rot } => {
            if let Some((j, f)) = so.get(idx) { Some(Plan::Old { idx: *j, rot: (rot - f).rem_euclid(4) }) }
            else if let (Some(e), Some(k)) = (del_ext, del_idx.get(idx)) { Some(Plan::Ext { doc: e, idx: *k as i32, rot: *rot }) }
            else { None }
        }
        Plan::Ext { doc, idx, rot } => {
            if let Some((j, f)) = se.get(&(*doc, *idx)) { Some(Plan::Old { idx: *j, rot: (rot - f).rem_euclid(4) }) } else { Some(p.clone()) }
        }
        Plan::Blank { .. } => Some(p.clone()),
    }).collect()
}


/// State of the organizer "Insert" dialog (three tabs: image, PDF file, blank page).
struct InsDlg {
    tab: usize,
    images: Vec<PathBuf>,
    size_mode: u8, // 0 image size, 1 fixed size (mm), 2 paper size
    paper: u8,
    fw: String,
    fh: String,
    pdf: Option<(PathBuf, Arc<Vec<u8>>, usize)>,
    pdf_loading: bool,
    all: bool,
    from: String,
    to: String,
    after: bool,
    color: u8,
    custom: Color32,
}

impl InsDlg {
    fn new() -> InsDlg {
        InsDlg { tab: 0, images: vec![], size_mode: 0, paper: 1, fw: "210".into(), fh: "297".into(), pdf: None, pdf_loading: false, all: true, from: "1".into(), to: "1".into(), after: true, color: 0, custom: Color32::from_rgb(120, 170, 230) }
    }
}

enum DlgMsg { Pdf(PathBuf, Vec<u8>, usize), Fail }

const PAPERS_PT: [(&str, f32, f32); 5] = [("A3", 841.89, 1190.55), ("A4", 595.28, 841.89), ("A5", 419.53, 595.28), ("Letter", 612.0, 792.0), ("Legal", 612.0, 1008.0)];
const INS_BODY_H: f32 = 330.0;

/// Page-range box; when disabled it is drawn dimmed and ignores input.
fn range_box(ui: &mut egui::Ui, id: &str, text: &mut String, w: f32, enabled: bool) {
    if enabled { num_field(ui, id, text, w); return; }
    let (r, _) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::hover());
    ui.painter().rect_filled(r, Rounding::same(R_S), pick3((45, 45, 45), (245, 245, 245), (36, 36, 40)));
    ui.painter().rect_stroke(r, Rounding::same(R_S), Stroke::new(1.0_f32, c_border().gamma_multiply(0.6)));
    ui.painter().text(Pos2::new(r.min.x + 10.0, r.center().y), Align2::LEFT_CENTER, text.as_str(), FontId::proportional(13.0), c_muted().gamma_multiply(0.7));
}

const BLANK_COLORS: [[u8; 3]; 5] = [[255, 255, 255], [247, 239, 220], [225, 225, 225], [70, 70, 74], [0, 0, 0]];

/// Page size and image placement (points) for one image: (page w, page h, x, y, image w, image h).
fn img_layout(mode: u8, paper: u8, fw_mm: f32, fh_mm: f32, iw: f32, ih: f32) -> (f32, f32, f32, f32, f32, f32) {
    let (iw, ih) = (iw.max(1.0), ih.max(1.0));
    if mode == 0 {
        let mut s = 0.75;
        let long = iw.max(ih) * s;
        if long > 1500.0 { s *= 1500.0 / long; }
        let (w, h) = (iw * s, ih * s);
        return (w, h, 0.0, 0.0, w, h);
    }
    let (pw, ph) = if mode == 2 {
        let p = PAPERS_PT[(paper as usize).min(4)];
        if iw > ih { (p.2, p.1) } else { (p.1, p.2) }
    } else {
        (fw_mm.clamp(20.0, 2000.0) * 2.8346, fh_mm.clamp(20.0, 2000.0) * 2.8346)
    };
    let s = (pw / iw).min(ph / ih);
    let (w, h) = (iw * s, ih * s);
    (pw, ph, (pw - w) / 2.0, (ph - h) / 2.0, w, h)
}

/// Builds a PDF with one page per image (off the UI thread). Big images are downscaled to 2600 px on the long side.
fn build_images_pdf(p: &'static Pdfium, paths: &[PathBuf], mode: u8, paper: u8, fw: f32, fh: f32) -> InsRes {
    let mut doc = p.create_new_pdf().map_err(|e| format!("{e:?}"))?;
    let mut sizes = vec![];
    for path in paths {
        let img = image::open(path).map_err(|e| format!("{e}"))?;
        let (iw, ih) = (img.width() as f32, img.height() as f32);
        let (pw, ph, x, y, w, h) = img_layout(mode, paper, fw, fh, iw, ih);
        let img = if img.width().max(img.height()) > 2600 { img.resize(2600, 2600, image::imageops::FilterType::Triangle) } else { img };
        let mut page = doc.pages_mut().create_page_at_end(PdfPagePaperSize::Custom(PdfPoints::new(pw), PdfPoints::new(ph))).map_err(|e| format!("{e:?}"))?;
        let obj = PdfPageImageObject::new_with_size(&doc, &img, PdfPoints::new(w), PdfPoints::new(h)).map_err(|e| format!("{e:?}"))?;
        let mut o = page.objects_mut().add_image_object(obj).map_err(|e| format!("{e:?}"))?;
        o.translate(PdfPoints::new(x), PdfPoints::new(y)).map_err(|e| format!("{e:?}"))?;
        sizes.push((pw, ph));
    }
    if sizes.is_empty() { return Err("no images".into()); }
    let bytes = doc.save_to_bytes().map_err(|e| format!("{e:?}"))?;
    Ok((Src::bytes(bytes), sizes))
}

/// One filled page of the given size and colour.
fn build_blank_pdf(p: &'static Pdfium, w: f32, h: f32, rgb: [u8; 3]) -> InsRes {
    let mut doc = p.create_new_pdf().map_err(|e| format!("{e:?}"))?;
    let mut page = doc.pages_mut().create_page_at_end(PdfPagePaperSize::Custom(PdfPoints::new(w), PdfPoints::new(h))).map_err(|e| format!("{e:?}"))?;
    let r = PdfPagePathObject::new_rect(&doc, PdfRect::new_from_values(0.0, 0.0, h, w), None, None, Some(PdfColor::new(rgb[0], rgb[1], rgb[2], 255))).map_err(|e| format!("{e:?}"))?;
    page.objects_mut().add_path_object(r).map_err(|e| format!("{e:?}"))?;
    let bytes = doc.save_to_bytes().map_err(|e| format!("{e:?}"))?;
    Ok((Src::bytes(bytes), vec![(w, h)]))
}

fn fl_radio(ui: &mut egui::Ui, on: bool, label: &str) -> bool {
    let (r, rr) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 30.0), Sense::click());
    let c = Pos2::new(if rtl() { r.max.x - 12.0 } else { r.min.x + 12.0 }, r.center().y);
    ui.painter().circle_filled(c, 9.0, if on { accent() } else { c_hover() });
    if on { ui.painter().circle_filled(c, 3.5, on_acc()); }
    let (tx, ta) = if rtl() { (r.max.x - 30.0, Align2::RIGHT_CENTER) } else { (r.min.x + 30.0, Align2::LEFT_CENTER) };
    ui.painter().text(Pos2::new(tx, r.center().y), ta, label, FontId::proportional(13.0), c_txt());
    rr.clicked()
}

fn num_field(ui: &mut egui::Ui, id: &str, text: &mut String, w: f32) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::hover());
    let mut ao = aredit::Opts::new(FontId::proportional(13.0), c_txt());
    ao.rect = Some(r);
    ao.margin = Vec2::new(10.0, 0.0);
    ao.max_chars = 5;
    ao.ui_rtl = false;
    fluent_box(&mut ao);
    let _ = aredit::edit(ui, egui::Id::new(id), text, &ao);
    text.retain(|c| c.is_ascii_digit());
}

/// Result of building the new page list off the UI thread.
struct Built {
    bytes: Vec<u8>,
    pdf: PdfDocument<'static>,
    sizes: Vec<(f32, f32)>,
    map: Vec<Option<(usize, i32)>>,
}

/// The pending page changes of one document, kept while another tab is in front.
struct Stage {
    plan: Vec<Plan>,
    undo: Vec<Vec<Plan>>,
    redo: Vec<Vec<Plan>>,
    ext: Vec<ExtDoc>,
    ext_thumbs: HashMap<(usize, usize), egui::TextureHandle>,
    base: OrgBase,
}

fn plan_is_identity(plan: &[Plan], n: usize) -> bool {
    plan.len() == n && plan.iter().enumerate().all(|(i, p)| matches!(p, Plan::Old { idx, rot } if *idx == i && *rot == 0))
}

type InsRes = Result<(Arc<Src>, Vec<(f32, f32)>), String>;

// ---- optional timing log (off by default). Turned on by the environment variable YPDF_TIMING=1 or by an
// empty file named ypdf-timing.on next to the program. Writes ypdf-timing.log next to the program.
static TLOG: std::sync::OnceLock<Option<std::sync::Mutex<std::fs::File>>> = std::sync::OnceLock::new();
static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn tlog_init() {
    TLOG.get_or_init(|| {
        // written in the app's own folder: a distributed build must not scatter logs beside the exe
        let env_on = std::env::var("YPDF_TIMING").map(|v| !v.is_empty() && v != "0").unwrap_or(false);
        let dir = app_dir();
        let marker = dir.join("ypdf-timing.on").exists();
        if !env_on && !marker { return None; }
        let f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("ypdf-timing.log")).ok()?;
        T0.get_or_init(std::time::Instant::now);
        let m = std::sync::Mutex::new(f);
        {
            use std::io::Write;
            if let Ok(mut g) = m.lock() { let _ = writeln!(g, "---- ypdf timing log started ({} {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS); }
        }
        Some(m)
    });
}
fn tlog_on() -> bool { matches!(TLOG.get(), Some(Some(_))) }
fn tlog(s: &str) {
    if let Some(Some(m)) = TLOG.get() {
        use std::io::Write;
        let t = T0.get().map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
        if let Ok(mut g) = m.lock() { let _ = writeln!(g, "[{:9.3}] {}", t, s); }
    }
}

/// Draws a texture turned by `rot` quarter turns (clockwise) into `r` (the rect of the turned picture).
fn paint_rot(p: &egui::Painter, id: egui::TextureId, r: Rect, rot: i32) {
    let uvs = [Pos2::new(0.0, 0.0), Pos2::new(1.0, 0.0), Pos2::new(1.0, 1.0), Pos2::new(0.0, 1.0)];
    let pos = [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom()];
    let k = rot.rem_euclid(4) as usize;
    let mut m = egui::Mesh::with_texture(id);
    for j in 0..4 {
        m.vertices.push(egui::epaint::Vertex { pos: pos[j], uv: uvs[(j + 4 - k) % 4], color: Color32::WHITE });
    }
    m.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    p.add(egui::Shape::mesh(m));
}

/// Builds the new document from the staged page list. Runs on a worker thread: reads the document from its bytes,
/// copies runs of consecutive pages in one call, applies the turns and serialises once.
fn build_pages(p: &'static Pdfium, src: &Arc<Src>, plan: &[Plan], exts: &[Arc<Src>]) -> Result<Built, String> {
    let t0 = std::time::Instant::now();
    let Src::Bytes(b) = &**src;
    let old = p.load_pdf_from_byte_vec((**b).clone(), None).map_err(|e| format!("{e:?}"))?;
    let mut ext_docs: Vec<PdfDocument<'static>> = vec![];
    for e in exts {
        let Src::Bytes(eb) = &**e;
        ext_docs.push(p.load_pdf_from_byte_vec((**eb).clone(), None).map_err(|e| format!("{e:?}"))?);
    }
    let t_load = t0.elapsed();
    let mut nd = p.create_new_pdf().map_err(|e| format!("{e:?}"))?;
    let mut map: Vec<Option<(usize, i32)>> = vec![];
    let mut skip_to = 0usize;
    for (i, it) in plan.iter().enumerate() {
        match it {
            Plan::Old { idx, rot } => {
                if i >= skip_to {
                    let mut k = 1usize;
                    while let Some(Plan::Old { idx: nx, .. }) = plan.get(i + k) {
                        if *nx == *idx + k { k += 1; } else { break; }
                    }
                    nd.pages_mut().copy_page_range_from_document(&old, *idx as i32..=(*idx + k - 1) as i32, i as i32).map_err(|e| format!("{e:?}"))?;
                    skip_to = i + k;
                }
                if *rot != 0 {
                    let cur = old.pages().get(*idx as i32).ok().and_then(|pg| pg.rotation().ok()).map(rot_deg).unwrap_or(0);
                    if let Ok(mut pg) = nd.pages().get(i as i32) { pg.set_rotation(rot_from(cur + 90 * rot)); }
                }
                map.push(Some((*idx, *rot)));
            }
            Plan::Blank { w, h } => {
                nd.pages_mut().create_page_at_index(PdfPagePaperSize::Custom(PdfPoints::new(*w), PdfPoints::new(*h)), i as i32).map_err(|e| format!("{e:?}"))?;
                map.push(None);
            }
            Plan::Ext { doc, idx, rot } => {
                nd.pages_mut().copy_page_from_document(&ext_docs[*doc], *idx, i as i32).map_err(|e| format!("{e:?}"))?;
                if *rot != 0 {
                    if let Ok(mut pg) = nd.pages().get(i as i32) {
                        let cur = pg.rotation().ok().map(rot_deg).unwrap_or(0);
                        pg.set_rotation(rot_from(cur + 90 * rot));
                    }
                }
                map.push(None);
            }
        }
    }
    let t_copy = t0.elapsed();
    let cnt = nd.pages().len() as usize;
    let mut sizes = vec![];
    for i in 0..cnt {
        sizes.push(nd.pages().get(i as i32).map(|pg| (pg.width().value, pg.height().value)).unwrap_or((595.0, 842.0)));
    }
    let bytes = nd.save_to_bytes().map_err(|e| format!("{e:?}"))?;
    tlog(&format!("build_pages: {} pages, load {:?}, copy {:?}, total {:?}, {} bytes", plan.len(), t_load, t_copy, t0.elapsed(), bytes.len()));
    Ok(Built { bytes, pdf: nd, sizes, map })
}

/// One page-organizer state: the document as pdfium bytes plus everything attached to its pages.
#[derive(Clone)]
struct OrgSnap {
    id: u32,
    src: Arc<Src>,
    ink: Vec<Vec<Ink>>,
    notes: Vec<Note>,
    stickers: Vec<Placed>,
    extras: Vec<Extra>,
    file_comments: Vec<(usize, String)>,
    sizes: Vec<(f32, f32)>,
}

#[derive(Clone, Copy, PartialEq)]
enum OrgAct {
    Undo,
    Redo,
    SelectAll,
    Rotate,
    Delete,
    Insert,
    Up,
    Down,
    Done,
    Cancel,
}

fn rot_deg(r: PdfPageRenderRotation) -> i32 {
    match r {
        PdfPageRenderRotation::None => 0,
        PdfPageRenderRotation::Degrees90 => 90,
        PdfPageRenderRotation::Degrees180 => 180,
        PdfPageRenderRotation::Degrees270 => 270,
    }
}

fn rot_from(d: i32) -> PdfPageRenderRotation {
    match d.rem_euclid(360) {
        90 => PdfPageRenderRotation::Degrees90,
        180 => PdfPageRenderRotation::Degrees180,
        270 => PdfPageRenderRotation::Degrees270,
        _ => PdfPageRenderRotation::None,
    }
}

// Finds `qc` (already folded) in one page; returns (snippet, rects in 0..1 page units) per hit.
thread_local! { static SEARCH_CUR: std::cell::Cell<usize> = std::cell::Cell::new(usize::MAX); }

fn search_page(text: &PdfPageText, qc: &[char], to: &dyn Fn(f32, f32) -> (f32, f32), vertical: bool) -> Vec<(String, Vec<[f32; 4]>)> {
    // pdfium hands the page text out once and every pass below reuses it, instead of pulling the page out of
    // pdfium again for each pass
    let chars = text.chars();
    let all_s = text.all();
    let mut orig: Vec<char> = all_s.chars().collect();
    if orig.len() != chars.len() {
        // surrogate pairs or generated characters: rebuild one entry per pdfium character
        orig = chars.iter().map(|ch| ch.unicode_char().unwrap_or('\u{FFFD}')).collect();
    }
    let fl = fold_page(&orig);
    // The normal path: the page as stored. For anything that is not Arabic this is the only path.
    let mut out = search_page_ord(&chars, &orig, &fl, qc, to, vertical, 0, None);
    if !qc.iter().any(|c| matches!(*c as u32, 0x0600..=0x06FF)) {
        return out;
    }
    // Two letters drawn as one glyph (a ligature) share one box, and the file's text map often names them in
    // drawing order, so read those pairs backwards. This pass runs even when the first one found the word,
    // because one page can hold the same word twice: once in a run the stored order reads correctly and once
    // inside such a glyph. Only pages that have such a glyph can need it.
    let bx = search_page_boxes(&chars, to);
    let shared = has_shared_box(&bx);
    if shared {
        merge_hits(&mut out, search_page_ord(&chars, &orig, &fl, qc, to, vertical, 3, Some(&bx)));
    }
    if !out.is_empty() {
        return out;
    }
    // Some Arabic PDFs store each line in visual (left to right) order: read every line from the right.
    merge_hits(&mut out, search_page_ord(&chars, &orig, &fl, qc, to, vertical, 1, None));
    if !out.is_empty() || !shared {
        return out;
    }
    // A few producers also draw the letters of one cluster in an order that is neither the logical nor the
    // simply reversed one, so the stored order is no help. Put the page back together from where the
    // characters actually sit on it.
    search_page_ord(&chars, &orig, &fl, qc, to, vertical, 2, Some(&bx))
}

/// Add the hits of another pass, skipping the ones an earlier pass already found.
fn merge_hits(dst: &mut Vec<(String, Vec<[f32; 4]>)>, add: Vec<(String, Vec<[f32; 4]>)>) {
    for (sn, r) in add {
        let seen = dst.iter().any(|(_, r2)| {
            r2.len() == r.len()
                && r2.iter().zip(r.iter()).all(|(a, b)| {
                    (a[0] - b[0]).abs() < 1e-6 && (a[1] - b[1]).abs() < 1e-6 && (a[2] - b[2]).abs() < 1e-6 && (a[3] - b[3]).abs() < 1e-6
                })
        });
        if !seen {
            dst.push((sn, r));
        }
    }
}

/// One page in reading order, for copying text out of it. `chars[i]` is the i-th character a reader would
/// reach, `rects[i]` its box (normalized, y down), `line[i]` the line it sits on, and `brk[i]` says a space
/// belongs before it.
#[derive(Clone, Default)]
struct PageText {
    chars: Vec<char>,
    rects: Vec<[f32; 4]>,
    line: Vec<u16>,
    brk: Vec<bool>,
}

impl PageText {
    /// The text of a run of the reading order, the way a person would type it back: one line per line of the
    /// page, one space between words, standard letters.
    fn range(&self, a: usize, b: usize) -> String {
        if self.chars.is_empty() {
            return String::new();
        }
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        // both ends are clamped: an index past the page would otherwise make `hi - lo` wrap and the
        // allocation below abort
        let last = self.chars.len() - 1;
        let (lo, hi) = (lo.min(last), hi.min(last));
        let mut out: Vec<char> = Vec::with_capacity(hi - lo + 2);
        let mut last = u16::MAX;
        for i in lo..=hi {
            if self.line[i] != last {
                if last != u16::MAX {
                    out.push('\n');
                }
                last = self.line[i];
            } else if self.brk[i] && !matches!(out.last(), Some(' ') | Some('\n')) {
                out.push(' ');
            }
            arabic::copy_into(self.chars[i], &mut out);
        }
        while out.last() == Some(&' ') {
            out.pop();
        }
        out.into_iter().collect()
    }

    /// The character nearest a point in page coordinates: what the pointer is on, or the closest thing to it.
    fn nearest(&self, x: f32, y: f32) -> Option<usize> {
        let mut best = None;
        let mut bd = f32::MAX;
        for (i, r) in self.rects.iter().enumerate() {
            let dy = if y < r[1] { r[1] - y } else if y > r[3] { y - r[3] } else { 0.0 };
            let dx = if x < r[0] { r[0] - x } else if x > r[2] { x - r[2] } else { 0.0 };
            // staying on the line under the pointer matters more than the horizontal distance
            let d = dy * 3.0 + dx;
            if d < bd {
                bd = d;
                best = Some(i);
            }
        }
        best
    }

    /// The whole word around a position: the run of characters with no space in front of them, on one line.
    fn word_at(&self, i: usize) -> (usize, usize) {
        let mut a = i;
        let mut b = i;
        while a > 0 && self.line[a - 1] == self.line[i] && !self.brk[a] {
            a -= 1;
        }
        while b + 1 < self.chars.len() && self.line[b + 1] == self.line[i] && !self.brk[b + 1] {
            b += 1;
        }
        (a, b)
    }
}

/// A live text selection: the page it is on, that page in reading order, and where the drag started and now
/// ends, as positions in that order.
struct TextSel {
    d: usize,
    page: usize,
    pt: std::rc::Rc<PageText>,
    anchor: usize,
    focus: usize,
}

/// 1 = right to left letters, 2 = left to right (Latin letters and numbers, which read left to right even
/// inside Arabic), 0 = neutral (spaces and punctuation).
fn char_class(c: char) -> u8 {
    let u = c as u32;
    if matches!(u, 0x0030..=0x0039 | 0x0660..=0x0669 | 0x06F0..=0x06F9) {
        return 2;
    }
    if c.is_whitespace() {
        return 0;
    }
    if matches!(u, 0x0590..=0x05FF | 0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF) {
        return 1;
    }
    if c.is_alphanumeric() {
        return 2;
    }
    0
}

/// Put one line of the page in reading order, then hand its characters to the page text.
///
/// A PDF stores a line's characters in whatever order it drew them, and that order is not the reading order:
/// a producer that lays a line out right to left leaves the characters in drawing order, one that draws the
/// line in pieces leaves the pieces interleaved. Where the characters sit says what the reading order is, so
/// they are put left to right first, which is the same picture whichever way the file listed them, and then
/// read the way the page is written: an Arabic line is turned round, and the Latin and numeric runs inside it
/// are turned back so they still read left to right. The letters themselves are never touched, so the file's
/// own spelling and vocalisation survive to the clipboard.
fn emit_line(out: &mut PageText, line: &[(usize, [f32; 4], char)], ln: u16, hmed: f32, rtl_page: bool) {
    if line.is_empty() {
        return;
    }
    let mut seq: Vec<(char, [f32; 4])> = line.iter().map(|(_, r, c)| (*c, *r)).collect();
    // the middle of a character, not its left edge: a lam-alef, a mark or a ligature shares one box with the
    // letter it belongs to, and the middle keeps such a group in the order the file wrote it
    seq.sort_by(|a, b| {
        let (ca, cb) = ((a.1[0] + a.1[2]) * 0.5, (b.1[0] + b.1[2]) * 0.5);
        ca.partial_cmp(&cb).unwrap_or(std::cmp::Ordering::Equal)
    });
    let rtl_n = seq.iter().filter(|(c, _)| char_class(*c) == 1).count();
    // digits are not a direction: "الإيمان 5 أركان" is an Arabic line that happens to hold a number,
    // and counting the 5 as a Latin letter turned such lines round on pages with many numbers
    let ltr_n = seq.iter().filter(|(c, _)| char_class(*c) == 2 && !c.is_numeric()).count();
    let rtl = if rtl_n == 0 { false } else if ltr_n == 0 { true } else { rtl_page };
    if rtl {
        seq.reverse();
        // the Latin and numeric runs were turned round with the rest of the line; turn them back, spaces and
        // all, so "PDF 123" reads as it was written
        let mut i = 0;
        while i < seq.len() {
            if char_class(seq[i].0) == 2 {
                let mut j = i + 1;
                while j < seq.len() && matches!(char_class(seq[j].0), 0 | 2) {
                    j += 1;
                }
                let mut e = j;
                while e > i && char_class(seq[e - 1].0) != 2 {
                    e -= 1;
                }
                seq[i..e].reverse();
                i = e;
            } else {
                i += 1;
            }
        }
    }
    // a Latin "L" between Arabic letters is the kashida the producer drew to justify the line, not text
    let seq: Vec<(char, [f32; 4])> = seq
        .iter()
        .enumerate()
        .filter(|(i, (c, _))| {
            if !matches!(*c, 'L' | 'l') {
                return true;
            }
            let before = seq[..*i].iter().rev().find(|(c, _)| !c.is_whitespace()).map(|(c, _)| char_class(*c));
            let after = seq[*i + 1..].iter().find(|(c, _)| !c.is_whitespace()).map(|(c, _)| char_class(*c));
            !(before == Some(1) && after == Some(1))
        })
        .map(|(_, v)| *v)
        .collect();
    let mut prev: Option<[f32; 4]> = None;
    let mut space = false;
    for (c, r) in seq {
        if c.is_whitespace() {
            space = true;
            continue;
        }
        let hole = prev.map_or(false, |q| {
            let l = q[0].max(r[0]);
            let rr = q[2].min(r[2]);
            let gap = if l > rr { l - rr } else { 0.0 };
            gap > hmed * 0.45
        });
        out.chars.push(c);
        out.rects.push(r);
        out.line.push(ln);
        out.brk.push(space || hole);
        space = false;
        prev = Some(r);
    }
}

/// One line per row of text, top to bottom. A character belongs to the line under construction when
/// its box centre is within `tol` of the line's anchor. A haraka (and any other mark) never starts a
/// line and never moves the anchor: it sits above the letter it belongs to, so judging it like a
/// letter split a vocalised line into a line of marks and a line of letters.
fn group_lines(items: Vec<(usize, [f32; 4], char)>, tol: f32) -> Vec<Vec<(usize, [f32; 4], char)>> {
    let mut items = items;
    items.sort_by(|a, b| a.1[1].partial_cmp(&b.1[1]).unwrap_or(std::cmp::Ordering::Equal));
    let mut lines: Vec<Vec<(usize, [f32; 4], char)>> = vec![];
    let mut cur: Vec<(usize, [f32; 4], char)> = vec![];
    let mut cy = f32::MIN;
    for it in items {
        let c = (it.1[1] + it.1[3]) * 0.5;
        let mark = arabic::is_mark(it.2);
        if !cur.is_empty() && !mark && cy != f32::MIN && (c - cy).abs() > tol {
            lines.push(std::mem::take(&mut cur));
            cur.push(it);
            cy = c;
        } else {
            if cur.is_empty() && !mark {
                cy = c;
            }
            cur.push(it);
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// A page in reading order, ready to be selected and copied.
fn page_text_order(page: &PdfPage) -> PageText {
    let mut out = PageText::default();
    let Ok(text) = page.text() else { return out };
    let to = user_to_norm(page);
    let chars = text.chars();
    let mut items: Vec<(usize, [f32; 4], char)> = Vec::with_capacity(chars.len());
    for (k, ch) in chars.iter().enumerate() {
        let Some(c) = ch.unicode_char() else { continue };
        if c.is_control() {
            continue;
        }
        let Ok(bb) = ch.loose_bounds() else { continue };
        let (ax, ay) = to(bb.left().value, bb.bottom().value);
        let (bx, by) = to(bb.right().value, bb.top().value);
        let nb = [ax.min(bx), ay.min(by), ax.max(bx), ay.max(by)];
        if !nb.iter().all(|v| v.is_finite()) {
            continue;
        }
        items.push((k, nb, c));
    }
    if items.is_empty() {
        return out;
    }
    let mut hs: Vec<f32> = items.iter().map(|(_, r, _)| (r[3] - r[1]).abs()).filter(|h| *h > 0.0).collect();
    hs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let hmed = hs.get(hs.len() / 2).copied().unwrap_or(0.02).max(0.002);
    let tol = (hmed * 0.4).max(0.004);
    let lines = group_lines(items, tol);
    // an Arabic page reads from the right, which decides the lines that mix Arabic with Latin
    let mut ar = 0usize;
    let mut la = 0usize;
    for line in lines.iter() {
        for (_, _, c) in line.iter() {
            match char_class(*c) {
                1 => ar += 1,
                2 if !c.is_numeric() => la += 1,
                _ => {}
            }
        }
    }
    let rtl_page = ar >= la;
    for (ln, line) in lines.into_iter().enumerate() {
        emit_line(&mut out, &line, ln as u16, hmed, rtl_page);
    }
    out
}

/// True when two neighbouring characters report the same box, which is how a glyph that carries several letters
/// looks from the text layer.
fn has_shared_box(bx: &[Option<[f32; 4]>]) -> bool {
    let mut prev: Option<[f32; 4]> = None;
    for b in bx {
        let Some(v) = *b else { continue };
        if prev == Some(v) {
            return true;
        }
        prev = Some(v);
    }
    false
}

/// Every character's box on the page, already turned into page coordinates, so the passes that put the page
/// back together from where the characters sit do not ask pdfium for the same box three times.
fn search_page_boxes(chars: &PdfPageTextChars, to: &dyn Fn(f32, f32) -> (f32, f32)) -> Vec<Option<[f32; 4]>> {
    let mut out: Vec<Option<[f32; 4]>> = Vec::with_capacity(chars.len());
    for ch in chars.iter() {
        out.push(match ch.loose_bounds() {
            Ok(bb) => {
                let (ax, ay) = to(bb.left().value, bb.bottom().value);
                let (bx, by) = to(bb.right().value, bb.top().value);
                let nb = [ax.min(bx), ay.min(by), ax.max(bx), ay.max(by)];
                if nb.iter().all(|v| v.is_finite()) { Some(nb) } else { None }
            }
            Err(_) => None,
        });
    }
    out
}

/// Visual-order text cannot tell the pair alef+lam from a lam-alef ligature that was stored as lam, alef, and the
/// ligature may sit before or after the alef next to it. Every run made only of alefs and lams is sorted, in the text and in the
/// query, so a word matches whichever way that run was stored.
fn lam_alef_canon(v: &mut [char]) {
    let mut i = 0;
    while i < v.len() {
        if v[i] == 'ا' || v[i] == 'ل' {
            let mut j = i;
            while j < v.len() && (v[j] == 'ا' || v[j] == 'ل') { j += 1; }
            v[i..j].sort_unstable();
            i = j;
        } else { i += 1; }
    }
}

/// The folded form of every character of the page, built once so the four passes below do not fold the same
/// page again each time: `start[i]..start[i + 1]` is character `i`.
struct Fold {
    flat: Vec<char>,
    start: Vec<u32>,
}

fn fold_page(orig: &[char]) -> Fold {
    let mut flat: Vec<char> = Vec::with_capacity(orig.len() + 16);
    let mut start: Vec<u32> = Vec::with_capacity(orig.len() + 1);
    for c in orig {
        start.push(flat.len() as u32);
        arabic::fold_into(*c, &mut flat);
    }
    start.push(flat.len() as u32);
    Fold { flat, start }
}

fn search_page_ord(chars: &PdfPageTextChars, orig: &[char], fl: &Fold, qc: &[char], to: &dyn Fn(f32, f32) -> (f32, f32), vertical: bool, order: u8, bx: Option<&[Option<[f32; 4]>]>) -> Vec<(String, Vec<[f32; 4]>)> {
    let mut res = vec![];
    let bget = |k: usize| -> Option<[f32; 4]> {
        if let Some(b) = bx {
            if let Some(v) = b.get(k) {
                return *v;
            }
        }
        let ch = chars.get(k).ok()?;
        let bb = ch.loose_bounds().ok()?;
        let (ax, ay) = to(bb.left().value, bb.bottom().value);
        let (bx2, by2) = to(bb.right().value, bb.top().value);
        let nb = [ax.min(bx2), ay.min(by2), ax.max(bx2), ay.max(by2)];
        if nb.iter().all(|v| v.is_finite()) { Some(nb) } else { None }
    };
    // the order the characters are read in: as stored, every line backwards, or rebuilt from the page
    let mut seq: Vec<usize> = (0..orig.len()).collect();
    let arabic = orig.iter().any(|c| matches!(*c as u32, 0x0600..=0x06FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF));
    if order == 1 {
        if !arabic { return res; }
        let mut s0 = 0;
        for k in 0..=orig.len() {
            if k == orig.len() || orig[k] == '\n' || orig[k] == '\r' {
                seq[s0..k].reverse();
                s0 = k + 1;
            }
        }
    } else if order == 2 || order == 3 {
        if !arabic { return res; }
        let mut items: Vec<(f32, f32, usize)> = Vec::with_capacity(orig.len());
        for k in 0..chars.len().min(orig.len()) {
            let Some(nb) = bget(k) else { continue };
            let (cx, cy) = ((nb[0] + nb[2]) * 0.5, (nb[1] + nb[3]) * 0.5);
            items.push((cy, cx, k));
        }
        if items.len() * 2 < orig.len() { return res; }
        items.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut out: Vec<usize> = Vec::with_capacity(items.len());
        let mut pos: Vec<(f32, f32)> = Vec::with_capacity(items.len());
        let mut i = 0;
        while i < items.len() {
            let mut j = i;
            while j + 1 < items.len() && (items[j + 1].0 - items[i].0).abs() <= 0.012 {
                j += 1;
            }
            let mut line: Vec<(f32, f32, usize)> = items[i..=j].to_vec();
            // right to left: the character furthest right is the first one read
            line.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            out.extend(line.iter().map(|t| t.2));
            pos.extend(line.iter().map(|t| (t.1, t.0)));
            i = j + 1;
        }
        if order == 3 {
            // one glyph, several letters: they share one box, and the file lists them the way they are drawn
            let mut i = 0;
            while i < out.len() {
                let mut j = i + 1;
                while j < out.len() && pos[j] == pos[i] {
                    j += 1;
                }
                if j - i > 1 {
                    out[i..j].reverse();
                }
                i = j;
            }
        }
        seq = out;
    }
    let mut folded: Vec<char> = Vec::with_capacity(orig.len() + 16);
    let mut map: Vec<usize> = Vec::with_capacity(orig.len() + 16);
    for &k in &seq {
        let a = *fl.start.get(k).unwrap_or(&0) as usize;
        let b = *fl.start.get(k + 1).unwrap_or(&0) as usize;
        for j in a..b {
            folded.push(fl.flat[j]);
            map.push(k);
        }
    }
    // Sort the alef and lam runs inside each word (never across a word break, or two words would merge into
    // one), then drop the whitespace so a word broken by a stray space still matches. Every key character
    // remembers the page character it came from.
    let mut key: Vec<char> = Vec::with_capacity(folded.len());
    let mut kmap: Vec<usize> = Vec::with_capacity(folded.len());
    // whitespace dropped before each key character: one stray space may sit inside a word, two mean a
    // real word break and must not be jumped
    let mut gaps: Vec<u8> = Vec::with_capacity(folded.len());
    let mut seg_start = 0usize;
    let mut pending: u8 = 0;
    for i in 0..=folded.len() {
        if i == folded.len() || folded[i].is_whitespace() {
            if i > seg_start {
                let mut seg: Vec<char> = folded[seg_start..i].to_vec();
                lam_alef_canon(&mut seg);
                for (n, ch) in seg.iter().enumerate() {
                    key.push(*ch);
                    gaps.push(if n == 0 { pending } else { 0 });
                }
                kmap.extend(map[seg_start..i].iter().copied());
                pending = 0;
            }
            if i < folded.len() { pending = 1; }
            seg_start = i + 1;
        }
    }
    let mut q: Vec<char> = Vec::with_capacity(qc.len());
    for part in qc.split(|c: &char| c.is_whitespace()) {
        let mut seg: Vec<char> = part.to_vec();
        lam_alef_canon(&mut seg);
        q.extend(seg);
    }
    let qc = &q[..];

    let mut from = 0usize;
    while let Some(p) = char_find(&key, qc, from) {
        from = p + qc.len();
        let skipped: u32 = gaps[p + 1..p + qc.len()].iter().map(|&g| g as u32).sum();
        if skipped > 1 {
            from = p + 1;
            continue;
        }
        let ms = &kmap[p..p + qc.len()];
        let (k0, k1) = (*ms.iter().min().unwrap_or(&0), *ms.iter().max().unwrap_or(&0));
        if order == 1 && k1 - k0 > qc.len() * 3 + 8 { continue; } // a match across two lines is not a word
        let mut rects: Vec<[f32; 4]> = vec![];
        let mut cur: Option<[f32; 4]> = None; // x0, y0, x1, y1 normalized, y down
        let mut mchars: Vec<usize> = ms.to_vec();
        mchars.sort_unstable();
        mchars.dedup();
        for k in mchars {
            if k >= orig.len() || orig[k].is_whitespace() || orig[k].is_control() { continue; }
            // corners through the page transform: honours /Rotate and the crop box origin
            let Some(nb) = bget(k) else { continue };
            match cur.as_mut() {
                Some(w) => {
                    let same = if vertical {
                        let wd = (w[2] - w[0]).max(nb[2] - nb[0]).max(1e-4);
                        (((nb[0] + nb[2]) - (w[0] + w[2])) / 2.0).abs() < wd * 0.5
                    } else {
                        let h = (w[3] - w[1]).max(nb[3] - nb[1]).max(1e-4);
                        (((nb[1] + nb[3]) - (w[1] + w[3])) / 2.0).abs() < h * 0.5
                    };
                    if same {
                        w[0] = w[0].min(nb[0]); w[1] = w[1].min(nb[1]); w[2] = w[2].max(nb[2]); w[3] = w[3].max(nb[3]);
                    } else {
                        rects.push(*w);
                        *w = nb;
                    }
                }
                None => cur = Some(nb),
            }
        }
        if let Some(w) = cur { rects.push(w); }
        let rects: Vec<[f32; 4]> = rects.into_iter().map(|w| [w[0].clamp(0.0, 1.0), w[1].clamp(0.0, 1.0), w[2].clamp(0.0, 1.0), w[3].clamp(0.0, 1.0)]).filter(|w| w[2] > w[0] && w[3] > w[1]).collect();
        if rects.is_empty() {
            continue;
        }
        let a = k0.saturating_sub(24);
        let e = (k1 + 25).min(orig.len());
        let snippet: String = if order == 1 { orig[a..e].iter().rev().collect::<String>() } else { orig[a..e].iter().collect::<String>() }.replace(['\r', '\n'], " ");
        res.push((snippet, rects));
    }
    res
}

/// First page of the previous/next row (one page, or two facing pages; page 1 alone with the cover option).
fn step_page(cur: usize, n: usize, two: bool, cover: bool, next: bool) -> usize {
    if !two { return if next { (cur + 1).min(n.saturating_sub(1)) } else { cur.saturating_sub(1) }; }
    let mut firsts = vec![];
    let mut i = 0;
    if cover && n > 0 { firsts.push(0); i = 1; }
    while i < n { firsts.push(i); i += 2; }
    let r = firsts.iter().rposition(|f| *f <= cur).unwrap_or(0);
    let r = if next { (r + 1).min(firsts.len().saturating_sub(1)) } else { r.saturating_sub(1) };
    firsts.get(r).copied().unwrap_or(0)
}

fn char_find(hay: &[char], needle: &[char], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() || from + needle.len() > hay.len() {
        return None;
    }
    (from..=hay.len() - needle.len()).find(|&i| hay[i..i + needle.len()] == *needle)
}

#[derive(Clone, Copy)]
struct Hd {
    kind: u8,
    tgt: u8,
    page: usize,
    idx: usize,
    anchor: Pos2,
    last: Pos2,
}

#[derive(Clone)]
struct Placed {
    rot: f32,
    scale: f32,
    page: usize,
    pos: Pos2, // page-relative centre
    idx: usize,
}

#[derive(Clone)]
struct Sig {
    ar: f32,           // width / height
    base: [u8; 3],
    wrel: f32,         // stroke width relative to the signature height
    strokes: Vec<Vec<(f32, f32)>>, // points in 0..1 of the bounding box
}

fn sig_file() -> PathBuf {
    settings_file().with_file_name("signatures.txt")
}

fn load_sigs() -> Vec<Sig> {
    let Ok(t) = std::fs::read_to_string(sig_file()) else { return vec![] };
    let mut out: Vec<Sig> = vec![];
    for l in t.lines() {
        let mut it = l.split_whitespace();
        match it.next() {
            Some("S") => {
                // a hand-edited or damaged file can hold "nan" and "inf", which parse as f32 and then poison
                // every coordinate they touch; they are not numbers a signature can have
                let v: Vec<f32> = it.filter_map(|x| x.parse::<f32>().ok()).filter(|x| x.is_finite()).collect();
                if v.len() >= 5 {
                    out.push(Sig { ar: v[0].clamp(0.05, 50.0), base: [v[1] as u8, v[2] as u8, v[3] as u8], wrel: v[4].clamp(0.002, 0.2), strokes: vec![] });
                }
            }
            Some("P") => {
                if let Some(s) = out.last_mut() {
                    let pts: Vec<(f32, f32)> = it.filter_map(|p| p.split_once(',').and_then(|(a, b)| Some((a.parse::<f32>().ok()?, b.parse::<f32>().ok()?)))).filter(|(x, y)| x.is_finite() && y.is_finite()).collect();
                    if pts.len() >= 2 {
                        s.strokes.push(pts);
                    }
                }
            }
            _ => {}
        }
    }
    out.retain(|s| !s.strokes.is_empty());
    out
}

fn save_sigs(v: &[Sig]) {
    let mut t = String::new();
    for s in v {
        t.push_str(&format!("S {:.4} {} {} {} {:.5}\n", s.ar, s.base[0], s.base[1], s.base[2], s.wrel));
        for st in &s.strokes {
            t.push('P');
            for (x, y) in st {
                t.push_str(&format!(" {:.4},{:.4}", x, y));
            }
            t.push('\n');
        }
    }
    let f = sig_file();
    if let Some(p) = f.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let _ = write_atomic(&f, t.as_bytes());
}

fn sig_from_strokes(px: Vec<Vec<(f32, f32)>>, thick: f32, base: [u8; 3]) -> Option<Sig> {
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for s in &px {
        for (x, y) in s {
            x0 = x0.min(*x);
            y0 = y0.min(*y);
            x1 = x1.max(*x);
            y1 = y1.max(*y);
        }
    }
    if !(x1 > x0 || y1 > y0) {
        return None;
    }
    let (bw, bh) = ((x1 - x0).max(6.0), (y1 - y0).max(6.0));
    let strokes: Vec<Vec<(f32, f32)>> = px.iter().map(|s| s.iter().map(|(x, y)| (((x - x0) / bw).clamp(0.0, 1.0), ((y - y0) / bh).clamp(0.0, 1.0))).collect()).collect();
    if strokes.len() > 400 {
        return None;
    }
    Some(Sig { ar: bw / bh, base, wrel: (thick / bh).clamp(0.004, 0.15), strokes })
}

/// Handwriting-style fonts found on this PC (Windows) plus the built-in Arabic face.
fn sig_font_list() -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<(String, Vec<u8>)> = vec![];
    let mut dirs: Vec<PathBuf> = vec![];
    if let Ok(w) = std::env::var("WINDIR") {
        dirs.push(PathBuf::from(w).join("Fonts"));
    }
    dirs.push(PathBuf::from("C:\\Windows\\Fonts"));
    let cands = [("Segoe Script", "segoesc.ttf"), ("Ink Free", "Inkfree.ttf"), ("Segoe Print", "segoepr.ttf"), ("Lucida Handwriting", "LHANDW.TTF"), ("Brush Script", "BRUSHSCI.TTF"), ("Freestyle Script", "FREESCPT.TTF"), ("Mistral", "MISTRAL.TTF")];
    for (n, f) in cands {
        for d in &dirs {
            if let Ok(b) = std::fs::read(d.join(f)) {
                v.push((n.to_string(), b));
                break;
            }
        }
    }
    if let Ok(p) = std::env::var("BACA_SIG_FONT") {
        if let Ok(b) = std::fs::read(p) {
            v.push(("Test font".to_string(), b));
        }
    }
    let fonts = egui::FontDefinitions::default();
    if let Some(d) = fonts.font_data.get("Ubuntu-Light").or_else(|| fonts.font_data.values().next()) {
        v.push(("Default".to_string(), d.font.to_vec()));
    }
    v.push(("Naskh (Arabic)".to_string(), NASKH.to_vec()));
    v
}

fn sig_from_image(path: &std::path::Path, base: [u8; 3]) -> Result<Sig, String> {
    let img = image::open(path).map_err(|e| format!("{e}"))?;
    let mut rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mx = w.max(h) as f32;
    if mx > 700.0 {
        let k = 700.0 / mx;
        rgba = image::imageops::resize(&rgba, ((w as f32 * k) as u32).max(1), ((h as f32 * k) as u32).max(1), image::imageops::FilterType::Triangle);
    }
    let (w, h) = rgba.dimensions();
    let bits = sigtrace::image_bits(rgba.as_raw(), w as usize, h as usize);
    let (st, thick) = sigtrace::strokes(&bits);
    sig_from_strokes(st, thick, base).ok_or_else(|| "empty".to_string())
}

#[derive(Clone)]
struct Extra {
    page: usize,
    pos: Pos2,
    b: Pos2, // kind 0: box size (page-relative), kind 1: end point, kind 2: unused
    kind: u8, // 0 text, 1 measure, 2 stamp
    text: String,
    color: Color32,
    size: f32, // kind 0: font size, kind 2: stamp scale (<=0 means 1)
    idx: usize,
    fam: usize,
    border: Option<Color32>,
    bg: Option<Color32>,
    bw: f32,
    alpha: u8,
    dash: u8,
    ls: u8,
    le: u8,
}

/// A text-markup annotation on a selection: kind 0 = highlight, 1 = underline, 2 = strikethrough.
/// One quad per line of the page, page-relative (left, top, right, bottom).
#[derive(Clone)]
struct Markup {
    kind: u8,
    base: [u8; 3],
    quads: Vec<[f32; 4]>,
}

/// Do two page-relative quads cover much of the same text? Used to tell whether the current selection already
/// carries a style, so the same button removes it.
fn quad_overlap(a: &[f32; 4], b: &[f32; 4]) -> bool {
    let w = (a[2].min(b[2]) - a[0].max(b[0])).max(0.0);
    let h = (a[3].min(b[3]) - a[1].max(b[1])).max(0.0);
    let inter = w * h;
    let area = |q: &[f32; 4]| ((q[2] - q[0]) * (q[3] - q[1])).max(1e-9);
    inter > area(a).min(area(b)) * 0.35
}

#[derive(Clone)]
struct Note {
    size: u8,
    alpha: u8,
    page: usize,
    pos: Pos2, // page-relative
    color: Color32,
    text: String,
}

struct Doc {
    path: PathBuf,
    dir: Option<bool>,
    dir_asked: bool,
    zoom_init: bool,
    notes: Vec<Note>,
    file_comments: Vec<(usize, String)>,
    title: String,
    pdf: PdfDocument<'static>,
    uid: u64,
    src: Arc<Src>,
    sizes: Vec<(f32, f32)>,
    // ink[page] = strokes, each stroke in page-relative 0..1 coordinates
    ink: Vec<Vec<Ink>>,
    /// text-markup annotations (highlight, underline, strikethrough), one list per page
    marks: Vec<Vec<Markup>>,
    mark_undo: Vec<Vec<Vec<Markup>>>,
    mark_redo: Vec<Vec<Vec<Markup>>>,
    /// the file carries real text somewhere: decides whether the text tools are offered at all
    has_text: bool,
    redo: Vec<(usize, Ink)>,
    ex_undo: Vec<Vec<Extra>>,
    ex_redo: Vec<Vec<Extra>>,
    last_op: u8, // 0 unknown, 1 ink, 2 extras
    saved_sig: u64, // content signature at open / last save, for the unsaved-changes prompt
    org_ops: u32, // id of the current page-organizer state (0 = as opened); undoing back to the saved id is clean
    org_written: u32, // id of the page state that is in the file on disk
    pend: bool, // the page organizer holds pending page changes (applied to a copy when saving)
    org_seq: u32,
    org_undo: Vec<OrgSnap>,
    org_redo: Vec<OrgSnap>,
    info: Option<[String; 5]>, // pending Title/Author/Subject/Keywords, written with the next save
    stickers: Vec<Placed>,
    extras: Vec<Extra>,
    scroll: f32,
    jump: Option<usize>,
    /// where on the page a jump should land, as a fraction of the page height (0 = top); set by a search hit
    jump_y: Option<f32>,
    /// the file's own outline, read once
    outline: Vec<OutlineNode>,
    outline_done: bool,
    /// link annotations per page, read once
    links: HashMap<usize, Vec<PageLink>>,
    current: usize,
}

/// Where a click in a panel wants the view to land, so the spot can be framed for a moment.
#[derive(Clone, Copy)]
enum Reveal {
    /// a note marker: the frame is built once its on-screen size is known
    Note(usize, usize),
    /// a rectangle in page-relative 0..1 coordinates (x0, y0, x1, y1)
    Rect(usize, [f32; 4]),
}

struct App {
    pdfium: Result<&'static Pdfium, String>,
    docs: Vec<Doc>,
    active: Option<usize>, // None = home
    zoom: f32,
    last_zoom: f64,
    settings_open: bool,
    tex: HashMap<(usize, usize, u32), egui::TextureHandle>,
    queue: Option<Queue>,
    inflight: Option<Inflight>,
    results: Option<mpsc::Receiver<Res>>,
    wanted: Vec<Job>,
    /// Files waiting to be read, whether a worker is reading one now, and the pipe it answers on.
    open_q: std::collections::VecDeque<PathBuf>,
    open_busy: bool,
    open_tx: mpsc::Sender<Result<(Doc, u64), (PathBuf, String)>>,
    open_rx: mpsc::Receiver<Result<(Doc, u64), (PathBuf, String)>>,
    thumbs: HashMap<(usize, usize), egui::TextureHandle>,
    tool: Tool,
    popup: bool,
    popup_pinned: bool,
    er_snap: bool,
    er_part: bool,
    er_size: f32,
    hl_color: Color32,
    hl_w: f32,
    hl_w_touched: bool,
    emoji_on: bool,
    def_notify: bool,
    scroll_cont: bool,
    keep_tool: bool,
    tool_sticky: bool,
    /// the top annotation toolbar is collapsed; the "Comment tools" button brings it back
    annot_hidden: bool,
    /// the comment toolbar starts open on every document, unless the setting says otherwise
    annot_open: bool,
    align_auto: bool,
    snap_off: Vec2,
    info_extra: Vec<(String, String)>,
    doc_dirs: Vec<(String, bool)>,
    doc_zooms: Vec<(String, f32)>,
    view_zoom: u8,
    always_scale: bool,
    res_mode: u8,
    res_txt: String,
    res_dpi: f32,
    view_two: bool,
    cover_pg: bool,
    rc_wait: bool,
    rc_clean: std::sync::Arc<std::sync::Mutex<Option<Vec<PathBuf>>>>,
    def_dismissed: bool,
    def_focus: bool,
    def_hint: bool,
    emoji_font: Option<Option<Arc<Vec<u8>>>>,
    /// native window handle, for the Windows print dialog (0 until the window exists)
    hwnd: isize,
    emoji_rgba: HashMap<usize, Option<Arc<Vec<u8>>>>,
    emoji_tex: HashMap<usize, Option<egui::TextureHandle>>,
    emoji_q: String,
    hl_opacity: f32,
    pen_smooth: f32,
    hl_smooth: f32,
    hl_tex: HashMap<(usize, usize), (u64, egui::TextureHandle)>,
    save_dlg: Option<usize>,
    close_dlg: Option<(u64, bool)>, // (doc uid, quitting the app)
    close_ask: u8,                  // 0 = not asked, 1 = "close all tabs?" is on screen, 2 = answered for this close
    home_ctx: Option<(PathBuf, Pos2)>,
    home_ren: Option<(PathBuf, String, bool)>,
    home_info: Option<(PathBuf, [String; 5], bool)>,
    after_save: Option<(u64, bool)>,
    cpu_pg: HashMap<(usize, usize, u32), Arc<egui::ColorImage>>,
    pen_color: Color32,
    pen_w: f32,
    pen_opacity: f32,
    pen_tip: usize,
    note_color: Color32,
    recents: Vec<Recent>,
    home_tab: usize,
    home_old_first: bool,
    home_list: bool,
    home_search: bool,
    home_q: String,
    page_edit: Option<String>,
    page_focus: bool,
    set_tab: usize,
    set_opts: [bool; 5],
    /// «طباعة التعليقات والتظليل»: draw the annotations onto the pages before printing them.
    print_annots: bool,
    /// «واجهة الطباعة»: 0 = the modern window, 1 = the classic one. Applies to the next print.
    print_ui: u8,
    /// The annotated copy handed to the print window. It is kept here because the window holds a pointer to it.
    print_keep: Option<PdfDocument<'static>>,
    set_tog: [bool; 3],
    author: String,
    covers: HashMap<PathBuf, egui::TextureHandle>,
    shape_kind: ShapeKind,
    shape_border: Color32,
    shape_fill: Option<Color32>,
    shape_w: f32,
    shape_opacity: f32,
    shape_dash: u8,
    sticker_sel: usize,
    text_color: Color32,
    text_size: f32,
    text_fam: usize,
    text_border: Option<Color32>,
    text_bg: Option<Color32>,
    text_bw: f32,
    text_opacity: f32,
    text_dash: u8,
    tb_edit: Option<usize>,
    tb_focus: bool,
    tb_caret: usize,
    tb_scr: Option<(Pos2, f32, Rect)>, // (screen pos, page-to-screen scale, page rect)
    stamp_sel: usize,
    meas_drag: Option<(usize, Pos2, Pos2)>,
    meas_unit: u8,
    meas_color: Color32,
    mark_col: Color32,             // colour new underlines and strikethroughs are drawn in
    meas_fill: Option<Color32>,
    meas_w: f32,
    meas_opacity: f32,
    meas_dash: u8,
    meas_ls: u8,
    meas_le: u8,
    meas_loaded: Option<usize>,
    sigs: Vec<Sig>,
    sig_sel: usize,
    sig_dlg: bool,
    sig_tab: u8,
    sig_draw: Vec<Vec<Pos2>>,
    sig_col: Color32,
    sig_wpx: f32,
    sig_text: String,
    sig_font: usize,
    sig_fonts: Option<Vec<(String, Vec<u8>)>>,
    sig_prev: Option<Sig>,
    sig_key: String,
    sig_img: Option<PathBuf>,
    sig_msg: String,
    sign_color: Color32,
    shape_drag: Option<(usize, Pos2, Pos2)>,
    editing: Option<(usize, usize)>,
    status: String,
    copy_toast_t: Option<f64>,
    /// the outline row the user last clicked, highlighted in the panel
    outline_sel: Option<usize>,
    /// the document whose print summary is open, plus the fields of that summary
    side: Side,
    organizer: bool,
    org_plan: Vec<Plan>,
    org_plan_uid: u64,
    org_st_undo: Vec<Vec<Plan>>,
    org_st_redo: Vec<Vec<Plan>>,
    org_ext: Vec<ExtDoc>,
    org_ext_thumbs: HashMap<(usize, usize), egui::TextureHandle>,
    org_ins_rx: Option<mpsc::Receiver<InsRes>>,
    org_ins_dlg: Option<InsDlg>,
    org_dlg_rx: Option<mpsc::Receiver<DlgMsg>>,
    org_ins_opts: Option<(bool, usize, usize)>,
    org_stash: HashMap<u64, Stage>,
    org_base: OrgBase,
    thumb_focus: usize,
    org_cancel_ask: bool,
    org_sel: Vec<bool>,
    search_q: String,
    bm_q: String,
    bm_base: Vec<BmItem>,
    bm_sel: Option<BmKey>,
    bm_pins: Vec<BmKey>,
    cm_q: String,
    search_hits: Vec<Hit>,
    /// the live text selection, if the text tool has one
    tsel: Option<TextSel>,
    search_doc: Option<usize>,
    search_job: Option<SearchJob>,
    search_msg: String,
    bm: Vec<(String, Option<usize>, usize)>,
    bm_doc: Option<usize>,
    note_anchor: Pos2,
    menu_note: Option<(usize, usize)>,
    menu_sub: u8,
    menu_rect: Rect,
    menu_anchor: Rect,
    sel_ink: Option<(usize, usize)>,
    sel_stk: Option<usize>,
    sel_ex: Option<usize>,
    mv: Option<(u8, usize, usize)>,
    hd: Option<Hd>,
    sel_bb: Rect,
    nudge: Vec2,
    stk_rect: Rect,
    ink_rect: Rect,
    ink_menu_rect: Rect,
    ink_sub: u8,
    drawing: Option<(usize, Vec<Pos2>)>,
    hl_cache: HashMap<(u64, usize), Vec<(f32, f32, f32, f32)>>,
    /// the comments panel filter: 0 everything, 1 notes, 2 highlights
    cm_filter: usize,
    /// page text kept for the comments panel, so listing highlights does not re-read the file
    hl_txt: HashMap<(u64, usize), std::rc::Rc<PageText>>,
    /// the spot a panel click asked to show, and when it was asked for: it is framed and fades on its own
    reveal: Option<(Reveal, f64)>,
    error: Option<String>,
    maximized: bool,
}


/// Pulls annotations made by other programs out of the PDF and turns them into the app's own editable
/// objects. Returns (notes, ink strokes per page, text boxes, number imported by kind text). The imported
/// annotations are removed from the in-memory PDF so they are not drawn twice.
#[derive(Clone, Default)]
struct DiskAnn { ca: Option<f32>, sub: String, c: Option<[u8; 3]>, ic: Option<[u8; 3]>, contents: Option<String> }

fn pdf_text_dec(b: &[u8]) -> String {
    if b.len() >= 2 && b[0] == 0xFE && b[1] == 0xFF {
        let u: Vec<u16> = b[2..].chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&u);
    }
    if b.len() >= 2 && b[0] == 0xFF && b[1] == 0xFE {
        let u: Vec<u16> = b[2..].chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&u);
    }
    if b.len() >= 3 && b[0] == 0xEF && b[1] == 0xBB && b[2] == 0xBF {
        return String::from_utf8_lossy(&b[3..]).to_string();
    }
    if b.iter().any(|&x| x >= 0x80) {
        if let Ok(t) = std::str::from_utf8(b) { return t.to_string(); }
    }
    b.iter().map(|&x| pdfinc::pdfdoc_char(x)).collect()
}

fn disk_annots(data: &Arc<Vec<u8>>) -> Vec<Vec<DiskAnn>> {
    use pdfinc::Obj;
    let Ok(pdf) = pdfinc::Pdf::open(data.clone()) else { return vec![] };
    let rgb = |o: Option<&Obj>| -> Option<[u8; 3]> {
        let a = o?.arr()?;
        let v: Vec<f64> = a.iter().filter_map(|x| x.num()).collect();
        let q = |x: f64| (x.clamp(0.0, 1.0) * 255.0).round() as u8;
        match v.len() {
            1 => Some([q(v[0]); 3]),
            3 => Some([q(v[0]), q(v[1]), q(v[2])]),
            4 => Some([q((1.0 - v[0]) * (1.0 - v[3])), q((1.0 - v[1]) * (1.0 - v[3])), q((1.0 - v[2]) * (1.0 - v[3]))]),
            _ => None,
        }
    };
    let mut out = vec![];
    for pn in pdf.pages() {
        let mut list = vec![];
        if let Some(pg) = pdf.get(pn) {
            if let Some(an) = pg.get("Annots").and_then(|a| pdf.resolve(a)) {
                for e in an.arr().cloned().unwrap_or_default() {
                    let d = pdf.resolve(&e).unwrap_or(Obj::Null);
                    let sub = d.get("Subtype").and_then(|x| x.name()).unwrap_or("").to_string();
                    let contents = match d.get("Contents").and_then(|x| pdf.resolve(x)) { Some(Obj::Str(b)) => Some(pdf_text_dec(&b)), _ => None };
                    let c = rgb(d.get("C").and_then(|x| pdf.resolve(x)).as_ref());
                    let ic = rgb(d.get("IC").and_then(|x| pdf.resolve(x)).as_ref());
                    let ca = d.get("CA").and_then(|x| pdf.resolve(x)).and_then(|x| x.num()).map(|v| v as f32);
                    list.push(DiskAnn { ca, sub, c, ic, contents });
                }
            }
        }
        out.push(list);
    }
    out
}

fn pdfium_sub(t: PdfPageAnnotationType) -> &'static str {
    match t {
        PdfPageAnnotationType::Text => "Text",
        PdfPageAnnotationType::Highlight => "Highlight",
        PdfPageAnnotationType::Underline => "Underline",
        PdfPageAnnotationType::Squiggly => "Squiggly",
        PdfPageAnnotationType::Strikeout => "StrikeOut",
        PdfPageAnnotationType::Ink => "Ink",
        PdfPageAnnotationType::Polygon => "Polygon",
        PdfPageAnnotationType::Line => "Line",
        PdfPageAnnotationType::FreeText => "FreeText",
        PdfPageAnnotationType::Square => "Square",
        PdfPageAnnotationType::Circle => "Circle",
        PdfPageAnnotationType::Stamp => "Stamp",
        _ => "?",
    }
}

static EMOJI_IMP: std::sync::Mutex<Vec<(usize, Pos2, f32, f32, usize)>> = std::sync::Mutex::new(Vec::new());

/// Does this document carry real text anywhere? Read once per document, with a small time budget: an
/// image-only file then never offers the text tools, and a very large file never stalls the open.
fn doc_has_text(pdf: &PdfDocument<'static>) -> bool {
    let t0 = std::time::Instant::now();
    for i in 0..pdf.pages().len() {
        if let Ok(pg) = pdf.pages().get(i) {
            if let Ok(t) = pg.text() {
                if !t.all().trim().is_empty() { return true; }
            }
        }
        if t0.elapsed().as_millis() > 200 { return true; }
    }
    false
}

fn import_annots(pdf: &PdfDocument<'static>, disk: &[Vec<DiskAnn>]) -> (Vec<Note>, Vec<Vec<Ink>>, Vec<Extra>, Vec<Vec<Markup>>, [usize; 5]) {
    let n = pdf.pages().len() as usize;
    let mut notes = vec![];
    let mut ink: Vec<Vec<Ink>> = vec![vec![]; n];
    let mut marks: Vec<Vec<Markup>> = vec![vec![]; n];
    let mut extras = vec![];
    let mut cnt = [0usize; 5];
    // notes, markup (highlight/underline/strike), ink, text boxes, shapes
    for pi in 0..n {
        let Ok(mut page) = pdf.pages().get(pi as i32) else { continue };
        let (pw, ph) = (page.width().value.max(1.0), page.height().value.max(1.0));
        let mut del: Vec<usize> = vec![];
        // annotation coordinates are in default user space; convert to displayed points (y up) for /Rotate and CropBox
        let rot = page.rotation().map(|r| r.as_degrees() as i32).unwrap_or(0).rem_euclid(360);
        let (bx0, by0) = page.boundaries().bounding().map(|r| (r.bounds.left().value, r.bounds.bottom().value)).unwrap_or((0.0, 0.0));
        let (bwu, bhu) = if rot == 90 || rot == 270 { (ph, pw) } else { (pw, ph) };
        let dp = move |ux: f32, uy: f32| -> (f32, f32) {
            let (ax, ay) = (ux - bx0, uy - by0);
            let (nx, ny) = match rot {
                90 => (ay / bhu, ax / bwu),
                180 => (1.0 - ax / bwu, ay / bhu),
                270 => (1.0 - ay / bhu, 1.0 - ax / bwu),
                _ => (ax / bwu, 1.0 - ay / bhu),
            };
            (nx * pw, (1.0 - ny) * ph)
        };
        let col = |c: Option<PdfColor>, def: [u8; 3]| -> (Color32, [u8; 3]) {
            match c {
                Some(c) => (Color32::from_rgb(c.red(), c.green(), c.blue()), [c.red(), c.green(), c.blue()]),
                None => (Color32::from_rgb(def[0], def[1], def[2]), def),
            }
        };
        fn objcol(a: &PdfPageAnnotation, stroke: bool) -> Option<PdfColor> {
            for o in a.objects().iter() {
                let c = if stroke { o.stroke_color().ok() } else { o.fill_color().ok() };
                if let Some(c) = c {
                    if c.alpha() > 0 { return Some(c); }
                }
            }
            None
        }
        let cnt_a = page.annotations().len() as usize;
        for ai in 0..cnt_a {
            let Ok(a) = page.annotations().get(ai) else { continue };
            let Ok(b) = a.bounds() else { continue };
            let (c1, c2) = (dp(b.left().value, b.bottom().value), dp(b.right().value, b.top().value));
            let (l, r, t, bt) = (c1.0.min(c2.0), c1.0.max(c2.0), c1.1.max(c2.1), c1.1.min(c2.1));
            let da: Option<&DiskAnn> = disk.get(pi).and_then(|l| l.get(ai)).filter(|d| d.sub == pdfium_sub(a.annotation_type()));
            let dcol = |ic: bool| -> Option<PdfColor> { da.and_then(|d| if ic { d.ic } else { d.c }).map(|c| PdfColor::new(c[0], c[1], c[2], 255)) };
            let text = da.and_then(|d| d.contents.clone()).filter(|t| !t.is_empty()).unwrap_or_else(|| a.contents().unwrap_or_default());
            let ca8: u8 = da.and_then(|d| d.ca).map(|v| (v.clamp(0.05, 1.0) * 255.0).round() as u8).unwrap_or(255);
            let wa = |c: Color32| Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), ca8);
            match a.annotation_type() {
                PdfPageAnnotationType::Text => {
                    let (c, _) = col(dcol(false).or_else(|| objcol(&a, false)).or_else(|| objcol(&a, true)), [255, 205, 60]);
                    notes.push(Note { size: 0, alpha: 255, page: pi, pos: Pos2::new((l / pw).clamp(0.0, 0.97), (1.0 - t / ph).clamp(0.0, 0.97)), color: c, text });
                    cnt[0] += 1;
                    del.push(ai);
                }
                PdfPageAnnotationType::Highlight | PdfPageAnnotationType::Underline | PdfPageAnnotationType::Squiggly | PdfPageAnnotationType::Strikeout => {
                    let ty = a.annotation_type();
                    let (c, base) = col(dcol(false).or_else(|| objcol(&a, ty != PdfPageAnnotationType::Highlight)).or_else(|| objcol(&a, false)), if ty == PdfPageAnnotationType::Highlight { [255, 235, 59] } else { [220, 40, 40] });
                            let mut quads = vec![];
                    for q in a.attachment_points().iter() {
                        let (c1, c2) = (dp(q.left().value, q.bottom().value), dp(q.right().value, q.top().value));
                        quads.push((c1.0.min(c2.0), c1.0.max(c2.0), c1.1.max(c2.1), c1.1.min(c2.1)));
                    }
                    if quads.is_empty() {
                        quads.push((l, r, t, bt));
                    }
                    let mk = match ty { PdfPageAnnotationType::Underline => 1u8, PdfPageAnnotationType::Strikeout => 2u8, _ => 0 };
                    let mut mq: Vec<[f32; 4]> = vec![];
                    for (ql, qr, qt, qb) in quads {
                        if mk > 0 {
                            // kept as a text-markup annotation so it is written back as one
                            mq.push([ql / pw, qt / ph, qr / pw, qb / ph]);
                            continue;
                        }
                        let h = (qt - qb).max(1.0);
                        let x = |v: f32| v / pw;
                        let y = |v: f32| 1.0 - v / ph;
                        let (pts, w, hl, color) = match ty {
                            PdfPageAnnotationType::Highlight => (vec![Pos2::new(x(ql), y((qt + qb) / 2.0)), Pos2::new(x(qr), y((qt + qb) / 2.0))], h / 0.75, true, Color32::from_rgba_unmultiplied(base[0], base[1], base[2], da.and_then(|d| d.ca).map_or(110, |v| (v.clamp(0.1, 1.0) * 255.0) as u8))),
                            PdfPageAnnotationType::Strikeout => (vec![Pos2::new(x(ql), y((qt + qb) / 2.0)), Pos2::new(x(qr), y((qt + qb) / 2.0))], 1.6, false, c),
                            _ => (vec![Pos2::new(x(ql), y(qb + h * 0.05)), Pos2::new(x(qr), y(qb + h * 0.05))], 1.6, false, c),
                        };
                        ink[pi].push(Ink { color, base, w, pts: pts.clone(), fill: None, dash: 0, hl, raw: pts, smooth: 0.0 });
                    }
                    if !mq.is_empty() {
                        marks[pi].push(Markup { kind: mk, base, quads: mq });
                    }
                    cnt[1] += 1;
                    del.push(ai);
                }
                PdfPageAnnotationType::Ink | PdfPageAnnotationType::Line | PdfPageAnnotationType::Polygon => {
                    let is_poly = a.annotation_type() == PdfPageAnnotationType::Polygon;
                    let (c, base) = col(dcol(false).or_else(|| objcol(&a, true)), [20, 20, 20]);
                    let c = wa(c);
                    let pfill = if is_poly { da.and_then(|d| d.ic).map(|ic| Color32::from_rgba_unmultiplied(ic[0], ic[1], ic[2], ca8)) } else { None };
                    let mut got = false;
                    for o in a.objects().iter() {
                        if let Some(po) = o.as_path_object() {
                            let segs = match o.matrix() { Ok(m) => po.segments().transform(m), Err(_) => po.segments().raw() };
                            let mut pts: Vec<Pos2> = vec![];
                            for sg in segs.iter() {
                                let (qx, qy) = dp(sg.x().value, sg.y().value);
                                pts.push(Pos2::new(qx / pw, 1.0 - qy / ph));
                            }
                            if is_poly && pts.len() >= 3 {
                                if (pts[0] - pts[pts.len() - 1]).length() > 1e-5 { let f0 = pts[0]; pts.push(f0); }
                                ink[pi].push(Ink { color: c, base, w: 2.0, pts, fill: pfill, dash: 0, hl: false, raw: vec![], smooth: 0.0 });
                                got = true;
                            } else if pts.len() >= 2 && !is_poly {
                                ink[pi].push(Ink { color: c, base, w: 2.5, pts: pts.clone(), fill: None, dash: 0, hl: false, raw: pts, smooth: 0.0 });
                                got = true;
                            }
                        }
                    }
                    if got {
                        cnt[2] += 1;
                        del.push(ai);
                    }
                }
                PdfPageAnnotationType::FreeText => {
                    let (c, _) = col(None, [0, 0, 0]);
                    let (bgc, _) = col(None, [255, 255, 255]);
                    let _ = bgc;
                    extras.push(Extra { page: pi, pos: Pos2::new((l + TB_PAD) / pw, 1.0 - (t - TB_PAD) / ph), b: Pos2::new((r - l) / pw, (t - bt) / ph), kind: 0, text, color: if c == Color32::WHITE { Color32::BLACK } else { c }, size: 14.0, idx: 0, fam: 0, border: None, bg: None, bw: 1.0, alpha: 255, dash: 0, ls: 0, le: 0 });
                    cnt[3] += 1;
                    del.push(ai);
                }
                PdfPageAnnotationType::Stamp if a.name().map_or(false, |n| n.starts_with("baca-emoji")) => {
                    let nm = a.name().unwrap_or_default();
                    let parts: Vec<&str> = nm.split('-').collect();
                    let cp = parts.get(1).and_then(|p| p.strip_prefix("emoji")).and_then(|h| u32::from_str_radix(h, 16).ok());
                    let rot = parts.get(2).and_then(|p| p.strip_prefix('r')).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0) / 100.0;
                    let sc = parts.get(3).and_then(|p| p.strip_prefix('s')).and_then(|v| v.parse::<f32>().ok()).unwrap_or(100.0) / 100.0;
                    if let Some(k) = cp.and_then(|c| emoji::EMOJI.iter().position(|e| e.0 == c)) {
                        if let Ok(mut g) = EMOJI_IMP.lock() {
                            g.push((pi, Pos2::new(((l + r) / 2.0 / pw).clamp(0.0, 1.0), (1.0 - (t + bt) / 2.0 / ph).clamp(0.0, 1.0)), rot, sc, k));
                        }
                        cnt[3] += 1;
                        del.push(ai);
                    }
                }
                PdfPageAnnotationType::Stamp => {
                    if let Some(idx) = a.name().and_then(|n| n.strip_prefix("baca-stamp").and_then(|r| r.split('-').next().and_then(|d| d.parse::<usize>().ok()))) {
                        let idx = idx.min(8);
                        let sz = stamp_size(pw, idx);
                        let sc = if sz.x > 0.0 { ((r - l) / sz.x).clamp(0.2, 5.0) } else { 1.0 };
                        extras.push(Extra { page: pi, pos: Pos2::new(((l + r) / 2.0 / pw).clamp(0.0, 1.0), (1.0 - (t + bt) / 2.0 / ph).clamp(0.0, 1.0)), b: Pos2::new(0.0, 0.0), kind: 2, text: if idx == 8 { text } else { String::new() }, color: Color32::WHITE, size: sc, idx, fam: 0, border: None, bg: None, bw: 0.0, alpha: 255, dash: 0, ls: 0, le: 0 });
                        cnt[3] += 1;
                        del.push(ai);
                    }
                }
                PdfPageAnnotationType::Square | PdfPageAnnotationType::Circle => {
                    let (c, base) = col(dcol(false).or_else(|| objcol(&a, true)), [220, 40, 40]);
                    let c = wa(c);
                    let mut pts = vec![];
                    if a.annotation_type() == PdfPageAnnotationType::Square {
                        for (px, py) in [(l, t), (r, t), (r, bt), (l, bt), (l, t)] {
                            pts.push(Pos2::new(px / pw, 1.0 - py / ph));
                        }
                    } else {
                        for k in 0..=48 {
                            let th = k as f32 / 48.0 * std::f32::consts::TAU;
                            pts.push(Pos2::new(((l + r) / 2.0 + th.cos() * (r - l) / 2.0) / pw, 1.0 - ((t + bt) / 2.0 + th.sin() * (t - bt) / 2.0) / ph));
                        }
                    }
                    let filled = a.objects().iter().any(|o| o.as_path_object().map_or(false, |po| po.fill_mode().map_or(false, |fm| fm != PdfPathFillMode::None)));
                    let fl = if let Some(ic) = da.and_then(|d| d.ic) { Some(Color32::from_rgba_unmultiplied(ic[0], ic[1], ic[2], ca8)) } else if filled { objcol(&a, false).map(|f| Color32::from_rgba_unmultiplied(f.red(), f.green(), f.blue(), ca8.min(f.alpha()))) } else { None };
                    ink[pi].push(Ink { color: c, base, w: 2.0, pts, fill: fl, dash: 0, hl: false, raw: vec![], smooth: 0.0 });
                    cnt[4] += 1;
                    del.push(ai);
                }
                _ => {}
            }
        }
        if !del.is_empty() {
            let anns = page.annotations_mut();
            for ai in del.into_iter().rev() {
                if let Ok(a) = anns.get(ai) {
                    let _ = anns.delete_annotation(a);
                }
            }
        }
    }
    (notes, ink, extras, marks, cnt)
}

fn hl_raster(list: &[Ink], lw: usize, lh: usize, zb: f32, ox: usize, oy: usize, cw: usize, ch: usize) -> Vec<u8> {
        let mut px = vec![0u8; cw * ch * 4];
        let (fox, foy) = (ox as f32, oy as f32);
        for st in list {
            let r = (st.w * zb) * lw as f32 / 2.0;
            let pts: Vec<(f32, f32)> = st.pts.iter().map(|p| (p.x * lw as f32 - fox, p.y * lh as f32 - foy)).collect();
            let segs: Vec<((f32, f32), (f32, f32))> = if pts.len() == 1 { vec![(pts[0], pts[0])] } else { pts.windows(2).map(|w| (w[0], w[1])).collect() };
            let col = [st.base[0], st.base[1], st.base[2], st.color.a()];
            let nseg = segs.len();
            for (si, (a, b)) in segs.into_iter().enumerate() {
                let x0 = ((a.0.min(b.0) - r - 1.0).floor().max(0.0)) as usize;
                let x1 = ((a.0.max(b.0) + r + 1.0).ceil().min(cw as f32 - 1.0)).max(0.0) as usize;
                let y0 = ((a.1.min(b.1) - r - 1.0).floor().max(0.0)) as usize;
                let y1 = ((a.1.max(b.1) + r + 1.0).ceil().min(ch as f32 - 1.0)).max(0.0) as usize;
                if a.0.max(b.0) + r < 0.0 || a.1.max(b.1) + r < 0.0 || a.0.min(b.0) - r > cw as f32 || a.1.min(b.1) - r > ch as f32 { continue; }
                let (dx, dy) = (b.0 - a.0, b.1 - a.1);
                let l2 = dx * dx + dy * dy;
                let len = l2.sqrt();
                for y in y0..=y1 {
                    for x in x0..=x1 {
                        let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                        let i = (y * cw + x) * 4;
                        if nseg == 1 && len > 0.0 {
                            // one text line: a rectangle with slightly rounded corners, antialiased
                            let (ux, uy) = (dx / len, dy / len);
                            let u = (fx - a.0) * ux + (fy - a.1) * uy - len / 2.0;
                            let v = -(fx - a.0) * uy + (fy - a.1) * ux;
                            let cr = (r * 0.3).min(len / 2.0).max(0.0);
                            let (qx, qy) = (u.abs() - (len / 2.0 - cr), v.abs() - (r - cr));
                            let sd = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - cr;
                            let cov = (0.5 - sd).clamp(0.0, 1.0);
                            if cov > 0.0 {
                                let al = (col[3] as f32 * cov) as u8;
                                if al > px[i + 3] { px[i..i + 3].copy_from_slice(&col[..3]); px[i + 3] = al; }
                            }
                            continue;
                        }
                        let t = if l2 > 0.0 { (((fx - a.0) * dx + (fy - a.1) * dy) / l2).clamp(0.0, 1.0) } else { 0.0 };
                        let (qx, qy) = (a.0 + t * dx, a.1 + t * dy);
                        let dd = ((fx - qx) * (fx - qx) + (fy - qy) * (fy - qy)).sqrt();
                        let t_raw = if l2 > 0.0 { ((fx - a.0) * dx + (fy - a.1) * dy) / l2 } else { 0.5 };
                        let flat = (0.0..=1.0).contains(&t_raw) && dd <= r;
                        let join = (si > 0 && ((fx - a.0).powi(2) + (fy - a.1).powi(2)).sqrt() <= r) || (si + 1 < nseg && ((fx - b.0).powi(2) + (fy - b.1).powi(2)).sqrt() <= r);
                        if flat || join || (nseg == 1 && l2 == 0.0 && dd <= r) {
                            px[i..i + 4].copy_from_slice(&col);
                        }
                    }
                }
            }
        }
    px
}

/// Pixel box (x, y, w, h) that the strokes cover inside a lw x lh page image.
fn uv_full_fix(_uv: Rect) -> Rect { Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)) }

fn hl_bbox(list: &[Ink], lw: usize, lh: usize, zb: f32) -> Option<(usize, usize, usize, usize)> {
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for st in list {
        let r = (st.w * zb) * lw as f32 / 2.0 + 2.0;
        for p in &st.pts {
            let (px, py) = (p.x * lw as f32, p.y * lh as f32);
            x0 = x0.min(px - r); y0 = y0.min(py - r); x1 = x1.max(px + r); y1 = y1.max(py + r);
        }
    }
    if x0 > x1 { return None; }
    let (x0, y0) = (x0.floor().max(0.0) as usize, y0.floor().max(0.0) as usize);
    let (x1, y1) = ((x1.ceil().min(lw as f32)) as usize, (y1.ceil().min(lh as f32)) as usize);
    if x1 <= x0 || y1 <= y0 { return None; }
    Some((x0, y0, x1 - x0, y1 - y0))
}

/// Everything a newly opened file needs, built off the UI thread: the bytes are read once and shared
/// by pdfium, the annotation import and the tab.
fn build_doc(p: &'static Pdfium, path: PathBuf, dir: Option<bool>) -> Result<(Doc, u64), (PathBuf, String)> {
    // the file is read from disk once and every later reader borrows or shares these bytes: the only full copy
    // left on this path is the one pdfium insists on owning
    let file_bytes: Arc<Vec<u8>> = match std::fs::read(&path) {
        Ok(b) => Arc::new(b),
        Err(e) => return Err((path, format!("{e:?}"))),
    };
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    // pdfium takes the buffer by value and keeps it for the life of the document, so this copy can not be avoided
    let pdf = match p.load_pdf_from_byte_vec((*file_bytes).clone(), None) {
        Ok(pdf) => pdf,
        Err(e) => return Err((path, format!("{e:?}"))),
    };
    let n = pdf.pages().len() as usize;
    if let Ok(mut g) = EMOJI_IMP.lock() { g.clear(); }
    let (imp_notes, imp_ink, imp_extras, imp_marks, imp_cnt) = import_annots(&pdf, &disk_annots(&file_bytes));
    let has_text = doc_has_text(&pdf);
    let imp_stk: Vec<Placed> = EMOJI_IMP.lock().map(|g| g.iter().map(|(pg, pos, rot, sc, k)| Placed { rot: *rot, scale: *sc, page: *pg, pos: *pos, idx: *k }).collect()).unwrap_or_default();
    let src_bytes: Arc<Vec<u8>> = if imp_cnt.iter().sum::<usize>() > 0 {
        // the imported annotations make a new document: a real second buffer, not a copy of the old one
        pdf.save_to_bytes().map(Arc::new).unwrap_or_else(|_| file_bytes.clone())
    } else {
        file_bytes.clone()
    };
    let mut fc: Vec<(usize, String)> = vec![];
    for pi in 0..n {
        if let Ok(pg) = pdf.pages().get(pi as i32) {
            for a in pg.annotations().iter() {
                if let Some(c) = a.contents() {
                    if !c.trim().is_empty() && fc.len() < 500 {
                        fc.push((pi, c));
                    }
                }
            }
        }
    }
    let mut sizes = Vec::with_capacity(n);
    for i in 0..n {
        let s = pdf
            .pages()
            .get(i as i32)
            .map(|pg| (pg.width().value, pg.height().value))
            .unwrap_or((595.0, 842.0));
        sizes.push(s);
    }
    let title = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let saved_sig = final_sig(content_sig(&imp_ink, &imp_marks, &imp_extras, &imp_stk, &imp_notes, &fc), &None, 0);
    let pdf_dir = pdfinc::Pdf::open(src_bytes.clone()).ok().and_then(|p| pdfinc::read_direction(&p));
    let dir = pdf_dir.or(dir);
    let doc = Doc {
        path: path.clone(),
        dir,
        dir_asked: false,
        zoom_init: false,
        notes: imp_notes,
        stickers: imp_stk,
        extras: imp_extras,
        file_comments: fc,
        title,
        pdf,
        uid: next_uid(),
        src: Src::shared(src_bytes),
        sizes,
        ink: imp_ink,
        marks: imp_marks,
        mark_undo: vec![],
        mark_redo: vec![],
        has_text,
        redo: vec![],
        ex_undo: vec![],
        ex_redo: vec![],
        last_op: 0,
        saved_sig,
        org_ops: 0,
        org_written: 0,
        pend: false,
        org_seq: 0,
        org_undo: vec![],
        org_redo: vec![],
        info: None,
        scroll: 0.0,
        jump: None,
        jump_y: None,
        outline: vec![],
        outline_done: false,
        links: HashMap::new(),
        current: 0,
    };
    Ok((doc, size))
}

impl App {
    /// Queues a file to be opened. The read, the pdfium load and the annotation import run on a
    /// worker thread, so a big file no longer freezes the window; one file is read at a time and the
    /// queue keeps the tabs in the order they were asked for (restoring a session, dropping several
    /// files at once).
    fn open(&mut self, path: PathBuf) {
        // the modern print window reads the open document through a raw pointer, so the document it prints must not
        // be replaced or dropped under it
        if print_modern::is_busy() {
            self.status = tr("A print window is open. Close it before opening another file.");
            return;
        }
        self.open_q.push_back(path);
        self.pump_open();
    }

    /// Starts the next queued file on a worker thread, if none is being read.
    fn pump_open(&mut self) {
        if self.open_busy {
            return;
        }
        let Some(path) = self.open_q.pop_front() else { return };
        let Ok(p) = self.pdfium.clone() else { return };
        let key = path.to_string_lossy().to_string();
        let dir = self.doc_dirs.iter().find(|(q, _)| *q == key).map(|(_, r)| *r);
        self.open_busy = true;
        let tx = self.open_tx.clone();
        let _ = std::thread::Builder::new().name("open".into()).stack_size(8 << 20).spawn(move || {
            // a panic on a damaged file must not leave the queue waiting for an answer that never
            // comes: the error comes back the same way a failed read does
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build_doc(p, path.clone(), dir)))
                .unwrap_or_else(|_| Err((path, "the file could not be read".to_string())));
            let _ = tx.send(r);
        });
    }

    /// Puts any file the worker has finished on screen, and asks for the next frame while one is
    /// still being read.
    fn poll_open(&mut self, ctx: &egui::Context) {
        while let Ok(r) = self.open_rx.try_recv() {
            self.open_busy = false;
            match r {
                Ok((doc, size)) => {
                    let n = doc.sizes.len();
                    let path = doc.path.clone();
                    self.docs.push(doc);
                    self.active = Some(self.docs.len() - 1);
                    self.error = None;
                    // the comment toolbar follows the setting: open with the document unless it is turned off
                    self.annot_hidden = !self.annot_open;
                    let starred = self.recents.iter().find(|r| r.path == path).map_or(false, |r| r.starred);
                    let page = self.recents.iter().find(|r| r.path == path).map_or(0, |r| r.page);
                    self.recents.retain(|r| r.path != path);
                    self.recents.insert(0, Recent { path: path.clone(), starred, page, total: n, size });
                    self.recents.truncate(40);
                    save_recents(&self.recents);
                    if page > 0 && page < n {
                        let last = self.docs.len() - 1;
                        self.docs[last].jump = Some(page);
                    }
                }
                Err((path, msg)) => self.error = Some(tr(open_fail_msg(&path, &msg))),
            }
            self.pump_open();
        }
        if self.open_busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(60));
        }
    }

    fn cur_smooth(&self) -> f32 {
        if self.tool == Tool::Highlight { self.hl_smooth } else { self.pen_smooth }
    }

    fn stroke_base(&self) -> [u8; 3] {
        let c = if self.tool == Tool::Highlight { self.hl_color } else if self.tool == Tool::Sign { self.sign_color } else { self.pen_color };
        let u = [c.r(), c.g(), c.b()];
        u
    }

    fn stroke_style(&self) -> (Color32, f32) {
        match self.tool {
            Tool::Highlight => (Color32::from_rgba_unmultiplied(self.hl_color.r(), self.hl_color.g(), self.hl_color.b(), (self.hl_opacity * 140.0) as u8), self.hl_w * 1.6),
            Tool::Sign => (self.sign_color, 2.4),
            _ => {
                let w = if self.pen_tip == 1 { self.pen_w * 4.0 } else { self.pen_w };
                let a = if self.pen_tip == 1 { (self.pen_opacity * 120.0) as u8 } else { (self.pen_opacity * 255.0) as u8 };
                (Color32::from_rgba_unmultiplied(self.pen_color.r(), self.pen_color.g(), self.pen_color.b(), a), w)
            }
        }
    }

    /// All highlight strokes of a page are painted into one layer, so overlaps keep the same
    /// transparency (union, not stacking). Capsules give round ends.
    fn hl_layer(&mut self, ctx: &egui::Context, d: usize, page: usize, base_w: f32, aspect: f32, extra: Vec<Ink>) -> Option<egui::TextureId> {
        let mut list: Vec<Ink> = self.docs[d].ink[page].iter().filter(|s| s.hl).cloned().collect();
        list.extend(extra);
        if list.is_empty() {
            self.hl_tex.remove(&(d, page));
            return None;
        }
        let lw = 900usize;
        let lh = ((lw as f32) * aspect).max(1.0) as usize;
        let mut key: u64 = (list.len() as u64) * 1_000_003 + (self.zoom / base_w).to_bits() as u64;
        for st in &list {
            for q in &st.pts {
                key = key.wrapping_mul(131).wrapping_add(q.x.to_bits() as u64 ^ ((q.y.to_bits() as u64) << 7));
            }
            key = key.wrapping_mul(31).wrapping_add(st.pts.len() as u64).wrapping_add(st.w.to_bits() as u64).wrapping_mul(17).wrapping_add(st.color.to_array().iter().chain(st.base.iter()).fold(0u64, |a, b| a * 257 + *b as u64));
        }
        if let Some((k, t)) = self.hl_tex.get(&(d, page)) {
            if *k == key {
                return Some(t.id());
            }
        }
        // same colour as the Multiply/Screen blend gives on the blank paper, so this fallback never looks different
        {
            let pp = paper();
            let dark = (pp[0] * 3 + pp[1] * 6 + pp[2]) / 10 < 110;
            for st in list.iter_mut() {
                for k in 0..3 {
                    let (d0, c) = (pp[k] as u32, st.base[k] as u32);
                    st.base[k] = if dark { 255 - (255 - d0) * (255 - c) / 255 } else { d0 * c / 255 } as u8;
                }
            }
        }
        let px = hl_raster(&list, lw, lh, self.zoom / base_w, 0, 0, lw, lh);
        let img = egui::ColorImage::from_rgba_unmultiplied([lw, lh], &px);
        let t = ctx.load_texture(format!("hl{d}-{page}"), img, egui::TextureOptions::LINEAR);
        let id = t.id();
        self.hl_tex.insert((d, page), (key, t));
        Some(id)
    }

    /// Highlights blended into the page pixels (Multiply on a light paper, Screen on a dark one), so the text
    /// under a highlight keeps its colour. Needs the page image on the CPU; None until it is available.
    fn hl_composite(&mut self, ctx: &egui::Context, d: usize, page: usize, wpx: u32, base_w: f32, extra: Vec<Ink>) -> Option<(egui::TextureId, Rect)> {
        let mut list: Vec<Ink> = self.docs[d].ink[page].iter().filter(|s| s.hl).cloned().collect();
        list.extend(extra);
        if list.is_empty() {
            return None;
        }
        // blend into the page pixels that are on the CPU, whichever resolution they were rendered at: falling
        // back to the flat layer here would change the colour of every highlight on the page for a frame each
        // time the zoom moves to a width whose page image has been dropped
        let wpx = if self.cpu_pg.contains_key(&(d, page, wpx)) {
            wpx
        } else {
            self.cpu_pg.keys().filter(|k| k.0 == d && k.1 == page).min_by_key(|k| (k.2 as i64 - wpx as i64).abs()).map(|k| k.2)?
        };
        let cpu = self.cpu_pg.get(&(d, page, wpx))?.clone();
        let pp = paper();
        let dark = (pp[0] * 3 + pp[1] * 6 + pp[2]) / 10 < 110;
        let mut key: u64 = (list.len() as u64) * 1_000_003 + (self.zoom / base_w).to_bits() as u64 + wpx as u64 * 7 + dark as u64;
        for st in &list {
            for q in &st.pts {
                key = key.wrapping_mul(131).wrapping_add(q.x.to_bits() as u64 ^ ((q.y.to_bits() as u64) << 7));
            }
            key = key.wrapping_mul(31).wrapping_add(st.pts.len() as u64).wrapping_add(st.w.to_bits() as u64).wrapping_mul(17).wrapping_add(st.color.to_array().iter().chain(st.base.iter()).fold(0u64, |a, b| a * 257 + *b as u64));
        }
        let [lw, lh] = cpu.size;
        let (bx, by, bw, bh) = hl_bbox(&list, lw, lh, self.zoom / base_w)?;
        let uv = Rect::from_min_max(Pos2::new(bx as f32 / lw as f32, by as f32 / lh as f32), Pos2::new((bx + bw) as f32 / lw as f32, (by + bh) as f32 / lh as f32));
        if let Some((k, t)) = self.hl_tex.get(&(d, page)) {
            if *k == key {
                return Some((t.id(), uv));
            }
        }
        // only the rectangle the highlights cover is blended, so the cost does not grow with the zoom
        let mask = hl_raster(&list, lw, lh, self.zoom / base_w, bx, by, bw, bh);
        let mut out: Vec<Color32> = Vec::with_capacity(bw * bh);
        for yy in 0..bh {
            out.extend_from_slice(&cpu.pixels[(by + yy) * lw + bx..(by + yy) * lw + bx + bw]);
        }
        for (i, px) in out.iter_mut().enumerate() {
            let a = mask[i * 4 + 3] as u32;
            if a == 0 {
                continue;
            }
            let c = [mask[i * 4] as u32, mask[i * 4 + 1] as u32, mask[i * 4 + 2] as u32];
            let d0 = [px.r() as u32, px.g() as u32, px.b() as u32];
            let mut o = [0u8; 3];
            for k in 0..3 {
                let blended = if dark { 255 - (255 - d0[k]) * (255 - c[k]) / 255 } else { d0[k] * c[k] / 255 };
                o[k] = ((d0[k] * (255 - a) + blended * a) / 255) as u8;
            }
            *px = Color32::from_rgb(o[0], o[1], o[2]);
        }
        let img = egui::ColorImage { size: [bw, bh], pixels: out };
        let t = ctx.load_texture(format!("hlc{d}-{page}"), img, egui::TextureOptions::LINEAR);
        let id = t.id();
        self.hl_tex.insert((d, page), (key, t));
        Some((id, uv))
    }

    fn pick(&mut self) {
        if let Some(p) = rfd::FileDialog::new().add_filter("PDF", &["pdf"]).pick_file() {
            self.open(p);
        }
    }

    fn request(&mut self, d: usize, page: usize, w: u32, thumb: bool, prio: u8) {
        if self.queue.is_none() {
            return;
        }
        let doc = &self.docs[d];
        if page >= doc.sizes.len() {
            return;
        }
        if (!thumb && self.tex.contains_key(&(d, page, w))) || (thumb && self.thumbs.contains_key(&(d, page))) {
            return; // already on screen: re-asking every frame made the worker re-render neighbours forever
        }
        let (uid, p) = (doc.uid, paper());
        if self.wanted.iter().any(|j| j.uid == uid && j.page == page && j.w == w && j.thumb == thumb) {
            return;
        }
        let src = doc.src.clone();
        self.wanted.push(Job { uid, src, page, w, thumb, paper: p, prio });
    }

    /// Replaces the worker's to-do list with what this frame needs (stale scroll positions drop out).
    fn publish_wanted(&mut self) {
        let Some(q) = &self.queue else { return };
        let busy = self.inflight.as_ref().and_then(|f| *f.lock().unwrap_or_else(|e| e.into_inner()));
        let mut list = std::mem::take(&mut self.wanted);
        list.retain(|j| Some((j.uid, j.page, j.w, j.thumb)) != busy);
        let (m, cv) = &**q;
        *m.lock().unwrap_or_else(|e| e.into_inner()) = list;
        cv.notify_one();
    }

    fn put_tex(&mut self, ctx: &egui::Context, d: usize, page: usize, w: u32, thumb: bool, img: egui::ColorImage) {
        if thumb {
            if self.thumbs.len() > 300 {
                // thumbnails of a very long file: keep only the ones around the page being read
                let (act, cur) = match self.active { Some(x) if x < self.docs.len() => (x, self.docs[x].current), _ => (usize::MAX, 0) };
                // in the organizer the pages being looked at are the ones that stay, not the page that was open in the reader
                let cur = if self.organizer { self.thumb_focus } else { cur };
                self.thumbs.retain(|k, _| k.0 == act && k.1.abs_diff(cur) <= 120);
            }
            let t = ctx.load_texture(format!("t{d}-{page}"), img, egui::TextureOptions::LINEAR);
            self.thumbs.insert((d, page), t);
        } else {
            if self.tex.len() > 40 {
                let (act, cur) = match self.active { Some(a) if a < self.docs.len() => (a, self.docs[a].current), _ => (usize::MAX, 0) };
                self.tex.retain(|k, _| k.0 == act && k.1.abs_diff(cur) <= 4);
            }
            {
                // keep the two widths nearest to this one per page, and only pages near the one being read
                let (act, cur) = match self.active { Some(x) if x < self.docs.len() => (x, self.docs[x].current), _ => (usize::MAX, 0) };
                if self.cpu_pg.len() > 10 {
                    self.cpu_pg.retain(|k, _| k.0 == act && k.1.abs_diff(cur) <= 3);
                }
                let mut same: Vec<u32> = self.cpu_pg.keys().filter(|k| k.0 == d && k.1 == page).map(|k| k.2).collect();
                same.sort_by_key(|x| (*x as i64 - w as i64).abs());
                for old in same.into_iter().skip(1) {
                    self.cpu_pg.remove(&(d, page, old));
                }
            }
            let shared = Arc::new(img);
            self.cpu_pg.insert((d, page, w), shared.clone());
            let t = ctx.load_texture(format!("p{d}-{page}-{w}"), shared, egui::TextureOptions::LINEAR);
            self.tex.insert((d, page, w), t);
        }
    }

    /// Takes finished renders from the worker and turns them into textures (cheap, a few per frame).
    fn poll_renders(&mut self, ctx: &egui::Context) {
        let mut got = vec![];
        if let Some(rx) = &self.results {
            while let Ok(r) = rx.try_recv() {
                got.push(r);
                if got.len() >= 4 {
                    break;
                }
            }
        }
        if got.len() >= 4 {
            ctx.request_repaint();
        }
        for r in got {
            if r.paper != paper() {
                ctx.request_repaint();
                continue;
            }
            let Some(d) = self.docs.iter().position(|x| x.uid == r.uid) else {
                if let Some(e) = self.org_ext.iter().position(|x| x.uid == r.uid) {
                    if let Some(img) = r.img {
                        let t = ctx.load_texture(format!("x{e}-{}", r.page), img, egui::TextureOptions::LINEAR);
                        self.org_ext_thumbs.insert((e, r.page), t);
                    }
                }
                continue;
            };
            match r.img {
                Some(img) => self.put_tex(ctx, d, r.page, r.w, r.thumb, img),
                None => {
                    // the background render failed: draw it here on the UI thread so it is never blank
                    if let Some(img) = render_img(&self.docs[d].pdf, r.page, r.w, r.paper) {
                        self.put_tex(ctx, d, r.page, r.w, r.thumb, img);
                    }
                    ctx.request_repaint();
                }
            }
        }
    }

    fn render(&mut self, _ctx: &egui::Context, d: usize, page: usize, width_px: u32) -> Option<egui::TextureId> {
        if let Some(t) = self.tex.get(&(d, page, width_px)) {
            return Some(t.id());
        }
        if self.queue.is_none() {
            if let Some(img) = render_img(&self.docs[d].pdf, page, width_px, paper()) {
                self.put_tex(_ctx, d, page, width_px, false, img);
                return self.tex.get(&(d, page, width_px)).map(|t| t.id());
            }
        }
        if !self.tex.keys().any(|k| k.0 == d && k.1 == page) {
            // a small, fast render first so a page never shows blank while the full one is made
            self.request(d, page, 320, false, 0);
        }
        self.request(d, page, width_px, false, 0);
        // meanwhile show the closest size we already have (slightly soft, never blank)
        self.tex.iter().filter(|(k, _)| k.0 == d && k.1 == page).min_by_key(|(k, _)| (k.2 as i64 - width_px as i64).abs()).map(|(_, t)| t.id())
    }

    fn thumb(&mut self, _ctx: &egui::Context, d: usize, page: usize) -> Option<egui::TextureId> {
        if let Some(t) = self.thumbs.get(&(d, page)) {
            return Some(t.id());
        }
        if self.queue.is_none() {
            if let Some(img) = render_img(&self.docs[d].pdf, page, 220, paper()) {
                self.put_tex(_ctx, d, page, 220, true, img);
                return self.thumbs.get(&(d, page)).map(|t| t.id());
            }
        }
        self.request(d, page, 220, true, 1);
        None
    }
}

fn sh(s: &str) -> String {
    arabic::shape(s) // shape-entry-point
}

/// Greedy word wrap of LOGICAL text; every returned line is logical too and is shaped on its own.
/// (Wrapping the already shaped text puts the last words of a sentence on the first line.)
fn wrap_logical(ctx: &egui::Context, logical: &str, size: f32, maxw: f32) -> Vec<String> {
    let font = FontId::proportional(size);
    let w = |t: &str| ctx.fonts(|f| f.layout_no_wrap(sh(t), font.clone(), Color32::WHITE).size().x);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in logical.split(' ') {
        let cand = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
        if !cur.is_empty() && w(&cand) > maxw { lines.push(std::mem::take(&mut cur)); cur = word.to_string(); } else { cur = cand; }
    }
    if !cur.is_empty() { lines.push(cur); }
    lines
}

/// Label for text that can be longer than its row: wraps the logical text, then shapes each line.
fn wl(ui: &mut egui::Ui, key: &str, size: f32, mk: impl Fn(String) -> egui::RichText) {
    let shaped = tr(key);
    if !rtl() { ui.label(mk(shaped)); return; }
    let avail = ui.available_width();
    let wd = ui.ctx().fonts(|f| f.layout_no_wrap(shaped.clone(), FontId::proportional(size), Color32::WHITE).size().x);
    if wd <= avail || avail < 40.0 { ui.label(mk(shaped)); return; }
    for l in wrap_logical(ui.ctx(), &tr_inner(key, false), size, avail) { ui.label(mk(sh(&l))); }
}

/// Translated text that has NOT been shaped yet. The wrapping helper takes only this type, so a string that came
/// out of `tr()` (already shaped) can not be handed to it and shaped a second time: that is exactly how the Arabic
/// in the print tab came out reversed, and the compiler now refuses it instead of a reader having to notice.
struct Logical(String);

impl Logical {
    /// The translation of a key, unshaped.
    fn key(k: &str) -> Logical { Logical(tr_inner(k, false)) }
    /// Text composed at run time from translated parts, unshaped.
    fn text(s: &str) -> Logical { Logical(s.to_string()) }
}

/// Like `wl` but for an already composed logical string (translated text with a name inside it).
fn wl_text(ui: &mut egui::Ui, logical: &Logical, size: f32, mk: impl Fn(String) -> egui::RichText) {
    let logical = &logical.0;
    if !rtl() { ui.label(mk(logical.to_string())); return; }
    let avail = ui.available_width();
    let wd = ui.ctx().fonts(|f| f.layout_no_wrap(sh(logical), FontId::proportional(size), Color32::WHITE).size().x);
    if wd <= avail || avail < 40.0 { ui.label(mk(sh(logical))); return; }
    for l in wrap_logical(ui.ctx(), logical, size, avail) { ui.label(mk(sh(&l))); }
}

/// A file path for display: left-to-right order (Arabic folder names keep their own order inside it), and cut in the
/// middle with an ellipsis, keeping the file name, when it is wider than `maxw`.
fn path_fit(ctx: &egui::Context, path: &str, size: f32, maxw: f32) -> String {
    let font = FontId::proportional(size);
    let w = |t: &str| ctx.fonts(|f| f.layout_no_wrap(arabic::shape_path(t), font.clone(), Color32::WHITE).size().x);
    if w(path) <= maxw { return arabic::shape_path(path); }
    let (dir, name): (Vec<char>, Vec<char>) = match path.rfind(|c| c == '\\' || c == '/') {
        Some(i) => (path[..=i].chars().collect(), path[i + 1..].chars().collect()),
        None => (Vec::new(), path.chars().collect()),
    };
    let sepc = dir.last().copied().unwrap_or('\\');
    let nm: String = name.iter().collect();
    if !dir.is_empty() {
        let mk = |k: usize| format!("{}\u{2026}{}{}", dir[..k].iter().collect::<String>(), sepc, nm);
        if w(&mk(1)) <= maxw {
            let (mut lo, mut hi) = (1usize, dir.len());
            while lo < hi { let mid = (lo + hi + 1) / 2; if w(&mk(mid)) <= maxw { lo = mid; } else { hi = mid - 1; } }
            return arabic::shape_path(&mk(lo));
        }
    }
    let n = name.len();
    let (mut lo, mut hi) = (2usize, n);
    let mk2 = |m: usize| format!("{}\u{2026}{}", name[..m / 2].iter().collect::<String>(), name[n - (m - m / 2)..].iter().collect::<String>());
    while lo < hi { let mid = (lo + hi + 1) / 2; if w(&mk2(mid)) <= maxw { lo = mid; } else { hi = mid - 1; } }
    arabic::shape_path(&mk2(lo.min(n)))
}

/// Cuts the LOGICAL text (what the user wrote) at `max` characters, adds the ellipsis at the logical end,
/// and only then shapes/reorders it for drawing. In right-to-left text the logical end is the left side,
/// so the ellipsis lands on the left and a final full stop stays at the end of the sentence.
/// Shapes `name`, cutting the LOGICAL text (with an ellipsis) only when it does not fit in `avail` pixels.
fn fit_name(ctx: &egui::Context, name: &str, avail: f32, size: f32) -> String {
    let font = FontId::proportional(size);
    let w = |t: &str| ctx.fonts(|f| f.layout_no_wrap(sh(t), font.clone(), Color32::WHITE).size().x);
    if w(name) <= avail { return sh(name); }
    let chars: Vec<char> = name.chars().collect();
    let (mut lo, mut hi) = (1usize, chars.len());
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let t: String = chars[..mid].iter().collect::<String>().trim_end().to_string() + "\u{2026}";
        if w(&t) <= avail { lo = mid; } else { hi = mid - 1; }
    }
    sh(&(chars[..lo].iter().collect::<String>().trim_end().to_string() + "\u{2026}"))
}

fn clip_shape(text: &str, max: usize) -> String {
    let one: String = text.replace(['\r', '\n'], " ");
    let cut: String = if one.chars().count() > max { one.chars().take(max).collect::<String>().trim_end().to_string() + "\u{2026}" } else { one };
    sh(&cut)
}

/// Word-wraps text that has Arabic letters: each line is cut from the logical text first and shaped
/// on its own, so letters join and the right-to-left order is correct on every line.
fn wrap_shape(ctx: &egui::Context, text: &str, width: f32, font: &FontId) -> String {
    let meas = |t: &str| ctx.fonts(|f| f.layout_no_wrap(t.to_string(), font.clone(), Color32::WHITE).size().x);
    let width = if width.is_finite() { width.max(40.0) } else { 10000.0 };
    let mut out: Vec<String> = Vec::new();
    for para in text.split('\n') {
        if !arabic::has_arabic(para) {
            out.push(para.to_string());
            continue;
        }
        let mut cur = String::new();
        for (wi, w) in para.split(' ').enumerate() {
            let cand = if wi == 0 { w.to_string() } else { format!("{cur} {w}") };
            if wi == 0 || cur.is_empty() || meas(&sh(&cand)) <= width {
                cur = cand;
            } else {
                out.push(sh(&cur));
                cur = w.to_string();
            }
        }
        out.push(sh(&cur));
    }
    out.join("\n")
}

#[derive(Clone, Copy, PartialEq)]
// a few icons are drawn and mapped but no panel builds them yet: keeping them costs a warning,
// deleting them would throw away the artwork and the code point for features that are still planned
#[allow(dead_code)]
enum Icon {
    Wrench, Chat,
    Eraser, Trash, Copy, Opacity, Smooth, Hand, Marker, Home, Grid, Search, Page, Bookmark, Bubble, DocBar, Clip, Select, TextSel, HBox, TextT, Pencil, Rect, Measure, Face, Stamp, Sign, Underline, Strike,
    StrokeW, SquareS, TriS, Star, SelBox, SortUp, SortDn, PgBrk, FileAdd, Adjust, RectS, PentS,
    Aa, Pin, BorderC, BgC, FolderOpen, ListD, Plus, PlusC, Minus, Close, Max, Min, ChevL, ChevR, Undo, Redo, Save, Gear, Print,
    /// her three Fluent codes: rotate, move earlier, move later
    Rotate, Fwd, Back,
}

macro_rules! asset {
    ($n:expr) => {
        include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/", $n, ".png")) as &'static [u8]
    };
}

thread_local! {
    static TEXS: std::cell::RefCell<HashMap<&'static str, egui::TextureHandle>> = std::cell::RefCell::new(HashMap::new());
}

fn asset_bytes(name: &str) -> Option<(&'static str, &'static [u8])> {
    Some(match name {
        "p_aa" => ("p_aa", asset!("p_aa")),
        "p_folder-open" => ("p_folder-open", asset!("p_folder-open")),
        "p_list-details" => ("p_list-details", asset!("p_list-details")),
        "p_pin" => ("p_pin", asset!("p_pin")),
        "p_border-outer" => ("p_border-outer", asset!("p_border-outer")),
        "p_background" => ("p_background", asset!("p_background")),
        "o_annot_attach" => ("o_annot_attach", asset!("o_annot_attach")),
        "o_smooth" => ("o_smooth", asset!("o_smooth")),
        "o_star" => ("o_star", asset!("o_star")),
        "o_selbox" => ("o_selbox", asset!("o_selbox")),
        "o_sortup" => ("o_sortup", asset!("o_sortup")),
        "o_sortdn" => ("o_sortdn", asset!("o_sortdn")),
        "o_pgbrk" => ("o_pgbrk", asset!("o_pgbrk")),
        "o_fileadd" => ("o_fileadd", asset!("o_fileadd")),
        "o_adjust" => ("o_adjust", asset!("o_adjust")),
        "o_rectS" => ("o_rectS", asset!("o_rectS")),
        "o_pentS" => ("o_pentS", asset!("o_pentS")),
        "o_strokes" => ("o_strokes", asset!("o_strokes")),
        "o_squareS" => ("o_squareS", asset!("o_squareS")),
        "o_triS" => ("o_triS", asset!("o_triS")),
        "o_hand" => ("o_hand", asset!("o_hand")),
        "o_opacity" => ("o_opacity", asset!("o_opacity")),
        "o_highlight" => ("o_highlight", asset!("o_highlight")),
        "o_trash" => ("o_trash", asset!("o_trash")),
        "o_save" => ("o_save", asset!("o_save")),
        "o_gear" => ("o_gear", asset!("o_gear")),
        "o_plusc" => ("o_plusc", asset!("o_plusc")),
        "o_annot_comment" => ("o_annot_comment", asset!("o_annot_comment")),
        "o_annot_measure" => ("o_annot_measure", asset!("o_annot_measure")),
        "o_annot_pen" => ("o_annot_pen", asset!("o_annot_pen")),
        "o_annot_select" => ("o_annot_select", asset!("o_annot_select")),
        "o_annot_shape" => ("o_annot_shape", asset!("o_annot_shape")),
        "o_annot_signature" => ("o_annot_signature", asset!("o_annot_signature")),
        "o_annot_stamp" => ("o_annot_stamp", asset!("o_annot_stamp")),
        "o_annot_sticker" => ("o_annot_sticker", asset!("o_annot_sticker")),
        "o_annot_text" => ("o_annot_text", asset!("o_annot_text")),
        "o_eraser" => ("o_eraser", asset!("o_eraser")),
        "o_row_grid" => ("o_row_grid", asset!("o_row_grid")),
        "o_row_rotate" => ("o_row_rotate", asset!("o_row_rotate")),
        "o_side_bookmark" => ("o_side_bookmark", asset!("o_side_bookmark")),
        "o_side_home" => ("o_side_home", asset!("o_side_home")),
        "o_side_pages" => ("o_side_pages", asset!("o_side_pages")),
        "o_side_search" => ("o_side_search", asset!("o_side_search")),
        _ => return None,
    })
}

fn tex_id(ctx: &egui::Context, name: &str) -> Option<egui::TextureId> {
    let (key, bytes) = asset_bytes(name)?;
    TEXS.with(|t| {
        let mut t = t.borrow_mut();
        if let Some(h) = t.get(key) {
            return Some(h.id());
        }
        let img = image::load_from_memory(bytes).ok()?.to_rgba8();
        let ci = egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw());
        let h = ctx.load_texture(key, ci, egui::TextureOptions::LINEAR);
        let id = h.id();
        t.insert(key, h);
        Some(id)
    })
}

fn icon_asset(ic: Icon) -> Option<&'static str> {
    Some(match ic {
        Icon::Aa => "p_aa",
        Icon::FolderOpen => "p_folder-open",
        Icon::ListD => "p_list-details",
        Icon::Pin => "p_pin",
        Icon::BorderC => "p_border-outer",
        Icon::BgC => "p_background",
        Icon::Select => "o_annot_select",
        Icon::TextT => "o_annot_text",
        Icon::Bubble => "o_annot_comment",
        Icon::Pencil => "o_annot_pen",
        Icon::Rect => "o_annot_shape",
        Icon::Measure => "o_annot_measure",
        Icon::Clip => "o_annot_attach",
        Icon::Face => "o_annot_sticker",
        Icon::Stamp => "o_annot_stamp",
        Icon::Sign => "o_annot_signature",
        Icon::Eraser => "o_eraser",
        Icon::Marker => "o_highlight",
        Icon::Hand => "o_hand",
        Icon::Smooth => "o_smooth",
        Icon::Opacity => "o_opacity",
        Icon::Trash => "o_trash",
        Icon::Save => "o_save",
        Icon::Gear => "o_gear",
        Icon::PlusC => "o_plusc",
        Icon::Star => "o_star",
        Icon::SelBox => "o_selbox",
        Icon::SortUp => "o_sortup",
        Icon::SortDn => "o_sortdn",
        Icon::PgBrk => "o_pgbrk",
        Icon::FileAdd => "o_fileadd",
        Icon::Adjust => "o_adjust",
        Icon::RectS => "o_rectS",
        Icon::PentS => "o_pentS",
        Icon::StrokeW => "o_strokes",
        Icon::SquareS => "o_squareS",
        Icon::TriS => "o_triS",
        Icon::Home => "o_side_home",
        Icon::Grid => "o_row_grid",
        Icon::Search => "o_side_search",
        Icon::Page => "o_side_pages",
        Icon::Bookmark => "o_side_bookmark",
        Icon::Undo | Icon::Redo => "o_row_rotate",
        _ => return None,
    })
}

thread_local! {
    static SEGI: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

/// Segoe Fluent Icons (or Segoe MDL2 Assets) code point for an icon, if one exists.
fn seg_code(ic: Icon) -> Option<char> {
    let c = match ic {
        Icon::Home => 0xE80F, Icon::Search => 0xE721, Icon::Grid => 0xE80A, Icon::Page => 0xE7C3,
        Icon::Wrench => 0xE90F,
        Icon::Bookmark => 0xE8A4, Icon::Bubble => 0xE90A, Icon::Select => 0xE7C9, Icon::Pencil => 0xE70F,
        Icon::Chat => 0xEB78, Icon::TextSel => 0xF683,
        Icon::Eraser => 0xE75C, Icon::Marker => 0xE7E6, Icon::Trash => 0xE74D, Icon::Copy => 0xE8C8,
        Icon::Underline => 0xE8DC, Icon::Strike => 0xEDE0,
        Icon::Save => 0xE74E, Icon::Gear => 0xE713, Icon::Print => 0xE749, Icon::Plus => 0xE710, Icon::PlusC => 0xE710,
        Icon::Minus => 0xE738, Icon::Close => 0xE711, Icon::Max => 0xE922, Icon::Min => 0xE921,
        Icon::ChevL => if rtl() { 0xE76C } else { 0xE76B },
        Icon::ChevR => if rtl() { 0xE76B } else { 0xE76C },
        Icon::Undo => 0xE7A7, Icon::Redo => 0xE7A6, Icon::Clip => 0xE723, Icon::Pin => 0xE718,
        Icon::Rotate => 0xE7AD, Icon::Fwd => 0xE72A, Icon::Back => 0xE72B,
        Icon::FolderOpen => 0xE838, Icon::Star => 0xE734, Icon::SortUp => 0xE74A, Icon::SortDn => 0xE74B,
        Icon::Hand => 0xF271, Icon::Measure => 0xED5E, Icon::Rect => 0xF407, Icon::Smooth => 0xF128,
        Icon::Face => 0xE899, Icon::Aa => 0xE8D2, Icon::ListD => 0xE8FD, Icon::TextT => 0xE8D2,
        _ => return None,
    };
    char::from_u32(c)
}

fn seg_glyph(p: &egui::Painter, c: Pos2, size: f32, code: char, col: Color32) -> bool {
    if !SEGI.with(|f| f.get()) { return false; }
    let fid = FontId::new(size, egui::FontFamily::Name("segicons".into()));
    // a code point the loaded icon font does not carry would come out as a blank box, so check the font first
    // and let the drawn shape below take over when it is missing
    if !p.ctx().fonts(|f| f.has_glyph(&fid, code)) { return false; }
    p.text(c, Align2::CENTER_CENTER, code.to_string(), fid, col);
    true
}

/// Her bookmark icon (Streamline Fluent UI). The file's single outline path is two closed silhouettes,
/// an outer and an inner edge; tracing them into the polylines the app already draws with keeps the icon
/// crisp at any scale and lets it take the theme's colour, so no image goes into the bundle.
fn paint_bookmark(p: &egui::Painter, c: Pos2, s: f32, col: Color32) {
    const OUTER: [(f32, f32); 38] = [(6.191, 21.855), (5.997, 21.956), (5.796, 21.996), (5.597, 21.980), (5.411, 21.913), (5.248, 21.801), (5.119, 21.649), (5.034, 21.462), (5.003, 21.246), (5.003, 6.250), (5.069, 5.595), (5.258, 4.985), (5.558, 4.433), (5.955, 3.952), (6.436, 3.555), (6.988, 3.255), (7.598, 3.066), (8.253, 3.000), (15.751, 3.000), (16.406, 3.066), (17.016, 3.255), (17.568, 3.555), (18.049, 3.952), (18.446, 4.433), (18.746, 4.985), (18.935, 5.595), (19.001, 6.250), (19.001, 21.246), (18.971, 21.462), (18.885, 21.649), (18.756, 21.801), (18.593, 21.913), (18.407, 21.980), (18.208, 21.996), (18.007, 21.956), (17.813, 21.855), (12.002, 17.674), (6.191, 21.855)];
    let u = |q: (f32, f32)| Pos2::new(c.x + (q.0 - 12.0) * s / 24.0, c.y + (q.1 - 12.0) * s / 24.0);
    // The file's band between its outer and inner edge is 1.5 of the 24 units, which is about one pixel
    // at icon size, so one stroke on the outer edge reproduces it exactly; two strokes there would merge
    // into a blot twice as heavy as the icons beside it.
    let st = Stroke::new((s * 1.5 / 24.0).clamp(1.0, 2.6), col);
    p.add(egui::Shape::closed_line(OUTER.iter().map(|q| u(*q)).collect::<Vec<Pos2>>(), st));
}

fn paint_icon(p: &egui::Painter, c: Pos2, s: f32, ic: Icon, col: Color32) {
    if ic == Icon::Bookmark {
        paint_bookmark(p, c, s * 2.6, col);
        return;
    }
    if let Some(code) = seg_code(ic) {
        if seg_glyph(p, c, s * 2.2, code, col) { return; }
    }
    if let Some(name) = icon_asset(ic) {
        if let Some(id) = tex_id(p.ctx(), name) {
            let uv = if ic == Icon::Redo { Rect::from_min_max(Pos2::new(1.0, 0.0), Pos2::new(0.0, 1.0)) } else { Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)) };
            let rc = Rect::from_center_size(c, Vec2::splat(s * 2.6));
            if (SEGI.with(|f| f.get()) && matches!(ic, Icon::Stamp | Icon::Sign)) || matches!(ic, Icon::RectS | Icon::SquareS | Icon::TriS) {
                // thin drawn icons: add faint offset copies so the stroke matches the Segoe glyphs
                for (dx, dy) in [(-0.45f32, 0.0f32), (0.45, 0.0), (0.0, -0.45), (0.0, 0.45)] {
                    p.image(id, rc.translate(Vec2::new(dx, dy)), uv, col);
                }
            }
            p.image(id, rc, uv, col);
            return;
        }
    }
    paint_icon_vec(p, c, s, ic, col);
}

/// Her note marker, traced point for point from the artwork she drew: for each of 120 steps around
/// the glyph, the distance from its centre to the middle of the outline, in units of the glyph's
/// height. The outline is 0.053 of the height thick all the way round, so it thins as the marker
/// shrinks instead of staying at a fixed pixel width.
const NOTE_R: [f32; 120] = [
    0.4936, 0.4935, 0.4926, 0.4919, 0.4913, 0.4901, 0.4883, 0.4866, 0.4852, 0.4841, 0.4830, 0.4828, 
    0.5047, 0.5560, 0.6800, 0.6790, 0.6478, 0.6181, 0.5926, 0.5705, 0.5515, 0.5352, 0.5213, 0.5095, 
    0.4997, 0.4915, 0.4850, 0.4800, 0.4766, 0.4748, 0.4742, 0.4748, 0.4760, 0.4773, 0.4778, 0.4787, 
    0.4809, 0.4831, 0.4861, 0.4880, 0.4900, 0.4912, 0.4927, 0.4950, 0.4982, 0.5010, 0.5034, 0.5046, 
    0.5065, 0.5083, 0.5103, 0.5115, 0.5125, 0.5123, 0.5120, 0.5116, 0.5121, 0.5129, 0.5137, 0.5139, 
    0.5139, 0.5139, 0.5137, 0.5129, 0.5121, 0.5116, 0.5120, 0.5123, 0.5125, 0.5115, 0.5103, 0.5083, 
    0.5065, 0.5046, 0.5034, 0.5010, 0.4982, 0.4950, 0.4927, 0.4912, 0.4900, 0.4880, 0.4851, 0.4813, 
    0.4791, 0.4779, 0.4778, 0.4773, 0.4760, 0.4748, 0.4742, 0.4742, 0.4737, 0.4731, 0.4724, 0.4726, 
    0.4742, 0.4756, 0.4768, 0.4785, 0.4806, 0.4828, 0.4834, 0.4838, 0.4838, 0.4844, 0.4852, 0.4869, 
    0.4881, 0.4894, 0.4898, 0.4901, 0.4906, 0.4909, 0.4914, 0.4913, 0.4914, 0.4919, 0.4926, 0.4935, 
];

/// The thickness of that outline, in the same units.
const NOTE_BAND: f32 = 0.0580;

/// The two bars inside the bubble, from the same artwork: (left, top, right, bottom) in units of the
/// glyph's height. They start at the same edge, the upper one longer, as in her drawing.
const NOTE_BARS: [(f32, f32, f32, f32); 2] = [
    (-0.1987, -0.1589, 0.1854, -0.1060),
    (-0.1987, 0.0596, 0.0728, 0.1126),
];

/// `s` is the height of the glyph; the marker is centred on `center`, and its tail tip, the lowest
/// point of the artwork, sits on the bottom edge.
fn note_bubble(p: &egui::Painter, center: Pos2, s: f32, ink: Color32) {
    let fill = Color32::from_rgb(247, 235, 135);
    let n = NOTE_R.len();
    let at = |r: f32, i: usize| {
        let a = std::f32::consts::TAU * i as f32 / n as f32;
        Pos2::new(center.x + r * s * a.cos(), center.y + r * s * a.sin())
    };
    // the yellow inside: a fan from the centre out to the inner edge of the outline
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(center, fill);
    for i in 0..n {
        mesh.colored_vertex(at(NOTE_R[i] - NOTE_BAND * 0.5, i), fill);
    }
    for i in 0..n {
        mesh.add_triangle(0, 1 + i as u32, 1 + ((i + 1) % n) as u32);
    }
    p.add(egui::Shape::mesh(mesh));
    // the outline, stroked along its own middle so its thickness follows the marker's size
    let path: Vec<Pos2> = (0..n).map(|i| at(NOTE_R[i], i)).collect();
    p.add(egui::Shape::closed_line(path, Stroke::new(NOTE_BAND * s, ink)));
    for (x0, y0, x1, y1) in NOTE_BARS {
        let r = Rect::from_min_max(
            Pos2::new(center.x + x0 * s, center.y + y0 * s),
            Pos2::new(center.x + x1 * s, center.y + y1 * s),
        );
        p.rect_filled(r, Rounding::ZERO, ink);
    }
}

fn paint_icon_vec(p: &egui::Painter, c: Pos2, s: f32, ic: Icon, col: Color32) {
    let st = Stroke::new((s * 0.1).clamp(1.1, 1.5), col);
    let u = |x: f32, y: f32| Pos2::new(c.x + x * s, c.y + y * s);
    let line = |pts: &[(f32, f32)], closed: bool| {
        let v: Vec<Pos2> = pts.iter().map(|q| u(q.0, q.1)).collect();
        if closed {
            p.add(egui::Shape::closed_line(v, st));
        } else {
            p.add(egui::Shape::line(v, st));
        }
    };
    let circ = |x: f32, y: f32, r: f32| {
        p.circle_stroke(u(x, y), r * s, st);
    };
    let rr = |x0: f32, y0: f32, x1: f32, y1: f32, r: f32| {
        p.rect_stroke(Rect::from_min_max(u(x0, y0), u(x1, y1)), Rounding::same(r * s), st);
    };
    let arc = |cx: f32, cy: f32, r: f32, a0: f32, a1: f32| -> Vec<(f32, f32)> {
        (0..=20).map(|k| { let t = a0 + (a1 - a0) * k as f32 / 20.0; (cx + r * t.cos(), cy + r * t.sin()) }).collect()
    };
    let pi = std::f32::consts::PI;
    match ic {
        Icon::Aa | Icon::Pin | Icon::BorderC | Icon::BgC | Icon::FolderOpen | Icon::ListD => {}
        // a circular arrow, the drawn stand-in for the font's rotate glyph
        Icon::Rotate => {
            let a: Vec<(f32, f32)> = (0..=20).map(|k| { let t = (-0.3 + 1.6 * k as f32 / 20.0) * pi; (0.62 * t.cos(), 0.62 * t.sin()) }).collect();
            line(&a, false);
            let (ex, ey) = a[a.len() - 1];
            line(&[(ex - 0.26, ey - 0.1), (ex, ey), (ex + 0.06, ey - 0.3)], false);
        }
        Icon::Fwd => { line(&[(-0.6, 0.0), (0.6, 0.0)], false); line(&[(0.2, -0.45), (0.65, 0.0), (0.2, 0.45)], false); }
        Icon::Back => { line(&[(-0.6, 0.0), (0.6, 0.0)], false); line(&[(-0.2, -0.45), (-0.65, 0.0), (-0.2, 0.45)], false); }
        Icon::Trash => {
            line(&[(-0.8, -0.55), (0.8, -0.55)], false);
            line(&[(-0.3, -0.55), (-0.3, -0.85), (0.3, -0.85), (0.3, -0.55)], false);
            line(&[(-0.6, -0.55), (-0.5, 0.9), (0.5, 0.9), (0.6, -0.55)], false);
            line(&[(-0.2, -0.2), (-0.2, 0.55)], false);
            line(&[(0.2, -0.2), (0.2, 0.55)], false);
        }
        Icon::Copy => {
            rr(-0.3, -0.3, 0.85, 0.85, 0.2);
            line(&[(-0.3, 0.0), (-0.65, 0.0), (-0.85, -0.2), (-0.85, -0.65), (-0.65, -0.85), (-0.2, -0.85), (0.0, -0.65), (0.0, -0.3)], false);
        }
        Icon::Hand => {
            for (x, top) in [(-0.5f32, -0.25f32), (-0.17, -0.7), (0.17, -0.78), (0.5, -0.6)] {
                line(&[(x, 0.05), (x, top)], false);
            }
            line(&[(-0.5, 0.05), (-0.5, 0.12), (-0.78, -0.05), (-0.85, 0.0), (-0.55, 0.5), (-0.3, 0.8), (0.3, 0.8), (0.55, 0.5), (0.5, 0.05)], false);
        }
        Icon::Smooth => {
            let pts: Vec<(f32, f32)> = (0..=24).map(|k| { let t = k as f32 / 24.0; (-0.9 + 1.8 * t, 0.45 * (t * std::f32::consts::TAU).sin()) }).collect();
            line(&pts, false);
        }
        Icon::Opacity => {
            rr(-0.8, -0.8, 0.8, 0.8, 0.15);
            for (x, y) in [(-0.4, -0.4), (0.0, 0.0), (0.4, -0.4), (-0.4, 0.4), (0.4, 0.4)] {
                p.rect_filled(Rect::from_center_size(u(x, y), Vec2::splat(s * 0.38)), Rounding::ZERO, col);
            }
        }
        Icon::Eraser => {
            line(&[(-0.85, 0.25), (0.05, -0.75), (0.85, -0.05), (-0.05, 0.95)], true);
            line(&[(-0.4, 0.62), (0.45, -0.3)], false);
        }
        Icon::Underline | Icon::Strike => {
            // a capital A with the line under it (underline) or through it (strikethrough)
            line(&[(-0.7, 0.72), (0.0, -0.78), (0.7, 0.72)], false);
            line(&[(-0.34, 0.22), (0.34, 0.22)], false);
            let y = if ic == Icon::Underline { 0.95 } else { 0.0 };
            p.line_segment([u(-0.9, y), u(0.9, y)], Stroke::new(st.width * 1.9, col));
        }
        Icon::Marker => {
            line(&[(0.15, -0.9), (0.95, -0.1), (0.4, 0.45), (-0.4, -0.35)], true);
            line(&[(-0.4, -0.35), (0.4, 0.45), (-0.15, 0.6), (-0.55, 0.2)], true);
            line(&[(0.45, -0.6), (0.7, -0.35)], false);
            p.line_segment([u(-0.95, 0.92), u(0.35, 0.92)], Stroke::new(st.width * 2.2, Color32::from_rgb(255, 214, 64)));
        }
        Icon::Home => {
            line(&[(-0.95, -0.05), (0.0, -0.9), (0.95, -0.05)], false);
            line(&[(-0.65, -0.2), (-0.65, 0.85), (0.65, 0.85), (0.65, -0.2)], false);
            line(&[(-0.22, 0.85), (-0.22, 0.3), (0.22, 0.3), (0.22, 0.85)], false);
        }
        Icon::Grid => {
            for (x, y) in [(-0.45, -0.45), (0.45, -0.45), (-0.45, 0.45), (0.45, 0.45)] {
                circ(x, y, 0.3);
            }
        }
        Icon::Wrench => {
            // open-end wrench: thick handle to the lower right, open C head at the upper left
            p.line_segment([u(-0.1, -0.1), u(0.9, 0.9)], Stroke::new(st.width * 2.0, col));
            let head: Vec<(f32, f32)> = (0..=16).map(|k| {
                let a = (250.0 + 310.0 * k as f32 / 16.0).to_radians();
                (-0.42 + 0.44 * a.cos(), -0.42 + 0.44 * a.sin())
            }).collect();
            line(&head, false);
        }
        Icon::Search => {
            circ(-0.15, -0.15, 0.58);
            line(&[(0.27, 0.27), (0.9, 0.9)], false);
        }
        Icon::Page => {
            line(&[(-0.6, -0.9), (0.2, -0.9), (0.62, -0.48), (0.62, 0.9), (-0.6, 0.9)], true);
            line(&[(0.2, -0.9), (0.2, -0.48), (0.62, -0.48)], false);
        }
        Icon::Bookmark => line(&[(-0.52, -0.9), (0.52, -0.9), (0.52, 0.9), (0.0, 0.42), (-0.52, 0.9)], true),
        Icon::Bubble | Icon::Chat => {
            rr(-0.9, -0.75, 0.9, 0.5, 0.45);
            line(&[(-0.35, 0.5), (-0.55, 0.9), (0.05, 0.5)], false);
            for x in [-0.35, 0.0, 0.35] {
                line(&[(x, -0.28), (x, 0.08)], false);
            }
        }
        Icon::DocBar => {
            rr(-0.6, -0.9, 0.6, 0.9, 0.2);
            rr(-0.3, 0.1, 0.3, 0.5, 0.1);
        }
        Icon::Clip => {
            let v = arc(0.15, -0.3, 0.45, pi, 0.0);
            let mut pts = vec![(-0.3, 0.45)];
            pts.extend(v.iter().map(|q| (q.0 - 0.0, q.1)));
            pts.push((0.6, 0.3));
            let mut path = vec![(-0.3, 0.55), (-0.3, -0.3)];
            path.extend(arc(0.15, -0.3, 0.45, pi, 2.0 * pi));
            path.extend([(0.6, 0.45)]);
            path.extend(arc(0.1, 0.45, 0.5, 0.0, pi));
            path.extend([(-0.4, -0.2)]);
            line(&path, false);
        }
        Icon::Select => line(&[(-0.5, -0.85), (-0.5, 0.65), (-0.15, 0.32), (0.12, 0.92), (0.4, 0.8), (0.13, 0.22), (0.6, 0.2)], true),
        // the I-beam you get over text, so the button reads as "select text"
        Icon::TextSel => {
            line(&[(-0.45, -0.8), (0.45, -0.8)], false);
            line(&[(-0.45, 0.8), (0.45, 0.8)], false);
            line(&[(-0.45, -0.8), (-0.45, -0.5)], false);
            line(&[(0.45, -0.8), (0.45, -0.5)], false);
            line(&[(-0.45, 0.8), (-0.45, 0.5)], false);
            line(&[(0.45, 0.8), (0.45, 0.5)], false);
            line(&[(0.0, -0.62), (0.0, 0.62)], true);
        }
        Icon::HBox => {
            rr(-0.9, -0.9, 0.9, 0.9, 0.25);
            line(&[(-0.4, -0.5), (-0.4, 0.5)], false);
            line(&[(0.4, -0.5), (0.4, 0.5)], false);
            line(&[(-0.4, 0.0), (0.4, 0.0)], false);
        }
        Icon::TextT => {
            line(&[(-0.7, -0.7), (0.7, -0.7)], false);
            line(&[(0.0, -0.7), (0.0, 0.85)], false);
            line(&[(-0.3, 0.85), (0.3, 0.85)], false);
            line(&[(-0.7, -0.7), (-0.7, -0.35)], false);
            line(&[(0.7, -0.7), (0.7, -0.35)], false);
        }
        Icon::Pencil => {
            line(&[(-0.85, 0.85), (-0.7, 0.25), (0.35, -0.8), (0.8, -0.35), (-0.25, 0.7)], true);
            line(&[(-0.7, 0.25), (-0.25, 0.7)], false);
            line(&[(0.15, -0.6), (0.6, -0.15)], false);
        }
        Icon::Rect => rr(-0.75, -0.75, 0.75, 0.75, 0.15),
        Icon::Measure => {
            rr(-0.95, -0.5, 0.95, 0.5, 0.2);
            for x in [-0.55, -0.15, 0.25, 0.65] {
                line(&[(x, -0.5), (x, -0.1)], false);
            }
            line(&[(-0.95, 0.15), (0.95, 0.15)], false);
        }
        Icon::Face => {
            rr(-0.85, -0.85, 0.85, 0.85, 0.35);
            circ(-0.3, -0.2, 0.06);
            circ(0.3, -0.2, 0.06);
            line(&arc(0.0, 0.05, 0.45, 0.25, pi - 0.25), false);
        }
        Icon::Stamp => {
            circ(0.0, -0.5, 0.32);
            line(&[(0.0, -0.18), (0.0, 0.2)], false);
            line(&[(-0.6, 0.2), (0.6, 0.2), (0.6, 0.5), (-0.6, 0.5)], true);
            line(&[(-0.85, 0.85), (0.85, 0.85)], false);
        }
        Icon::Sign => {
            let v: Vec<(f32, f32)> = (0..=24).map(|k| { let t = k as f32 / 24.0; (-0.2 + t * 1.1, 0.35 - (t * 7.0).sin() * 0.25 * (1.0 - t)) }).collect();
            line(&v, false);
            line(&[(-0.9, -0.5), (-0.5, -0.1)], false);
            line(&[(-0.5, -0.5), (-0.9, -0.1)], false);
            line(&[(-0.9, 0.7), (0.9, 0.7)], false);
        }
        Icon::StrokeW | Icon::SquareS | Icon::TriS | Icon::Star | Icon::SelBox | Icon::SortUp | Icon::SortDn | Icon::PgBrk | Icon::FileAdd | Icon::Adjust | Icon::RectS | Icon::PentS => {}
        Icon::Plus | Icon::PlusC => {
            line(&[(-0.7, 0.0), (0.7, 0.0)], false);
            line(&[(0.0, -0.7), (0.0, 0.7)], false);
        }
        Icon::Minus => line(&[(-0.7, 0.0), (0.7, 0.0)], false),
        Icon::Close => {
            line(&[(-0.6, -0.6), (0.6, 0.6)], false);
            line(&[(0.6, -0.6), (-0.6, 0.6)], false);
        }
        Icon::Max => rr(-0.6, -0.6, 0.6, 0.6, 0.08),
        Icon::Min => line(&[(-0.65, 0.0), (0.65, 0.0)], false),
        Icon::ChevL if !rtl() => line(&[(0.35, -0.7), (-0.35, 0.0), (0.35, 0.7)], false),
        Icon::ChevL => line(&[(-0.35, -0.7), (0.35, 0.0), (-0.35, 0.7)], false),
        Icon::ChevR if !rtl() => line(&[(-0.35, -0.7), (0.35, 0.0), (-0.35, 0.7)], false),
        Icon::ChevR => line(&[(0.35, -0.7), (-0.35, 0.0), (0.35, 0.7)], false),
        Icon::Undo => {
            line(&arc(0.05, 0.1, 0.65, -0.5 * pi, 0.9 * pi), false);
            line(&[(-0.1, -0.85), (-0.35, -0.55), (-0.05, -0.3)], false);
        }
        Icon::Redo => {
            line(&arc(-0.05, 0.1, 0.65, 1.5 * pi, 0.1 * pi), false);
            line(&[(0.1, -0.85), (0.35, -0.55), (0.05, -0.3)], false);
        }
        Icon::Gear => {
            p.circle_stroke(c, 0.55 * s, st);
            p.circle_stroke(c, 0.2 * s, st);
            for k in 0..8 {
                let a = k as f32 * std::f32::consts::TAU / 8.0;
                let d = Vec2::angled(a);
                p.line_segment([c + d * (0.55 * s), c + d * (0.88 * s)], st);
            }
        }
        Icon::Print => {
            rr(-0.85, -0.5, 0.85, 0.35, 0.1);
            rr(-0.45, -0.85, 0.45, -0.45, 0.05);
            rr(-0.45, 0.15, 0.45, 0.85, 0.05);
        }
        Icon::Save => {
            rr(-0.8, -0.8, 0.8, 0.8, 0.12);
            rr(-0.4, -0.8, 0.35, -0.3, 0.0);
            rr(-0.45, 0.1, 0.45, 0.8, 0.05);
        }
    }
}

fn shape_glyph(p: &egui::Painter, c: Pos2, r: f32, k: ShapeKind, col: Color32) {
    let st = Stroke::new(1.6_f32, col);
    let pt = |x: f32, y: f32| Pos2::new(c.x + x * r, c.y + y * r);
    match k {
        ShapeKind::Square => { p.rect_stroke(Rect::from_min_max(pt(-0.7, -0.7), pt(0.7, 0.7)), Rounding::same(2.0), st); }
        ShapeKind::Triangle => { p.add(egui::Shape::closed_line(vec![pt(-0.9, 0.7), pt(0.0, -0.8), pt(0.9, 0.7)], st)); }
        ShapeKind::Rectangle => { p.rect_stroke(Rect::from_min_max(pt(-0.9, -0.7), pt(0.9, 0.7)), Rounding::same(2.0), st); }
        ShapeKind::Oval => { p.add(egui::Shape::ellipse_stroke(c, Vec2::new(r * 0.95, r * 0.7), st)); }
        ShapeKind::Polygon => {
            let v: Vec<Pos2> = (0..5).map(|i| { let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::TAU / 5.0; c + Vec2::angled(a) * r }).collect();
            p.add(egui::Shape::closed_line(v, st));
        }
        ShapeKind::Line => { p.line_segment([pt(-0.9, 0.8), pt(0.9, -0.8)], st); }
        ShapeKind::Arrow => {
            p.line_segment([pt(-0.9, 0.8), pt(0.8, -0.7)], st);
            p.add(egui::Shape::line(vec![pt(0.1, -0.8), pt(0.85, -0.8), pt(0.85, -0.05)], st));
        }
        ShapeKind::Connected => { p.add(egui::Shape::line(vec![pt(-0.9, 0.7), pt(-0.3, -0.6), pt(0.3, 0.3), pt(0.9, -0.7)], st)); }
        ShapeKind::Cloud => {
            p.circle_stroke(pt(-0.4, 0.1), r * 0.45, st);
            p.circle_stroke(pt(0.1, -0.2), r * 0.55, st);
            p.circle_stroke(pt(0.5, 0.2), r * 0.4, st);
        }
    }
}

fn icon_btn_sz(ui: &mut egui::Ui, ic: Icon, on: bool, size: f32, s: f32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let ht = hov_t(ui.ctx(), resp.id.with("hv"), resp.hovered() && !on);
    if on {
        ui.painter().rect_filled(rect, Rounding::same(R_M), accent());
    } else if ht > 0.01 {
        ui.painter().rect_filled(rect, Rounding::same(R_M), c_border().gamma_multiply(ht));
    }
    paint_icon(ui.painter(), rect.center(), s, ic, if on { on_acc() } else { c_txt() });
    resp
}

/// One square icon button of the selection bar: 30 x 28, accent when the style is already on the selection.
fn tsel_btn(ui: &mut egui::Ui, ic: Icon, on: bool, tip: &str) -> bool {
    let (r, resp) = ui.allocate_exact_size(Vec2::new(30.0, 28.0), Sense::click());
    let ht = hov_t(ui.ctx(), resp.id.with("hv"), resp.hovered());
    let fill = if on { accent() } else if resp.is_pointer_button_down_on() { c_hover() } else { mixc(c_pop(), c_hover(), ht) };
    ui.painter().rect_filled(r, Rounding::same(R_S), fill);
    paint_icon(ui.painter(), r.center(), 8.5, ic, if on { on_acc() } else { c_txt() });
    resp.on_hover_text(tip).clicked()
}

fn icon_btn(ui: &mut egui::Ui, ic: Icon, on: bool) -> egui::Response {
    icon_btn_sz(ui, ic, on, 32.0, 9.5)
}

impl App {
    fn settings_text(&self) -> String {
        let b = |v: bool| if v { "1" } else { "0" };
        let mut t = String::new();
        t.push_str(&format!("lang={}\ntheme={}\npaper={}\nnote_font={}\n", lang(), if theme_auto() { 3 } else { theme() }, PAPER_IX.with(|c| c.get()), NOTE_FONT.with(|c| c.get())));
        let fam = FAMS.with(|f| f.borrow().get(NOTE_FAM.with(|c| c.get())).map(|x| x.0.clone()).unwrap_or_default());
        t.push_str(&format!("note_fam={}\naccent={}\n", fam, accent_mode()));
        t.push_str(&format!("print_annots={}\nprint_ui={}\n", b(self.print_annots), self.print_ui));
        t.push_str(&format!("tog={}\nopts={}\n", self.set_tog.iter().map(|x| b(*x)).collect::<Vec<_>>().join(","), self.set_opts.iter().map(|x| b(*x)).collect::<Vec<_>>().join(",")));
        for (p, r) in self.doc_dirs.iter().rev().take(200) { t.push_str(&format!("docdir={}{}\n", if *r { "R" } else { "L" }, p.replace(['\n', '\r'], " "))); }
        for (p, z) in self.doc_zooms.iter().rev().take(200) { t.push_str(&format!("doczoom={:.3}|{}\n", z, p.replace(['\n', '\r'], " "))); }
        t.push_str(&format!("view_zoom={}\nalways_scale={}\nres_mode={}\nres_dpi={}\n", self.view_zoom, b(self.always_scale), self.res_mode, self.res_dpi));
        t.push_str(&format!("emoji={}\nanim={}\nnotify_default={}\nscroll_cont={}\nview_two={}\ncover_pg={}\nkeep_tool={}\nannot_open={}\nalign_auto={}\nmeas_unit={}\nmeas_color={},{},{}\n", b(self.emoji_on), ANIM_LV.with(|c| c.get()), b(self.def_notify), b(self.scroll_cont), b(self.view_two), b(self.cover_pg), b(self.keep_tool), b(self.annot_open), b(self.align_auto), self.meas_unit, self.meas_color.r(), self.meas_color.g(), self.meas_color.b()));
        t.push_str(&format!("mark_col={},{},{}\n", self.mark_col.r(), self.mark_col.g(), self.mark_col.b()));
        t.push_str(&format!("author={}\nhome_list={}\nhome_tab={}\nhome_old_first={}\n", self.author.replace('\n', " "), b(self.home_list), self.home_tab, b(self.home_old_first)));
        for d in &self.docs {
            let p = d.path.to_string_lossy().to_string();
            if !p.contains('\n') {
                t.push_str(&format!("tab={}\n", p));
            }
        }
        t.push_str(&format!("active={}\n", match self.active { Some(a) => a.to_string(), None => "home".to_string() }));
        t
    }

    /// Settings that belong to the app itself, plus the tabs that were open last time.
    fn apply_saved(&mut self) {
        let kv = read_settings();
        let flags = |v: &str| -> Vec<bool> { v.split(',').map(|x| x.trim() == "1").collect() };
        if let Some(v) = setting(&kv, "tog") {
            for (i, x) in flags(v).into_iter().enumerate().take(3) { self.set_tog[i] = x; }
        }
        if let Some(v) = setting(&kv, "opts") {
            for (i, x) in flags(v).into_iter().enumerate().take(5) { self.set_opts[i] = x; }
            // both switches are read exactly as saved: neither is recomputed from the other, so a launch can
            // never change what she set
        }
        if let Some(v) = setting(&kv, "print_annots") { self.print_annots = v.trim() == "1"; }
        if let Some(v) = setting(&kv, "print_ui") { self.print_ui = v.trim().parse::<u8>().unwrap_or(0).min(1); }
        if let Some(_v) = setting(&kv, "emoji") { self.emoji_on = true; }
        if let Some(v) = setting(&kv, "notify_default") { self.def_notify = v.trim() == "1"; }
        for (k, v) in kv.iter() {
            if k == "doczoom" {
                if let Some((z, p)) = v.split_once('|') {
                    if let Ok(z) = z.parse::<f32>() { if !self.doc_zooms.iter().any(|(q, _)| q == p) { self.doc_zooms.insert(0, (p.to_string(), z.clamp(0.3, 4.0))); } }
                }
            }
            if k == "docdir" && v.len() > 1 {
                let (h, p) = v.split_at(1);
                if !self.doc_dirs.iter().any(|(q, _)| q == p) { self.doc_dirs.insert(0, (p.to_string(), h == "R")); }
            }
        }
        if let Some(v) = setting(&kv, "scroll_cont") { self.scroll_cont = v.trim() == "1"; }
        if let Some(v) = setting(&kv, "keep_tool") { self.keep_tool = v.trim() == "1"; }
        if let Some(v) = setting(&kv, "annot_open") { self.annot_open = v.trim() == "1"; }
        if let Some(v) = setting(&kv, "view_zoom") { self.view_zoom = v.trim().parse::<u8>().unwrap_or(0).min(3); }
        if let Some(v) = setting(&kv, "always_scale") { self.always_scale = v.trim() == "1"; }
        if let Some(v) = setting(&kv, "res_mode") { self.res_mode = v.trim().parse::<u8>().unwrap_or(0).min(2); }
        if let Some(v) = setting(&kv, "res_dpi") { self.res_dpi = v.trim().parse::<f32>().unwrap_or(96.0).clamp(50.0, 300.0); self.res_txt = format!("{}", self.res_dpi as u32); }
        if let Some(v) = setting(&kv, "align_auto") { self.align_auto = v.trim() != "0"; }
        if let Some(v) = setting(&kv, "view_two") { self.view_two = v.trim() == "1"; }
        if let Some(v) = setting(&kv, "cover_pg") { self.cover_pg = v.trim() == "1"; }
        if let Some(v) = setting(&kv, "meas_unit") { self.meas_unit = v.trim().parse::<u8>().unwrap_or(0).min(2); }
        if let Some(v) = setting(&kv, "meas_color") {
            let p: Vec<u8> = v.split(',').filter_map(|x| x.trim().parse::<u8>().ok()).collect();
            if p.len() == 3 { self.meas_color = Color32::from_rgb(p[0], p[1], p[2]); }
        }
        if let Some(v) = setting(&kv, "mark_col") {
            let p: Vec<u8> = v.split(',').filter_map(|x| x.trim().parse::<u8>().ok()).collect();
            if p.len() == 3 { self.mark_col = Color32::from_rgb(p[0], p[1], p[2]); }
        }
        if let Some(v) = setting(&kv, "author") { self.author = v.chars().take(40).collect(); pdfinc::set_author(&self.author); }
        if let Some(v) = setting(&kv, "home_list") { self.home_list = v.trim() == "1"; }
        if let Some(v) = setting(&kv, "home_tab") { self.home_tab = v.trim().parse::<usize>().unwrap_or(0).min(1); }
        if let Some(v) = setting(&kv, "home_old_first") { self.home_old_first = v.trim() == "1"; }
        let saved_recents = self.recents.clone();
        for (k, v) in kv.iter() {
            if k == "tab" && self.set_opts[2] {
                let p = PathBuf::from(v);
                if p.is_file() && !self.docs.iter().any(|d| d.path == p) {
                    self.open(p);
                }
            }
        }
        self.recents = saved_recents;
        if self.set_opts[1] {
            // drop recent files that no longer exist; the file checks run off the UI thread
            let list: Vec<PathBuf> = self.recents.iter().map(|r| r.path.clone()).collect();
            let slot = self.rc_clean.clone();
            self.rc_wait = true;
            std::thread::spawn(move || {
                let keep: Vec<PathBuf> = list.into_iter().filter(|p| p.exists()).collect();
                if let Ok(mut g) = slot.lock() { *g = Some(keep); }
            });
        }
        match setting(&kv, "active") {
            Some("home") | None => { if !self.docs.is_empty() { self.active = None; } }
            Some(a) => {
                if let Ok(n) = a.trim().parse::<usize>() {
                    if !self.docs.is_empty() { self.active = Some(n.min(self.docs.len() - 1)); }
                }
            }
        }
    }

    /// Small non-blocking notice at startup when "notify me" is on and ypdf is not the default PDF app.
    /// Also re-checks the default when the window gets focus back (after the Windows Settings page).
    /// Asks for the reading direction when two-page view is on and the open file does not say.
    fn dir_notice(&mut self, ctx: &egui::Context) {
        let Some(d) = self.active else { return };
        if !self.view_two || self.docs[d].dir.is_some() || self.docs[d].dir_asked || self.organizer || self.settings_open { return; }
        let mut act = 0u8;
        AnimArea::new("dirnotice").anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -20.0)).order(egui::Order::Foreground).show(ctx, |ui| {
            egui::Frame::none().fill(pick3((44, 44, 44), (252, 252, 252), (32, 32, 36))).rounding(Rounding::same(R_M)).stroke(Stroke::new(1.0_f32, c_border())).inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                vid(ui, |ui| {
                    wl_text(ui, &Logical::key("This file does not say its reading direction. Which way do its pages read?"), 13.5, |t| egui::RichText::new(t).size(13.5).color(c_txt()));
                    ui.add_space(8.0);
                    hz(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        if fl_button(ui, &tr("Right to left"), true, 150.0).clicked() { act = 1; }
                        if fl_button(ui, &tr("Left to right"), true, 150.0).clicked() { act = 2; }
                        if fl_button(ui, &tr("Close"), false, 80.0).clicked() { act = 3; }
                    });
                });
            });
        });
        if act == 1 || act == 2 {
            let r = act == 1;
            self.docs[d].dir = Some(r);
            let key = self.docs[d].path.to_string_lossy().to_string();
            self.doc_dirs.retain(|(p, _)| *p != key);
            self.doc_dirs.push((key, r));
            if self.doc_dirs.len() > 200 { self.doc_dirs.remove(0); }
        }
        if act == 3 { self.docs[d].dir_asked = true; }
    }

    fn default_notice(&mut self, ctx: &egui::Context) {
        if self.rc_wait {
            let got = self.rc_clean.try_lock().ok().and_then(|mut g| g.take());
            match got {
                Some(keep) => { self.rc_wait = false; let n = self.recents.len(); self.recents.retain(|r| keep.contains(&r.path)); if self.recents.len() != n { save_recents(&self.recents); } }
                None => ctx.request_repaint_after(std::time::Duration::from_millis(250)),
            }
        }
        let foc = ctx.input(|i| i.focused);
        if foc && !self.def_focus { defapp::check_async(ctx); }
        self.def_focus = foc;
        if !self.def_notify || self.def_dismissed || self.settings_open || defapp::STATE.load(std::sync::atomic::Ordering::Relaxed) != 2 { return; }
        let txt = tr_inner("%s is not the default PDF application.", false).replace("%s", "ypdf");
        let mut act = 0u8;
        AnimArea::new("defnotice").anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -20.0)).order(egui::Order::Foreground).show(ctx, |ui| {
            egui::Frame::none().fill(pick3((44, 44, 44), (252, 252, 252), (32, 32, 36))).rounding(Rounding::same(R_M)).stroke(Stroke::new(1.0_f32, c_border())).shadow(bar_shadow()).inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                vid(ui, |ui| {
                    hz(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 12.0;
                        wl_text(ui, &Logical::text(&txt), 13.5, |t| egui::RichText::new(t).size(13.5).color(c_txt()));
                        if fl_button(ui, &tr("Make default"), true, 130.0).clicked() { act = 1; }
                        if fl_button(ui, &tr("Close"), false, 80.0).clicked() { act = 2; }
                    });
                });
            });
        });
        if act == 1 { defapp::make_default(ctx); self.def_hint = true; self.def_dismissed = true; }
        if act == 2 { self.def_dismissed = true; }
    }

    /// Writes the settings file now instead of on the next change, so a value set while the app is closing
    /// is on disk before the window goes away.
    fn write_settings_now(&self) {
        LAST_SAVED.with(|l| l.borrow_mut().clear());
        self.persist_settings();
    }

    fn persist_settings(&self) {
        let t = self.settings_text();
        let same = LAST_SAVED.with(|l| *l.borrow() == t);
        if !same {
            let f = settings_file();
            if let Some(d) = f.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = write_atomic(&f, t.as_bytes());
            LAST_SAVED.with(|l| *l.borrow_mut() = t);
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, f: &mut eframe::Frame) {
        struct FG(std::time::Instant, String);
        impl Drop for FG { fn drop(&mut self) { if self.0.elapsed().as_millis() > 40 { tlog(&format!("slow frame {:?} [{}]", self.0.elapsed(), self.1)); } } }
        let _fg = if tlog_on() { Some(FG(std::time::Instant::now(), format!("organizer={} plan={} thumbs={} tex={} wanted={} busy={}", self.organizer, self.org_plan.len(), self.thumbs.len(), self.tex.len(), self.wanted.len(), self.org_ins_rx.is_some()))) } else { None };
        { thread_local!(static FRM: std::cell::Cell<u8> = std::cell::Cell::new(0)); let n = FRM.with(|c| c.get()); if n < 3 { FRM.with(|c| c.set(n + 1)); apply_theme(ctx); } }
        if let Some(msg) = print_modern::take_result() { self.status = msg; }
        if print_modern::watchdog() == Some(true) { self.print_after_modern_timeout(); }
        if !self.organizer { self.org_ext_unload(); }
        if theme_auto() {
            let eff = resolve_auto_theme(ctx.system_theme().map(|t| t == egui::Theme::Light));
            if eff != theme() { THEME.with(|t| t.set(eff)); apply_theme(ctx); }
        }
        anim_frame_begin();
        self.update_inner(ctx, f);
        self.persist_settings();
        self.publish_wanted();
    }
}

impl App {
    fn update_inner(&mut self, ctx: &egui::Context, f: &mut eframe::Frame) {
        if self.hwnd == 0 {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(h) = f.window_handle() {
                if let RawWindowHandle::Win32(w) = h.as_raw() {
                    self.hwnd = w.hwnd.get();
                }
            }
        }
        round_corners_once();
        // dropped files
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        for p in dropped {
            self.open(p);
        }
        self.poll_open(ctx);
        self.poll_renders(ctx);
        self.step_search(ctx);
        let mut close_tab = None;

        // ---- top bar
        egui::TopBottomPanel::top("bar").exact_height(38.0).frame(egui::Frame::none().fill(c_bar())).show(ctx, |ui| {
            let full = ui.max_rect();
            let drag = ui.interact(full, egui::Id::new("drag"), Sense::click_and_drag());
            if drag.drag_started() {
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            if drag.double_clicked() {
                self.maximized = !self.maximized;
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.maximized));
            }
            ui.allocate_new_ui(egui::UiBuilder::new().max_rect(full.shrink2(Vec2::new(8.0, 4.0))), |ui| {
                hzc(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if icon_btn(ui, Icon::Home, self.active.is_none()).on_hover_text(tr("Home")).clicked() {
                        self.active = None;
                    }
                    if icon_btn(ui, Icon::Print, false).on_hover_text(tr("Print (Ctrl+P)")).clicked() {
                        self.print_now();
                    }
                    for i in 0..self.docs.len() {
                        let label = sh(&self.docs[i].title);
                        let shown: String = if label.chars().count() > 22 { label.chars().take(22).collect::<String>() + "..." } else { label };
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(190.0, 30.0), Sense::click());
                        let on = self.active == Some(i);
                        let tht = hov_t(ui.ctx(), resp.id.with("hv"), resp.hovered() && !on);
                        ui.painter().rect_filled(rect, Rounding::same(R_S), if on { c_tab_on() } else { mixc(c_tab_off(), c_hover(), tht) });
                        ui.painter().text(if rtl() { rect.right_center() - Vec2::new(10.0, 0.0) } else { rect.left_center() + Vec2::new(10.0, 0.0) }, ax(Align2::LEFT_CENTER), shown, FontId::proportional(12.5), if on { c_txt() } else { c_muted() });
                        let x = Rect::from_center_size(if rtl() { rect.left_center() + Vec2::new(14.0, 0.0) } else { rect.right_center() - Vec2::new(14.0, 0.0) }, Vec2::splat(18.0));
                        paint_icon(ui.painter(), x.center(), 5.5, Icon::Close, c_muted());
                        if resp.clicked() {
                            if ui.input(|i| i.pointer.interact_pos()).map_or(false, |p| x.contains(p)) {
                                close_tab = Some(i);
                            } else {
                                self.active = Some(i);
                            }
                        }
                    }
                    if icon_btn(ui, Icon::Plus, false).on_hover_text(tr("Open a PDF")).clicked() {
                        self.pick();
                    }
                });
            });
            // native-looking caption buttons: 46x32, 1 px glyphs, flush with the window corner
            {
                let (bw, bh) = (46.0f32, 32.0f32);
                let top = full.top();
                let x0 = |k: usize| if rtl() { full.left() + bw * k as f32 } else { full.right() - bw * (k as f32 + 1.0) };
                for k in 0..3usize {
                    // k = 0 close, 1 maximize, 2 minimize
                    let r = Rect::from_min_size(Pos2::new(x0(k), top), Vec2::new(bw, bh));
                    let resp = ui.interact(r, egui::Id::new(("caption", k)), Sense::click());
                    let hov = resp.hovered();
                    let red = k == 0 && hov;
                    if red {
                        ui.painter().rect_filled(r, Rounding::ZERO, Color32::from_rgb(232, 17, 35));
                    } else if hov {
                        ui.painter().rect_filled(r, Rounding::ZERO, if theme() == 1 { Color32::from_black_alpha(18) } else { Color32::from_white_alpha(22) });
                    }
                    let col = if red { Color32::WHITE } else { c_txt() };
                    let ppp = ctx.pixels_per_point();
                    let n = (ppp.round().max(1.0)) as i32; // physical px per glyph unit (1 px at 100%)
                    let u = 1.0 / ppp;
                    let cx = (r.center().x * ppp).round();
                    let cy = (r.center().y * ppp).round();
                    let p = ui.painter();
                    let px = |x: f32, y: f32, w: f32, h: f32| {
                        p.rect_filled(Rect::from_min_size(Pos2::new((cx + x) * u, (cy + y) * u), Vec2::new(w * u, h * u)), Rounding::ZERO, col);
                    };
                    let half = (5 * n) as f32; // glyph spans 10 logical px
                    let t = 1.0f32.max(ppp.round()) ; // stroke thickness in physical px (1 logical px)
                    let _ = t;
                    match k {
                        0 => {
                            let steps = 10 * n + 1;
                            for q in 0..steps {
                                let a = -half + q as f32;
                                px(a, a, 1.0, 1.0);
                                px(a, -a, 1.0, 1.0);
                            }
                        }
                        1 => {
                            let sq = |x: f32, y: f32, sz: f32| {
                                px(x, y, sz, 1.0);
                                px(x, y + sz - 1.0, sz, 1.0);
                                px(x, y, 1.0, sz);
                                px(x + sz - 1.0, y, 1.0, sz);
                            };
                            if self.maximized {
                                let sz = 8.0 * n as f32;
                                sq(-half, -half + 2.0 * n as f32, sz);
                                let o = 2.0 * n as f32;
                                px(-half + o, -half, sz, 1.0);
                                px(-half + o + sz - 1.0, -half, 1.0, o + 1.0);
                            } else {
                                sq(-half, -half, 10.0 * n as f32 + 1.0);
                            }
                        }
                        _ => { px(-half, 0.0, 10.0 * n as f32 + 1.0, 1.0); }
                    }
                    if resp.clicked() {
                        match k {
                            0 => { self.request_quit(ctx); }
                            1 => {
                                self.maximized = !self.maximized;
                                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.maximized));
                            }
                            _ => { ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true)); }
                        }
                    }
                }
            }
        });
        if let Some(i) = close_tab {
            if doc_dirty(&self.docs[i]) {
                self.close_dlg = Some((self.docs[i].uid, false));
                close_tab = None;
            }
        }
        if let Some(i) = close_tab {
            self.close_doc_at(i);
        }

        // ---- left rail
        if self.active.is_some() { side_panel("rail").exact_width(54.0).resizable(false).frame(egui::Frame::none().fill(c_rail())).show(ctx, |ui| {
            ui.add_space(10.0);
            ui.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = 16.0;
                if icon_btn_sz(ui, Icon::Wrench, self.organizer, 40.0, 9.5).on_hover_text(tr("Organize pages")).clicked() && self.active.is_some() {
                    self.organizer = !self.organizer;
                }
                let (sr, _) = ui.allocate_exact_size(Vec2::new(30.0, 1.0), Sense::hover());
                ui.painter().rect_filled(sr, Rounding::ZERO, c_hover());
                for (ic, sd, tip) in [(Icon::Search, Side::Search, "Search"), (Icon::Page, Side::Thumbs, "Thumbnails"), (Icon::Bookmark, Side::Bookmarks, "Bookmarks"), (Icon::ListD, Side::Outline, "Outline"), (Icon::Bubble, Side::Comments, "Comments")] {
                    let on = self.side == sd && !self.organizer;
                    if icon_btn_sz(ui, ic, on, 40.0, 9.5).on_hover_text(tr(tip)).clicked() {
                        self.organizer = false;
                        self.side = if self.side == sd { Side::None } else { sd };
                        if self.side == Side::Bookmarks {
                            if let Some(d) = self.active {
                                self.load_bookmarks(d);
                            }
                        }
                        if self.side == Side::Outline {
                            if let Some(d) = self.active {
                                self.load_outline(d);
                            }
                        }
                    }
                }
            });
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                ui.add_space(10.0);
                if icon_btn_sz(ui, Icon::Gear, self.settings_open, 40.0, 9.5).on_hover_text(tr("Preferences")).clicked() {
                    self.settings_open = !self.settings_open;
                }
            });
        }); }
        self.settings_popup(ctx);
        // the yellow hits belong to the search panel: closing it takes them off the pages
        if self.side != Side::Search && !self.search_hits.is_empty() { self.clear_search(); }

        // ---- thumbnails
        if self.side == Side::Thumbs && !self.organizer {
            if let Some(d) = self.active {
                side_panel("sidepanel").default_width(250.0).width_range(170.0..=520.0).resizable(true).frame(egui::Frame::none().fill(c_panel())).show(ctx, |ui| { vroot(ui, |ui| {
                    ui.add_space(8.0);
                    hz(ui, |ui| {
                        ui.add_space(8.0);
                        ui.label(egui::RichText::new(tr("Thumbnails")).size(12.5).strong().color(c_txt()));
                    });
                    ui.add_space(6.0);
                    let n = self.docs[d].sizes.len();
                    let cur = self.docs[d].current;
                    rs_rows(ui, "k1810", egui::ScrollArea::vertical().auto_shrink([false, false]), 190.0, n, |ui, range| {
                        for i in range {
                            let (w, h) = self.docs[d].sizes[i];
                            let tw = (ui.available_width() * 0.6).clamp(70.0, 130.0);
                            let th = (tw * h / w).min(170.0);
                            let (row, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 190.0), Sense::click());
                            let r = Rect::from_center_size(row.center_top() + Vec2::new(0.0, 8.0 + th / 2.0), Vec2::new(tw, th));
                            if let Some(id) = self.thumb(ctx, d, i) {
                                ui.painter().image(id, r, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                            }
                            if i == cur {
                                ui.painter().rect_stroke(r.expand(2.0), Rounding::same(2.0), Stroke::new(2.0_f32, accent()));
                            }
                            ui.painter().text(Pos2::new(row.center().x, r.bottom() + 12.0), Align2::CENTER_CENTER, format!("{}", i + 1), FontId::proportional(11.0), c_muted());
                            if resp.clicked() {
                                self.docs[d].jump = Some(i);
                            }
                        }
                    });
                })});
            }
        }

        if !self.organizer {
            self.side_panel(ctx);
        }

        // ---- canvas
        egui::CentralPanel::default().frame(egui::Frame::none().fill(c_canvas())).show(ctx, |ui| {
            let area = ui.max_rect();
            match self.active {
                None => self.home(ui, ctx, area),
                Some(d) if self.organizer => self.organizer_ui(ui, ctx, d, area),
                Some(d) => self.view(ui, ctx, d, area),
            }
            if !(self.organizer && self.active.is_some()) {
                self.overlays(ctx, area);
            } else {
                self.note_editor(ctx);
                // the page organizer replaces the overlays, but the unsaved-changes prompt, window close and Save must still work here
                self.unsaved_flow(ctx);
                self.home_menu(ctx);
                if let Some(d) = self.active {
                    if self.close_dlg.is_none() && self.save_dlg.is_none() && self.home_ren.is_none() && self.home_info.is_none() && !self.org_cancel_ask {
                        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::Z)) || ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Y)) { self.org_undo_redo(d, true); }
                        else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Z)) { self.org_undo_redo(d, false); }
                    }
                }
                if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S)) {
                    if let Some(d) = self.active { if d < self.docs.len() { self.save_dlg = Some(d); } }
                }
                self.save_dialog(ctx);
                self.org_cancel_dialog(ctx);
                self.org_ins_dialog(ctx);
            }
        });
    }
}

impl App {
    fn home(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, area: Rect) {
        ui.painter().rect_filled(area, Rounding::ZERO, c_panel());
        let dark = c_txt();
        let bh = 44.0;
        let m = |r: Rect| mr(area, r);
        // tabs
        let mut x = area.min.x + 32.0;
        for (k, name) in ["Recent", "Starred"].iter().enumerate() {
            let r = m(Rect::from_min_size(Pos2::new(x, area.min.y + 24.0), Vec2::new(104.0, bh)));
            let resp = ui.interact(r, egui::Id::new(("hometab", k)), Sense::click());
            if self.home_tab == k {
                ui.painter().rect_filled(r, Rounding::same(R_M), c_hover());
            } else if resp.hovered() {
                ui.painter().rect_filled(r, Rounding::same(R_M), c_hover().gamma_multiply(0.5));
            }
            if k == 1 {
                paint_icon(ui.painter(), Pos2::new(if rtl() { r.max.x - 18.0 } else { r.min.x + 18.0 }, r.center().y), 6.5, Icon::Star, dark);
                ui.painter().text(Pos2::new(r.center().x + sx(10.0), r.center().y), Align2::CENTER_CENTER, tr(name), FontId::proportional(16.0), dark);
            } else {
                ui.painter().text(r.center(), Align2::CENTER_CENTER, tr(name), FontId::proportional(16.0), dark);
            }
            if resp.clicked() {
                self.home_tab = k;
            }
            x += 112.0;
        }
        // view mode and sort buttons
        {
            let sb = m(Rect::from_min_size(Pos2::new(area.max.x - 152.0 - 48.0, area.min.y + 24.0), Vec2::new(44.0, bh)));
            let sresp = ui.interact(sb, egui::Id::new("homesort"), Sense::click()).on_hover_text(if self.home_old_first { tr("Oldest first") } else { tr("Newest first") });
            if sresp.hovered() { ui.painter().rect_filled(sb, Rounding::same(R_M), c_hover()); }
            paint_icon(ui.painter(), sb.center(), 7.5, if self.home_old_first { Icon::SortUp } else { Icon::SortDn }, dark);
            if sresp.clicked() { self.home_old_first = !self.home_old_first; }
            let vb = sb.translate(Vec2::new(sx(-48.0), 0.0));
            let vresp = ui.interact(vb, egui::Id::new("homeview"), Sense::click()).on_hover_text(if self.home_list { tr("View as thumbnails") } else { tr("View as list") });
            if vresp.hovered() { ui.painter().rect_filled(vb, Rounding::same(R_M), c_hover()); }
            paint_icon(ui.painter(), vb.center(), 7.5, if self.home_list { Icon::Grid } else { Icon::ListD }, dark);
            if vresp.clicked() { self.home_list = !self.home_list; }
            let qb = vb.translate(Vec2::new(sx(-48.0), 0.0));
            let qresp = ui.interact(qb, egui::Id::new("homesearch"), Sense::click()).on_hover_text(tr("Search"));
            if qresp.hovered() || self.home_search { ui.painter().rect_filled(qb, Rounding::same(R_M), c_hover()); }
            paint_icon(ui.painter(), qb.center(), 7.5, Icon::Search, dark);
            if qresp.clicked() {
                self.home_search = !self.home_search;
                if !self.home_search { self.home_q.clear(); }
                else { ctx.data_mut(|d| d.insert_temp(egui::Id::new("homeq_focus"), true)); }
            }
            let gb = qb.translate(Vec2::new(sx(-48.0), 0.0));
            let gresp = ui.interact(gb, egui::Id::new("homegear"), Sense::click()).on_hover_text(tr("Preferences"));
            if gresp.hovered() || self.settings_open { ui.painter().rect_filled(gb, Rounding::same(R_M), c_hover()); }
            paint_icon(ui.painter(), gb.center(), 7.5, Icon::Gear, dark);
            if gresp.clicked() { self.settings_open = !self.settings_open; }
        }
        let soff = if self.home_search { 56.0 } else { 0.0 };
        if self.home_search {
            let fw = (area.width() - 64.0).min(460.0);
            let fr = m(Rect::from_min_size(Pos2::new(area.min.x + 32.0, area.min.y + 80.0), Vec2::new(fw, 32.0)));
            let hint = tr("Search files");
            let mut so = aredit::Opts::new(FontId::proportional(14.0), dark);
            so.rect = Some(fr);
            so.margin = Vec2::new(36.0, 6.0);
            so.fluent = Some(accent());
            so.hint = &hint;
            so.hint_color = c_muted();
            so.ui_rtl = rtl();
            so.fill = Some(c_pop());
            so.stroke = Some(Stroke::new(1.0_f32, c_border()));
            so.focus_stroke = Some(Stroke::new(1.0_f32, accent()));
            let fk = egui::Id::new("homeq_focus");
            if ctx.data_mut(|d| d.get_temp::<bool>(fk)).unwrap_or(false) {
                so.request_focus = true;
                ctx.data_mut(|d| d.remove::<bool>(fk));
            }
            fluent_box(&mut so);
            let _ = aredit::edit(ui, egui::Id::new("home_q_te"), &mut self.home_q, &so);
            paint_icon(ui.painter(), Pos2::new(if rtl() { fr.max.x - 18.0 } else { fr.min.x + 18.0 }, fr.center().y), 6.0, Icon::Search, c_muted());
        }
        // open file button
        let ob = m(Rect::from_min_size(Pos2::new(area.max.x - 152.0, area.min.y + 24.0), Vec2::new(132.0, bh)));
        let resp = ui.interact(ob, egui::Id::new("openbtn"), Sense::click());
        ui.painter().rect_filled(ob, Rounding::same(R_M), if resp.hovered() { accent().gamma_multiply(0.9) } else { accent() });
        paint_icon(ui.painter(), Pos2::new(if rtl() { ob.max.x - 22.0 } else { ob.min.x + 22.0 }, ob.center().y), 7.5, Icon::FolderOpen, on_acc());
        ui.painter().text(Pos2::new(ob.center().x + sx(12.0), ob.center().y), Align2::CENTER_CENTER, tr("Open File"), FontId::proportional(13.0), on_acc());
        if resp.clicked() {
            self.pick();
        }
        // cards
        let hq = self.home_q.trim().to_lowercase();
        let mut list: Vec<Recent> = self.recents.iter().filter(|r| (self.home_tab == 0 || r.starred) && (hq.is_empty() || r.path.file_name().map_or(false, |n| n.to_string_lossy().to_lowercase().contains(&hq)))).cloned().collect();
        if self.home_old_first { list.reverse(); }
        let list_mode = self.home_list;
        let (cw, ch, gap) = if list_mode { (area.width() - 64.0, 72.0, 8.0) } else { (190.0, 250.0, 16.0) };
        let cols = if list_mode { 1 } else { (((area.width() - 64.0) / (cw + gap)).floor() as usize).max(1) };
        let mut toggle = None;
        let mut open = None;
        let mut ctx_new: Option<(PathBuf, Pos2)> = None;
        let mut covers_left = 3;
        for (k, rc) in list.iter().enumerate() {
            let (row, col) = (k / cols, k % cols);
            let r = m(Rect::from_min_size(Pos2::new(area.min.x + 32.0 + col as f32 * (cw + gap), area.min.y + 92.0 + soff + row as f32 * (ch + gap)), Vec2::new(cw, ch)));
            if r.min.y > area.max.y {
                break;
            }
            let resp = ui.interact(r, egui::Id::new(("card", k)), Sense::click());
            let light = theme() == 1;
            ui.painter().rect_filled(r, Rounding::same(R_M), if light { if resp.hovered() { Color32::from_rgb(232, 241, 252) } else { Color32::WHITE } } else if resp.hovered() { c_hover() } else { c_pop() });
            if light { ui.painter().rect_stroke(r, Rounding::same(R_M), Stroke::new(1.0_f32, if resp.hovered() { accent() } else { Color32::from_rgb(176, 176, 176) })); }
            let info_col = if light { Color32::from_rgb(64, 64, 64) } else { c_muted() };
            let name = rc.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            let shown = if list_mode { fit_name(ctx, &name, cw - 64.0 - 60.0, 14.0) } else { sh(&if name.chars().count() > 26 { name.chars().take(26).collect::<String>() + "..." } else { name.clone() }) };
            let name_rtl = arabic::has_arabic(&name) || rtl();
            let mb = rc.size as f32 / 1048576.0;
            let info = format!("{}/{} | {:.1} MB", rc.page + 1, rc.total, mb);
            let star = if list_mode { Rect::from_center_size(Pos2::new(if rtl() { r.min.x + 28.0 } else { r.max.x - 28.0 }, r.center().y), Vec2::splat(24.0)) } else { Rect::from_center_size(Pos2::new(if rtl() { r.min.x + 18.0 } else { r.max.x - 18.0 }, r.min.y + 58.0), Vec2::splat(20.0)) };
            if list_mode {
                let tx0 = if rtl() { r.max.x - 64.0 } else { r.min.x + 64.0 };
                let (al, tx) = if name_rtl { (Align2::RIGHT_TOP, r.max.x - 64.0) } else { (Align2::LEFT_TOP, tx0) };
                ui.painter().text(Pos2::new(tx, r.min.y + 16.0), al, shown, FontId::proportional(14.0), dark);
                ui.painter().text(Pos2::new(tx0, r.min.y + 42.0), ax(Align2::LEFT_TOP), info, FontId::proportional(11.5), info_col);
            } else {
                let (al, tx) = if name_rtl { (Align2::RIGHT_TOP, r.max.x - 12.0) } else { (Align2::LEFT_TOP, r.min.x + 12.0) };
                ui.painter().text(Pos2::new(tx, r.min.y + 14.0), al, shown, FontId::proportional(12.5), dark);
                ui.painter().text(Pos2::new(if rtl() { r.max.x - 12.0 } else { r.min.x + 12.0 }, r.min.y + 52.0), ax(Align2::LEFT_TOP), info, FontId::proportional(11.0), info_col);
            }
            if resp.secondary_clicked() {
                if let Some(p) = ctx.input(|i| i.pointer.interact_pos()) { ctx_new = Some((rc.path.clone(), p)); }
            }
            let sresp = ui.interact(star, egui::Id::new(("star", k)), Sense::click());
            {
                let sc = star.center();
                let colr = if rc.starred { Color32::from_rgb(240, 190, 30) } else { info_col };
                if !(rc.starred && seg_glyph(ui.painter(), sc, 7.2 * 2.2, '\u{E735}', colr)) {
                    paint_icon(ui.painter(), sc, 7.2, Icon::Star, colr);
                }
            }
            if sresp.clicked() {
                toggle = Some(rc.path.clone());
            } else if resp.clicked() {
                open = Some(rc.path.clone());
            }
            // cover
            if !self.covers.contains_key(&rc.path) && covers_left > 0 && self.pdfium.is_ok() {
                covers_left -= 1;
                let mut img = None;
                if let Ok(p) = &self.pdfium {
                    if let Ok(doc) = p.load_pdf_from_file(&rc.path, None) {
                        if let Ok(pg) = doc.pages().get(0) {
                            if let Ok(b) = pg.render_with_config(&PdfRenderConfig::new().set_target_width(300)) {
                                if let Ok(di) = b.as_image() {
                                    let rg = di.to_rgba8();
                                    img = Some(egui::ColorImage::from_rgba_unmultiplied([rg.width() as usize, rg.height() as usize], rg.as_raw()));
                                }
                            }
                        }
                    }
                }
                let ci = img.unwrap_or_else(|| egui::ColorImage::new([4, 4], Color32::from_gray(220)));
                let t = ctx.load_texture(format!("cov{k}"), ci, egui::TextureOptions::LINEAR);
                self.covers.insert(rc.path.clone(), t);
                ctx.request_repaint();
            }
            if let Some(t) = self.covers.get(&rc.path) {
                let sz = t.size_vec2();
                let maxr = if list_mode { mr(r, Rect::from_min_max(Pos2::new(r.min.x + 10.0, r.min.y + 8.0), Pos2::new(r.min.x + 54.0, r.max.y - 8.0))) } else { Rect::from_min_max(Pos2::new(r.min.x + 12.0, r.min.y + 82.0), Pos2::new(r.max.x - 12.0, r.max.y - 8.0)) };
                let sc = (maxr.width() / sz.x).min(maxr.height() / sz.y);
                let mut ir = Rect::from_min_size(maxr.min, sz * sc);
                if rtl() { ir = ir.translate(Vec2::new(maxr.width() - ir.width(), 0.0)); }
                ui.painter().image(t.id(), ir, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                if light { ui.painter().rect_stroke(ir, Rounding::same(2.0), Stroke::new(1.0_f32, Color32::from_rgb(150, 150, 150))); }
            }
        }
        let had_new = ctx_new.is_some();
        if had_new { self.home_ctx = ctx_new; }
        if self.home_ctx.is_some() && (toggle.is_some() || open.is_some()) && !had_new {
            // a click on a card while the menu is open only dismisses the menu
            toggle = None;
            open = None;
            self.home_ctx = None;
        }
        if let Some(p) = toggle {
            if let Some(r) = self.recents.iter_mut().find(|r| r.path == p) {
                r.starred = !r.starred;
            }
            save_recents(&self.recents);
        } else if let Some(p) = open {
            if let Some(i) = self.docs.iter().position(|d| d.path == p) {
                self.active = Some(i);
            } else {
                self.open(p);
            }
        }
        if !list.is_empty() {
            if let Some(e) = &self.error {
                ui.painter().text(Pos2::new(area.center().x, area.max.y - 24.0), Align2::CENTER_CENTER, e.clone(), FontId::proportional(13.0), Color32::from_rgb(232, 90, 90));
            }
        }
        if !list.is_empty() {
            if let Some(e) = &self.error {
                ui.painter().text(Pos2::new(area.center().x, area.max.y - 24.0), Align2::CENTER_CENTER, e.clone(), FontId::proportional(13.0), Color32::from_rgb(232, 90, 90));
            }
        }
        if list.is_empty() {
            let msg = match (&self.pdfium, &self.error) {
                (Err(e), _) => e.clone(),
                (_, Some(e)) => e.clone(),
                _ => if self.home_tab == 0 { tr("No recent files. Use Open File.") } else { tr("No starred files.") },
            };
            ui.painter().text(area.center(), Align2::CENTER_CENTER, msg, FontId::proportional(14.0), c_muted());
        }
    }

    fn view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, d: usize, area: Rect) {
        if ctx.input(|i| i.pointer.primary_pressed()) && !ctx.is_pointer_over_area() {
            if ctx.input(|i| i.pointer.interact_pos()).map_or(false, |p| area.contains(p)) {
                if !self.popup_pinned {
                    self.popup = false;
                }
            }
        }
        self.ink_rect = Rect::NOTHING;
        if !ctx.input(|i| i.pointer.primary_down()) {
            self.mv = None;
            self.hd = None;
            self.er_snap = false;
        }
        self.nudge = Vec2::ZERO;
        if self.tool == Tool::Select && self.mv.is_none() && !ctx.wants_keyboard_input() && self.editing.is_none() {
            let step = if ctx.input(|i| i.modifiers.shift) { 10.0 } else { 2.0 };
            for (key, v) in [(egui::Key::ArrowLeft, Vec2::new(-1.0, 0.0)), (egui::Key::ArrowRight, Vec2::new(1.0, 0.0)), (egui::Key::ArrowUp, Vec2::new(0.0, -1.0)), (egui::Key::ArrowDown, Vec2::new(0.0, 1.0))] {
                if ctx.input(|i| i.key_pressed(key)) {
                    self.nudge += v * step;
                }
            }
        }
        let mut forced_scroll = None;
        let mut forced_scroll_x: Option<f32> = None;
        {
            let zd = ctx.input(|i| i.zoom_delta());
            let over = ctx.input(|i| i.pointer.hover_pos()).map_or(false, |p| area.contains(p));
            if (zd - 1.0).abs() > 0.0005 && over {
                let nz = (self.zoom * zd).clamp(0.3, 4.0);
                let r = nz / self.zoom;
                let fp = ctx.input(|i| i.multi_touch().map(|m| m.start_pos).or(i.pointer.hover_pos())).unwrap_or(area.center());
                let (fx, fy) = (fp.x - area.min.x, fp.y - area.min.y);
                forced_scroll = Some(((self.docs[d].scroll + fy) * r - fy).max(0.0));
                let sx = ctx.data(|dd| dd.get_temp::<f32>(egui::Id::new("scx"))).unwrap_or(0.0);
                forced_scroll_x = Some(((sx + fx) * r - fx).max(0.0));
                self.zoom = nz;
                self.last_zoom = ctx.input(|i| i.time);
                ctx.request_repaint();
            }
        }
        let two = self.view_two;
        let unit_w = if two { ((area.width() * 0.92 - 18.0) / 2.0).clamp(200.0, 700.0) } else { (area.width() * 0.62).clamp(300.0, 900.0) };
        let ppp = ctx.pixels_per_point();
        if !self.docs[d].zoom_init {
            self.docs[d].zoom_init = true;
            let key = self.docs[d].path.to_string_lossy().to_string();
            let stored = self.doc_zooms.iter().find(|(p, _)| *p == key).map(|(_, z)| *z);
            let nz = match stored {
                Some(z) if !self.always_scale => Some(z),
                _ => {
                    let (pw, ph) = self.docs[d].sizes.first().copied().unwrap_or((612.0, 792.0));
                    let fit_w = if two { (area.width() - 60.0 - 18.0) / 2.0 } else { area.width() - 60.0 };
                    let fit_h = (area.height() - 40.0).max(100.0) * pw / ph.max(1.0);
                    let dpi = match self.res_mode { 1 => 96.0 * ppp, 2 => self.res_dpi.clamp(50.0, 300.0), _ => 96.0 };
                    match self.view_zoom {
                        1 => Some(fit_w / unit_w),
                        2 => Some(if two { fit_h.min(fit_w) } else { fit_h } / unit_w),
                        3 => Some(pw * dpi / 72.0 / ppp / unit_w),
                        _ => None,
                    }
                }
            };
            if let Some(z) = nz { if z.is_finite() { self.zoom = z.clamp(0.3, 4.0); } }
        }
        let base_w = unit_w * self.zoom;
        let gap = 18.0;
        let n = self.docs[d].sizes.len();
        let heights: Vec<f32> = self.docs[d].sizes.iter().map(|(w, h)| base_w * h / w).collect();
        let single = !self.scroll_cont;
        let doc_rtl = self.docs[d].dir.unwrap_or_else(rtl);
        // rows of pages: one page per row, or two facing pages (page 1 alone when the cover option is on)
        let mut rows: Vec<(usize, usize)> = Vec::new();
        {
            let mut i = 0;
            if two && self.cover_pg && n > 0 { rows.push((0, 1)); i = 1; }
            while i < n {
                let c = if two { (n - i).min(2) } else { 1 };
                rows.push((i, c));
                i += c;
            }
        }
        let row_of = |p: usize| rows.iter().position(|(f, c)| p >= *f && p < *f + *c).unwrap_or(0);
        if single {
            // one row at a time: a jump only changes the shown row
            if let Some(j) = self.docs[d].jump.take() {
                let j = j.min(n.saturating_sub(1));
                self.docs[d].current = rows.get(row_of(j)).map_or(j, |r| r.0);
                let bot = ctx.data_mut(|dd| dd.remove_temp::<bool>(egui::Id::new("pgbottom"))).unwrap_or(false);
                // a panel pick lands on its own line, kept a little above the middle of the window
                forced_scroll = Some(match self.docs[d].jump_y.take() {
                    Some(y) => {
                        let maxoff = (heights[j] - area.height()).max(0.0);
                        (20.0 + heights[j] * y - area.height() * 0.42).clamp(0.0, 20.0 + maxoff)
                    }
                    None => if bot { 1.0e7 } else { 0.0 },
                });
            }
            if self.docs[d].current >= n { self.docs[d].current = n.saturating_sub(1); }
        }
        if self.tool != Tool::TextSel || self.tsel.as_ref().map_or(false, |t| t.d >= self.docs.len()) {
            self.tsel = None;
        }
        let shown_row = row_of(self.docs[d].current);
        let shown = rows.get(shown_row).map_or(0, |r| r.0);
        let mut offs = vec![1.0e6f32; n];
        let mut xo = vec![0.0f32; n];
        let mut y = 20.0;
        for (ri, (f, c)) in rows.iter().enumerate() {
            if single && ri != shown_row { continue; }
            let rh = (*f..*f + *c).map(|p| heights[p]).fold(0.0f32, f32::max);
            for k in 0..*c {
                let p = *f + k;
                offs[p] = y + (rh - heights[p]) / 2.0;
                if *c == 2 {
                    // RTL interface: first page of the pair on the right
                    let side = if (k == 0) == doc_rtl { 1.0 } else { -1.0 };
                    xo[p] = side * (base_w + gap) / 2.0;
                }
            }
            y += rh + gap;
        }
        let total = y + 20.0;
        // a panel click asks for a spot, not the top of the page: the frame is drawn where it landed
        let reveal_now = self.reveal;
        let bar_id = egui::Id::new(("psb", d));
        let mut scroll = egui::ScrollArea::both().drag_to_scroll(self.mv.is_none() && self.hd.is_none() && !matches!(self.tool, Tool::Pencil | Tool::Highlight | Tool::Eraser | Tool::Shape | Tool::Measure | Tool::TextSel)).auto_shrink([false, false]).id_salt(("sc", d))
            // the page view draws its own bar (below): egui's only shows while the pointer is over the area and is
            // easy to miss on a page that fills the window
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden);
        if let Some(o) = ctx.data(|dd| dd.get_temp::<f32>(bar_id)) {
            ctx.data_mut(|dd| dd.remove::<f32>(bar_id));
            scroll = scroll.vertical_scroll_offset(o);
        }
        if !single {
            if let Some(j) = self.docs[d].jump.take() {
                let off = match self.docs[d].jump_y.take() {
                    Some(y) => (offs[j] + heights[j] * y - area.height() * 0.42).clamp(0.0, (total - area.height()).max(0.0)),
                    None => (offs[j] - 14.0).max(0.0),
                };
                scroll = scroll.vertical_scroll_offset(off);
            }
        }
        if let Some(x) = forced_scroll_x {
            scroll = scroll.horizontal_scroll_offset(x);
        }
        if let Some(o) = forced_scroll {
            scroll = scroll.vertical_scroll_offset(o);
        }
        let out = scroll.show(ui, |ui| {
            let cw = area.width().max(if two { base_w * 2.0 + gap + 40.0 } else { base_w + 40.0 });
            let (rect, _resp) = ui.allocate_exact_size(Vec2::new(cw, total), Sense::hover());
            rect
        });
        let content = out.inner;
        page_bar(ui, area, &out, bar_id);
        let top = out.state.offset.y;
        ctx.data_mut(|dd| dd.insert_temp(egui::Id::new("scx"), out.state.offset.x));
        let vis_top = top;
        // the frame lives 1.6 s: keep drawing while it is alive, then drop it
        if let Some((_, t0)) = self.reveal {
            if ctx.input(|i| i.time) - t0 < 1.6 { ctx.request_repaint(); } else { self.reveal = None; }
        }
        let vis_bot = top + area.height();
        let x0 = content.min.x + (content.width() - base_w) / 2.0;
        let mut cur = self.docs[d].current;
        let mid = top + area.height() * 0.4;
        if single {
            // wheel past the top or bottom edge turns the page
            let (sy, ctrl, now) = ctx.input(|i| (i.raw_scroll_delta.y, i.modifiers.command, i.time));
            let over = ctx.input(|i| i.pointer.hover_pos()).map_or(false, |p| area.contains(p));
            let maxoff = (total - area.height()).max(0.0);
            let last = ctx.data(|dd| dd.get_temp::<f64>(egui::Id::new("pgturn"))).unwrap_or(0.0);
            if over && !ctrl && sy.abs() > 0.5 && now - last > 0.35 && self.mv.is_none() && self.hd.is_none() {
                if sy < 0.0 && top >= maxoff - 1.0 && shown_row + 1 < rows.len() {
                    self.docs[d].jump = Some(rows[shown_row + 1].0);
                    ctx.data_mut(|dd| dd.insert_temp(egui::Id::new("pgturn"), now));
                    ctx.request_repaint();
                } else if sy > 0.0 && top <= 1.0 && shown_row > 0 {
                    self.docs[d].jump = Some(rows[shown_row - 1].0);
                    ctx.data_mut(|dd| dd.insert_temp(egui::Id::new("pgturn"), now));
                    ctx.data_mut(|dd| dd.insert_temp(egui::Id::new("pgbottom"), true));
                    ctx.request_repaint();
                }
            }
        }
        let clip = ui.painter().with_clip_rect(area);
        for i in 0..n {
            let (py, ph) = (offs[i], heights[i]);
            if py + ph < vis_top || py > vis_bot {
                continue;
            }
            if single { cur = shown; } else if py <= mid && mid < py + ph + gap {
                cur = rows[row_of(i)].0;
            }
            let r = Rect::from_min_size(Pos2::new(x0 + xo[i], area.min.y + py - top), Vec2::new(base_w, ph));
            // a page image is never wider than the GPU and memory can take: cap the long side at 6000 px
            let wpx = {
                let (pw0, ph0) = self.docs[d].sizes[i];
                let cap = (6000.0 * pw0 / ph0.max(1.0)).min(6000.0).max(800.0);
                (base_w * ppp).round().max(100.0).min(cap) as u32
            };
            for (o, a) in [(6.0f32, 10u8), (4.0, 14), (2.0, 20)] { clip.rect_filled(r.expand(o * 0.5).translate(Vec2::new(0.0, o * 0.6)), Rounding::same(2.0), Color32::from_black_alpha(a)); }
            let zooming = ctx.input(|i| i.time) - self.last_zoom < 0.25;
            let mut fallback = None;
            if zooming {
                if !self.tex.contains_key(&(d, i, wpx)) {
                    fallback = self.tex.iter().filter(|(k, _)| k.0 == d && k.1 == i).min_by_key(|(k, _)| (k.2 as i64 - wpx as i64).abs()).map(|(_, t)| t.id());
                }
                ctx.request_repaint_after(std::time::Duration::from_millis(280));
            }
            let tid = if fallback.is_some() { fallback } else { self.render(ctx, d, i, wpx) };
            if !zooming {
                if i + 1 < n { self.request(d, i + 1, wpx, false, 1); }
                if i > 0 { self.request(d, i - 1, wpx, false, 1); }
                if i + 2 < n { self.request(d, i + 2, wpx, false, 2); }
                if i + 3 < n { self.request(d, i + 3, wpx, false, 3); }
                if i > 1 { self.request(d, i - 2, wpx, false, 2); }
            }
            if let Some(id) = tid {
                clip.image(id, r, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
            }
            let hl_now = self.tool == Tool::Highlight || (self.tool == Tool::Pencil && self.pen_tip == 1);
            let extra: Vec<Ink> = match self.drawing.clone() {
                Some((pg, pts)) if pg == i && hl_now => {
                    let (sc, sw) = self.stroke_style();
                    let snapped = if self.tool == Tool::Highlight { self.snap_live(d, i, &pts, sw) } else { None };
                    match snapped {
                        Some(lines) => lines.into_iter().map(|(a, b, y, h)| Ink { color: sc, base: self.stroke_base(), w: h / 0.75, pts: vec![Pos2::new(a, y), Pos2::new(b, y)], fill: None, dash: 0, hl: true, raw: vec![], smooth: 0.0 }).collect(),
                        None => vec![Ink { color: sc, base: self.stroke_base(), w: sw, pts: smooth_pts(&pts, self.cur_smooth()), fill: None, dash: 0, hl: true, raw: pts.clone(), smooth: self.cur_smooth() }],
                    }
                }
                _ => vec![],
            };
            // blend into the page image that is actually shown (exact width, or the closest one while a sharper render is pending)
            let shown_w = if self.tex.contains_key(&(d, i, wpx)) { Some(wpx) } else { self.tex.keys().filter(|k| k.0 == d && k.1 == i).min_by_key(|k| (k.2 as i64 - wpx as i64).abs()).map(|k| k.2) };
            let comp = match shown_w { Some(w) => self.hl_composite(ctx, d, i, w, base_w, extra.clone()), None => None };
            if let Some((cid, uv)) = comp {
                // the patch carries the page pixels blended with the highlights; it covers exactly the highlighted area
                let sub = Rect::from_min_max(Pos2::new(r.min.x + uv.min.x * r.width(), r.min.y + uv.min.y * r.height()), Pos2::new(r.min.x + uv.max.x * r.width(), r.min.y + uv.max.y * r.height()));
                clip.image(cid, sub, uv_full_fix(uv), Color32::WHITE);
            } else if let Some(id) = self.hl_layer(ctx, d, i, base_w, ph / base_w, extra) {
                clip.image(id, r, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
            }
            for m in self.docs[d].marks.get(i).map(|v| v.as_slice()).unwrap_or(&[]) {
                let c = Color32::from_rgb(m.base[0], m.base[1], m.base[2]);
                for q in &m.quads {
                    let b = Rect::from_min_max(
                        Pos2::new(r.min.x + q[0] * r.width(), r.min.y + q[1] * r.height()),
                        Pos2::new(r.min.x + q[2] * r.width(), r.min.y + q[3] * r.height()),
                    );
                    if m.kind == 0 {
                        clip.rect_filled(b, Rounding::same(1.0), Color32::from_rgba_unmultiplied(m.base[0], m.base[1], m.base[2], 90));
                    } else {
                        let y = if m.kind == 1 { b.max.y - 0.5 } else { b.center().y };
                        clip.line_segment([Pos2::new(b.min.x, y), Pos2::new(b.max.x, y)], Stroke::new(1.6_f32, c));
                    }
                }
            }
            for st in &self.docs[d].ink[i] {
                if !st.hl {
                    draw_stroke(&clip, r, st, self.zoom);
                }
            }
            {
                let (pw_pt, ph_pt) = self.docs[d].sizes[i];
                let kf = r.width() / pw_pt;
                let mut scr: Option<(Pos2, f32, Rect)> = None;
                let mut boxupd: Vec<(usize, Pos2)> = vec![];
                for (xi, ex) in self.docs[d].extras.iter().enumerate().filter(|(_, e)| e.page == i) {
                    let p0 = Pos2::new(r.min.x + ex.pos.x * r.width(), r.min.y + ex.pos.y * r.height());
                    match ex.kind {
                        0 => {
                            if self.tb_edit == Some(xi) {
                                scr = Some((p0, kf, r));
                            } else {
                                let br = draw_text_extra(&clip, ctx, p0, ex, kf, wrap_max_pt(pw_pt, ex));
                                boxupd.push((xi, Pos2::new(br.width() / r.width(), br.height() / r.height())));
                            }
                        }
                        1 => {
                            let p1 = Pos2::new(r.min.x + ex.b.x * r.width(), r.min.y + ex.b.y * r.height());
                            let len = (((ex.b.x - ex.pos.x) * pw_pt).powi(2) + ((ex.b.y - ex.pos.y) * ph_pt).powi(2)).sqrt();
                            draw_measure(&clip, p0, p1, &measure_label(len, self.meas_unit), &mstyle_of(ex, r.width() / pw_pt));
                        }
                        _ => {
                            let sc = if ex.size <= 0.0 { 1.0 } else { ex.size };
                            let sz = stamp_size(r.width(), ex.idx) * sc;
                            draw_stamp(&clip, Rect::from_center_size(p0, sz), ex.idx, &ex.text);
                        }
                    }
                }
                if scr.is_some() {
                    self.tb_scr = scr;
                }
                for (xi, sz) in boxupd {
                    if let Some(e) = self.docs[d].extras.get_mut(xi) {
                        e.b = sz;
                        // keep the box on the page
                        let mx = (1.0 - sz.x - 0.004).max(0.002);
                        let my = (1.0 - sz.y - 0.004).max(0.002);
                        e.pos.x = e.pos.x.clamp(0.002, mx);
                        e.pos.y = e.pos.y.clamp(0.002, my);
                    }
                }
            }
            let mut stk_hit = false;
            let pclick0 = ui.input(|inp| inp.pointer.primary_clicked());
            let ppos0 = ui.input(|inp| inp.pointer.interact_pos());
            let mut stk_rects: Vec<(usize, Rect)> = vec![];
            let need: Vec<usize> = self.docs[d].stickers.iter().filter(|p| p.page == i).map(|p| p.idx).collect();
            let mut eids: HashMap<usize, Option<egui::TextureId>> = HashMap::new();
            for k in need { if !eids.contains_key(&k) { let id = self.emoji_id(ctx, k); eids.insert(k, id); } }
            for (si, pl) in self.docs[d].stickers.iter().enumerate().filter(|(_, p)| p.page == i) {
                let sz = Vec2::splat(r.width() * 0.16 * pl.scale);
                let c = Pos2::new(r.min.x + pl.pos.x * r.width(), r.min.y + pl.pos.y * r.height());
                if let Some(Some(id)) = eids.get(&pl.idx) {
                    let (sn, cs) = pl.rot.sin_cos();
                    let h = sz.x / 2.0;
                    let rv = |x: f32, y: f32| c + Vec2::new(x * cs - y * sn, x * sn + y * cs) * h;
                    let mut m = egui::epaint::Mesh::with_texture(*id);
                    for (p, uv) in [(rv(-1.0, -1.0), Pos2::new(0.0, 0.0)), (rv(1.0, -1.0), Pos2::new(1.0, 0.0)), (rv(1.0, 1.0), Pos2::new(1.0, 1.0)), (rv(-1.0, 1.0), Pos2::new(0.0, 1.0))] {
                        m.vertices.push(egui::epaint::Vertex { pos: p, uv, color: Color32::WHITE });
                    }
                    m.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
                    clip.add(egui::Shape::mesh(m));
                } else {
                    clip.rect_stroke(Rect::from_center_size(c, sz), Rounding::same(4.0), Stroke::new(1.0_f32, c_muted()));
                }
                stk_rects.push((si, Rect::from_center_size(c, sz)));
            }
            if self.tool == Tool::Select {
                if pclick0 {
                    if let Some(pp) = ppos0 {
                        if r.contains(pp) && area.contains(pp) && !ctx.is_pointer_over_area() {
                            if let Some((si, _)) = stk_rects.iter().rev().find(|(_, sr)| sr.contains(pp)) {
                                self.sel_stk = Some(*si);
                                self.sel_ink = None;
                                self.sel_ex = None;
                                self.ink_sub = 0;
                                stk_hit = true;
                            } else if self.sel_stk.map_or(false, |k| self.docs[d].stickers.get(k).map_or(false, |p| p.page == i)) {
                                self.sel_stk = None;
                            }
                        }
                    }
                }
                if let Some(k) = self.sel_stk {
                    if let Some((_, sr)) = stk_rects.iter().find(|(si, _)| *si == k) {
                        clip.rect_stroke(sr.expand(4.0), Rounding::same(R_S), Stroke::new(1.5_f32, accent()));
                        self.stk_rect = sr.expand(4.0);
                        self.sel_bb = sr.expand(4.0);
                        draw_handles(&clip, sr.expand(4.0));
                    }
                }
            }
            if self.tool == Tool::Sticker && self.emoji_on {
                let resp = ui.interact(r.intersect(area), egui::Id::new(("stk", d, i)), Sense::click());
                if resp.clicked() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        let pos = Pos2::new((p.x - r.min.x) / r.width(), (p.y - r.min.y) / r.height());
                        let idx = self.sticker_sel;
                        self.docs[d].stickers.push(Placed { rot: 0.0, scale: 1.0, page: i, pos, idx });
                        self.after_place();
                    }
                }
            }
            if self.tool == Tool::Text {
                let resp = ui.interact(r.intersect(area), egui::Id::new(("txt", d, i)), Sense::click());
                if resp.clicked() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        let mut hit: Option<usize> = None;
                        for xi in (0..self.docs[d].extras.len()).rev() {
                            if self.docs[d].extras[xi].page == i && self.docs[d].extras[xi].kind == 0 && self.extra_screen_rect(ctx, d, i, r, xi).map_or(false, |br| br.expand(4.0).contains(p)) {
                                hit = Some(xi);
                                break;
                            }
                        }
                        let already = hit.is_some() && hit == self.tb_edit;
                        if !already && (self.tb_edit.is_none() || hit.is_some()) {
                            let xi = match hit {
                                Some(x) => {
                                    self.snap_extras(d);
                                    let (c, s, fm, bd, bg, bw, al, ds) = {
                                        let e = &self.docs[d].extras[x];
                                        (e.color, e.size, e.fam, e.border, e.bg, e.bw, e.alpha, e.dash)
                                    };
                                    self.text_color = c;
                                    self.text_size = s;
                                    self.text_fam = fm;
                                    self.text_border = bd;
                                    self.text_bg = bg;
                                    self.text_bw = bw.max(0.5);
                                    self.text_opacity = (al as f32 / 255.0).clamp(0.1, 1.0);
                                    self.text_dash = ds;
                                    x
                                }
                                None => {
                                    let pos = Pos2::new(((p.x - r.min.x) / r.width()).clamp(0.0, 0.95), ((p.y - r.min.y) / r.height()).clamp(0.0, 0.97));
                                    self.snap_extras(d);
                                    self.docs[d].extras.push(Extra { page: i, pos, b: pos, kind: 0, text: String::new(), color: self.text_color, size: self.text_size, idx: 0, fam: self.text_fam, border: self.text_border, bg: self.text_bg, bw: self.text_bw, alpha: (self.text_opacity * 255.0) as u8, dash: self.text_dash, ls: 0, le: 0 });
                                    self.docs[d].extras.len() - 1
                                }
                            };
                            self.tb_edit = Some(xi);
                            self.tb_focus = true;
                            self.tb_caret = self.docs[d].extras[xi].text.chars().count();
                        }
                    }
                }
            }
            if self.tool == Tool::Stamp {
                let resp = ui.interact(r.intersect(area), egui::Id::new(("stamp", d, i)), Sense::click());
                if resp.clicked() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        let pos = Pos2::new(((p.x - r.min.x) / r.width()).clamp(0.02, 0.98), ((p.y - r.min.y) / r.height()).clamp(0.02, 0.98));
                        let txt = if self.stamp_sel == 8 { today_str() } else { String::new() };
                        self.snap_extras(d);
                        let idx = self.stamp_sel;
                        self.docs[d].extras.push(Extra { page: i, pos, b: pos, kind: 2, text: txt, color: Color32::WHITE, size: 1.0, idx, fam: 0, border: None, bg: None, bw: 0.0, alpha: 255, dash: 0, ls: 0, le: 0 });
                        self.after_place();
                    }
                }
            }
            if self.tool == Tool::Sign && !self.sigs.is_empty() && !self.sig_dlg {
                let resp = ui.interact(r.intersect(area), egui::Id::new(("sigp", d, i)), Sense::click());
                if resp.clicked() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        let sg = self.sigs[self.sig_sel.min(self.sigs.len() - 1)].clone();
                        let (pw_pt, _) = self.docs[d].sizes[i];
                        let wpx = r.width() * 0.26;
                        let hpx = wpx / sg.ar;
                        let (wf, hf) = (wpx / r.width(), hpx / r.height());
                        let c = Pos2::new(((p.x - r.min.x) / r.width()).clamp(wf / 2.0, 1.0 - wf / 2.0), ((p.y - r.min.y) / r.height()).clamp(hf / 2.0, 1.0 - hf / 2.0));
                        let h_pt = hpx / (r.width() / pw_pt);
                        let w_pt = (sg.wrel * h_pt).clamp(0.8, 8.0);
                        for s in &sg.strokes {
                            let pts: Vec<Pos2> = s.iter().map(|(x, y)| Pos2::new(c.x + (x - 0.5) * wf, c.y + (y - 0.5) * hf)).collect();
                            self.docs[d].ink[i].push(Ink { color: Color32::from_rgb(sg.base[0], sg.base[1], sg.base[2]), base: sg.base, w: w_pt, pts: pts.clone(), fill: None, dash: 0, hl: false, raw: pts, smooth: 0.0 });
                        }
                        self.docs[d].redo.clear();
                        self.docs[d].last_op = 1;
                        self.after_place();
                    }
                }
            }
            if self.tool == Tool::Measure {
                let resp = ui.interact(r.intersect(area), egui::Id::new(("meas", d, i)), Sense::drag());
                if let Some(p) = resp.interact_pointer_pos() {
                    let rel = Pos2::new((p.x - r.min.x) / r.width(), (p.y - r.min.y) / r.height());
                    if resp.drag_started() {
                        self.meas_drag = Some((i, rel, rel));
                    } else if resp.dragged() {
                        if let Some((pg, a, _)) = self.meas_drag {
                            if pg == i {
                                self.meas_drag = Some((pg, a, rel));
                            }
                        }
                    }
                }
                if let Some((pg, a, b)) = self.meas_drag {
                    if pg == i {
                        let (pw_pt, ph_pt) = self.docs[d].sizes[i];
                        let len = (((b.x - a.x) * pw_pt).powi(2) + ((b.y - a.y) * ph_pt).powi(2)).sqrt();
                        let pa = Pos2::new(r.min.x + a.x * r.width(), r.min.y + a.y * r.height());
                        let pb = Pos2::new(r.min.x + b.x * r.width(), r.min.y + b.y * r.height());
                        draw_measure(&clip, pa, pb, &measure_label(len, self.meas_unit), &MStyle { color: Color32::from_rgba_unmultiplied(self.meas_color.r(), self.meas_color.g(), self.meas_color.b(), (self.meas_opacity * 255.0) as u8), fill: self.meas_fill, w: self.meas_w, ppt: r.width() / pw_pt, dash: self.meas_dash, ls: self.meas_ls, le: self.meas_le });
                        if resp.drag_stopped() {
                            if len > 4.0 {
                                self.snap_extras(d);
                                self.docs[d].extras.push(Extra { page: i, pos: a, b, kind: 1, text: String::new(), color: self.meas_color, size: 0.0, idx: 0, fam: 0, border: None, bg: self.meas_fill, bw: self.meas_w, alpha: (self.meas_opacity * 255.0) as u8, dash: self.meas_dash, ls: self.meas_ls, le: self.meas_le });
                                self.after_place();
                            }
                            self.meas_drag = None;
                        }
                    }
                }
            }
            if self.tool == Tool::Shape {
                let resp = ui.interact(r.intersect(area), egui::Id::new(("shp", d, i)), Sense::drag());
                if let Some(p) = resp.interact_pointer_pos() {
                    let rel = Pos2::new((p.x - r.min.x) / r.width(), (p.y - r.min.y) / r.height());
                    if resp.drag_started() {
                        self.shape_drag = Some((i, rel, rel));
                    } else if resp.dragged() {
                        if let Some((pg, a, _)) = self.shape_drag {
                            if pg == i {
                                self.shape_drag = Some((pg, a, rel));
                            }
                        }
                    }
                }
                if let Some((pg, a, b)) = self.shape_drag {
                    if pg == i {
                        let st = self.make_shape(a, b, r.width(), r.height());
                        draw_stroke(&clip, r, &st, self.zoom);
                        if resp.drag_stopped() {
                            if (a - b).length() > 0.005 {
                                self.docs[d].ink[i].push(st);
                                self.docs[d].redo.clear();
                                self.docs[d].last_op = 1;
                                self.after_place();
                            }
                            self.shape_drag = None;
                        }
                    }
                }
            }
            // search hits
            if self.search_doc == Some(d) {
                let curk = SEARCH_CUR.with(|c| c.get());
                for (hk, h) in self.search_hits.iter().enumerate().filter(|(_, h)| h.page == i) {
                    for q in &h.rects {
                        let hr = Rect::from_min_max(Pos2::new(r.min.x + q[0] * r.width(), r.min.y + q[1] * r.height()), Pos2::new(r.min.x + q[2] * r.width(), r.min.y + q[3] * r.height()));
                        clip.rect_filled(hr, Rounding::same(2.0), if hk == curk { Color32::from_rgba_unmultiplied(255, 150, 0, 170) } else { Color32::from_rgba_unmultiplied(255, 214, 0, 120) });
                    }
                }
            }
            // link annotations: click jumps inside the file or opens a web address
            if self.tool == Tool::Select {
                if !self.docs[d].links.contains_key(&i) {
                    let mut v: Vec<PageLink> = Vec::new();
                    {
                        if let Ok(pg) = self.docs[d].pdf.pages().get(i as i32) {
                            let to = user_to_norm(&pg);
                            for link in pg.links().iter() {
                                let Ok(rc) = link.rect() else { continue };
                                let (x0, y0) = to(rc.left().value, rc.top().value);
                                let (x1, y1) = to(rc.right().value, rc.bottom().value);
                                if let Some(target) = link_target(&self.docs[d].pdf, &link) {
                                    v.push(PageLink { rect: [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)], target });
                                }
                            }
                        }
                    }
                    self.docs[d].links.insert(i, v);
                }
                let nlinks = self.docs[d].links.get(&i).map_or(0, |v| v.len());
                for lk in 0..nlinks {
                    let (lr, tgt) = {
                        let l = &self.docs[d].links[&i][lk];
                        (
                            Rect::from_min_max(
                                Pos2::new(r.min.x + l.rect[0] * r.width(), r.min.y + l.rect[1] * r.height()),
                                Pos2::new(r.min.x + l.rect[2] * r.width(), r.min.y + l.rect[3] * r.height()),
                            ),
                            l.target.clone(),
                        )
                    };
                    let lresp = ui.interact(lr.intersect(area), egui::Id::new(("lnk", d, i, lk)), Sense::click());
                    if lresp.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if lresp.clicked() {
                        match tgt {
                            LinkTarget::Page(p, y) => {
                                self.docs[d].jump = Some(p);
                                self.docs[d].jump_y = y;
                            }
                            LinkTarget::Uri(u) => open_url(&u),
                        }
                    }
                }
            }
            // text selection: drag to select, double-click for one word, Ctrl+C or the pill to copy
            if self.tool == Tool::TextSel {
                let resp = ui.interact(r.intersect(area), egui::Id::new(("tsel", d, i)), Sense::click_and_drag());
                if resp.drag_started() || resp.clicked() || resp.double_clicked() {
                    // a focused field (the search box, a note editor) would keep Ctrl+C for itself: the page takes the keyboard
                    ctx.memory_mut(|m| m.stop_text_input());
                }
                let to_n = |p: Pos2| (((p.x - r.min.x) / r.width()).clamp(0.0, 1.0), ((p.y - r.min.y) / r.height()).clamp(0.0, 1.0));
                let same = self.tsel.as_ref().map_or(false, |t| t.d == d && t.page == i);
                if resp.drag_started() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        let (x, y) = to_n(p);
                        self.textsel_begin(d, i, x, y, false);
                    }
                } else if resp.dragged() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        let (x, y) = to_n(p);
                        if same {
                            self.textsel_to(x, y);
                        } else {
                            self.textsel_begin(d, i, x, y, false);
                        }
                    }
                }
                if resp.double_clicked() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        let (x, y) = to_n(p);
                        self.textsel_begin(d, i, x, y, true);
                    }
                }
                if resp.clicked() && !resp.double_clicked() {
                    self.tsel = None;
                }
                if resp.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::Text);
                }
            }
            let mut pill: Option<(Pos2, usize, Vec<[f32; 4]>, String)> = None;
            if let Some(t) = &self.tsel {
                if t.d == d && t.page == i && !t.pt.chars.is_empty() {
                    let (lo, hi) = if t.anchor <= t.focus { (t.anchor, t.focus) } else { (t.focus, t.anchor) };
                    let hi = hi.min(t.pt.chars.len() - 1);
                    let acc = accent();
                    let fill = Color32::from_rgba_unmultiplied(acc.r(), acc.g(), acc.b(), 80);
                    let scr = |q: [f32; 4]| Rect::from_min_max(
                        Pos2::new(r.min.x + q[0] * r.width(), r.min.y + q[1] * r.height()),
                        Pos2::new(r.min.x + q[2] * r.width(), r.min.y + q[3] * r.height()),
                    );
                    // one bar per line of the page, not one box per letter
                    let mut last_line = u16::MAX;
                    let mut cur: Option<Rect> = None;
                    for k in lo..=hi {
                        let hr = scr(t.pt.rects[k]);
                        if t.pt.line[k] != last_line {
                            if let Some(b) = cur.take() {
                                clip.rect_filled(b.expand2(Vec2::new(1.0, 1.5)), Rounding::same(2.0), fill);
                            }
                            last_line = t.pt.line[k];
                        }
                        cur = Some(match cur {
                            Some(b) => b.union(hr),
                            None => hr,
                        });
                    }
                    if let Some(b) = cur {
                        clip.rect_filled(b.expand2(Vec2::new(1.0, 1.5)), Rounding::same(2.0), fill);
                    }
                    // the same lines as page-relative quads, which is what the markup annotation stores
                    let mut quads: Vec<[f32; 4]> = vec![];
                    let mut ln = u16::MAX;
                    let mut cur: Option<[f32; 4]> = None;
                    for k in lo..=hi {
                        let rc = t.pt.rects[k];
                        if t.pt.line[k] != ln {
                            if let Some(v) = cur.take() { quads.push(v); }
                            ln = t.pt.line[k];
                        }
                        cur = Some(match cur {
                            Some(v) => [v[0].min(rc[0]), v[1].min(rc[1]), v[2].max(rc[2]), v[3].max(rc[3])],
                            None => rc,
                        });
                    }
                    if let Some(v) = cur { quads.push(v); }
                    let txt = t.pt.range(lo, hi);
                    let end = scr(t.pt.rects[t.focus]);
                    pill = Some((Pos2::new(end.center().x, end.bottom() + 6.0), hi - lo + 1, quads, txt));
                }
            }
            if let Some((at, _n, quads, txt)) = pill {
                let mut do_copy = false;
                let mut act: u8 = 255;
                let mut mcol = self.mark_col;
                let mut mcol_changed = false;
                // which styles the selection already carries: pressing one of those removes it
                let mut on = [false; 3];
                for m in self.docs[d].marks.get(i).map(|v| v.as_slice()).unwrap_or(&[]) {
                    if m.kind > 2 { continue; }
                    if m.quads.iter().any(|a| quads.iter().any(|b| quad_overlap(a, b))) { on[m.kind as usize] = true; }
                }
                egui::Area::new(egui::Id::new(("tselpill", d, i))).fixed_pos(at).order(egui::Order::Foreground).show(ctx, |ui| {
                    egui::Frame::none()
                        .fill(c_pop())
                        .rounding(Rounding::same(R_M))
                        .stroke(Stroke::new(1.0_f32, c_border()))
                        .shadow(egui::epaint::Shadow { offset: Vec2::new(0.0, 3.0), blur: 10.0, spread: 0.0, color: Color32::from_black_alpha(50) })
                        .inner_margin(egui::Margin::symmetric(4.0, 4.0))
                        .show(ui, |ui| {
                            // the bar is as wide as its buttons: copy, then the three text styles, right to
                            // left on an Arabic page and left to right otherwise
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                // the buttons are drawn left to right; on an Arabic page the order is reversed so
                                // copy stays at the right end and the three styles read highlight, underline, strike
                                // the bar carries copy, underline, strikethrough and the colour square: the
                                // highlighter lives on the toolbar as its own pen and is not repeated here
                                let order: [usize; 2] = if rtl() { [2, 1] } else { [1, 2] };
                                let styles = |ui: &mut egui::Ui, act: &mut u8| {
                                    for k in order {
                                        let (ic, tip) = match k {
                                            1 => (Icon::Underline, "Underline"),
                                            _ => (Icon::Strike, "Strikethrough"),
                                        };
                                        if tsel_btn(ui, ic, on[k], &tr(tip)) { *act = k as u8; }
                                    }
                                };
                                let divider = |ui: &mut egui::Ui| {
                                    let (dv, _) = ui.allocate_exact_size(Vec2::new(7.0, 28.0), Sense::hover());
                                    ui.painter().line_segment([Pos2::new(dv.center().x, dv.min.y + 6.0), Pos2::new(dv.center().x, dv.max.y - 6.0)], Stroke::new(1.0_f32, c_border()));
                                };
                                let copy = |ui: &mut egui::Ui| -> bool { tsel_btn(ui, Icon::Copy, false, &tr("Copy")) };
                                // the colour new underlines and strikethroughs come out in; the same picker the pen uses
                                let mut swatch = |ui: &mut egui::Ui| {
                                    if fl_color_button_sz(ui, &mut mcol, Vec2::new(30.0, 28.0)).on_hover_text(tr("Underline and strikethrough colour")).changed() {
                                        mcol_changed = true;
                                    }
                                };
                                if rtl() {
                                    styles(ui, &mut act); swatch(ui); divider(ui); do_copy = copy(ui);
                                } else {
                                    do_copy = copy(ui); divider(ui); swatch(ui); styles(ui, &mut act);
                                }
                            });
                        });
                });
                if do_copy {
                    self.copy_textsel(ctx);
                }
                if mcol_changed {
                    self.mark_col = mcol;
                    self.write_settings_now();
                }
                if act < 3 {
                    self.apply_markup(d, i, act, &quads, &txt);
                }
            }
            // notes
            let mut note_rects: Vec<(usize, Rect)> = vec![];
            for (ni, n) in self.docs[d].notes.iter().enumerate() {
                if n.page != i {
                    continue;
                }
                let anchor = Pos2::new(r.min.x + n.pos.x * r.width(), r.min.y + n.pos.y * r.height());
                // The marker follows the page zoom: a line is about 14 pt, and the bubble takes most
                // of one line, so it reads at normal zoom and stays in proportion when she zooms.
                let pw_pt = self.docs[d].sizes.get(i).map(|s| s.0).unwrap_or(595.0).max(1.0);
                let ms = ((14.0 * r.width() / pw_pt) * 0.95).clamp(15.0, 110.0);
                let nr = Rect::from_center_size(anchor, Vec2::splat(ms * 1.4));
                // her artwork instead of a glyph, and the tail tip sits on the note's own point so the
                // bubble hangs above the word instead of covering it
                let bc = Pos2::new(anchor.x - ms * 0.30, anchor.y - ms * 0.50);
                note_bubble(&clip, bc, ms, Color32::from_rgb(52, 50, 42));
                note_rects.push((ni, nr));
            }
            // a spot picked in a panel is framed for a moment, then the frame fades by itself
            if let Some((rv, t0)) = reveal_now {
                let el = (ctx.input(|i| i.time) - t0) as f32;
                if el >= 0.0 && el < 1.6 {
                    let fr = match rv {
                        Reveal::Note(p, ni) if p == i => self.docs[d].notes.get(ni).map(|n| {
                            let anchor = Pos2::new(r.min.x + n.pos.x * r.width(), r.min.y + n.pos.y * r.height());
                            let pw_pt = self.docs[d].sizes.get(i).map(|s| s.0).unwrap_or(595.0).max(1.0);
                            let ms = ((14.0 * r.width() / pw_pt) * 0.95).clamp(15.0, 110.0);
                            Rect::from_center_size(Pos2::new(anchor.x - ms * 0.30, anchor.y - ms * 0.50), Vec2::splat(ms * 1.5))
                        }),
                        Reveal::Rect(p, q) if p == i => Some(Rect::from_min_max(
                            Pos2::new(r.min.x + q[0] * r.width(), r.min.y + q[1] * r.height()),
                            Pos2::new(r.min.x + q[2] * r.width(), r.min.y + q[3] * r.height()),
                        )),
                        _ => None,
                    };
                    if let Some(fr) = fr {
                        let k = (1.0f32 - el / 1.6f32).clamp(0.0, 1.0);
                        let a = (k * k * 255.0) as u8;
                        let c = accent();
                        clip.rect_stroke(fr.expand(5.0), Rounding::same(6.0), Stroke::new(2.0_f32, Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)));
                    }
                }
            }
            let (pclick, ppos, dbl) = ui.input(|inp| (inp.pointer.primary_clicked(), inp.pointer.interact_pos(), inp.pointer.button_double_clicked(egui::PointerButton::Primary)));
            if self.tool == Tool::Pan && ui.rect_contains_pointer(area) && ctx.pointer_hover_pos().and_then(|p| ctx.layer_id_at(p)).map_or(false, |l| l.order == egui::Order::Background) {
                ctx.set_cursor_icon(if ui.input(|i| i.pointer.primary_down()) { egui::CursorIcon::Grabbing } else { egui::CursorIcon::Grab });
            }
            let mut hit_note = None;
            if let Some(pp) = ppos {
                if area.contains(pp) && self.drawing.is_none() && self.tool != Tool::Pan {
                    for (ni, nr) in &note_rects {
                        if nr.contains(pp) {
                            hit_note = Some((*ni, *nr));
                        }
                    }
                }
            }
            if let Some((ni, nr)) = hit_note {
                if ctx.pointer_hover_pos().and_then(|p| ctx.layer_id_at(p)).map_or(false, |l| l.order == egui::Order::Background) { ctx.set_cursor_icon(egui::CursorIcon::PointingHand); }
                let editing_this = self.editing == Some((d, ni));
                let txt = self.docs[d].notes[ni].text.clone();
                if !editing_this && !txt.trim().is_empty() && !pclick {
                    let shown: String = if txt.chars().count() > 300 { txt.chars().take(300).collect::<String>() + "..." } else { txt };
                    egui::Area::new(egui::Id::new("notetip")).fixed_pos(nr.right_bottom() + Vec2::new(6.0, 6.0)).order(egui::Order::Tooltip).show(ctx, |ui| {
                        egui::Frame::none().fill(c_pop()).rounding(Rounding::same(R_S)).inner_margin(egui::Margin::same(8.0)).show(ui, |ui| {
                            ui.set_max_width(260.0);
                            if arabic::has_arabic(&shown) {
                                ui.set_width(260.0);
                                let fid = note_font_id(NOTE_FONT.with(|t| t.get()));
                                let wrapped = wrap_shape(ctx, &shown, 258.0, &fid);
                                ui.with_layout(egui::Layout::top_down(Align::RIGHT), |ui| {
                                    ui.label(egui::RichText::new(wrapped).font(fid).color(c_txt()));
                                });
                            } else {
                                ui.label(egui::RichText::new(shown.clone()).size(NOTE_FONT.with(|t| t.get())).color(c_txt()));
                            }
                        });
                    });
                }
                if pclick {
                    self.note_anchor = nr.right_bottom();
                    if dbl {
                        self.menu_note = None;
                        self.menu_sub = 0;
                        self.open_note(d, ni);
                    } else if self.editing.is_some() && self.editing != Some((d, ni)) {
                        self.close_note();
                    } else {
                        if self.menu_note != Some((d, ni)) {
                            self.menu_sub = 0;
                        }
                        self.menu_note = Some((d, ni));
                        self.menu_anchor = nr;
                        self.sel_ink = None;
                        self.sel_stk = None;
                    }
                }
            }
            if pclick && hit_note.is_none() {
                if let Some(pp) = ppos {
                    if self.menu_note.is_some() && !self.menu_rect.expand(6.0).contains(pp) {
                        self.menu_note = None;
                        self.menu_sub = 0;
                    }
                }
            }
            if self.tool == Tool::Sticky {
                let resp = ui.interact(r.intersect(area), egui::Id::new(("sticky", d, i)), Sense::click());
                if resp.clicked() && hit_note.is_none() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        let pos = Pos2::new(((p.x - r.min.x) / r.width()).clamp(0.0, 0.97), ((p.y - r.min.y) / r.height()).clamp(0.0, 0.97));
                        let color = self.note_color;
                        self.docs[d].notes.push(Note { size: 0, alpha: 255, page: i, pos, color, text: String::new() });
                        self.note_anchor = p + Vec2::new(14.0, 14.0);
                        let idx = self.docs[d].notes.len() - 1;
                        self.open_note(d, idx);
                        self.after_place();
                    }
                }
            }
            // move items: press on one with the arrow tool and drag, or use the arrow keys
            if self.tool == Tool::Select {
                if ui.input(|inp| inp.pointer.primary_pressed()) && self.mv.is_none() && self.hd.is_none() {
                    if let Some(pp) = ppos0 {
                        if area.contains(pp) && !ctx.is_pointer_over_area() {
                            let sel: Option<(u8, usize, usize)> = if let Some(k) = self.sel_stk {
                                self.docs[d].stickers.get(k).filter(|p| p.page == i).map(|_| (1u8, i, k))
                            } else if let Some((pg, k)) = self.sel_ink {
                                if pg == i && k < self.docs[d].ink[i].len() { Some((0u8, i, k)) } else { None }
                            } else if let Some(k) = self.sel_ex {
                                self.docs[d].extras.get(k).filter(|e| e.page == i).map(|_| (3u8, i, k))
                            } else {
                                None
                            };
                            if let Some((tg, pg, ix)) = sel {
                                let (cs, rp, mp) = handle_pts(self.sel_bb);
                                for k in 0..4 {
                                    if self.hd.is_none() && (cs[k] - pp).length() <= 11.0 {
                                        if tg == 3 {
                                            self.snap_extras(d);
                                        }
                                        self.hd = Some(Hd { kind: 0, tgt: tg, page: pg, idx: ix, anchor: cs[(k + 2) % 4], last: pp });
                                    }
                                }
                                if self.hd.is_none() && (rp - pp).length() <= 13.0 {
                                    if tg == 3 {
                                        self.snap_extras(d);
                                    }
                                    self.hd = Some(Hd { kind: 1, tgt: tg, page: pg, idx: ix, anchor: self.sel_bb.center(), last: pp });
                                }
                                if self.hd.is_none() && (mp - pp).length() <= 13.0 {
                                    if tg == 3 {
                                        self.snap_extras(d);
                                    }
                                    self.mv = Some((tg, pg, ix));
                                }
                            }
                        }
                    }
                }
                if ui.input(|inp| inp.pointer.primary_pressed()) && self.mv.is_none() && self.hd.is_none() {
                    if let Some(pp) = ppos0 {
                        if r.contains(pp) && area.contains(pp) && !ctx.is_pointer_over_area() {
                            if let Some((ni, _)) = note_rects.iter().find(|(_, nr)| nr.contains(pp)) {
                                self.mv = Some((2, i, *ni));
                            } else if let Some((si, _)) = stk_rects.iter().rev().find(|(_, sr)| sr.contains(pp)) {
                                self.mv = Some((1, i, *si));
                                self.sel_stk = Some(*si);
                                self.sel_ink = None;
                                self.ink_sub = 0;
                            } else if let Some(xi) = (0..self.docs[d].extras.len()).rev().find(|&xi| self.docs[d].extras[xi].page == i && self.tb_edit != Some(xi) && self.extra_screen_rect(ctx, d, i, r, xi).map_or(false, |br| br.contains(pp))) {
                                self.snap_extras(d);
                                self.mv = Some((3, i, xi));
                                self.sel_ex = Some(xi);
                                self.sel_ink = None;
                                self.sel_stk = None;
                                self.ink_sub = 0;
                            } else if let Some(k) = self.ink_at(d, i, r, pp) {
                                self.mv = Some((0, i, k));
                                self.sel_ink = Some((i, k));
                                self.sel_stk = None;
                                self.sel_ex = None;
                                self.ink_sub = 0;
                            }
                        }
                    }
                }
                let target: Option<(u8, usize, usize)> = if self.mv.is_some() {
                    self.mv
                } else if self.nudge != Vec2::ZERO {
                    if let Some(k) = self.sel_stk {
                        self.docs[d].stickers.get(k).map(|p| (1u8, p.page, k))
                    } else if let Some((pg, k)) = self.sel_ink {
                        Some((0u8, pg, k))
                    } else if let Some(k) = self.sel_ex {
                        self.docs[d].extras.get(k).map(|e| (3u8, e.page, k))
                    } else if let Some((dd, ni)) = self.menu_note {
                        if dd == d { self.docs[d].notes.get(ni).map(|n| (2u8, n.page, ni)) } else { None }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if self.mv.is_none() { self.snap_off = Vec2::ZERO; }
                if let Some((kind, pg, idx)) = target {
                    if pg == i {
                        let dp = if self.mv.is_some() { ctx.input(|inp| inp.pointer.delta()) } else { self.nudge };
                        let mut dp = dp;
                        // automatic alignment while dragging a sticker or stamp/text/shape: snap to the page edges and centre
                        // and to the edges/centres of the other elements on the page (Ctrl flips the setting)
                        if self.mv.is_some() && self.align_auto != ctx.input(|inp| inp.modifiers.command) && dp.x.is_finite() && dp.y.is_finite() {
                            let mine = match kind { 1 => self.sel_stk == Some(idx), 3 => self.sel_ex == Some(idx), 0 => self.sel_ink == Some((i, idx)), _ => true };
                            let my_bb = if kind == 2 { note_rects.iter().find(|(ni, _)| *ni == idx).map(|(_, nr)| *nr) } else if self.sel_bb.is_finite() && self.sel_bb.width() > 0.0 { Some(self.sel_bb) } else { None };
                            if let (true, Some(my_bb)) = (mine, my_bb) {
                                let bb = my_bb.translate(self.snap_off + dp);
                                let mut xs = vec![r.min.x, r.center().x, r.max.x];
                                let mut ys = vec![r.min.y, r.center().y, r.max.y];
                                let mut add = |q: Rect| { xs.extend([q.min.x, q.center().x, q.max.x]); ys.extend([q.min.y, q.center().y, q.max.y]); };
                                for (si, sr) in stk_rects.iter() { if !(kind == 1 && *si == idx) { add(*sr); } }
                                for (ni, nr) in note_rects.iter() { if !(kind == 2 && *ni == idx) { add(*nr); } }
                                if i < self.docs[d].ink.len() && self.docs[d].ink[i].len() <= 60 {
                                    for (ki, st) in self.docs[d].ink[i].iter().enumerate() {
                                        if kind == 0 && ki == idx { continue; }
                                        let mut q = Rect::NOTHING;
                                        for p in st.pts.iter() { q.extend_with(Pos2::new(r.min.x + p.x * r.width(), r.min.y + p.y * r.height())); }
                                        if q.is_finite() && q.width() >= 0.0 { add(q); }
                                    }
                                }
                                if self.docs[d].extras.len() <= 40 {
                                    for xi in 0..self.docs[d].extras.len() {
                                        if self.docs[d].extras[xi].page == i && !(kind == 3 && xi == idx) {
                                            if let Some(er) = self.extra_screen_rect(ctx, d, i, r, xi) { add(er); }
                                        }
                                    }
                                }
                                let near = |edges: [f32; 3], lines: &Vec<f32>| -> Option<(f32, f32)> {
                                    let mut best: Option<(f32, f32)> = None;
                                    for e in edges { for l in lines { let df = l - e; if df.abs() < 7.0 && best.map_or(true, |b| df.abs() < b.0.abs()) { best = Some((df, *l)); } } }
                                    best
                                };
                                let bx = near([bb.min.x, bb.center().x, bb.max.x], &xs);
                                let by = near([bb.min.y, bb.center().y, bb.max.y], &ys);
                                let adj = Vec2::new(bx.map_or(0.0, |b| b.0), by.map_or(0.0, |b| b.0));
                                dp = dp + self.snap_off + adj;
                                self.snap_off = -adj;
                                let g = Stroke::new(1.5_f32, accent());
                                let cl = ui.painter().with_clip_rect(area);
                                if let Some((_, lx)) = bx { cl.line_segment([Pos2::new(lx, r.min.y.max(area.min.y)), Pos2::new(lx, r.max.y.min(area.max.y))], g); }
                                if let Some((_, ly)) = by { cl.line_segment([Pos2::new(r.min.x, ly), Pos2::new(r.max.x, ly)], g); }
                            }
                        }
                        if dp != Vec2::ZERO && dp.x.is_finite() && dp.y.is_finite() {
                            let (dx, dy) = (dp.x / r.width(), dp.y / r.height());
                            match kind {
                                0 => {
                                    if let Some(st) = self.docs[d].ink[i].get_mut(idx) {
                                        for q in st.pts.iter_mut().chain(st.raw.iter_mut()) {
                                            q.x += dx;
                                            q.y += dy;
                                        }
                                    }
                                }
                                1 => {
                                    if let Some(p) = self.docs[d].stickers.get_mut(idx) {
                                        p.pos = Pos2::new((p.pos.x + dx).clamp(0.0, 1.0), (p.pos.y + dy).clamp(0.0, 1.0));
                                    }
                                }
                                3 => {
                                    if let Some(e) = self.docs[d].extras.get_mut(idx) {
                                        e.pos = Pos2::new((e.pos.x + dx).clamp(0.0, 1.0), (e.pos.y + dy).clamp(0.0, 1.0));
                                        if e.kind == 1 {
                                            e.b = Pos2::new((e.b.x + dx).clamp(0.0, 1.0), (e.b.y + dy).clamp(0.0, 1.0));
                                        }
                                    }
                                }
                                _ => {
                                    if let Some(n) = self.docs[d].notes.get_mut(idx) {
                                        n.pos = Pos2::new((n.pos.x + dx).clamp(0.0, 0.97), (n.pos.y + dy).clamp(0.0, 0.97));
                                        if self.menu_note == Some((d, idx)) {
                                            self.menu_anchor = Rect::from_min_size(Pos2::new(r.min.x + n.pos.x * r.width(), r.min.y + n.pos.y * r.height()), Vec2::splat(26.0));
                                        }
                                    }
                                }
                            }
                            ctx.request_repaint();
                        }
                    }
                }
            }
            if let Some(h) = self.hd {
                if h.page == i && self.tool == Tool::Select && ctx.input(|inp| inp.pointer.primary_down()) {
                    if let Some(p) = ctx.input(|inp| inp.pointer.interact_pos()) {
                        let q = h.last;
                        let a = h.anchor;
                        let to_s = |v: Pos2| Pos2::new(r.min.x + v.x * r.width(), r.min.y + v.y * r.height());
                        let to_r = |v: Pos2| Pos2::new((v.x - r.min.x) / r.width(), (v.y - r.min.y) / r.height());
                        if h.tgt == 0 {
                            if let Some(st) = self.docs[d].ink[i].get_mut(h.idx) {
                                if h.kind == 0 {
                                    let sx = if (q.x - a.x).abs() > 8.0 { ((p.x - a.x) / (q.x - a.x)).clamp(0.5, 2.0) } else { 1.0 };
                                    let sy = if (q.y - a.y).abs() > 8.0 { ((p.y - a.y) / (q.y - a.y)).clamp(0.5, 2.0) } else { 1.0 };
                                    for v in st.pts.iter_mut().chain(st.raw.iter_mut()) {
                                        let sp = to_s(*v);
                                        *v = to_r(Pos2::new(a.x + (sp.x - a.x) * sx, a.y + (sp.y - a.y) * sy));
                                    }
                                } else {
                                    let da = (p - a).angle() - (q - a).angle();
                                    let (sn, cs) = da.sin_cos();
                                    for v in st.pts.iter_mut().chain(st.raw.iter_mut()) {
                                        let sp = to_s(*v) - a;
                                        *v = to_r(a + Vec2::new(sp.x * cs - sp.y * sn, sp.x * sn + sp.y * cs));
                                    }
                                }
                            }
                        } else if h.tgt == 3 {
                            if let Some(e) = self.docs[d].extras.get_mut(h.idx) {
                                if h.kind == 1 {
                                    if e.kind == 1 {
                                        // rotate handle: turn the measurement line around its centre
                                        let da = (p - a).angle() - (q - a).angle();
                                        let (sn, cs) = da.sin_cos();
                                        let np = {
                                            let sp = to_s(e.pos) - a;
                                            to_r(a + Vec2::new(sp.x * cs - sp.y * sn, sp.x * sn + sp.y * cs))
                                        };
                                        let nb = {
                                            let sp = to_s(e.b) - a;
                                            to_r(a + Vec2::new(sp.x * cs - sp.y * sn, sp.x * sn + sp.y * cs))
                                        };
                                        e.pos = Pos2::new(np.x.clamp(0.0, 1.0), np.y.clamp(0.0, 1.0));
                                        e.b = Pos2::new(nb.x.clamp(0.0, 1.0), nb.y.clamp(0.0, 1.0));
                                    }
                                } else if h.kind == 0 {
                                    let dq = (q - a).length();
                                    match e.kind {
                                        1 => {
                                            let pr = to_r(p);
                                            let pr = Pos2::new(pr.x.clamp(0.0, 1.0), pr.y.clamp(0.0, 1.0));
                                            if (to_s(e.pos) - p).length() < (to_s(e.b) - p).length() {
                                                e.pos = pr;
                                            } else {
                                                e.b = pr;
                                            }
                                        }
                                        0 => {
                                            if dq > 8.0 {
                                                let f = ((p - a).length() / dq).clamp(0.5, 2.0);
                                                e.size = (e.size * f).clamp(5.0, 140.0);
                                            }
                                        }
                                        _ => {
                                            if dq > 8.0 {
                                                let f = ((p - a).length() / dq).clamp(0.5, 2.0);
                                                let cur = if e.size <= 0.0 { 1.0 } else { e.size };
                                                e.size = (cur * f).clamp(0.3, 6.0);
                                            }
                                        }
                                    }
                                }
                            }
                        } else if let Some(pl) = self.docs[d].stickers.get_mut(h.idx) {
                            if h.kind == 0 {
                                let dq = (q - a).length();
                                if dq > 8.0 {
                                    let f = ((p - a).length() / dq).clamp(0.5, 2.0);
                                    let ns = (pl.scale * f).clamp(0.2, 6.0);
                                    let f = ns / pl.scale;
                                    let c = to_s(pl.pos);
                                    pl.pos = to_r(a + (c - a) * f).clamp(Pos2::ZERO, Pos2::new(1.0, 1.0));
                                    pl.scale = ns;
                                }
                            } else {
                                pl.rot += (p - a).angle() - (q - a).angle();
                            }
                        }
                        if let Some(hh) = self.hd.as_mut() {
                            hh.last = p;
                        }
                        ctx.request_repaint();
                    }
                }
            }
            // select a drawing
            if self.tool == Tool::Select {
                if let Some(sel) = self.sel_ink {
                    if sel.0 == i && sel.1 < self.docs[d].ink[i].len() {
                        let st = &self.docs[d].ink[i][sel.1];
                        let mut bb = Rect::NOTHING;
                        for q in &st.pts {
                            bb.extend_with(Pos2::new(r.min.x + q.x * r.width(), r.min.y + q.y * r.height()));
                        }
                        let bb = bb.expand(st.w * self.zoom * 0.5 + 6.0);
                        clip.rect_stroke(bb, Rounding::same(R_S), Stroke::new(1.5_f32, accent()));
                        self.ink_rect = bb;
                        self.sel_bb = bb;
                        draw_handles(&clip, bb);
                    }
                }
                if let Some(xi) = self.sel_ex {
                    if self.docs[d].extras.get(xi).map_or(false, |e| e.page == i) && self.tb_edit != Some(xi) {
                        if let Some(br) = self.extra_screen_rect(ctx, d, i, r, xi) {
                            let bb = br.expand(4.0);
                            clip.rect_stroke(bb, Rounding::same(R_S), Stroke::new(1.5_f32, accent()));
                            self.sel_bb = bb;
                            draw_handles(&clip, bb);
                        }
                    }
                }
                if pclick && hit_note.is_none() && !stk_hit {
                    if let Some(pp) = ppos {
                        if r.contains(pp) && area.contains(pp) && !ctx.is_pointer_over_area() {
                            let ex_hit = (0..self.docs[d].extras.len()).rev().find(|&xi| self.docs[d].extras[xi].page == i && self.tb_edit != Some(xi) && self.extra_screen_rect(ctx, d, i, r, xi).map_or(false, |br| br.contains(pp)));
                            if let Some(xi) = ex_hit {
                                self.sel_ex = Some(xi);
                                self.sel_ink = None;
                                self.sel_stk = None;
                                self.ink_sub = 0;
                                ctx.request_repaint();
                            } else {
                            self.sel_ex = None;
                            let mut best: Option<(usize, f32)> = None;
                            for (k, st) in self.docs[d].ink[i].iter().enumerate() {
                                let ps: Vec<Pos2> = st.pts.iter().map(|q| Pos2::new(r.min.x + q.x * r.width(), r.min.y + q.y * r.height())).collect();
                                let tol = (st.w * self.zoom * 0.5).max(3.0) + 9.0;
                                let mut dmin = f32::MAX;
                                for w in ps.windows(2) {
                                    dmin = dmin.min(ink_dist(pp, w[0], w[1]));
                                }
                                if ps.len() == 1 {
                                    dmin = (ps[0] - pp).length();
                                }
                                if st.fill.is_some() && ps.len() > 3 && point_in_poly(pp, &ps) {
                                    dmin = dmin.min(tol - 0.5);
                                }
                                if dmin <= tol && best.map_or(true, |b| dmin <= b.1) {
                                    best = Some((k, dmin));
                                }
                            }
                            self.sel_ink = best.map(|b| (i, b.0));
                            if best.is_some() {
                                self.sel_stk = None;
                                self.sel_ex = None;
                            }
                            ctx.request_repaint();
                            self.ink_sub = 0;
                            }
                        }
                    }
                }
            }
            // drawing
            if matches!(self.tool, Tool::Pencil | Tool::Highlight | Tool::Eraser) {
                let (sc, sw) = self.stroke_style();
                let hl_now = self.tool == Tool::Highlight || self.pen_tip == 1;
                let eraser = self.tool == Tool::Eraser;
                let resp = ui.interact(r.intersect(area), egui::Id::new(("ink", d, i)), Sense::drag());
                if resp.dragged() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        let rel = Pos2::new((p.x - r.min.x) / r.width(), (p.y - r.min.y) / r.height());
                        if eraser {
                            let near = self.er_size / r.width();
                            if !self.er_snap {
                                let tbe0 = self.tb_edit;
                                let hit0 = |q: Pos2| (q.x - rel.x).abs() < near * 2.5 && (q.y - rel.y).abs() < near * 2.5 * r.width() / r.height();
                                let will = self.docs[d].extras.iter().enumerate().any(|(me, e)| e.page == i && tbe0 != Some(me) && (hit0(e.pos) || (e.kind == 1 && (hit0(e.b) || hit0(Pos2::new((e.pos.x + e.b.x) / 2.0, (e.pos.y + e.b.y) / 2.0))))));
                                if will {
                                    self.snap_extras(d);
                                }
                                self.er_snap = true;
                            }
                            if self.er_part {
                                let asp = r.width() / r.height();
                                let isnear = |q: &Pos2| (q.x - rel.x).abs() < near && (q.y - rel.y).abs() < near * asp;
                                let mut out: Vec<Ink> = vec![];
                                for st in std::mem::take(&mut self.docs[d].ink[i]) {
                                    if !st.pts.iter().any(|q| isnear(q)) && !st.pts.windows(2).any(|w| isnear(&Pos2::new((w[0].x + w[1].x) / 2.0, (w[0].y + w[1].y) / 2.0))) {
                                        out.push(st);
                                        continue;
                                    }
                                    // densify so that a gap between far-apart points is still cut
                                    let mut dense: Vec<Pos2> = vec![];
                                    for (k, p) in st.pts.iter().enumerate() {
                                        if k > 0 {
                                            let a = st.pts[k - 1];
                                            let n = (((p.x - a.x).abs() / near).max((p.y - a.y).abs() / (near * asp)) * 2.0).ceil().max(1.0) as usize;
                                            for m in 1..n {
                                                let t = m as f32 / n as f32;
                                                dense.push(Pos2::new(a.x + (p.x - a.x) * t, a.y + (p.y - a.y) * t));
                                            }
                                        }
                                        dense.push(*p);
                                    }
                                    let mut run: Vec<Pos2> = vec![];
                                    let flush = |run: &mut Vec<Pos2>, out: &mut Vec<Ink>| {
                                        if run.len() >= 2 {
                                            out.push(Ink { color: st.color, base: st.base, w: st.w, pts: run.clone(), fill: None, dash: st.dash, hl: st.hl, raw: run.clone(), smooth: 0.0 });
                                        }
                                        run.clear();
                                    };
                                    for p in dense {
                                        if isnear(&p) { flush(&mut run, &mut out); } else { run.push(p); }
                                    }
                                    flush(&mut run, &mut out);
                                }
                                merge_hl(&mut out);
                                self.docs[d].ink[i] = out;
                            } else {
                            self.docs[d].ink[i].retain(|st| !st.pts.iter().any(|q| (q.x - rel.x).abs() < near && (q.y - rel.y).abs() < near * r.width() / r.height()));
                            }
                            let tbe = self.tb_edit;
                            let mut xi = 0usize;
                            self.docs[d].extras.retain(|e| {
                                let me = xi;
                                xi += 1;
                                if e.page != i || tbe == Some(me) { return true; }
                                let hit = |q: Pos2| (q.x - rel.x).abs() < near * 2.5 && (q.y - rel.y).abs() < near * 2.5 * r.width() / r.height();
                                !(hit(e.pos) || (e.kind == 1 && hit(e.b)) || (e.kind == 1 && hit(Pos2::new((e.pos.x + e.b.x) / 2.0, (e.pos.y + e.b.y) / 2.0))))
                            });
                        } else {
                            match &mut self.drawing {
                                Some((pg, pts)) if *pg == i => {
                                    let minstep = 3.0 / r.width();
                                    if pts.last().map_or(true, |l| (l.x - rel.x).abs() + (l.y - rel.y).abs() * r.height() / r.width() > minstep) {
                                        pts.push(rel);
                                    }
                                }
                                _ => self.drawing = Some((i, vec![rel])),
                            }
                        }
                    }
                }
                if resp.drag_stopped() {
                    if let Some((pg, pts)) = self.drawing.take() {
                        let sb = self.stroke_base();
                        let sm = self.cur_smooth();
                        let snapped = if self.tool == Tool::Highlight { self.snap_live(d, pg, &pts, sw) } else { None };
                        match snapped {
                            Some(lines) => {
                                for (a, b, y, h) in lines {
                                    let p2 = vec![Pos2::new(a, y), Pos2::new(b, y)];
                                    self.docs[d].ink[pg].push(Ink { color: sc, base: sb, w: h / 0.75, pts: p2.clone(), fill: None, dash: 0, hl: true, raw: p2, smooth: 0.0 });
                                }
                            }
                            None => self.docs[d].ink[pg].push(Ink { color: sc, base: sb, w: sw, pts: smooth_pts(&pts, sm), fill: None, dash: 0, hl: hl_now, raw: pts.clone(), smooth: sm }),
                        }
                        merge_hl(&mut self.docs[d].ink[pg]);
                        self.docs[d].redo.clear();
                        self.docs[d].last_op = 1;
                    }
                }
                if let Some((pg, pts)) = &self.drawing {
                    if *pg == i && !hl_now {
                        let ps: Vec<Pos2> = smooth_pts(pts, self.cur_smooth()).iter().map(|p| Pos2::new(r.min.x + p.x * r.width(), r.min.y + p.y * r.height())).collect();
                        clip.add(egui::Shape::line(ps, Stroke::new(sw * self.zoom, sc)));
                    }
                }
            }
        }
        self.docs[d].current = cur;
        self.docs[d].scroll = top;
        if let Some(xi) = self.tb_edit {
            if xi >= self.docs[d].extras.len() || self.tool != Tool::Text {
                self.tb_edit = None;
            } else if let Some((p0, kf, r)) = self.tb_scr.take() {
                // the options panel edits the box being typed in
                {
                    let e = &mut self.docs[d].extras[xi];
                    e.color = self.text_color;
                    e.size = self.text_size;
                    e.fam = self.text_fam;
                    e.border = self.text_border;
                    e.bg = self.text_bg;
                    e.bw = self.text_bw;
                    e.alpha = (self.text_opacity * 255.0) as u8;
                    e.dash = self.text_dash;
                }
                let mut done = false;
                let first = self.tb_focus;
                self.tb_focus = false;
                if !ctx.wants_keyboard_input() {
                    let events = ctx.input(|i| i.events.clone());
                    for ev in &events {
                        match ev {
                            egui::Event::Text(s) => {
                                let t: String = s.chars().filter(|c| !c.is_control()).collect();
                                if !t.is_empty() {
                                    let n = t.chars().count();
                                    insert_at(&mut self.docs[d].extras[xi].text, self.tb_caret, &t);
                                    self.tb_caret += n;
                                }
                            }
                            egui::Event::Paste(s) => {
                                if !s.is_empty() {
                                    let n = s.chars().count();
                                    insert_at(&mut self.docs[d].extras[xi].text, self.tb_caret, s);
                                    self.tb_caret += n;
                                }
                            }
                            egui::Event::Key { key: egui::Key::Backspace, pressed: true, .. } => {
                                if self.tb_caret > 0 {
                                    remove_at(&mut self.docs[d].extras[xi].text, self.tb_caret - 1);
                                    self.tb_caret -= 1;
                                }
                            }
                            egui::Event::Key { key: egui::Key::Delete, pressed: true, .. } => {
                                if self.tb_caret < self.docs[d].extras[xi].text.chars().count() {
                                    remove_at(&mut self.docs[d].extras[xi].text, self.tb_caret);
                                }
                            }
                            egui::Event::Key { key: egui::Key::Enter, pressed: true, .. } => {
                                insert_at(&mut self.docs[d].extras[xi].text, self.tb_caret, "\n");
                                self.tb_caret += 1;
                            }
                            egui::Event::Key { key: egui::Key::ArrowLeft, pressed: true, .. } | egui::Event::Key { key: egui::Key::ArrowRight, pressed: true, .. } => {
                                let right_dir = matches!(ev, egui::Event::Key { key: egui::Key::ArrowRight, .. });
                                self.tb_caret = tb_move(ctx, &self.docs[d].extras[xi], self.tb_caret, kf, r.width(), right_dir);
                            }
                            egui::Event::Key { key: egui::Key::ArrowUp, pressed: true, .. } => {
                                let (li, col) = line_col_of(&self.docs[d].extras[xi].text, self.tb_caret);
                                if li > 0 {
                                    self.tb_caret = caret_of_line_col(&self.docs[d].extras[xi].text, li - 1, col);
                                }
                            }
                            egui::Event::Key { key: egui::Key::ArrowDown, pressed: true, .. } => {
                                let (li, col) = line_col_of(&self.docs[d].extras[xi].text, self.tb_caret);
                                let nlines = self.docs[d].extras[xi].text.split('\n').count();
                                if li + 1 < nlines {
                                    self.tb_caret = caret_of_line_col(&self.docs[d].extras[xi].text, li + 1, col);
                                }
                            }
                            egui::Event::Key { key: egui::Key::Home, pressed: true, .. } => {
                                let (li, _) = line_col_of(&self.docs[d].extras[xi].text, self.tb_caret);
                                self.tb_caret = caret_of_line_col(&self.docs[d].extras[xi].text, li, 0);
                            }
                            egui::Event::Key { key: egui::Key::End, pressed: true, .. } => {
                                let (li, _) = line_col_of(&self.docs[d].extras[xi].text, self.tb_caret);
                                self.tb_caret = caret_of_line_col(&self.docs[d].extras[xi].text, li, usize::MAX);
                            }
                            egui::Event::Key { key: egui::Key::Escape, pressed: true, .. } => {
                                done = true;
                            }
                            _ => {}
                        }
                    }
                    let n = self.docs[d].extras[xi].text.chars().count();
                    if self.tb_caret > n {
                        self.tb_caret = n;
                    }
                }
                let lp = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("tbedit")));
                let (boxr, caret) = {
                    let ex = &self.docs[d].extras[xi];
                    let max_w_pt = wrap_max_pt(r.width() / kf, ex);
                    let boxr = draw_text_extra(&lp, ctx, p0, ex, kf, max_w_pt);
                    let fid = text_fid((ex.size * kf).max(4.0), ex.fam);
                    let row_h = ctx.fonts(|f| f.row_height(&fid));
                    let (li, col) = line_col_of(&ex.text, self.tb_caret);
                    let wl = AR_FACE.with(|f| wrapped_lines(ex, max_w_pt, f.as_ref()));
                    let mut row = 0usize;
                    for (k, w) in wl.iter().enumerate() {
                        if w.log_line < li || (w.log_line == li && w.start <= col) {
                            row = k;
                        }
                    }
                    let w = wl[row].clone();
                    let log_line = ex.text.split('\n').nth(w.log_line).unwrap_or("");
                    let seg: String = log_line.chars().skip(w.start).take(w.len).collect();
                    let col_in = col.saturating_sub(w.start);
                    let cx = p0.x + aredit::seg_caret(ctx, &fid, &seg, arabic::has_arabic(&seg), col_in);
                    (boxr, Pos2::new(cx, p0.y + row as f32 * row_h))
                };
                // keep the box size in sync while editing and clamp it to the page
                {
                    let sz = Pos2::new(boxr.width() / r.width(), boxr.height() / r.height());
                    let e = &mut self.docs[d].extras[xi];
                    e.b = sz;
                    let mx = (1.0 - sz.x - 0.004).max(0.002);
                    let my = (1.0 - sz.y - 0.004).max(0.002);
                    e.pos.x = e.pos.x.clamp(0.002, mx);
                    e.pos.y = e.pos.y.clamp(0.002, my);
                }
                let ch = self.docs[d].extras[xi].size * kf;
                let on = (ctx.input(|i| i.time) * 1.6) % 2.0 < 1.25;
                if on {
                    lp.line_segment([caret, caret + Vec2::new(0.0, ch.max(8.0))], Stroke::new(1.5_f32, self.docs[d].extras[xi].color));
                }
                lp.rect_stroke(boxr.expand(2.0), Rounding::same(3.0), Stroke::new(1.0_f32, accent()));
                ctx.request_repaint_after(std::time::Duration::from_millis(500));
                if !first && ctx.input(|i| i.pointer.primary_clicked()) {
                    if let Some(pp) = ctx.input(|i| i.pointer.interact_pos()) {
                        if !boxr.expand(10.0).contains(pp) {
                            done = true;
                        } else {
                            // click inside the box places the caret there
                            let ex = &self.docs[d].extras[xi];
                            let max_w_pt = wrap_max_pt(r.width() / kf, ex);
                            let fid = text_fid((ex.size * kf).max(4.0), ex.fam);
                            let row_h = ctx.fonts(|f| f.row_height(&fid));
                            let wl = AR_FACE.with(|f| wrapped_lines(ex, max_w_pt, f.as_ref()));
                            let row = (((pp.y - p0.y) / row_h).floor().max(0.0) as usize).min(wl.len().saturating_sub(1));
                            let w = wl[row].clone();
                            let log_line = ex.text.split('\n').nth(w.log_line).unwrap_or("");
                            let seg: String = log_line.chars().skip(w.start).take(w.len).collect();
                            let col_in = aredit::seg_hit(ctx, &fid, &seg, arabic::has_arabic(&seg), pp.x - p0.x);
                            self.tb_caret = caret_of_line_col(&ex.text, w.log_line, w.start + col_in);
                        }
                    }
                }
                if done {
                    if self.docs[d].extras[xi].text.trim().is_empty() {
                        self.docs[d].extras.remove(xi);
                    }
                    self.tb_edit = None;
                }
            }
        }
        self.tb_scr = None;

    }

    fn settings_popup(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        let sr = ctx.screen_rect();
        let size = Vec2::new((sr.width() - 60.0).clamp(300.0, 780.0), (sr.height() - 60.0).clamp(240.0, 560.0));
        let win = Rect::from_center_size(sr.center(), size);
        let mut close = false;
        let mut changed_paper = false;
        let mut changed_theme = false;
        let mut dim_click: Option<Pos2> = None;
        AnimArea::new("settings").fixed_pos(win.min).order(egui::Order::Foreground).show(ctx, |ui| { vid(ui, |ui| {
            ui.painter().rect_filled(sr, Rounding::ZERO, Color32::from_black_alpha(150));
            let bl = ui.interact(sr, egui::Id::new("settings_block"), Sense::click_and_drag());
            if bl.clicked() { dim_click = bl.interact_pointer_pos(); }
            ui.painter().rect_filled(win, Rounding::same(R_L), c_pop());
            ui.painter().rect_stroke(win, Rounding::same(R_L), Stroke::new(1.0_f32, c_border()));
            ui.painter().text(mx(win, win.min + Vec2::new(24.0, 26.0)), ax(Align2::LEFT_CENTER), tr("Preferences"), FontId::proportional(14.5), c_txt());
            let xr = Rect::from_center_size(mx(win, Pos2::new(win.max.x - 28.0, win.min.y + 26.0)), Vec2::splat(30.0));
            let xresp = ui.interact(xr, egui::Id::new("set_close"), Sense::click());
            if xresp.hovered() {
                ui.painter().rect_filled(xr, Rounding::same(R_M), c_hover());
            }
            paint_icon(ui.painter(), xr.center(), 7.0, Icon::Close, c_txt());
            if xresp.clicked() {
                close = true;
            }
            let nav_w = 190.0;
            ui.painter().line_segment([mx(win, Pos2::new(win.min.x + nav_w, win.min.y + 52.0)), mx(win, Pos2::new(win.min.x + nav_w, win.max.y - 12.0))], Stroke::new(1.0_f32, c_border()));
            let tabs: [(&str, Icon); 5] = [("General", Icon::Gear), ("View", Icon::Page), ("Commenting", Icon::Bubble), ("Measuring", Icon::Measure), ("Printing", Icon::Print)];
            for (k, (name, ic)) in tabs.iter().enumerate() {
                let r = mr(win, Rect::from_min_size(Pos2::new(win.min.x + 16.0, win.min.y + 64.0 + k as f32 * 52.0), Vec2::new(nav_w - 32.0, 40.0)));
                let resp = ui.interact(r, egui::Id::new(("set_tab", k)), Sense::click());
                let on = self.set_tab == k;
                if on {
                    ui.painter().rect_filled(r, Rounding::same(R_M), accent());
                } else if resp.hovered() {
                    ui.painter().rect_filled(r, Rounding::same(R_M), c_hover());
                }
                let col = if on { on_acc() } else { c_txt() };
                paint_icon(ui.painter(), Pos2::new(if rtl() { r.max.x - 22.0 } else { r.min.x + 22.0 }, r.center().y), 7.5, *ic, col);
                ui.painter().text(Pos2::new(if rtl() { r.max.x - 46.0 } else { r.min.x + 46.0 }, r.center().y), ax(Align2::LEFT_CENTER), tr(name), FontId::proportional(13.5), col);
                if resp.clicked() {
                    self.set_tab = k;
                }
            }
            let content = mr(win, Rect::from_min_max(Pos2::new(win.min.x + nav_w + 24.0, win.min.y + 56.0), Pos2::new(win.max.x - 24.0, win.max.y - 14.0)));
            ui.allocate_new_ui(egui::UiBuilder::new().max_rect(content), |ui| {
                rs_show(ui, "k3030", egui::ScrollArea::vertical().auto_shrink([false, false]), |ui| { vroot(ui, |ui| {
                    let head = |ui: &mut egui::Ui, t: &str| {
                        ui.add_space(10.0);
                        ui.label(egui::RichText::new(t).size(13.0).strong().color(c_txt()));
                        ui.add_space(10.0);
                    };
                    let panel = |ui: &mut egui::Ui, add: &mut dyn FnMut(&mut egui::Ui)| {
                        egui::Frame::none().fill(c_pill()).rounding(Rounding::same(R_L)).inner_margin(egui::Margin::same(16.0)).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            add(ui);
                        });
                    };
                    match self.set_tab {
                        0 => {
                            head(ui, &tr("Appearance"));
                            hz(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 14.0;
                                let cw = ((ui.available_width() - 3.0 * 10.0) / 4.0).floor().clamp(80.0, 126.0);
                                let sc = (cw - 20.0) / 106.0;
                                ui.spacing_mut().item_spacing.x = 10.0;
                                for k in [3usize, 0, 1, 2] {
                                    let name = &["Dark", "Light", "Black", "Auto"][k];
                                    let (r, resp) = ui.allocate_exact_size(Vec2::new(cw, 118.0), Sense::click());
                                    let on = if theme_auto() { k == 3 } else { theme() == k as u8 };
                                    ui.painter().rect_filled(r, Rounding::same(R_M), c_pill());
                                    if on {
                                        ui.painter().rect_stroke(r, Rounding::same(R_M), Stroke::new(1.5_f32, accent()));
                                    } else if resp.hovered() {
                                        ui.painter().rect_stroke(r, Rounding::same(R_M), Stroke::new(1.0_f32, c_border()));
                                    }
                                    let pr = Rect::from_min_size(r.min + Vec2::new(10.0, 10.0), Vec2::new(106.0 * sc, 72.0 * sc));
                                    let draw = |p: &egui::Painter, kind: usize| {
                                        let (bg, pn, ln) = match kind {
                                            0 => (Color32::from_rgb(33, 34, 39), Color32::from_rgb(58, 60, 68), Color32::from_rgb(120, 124, 140)),
                                            1 => (Color32::from_rgb(244, 244, 247), Color32::from_rgb(255, 255, 255), Color32::from_rgb(170, 174, 186)),
                                            _ => (Color32::from_rgb(16, 16, 19), Color32::from_rgb(34, 35, 40), Color32::from_rgb(100, 104, 118)),
                                        };
                                        p.rect_filled(pr, Rounding::same(6.0), bg);
                                        p.rect_filled(Rect::from_min_size(pr.min + Vec2::new(26.0, 8.0) * sc, Vec2::new(72.0, 56.0) * sc), Rounding::same(4.0), pn);
                                        for i in 0..4 {
                                            p.circle_filled(pr.min + Vec2::new(12.0, 14.0 + i as f32 * 14.0) * sc, 3.5 * sc, if i == 0 { accent() } else { ln });
                                            p.line_segment([pr.min + Vec2::new(34.0, 16.0 + i as f32 * 11.0) * sc, pr.min + Vec2::new(90.0, 16.0 + i as f32 * 11.0) * sc], Stroke::new(1.5_f32, if i == 0 { accent() } else { ln }));
                                        }
                                    };
                                    if k < 3 {
                                        draw(ui.painter(), k);
                                    } else {
                                        // Automatic: left half dark, right half light
                                        let half = Rect::from_min_max(pr.min, Pos2::new(pr.center().x, pr.max.y));
                                        let other = Rect::from_min_max(Pos2::new(pr.center().x, pr.min.y), pr.max);
                                        draw(&ui.painter().with_clip_rect(half), 0);
                                        draw(&ui.painter().with_clip_rect(other), 1);
                                    }
                                    ui.painter().text(Pos2::new(r.center().x, r.max.y - 18.0), Align2::CENTER_CENTER, tr(*name), FontId::proportional(13.0), if on { accent() } else { c_txt() });
                                    if resp.clicked() {
                                        if k == 3 {
                                            THEME_AUTO.with(|t| t.set(true));
                                            THEME.with(|t| t.set(resolve_auto_theme(ctx.system_theme().map(|s| s == egui::Theme::Light))));
                                        } else {
                                            THEME_AUTO.with(|t| t.set(false));
                                            THEME.with(|t| t.set(k as u8));
                                        }
                                        changed_theme = true;
                                    }
                                }
                            });
                            ui.add_space(16.0);
                            head(ui, &tr("Accent color"));
                            panel(ui, &mut |ui| {
                                let mut sel = accent_mode() as usize;
                                let dark = theme() != 1;
                                let sys = defapp::system_accent();
                                let items: Vec<(String, Color32)> = [(tr("System accent"), accent_rgb(0, dark, sys)), (tr("Purple"), accent_rgb(1, dark, sys)), (tr("Red"), accent_rgb(2, dark, sys))]
                                    .iter().map(|(n, c)| (n.clone(), Color32::from_rgb(c[0], c[1], c[2]))).collect();
                                if accent_rows(ui, &mut sel, &items) {
                                    set_accent_mode(sel as u8);
                                    if sel == 0 { SYS_ACCENT.with(|c| c.set(defapp::system_accent())); }
                                    reset_accent_cache();
                                    save_settings();
                                    changed_theme = true;
                                }
                            });
                            ui.add_space(16.0);
                            head(ui, &tr("Application Startup"));
                            panel(ui, &mut |ui| {
                                let st = defapp::STATE.load(std::sync::atomic::Ordering::Relaxed);
                                let ft = |k: &str| tr_inner(k, false).replace("%s", "ypdf");
                                let dark = theme() != 1;
                                hz(ui, |ui| {
                                    ui.spacing_mut().item_spacing.x = 10.0;
                                    let (ir, _) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
                                    let c = ir.center();
                                    let p = ui.painter();
                                    if st == 1 {
                                        p.circle_filled(c, 10.0, if dark { Color32::from_rgb(0x6C, 0xCB, 0x5F) } else { Color32::from_rgb(0x0F, 0x7B, 0x0F) });
                                        let gs = Stroke::new(1.8_f32, if dark { Color32::from_rgb(28, 28, 28) } else { Color32::WHITE });
                                        p.line_segment([c + Vec2::new(-4.2, 0.4), c + Vec2::new(-1.4, 3.4)], gs);
                                        p.line_segment([c + Vec2::new(-1.4, 3.4), c + Vec2::new(4.4, -3.4)], gs);
                                    } else {
                                        let (f, g) = if dark { (Color32::from_rgb(0xFC, 0xE1, 0x00), Color32::from_rgb(28, 28, 28)) } else { (Color32::from_rgb(0x9D, 0x5D, 0x00), Color32::WHITE) };
                                        p.circle_filled(c, 10.0, if st == 0 { c_strong() } else { f });
                                        if st == 2 {
                                            p.line_segment([c + Vec2::new(0.0, -5.0), c + Vec2::new(0.0, 1.5)], Stroke::new(1.8_f32, g));
                                            p.circle_filled(c + Vec2::new(0.0, 4.6), 1.1, g);
                                        }
                                    }
                                    let title = match st { 1 => ft("%s is your default PDF editor"), 2 => ft("%s is not your default PDF editor"), _ => tr_inner("Checking...", false) };
                                    wl_text(ui, &Logical::text(&title), 14.0, |t| egui::RichText::new(t).size(14.0).color(c_txt()));
                                });
                                ui.add_space(4.0);
                                wl_text(ui, &Logical::text(&if st == 1 { ft("All PDF files on this computer open in %s by default.") } else { ft("Make %s the default app to open PDF files.") }), 12.5, |t| egui::RichText::new(t).size(12.5).color(c_muted()));
                                if st == 2 {
                                    ui.add_space(6.0);
                                    if fl_button(ui, &tr("Make default"), true, 150.0).clicked() {
                                        defapp::make_default(ctx);
                                        self.def_hint = true;
                                    }
                                    if self.def_hint {
                                        wl_text(ui, &Logical::text(&ft("Windows opened Default apps. Choose %s for .pdf there.")), 12.0, |t| egui::RichText::new(t).size(12.0).color(c_muted()));
                                    }
                                }
                                ui.add_space(6.0);
                                let lab = sh(&ft("Notify me if %s is not the default PDF application"));
                                let lab = if rtl() { lab } else { ft("Notify me if %s is not the default PDF application") };
                                if fl_check(ui, &mut self.def_notify, &lab).changed() { self.def_dismissed = false; }
                            });
                            ui.add_space(16.0);
                            head(ui, &tr("Animations"));
                            panel(ui, &mut |ui| {
                                let mut sel = (2 - ANIM_LV.with(|c| c.get()).min(2)) as usize;
                                let labels = [tr("Normal"), tr("Short"), tr("Off")];
                                if fl_seg(ui, &mut sel, &labels) { ANIM_LV.with(|c| c.set(2 - sel as u8)); save_settings(); }
                            });
                            ui.add_space(16.0);
                            head(ui, &tr("Basic Tools"));
                            panel(ui, &mut |ui| {
                                // two separate switches: how the app closes, and whether the last session comes back
                                let labels = ["Always close all tabs", "Clear invalid document history from Recent List when restarting", "Restore the tabs from the last session", "", ""]; // slots 3 (area capture) and 4 (hardware acceleration) are gone, saved slots kept
                                for (i, lab) in labels.iter().enumerate() {
                                    if lab.is_empty() { continue; }
                                    // hardware acceleration is not available yet, so that row stays greyed
                                    let dis = i == 4;
                                    hz(ui, |ui| {
                                        let (br, bresp) = ui.allocate_exact_size(Vec2::splat(18.0), if dis { Sense::hover() } else { Sense::click() });
                                        let on = self.set_opts[i];
                                        if dis {
                                            ui.painter().rect_stroke(br, Rounding::same(4.0), Stroke::new(1.5_f32, c_muted().gamma_multiply(0.45)));
                                        } else if on {
                                            ui.painter().rect_filled(br, Rounding::same(4.0), accent());
                                            let c = br.center();
                                            ui.painter().add(egui::Shape::line(vec![c + Vec2::new(-4.5, 0.5), c + Vec2::new(-1.5, 3.5), c + Vec2::new(4.5, -3.5)], Stroke::new(1.8_f32, on_acc())));
                                        } else {
                                            ui.painter().rect_stroke(br, Rounding::same(4.0), Stroke::new(1.5_f32, c_muted()));
                                        }
                                        let tc = if dis { c_muted().gamma_multiply(0.6) } else { c_txt() };
                                        let lresp = ui.add(egui::Label::new(egui::RichText::new(tr(*lab)).size(13.0).color(tc)).wrap().sense(if dis { Sense::hover() } else { Sense::click() }));
                                        if !dis && (bresp.clicked() || lresp.clicked()) {
                                            self.set_opts[i] = !self.set_opts[i];
                                        }
                                    });
                                    ui.add_space(8.0);
                                }
                            });
                            ui.add_space(16.0);
                            head(ui, &tr("Application Language"));
                            panel(ui, &mut |ui| {
                                let langs = ["English", "Arabic"];
                                let names = [tr("English (English)"), tr("Arabic (Arabic)")];

                                let mut l = lang();
                                fl_combo(ui, "applang", 120.0, (names[l as usize].clone()).to_string(), |ui| {
                                    for (k, n) in names.iter().enumerate() {
                                        let _ = langs[k];
                                        fl_val(ui, &mut l, k as u8, n.clone());
                                    }
                                });
                                if l != lang() {
                                    LANG.with(|c| c.set(l));
                                    save_settings();
                                }
                                ui.add_space(6.0);
                            });
                        }
                        1 => {
                            head(ui, &tr("Page View"));
                            panel(ui, &mut |ui| {
                                let w = ((ui.available_width() - 16.0) / 2.0).max(80.0);
                                hz(ui, |ui| {
                                    ui.spacing_mut().item_spacing.x = 16.0;
                                    for k in 0..2 {
                                        let (r, cresp) = ui.allocate_exact_size(Vec2::new(w, 96.0), Sense::click());
                                        let on = (k == 1) == self.view_two;
                                        if cresp.clicked() { self.view_two = k == 1; }
                                        ui.painter().rect_filled(r, Rounding::same(R_M), c_panel());
                                        ui.painter().rect_stroke(r, Rounding::same(R_M), Stroke::new(if on { 1.5 } else { 1.0_f32 }, if on { accent() } else { c_border() }));
                                        let pg = Color32::from_rgb(245, 245, 248);
                                        let cx = r.center().x;
                                        let pages: Vec<Rect> = if k == 0 {
                                            (0..2).map(|i| Rect::from_min_size(Pos2::new(cx - 28.0, r.min.y + 6.0 + i as f32 * 50.0), Vec2::new(56.0, 44.0))).collect()
                                        } else {
                                            (0..2).flat_map(|i| (0..2).map(move |j| (i, j))).map(|(i, j)| Rect::from_min_size(Pos2::new(cx - 58.0 + j as f32 * 60.0, r.min.y + 6.0 + i as f32 * 50.0), Vec2::new(56.0, 44.0))).collect()
                                        };
                                        let clip = ui.painter().with_clip_rect(r.shrink(1.0));
                                        for p in pages {
                                            clip.rect_filled(p, Rounding::same(2.0), pg);
                                            for l in 0..3 {
                                                clip.line_segment([p.min + Vec2::new(6.0, 12.0 + l as f32 * 9.0), p.min + Vec2::new(46.0, 12.0 + l as f32 * 9.0)], Stroke::new(2.0_f32, Color32::from_gray(200)));
                                            }
                                        }
                                    }
                                });
                                ui.add_space(8.0);
                                hz(ui, |ui| {
                                    ui.spacing_mut().item_spacing.x = 16.0;
                                    for k in 0..2 {
                                        let (r, rresp) = ui.allocate_exact_size(Vec2::new(w, 24.0), Sense::click());
                                        let c = Pos2::new(r.min.x + 12.0, r.center().y);
                                        let on = (k == 1) == self.view_two;
                                        if rresp.clicked() { self.view_two = k == 1; }
                                        ui.painter().circle_filled(c, 9.0, if on { accent() } else { c_hover() });
                                        if on {
                                            ui.painter().add(egui::Shape::line(vec![c + Vec2::new(-3.5, 0.5), c + Vec2::new(-1.0, 3.0), c + Vec2::new(3.5, -2.5)], Stroke::new(1.6_f32, on_acc())));
                                        }
                                        let lab = if k == 0 { "Single Page" } else { "Two Pages" };
                                        ui.painter().text(Pos2::new(r.min.x + 30.0, r.center().y), Align2::LEFT_CENTER, tr(lab), FontId::proportional(13.0), if on { c_txt() } else { c_muted() });
                                    }
                                });
                                let rows: [(&str, bool); 2] = [("Enable Scrolling", true), ("Show Cover Page in Two Page View", true)];
                                for (i, (lab, enabled)) in rows.iter().enumerate() {
                                    ui.add_space(10.0);
                                    let (ln, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                                    ui.painter().rect_filled(ln, Rounding::ZERO, c_border());
                                    ui.add_space(10.0);
                                    let (r, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 30.0), if *enabled { Sense::click() } else { Sense::hover() });
                                    let on = if i == 0 { self.scroll_cont } else { self.cover_pg };
                                    let (lx, la) = if rtl() { (r.max.x, Align2::RIGHT_CENTER) } else { (r.min.x, Align2::LEFT_CENTER) };
                                    ui.painter().text(Pos2::new(lx, r.center().y), la, tr(*lab), FontId::proportional(13.0), if *enabled { c_txt() } else { c_muted().gamma_multiply(0.6) });
                                    let tg = Rect::from_center_size(Pos2::new(if rtl() { r.min.x + 22.0 } else { r.max.x - 22.0 }, r.center().y), Vec2::new(40.0, 20.0));
                                    let tt = hov_t(ui.ctx(), resp.id.with("tg"), on);
                                    if *enabled {
                                        fl_toggle_paint(ui.painter(), tg, on, resp.hovered(), resp.is_pointer_button_down_on(), tt);
                                        let (ox, oa) = if rtl() { (tg.max.x + 10.0, Align2::LEFT_CENTER) } else { (tg.min.x - 10.0, Align2::RIGHT_CENTER) };
                                        ui.painter().text(Pos2::new(ox, r.center().y), oa, if on { tr("ON") } else { tr("OFF") }, FontId::proportional(12.0), c_txt());
                                    } else {
                                        ui.painter().rect_stroke(tg, Rounding::same(10.0), Stroke::new(1.0_f32, c_muted().gamma_multiply(0.4)));
                                        ui.painter().circle_filled(Pos2::new(if rtl() { tg.max.x - 10.0 } else { tg.min.x + 10.0 }, tg.center().y), 5.0, c_muted().gamma_multiply(0.4));
                                    }
                                    if *enabled && resp.clicked() { if i == 0 { self.scroll_cont = !self.scroll_cont; } else { self.cover_pg = !self.cover_pg; } }
                                }
                                ui.add_space(10.0);
                                let (ln, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                                ui.painter().rect_filled(ln, Rounding::ZERO, c_border());
                                ui.add_space(10.0);
                                ui.label(egui::RichText::new(tr("Background & Display")).size(13.0).color(c_txt()));
                                ui.add_space(10.0);
                                hzw(ui, |ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(12.0, 12.0);
                                    for (k, (name, rgb)) in PAPERS.iter().enumerate() {
                                        let (r, rs) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::click());
                                        let col = Color32::from_rgb(rgb[0] as u8, rgb[1] as u8, rgb[2] as u8);
                                        let dk = rgb[0] < 60;
                                        ui.painter().rect_filled(r, Rounding::same(8.0), col);
                                        ui.painter().rect_stroke(r, Rounding::same(8.0), Stroke::new(1.0_f32, c_border()));
                                        let tc = if dk { Color32::from_gray(210) } else { Color32::from_gray(120) };
                                        ui.painter().text(r.min + Vec2::new(8.0, 12.0), Align2::LEFT_CENTER, "Aa", FontId::proportional(10.0), tc);
                                        for l in 0..2 {
                                            ui.painter().line_segment([r.min + Vec2::new(8.0, 26.0 + l as f32 * 6.0), r.min + Vec2::new(36.0, 26.0 + l as f32 * 6.0)], Stroke::new(1.5_f32, tc));
                                        }
                                        if PAPER_IX.with(|t| t.get()) == k {
                                            ui.painter().rect_stroke(r.expand(3.0), Rounding::same(10.0), Stroke::new(2.0_f32, accent()));
                                        }
                                        let _ = name;
                                        if rs.clicked() {
                                            PAPER_IX.with(|t| t.set(k));
                                            changed_paper = true;
                                        }
                                    }
                                });
                            });
                            ui.add_space(16.0);
                            head(ui, &tr("Page layout"));
                            panel(ui, &mut |ui| {
                                let names = ["Default", "Fit width", "Fit height", "Actual size"];
                                fl_combo(ui, "viewzoom", 180.0, tr(names[self.view_zoom as usize]), |ui| {
                                    for (k, n) in names.iter().enumerate() {
                                        fl_val(ui, &mut self.view_zoom, k as u8, tr(*n));
                                    }
                                });
                                ui.add_space(8.0);
                                let mut a = self.always_scale;
                                fl_check(ui, &mut a, &tr("Always open the document at this scale"));
                                self.always_scale = a;
                                ui.add_space(2.0);
                            });
                            ui.add_space(16.0);
                            head(ui, &tr("Resolution"));
                            panel(ui, &mut |ui| {
                                let sysd = format!("{}", (96.0 * ui.ctx().pixels_per_point()).round() as u32);
                                for k in 0..3u8 {
                                    let (r, rr) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 32.0), Sense::click());
                                    let on = self.res_mode == k;
                                    if rr.clicked() { self.res_mode = k; }
                                    let c = Pos2::new(if rtl() { r.max.x - 12.0 } else { r.min.x + 12.0 }, r.center().y);
                                    ui.painter().circle_filled(c, 9.0, if on { accent() } else { c_hover() });
                                    if on { ui.painter().circle_filled(c, 3.5, on_acc()); }
                                    let lab = match k { 0 => format!("{}", tr("Default (96 pixels per inch)")), 1 => format!("{}", tr("System settings")), _ => format!("{}", tr("Custom")) };
                                    let (tx, ta) = if rtl() { (r.max.x - 30.0, Align2::RIGHT_CENTER) } else { (r.min.x + 30.0, Align2::LEFT_CENTER) };
                                    ui.painter().text(Pos2::new(tx, r.center().y), ta, lab, FontId::proportional(13.0), c_txt());
                                    if k == 1 {
                                        let g = ui.painter().layout_no_wrap(sysd.clone(), FontId::proportional(12.0), c_muted());
                                        let nx = if rtl() { r.min.x + 8.0 } else { r.max.x - 8.0 - g.size().x };
                                        ui.painter().galley(Pos2::new(nx, r.center().y - g.size().y / 2.0), g, c_muted());
                                    }
                                }
                                ui.add_space(4.0);
                                let en = self.res_mode == 2;
                                let (r, _) = ui.allocate_exact_size(Vec2::new(120.0, 32.0), Sense::hover());
                                let mut tx = self.res_txt.clone();
                                if en {
                                    let mut ao = aredit::Opts::new(FontId::proportional(13.0), c_txt());
                                    ao.rect = Some(r);
                                    ao.margin = Vec2::new(10.0, 0.0);
                                    ao.max_chars = 3;
                                    ao.ui_rtl = false;
                                    fluent_box(&mut ao);
                                    let _ = aredit::edit(ui, egui::Id::new("res_te"), &mut tx, &ao);
                                    tx.retain(|c| c.is_ascii_digit());
                                    if let Ok(v) = tx.parse::<f32>() { self.res_dpi = v.clamp(50.0, 300.0); }
                                    self.res_txt = tx;
                                } else {
                                    ui.painter().rect_filled(r, Rounding::same(R_S), c_hover().gamma_multiply(0.5));
                                    ui.painter().text(r.center(), Align2::CENTER_CENTER, &self.res_txt, FontId::proportional(13.0), c_muted().gamma_multiply(0.6));
                                }
                                ui.add_space(6.0);
                            });
                        }
                        2 => {
                            head(ui, &tr("Toolbar"));
                            panel(ui, &mut |ui| {
                                for k in 0..2 {
                                    let (r, rr) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 28.0), Sense::click());
                                    let on = (k == 0) == self.keep_tool;
                                    if rr.clicked() { self.keep_tool = k == 0; }
                                    let c = Pos2::new(if rtl() { r.max.x - 12.0 } else { r.min.x + 12.0 }, r.center().y);
                                    ui.painter().circle_filled(c, 9.0, if on { accent() } else { c_hover() });
                                    if on { ui.painter().circle_filled(c, 3.5, on_acc()); }
                                    let lab = if k == 0 { "Keep the comment tools selected" } else { "Don't keep the comment tools selected" };
                                    let (tx, ta) = if rtl() { (r.max.x - 30.0, Align2::RIGHT_CENTER) } else { (r.min.x + 30.0, Align2::LEFT_CENTER) };
                                    ui.painter().text(Pos2::new(tx, r.center().y), ta, tr(lab), FontId::proportional(13.0), c_txt());
                                }
                                ui.add_space(4.0);
                                ui.add_space(10.0);
                                let mut ao2 = self.annot_open;
                                fl_check(ui, &mut ao2, &tr("Open the comment toolbar when a document opens"));
                                self.annot_open = ao2;
                            });
                            ui.add_space(16.0);
                            head(ui, &tr("Options"));
                            panel(ui, &mut |ui| {
                                let mut a = self.align_auto;
                                fl_check(ui, &mut a, &tr("Align elements automatically"));
                                self.align_auto = a;
                                ui.add_space(2.0);
                            });
                            ui.add_space(16.0);
                            head(ui, &tr("Author"));
                            panel(ui, &mut |ui| {
                                let w = (ui.available_width() - 20.0).min(300.0);
                                let (r, _) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::hover());
                                let mut auth = self.author.clone();
                                let mut ao = aredit::Opts::new(FontId::proportional(13.0), c_txt());
                                ao.rect = Some(r);
                                ao.margin = Vec2::new(10.0, 0.0);
                                ao.pad_end = 24.0;
                                ao.max_chars = 40;
                                ao.ui_rtl = rtl();
                                fluent_box(&mut ao);
                                let _ = aredit::edit(ui, egui::Id::new("author_te"), &mut auth, &ao);
                                if auth.chars().count() > 40 { auth = auth.chars().take(40).collect(); }
                                if !auth.is_empty() {
                                    let xr = Rect::from_center_size(Pos2::new(if rtl() { r.min.x + 18.0 } else { r.max.x - 18.0 }, r.center().y), Vec2::splat(24.0));
                                    let xr_resp = ui.interact(xr, egui::Id::new("author_clear"), Sense::click());
                                    paint_icon(ui.painter(), xr.center(), 4.5, Icon::Close, if xr_resp.hovered() { c_txt() } else { c_muted() });
                                    if xr_resp.clicked() { auth.clear(); }
                                }
                                self.author = auth;
                                ui.add_space(6.0);
                            });
                            ui.add_space(16.0);
                            head(ui, &tr("Note text size"));
                            panel(ui, &mut |ui| {
                                hz(ui, |ui| {
                                    let cur = NOTE_FONT.with(|t| t.get());
                                    for (lab, dl) in [("A-", -1.0f32), ("A+", 1.0f32)] {
                                        let (r, rs) = ui.allocate_exact_size(Vec2::new(46.0, 32.0), Sense::click());
                                        ui.painter().rect_filled(r, Rounding::same(R_M), c_hover());
                                        ui.painter().text(r.center(), Align2::CENTER_CENTER, lab, FontId::proportional(13.5), c_txt());
                                        if rs.clicked() {
                                            NOTE_FONT.with(|t| t.set((cur + dl).clamp(10.0, 32.0)));
                                        }
                                    }
                                    ui.label(egui::RichText::new(format!("{:.0} pt", cur)).size(13.0).color(c_txt()));
                                });
                            });
                            ui.add_space(16.0);
                            head(ui, &tr("Note font"));
                            panel(ui, &mut |ui| {
                                let fams: Vec<String> = FAMS.with(|f| f.borrow().iter().map(|x| x.0.clone()).collect());
                                hzw(ui, |ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                    for (k, name) in fams.iter().enumerate() {
                                        let on = NOTE_FAM.with(|t| t.get()) == k;
                                        let fnt = FAMS.with(|f| f.borrow()[k].1.clone());
                                        let fid = if fnt.is_empty() { FontId::proportional(12.5) } else { FontId::new(12.5, egui::FontFamily::Name(fnt.into())) };
                                        let w = ui.fonts(|f| f.layout_no_wrap(name.clone(), fid.clone(), Color32::WHITE).size().x) + 20.0;
                                        let (r, rs) = ui.allocate_exact_size(Vec2::new(w, 28.0), Sense::click());
                                        ui.painter().rect_filled(r, Rounding::same(R_M), if on { accent() } else { c_hover() });
                                        ui.painter().text(r.center(), Align2::CENTER_CENTER, name, fid, if on { on_acc() } else { c_txt() });
                                        if rs.clicked() {
                                            NOTE_FAM.with(|t| t.set(k));
                                        }
                                    }
                                });
                            });
                        }
                        4 => {
                            head(ui, &tr("Printing"));
                            panel(ui, &mut |ui| {
                                let mut on = self.print_annots;
                                if fl_check(ui, &mut on, &tr("Print comments and highlights")).changed() { self.print_annots = on; }
                                ui.add_space(6.0);
                                // wl takes the English key and does the wrapping and shaping itself; handing it an
                                // already shaped string shaped it twice, which is what came out reversed on screen
                                wl(ui, "When this is on, comments, highlights, pen marks, signatures and stamps are printed on the page.", 12.0, |t| egui::RichText::new(t).size(12.0).color(c_muted()));
                                ui.add_space(14.0);
                                wl(ui, "Print window", 13.0, |t| egui::RichText::new(t).size(13.0).color(c_txt()));
                                ui.add_space(8.0);
                                let mut sel = self.print_ui as usize;
                                let labels = [tr("Modern"), tr("Classic")];
                                if lite_filter(ui, &mut sel, &labels) { self.print_ui = sel as u8; }
                            });
                        }
                        _ => {
                            head(ui, &tr("Measuring"));
                            panel(ui, &mut |ui| {
                                let labels = ["cm".to_string(), "in".to_string(), "pt".to_string()];
                                ui.label(egui::RichText::new(tr("Unit")).strong().color(c_txt()));
                                let mut sel = self.meas_unit as usize;
                                if fl_chips(ui, &mut sel, &labels) { self.meas_unit = sel as u8; }
                                ui.add_space(10.0);
                                hz(ui, |ui| {
                                    ui.label(egui::RichText::new(tr("Color")).strong().color(c_txt()));
                                    ui.with_layout(lay_end(), |ui| { fl_color_button(ui, &mut self.meas_color); });
                                });
                            });
                        }
                    }
                })});
            });
        })});
        if let Some(p) = dim_click {
            if !win.contains(p) { close = true; }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            close = true;
        }
        if close {
            self.settings_open = false;
        }
        if changed_theme {
            apply_theme(ctx);
        }
        if changed_paper {
            self.tex.clear(); self.cpu_pg.clear();
            self.thumbs.clear();
        }
    }

    fn overlays(&mut self, ctx: &egui::Context, area: Rect) {
        let pill = |ui: &mut egui::Ui, add: &mut dyn FnMut(&mut egui::Ui)| {
            egui::Frame::none().fill(c_pill()).shadow(bar_shadow()).rounding(Rounding::same(R_M)).inner_margin(egui::Margin::symmetric(6.0, 6.0)).show(ui, |ui| add(ui));
        };
        self.ink_menu(ctx);
        self.measure_menu(ctx);
        self.sig_dialog(ctx);
        self.unsaved_flow(ctx);
        self.home_menu(ctx);
        self.sticker_menu(ctx);
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::ALT, egui::Key::P)) {
            // branch build only: asks whether the modern print path exists, and says so
            match print::modern_probe(self.hwnd) {
                0 => self.status = "Modern print path: available.".to_string(),
                1 => self.status = "Modern print path: no interop.".to_string(),
                2 => self.status = "Modern print path: no manager.".to_string(),
                _ => {}
            }
        } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::P)) {
            if let Some(d) = self.active { if d < self.docs.len() { self.print_quick(d); } }
        } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::P)) {
            self.print_now();
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S)) {
            if let Some(d) = self.active { if d < self.docs.len() { self.save_dlg = Some(d); } }
        }
        // Ctrl+C does not arrive as Key::C: the window layer turns the shortcut into Event::Copy.
        // The raw key check stays for any platform that still delivers a plain key press.
        let copy_ev = ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy)));
        let copy_key = ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::C));
        if self.tsel.is_some() && !ctx.wants_keyboard_input() && (copy_ev || copy_key) {
            ctx.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Copy)));
            self.copy_textsel(ctx);
        }
        if self.tool == Tool::Select && !ctx.wants_keyboard_input() && ctx.input(|i| i.key_pressed(egui::Key::Delete)) {
            if let Some(d) = self.active {
                if let Some(k) = self.sel_stk.take() {
                    if k < self.docs[d].stickers.len() {
                        self.docs[d].stickers.remove(k);
                    }
                } else if let Some((pg, k)) = self.sel_ink {
                    if pg < self.docs[d].ink.len() && k < self.docs[d].ink[pg].len() {
                        self.docs[d].ink[pg].remove(k);
                    }
                    self.sel_ink = None;
                } else if let Some(k) = self.sel_ex.take() {
                    if k < self.docs[d].extras.len() {
                        self.snap_extras(d);
                        self.docs[d].extras.remove(k);
                    }
                }
            }
        }
        self.note_menu(ctx);
        self.note_editor(ctx);
        self.save_dialog(ctx);
        self.default_notice(ctx);
        self.dir_notice(ctx);
        if let Some(t0) = self.copy_toast_t {
            // the copy toast goes away by itself; the other status messages stay until the next action
            if ctx.input(|i| i.time) - t0 > 2.0 {
                if self.status == "Copied" { self.status.clear(); }
                self.copy_toast_t = None;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(200));
            }
        }
        if !self.status.is_empty() {
            let st = self.status.clone();
            self.toast_ui(ctx, &st);
        }
        if let Some(d) = self.active {
            if d < self.docs.len() && self.docs[d].pend && !self.organizer {
                let mut open_org = false;
                egui::Area::new(egui::Id::new("pendbadge")).anchor(Align2::CENTER_TOP, Vec2::new(0.0, 106.0)).order(egui::Order::Foreground).show(ctx, |ui| { vid(ui, |ui| {
                    pill(ui, &mut |ui| {
                        let r = ui.add(egui::Label::new(egui::RichText::new(tr("Pending page changes. They are applied when you save.")).size(12.0).color(Color32::from_rgb(230, 150, 60))).sense(Sense::click()));
                        if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() { open_org = true; }
                    });
                })});
                if open_org { self.organizer = true; }
            }
        }
        if let Some(d) = self.active {
            // annotation toolbar
            let all: [(Tool, Icon); 12] = [(Tool::Select, Icon::Select), (Tool::TextSel, Icon::TextSel), (Tool::Highlight, Icon::Marker), (Tool::Text, Icon::TextT), (Tool::Sticky, Icon::Bubble), (Tool::Pencil, Icon::Pencil), (Tool::Eraser, Icon::Eraser), (Tool::Shape, Icon::Rect), (Tool::Measure, Icon::Measure), (Tool::Sticker, Icon::Face), (Tool::Stamp, Icon::Stamp), (Tool::Sign, Icon::Sign)];
            let all_tips: [&str; 12] = ["Select / move annotations", "Select text and copy", "Highlight", "Text Box", "Sticky Note", "Pencil", "Eraser", "Shapes", "Measure", "Stickers", "Stamp", "Signature"];
            // a file with no text layer at all gets no text tools: the button would do nothing
            let has_text = self.docs[d].has_text;
            if !has_text && self.tool == Tool::TextSel { self.tool = Tool::Select; self.popup = false; }
            let tools: Vec<(Tool, Icon, &str)> = all.iter().zip(all_tips.iter()).filter(|((t, _), _)| has_text || *t != Tool::TextSel).map(|((t, g), tip)| (*t, *g, *tip)).collect();
            let tb_x = area.center().x - 291.0 + if has_text { 0.0 } else { 21.0 };
            let mut btn_x = vec![0.0f32; tools.len()];
            if !self.annot_hidden { egui::Area::new(egui::Id::new("annot")).fixed_pos(Pos2::new(tb_x, area.min.y + 12.0)).order(egui::Order::Foreground).show(ctx, |ui| { vid(ui, |ui| {
                pill(ui, &mut |ui| {
                    hz(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        for (k, (t, g, tip)) in tools.iter().enumerate() {
                            let resp = icon_btn_sz(ui, *g, self.tool == *t, 34.0, 9.5).on_hover_text(tr(tip));
                            btn_x[k] = resp.rect.min.x;
                            if resp.clicked() {
                                if self.tool == *t {
                                    self.popup = !self.popup;
                                } else {
                                    self.tool = *t;
                                    self.popup = true;
                                    self.tool_sticky = false;
                                }
                            }
                            if resp.double_clicked() {
                                // double-click keeps this tool selected after each placement
                                self.tool = *t;
                                self.popup = true;
                                self.tool_sticky = *t != Tool::Select;
                            }
                        }
                        let (r, resp) = ui.allocate_exact_size(Vec2::new(64.0, 34.0), Sense::click());
                        ui.painter().rect_filled(r, Rounding::same(R_M), c_hover());
                        ui.painter().text(r.center(), Align2::CENTER_CENTER, tr("Close"), FontId::proportional(13.0), c_txt());
                        if resp.clicked() {
                            // close = leave the commenting tools and collapse the bar; the
                            // "Comment tools" button under undo/save brings it back
                            self.tool = Tool::Select;
                            self.tool_sticky = false;
                            self.popup = false;
                            self.popup_pinned = false;
                            self.annot_hidden = true;
                        }
                    });
                });
            })}); }
            let k = tools.iter().position(|(t, _, _)| *t == self.tool).unwrap_or(0);
            if self.popup && !self.annot_hidden {
                self.tool_popup(ctx, Pos2::new(if rtl() { btn_x[k] + 54.0 } else { btn_x[k] - 20.0 }, area.min.y + 66.0));
            }
            // undo / redo
            let kb_ok = !ctx.wants_keyboard_input() && self.tb_edit.is_none() && self.editing.is_none();
            let kb_redo = kb_ok && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::Z) || i.consume_key(egui::Modifiers::COMMAND, egui::Key::Y));
            let kb_undo = kb_ok && !kb_redo && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Z));
            egui::Area::new(egui::Id::new("undo")).fixed_pos(Pos2::new(if rtl() { area.min.x + 12.0 } else { area.max.x - 132.0 }, area.min.y + 10.0)).order(egui::Order::Foreground).show(ctx, |ui| { vid_p(ui, 12.0, |ui| {
                pill(ui, &mut |ui| {
                    hz(ui, |ui| {
                        if icon_btn(ui, Icon::Undo, false).on_hover_text(tr("Undo")).clicked() || kb_undo {
                            let doc = &mut self.docs[d];
                            if doc.last_op == 3 && !doc.mark_undo.is_empty() {
                                let cur = std::mem::replace(&mut doc.marks, doc.mark_undo.pop().unwrap());
                                doc.mark_redo.push(cur);
                            } else {
                            let has_ink = doc.ink.iter().any(|v| !v.is_empty());
                            let take_ex = if doc.last_op == 1 { !has_ink && !doc.ex_undo.is_empty() } else { !doc.ex_undo.is_empty() };
                            if take_ex {
                                if let Some(snap) = doc.ex_undo.pop() {
                                    let cur = std::mem::replace(&mut doc.extras, snap);
                                    doc.ex_redo.push(cur);
                                }
                                if doc.ex_undo.is_empty() {
                                    doc.last_op = 0;
                                }
                            } else {
                                let pg = doc.current;
                                let target = (0..doc.ink.len()).rev().find(|&p| !doc.ink[p].is_empty()).unwrap_or(pg);
                                if let Some(s) = doc.ink[target].pop() {
                                    doc.redo.push((target, s));
                                }
                                if !doc.ink.iter().any(|v| !v.is_empty()) {
                                    doc.last_op = 0;
                                }
                            }
                            }
                        }
                        if icon_btn(ui, Icon::Save, false).on_hover_text(tr("Save a copy with annotations")).clicked() {
                            self.save_dlg = Some(d);
                        }
                        if icon_btn(ui, Icon::Redo, false).on_hover_text(tr("Redo")).clicked() || kb_redo {
                            let doc = &mut self.docs[d];
                            if doc.last_op == 3 && !doc.mark_redo.is_empty() {
                                let cur = std::mem::replace(&mut doc.marks, doc.mark_redo.pop().unwrap());
                                doc.mark_undo.push(cur);
                            } else {
                            let take_ex = if doc.last_op == 1 { doc.redo.is_empty() && !doc.ex_redo.is_empty() } else { !doc.ex_redo.is_empty() };
                            if take_ex {
                                if let Some(snap) = doc.ex_redo.pop() {
                                    let cur = std::mem::replace(&mut doc.extras, snap);
                                    doc.ex_undo.push(cur);
                                }
                                doc.last_op = 2;
                            } else if let Some((p, s)) = doc.redo.pop() {
                                doc.ink[p].push(s);
                                doc.last_op = 1;
                            }
                            }
                        }
                    });
                });
            })});
            // collapsed annotation bar: the button that brings it back, under undo / save
            if self.annot_hidden {
                egui::Area::new(egui::Id::new("annshow")).fixed_pos(Pos2::new(if rtl() { area.min.x + 12.0 } else { area.max.x - 132.0 }, area.min.y + 64.0)).order(egui::Order::Foreground).show(ctx, |ui| { vid_p(ui, 12.0, |ui| {
                    pill(ui, &mut |ui| {
                        let g = ui.painter().layout_no_wrap(tr("Comment tools"), FontId::proportional(13.0), c_txt());
                        let (r, resp) = ui.allocate_exact_size(Vec2::new(g.size().x + 48.0, 34.0), Sense::click());
                        if resp.hovered() { ui.painter().rect_filled(r, Rounding::same(R_M), c_hover()); }
                        let isr = rtl();
                        let ix = if isr { r.max.x - 17.0 } else { r.min.x + 17.0 };
                        paint_icon(ui.painter(), Pos2::new(ix, r.center().y), 9.5, Icon::Chat, c_txt());
                        let gx = if isr { r.max.x - 32.0 - g.size().x } else { r.min.x + 32.0 };
                        ui.painter().galley(Pos2::new(gx, r.center().y - g.size().y / 2.0), g, c_txt());
                        if resp.clicked() { self.annot_hidden = false; }
                    });
                })});
            }
            // bottom right: page counter + zoom
            let n = self.docs[d].sizes.len();
            let cur = self.docs[d].current + 1;
            egui::Area::new(egui::Id::new("zoom")).anchor(ax(Align2::RIGHT_BOTTOM), Vec2::new(sx(-12.0), -12.0)).order(egui::Order::Foreground).show(ctx, |ui| { vid_p(ui, 12.0, |ui| {
                pill(ui, &mut |ui| {
                    hz(ui, |ui| {
                        if icon_btn(ui, Icon::ChevL, false).on_hover_text(tr("Previous page")).clicked() {
                            let c = self.docs[d].current;
                            self.docs[d].jump = Some(step_page(c, n, self.view_two, self.cover_pg, false));
                        }
                        if icon_btn(ui, Icon::ChevR, false).on_hover_text(tr("Next page")).clicked() {
                            let c = self.docs[d].current;
                            self.docs[d].jump = Some(step_page(c, n, self.view_two, self.cover_pg, true));
                        }
                        if self.page_edit.is_none() {
                            let (cr, cresp) = ui.allocate_exact_size(Vec2::new(54.0, 32.0), Sense::click());
                            if cresp.hovered() { ui.painter().rect_filled(cr, Rounding::same(R_M), c_hover()); }
                            ui.painter().text(cr.center(), Align2::CENTER_CENTER, format!("{cur} / {n}"), FontId::proportional(12.5), c_txt());
                            if cresp.clicked() {
                                self.page_edit = Some(cur.to_string());
                                self.page_focus = true;
                            }
                        } else {
                            let mut txt = self.page_edit.clone().unwrap_or_default();
                            let (cr, _) = ui.allocate_exact_size(Vec2::new(40.0, 32.0), Sense::hover());
                            ui.painter().rect_filled(cr, Rounding::same(R_M), c_hover());
                            ui.painter().text(cr.center(), Align2::CENTER_CENTER, format!("{cur}"), FontId::proportional(12.5), c_txt());
                            let eid = egui::Id::new("pgedit");
                            if self.page_focus {
                                let mut st = egui::TextEdit::load_state(ctx, eid).unwrap_or_default();
                                st.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(txt.chars().count()))));
                                st.store(ctx, eid);
                            }
                            let bg_slot = ui.painter().add(egui::Shape::Noop);
                            let resp = ui.add_sized([64.0, 32.0], egui::TextEdit::singleline(&mut txt).id(eid).frame(false).horizontal_align(Align::Center).vertical_align(Align::Center).font(FontId::proportional(13.0)));
                            {
                                let fr = resp.rect;
                                let mut fo = aredit::Opts::new(FontId::proportional(13.0), c_txt());
                                fluent_box(&mut fo);
                                let fill = if resp.has_focus() { fo.fill_focus } else if resp.hovered() { fo.fill_hover } else { fo.fill }.unwrap_or(c_pop());
                                let pp = ui.painter().clone();
                                let v = vec![egui::Shape::rect_filled(fr, Rounding::same(R_S), fill), egui::Shape::rect_stroke(fr.shrink(0.5), Rounding::same(R_S), fo.stroke.unwrap_or(Stroke::new(1.0_f32, c_border())))];
                                let _ = &pp;
                                ui.painter().set(bg_slot, egui::Shape::Vec(v));
                                aredit::bottom_edge(ui.painter(), fr, R_S, if resp.has_focus() { accent() } else { fo.bottom.unwrap_or(c_border()) }, if resp.has_focus() { 2.0 } else { 1.0 });
                            }
                            if self.page_focus {
                                resp.request_focus();
                                self.page_focus = false;
                            }
                            txt.retain(|c| c.is_ascii_digit());
                            if let Ok(v) = txt.parse::<usize>() {
                                if v > n { txt = n.to_string(); }
                            }
                            let (br, bresp) = ui.allocate_exact_size(Vec2::new(32.0, 32.0), Sense::click());
                            ui.painter().rect_filled(br, Rounding::same(R_M), if bresp.hovered() { accent().gamma_multiply(0.9) } else { accent() });
                            {
                                let c = br.center();
                                let st = Stroke::new(1.6_f32, on_acc());
                                ui.painter().add(egui::Shape::line(vec![c + Vec2::new(7.0, -6.0), c + Vec2::new(7.0, 1.0), c + Vec2::new(-6.0, 1.0)], st));
                                ui.painter().add(egui::Shape::line(vec![c + Vec2::new(-2.5, -3.0), c + Vec2::new(-6.5, 1.0), c + Vec2::new(-2.5, 5.0)], st));
                            }
                            let (tr, _) = ui.allocate_exact_size(Vec2::new(40.0, 32.0), Sense::hover());
                            ui.painter().rect_filled(tr, Rounding::same(R_M), c_hover());
                            ui.painter().text(tr.center(), Align2::CENTER_CENTER, format!("{n}"), FontId::proportional(12.5), c_txt());
                            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
                            let over_btn = ui.input(|i| i.pointer.hover_pos()).map_or(false, |p| br.contains(p));
                            if enter || bresp.clicked() {
                                if let Ok(v) = txt.parse::<usize>() {
                                    self.docs[d].jump = Some(v.clamp(1, n) - 1);
                                }
                                self.page_edit = None;
                            } else if esc || (resp.lost_focus() && !over_btn) {
                                self.page_edit = None;
                            } else {
                                self.page_edit = Some(txt);
                            }
                        }
                        if icon_btn(ui, Icon::Minus, false).on_hover_text(tr("Zoom out")).clicked() {
                            self.zoom = (self.zoom - 0.1).max(0.3);
                        }
                        if icon_btn(ui, Icon::Plus, false).on_hover_text(tr("Zoom in")).clicked() {
                            self.zoom = (self.zoom + 0.1).min(4.0);
                        }
                    });
                });
            })});
        }
    }
}


// ---- WinUI-style color picker ----
fn hsv_to_rgb(h: f32, s: f32, v: f32) -> [u8; 3] {
    let h = h.rem_euclid(1.0) * 6.0;
    let (i, f) = (h.floor() as i32, h - h.floor());
    let (p, q, t) = (v * (1.0 - s), v * (1.0 - s * f), v * (1.0 - s * (1.0 - f)));
    let (r, g, b) = match i % 6 { 0 => (v, t, p), 1 => (q, v, p), 2 => (p, v, t), 3 => (p, q, v), 4 => (t, p, v), _ => (v, p, q) };
    [(r * 255.0).round() as u8, (g * 255.0).round() as u8, (b * 255.0).round() as u8]
}

fn rgb_to_hsv(c: Color32) -> (f32, f32, f32) {
    let (r, g, b) = (c.r() as f32 / 255.0, c.g() as f32 / 255.0, c.b() as f32 / 255.0);
    let mx = r.max(g).max(b);
    let mn = r.min(g).min(b);
    let d = mx - mn;
    let h = if d == 0.0 { 0.0 } else if mx == r { ((g - b) / d).rem_euclid(6.0) / 6.0 } else if mx == g { ((b - r) / d + 2.0) / 6.0 } else { ((r - g) / d + 4.0) / 6.0 };
    (h, if mx == 0.0 { 0.0 } else { d / mx }, mx)
}

/// Ring thumb of the WinUI color picker: white ring with a dark outline.
fn cp_thumb(p: &egui::Painter, c: Pos2) {
    p.circle_stroke(c, 7.5, Stroke::new(1.0_f32, Color32::from_black_alpha(160)));
    p.circle_stroke(c, 6.0, Stroke::new(2.0_f32, Color32::WHITE));
    p.circle_stroke(c, 4.5, Stroke::new(1.0_f32, Color32::from_black_alpha(160)));
}

/// Fluent text field for the picker (hex and channel values). Returns the new text when it was edited.
fn cp_field(ui: &mut egui::Ui, id: egui::Id, w: f32, shown: String) -> Option<String> {
    let focused = ui.memory(|m| m.has_focus(id));
    let mut s = if focused { ui.data(|d| d.get_temp::<String>(id.with("s"))).unwrap_or_else(|| shown.clone()) } else { shown };
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 30.0), Sense::hover());
    let inner = rect.shrink2(Vec2::new(8.0, 0.0));
    ui.painter().rect_filled(rect, Rounding::same(R_S), pick3((44, 44, 44), (255, 255, 255), (32, 32, 36)));
    ui.painter().rect_stroke(rect, Rounding::same(R_S), Stroke::new(1.0_f32, c_border()));
    let r = ui.put(inner, egui::TextEdit::singleline(&mut s).id(id).frame(false).margin(Vec2::new(0.0, 7.0)).font(FontId::proportional(13.0)).text_color(c_txt()).horizontal_align(if rtl() { Align::Max } else { Align::Min }));
    if r.has_focus() {
        ui.painter().line_segment([Pos2::new(rect.min.x + 1.0, rect.max.y - 0.5), Pos2::new(rect.max.x - 1.0, rect.max.y - 0.5)], Stroke::new(2.0_f32, accent()));
    }
    if r.has_focus() { ui.data_mut(|d| d.insert_temp(id.with("s"), s.clone())); }
    if r.changed() { Some(s) } else { None }
}

/// The picker panel: spectrum (hue across, saturation down), preview, value slider, hex, RGB/HSV fields, swatches.
/// Opaque colors only. True when the color changed.
const CP_W: f32 = 360.0;

fn fl_color_panel(ui: &mut egui::Ui, id: egui::Id, col: &mut Color32) -> bool {
    let mut changed = false;
    // the panel is exactly as wide as its content, so a popup around it fits the content in both directions
    ui.set_max_width(CP_W);
    let (mut h, mut s, mut v): (f32, f32, f32) = ui.data(|d| d.get_temp(id.with("hsv"))).filter(|&(h, s, v): &(f32, f32, f32)| {
        let c = hsv_to_rgb(h, s, v); c == [col.r(), col.g(), col.b()]
    }).unwrap_or_else(|| {
        // no remembered picker state: a near-black color carries no useful light/dark position, so the slider starts in the middle
        // (the color itself is not changed until the user picks something)
        let (h, s, v) = rgb_to_hsv(*col);
        if v < 0.2 { (h, s, 0.5) } else { (h, s, v) }
    });
    let hsv_mode = ui.data(|d| d.get_temp::<bool>(id.with("mode"))).unwrap_or(false);
    ui.spacing_mut().item_spacing = Vec2::new(10.0, 6.0);
    let sq = 172.0f32;
    let set_hsv = |h: f32, s: f32, v: f32, col: &mut Color32, changed: &mut bool| {
        let c = hsv_to_rgb(h, s, v);
        *col = Color32::from_rgb(c[0], c[1], c[2]);
        *changed = true;
    };
    hz(ui, |ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        // spectrum square
        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(sq), Sense::click_and_drag());
        {
            let hue_cols: Vec<[u8; 3]> = (0..=6).map(|k| hsv_to_rgb(k as f32 / 6.0, 1.0, v)).collect();
            let mut mesh = egui::Mesh::default();
            let top = |x: usize| { let c = hue_cols[x]; Color32::from_rgb(c[0], c[1], c[2]) };
            let bot = Color32::from_rgb((v * 255.0).round() as u8, (v * 255.0).round() as u8, (v * 255.0).round() as u8);
            for k in 0..=6 {
                let fx = k as f32 / 6.0;
                let x = if rtl() { rect.max.x - fx * sq } else { rect.min.x + fx * sq };
                mesh.colored_vertex(Pos2::new(x, rect.min.y), top(k));
                mesh.colored_vertex(Pos2::new(x, rect.max.y), bot);
            }
            for k in 0..6u32 { let b = k * 2; mesh.add_triangle(b, b + 1, b + 2); mesh.add_triangle(b + 1, b + 3, b + 2); }
            ui.painter().add(egui::Shape::mesh(mesh));
            ui.painter().rect_stroke(rect, Rounding::same(3.0), Stroke::new(1.0_f32, Color32::from_black_alpha(90)));
        }
        if resp.clicked() || resp.dragged() {
            if let Some(p) = resp.interact_pointer_pos() {
                let fx = ((p.x - rect.min.x) / sq).clamp(0.0, 1.0);
                h = if rtl() { 1.0 - fx } else { fx };
                if h >= 1.0 { h = 0.9999; }
                s = 1.0 - ((p.y - rect.min.y) / sq).clamp(0.0, 1.0);
                set_hsv(h, s, v, col, &mut changed);
            }
        }
        let tx = if rtl() { rect.max.x - h * sq } else { rect.min.x + h * sq };
        cp_thumb(ui.painter(), Pos2::new(tx, rect.min.y + (1.0 - s) * sq));
        // preview swatch
        let (pr, _) = ui.allocate_exact_size(Vec2::new(26.0, sq), Sense::hover());
        ui.painter().rect_filled(pr, Rounding::same(3.0), *col);
        ui.painter().rect_stroke(pr, Rounding::same(3.0), Stroke::new(1.0_f32, c_muted().gamma_multiply(0.7)));
        ui.painter().rect_stroke(pr, Rounding::same(3.0), Stroke::new(1.0_f32, Color32::from_black_alpha(90)));
        // value slider (vertical)
        let (vr, vresp) = ui.allocate_exact_size(Vec2::new(16.0, sq), Sense::click_and_drag());
        {
            let tc = hsv_to_rgb(h, s, 1.0);
            let mut mesh = egui::Mesh::default();
            let slot = Rect::from_center_size(vr.center(), Vec2::new(6.0, sq - 4.0));
            mesh.colored_vertex(slot.left_top(), Color32::from_rgb(tc[0], tc[1], tc[2]));
            mesh.colored_vertex(slot.right_top(), Color32::from_rgb(tc[0], tc[1], tc[2]));
            mesh.colored_vertex(slot.left_bottom(), Color32::BLACK);
            mesh.colored_vertex(slot.right_bottom(), Color32::BLACK);
            mesh.add_triangle(0, 1, 2); mesh.add_triangle(1, 3, 2);
            ui.painter().add(egui::Shape::mesh(mesh));
            ui.painter().rect_stroke(slot, Rounding::same(3.0), Stroke::new(1.0_f32, Color32::from_black_alpha(90)));
        }
        if vresp.clicked() || vresp.dragged() {
            if let Some(p) = vresp.interact_pointer_pos() {
                v = 1.0 - ((p.y - (vr.min.y + 2.0)) / (sq - 4.0)).clamp(0.0, 1.0);
                set_hsv(h, s, v, col, &mut changed);
            }
        }
        let ty = vr.min.y + 2.0 + (1.0 - v) * (sq - 4.0);
        ui.painter().circle_filled(Pos2::new(vr.center().x, ty), 8.0, pick3((60, 60, 60), (255, 255, 255), (50, 50, 55)));
        ui.painter().circle_stroke(Pos2::new(vr.center().x, ty), 8.0, Stroke::new(1.0_f32, c_border()));
        ui.painter().circle_filled(Pos2::new(vr.center().x, ty), 4.0, accent());
        // fields
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
            let hex = format!("#{:02X}{:02X}{:02X}", col.r(), col.g(), col.b());
            if let Some(t) = cp_field(ui, id.with("hex"), 96.0, hex) {
                let t = t.trim().trim_start_matches('#').to_string();
                if t.len() == 6 { if let Ok(n) = u32::from_str_radix(&t, 16) { *col = Color32::from_rgb((n >> 16) as u8, (n >> 8) as u8, n as u8); changed = true; } }
            }
            // RGB / HSV switch (looks like the WinUI drop-down)
            let (mr, mresp) = ui.allocate_exact_size(Vec2::new(96.0, 30.0), Sense::click());
            ui.painter().rect_filled(mr, Rounding::same(R_S), if mresp.hovered() { c_hover() } else { c_pop() });
            ui.painter().rect_stroke(mr, Rounding::same(R_S), Stroke::new(1.0_f32, c_border()));
            let (mx, ma, cx) = if rtl() { (mr.max.x - 10.0, Align2::RIGHT_CENTER, mr.min.x + 14.0) } else { (mr.min.x + 10.0, Align2::LEFT_CENTER, mr.max.x - 14.0) };
            ui.painter().text(Pos2::new(mx, mr.center().y), ma, if hsv_mode { "HSV" } else { "RGB" }, FontId::proportional(13.0), c_txt());
            let cy = mr.center().y;
            ui.painter().add(egui::Shape::line(vec![Pos2::new(cx - 3.5, cy - 1.5), Pos2::new(cx, cy + 2.0), Pos2::new(cx + 3.5, cy - 1.5)], Stroke::new(1.2_f32, c_muted())));
            if mresp.clicked() { ui.data_mut(|d| d.insert_temp(id.with("mode"), !hsv_mode)); }
            let chan: [(&str, i32, i32); 3] = if hsv_mode {
                [("Hue", (h * 360.0).round() as i32, 360), ("Saturation", (s * 100.0).round() as i32, 100), ("Value", (v * 100.0).round() as i32, 100)]
            } else {
                [("Red", col.r() as i32, 255), ("Green", col.g() as i32, 255), ("Blue", col.b() as i32, 255)]
            };
            let mut newv: [Option<i32>; 3] = [None; 3];
            for (k, (name, val, mx)) in chan.iter().enumerate() {
                hz(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 18.0;
                    if let Some(t) = cp_field(ui, id.with(("ch", k, hsv_mode)), 62.0, val.to_string()) {
                        if let Ok(n) = t.trim().parse::<i32>() { newv[k] = Some(n.clamp(0, *mx)); }
                    }
                    ui.label(egui::RichText::new(tr(name)).size(12.5).color(c_muted()));
                });
            }
            if newv.iter().any(|x| x.is_some()) {
                if hsv_mode {
                    let nh = newv[0].map(|x| (x as f32 / 360.0).min(0.9999)).unwrap_or(h);
                    let ns = newv[1].map(|x| x as f32 / 100.0).unwrap_or(s);
                    let nv = newv[2].map(|x| x as f32 / 100.0).unwrap_or(v);
                    h = nh; s = ns; v = nv;
                    set_hsv(h, s, v, col, &mut changed);
                } else {
                    let c = Color32::from_rgb(newv[0].unwrap_or(col.r() as i32) as u8, newv[1].unwrap_or(col.g() as i32) as u8, newv[2].unwrap_or(col.b() as i32) as u8);
                    *col = c; changed = true;
                }
            }
        });
    });
    // swatches
    const PAL: [(u8, u8, u8); 10] = [(255, 67, 67), (255, 140, 0), (255, 185, 0), (16, 124, 16), (0, 153, 188), (0, 99, 177), (135, 100, 184), (122, 117, 116), (0, 0, 0), (255, 255, 255)];
    hz(ui, |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for (r, g, b) in PAL {
            let c = Color32::from_rgb(r, g, b);
            let (rc, resp) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::click());
            ui.painter().rect_filled(rc, Rounding::same(R_S), c);
            ui.painter().rect_stroke(rc, Rounding::same(R_S), Stroke::new(if *col == c { 2.0 } else { 1.0_f32 }, if *col == c { accent() } else { Color32::from_black_alpha(90) }));
            if resp.clicked() { *col = c; changed = true; let t = rgb_to_hsv(c); h = t.0; s = t.1; v = t.2; }
        }
    });
    if changed { ui.data_mut(|d| d.insert_temp(id.with("hsv"), (h, s, v))); } else { ui.data_mut(|d| d.insert_temp(id.with("hsv"), (h, s, v))); }
    changed
}

/// Color button (swatch) that opens the WinUI-style picker below it.
fn fl_color_button(ui: &mut egui::Ui, col: &mut Color32) -> egui::Response {
    fl_color_button_sz(ui, col, Vec2::new(40.0, 24.0))
}

/// The same swatch at any size, for the selection bar.
fn fl_color_button_sz(ui: &mut egui::Ui, col: &mut Color32, sz: Vec2) -> egui::Response {
    let (rect, mut resp) = ui.allocate_exact_size(sz, Sense::click());
    ui.painter().rect_filled(rect, Rounding::same(R_S), *col);
    ui.painter().rect_stroke(rect, Rounding::same(R_S), Stroke::new(1.0_f32, if resp.hovered() { c_muted() } else { c_border() }));
    let pid = resp.id.with("flcp");
    if resp.clicked() { ui.memory_mut(|m| m.toggle_popup(pid)); }
    if ui.memory(|m| m.is_popup_open(pid)) {
        let ctx = ui.ctx().clone();
        let pw = CP_W + 28.0;
        let pos = if rtl() { Pos2::new(rect.max.x - pw, rect.max.y + 4.0) } else { Pos2::new(rect.min.x, rect.max.y + 4.0) };
        let mut ch = false;
        let ar = AnimArea::new(pid.with("area")).order(egui::Order::Tooltip).fixed_pos(pos).constrain(true).show(&ctx, |ui| {
            egui::Frame::popup(ui.style()).rounding(Rounding::same(R_L)).inner_margin(egui::Margin::same(14.0)).show(ui, |ui| {
                ui.set_width(pw - 28.0);
                ch = fl_color_panel(ui, pid, col);
            });
        });
        if ctx.input(|i| i.pointer.any_click()) {
            let p = ctx.input(|i| i.pointer.interact_pos());
            let inside = p.map_or(false, |p| ar.response.rect.contains(p));
            let on_btn = p.map_or(false, |p| rect.contains(p));
            if !inside && !on_btn { ui.memory_mut(|m| m.close_popup()); }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) { ui.memory_mut(|m| m.close_popup()); }
        if ch { resp.mark_changed(); }
    }
    resp
}

const SWATCH_NOTE: [(u8, u8, u8); 6] = [(255, 238, 120), (250, 160, 170), (255, 190, 140), (160, 230, 160), (130, 225, 240), (170, 190, 250)];
const SWATCH_HL: [(u8, u8, u8); 6] = [(255, 247, 140), (255, 183, 183), (255, 205, 170), (150, 245, 170), (140, 245, 250), (195, 215, 255)];
const SWATCH_PEN: [(u8, u8, u8); 6] = [(24, 24, 32), (50, 110, 245), (240, 70, 40), (30, 190, 235), (30, 160, 50), (200, 160, 245)];

fn swatches(ui: &mut egui::Ui, list: &[(u8, u8, u8)], cur: &mut Color32) {
    // fit the row (swatches + the picker button) into the available width so the picker button is never pushed out of view
    let nn = list.len() as f32 + 1.0;
    let avail = ui.available_width();
    let sz = ((avail - (nn - 1.0) * 4.0) / nn).clamp(16.0, 26.0);
    let gap = if avail.is_finite() { ((avail - nn * sz) / (nn - 1.0)).clamp(2.0, 12.0) } else { 12.0 };
    let scl = sz / 26.0;
    hz(ui, |ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for (r, g, b) in list {
            let c = Color32::from_rgb(*r, *g, *b);
            let (rect, resp) = ui.allocate_exact_size(Vec2::splat(sz), Sense::click());
            ui.painter().circle_filled(rect.center(), 11.0 * scl, c);
            if *cur == c {
                ui.painter().circle_stroke(rect.center(), 13.5 * scl, Stroke::new(2.0_f32, Color32::from_gray(110)));
            }
            if resp.clicked() {
                *cur = c;
            }
        }
        // custom color wheel
        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(sz), Sense::click());
        let n = 12;
        for k in 0..n {
            let a0 = k as f32 / n as f32 * std::f32::consts::TAU;
            let a1 = (k + 1) as f32 / n as f32 * std::f32::consts::TAU;
            let h = egui::ecolor::Hsva::new(k as f32 / n as f32, 0.85, 0.95, 1.0);
            let col: Color32 = h.into();
            let c = rect.center();
            ui.painter().add(egui::Shape::convex_polygon(vec![c, c + Vec2::angled(a0) * (11.0 * scl), c + Vec2::angled(a1) * (11.0 * scl)], col, Stroke::NONE));
        }
        if resp.clicked() {
            ui.memory_mut(|m| m.toggle_popup(egui::Id::new("wheel")));
        }
        // the picker floats above every flyout (Tooltip order), otherwise the tool flyout covers part of it
        let pid = egui::Id::new("wheel");
        if ui.memory(|m| m.is_popup_open(pid)) {
            let ctx = ui.ctx().clone();
            let pw = CP_W + 20.0;
            let pos = if rtl() { Pos2::new(resp.rect.max.x - pw, resp.rect.max.y + 6.0) } else { Pos2::new(resp.rect.min.x, resp.rect.max.y + 6.0) };
            let ar = egui::Area::new(pid.with("area")).order(egui::Order::Tooltip).fixed_pos(pos).constrain(true).show(&ctx, |ui| {
                egui::Frame::popup(ui.style()).rounding(Rounding::same(R_L)).inner_margin(egui::Margin::same(10.0)).show(ui, |ui| {
                    fl_color_panel(ui, egui::Id::new("wheelpanel"), cur);
                });
            });
            if ctx.input(|i| i.pointer.any_click()) {
                let p = ctx.input(|i| i.pointer.interact_pos());
                let inside = p.map_or(false, |p| ar.response.rect.contains(p));
                let on_btn = p.map_or(false, |p| resp.rect.contains(p));
                if !inside && !on_btn { ui.memory_mut(|m| m.close_popup()); }
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) { ui.memory_mut(|m| m.close_popup()); }
        }
    });
}

impl App {
    /// One popup under the toolbar. Add a new tool by adding an arm here.
    fn tool_popup(&mut self, ctx: &egui::Context, pos: Pos2) {
        let title = match self.tool {
            Tool::Sticky => "Sticky Note",
            Tool::Pencil => "Pencil",
            Tool::Eraser => "Eraser",
            Tool::Highlight => "Highlight",
            Tool::Text => "Text Box",
            Tool::Shape => "Rectangle",
            Tool::Sticker => "Sticker",
            Tool::Measure => "Distance Tool",
            Tool::Stamp => "Stamp",
            Tool::Sign => "Signature",
            Tool::Select | Tool::Pan | Tool::TextSel => return,
        };
        let title = if self.tool == Tool::Shape { SHAPES.iter().find(|s| s.0 == self.shape_kind).map(|s| s.1).unwrap_or("Shape") } else { title };
        let pres = AnimArea::new("popup").pivot(ax(Align2::LEFT_TOP)).fixed_pos(pos).order(egui::Order::Tooltip).show(ctx, |ui| { vid(ui, |ui| {
            egui::Frame::none()
                .fill(c_pop())
                .rounding(Rounding::same(R_L))
                .stroke(Stroke::new(1.0_f32, c_border()))
                .shadow(egui::epaint::Shadow { offset: Vec2::new(0.0, 4.0), blur: 14.0, spread: 0.0, color: Color32::from_black_alpha(60) })
                .inner_margin(egui::Margin::same(14.0))
                .show(ui, |ui| {
                    ui.set_width(300.0);
vroot(ui, |ui| {
                    ui.label(egui::RichText::new(tr(title)).size(12.0).strong().color(c_txt()));
                    ui.add_space(8.0);
                    match self.tool {
                        Tool::Sticky => {
                            ui.add_space(12.0);
                            swatches(ui, &SWATCH_NOTE, &mut self.note_color);
                            ui.add_space(8.0);
                        }
                        Tool::Highlight => {
                            let (pr, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 52.0), Sense::hover());
                            let pts: Vec<Pos2> = (0..=40)
                                .map(|k| {
                                    let t = k as f32 / 40.0;
                                    Pos2::new(pr.min.x + 14.0 + t * (pr.width() - 28.0), pr.center().y + (t * std::f32::consts::TAU).sin() * 9.0)
                                })
                                .collect();
                            let hc = Color32::from_rgba_unmultiplied(self.hl_color.r(), self.hl_color.g(), self.hl_color.b(), (self.hl_opacity * 255.0) as u8);
                            for w in pts.windows(2) {
                                ui.painter().circle_filled(w[0], self.hl_w * 0.8, hc);
                            }
                            ui.add_space(10.0);
                            swatches(ui, &SWATCH_HL, &mut self.hl_color);
                            ui.add_space(12.0);
                            hz(ui, |ui| {
                                { let (ir, _) = ui.allocate_exact_size(Vec2::new(22.0, 32.0), Sense::hover()); paint_icon(ui.painter(), ir.center(), 7.0, Icon::StrokeW, c_txt()); }
                                if fl_slider(ui, &mut self.hl_w, 4.0..=30.0).changed() { self.hl_w_touched = true; }
                                ui.label(egui::RichText::new(format!("{:.1} pt", self.hl_w)).color(c_txt()));
                            });
                            hz(ui, |ui| {
                                { let (ir, _) = ui.allocate_exact_size(Vec2::new(22.0, 32.0), Sense::hover()); paint_icon(ui.painter(), ir.center(), 7.0, Icon::Opacity, c_txt()); }
                                let mut pct = self.hl_opacity * 100.0;
                                if fl_slider(ui, &mut pct, 20.0..=100.0).changed() {
                                    self.hl_opacity = pct / 100.0;
                                }
                                ui.label(egui::RichText::new(format!("{:.0}%", pct)).color(c_txt()));
                            });
                            hz(ui, |ui| {
                                { let (ir, _) = ui.allocate_exact_size(Vec2::new(22.0, 32.0), Sense::hover()); paint_icon(ui.painter(), ir.center(), 7.0, Icon::Smooth, c_txt()); }
                                let mut pct = self.hl_smooth * 100.0;
                                if fl_slider(ui, &mut pct, 0.0..=100.0).changed() {
                                    self.hl_smooth = pct / 100.0;
                                }
                                ui.label(egui::RichText::new(format!("{:.0}%", pct)).color(c_txt()));
                            });
                        }
                        Tool::Eraser => {
                            // preview: a stroke as wide as the eraser
                            let (pr, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 64.0), Sense::hover());
                            let pts: Vec<Pos2> = (0..=40)
                                .map(|k| {
                                    let t = k as f32 / 40.0;
                                    Pos2::new(pr.min.x + 20.0 + t * (pr.width() - 40.0), pr.center().y + (t * std::f32::consts::TAU).sin() * 9.0)
                                })
                                .collect();
                            ui.painter().add(egui::Shape::line(pts.clone(), Stroke::new(self.er_size.clamp(2.0, 40.0), c_txt())));
                            for q in [pts[0], pts[40]] { ui.painter().circle_filled(q, self.er_size.clamp(2.0, 40.0) / 2.0, c_txt()); }
                            ui.add_space(8.0);
                            let labels = [tr("Partial"), tr("Whole")];
                            let mut sel = if self.er_part { 0 } else { 1 };
                            if fl_seg(ui, &mut sel, &labels) { self.er_part = sel == 0; }
                            ui.add_space(8.0);
                            hz(ui, |ui| {
                                { let (ir, _) = ui.allocate_exact_size(Vec2::new(22.0, 32.0), Sense::hover()); paint_icon(ui.painter(), ir.center(), 7.0, Icon::StrokeW, c_txt()); }
                                fl_slider(ui, &mut self.er_size, 4.0..=40.0);
                                ui.label(egui::RichText::new(format!("{:.1} pt", self.er_size)).color(c_txt()));
                            });
                            ui.label(egui::RichText::new(tr(if self.er_part { "Erase only the part touched" } else { "Erase the whole stroke" })).size(11.5).color(c_muted()));
                        }
                        Tool::Pencil => {
                            // stroke preview
                            let (pr, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 44.0), Sense::hover());
                            let (sc, sw) = self.stroke_style();
                            let pts: Vec<Pos2> = (0..=40)
                                .map(|k| {
                                    let t = k as f32 / 40.0;
                                    Pos2::new(pr.min.x + 8.0 + t * (pr.width() - 16.0), pr.center().y + (t * std::f32::consts::TAU).sin() * 9.0)
                                })
                                .collect();
                            ui.painter().add(egui::Shape::line(pts, Stroke::new(sw.max(1.0), sc)));
                            ui.add_space(8.0);
                            swatches(ui, &SWATCH_PEN, &mut self.pen_color);
                            ui.add_space(12.0);
                            hz(ui, |ui| {
                                { let (ir, _) = ui.allocate_exact_size(Vec2::new(22.0, 32.0), Sense::hover()); paint_icon(ui.painter(), ir.center(), 7.0, Icon::StrokeW, c_txt()); }
                                fl_slider(ui, &mut self.pen_w, 0.5..=12.0);
                                ui.label(egui::RichText::new(format!("{:.1} pt", self.pen_w)).color(c_txt()));
                            });
                            hz(ui, |ui| {
                                { let (ir, _) = ui.allocate_exact_size(Vec2::new(22.0, 32.0), Sense::hover()); paint_icon(ui.painter(), ir.center(), 7.0, Icon::Opacity, c_txt()); }
                                let mut pct = self.pen_opacity * 100.0;
                                if fl_slider(ui, &mut pct, 10.0..=100.0).changed() {
                                    self.pen_opacity = pct / 100.0;
                                }
                                ui.label(egui::RichText::new(format!("{:.0}%", pct)).color(c_txt()));
                            });
                            hz(ui, |ui| {
                                { let (ir, _) = ui.allocate_exact_size(Vec2::new(22.0, 32.0), Sense::hover()); paint_icon(ui.painter(), ir.center(), 7.0, Icon::Smooth, c_txt()); }
                                let mut pct = self.pen_smooth * 100.0;
                                if fl_slider(ui, &mut pct, 0.0..=100.0).changed() {
                                    self.pen_smooth = pct / 100.0;
                                }
                                ui.label(egui::RichText::new(format!("{:.0}%", pct)).color(c_txt()));
                            });
                        }
                        Tool::Shape => {
                            for (k, name, g) in SHAPES.iter() {
                                let on = self.shape_kind == *k;
                                let _ = g;
                                let (rr, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 40.0), Sense::click());
                                let inner = rr.shrink2(Vec2::new(4.0, 2.0));
                                if on || resp.hovered() {
                                    ui.painter().rect_filled(inner, Rounding::same(R_S), c_hover());
                                }
                                let st = |dx: f32| Pos2::new(if rtl() { inner.max.x - dx } else { inner.min.x + dx }, inner.center().y);
                                if on {
                                    ui.painter().rect_filled(Rect::from_center_size(st(3.0), Vec2::new(3.0, 16.0)), Rounding::same(1.5), accent());
                                }
                                let gc = c_txt();
                                match *k {
                                    ShapeKind::Rectangle => paint_icon(ui.painter(), st(26.0), 7.0, Icon::RectS, gc),
                                    ShapeKind::Square => paint_icon(ui.painter(), st(26.0), 7.0, Icon::SquareS, gc),
                                    ShapeKind::Triangle => paint_icon(ui.painter(), st(26.0), 7.0, Icon::TriS, gc),
                                    _ => shape_glyph(ui.painter(), st(26.0), 8.0, *k, gc),
                                }
                                ui.painter().text(st(48.0), if rtl() { Align2::RIGHT_CENTER } else { Align2::LEFT_CENTER }, tr(name), FontId::proportional(14.0), c_txt());
                                if resp.clicked() {
                                    self.shape_kind = *k;
                                }
                            }
                            ui.add_space(8.0);
                            ui.separator();
                            ui.add_space(6.0);
                            hz(ui, |ui| {
                                ui.label(egui::RichText::new(tr("Border Color")).strong().color(c_txt()));
                                ui.with_layout(lay_end(), |ui| {
                                    fl_color_button(ui, &mut self.shape_border);
                                });
                            });
                            hz(ui, |ui| {
                                ui.label(egui::RichText::new(tr("Fill Color")).strong().color(c_txt()));
                                ui.with_layout(lay_end(), |ui| {
                                    let mut c = self.shape_fill.unwrap_or(Color32::from_rgb(255, 235, 120));
                                    if fl_color_button(ui, &mut c).changed() {
                                        self.shape_fill = Some(c);
                                    }
                                    let mut none = self.shape_fill.is_none();
                                    if fl_check(ui, &mut none, &tr("None")).changed() {
                                        self.shape_fill = if none { None } else { Some(c) };
                                    }
                                });
                            });
                            hz(ui, |ui| {
                                { let (ir, _) = ui.allocate_exact_size(Vec2::new(22.0, 32.0), Sense::hover()); paint_icon(ui.painter(), ir.center(), 7.0, Icon::StrokeW, c_txt()); }
                                fl_slider(ui, &mut self.shape_w, 0.5..=12.0);
                                ui.label(egui::RichText::new(format!("{:.1} pt", self.shape_w)).color(c_txt()));
                            });
                            hz(ui, |ui| {
                                { let (ir, _) = ui.allocate_exact_size(Vec2::new(22.0, 32.0), Sense::hover()); paint_icon(ui.painter(), ir.center(), 7.0, Icon::Opacity, c_txt()); }
                                let mut pct = self.shape_opacity * 100.0;
                                if fl_slider(ui, &mut pct, 10.0..=100.0).changed() {
                                    self.shape_opacity = pct / 100.0;
                                }
                                ui.label(egui::RichText::new(format!("{:.0}%", pct)).color(c_txt()));
                            });
                            hz(ui, |ui| {
                                ui.label(egui::RichText::new(tr("Line Style")).strong().color(c_txt()));
                                ui.with_layout(lay_end(), |ui| {
                                    let names = ["Solid", "Dashed", "Dotted"];
                                    fl_combo(ui, "dash", 104.0, (tr(names[self.shape_dash as usize])).to_string(), |ui| {
                                        for (k, n) in names.iter().enumerate() {
                                            fl_val(ui, &mut self.shape_dash, k as u8, tr(*n));
                                        }
                                    });
                                });
                            });
                        }
                        Tool::Sticker => {
                            if self.emoji_on {
                                if self.emoji_font.is_none() { self.emoji_font = Some(emoji::load_font().map(Arc::new)); }
                                if matches!(self.emoji_font, Some(None)) {
                                    ui.add_space(6.0);
                                    wl(ui, "Emoji font not found on this PC.", 12.5, |t| egui::RichText::new(t).size(12.5).color(Color32::from_rgb(230, 150, 60)));
                                } else {
                                    ui.add_space(6.0);
                                    {
                                        let (fr, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 32.0), Sense::hover());
                                        let hint = tr("Search");
                                        let mut so = aredit::Opts::new(FontId::proportional(14.0), c_txt());
                                        so.rect = Some(fr);
                                        so.margin = Vec2::new(36.0, 6.0);
                                        so.fluent = Some(accent());
                                        so.hint = &hint;
                                        so.hint_color = c_muted();
                                        so.ui_rtl = rtl();
                                        so.fill = Some(c_pop());
                                        so.stroke = Some(Stroke::new(1.0_f32, c_border()));
                                        fluent_box(&mut so);
                                        let _ = aredit::edit(ui, egui::Id::new("emoji_q_te"), &mut self.emoji_q, &so);
                                        paint_icon(ui.painter(), Pos2::new(if rtl() { fr.max.x - 18.0 } else { fr.min.x + 18.0 }, fr.center().y), 6.0, Icon::Search, c_muted());
                                    }
                                    ui.add_space(4.0);
                                    let q = self.emoji_q.trim().to_lowercase();
                                    let list: Vec<usize> = (0..emoji::EMOJI.len()).filter(|&k| q.is_empty() || emoji::EMOJI[k].1.contains(q.as_str()) || char::from_u32(emoji::EMOJI[k].0).map_or(false, |c| q.contains(c))).collect();
                                    let mut budget = 64;
                                    let mut more = false;
                                    egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                                        for chunk in list.chunks(6) {
                                            hz(ui, |ui| {
                                                for &k in chunk {
                                                    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::click());
                                                    if self.sticker_sel == k {
                                                        ui.painter().rect_stroke(rect, Rounding::same(R_M), Stroke::new(1.5_f32, accent()));
                                                    } else if resp.hovered() {
                                                        ui.painter().rect_filled(rect, Rounding::same(R_M), c_hover());
                                                    }
                                                    // build textures only for emojis that are on screen, so the list
                                                    // fills in at once instead of popping in a few per frame
                                                    let have = self.emoji_tex.contains_key(&k);
                                                    let vis = ui.is_rect_visible(rect);
                                                    if have || (vis && budget > 0) {
                                                        if !have { budget -= 1; }
                                                        if let Some(id) = self.emoji_id(ctx, k) {
                                                            ui.painter().image(id, rect.shrink(5.0), Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                                                        } else if vis {
                                                            more = true;
                                                        }
                                                    } else if vis {
                                                        more = true;
                                                    }
                                                    if resp.clicked() { self.sticker_sel = k; }
                                                    resp.on_hover_text(emoji::EMOJI[k].1);
                                                }
                                            });
                                        }
                                    });
                                    if more { ctx.request_repaint(); }
                                    ui.add_space(4.0);
                                    wl(ui, "Pick an emoji, then click the page.", 11.5, |t| egui::RichText::new(t).size(11.5).color(c_muted()));
                                }
                            }
                        }
                        Tool::Text => {
                            // one labelled row: icon, name, then the control on the right
                            let row = |ui: &mut egui::Ui, ic: Option<Icon>, label: &str, add: &mut dyn FnMut(&mut egui::Ui)| {
                                hz(ui, |ui| {
                                    let (ir, _) = ui.allocate_exact_size(Vec2::new(22.0, 32.0), Sense::hover());
                                    match ic {
                                        Some(i) => paint_icon(ui.painter(), ir.center(), 7.0, i, c_txt()),
                                        None => {
                                            ui.painter().text(ir.center(), Align2::CENTER_CENTER, "Aa", FontId::proportional(12.0), c_txt());
                                        }
                                    }
                                    ui.label(egui::RichText::new(tr(label)).size(12.5).color(c_txt()));
                                    ui.with_layout(lay_end(), add);
                                });
                                ui.add_space(6.0);
                            };
                            row(ui, Some(Icon::BorderC), "Border Color", &mut |ui| {
                                let mut none = self.text_border.is_none();
                                if fl_check(ui, &mut none, &tr("None")).changed() {
                                    self.text_border = if none { None } else { Some(Color32::from_rgb(24, 24, 32)) };
                                }
                                let mut c = self.text_border.unwrap_or(Color32::from_rgb(24, 24, 32));
                                if fl_color_button(ui, &mut c).changed() {
                                    self.text_border = Some(c);
                                }
                            });
                            row(ui, Some(Icon::BgC), "Background Color", &mut |ui| {
                                let mut none = self.text_bg.is_none();
                                if fl_check(ui, &mut none, &tr("None")).changed() {
                                    self.text_bg = if none { None } else { Some(Color32::from_rgb(255, 238, 120)) };
                                }
                                let mut c = self.text_bg.unwrap_or(Color32::from_rgb(255, 238, 120));
                                if fl_color_button(ui, &mut c).changed() {
                                    self.text_bg = Some(c);
                                }
                            });
                            row(ui, Some(Icon::TextT), "Text Color", &mut |ui| {
                                fl_color_button(ui, &mut self.text_color);
                            });
                            row(ui, Some(Icon::Aa), "Font", &mut |ui| {
                                let names = ["8", "10", "12", "14", "16", "18", "20", "24", "28", "32", "36", "48", "60"];
                                fl_combo(ui, "tbsize", 104.0, (format!("{:.0}", self.text_size)).to_string(), |ui| {
                                    for n in names {
                                        if fl_item(ui, false, n).clicked() {
                                            self.text_size = n.parse().unwrap_or(16.0);
                                        }
                                    }
                                });
                            });
                            // the font family gets its own full-width row so long names are readable
                            hz(ui, |ui| {
                                ui.add_space(30.0);
                                let fams: Vec<String> = FAMS.with(|f| f.borrow().iter().map(|x| x.0.clone()).collect());
                                let cur = fams.get(self.text_fam).cloned().unwrap_or_default();
                                let w = (ui.available_width() - 6.0).max(120.0);
                                fl_combo(ui, "tbfam", w, (cur).to_string(), |ui| {
                                    for (k, n) in fams.iter().enumerate() {
                                        fl_val(ui, &mut self.text_fam, k, n);
                                    }
                                });
                            });
                            ui.add_space(6.0);
                            hz(ui, |ui| {
                                let (ir, _) = ui.allocate_exact_size(Vec2::new(22.0, 32.0), Sense::hover());
                                paint_icon(ui.painter(), ir.center(), 7.0, Icon::StrokeW, c_txt());
                                fl_slider_res(ui, &mut self.text_bw, 0.5..=8.0, 112.0);
                                ui.with_layout(lay_end(), |ui| {
                                    let names = ["0.5", "1.0", "1.5", "2.0", "3.0", "4.0", "6.0", "8.0"];
                                    fl_combo(ui, "tbbw", 104.0, (format!("{:.1} pt", self.text_bw)).to_string(), |ui| {
                                        for n in names {
                                            if fl_item(ui, false, format!("{n} pt")).clicked() {
                                                self.text_bw = n.parse().unwrap_or(1.0);
                                            }
                                        }
                                    });
                                });
                            });
                            ui.add_space(6.0);
                            hz(ui, |ui| {
                                let (ir, _) = ui.allocate_exact_size(Vec2::new(22.0, 32.0), Sense::hover());
                                paint_icon(ui.painter(), ir.center(), 7.0, Icon::Opacity, c_txt());
                                let mut pct = self.text_opacity * 100.0;
                                if fl_slider_res(ui, &mut pct, 10.0..=100.0, 112.0).changed() {
                                    self.text_opacity = pct / 100.0;
                                }
                                ui.with_layout(lay_end(), |ui| {
                                    let names = ["100", "75", "50", "25"];
                                    fl_combo(ui, "tbop", 104.0, (format!("{:.0}%", self.text_opacity * 100.0)).to_string(), |ui| {
                                        for n in names {
                                            if fl_item(ui, false, format!("{n}%")).clicked() {
                                                self.text_opacity = n.parse::<f32>().unwrap_or(100.0) / 100.0;
                                            }
                                        }
                                    });
                                });
                            });
                            ui.add_space(6.0);
                            row(ui, Some(Icon::Adjust), "Line Style", &mut |ui| {
                                let names = ["Solid", "Dashed", "Dotted"];
                                fl_combo(ui, "tbdash", 104.0, (tr(names[self.text_dash as usize])).to_string(), |ui| {
                                    for (k, n) in names.iter().enumerate() {
                                        fl_val(ui, &mut self.text_dash, k as u8, tr(*n));
                                    }
                                });
                            });
                            ui.add_space(4.0);
                            wl(ui, "Click the page and type. Arabic is shaped and written right to left. Use the arrow tool to move or resize a box.", 11.5, |t| egui::RichText::new(t).size(11.5).color(c_muted()));
                        }
                        Tool::Measure => {
                            self.measure_panel(ui);
                        }
                        Tool::Stamp => {
                            let cell = Vec2::new(86.0, 52.0);
                            for row in 0..3 {
                                hz(ui, |ui| {
                                    for col in 0..3 {
                                        let idx = row * 3 + col;
                                        let (rect, resp) = ui.allocate_exact_size(cell, Sense::click());
                                        if self.stamp_sel == idx {
                                            ui.painter().rect_stroke(rect, Rounding::same(R_M), Stroke::new(1.5_f32, accent()));
                                        } else if resp.hovered() {
                                            ui.painter().rect_filled(rect, Rounding::same(R_M), c_hover());
                                        }
                                        let inner = rect.shrink2(Vec2::new(6.0, 8.0));
                                        let sz = if idx == 6 || idx == 7 { Vec2::splat(inner.height()) } else { Vec2::new(inner.width(), inner.width() * 0.34) };
                                        draw_stamp(ui.painter(), Rect::from_center_size(inner.center(), sz), idx, "DATE");
                                        if resp.clicked() {
                                            self.stamp_sel = idx;
                                        }
                                    }
                                });
                            }
                            ui.add_space(6.0);
                            wl(ui, "Pick a stamp, then click the page. The eraser removes it.", 11.5, |t| egui::RichText::new(t).size(11.5).color(c_muted()));
                        }
                        Tool::Sign => {
                            if self.sigs.is_empty() {
                                ui.label(egui::RichText::new(tr("No saved signatures yet.")).size(12.5).color(c_muted()));
                                ui.add_space(8.0);
                            }
                            let mut del: Option<usize> = None;
                            egui::ScrollArea::vertical().max_height(330.0).auto_shrink([true, true]).show(ui, |ui| {
                                for (k, sg) in self.sigs.iter().enumerate() {
                                    let (rr, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 72.0), Sense::click());
                                    let on = k == self.sig_sel;
                                    ui.painter().rect_filled(rr, Rounding::same(R_M), if on { Color32::from_rgb(222, 224, 255) } else if resp.hovered() { c_hover() } else { c_pill() });
                                    if on {
                                        ui.painter().rect_stroke(rr, Rounding::same(R_M), Stroke::new(1.5_f32, accent()));
                                    }
                                    let inner = rr.shrink2(Vec2::new(14.0, 10.0));
                                    let sc = (inner.width() / sg.ar).min(inner.height()).min(inner.width());
                                    let (bw, bh) = ((sc * sg.ar).min(inner.width()), sc.min(inner.width() / sg.ar));
                                    let org = inner.center() - Vec2::new(bw, bh) * 0.5;
                                    let ink = Color32::from_rgb(sg.base[0], sg.base[1], sg.base[2]);
                                    for s in &sg.strokes {
                                        let pts: Vec<Pos2> = s.iter().map(|(x, y)| Pos2::new(org.x + x * bw, org.y + y * bh)).collect();
                                        ui.painter().add(egui::Shape::line(pts, Stroke::new((sg.wrel * bh).clamp(1.0, 2.5), ink)));
                                    }
                                    let tr_r = Rect::from_center_size(Pos2::new(rr.max.x - 16.0, rr.min.y + 16.0), Vec2::splat(22.0));
                                    let over = ui.input(|i| i.pointer.hover_pos()).map_or(false, |p| rr.contains(p));
                                    if over {
                                        let hot = ui.input(|i| i.pointer.hover_pos()).map_or(false, |p| tr_r.contains(p));
                                        if hot { ui.painter().circle_filled(tr_r.center(), 11.0, Color32::from_rgba_unmultiplied(200, 60, 60, 60)); }
                                        paint_icon(ui.painter(), tr_r.center(), 6.5, Icon::Trash, if hot { Color32::from_rgb(200, 60, 60) } else { Color32::from_rgb(90, 92, 105) });
                                    }
                                    if resp.clicked() {
                                        if ui.input(|i| i.pointer.interact_pos()).map_or(false, |p| tr_r.contains(p)) {
                                            del = Some(k);
                                        } else {
                                            self.sig_sel = k;
                                        }
                                    }
                                    ui.add_space(6.0);
                                }
                            });
                            if let Some(k) = del {
                                self.sigs.remove(k);
                                if self.sig_sel >= self.sigs.len() { self.sig_sel = self.sigs.len().saturating_sub(1); }
                                save_sigs(&self.sigs);
                            }
                            ui.add_space(6.0);
                            if !self.sigs.is_empty() {
                                wl(ui, "Pick a signature, then click the page.", 11.5, |t| egui::RichText::new(t).size(11.5).color(c_muted()));
                                ui.add_space(6.0);
                            }
                            let (br, bresp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 36.0), Sense::click());
                            ui.painter().rect_filled(br, Rounding::same(R_M), if bresp.hovered() { accent().gamma_multiply(0.85) } else { accent() });
                            ui.painter().text(br.center(), Align2::CENTER_CENTER, tr("Create"), FontId::proportional(13.5), on_acc());
                            if bresp.clicked() {
                                self.sig_dlg = true;
                                self.sig_draw.clear();
                                self.sig_tab = 0;
                            }
                        }
                        _ => {
                            ui.label(egui::RichText::new(tr("Not available yet")).color(c_txt()));
                        }
                    }
                })});
        })});
        if matches!(self.tool, Tool::Text | Tool::Sign) {
            // pin at the top right: keeps the panel open when the page is clicked
            let lp = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("popup_pin")));
            let c = Pos2::new(if rtl() { pres.response.rect.min.x + 17.0 } else { pres.response.rect.max.x - 17.0 }, pres.response.rect.min.y + 16.0);
            let pin_r = Rect::from_center_size(c, Vec2::splat(22.0));
            let hov = ctx.pointer_latest_pos().map_or(false, |p| pin_r.contains(p));
            if hov && ctx.input(|i| i.pointer.primary_clicked()) {
                self.popup_pinned = !self.popup_pinned;
                if self.popup_pinned {
                    self.popup = true;
                }
            }
            let pin_col = if self.popup_pinned { accent() } else if hov { c_txt() } else { c_muted() };
            if hov || self.popup_pinned {
                lp.circle_filled(c, 11.0, if self.popup_pinned { accent().gamma_multiply(0.18) } else { c_hover() });
            }
            paint_icon(&lp, c, 7.0, Icon::Pin, pin_col);
        }
    }

    fn ink_at(&self, d: usize, i: usize, r: Rect, pp: Pos2) -> Option<usize> {
        let mut best: Option<(usize, f32)> = None;
        for (k, st) in self.docs[d].ink[i].iter().enumerate() {
            let ps: Vec<Pos2> = st.pts.iter().map(|q| Pos2::new(r.min.x + q.x * r.width(), r.min.y + q.y * r.height())).collect();
            let tol = (st.w * self.zoom * 0.5).max(3.0) + 9.0;
            let mut dmin = f32::MAX;
            for w in ps.windows(2) {
                dmin = dmin.min(ink_dist(pp, w[0], w[1]));
            }
            if ps.len() == 1 {
                dmin = (ps[0] - pp).length();
            }
            if st.fill.is_some() && ps.len() > 3 && point_in_poly(pp, &ps) {
                dmin = dmin.min(tol - 0.5);
            }
            if dmin <= tol && best.map_or(true, |b| dmin <= b.1) {
                best = Some((k, dmin));
            }
        }
        best.map(|b| b.0)
    }

    /// Screen rect of a text, measurement or stamp extra on the given page.
    fn extra_screen_rect(&self, ctx: &egui::Context, d: usize, i: usize, r: Rect, xi: usize) -> Option<Rect> {
        let ex = self.docs[d].extras.get(xi)?;
        if ex.page != i {
            return None;
        }
        let to_s = |v: Pos2| Pos2::new(r.min.x + v.x * r.width(), r.min.y + v.y * r.height());
        Some(match ex.kind {
            0 => {
                let kf = r.width() / self.docs[d].sizes[i].0;
                let g = text_galley(ctx, ex, kf, wrap_max_pt(self.docs[d].sizes[i].0, ex));
                let pad = TB_PAD * kf;
                Rect::from_min_size(to_s(ex.pos) - Vec2::splat(pad), g.size() + Vec2::splat(pad * 2.0))
            }
            1 => Rect::from_points(&[to_s(ex.pos), to_s(ex.b)]).expand(6.0),
            _ => {
                let sc = if ex.size <= 0.0 { 1.0 } else { ex.size };
                Rect::from_center_size(to_s(ex.pos), stamp_size(r.width(), ex.idx) * sc)
            }
        })
    }

    fn sticker_menu(&mut self, ctx: &egui::Context) {
        let Some(d) = self.active else { return };
        let Some(k) = self.sel_stk else { return };
        if self.tool != Tool::Select || d >= self.docs.len() || k >= self.docs[d].stickers.len() {
            self.sel_stk = None;
            return;
        }
        let a = self.stk_rect;
        if !(a.min.x.is_finite() && a.min.y.is_finite() && a.max.x.is_finite()) {
            return;
        }
        let pos = Pos2::new((a.center().x - 120.0).max(60.0), (a.min.y - 44.0).max(150.0));
        let mut del = false;
        AnimArea::new("stkmenu").pivot(Align2::LEFT_BOTTOM).fixed_pos(pos).order(egui::Order::Foreground).show(ctx, |ui| { vid(ui, |ui| {
            egui::Frame::none().fill(c_pop()).rounding(Rounding::same(R_M)).inner_margin(egui::Margin::symmetric(10.0, 8.0)).show(ui, |ui| {
                hz(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let mut sc = self.docs[d].stickers[k].scale;
                    fl_slider_val(ui, &mut sc, 0.3..=3.0, 1, " x");
                    self.docs[d].stickers[k].scale = sc;
                    if icon_btn_sz(ui, Icon::Trash, false, 30.0, 10.0).clicked() {
                        del = true;
                    }
                });
            });
        })});
        if del {
            self.docs[d].stickers.remove(k);
            self.sel_stk = None;
        }
    }

    /// "Create Signature" dialog. Mouse tab only for now.
    fn sig_dialog(&mut self, ctx: &egui::Context) {
        if !self.sig_dlg {
            return;
        }
        let mut close = false;
        let mut create = false;
        let ok = if self.sig_tab == 0 { self.sig_draw.iter().any(|s| s.len() >= 2) } else { self.sig_prev.is_some() };
        let btns = [(tr("Create"), true, ok), (tr("Cancel"), false, true)];
        let res = content_dialog(ctx, "sig", 600.0, &tr("Create Signature"), |ui| {
            vroot(ui, |ui| {
                        // tabs
                        let (tr_, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 34.0), Sense::hover());
                        ui.painter().rect_filled(tr_, Rounding::same(R_M), c_pill());
                        let tw = tr_.width() / 3.0;
                        for (k, name) in ["Mouse", "Keyboard", "Image"].iter().enumerate() {
                            let cell = Rect::from_min_size(tr_.min + Vec2::new(tw * k as f32, 0.0), Vec2::new(tw, 34.0)).shrink(3.0);
                            let resp = ui.interact(cell, egui::Id::new(("sigtab", k)), Sense::click());
                            let on = self.sig_tab == k as u8;
                            if on {
                                ui.painter().rect_filled(cell, Rounding::same(R_S), c_hover());
                            }
                            ui.painter().text(cell.center(), Align2::CENTER_CENTER, tr(name), FontId::proportional(12.5), if on { c_txt() } else { c_muted() });
                            if resp.clicked() { self.sig_tab = k as u8; }
                        }
                        ui.add_space(10.0);
                        let (cv, cresp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 270.0), Sense::drag());
                        ui.painter().rect_filled(cv, Rounding::same(R_M), Color32::WHITE);
                        if self.sig_tab == 0 {
                            if let Some(p) = cresp.interact_pointer_pos() {
                                let p = Pos2::new(p.x.clamp(cv.min.x, cv.max.x), p.y.clamp(cv.min.y, cv.max.y));
                                if cresp.drag_started() {
                                    self.sig_draw.push(vec![p]);
                                } else if cresp.dragged() {
                                    if let Some(l) = self.sig_draw.last_mut() {
                                        if l.last().map_or(true, |q| (*q - p).length() > 1.5) {
                                            l.push(p);
                                        }
                                    }
                                }
                            }
                            if self.sig_draw.is_empty() {
                                ui.painter().text(cv.center(), Align2::CENTER_CENTER, tr("Please sign here"), FontId::proportional(15.0), Color32::from_gray(150));
                            }
                            for s in &self.sig_draw {
                                if s.len() == 1 {
                                    ui.painter().circle_filled(s[0], self.sig_wpx * 0.5, self.sig_col);
                                } else {
                                    ui.painter().add(egui::Shape::line(s.clone(), Stroke::new(self.sig_wpx, self.sig_col)));
                                }
                            }
                            // clear (bottom left), width and colour (bottom right)
                            let cl = Rect::from_center_size(cv.left_bottom() + Vec2::new(24.0, -24.0), Vec2::splat(30.0));
                            let clr = ui.interact(cl, egui::Id::new("sigclr"), Sense::click());
                            if clr.hovered() { ui.painter().rect_filled(cl, Rounding::same(R_S), Color32::from_gray(235)); }
                            paint_icon(ui.painter(), cl.center(), 8.0, Icon::Trash, Color32::from_gray(90));
                            if clr.clicked() { self.sig_draw.clear(); }
                            let cd = Rect::from_center_size(cv.right_bottom() + Vec2::new(-24.0, -24.0), Vec2::splat(30.0));
                            let cdr = ui.interact(cd, egui::Id::new("sigcol"), Sense::click());
                            ui.painter().circle_filled(cd.center(), 10.0, self.sig_col);
                            if cdr.clicked() {
                                let cols = [Color32::from_rgb(24, 40, 140), Color32::from_rgb(24, 24, 32), Color32::from_rgb(30, 120, 60), Color32::from_rgb(180, 30, 40)];
                                let ix = cols.iter().position(|c| *c == self.sig_col).unwrap_or(0);
                                self.sig_col = cols[(ix + 1) % cols.len()];
                            }
                            let wd = Rect::from_center_size(cv.right_bottom() + Vec2::new(-64.0, -24.0), Vec2::splat(30.0));
                            let wdr = ui.interact(wd, egui::Id::new("sigw"), Sense::click());
                            for k in 0..3 {
                                let y = wd.center().y - 6.0 + k as f32 * 6.0;
                                let t = [1.0f32, 2.0, 3.5][k];
                                ui.painter().line_segment([Pos2::new(wd.center().x - 9.0, y), Pos2::new(wd.center().x + 9.0, y)], Stroke::new(t, Color32::from_gray(40)));
                            }
                            if wdr.clicked() {
                                self.sig_wpx = if self.sig_wpx < 2.0 { 2.5 } else if self.sig_wpx < 3.0 { 4.0 } else { 1.5 };
                            }
                        } else {
                            let base = [self.sig_col.r(), self.sig_col.g(), self.sig_col.b()];
                            let want: String;
                            if self.sig_tab == 1 {
                                if self.sig_fonts.is_none() { self.sig_fonts = Some(sig_font_list()); }
                                let nf = self.sig_fonts.as_ref().map_or(0, |f| f.len());
                                if self.sig_font >= nf { self.sig_font = 0; }
                                let inner = cv.shrink(12.0);
                                let top = Rect::from_min_size(inner.min, Vec2::new(inner.width(), 30.0));
                                {
                                    let mut ui = ui.new_child(egui::UiBuilder::new().max_rect(top).layout(egui::Layout::top_down(Align::Min)));
                                    let ui = &mut ui;
                                    ui.visuals_mut().override_text_color = Some(Color32::from_gray(30));
                                    ui.visuals_mut().extreme_bg_color = Color32::from_gray(245);
                                    ui.visuals_mut().widgets.inactive.bg_fill = Color32::from_gray(238);
                                    ui.visuals_mut().widgets.inactive.weak_bg_fill = Color32::from_gray(238);
                                    hz(ui, |ui| {
                                        let fname = self.sig_fonts.as_ref().and_then(|f| f.get(self.sig_font)).map(|f| f.0.clone()).unwrap_or_default();
                                        fl_combo(ui, "sigfont", 150.0, (fname).to_string(), |ui| {
                                            if let Some(fl) = &self.sig_fonts {
                                                for (k, (n, _)) in fl.iter().enumerate() {
                                                    fl_val(ui, &mut self.sig_font, k, n.as_str());
                                                }
                                            }
                                        });
                                        {
                                            let (fr, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 32.0), Sense::hover());
                                            let hint = tr("Type your name");
                                            let mut so = aredit::Opts::new(FontId::proportional(14.0), c_txt());
                                            so.rect = Some(fr);
                                            so.margin = Vec2::new(12.0, 6.0);
                                            so.fluent = Some(accent());
                                            so.hint = &hint;
                                            so.hint_color = c_muted();
                                            so.ui_rtl = rtl();
                                            so.fill = Some(c_pop());
                                            so.stroke = Some(Stroke::new(1.0_f32, c_border()));
                                            fluent_box(&mut so);
                                            let _ = aredit::edit(ui, egui::Id::new("sig_text_te"), &mut self.sig_text, &so);
                                        }
                                    });
                                }
                                want = format!("k|{}|{}|{:?}", self.sig_text, self.sig_font, base);
                                if want != self.sig_key {
                                    self.sig_key = want.clone();
                                    self.sig_prev = None;
                                    if !self.sig_text.trim().is_empty() {
                                        if let Some((_, fb)) = self.sig_fonts.as_ref().and_then(|f| f.get(self.sig_font)) {
                                            if let Some(bits) = sigtrace::text_bits(fb, self.sig_text.trim(), 150.0) {
                                                let (st, th) = sigtrace::strokes(&bits);
                                                self.sig_prev = sig_from_strokes(st, th, base);
                                            }
                                        }
                                    }
                                }
                                if self.sig_prev.is_none() && !self.sig_text.trim().is_empty() {
                                    ui.painter().text(cv.center(), Align2::CENTER_CENTER, tr("Cannot draw this text with this font."), FontId::proportional(13.0), Color32::from_gray(130));
                                }
                            } else {
                                let btn = Rect::from_center_size(Pos2::new(cv.center().x, cv.min.y + 28.0), Vec2::new(200.0, 32.0));
                                let br = ui.interact(btn, egui::Id::new("sigimg"), Sense::click());
                                ui.painter().rect_filled(btn, Rounding::same(R_M), if br.hovered() { accent().gamma_multiply(0.85) } else { accent() });
                                ui.painter().text(btn.center(), Align2::CENTER_CENTER, tr("Choose image..."), FontId::proportional(13.0), on_acc());
                                if br.clicked() {
                                    if let Some(pth) = rfd::FileDialog::new().add_filter("Images", &["png", "jpg", "jpeg"]).pick_file() {
                                        self.sig_img = Some(pth);
                                        self.sig_key.clear();
                                    }
                                }
                                want = format!("i|{:?}|{:?}", self.sig_img, base);
                                if want != self.sig_key {
                                    self.sig_key = want.clone();
                                    self.sig_prev = None;
                                    self.sig_msg.clear();
                                    if let Some(pth) = self.sig_img.clone() {
                                        match sig_from_image(&pth, base) {
                                            Ok(s) => self.sig_prev = Some(s),
                                            Err(_) => self.sig_msg = tr("Could not read this picture.").to_string(),
                                        }
                                    }
                                }
                                if self.sig_img.is_none() {
                                    ui.painter().text(cv.center(), Align2::CENTER_CENTER, tr("Pick a PNG or JPG picture of your signature on white paper."), FontId::proportional(13.0), Color32::from_gray(130));
                                } else if !self.sig_msg.is_empty() {
                                    ui.painter().text(cv.center(), Align2::CENTER_CENTER, self.sig_msg.clone(), FontId::proportional(13.0), Color32::from_rgb(190, 60, 60));
                                }
                            }
                            // preview
                            if let Some(sg) = &self.sig_prev {
                                let area = Rect::from_min_max(cv.min + Vec2::new(24.0, 66.0), cv.max - Vec2::new(24.0, 56.0));
                                let sc = (area.width() / sg.ar).min(area.height());
                                let (bw, bh) = (sc * sg.ar, sc);
                                let org = area.center() - Vec2::new(bw, bh) * 0.5;
                                for s in &sg.strokes {
                                    let pts: Vec<Pos2> = s.iter().map(|(x, y)| Pos2::new(org.x + x * bw, org.y + y * bh)).collect();
                                    ui.painter().add(egui::Shape::line(pts, Stroke::new((sg.wrel * bh).clamp(1.0, 4.0), self.sig_col)));
                                }
                            }
                            // colour dot, bottom right
                            let cd = Rect::from_center_size(cv.right_bottom() + Vec2::new(-24.0, -24.0), Vec2::splat(30.0));
                            let cdr = ui.interact(cd, egui::Id::new("sigcol2"), Sense::click());
                            ui.painter().circle_filled(cd.center(), 10.0, self.sig_col);
                            if cdr.clicked() {
                                let cols = [Color32::from_rgb(24, 40, 140), Color32::from_rgb(24, 24, 32), Color32::from_rgb(30, 120, 60), Color32::from_rgb(180, 30, 40)];
                                let ix = cols.iter().position(|c| *c == self.sig_col).unwrap_or(0);
                                self.sig_col = cols[(ix + 1) % cols.len()];
                            }
                        }
            });
        }, &btns);
        match res {
            Some(0) => create = true,
            Some(_) => close = true,
            None => {}
        }
        if create && self.sig_tab != 0 {
            if let Some(mut s) = self.sig_prev.clone() {
                s.base = [self.sig_col.r(), self.sig_col.g(), self.sig_col.b()];
                self.sigs.push(s);
                self.sig_sel = self.sigs.len() - 1;
                save_sigs(&self.sigs);
            }
            self.sig_dlg = false;
            self.sig_prev = None;
            self.sig_key.clear();
            create = false;
        }
        if create {
            let strokes: Vec<Vec<Pos2>> = self.sig_draw.iter().filter(|s| s.len() >= 2).cloned().collect();
            let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
            for s in &strokes {
                for p in s {
                    x0 = x0.min(p.x);
                    y0 = y0.min(p.y);
                    x1 = x1.max(p.x);
                    y1 = y1.max(p.y);
                }
            }
            let (bw, bh) = ((x1 - x0).max(8.0), (y1 - y0).max(8.0));
            let base = [self.sig_col.r(), self.sig_col.g(), self.sig_col.b()];
            self.sigs.push(Sig { ar: bw / bh, base, wrel: (self.sig_wpx / bh).clamp(0.004, 0.15), strokes: strokes.iter().map(|s| s.iter().map(|p| (((p.x - x0) / bw).clamp(0.0, 1.0), ((p.y - y0) / bh).clamp(0.0, 1.0))).collect()).collect() });
            self.sig_sel = self.sigs.len() - 1;
            save_sigs(&self.sigs);
            self.sig_dlg = false;
            self.sig_draw.clear();
        }
        if close {
            self.sig_dlg = false;
            self.sig_draw.clear();
        }
    }

    /// Options of the distance tool. Edits the settings used for new lines; the caller copies them to a selected line.
    fn measure_panel(&mut self, ui: &mut egui::Ui) -> bool {
        let mut ch = false;
        {
            let labels = ["cm".to_string(), "in".to_string(), "pt".to_string()];
            let mut sel = self.meas_unit as usize;
            if fl_chips(ui, &mut sel, &labels) { self.meas_unit = sel as u8; }
        }
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);
        hz(ui, |ui| {
            ui.label(egui::RichText::new(tr("Color")).strong().color(c_txt()));
            ui.with_layout(lay_end(), |ui| {
                if fl_color_button(ui, &mut self.meas_color).changed() {
                    ch = true;
                }
            });
        });
        hz(ui, |ui| {
            ui.label(egui::RichText::new(tr("Fill Color")).strong().color(c_txt()));
            ui.with_layout(lay_end(), |ui| {
                let mut c = self.meas_fill.unwrap_or(Color32::from_rgb(255, 235, 120));
                if fl_color_button(ui, &mut c).changed() {
                    self.meas_fill = Some(c);
                    ch = true;
                }
                let mut none = self.meas_fill.is_none();
                if fl_check(ui, &mut none, &tr("None")).changed() {
                    self.meas_fill = if none { None } else { Some(c) };
                    ch = true;
                }
            });
        });
        hz(ui, |ui| {
            { let (ir, _) = ui.allocate_exact_size(Vec2::new(22.0, 32.0), Sense::hover()); paint_icon(ui.painter(), ir.center(), 7.0, Icon::StrokeW, c_txt()); }
            ui.spacing_mut().slider_width = 100.0;
            if fl_slider_res(ui, &mut self.meas_w, 0.5..=12.0, 112.0).changed() {
                ch = true;
            }
            fl_combo(ui, "mw", 96.0, (format!("{:.1} pt", self.meas_w)).to_string(), |ui| {
                for v in [0.5f32, 1.0, 1.5, 2.0, 3.0, 4.0, 6.0, 8.0, 12.0] {
                    if fl_item(ui, (self.meas_w - v).abs() < 0.01, format!("{:.1} pt", v)).clicked() {
                        self.meas_w = v;
                        ch = true;
                    }
                }
            });
        });
        hz(ui, |ui| {
            { let (ir, _) = ui.allocate_exact_size(Vec2::new(22.0, 32.0), Sense::hover()); paint_icon(ui.painter(), ir.center(), 7.0, Icon::Opacity, c_txt()); }
            ui.spacing_mut().slider_width = 100.0;
            let mut pct = self.meas_opacity * 100.0;
            if fl_slider_res(ui, &mut pct, 10.0..=100.0, 112.0).changed() {
                self.meas_opacity = pct / 100.0;
                ch = true;
            }
            fl_combo(ui, "mo", 96.0, (format!("{:.0}%", pct)).to_string(), |ui| {
                for v in [10.0f32, 25.0, 50.0, 75.0, 100.0] {
                    if fl_item(ui, (pct - v).abs() < 0.5, format!("{:.0}%", v)).clicked() {
                        self.meas_opacity = v / 100.0;
                        ch = true;
                    }
                }
            });
        });
        hz(ui, |ui| {
            ui.label(egui::RichText::new(tr("Line Style")).strong().color(c_txt()));
            ui.with_layout(lay_end(), |ui| {
                let names = ["Solid", "Dashed", "Dotted"];
                fl_combo(ui, "md", 120.0, (tr(names[(self.meas_dash as usize).min(2)])).to_string(), |ui| {
                    for (k, n) in names.iter().enumerate() {
                        if fl_val(ui, &mut self.meas_dash, k as u8, tr(*n)).clicked() {
                            ch = true;
                        }
                    }
                });
            });
        });
        for which in 0..2 {
            hz(ui, |ui| {
                ui.label(egui::RichText::new(tr(if which == 0 { "Start" } else { "End" })).strong().color(c_txt()));
                ui.with_layout(lay_end(), |ui| {
                    let cur = if which == 0 { self.meas_ls } else { self.meas_le };
                    fl_combo(ui, ("me", which), 120.0, (tr(MEND_NAMES[(cur as usize).min(7)])).to_string(), |ui| {
                        for (k, n) in MEND_NAMES.iter().enumerate() {
                            if fl_item(ui, cur as usize == k, tr(*n)).clicked() {
                                if which == 0 { self.meas_ls = k as u8 } else { self.meas_le = k as u8 }
                                ch = true;
                            }
                        }
                    });
                });
            });
        }
        ui.add_space(4.0);
        wl(ui, "Drag on the page to measure a distance (real size of the printed page). The eraser removes a measurement.", 11.5, |t| egui::RichText::new(t).size(11.5).color(c_muted()));
        ch
    }

    /// Floating "Distance Tool" menu for a selected measurement line (arrow tool).
    fn measure_menu(&mut self, ctx: &egui::Context) {
        let Some(d) = self.active else { return };
        let Some(xi) = self.sel_ex else { self.meas_loaded = None; return };
        if self.tool != Tool::Select || d >= self.docs.len() || xi >= self.docs[d].extras.len() || self.docs[d].extras[xi].kind != 1 {
            self.meas_loaded = None;
            return;
        }
        if self.meas_loaded != Some(xi) {
            let e = self.docs[d].extras[xi].clone();
            if e.bw > 0.0 {
                self.meas_color = Color32::from_rgb(e.color.r(), e.color.g(), e.color.b());
                self.meas_fill = e.bg;
                self.meas_w = e.bw;
                self.meas_opacity = e.alpha as f32 / 255.0;
                self.meas_dash = e.dash;
                self.meas_ls = e.ls;
                self.meas_le = e.le;
            } else {
                self.meas_color = Color32::from_rgb(235, 90, 40);
                self.meas_fill = None;
                self.meas_w = 1.5;
                self.meas_opacity = 1.0;
                self.meas_dash = 0;
                self.meas_ls = 6;
                self.meas_le = 6;
            }
            self.meas_loaded = Some(xi);
        }
        let a = self.sel_bb;
        if !(a.min.x.is_finite() && a.max.x.is_finite() && a.min.y.is_finite() && a.max.y.is_finite()) {
            return;
        }
        let scr = ctx.screen_rect();
        let mh = 400.0;
        let pos = if a.max.y + 12.0 + mh <= scr.max.y {
            Pos2::new((a.center().x - 150.0).clamp(scr.min.x + 4.0, (scr.max.x - 330.0).max(scr.min.x + 4.0)), a.max.y + 12.0)
        } else if a.min.y - 12.0 - mh >= scr.min.y + 40.0 {
            Pos2::new((a.center().x - 150.0).clamp(scr.min.x + 4.0, (scr.max.x - 330.0).max(scr.min.x + 4.0)), a.min.y - 12.0 - mh)
        } else {
            let y = (a.center().y - mh / 2.0).clamp(scr.min.y + 60.0, (scr.max.y - mh - 8.0).max(scr.min.y + 60.0));
            if a.max.x + 12.0 + 320.0 <= scr.max.x { Pos2::new(a.max.x + 12.0, y) } else { Pos2::new((a.min.x - 12.0 - 320.0).max(scr.min.x + 4.0), y) }
        };
        let mut changed = false;
        AnimArea::new("measmenu").pivot(ax(Align2::LEFT_TOP)).fixed_pos(pos).order(egui::Order::Foreground).show(ctx, |ui| { vid(ui, |ui| {
            egui::Frame::none()
                .fill(c_pop())
                .rounding(Rounding::same(R_L))
                .stroke(Stroke::new(1.0_f32, c_border()))
                .shadow(egui::epaint::Shadow { offset: Vec2::new(0.0, 4.0), blur: 14.0, spread: 0.0, color: Color32::from_black_alpha(60) })
                .inner_margin(egui::Margin::same(14.0))
                .show(ui, |ui| {
                    ui.set_width(300.0);
                    vroot(ui, |ui| {
                        ui.label(egui::RichText::new(tr("Distance Tool")).size(12.0).strong().color(c_txt()));
                        ui.add_space(8.0);
                        changed = self.measure_panel(ui);
                    });
                });
        }); });
        if changed {
            self.snap_extras(d);
            let (c, f, w, o, ds, ls, le) = (self.meas_color, self.meas_fill, self.meas_w, self.meas_opacity, self.meas_dash, self.meas_ls, self.meas_le);
            let e = &mut self.docs[d].extras[xi];
            e.color = c;
            e.bg = f;
            e.bw = w;
            e.alpha = (o * 255.0) as u8;
            e.dash = ds;
            e.ls = ls;
            e.le = le;
        }
    }

    fn ink_menu(&mut self, ctx: &egui::Context) {
        let Some(d) = self.active else { return };
        let Some((pg, k)) = self.sel_ink else { return };
        if self.tool != Tool::Select || d >= self.docs.len() || pg >= self.docs[d].ink.len() || k >= self.docs[d].ink[pg].len() {
            self.sel_ink = None;
            self.ink_menu_rect = Rect::NOTHING;
            return;
        }
        let a = self.ink_rect;
        if !(a.min.x.is_finite() && a.min.y.is_finite() && a.max.x.is_finite() && a.max.y.is_finite()) {
            return;
        }
        let pos = Pos2::new((a.center().x - 130.0).max(60.0), (a.min.y - 44.0).max(150.0));
        let mut del = false;
        let resp = AnimArea::new("inkmenu").pivot(Align2::LEFT_BOTTOM).fixed_pos(pos).order(egui::Order::Foreground).show(ctx, |ui| { vid(ui, |ui| {
            egui::Frame::none().fill(c_float()).stroke(if theme() == 1 { Stroke::new(1.0_f32, c_border()) } else { Stroke::NONE }).rounding(Rounding::same(R_M)).inner_margin(egui::Margin::symmetric(10.0, 8.0)).show(ui, |ui| {
                // the extra row sits ABOVE the icon row; the box is bottom-anchored, so the icon row never moves
                // the extra row slides open above the icon row (~150 ms); the icon row stays put
                let anim = ctx.animate_bool_with_time(egui::Id::new("inksub_anim"), self.ink_sub != 0, 0.15);
                if self.ink_sub != 0 {
                    let hid = egui::Id::new(("inksub_h", self.ink_sub));
                    let full = ctx.data(|d| d.get_temp::<f32>(hid)).unwrap_or(0.0);
                    let wd = if self.ink_menu_rect.is_finite() && self.ink_menu_rect.width() > 60.0 { self.ink_menu_rect.width() - 20.0 } else { 230.0 };
                    let t = if full > 0.0 { anim } else { 0.0 };
                    let vis = if full > 0.0 { full * t } else { 1.0 };
                    let (rect, _) = ui.allocate_exact_size(Vec2::new(wd, vis), Sense::hover());
                    let top = if full > 0.0 { rect.max.y - full } else { rect.min.y };
                    let mut cu = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_min_size(Pos2::new(rect.min.x, top), Vec2::new(wd, full.max(40.0)))).layout(*ui.layout()));
                    cu.set_clip_rect(rect.intersect(ui.clip_rect()));
                    if full > 0.0 { cu.set_opacity(t); }
                    (|ui: &mut egui::Ui| {
                match self.ink_sub {
                    4 => {
                        let mut pct = self.docs[d].ink[pg][k].smooth * 100.0;
                        if fl_slider_val(ui, &mut pct, 0.0..=100.0, 0, " %") {
                            let lv = pct / 100.0;
                            let raw = self.docs[d].ink[pg][k].raw.clone();
                            self.docs[d].ink[pg][k].smooth = lv;
                            self.docs[d].ink[pg][k].pts = smooth_pts(&raw, lv);
                        }
                    }
                    1 => {
                        let al = self.docs[d].ink[pg][k].color.a();
                        let ob = self.docs[d].ink[pg][k].base;
                        let mut c = Color32::from_rgb(ob[0], ob[1], ob[2]);
                        swatches(ui, &SWATCH_NOTE, &mut c);
                        if [c.r(), c.g(), c.b()] != ob {
                            self.docs[d].ink[pg][k].base = [c.r(), c.g(), c.b()];
                            self.docs[d].ink[pg][k].color = Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), al);
                        }
                    }
                    2 => {
                        let mut w = self.docs[d].ink[pg][k].w;
                        if fl_slider_val(ui, &mut w, 1.0..=40.0, 1, " pt") {
                            self.docs[d].ink[pg][k].w = w;
                        }
                    }
                    3 => {
                        let ob = self.docs[d].ink[pg][k].base;
                        let mut pct = self.docs[d].ink[pg][k].color.a() as f32 / 255.0 * 100.0;
                        if fl_slider_val(ui, &mut pct, 5.0..=100.0, 0, " %") {
                            let na = (pct / 100.0 * 255.0).round() as u8;
                            self.docs[d].ink[pg][k].color = Color32::from_rgba_unmultiplied(ob[0], ob[1], ob[2], na);
                            // a PDF annotation has one opacity (/CA) for border and interior, so they move together
                            if let Some(f) = self.docs[d].ink[pg][k].fill {
                                self.docs[d].ink[pg][k].fill = Some(Color32::from_rgba_unmultiplied(f.r(), f.g(), f.b(), na));
                            }
                        }
                    }
                    5 => {
                        let al = self.docs[d].ink[pg][k].color.a();
                        let cur = self.docs[d].ink[pg][k].fill;
                        let mut none = cur.is_none();
                        if fl_check(ui, &mut none, &tr("None")).changed() {
                            self.docs[d].ink[pg][k].fill = if none { None } else { Some(Color32::from_rgba_unmultiplied(255, 235, 120, al)) };
                        }
                        ui.add_space(4.0);
                        let mut c = cur.map(|f| Color32::from_rgb(f.r(), f.g(), f.b())).unwrap_or(Color32::from_rgb(255, 235, 120));
                        let oc = c;
                        swatches(ui, &SWATCH_NOTE, &mut c);
                        if c != oc {
                            self.docs[d].ink[pg][k].fill = Some(Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), al));
                        }
                        ui.add_space(2.0);
                        wl(ui, "Opacity is shared with the border", 11.0, |t| egui::RichText::new(t).size(11.0).color(c_muted()));
                    }
                    _ => {}
                }
                    })(&mut cu);
                    let mh = cu.min_rect().height();
                    if mh > 1.0 && (mh - full).abs() > 0.5 { ctx.data_mut(|d| d.insert_temp(hid, mh)); ctx.request_repaint(); }
                }
                if self.ink_sub != 0 && (self.ink_sub != 4 || !self.docs[d].ink[pg][k].raw.is_empty()) {
                    ui.add_space(8.0 * anim);
                }
                hz(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let bc = self.docs[d].ink[pg][k].base;
                    let (rc, r1) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::click());
                    ui.painter().circle_filled(rc.center(), 11.0, Color32::from_rgb(bc[0], bc[1], bc[2]));
                    ui.painter().circle_stroke(rc.center(), 12.5, Stroke::new(1.0_f32, Color32::from_gray(120)));
                    if r1.clicked() {
                        self.ink_sub = if self.ink_sub == 1 { 0 } else { 1 };
                    }
                    let (ic, i1) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::click());
                    if self.ink_sub == 2 || i1.hovered() {
                        ui.painter().rect_filled(ic, Rounding::same(R_S), c_hover());
                    }
                    let thick = Stroke::new(2.0_f32, c_txt());
                    ui.painter().line_segment([ic.center() + Vec2::new(-8.0, -5.0), ic.center() + Vec2::new(8.0, -5.0)], Stroke::new(1.0_f32, c_txt()));
                    ui.painter().line_segment([ic.center() + Vec2::new(-8.0, 1.0), ic.center() + Vec2::new(8.0, 1.0)], Stroke::new(2.0_f32, c_txt()));
                    ui.painter().line_segment([ic.center() + Vec2::new(-8.0, 8.0), ic.center() + Vec2::new(8.0, 8.0)], Stroke::new(3.5_f32, thick.color));
                    if i1.clicked() {
                        self.ink_sub = if self.ink_sub == 2 { 0 } else { 2 };
                    }
                    if ink_fillable(&self.docs[d].ink[pg][k]) {
                        let (fr, f1) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::click());
                        if self.ink_sub == 5 || f1.hovered() {
                            ui.painter().rect_filled(fr, Rounding::same(R_S), c_hover());
                        }
                        let sq = Rect::from_center_size(fr.center(), Vec2::splat(16.0));
                        match self.docs[d].ink[pg][k].fill {
                            Some(f) => { ui.painter().rect_filled(sq, Rounding::same(3.0), Color32::from_rgb(f.r(), f.g(), f.b())); }
                            None => { ui.painter().line_segment([sq.left_bottom() + Vec2::new(1.0, -1.0), sq.right_top() + Vec2::new(-1.0, 1.0)], Stroke::new(1.2_f32, c_muted())); }
                        }
                        ui.painter().rect_stroke(sq, Rounding::same(3.0), Stroke::new(1.2_f32, c_txt()));
                        f1.clone().on_hover_text(tr("Fill Color"));
                        if f1.clicked() {
                            self.ink_sub = if self.ink_sub == 5 { 0 } else { 5 };
                        }
                    }
                    if icon_btn_sz(ui, Icon::Opacity, self.ink_sub == 3, 30.0, 10.0).clicked() {
                        self.ink_sub = if self.ink_sub == 3 { 0 } else { 3 };
                    }
                    if !self.docs[d].ink[pg][k].raw.is_empty() {
                        if icon_btn_sz(ui, Icon::Smooth, self.ink_sub == 4, 30.0, 10.0).clicked() {
                            self.ink_sub = if self.ink_sub == 4 { 0 } else { 4 };
                        }
                    }
                    if icon_btn_sz(ui, Icon::Trash, false, 30.0, 10.0).clicked() {
                        del = true;
                    }
                });
            });
        })});
        self.ink_menu_rect = resp.response.rect;
        if del {
            self.docs[d].ink[pg].remove(k);
            self.sel_ink = None;
        }
    }

    fn note_menu(&mut self, ctx: &egui::Context) {
        let Some((d, ni)) = self.menu_note else {
            self.menu_rect = Rect::NOTHING;
            return;
        };
        if d >= self.docs.len() || ni >= self.docs[d].notes.len() {
            self.menu_note = None;
            return;
        }
        let a = self.menu_anchor;
        if !(a.min.x.is_finite() && a.min.y.is_finite()) {
            return;
        }
        let pos = Pos2::new(a.center().x - 100.0, (a.min.y - 58.0).max(46.0));
        let mut dup = false;
        let mut del = false;
        let resp = AnimArea::new("notemenu").fixed_pos(pos).order(egui::Order::Foreground).show(ctx, |ui| { vid(ui, |ui| {
            egui::Frame::none().fill(c_float()).stroke(if theme() == 1 { Stroke::new(1.0_f32, c_border()) } else { Stroke::NONE }).rounding(Rounding::same(R_M)).inner_margin(egui::Margin::symmetric(10.0, 8.0)).show(ui, |ui| {
                hz(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let c = self.docs[d].notes[ni].color;
                    let (rc, r1) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::click());
                    ui.painter().circle_filled(rc.center(), 13.0, c);
                    if r1.clicked() {
                        self.menu_sub = if self.menu_sub == 1 { 0 } else { 1 };
                    }
                    if icon_btn_sz(ui, Icon::Opacity, self.menu_sub == 2, 34.0, 11.0).clicked() {
                        self.menu_sub = if self.menu_sub == 2 { 0 } else { 2 };
                    }
                    if icon_btn_sz(ui, Icon::Copy, false, 34.0, 11.0).clicked() {
                        dup = true;
                    }
                    if icon_btn_sz(ui, Icon::Trash, false, 34.0, 11.0).clicked() {
                        del = true;
                    }
                });
                match self.menu_sub {
                    1 => {
                        ui.add_space(6.0);
                        let mut c = self.docs[d].notes[ni].color;
                        swatches(ui, &SWATCH_NOTE, &mut c);
                        self.docs[d].notes[ni].color = c;
                    }
                    2 => {
                        ui.add_space(6.0);
                        let mut pct = self.docs[d].notes[ni].alpha as f32 / 255.0 * 100.0;
                        if fl_slider_val(ui, &mut pct, 20.0..=100.0, 0, " %") {
                            self.docs[d].notes[ni].alpha = (pct / 100.0 * 255.0) as u8;
                        }
                    }
                    _ => {}
                }
            });
        })});
        self.menu_rect = resp.response.rect;
        if dup {
            let o = &self.docs[d].notes[ni];
            let nn = Note { size: o.size, alpha: o.alpha, page: o.page, pos: Pos2::new((o.pos.x + 0.03).min(0.97), (o.pos.y + 0.03).min(0.97)), color: o.color, text: o.text.clone() };
            self.docs[d].notes.push(nn);
            self.menu_note = Some((d, self.docs[d].notes.len() - 1));
            self.menu_anchor = a.translate(Vec2::splat(24.0));
        }
        if del {
            self.docs[d].notes.remove(ni);
            self.menu_note = None;
            self.menu_sub = 0;
            self.editing = None;
        }
    }

    /// Snapshots the extras (text, measurements, stamps) of document d for undo.
    /// After an annotation is placed: back to Select, unless the tools are kept selected (setting or double-click on a tool).
    fn after_place(&mut self) {
        if self.keep_tool || self.tool_sticky { return; }
        self.tool = Tool::Select;
        self.popup = false;
    }

    fn snap_extras(&mut self, d: usize) {
        let doc = &mut self.docs[d];
        if doc.ex_undo.last().map_or(false, |s| s.len() == doc.extras.len() && s.iter().zip(doc.extras.iter()).all(|(a, b)| ex_same(a, b))) {
            return;
        }
        doc.ex_redo.clear();
        doc.ex_undo.push(doc.extras.clone());
        if doc.ex_undo.len() > 64 {
            doc.ex_undo.remove(0);
        }
        doc.last_op = 2;
    }

    /// Opens a note for editing. An empty note that was open before is removed.
    fn open_note(&mut self, d: usize, ni: usize) {
        let mut ni = ni;
        if let Some((pd, pn)) = self.editing.take() {
            if pd < self.docs.len() && pn < self.docs[pd].notes.len() && self.docs[pd].notes[pn].text.trim().is_empty() {
                self.docs[pd].notes.remove(pn);
                if pd == d && pn < ni {
                    ni -= 1;
                }
            }
        }
        self.editing = Some((d, ni));
    }

    fn close_note(&mut self) {
        if let Some((d, ni)) = self.editing.take() {
            if d < self.docs.len() && ni < self.docs[d].notes.len() && self.docs[d].notes[ni].text.trim().is_empty() {
                self.docs[d].notes.remove(ni);
            }
        }
    }

    fn note_editor(&mut self, ctx: &egui::Context) {
        let Some((d, ni)) = self.editing else {
            ctx.data_mut(|dd| dd.remove::<(usize, usize)>(egui::Id::new("note_te_init")));
            return;
        };
        if d >= self.docs.len() || ni >= self.docs[d].notes.len() {
            self.editing = None;
            return;
        }
        let sz = self.docs[d].notes[ni].size as usize;
        let widths = [280.0f32, 350.0, 430.0];
        let rows = [12usize, 20, 30];
        let screen = ctx.screen_rect();
        let mut pos = self.note_anchor + Vec2::new(8.0, 8.0);
        pos.x = pos.x.min(screen.max.x - widths[sz] - 10.0).max(60.0);
        pos.y = pos.y.min(screen.max.y - 120.0 - rows[sz] as f32 * 18.0).max(8.0);
        let color = self.docs[d].notes[ni].color;
        let mut close = false;
        let mut delete = false;
        let ed_resp = AnimArea::new("noteeditor").fixed_pos(pos).order(egui::Order::Tooltip).show(ctx, |ui| { vid(ui, |ui| {
            egui::Frame::none().rounding(Rounding::same(R_M)).shadow(egui::epaint::Shadow { offset: Vec2::new(0.0, 4.0), blur: 14.0, spread: 0.0, color: Color32::from_black_alpha(80) }).show(ui, |ui| {
                ui.set_width(widths[sz]);
                ui.spacing_mut().item_spacing.y = 0.0;
                egui::Frame::none().fill(color).rounding(Rounding { nw: R_M, ne: R_M, sw: 0.0, se: 0.0 }).inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                    ui.set_width(widths[sz] - 24.0);
                    hz(ui, |ui| {
                        ui.add_space(ui.available_width() - 22.0);
                        let (rc, resp) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::click());
                        paint_icon(ui.painter(), rc.center(), 7.0, Icon::Close, Color32::from_black_alpha(160));
                        if resp.clicked() {
                            close = true;
                        }
                    });
                    ui.visuals_mut().override_text_color = Some(Color32::from_rgb(40, 40, 20));
                    let fid = note_font_id(NOTE_FONT.with(|t| t.get()));
                    let _ctxc = ui.ctx().clone();
                    let ctxc = ui.ctx().clone();
                    let ink = Color32::from_rgb(18, 18, 6);
                    let hint = tr("Write a note");
                    let mut o = aredit::Opts::new(fid.clone(), ink);
                    o.multiline = true;
                    o.width = widths[sz] - 24.0;
                    o.min_rows = rows[sz];
                    o.hint = &hint;
                    o.hint_color = Color32::from_black_alpha(140);
                    o.ui_rtl = rtl();
                    o.margin = Vec2::new(0.0, 0.0);
                    {
                        let key = egui::Id::new("note_te_init");
                        let last: Option<(usize, usize)> = ctxc.data_mut(|dd| dd.get_temp(key));
                        if last != Some((d, ni)) {
                            o.request_focus = true;
                            ctxc.data_mut(|dd| dd.insert_temp(key, (d, ni)));
                        }
                    }
                    let _ = aredit::edit(ui, egui::Id::new("note_te"), &mut self.docs[d].notes[ni].text, &o);
                });
                egui::Frame::none().fill(c_float()).stroke(if theme() == 1 { Stroke::new(1.0_f32, c_border()) } else { Stroke::NONE }).rounding(Rounding { nw: 0.0, ne: 0.0, sw: R_M, se: R_M }).inner_margin(egui::Margin::symmetric(12.0, 10.0)).show(ui, |ui| {
                    ui.set_width(widths[sz] - 24.0);
                    hz(ui, |ui| {
                        // colour dot opens the swatches
                        let (rc, resp) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
                        ui.painter().circle_filled(rc.center(), 11.0, color);
                        if resp.clicked() {
                            ui.memory_mut(|m| m.toggle_popup(egui::Id::new("notecol")));
                        }
                        egui::popup::popup_below_widget(ui, egui::Id::new("notecol"), &resp, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
                            let mut c = self.docs[d].notes[ni].color;
                            swatches(ui, &SWATCH_NOTE, &mut c);
                            self.docs[d].notes[ni].color = c;
                        });
                        let (orc, oresp) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
                        paint_icon(ui.painter(), orc.center(), 8.0, Icon::Opacity, Color32::from_gray(if oresp.hovered() { 255 } else { 215 }));
                        if oresp.clicked() {
                            ui.memory_mut(|m| m.toggle_popup(egui::Id::new("noteop")));
                        }
                        egui::popup::popup_below_widget(ui, egui::Id::new("noteop"), &oresp, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
                            ui.set_min_width(190.0);
                            let mut pct = self.docs[d].notes[ni].alpha as f32 / 255.0 * 100.0;
                            if fl_slider_val(ui, &mut pct, 20.0..=100.0, 0, " %") {
                                self.docs[d].notes[ni].alpha = (pct / 100.0 * 255.0).round() as u8;
                            }
                        });
                        let (trr, tresp) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
                        paint_icon(ui.painter(), trr.center(), 8.0, Icon::Trash, c_muted());
                        if tresp.clicked() {
                            delete = true;
                        }
                        ui.with_layout(lay_end(), |ui| {
                            let (br, bresp) = ui.allocate_exact_size(Vec2::new(76.0, 32.0), Sense::click());
                            ui.painter().rect_filled(br, Rounding::same(R_S), if bresp.hovered() { accent().gamma_multiply(0.9) } else { accent() });
                            ui.painter().text(br.center(), Align2::CENTER_CENTER, tr("Save"), FontId::proportional(14.0), on_acc());
                            if bresp.clicked() {
                                close = true;
                            }
                        });
                    });
                });
            });
        })});
        if ctx.input(|i| i.pointer.primary_pressed()) {
            if let Some(p) = ctx.input(|i| i.pointer.interact_pos()) {
                if !ed_resp.response.rect.expand(4.0).contains(p) && !ctx.memory(|m| m.any_popup_open()) {
                    close = true;
                }
            }
        }
        if delete {
            self.docs[d].notes.remove(ni);
            self.editing = None;
        } else if close {
            self.close_note();
        }
    }

    // ---------------- side panels
    fn load_bookmarks(&mut self, d: usize) {
        let mut v = vec![];
        for b in self.docs[d].pdf.bookmarks().iter() {
            let title = b.title().unwrap_or_default();
            let page = b.destination().and_then(|x| x.page_index().ok()).map(|p| p as usize);
            let mut depth = 0;
            let mut cur = b.parent();
            while let Some(p) = cur {
                depth += 1;
                cur = p.parent();
                if depth > 12 {
                    break;
                }
            }
            v.push((title, page, depth));
            if v.len() > 3000 {
                break;
            }
        }
        let me = self.docs[d].path.to_string_lossy().to_string();
        let extra = read_bm();
        v.retain(|(t, p, _)| !extra.iter().any(|(k, fp, pg, ti)| *k == 'h' && *fp == me && Some(*pg) == *p && ti == t));
        for (k, fp, pg, ti) in &extra {
            if *k == 'a' && *fp == me {
                v.push((ti.clone(), Some(*pg), 0));
            }
        }
        let (order, pins) = bm_state(&extra, &me);
        let base = bm_reorder(v, &order);
        self.bm = bm_pin_first(base.clone(), &pins);
        self.bm_base = base;
        self.bm_pins = pins;
        if let Some(k) = &self.bm_sel {
            if !self.bm.iter().any(|(t, p, _)| bm_key(t, *p) == *k) {
                self.bm_sel = None;
            }
        }
        self.bm_doc = Some(d);
    }

    /// Starts a search: the pages are then read a few per frame by `step_search`, so a long file never freezes the window.
    /// Takes the yellow off the pages: the hit list, the running job and the count all go.
    fn clear_search(&mut self) {
        self.search_hits.clear();
        self.search_job = None;
        self.search_msg.clear();
        SEARCH_CUR.with(|c| c.set(usize::MAX));
    }

    fn run_search(&mut self, d: usize) {
        self.clear_search();
        self.search_doc = Some(d);
        let q = self.search_q.trim().to_string();
        if q.is_empty() {
            self.search_msg.clear();
            return;
        }
        let qc: Vec<char> = arabic::fold_str(&q);
        if qc.is_empty() {
            self.search_msg = "No results".to_string();
            return;
        }
        self.search_msg = "Searching...".to_string();
        self.search_job = Some(SearchJob { uid: self.docs[d].uid, next: 0, qc });
    }

    /// Start a text selection at a point on a page. Page coordinates are normalized (0..1) with y down.
    fn textsel_begin(&mut self, d: usize, page: usize, x: f32, y: f32, word: bool) {
        let reuse = self.tsel.as_ref().filter(|t| t.d == d && t.page == page).map(|t| t.pt.clone());
        let pt = match reuse {
            Some(p) => p,
            None => {
                let Some(doc) = self.docs.get(d) else { return };
                let Ok(pg) = doc.pdf.pages().get(page as i32) else { return };
                std::rc::Rc::new(page_text_order(&pg))
            }
        };
        if pt.chars.is_empty() {
            self.tsel = None;
            return;
        }
        let Some(i) = pt.nearest(x, y) else {
            self.tsel = None;
            return;
        };
        let (a, b) = if word { pt.word_at(i) } else { (i, i) };
        self.tsel = Some(TextSel { d, page, pt, anchor: a, focus: b });
    }

    /// Apply a text-markup annotation to the current selection, or remove it when the selection already
    /// carries that style. kind 0 = highlight, 1 = underline, 2 = strikethrough.
    fn apply_markup(&mut self, d: usize, page: usize, kind: u8, quads: &[[f32; 4]], text: &str) {
        if d >= self.docs.len() || quads.is_empty() || page >= self.docs[d].marks.len() { return; }
        let base = match kind { 0 => [255, 235, 59], _ => [self.mark_col.r(), self.mark_col.g(), self.mark_col.b()] };
        let doc = &mut self.docs[d];
        let hit = |m: &Markup| m.kind == kind && m.quads.iter().any(|a| quads.iter().any(|b| quad_overlap(a, b)));
        let present = doc.marks[page].iter().any(hit);
        doc.mark_undo.push(doc.marks.clone());
        doc.mark_redo.clear();
        if present {
            doc.marks[page].retain(|m| !hit(m));
        } else {
            let _ = text;
            doc.marks[page].push(Markup { kind, base, quads: quads.to_vec() });
        }
        doc.last_op = 3;
    }

    /// Move the loose end of the selection to a point on the same page.
    fn textsel_to(&mut self, x: f32, y: f32) {
        if let Some(t) = self.tsel.as_mut() {
            if let Some(i) = t.pt.nearest(x, y) {
                t.focus = i;
            }
        }
    }

    /// What the selection says, ready for the clipboard.
    fn textsel_text(&self) -> String {
        self.tsel.as_ref().map(|t| t.pt.range(t.anchor, t.focus)).unwrap_or_default()
    }

    fn copy_textsel(&mut self, ctx: &egui::Context) {
        let s = self.textsel_text();
        if s.trim().is_empty() {
            return;
        }
        ctx.copy_text(s);
        self.status = "Copied".to_string();
        self.copy_toast_t = Some(ctx.input(|i| i.time));
        ctx.request_repaint_after(std::time::Duration::from_millis(400));
    }

    /// Continues the running search for about 8 ms, then gives the frame back (hits show up as they are found).
    fn step_search(&mut self, ctx: &egui::Context) {
        let Some(job) = self.search_job.take() else { return };
        let Some(d) = self.docs.iter().position(|x| x.uid == job.uid) else { self.search_msg.clear(); return };
        if self.search_doc != Some(d) { self.search_msg.clear(); return; }
        let mut job = job;
        let n = self.docs[d].sizes.len();
        let t0 = std::time::Instant::now();
        let mut total = self.search_hits.len();
        let mut done = false;
        while job.next < n {
            let i = job.next;
            job.next += 1;
            if let (Ok(pg), true) = (self.docs[d].pdf.pages().get(i as i32), total < 1000) {
                if let Ok(text) = pg.text() {
                    let to = user_to_norm(&pg);
                    let vert = pg.rotation().map(|r| r.as_degrees() as i32).unwrap_or(0).rem_euclid(180) == 90;
                    // fold the page text once: marks, tatweel and joiners dropped, ligatures expanded, alef/ya/ta variants unified.
                    // `map` keeps the original character index of every folded character so highlights stay on the real glyphs.
                    for (snippet, rects) in search_page(&text, &job.qc, &to, vert) {
                        self.search_hits.push(Hit { page: i, snippet, rects });
                        total += 1;
                        if total >= 1000 { break; }
                    }
                }
            }
            if total >= 1000 { done = true; break; }
            if t0.elapsed().as_millis() >= 8 { break; }
        }
        if job.next >= n { done = true; }
        if done {
            self.search_msg = if total == 0 { "No results".to_string() } else if total >= 1000 { "1000+ results (showing the first 1000)".to_string() } else { format!("{total} results") };
        } else {
            self.search_msg = format!("Searching... {total} results");
            self.search_job = Some(job);
        }
        ctx.request_repaint();
    }

    /// Reads the document's own outline (/Outlines) once, flattened depth-first.
    fn load_outline(&mut self, d: usize) {
        if self.docs[d].outline_done {
            return;
        }
        self.docs[d].outline_done = true;
        let n = self.docs[d].sizes.len();
        let mut out: Vec<OutlineNode> = Vec::new();
        {
            let pdf = &self.docs[d].pdf;
            if let Some(root) = pdf.bookmarks().root() {
                // root() is the first top-level bookmark itself, not a container above them
                let mut top: Vec<PdfBookmark> = vec![root.clone()];
                top.extend(root.iter_siblings());
                let mut stack: Vec<(PdfBookmark, usize)> = top.into_iter().rev().map(|b| (b, 0usize)).collect();
                while let Some((b, lvl)) = stack.pop() {
                    if out.len() >= 5000 {
                        break;
                    }
                    let title = b.title().unwrap_or_default().trim().to_string();
                    let mut tgt: Option<(usize, Option<f32>)> = None;
                    if let Some(dst) = b.destination() {
                        tgt = dest_frac(pdf, &dst);
                    }
                    if tgt.is_none() {
                        if let Some(a) = b.action() {
                            if let Some(ld) = a.as_local_destination_action() {
                                if let Ok(dst) = ld.destination() {
                                    tgt = dest_frac(pdf, &dst);
                                }
                            }
                        }
                    }
                    match tgt {
                        Some((p, y)) if p < n => out.push(OutlineNode { title, page: p, y, level: lvl.min(12) }),
                        _ => {
                            if !title.is_empty() {
                                // a heading with no destination stays as a label
                                out.push(OutlineNode { title, page: usize::MAX, y: None, level: lvl.min(12) });
                            }
                        }
                    }
                    let kids: Vec<PdfBookmark> = b.iter_direct_children().collect();
                    for c in kids.into_iter().rev() {
                        stack.push((c, lvl + 1));
                    }
                }
            }
        }
        self.docs[d].outline = out;
    }

    fn outline_panel(&mut self, ctx: &egui::Context) {
        let Some(d) = self.active else { return };
        if !self.docs[d].outline_done {
            self.load_outline(d);
        }
        let mut jump: Option<usize> = None;
        let mut jump_y: Option<f32> = None;
        let mut sel_new: Option<usize> = None;
        side_panel("sidepanel").default_width(250.0).width_range(170.0..=520.0).resizable(true).frame(egui::Frame::none().fill(c_panel())).show(ctx, |ui| { vroot(ui, |ui| {
            ui.add_space(10.0);
            hz(ui, |ui| {
                ui.add_space(10.0);
                ui.label(egui::RichText::new(tr("Outline")).size(13.0).strong().color(c_txt()));
            });
            ui.add_space(6.0);
            if self.docs[d].outline.is_empty() {
                ui.add_space(10.0);
                hz(ui, |ui| {
                    ui.add_space(10.0);
                    ui.add(egui::Label::new(egui::RichText::new(tr("This file has no outline")).size(11.5).color(c_muted())).wrap());
                });
                return;
            }
            let cur = self.docs[d].current;
            let sel = self.outline_sel;
            let n = self.docs[d].outline.len();
            rs_rows(ui, "k7710", egui::ScrollArea::vertical().auto_shrink([false, false]), 26.0, n, |ui, range| {
                for k in range {
                    let (page, y, level, title) = {
                        let o = &self.docs[d].outline[k];
                        (o.page, o.y, o.level, o.title.clone())
                    };
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 26.0), Sense::click());
                    let on = sel == Some(k) || (sel.is_none() && page == cur);
                    if resp.hovered() || on {
                        ui.painter().rect_filled(rect, Rounding::same(R_S), if on { accent().gamma_multiply(0.16) } else { c_hover() });
                    }
                    let ind = 10.0 + level as f32 * 14.0;
                    let (al, x) = if rtl() { (Align2::RIGHT_CENTER, rect.max.x - ind) } else { (Align2::LEFT_CENTER, rect.min.x + ind) };
                    let col = if page == usize::MAX { c_muted() } else if on { accent() } else { c_txt() };
                    let t = clip_shape(&title, 60);
                    ui.painter().with_clip_rect(rect.shrink2(Vec2::new(4.0, 0.0))).text(Pos2::new(x, rect.center().y), al, t, FontId::proportional(12.5), col);
                    if resp.clicked() && page != usize::MAX {
                        jump = Some(page);
                        jump_y = y;
                        sel_new = Some(k);
                    }
                }
            });
        })});
        if let Some(k) = sel_new {
            self.outline_sel = Some(k);
        }
        if let Some(p) = jump {
            self.docs[d].jump = Some(p);
            self.docs[d].jump_y = jump_y;
        }
    }

    fn side_panel(&mut self, ctx: &egui::Context) {
        let Some(d) = self.active else { return };
        if matches!(self.side, Side::Thumbs | Side::None) {
            return;
        }
        if self.side == Side::Outline {
            self.outline_panel(ctx);
            return;
        }
        if self.side == Side::Bookmarks && self.bm_doc != Some(d) {
            self.load_bookmarks(d);
        }
        let side = self.side;
        let mut jump: Option<usize> = None;
        let mut jump_y: Option<f32> = None;
        let mut reveal: Option<Reveal> = None;
        let mut open_n: Option<usize> = None;
        let mut do_search = false;
        let mut do_clear = false;
        let mut add_bm: Option<BmPos> = None;
        let mut pin_tog = false;
        let mut sel_new: Option<BmKey> = None;
        let mut del_bm: Option<(String, Option<usize>)> = None;
        side_panel("sidepanel").default_width(250.0).width_range(170.0..=520.0).resizable(true).frame(egui::Frame::none().fill(c_panel())).show(ctx, |ui| { vroot(ui, |ui| {
            ui.add_space(10.0);
            let title = match side {
                Side::Search => "Search",
                Side::Bookmarks => "Bookmarks",
                _ => "Comments",
            };
            hz(ui, |ui| {
                ui.add_space(10.0);
                ui.label(egui::RichText::new(tr(title)).size(13.0).strong().color(c_txt()));
            });
            ui.add_space(6.0);
            match side {
                Side::Search => {
                    // the hits are dropped when the panel closes, so opening it again picks the search back up
                    if self.search_hits.is_empty() && self.search_job.is_none() && self.search_msg.is_empty() && !self.search_q.trim().is_empty() {
                        do_search = true;
                    }
                    hz(ui, |ui| {
                        ui.add_space(10.0);
                        let hint = tr("Search text, then Enter");
                        let mut so = aredit::Opts::new(FontId::proportional(13.0), c_txt());
                        so.width = (ui.available_width() - 12.0).max(120.0);
                        so.margin = Vec2::new(34.0, 6.0);
                        so.fluent = Some(accent());
                        so.hint = &hint;
                        so.hint_color = c_muted();
                        so.ui_rtl = rtl();
                        so.fill = Some(c_panel());
                        so.stroke = Some(Stroke::new(1.0_f32, c_border()));
                        so.focus_stroke = Some(Stroke::new(1.0_f32, accent()));
                        fluent_box(&mut so);
                        let so_out = aredit::edit(ui, egui::Id::new("search_te"), &mut self.search_q, &so);
                        {
                            let rr = so_out.response.rect;
                            paint_icon(ui.painter(), Pos2::new(if rtl() { rr.max.x - 17.0 } else { rr.min.x + 17.0 }, rr.center().y), 6.0, Icon::Search, c_muted());
                            // clear button at the other end of the box: empties it and takes the yellow off the pages
                            if !self.search_q.is_empty() {
                                let xp = if rtl() { rr.min.x + 17.0 } else { rr.max.x - 17.0 };
                                let xr = Rect::from_center_size(Pos2::new(xp, rr.center().y), Vec2::splat(22.0));
                                let cresp = ui.interact(xr, egui::Id::new("search_clear"), Sense::click()).on_hover_text(tr("Clear search"));
                                if cresp.hovered() { ui.painter().rect_filled(xr, Rounding::same(R_S), c_hover()); }
                                paint_icon(ui.painter(), xr.center(), 5.5, Icon::Close, c_muted());
                                if cresp.clicked() { do_clear = true; }
                            }
                            // Escape clears the search while the panel is open, wherever the caret is
                            if ui.input(|i| i.key_pressed(egui::Key::Escape)) { do_clear = true; }
                        }
                        if so_out.enter {
                            do_search = true;
                        }
                    });
                    hz(ui, |ui| {
                        ui.add_space(10.0);
                        ui.add(egui::Label::new(egui::RichText::new(if self.search_msg.is_empty() { tr("Searches the text layer only (not scanned images)") } else { self.search_msg.clone() }).size(11.5).color(c_muted())).wrap());
                    });
                    ui.add_space(4.0);
                    let hits: Vec<(usize, String, Option<f32>, Option<[f32; 4]>)> = self.search_hits.iter().map(|h| (h.page, h.snippet.clone(), h.rects.first().map(|q| ((q[1] + q[3]) * 0.5).clamp(0.0, 1.0)), h.rects.first().copied())).collect();
                    rs_rows(ui, "k4592", egui::ScrollArea::vertical().auto_shrink([false, false]), 46.0, hits.len(), |ui, range| {
                        for k in range {
                            let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 46.0), Sense::click());
                            if resp.hovered() {
                                ui.painter().rect_filled(rect, Rounding::ZERO, c_hover());
                            }
                            ui.painter().text(rect.min + Vec2::new(12.0, 8.0), Align2::LEFT_TOP, format!("{} {}", tr("Page"), hits[k].0 + 1), FontId::proportional(11.0), c_muted());
                            let sn = clip_shape(&hits[k].1, 38);
                            let rtl = arabic::has_arabic(&hits[k].1);
                            let (al, x) = if rtl { (Align2::RIGHT_TOP, rect.max.x - 12.0) } else { (Align2::LEFT_TOP, rect.min.x + 12.0) };
                            ui.painter().text(Pos2::new(x, rect.min.y + 24.0), al, sn, FontId::proportional(12.5), c_txt());
                            if resp.clicked() {
                                SEARCH_CUR.with(|c| c.set(k));
                                jump = Some(hits[k].0);
                                if let Some(q) = hits[k].3 { reveal = Some(Reveal::Rect(hits[k].0, q)); }
                                // the line with the hit is not always at the top of its page, so the jump
                                // carries the place on the page as well as the page
                                jump_y = hits[k].2;
                            }
                        }
                    });
                }
                Side::Bookmarks => {
                    side_filter(ui, "bm_q_te", &mut self.bm_q);
                    hz(ui, |ui| {
                        ui.add_space(10.0);
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let has_sel = self.bm_sel.is_some();
                        let sel_pinned = self.bm_sel.as_ref().map_or(false, |k| self.bm_pins.contains(k));
                        // add button: bookmark glyph with a small plus, opens the position menu
                        let (ar, aresp) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::click());
                        let open = ui.memory(|mm| mm.is_popup_open(egui::Id::new("bm_add_menu")));
                        if open || aresp.hovered() {
                            ui.painter().rect_filled(ar, Rounding::same(R_S), if open { c_hover() } else { c_border() });
                        }
                        paint_icon(ui.painter(), ar.center() + Vec2::new(-1.0, 0.0), 8.0, Icon::Bookmark, c_txt());
                        let pc = ar.center() + Vec2::new(8.0, -7.0);
                        ui.painter().line_segment([pc + Vec2::new(-3.5, 0.0), pc + Vec2::new(3.5, 0.0)], Stroke::new(1.6_f32, accent()));
                        ui.painter().line_segment([pc + Vec2::new(0.0, -3.5), pc + Vec2::new(0.0, 3.5)], Stroke::new(1.6_f32, accent()));
                        aresp.clone().on_hover_text(tr("Add bookmark"));
                        if aresp.clicked() {
                            ui.memory_mut(|mm| mm.toggle_popup(egui::Id::new("bm_add_menu")));
                        }
                        egui::popup::popup_below_widget(ui, egui::Id::new("bm_add_menu"), &aresp, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
                            ui.set_min_width(230.0);
                            let mut pick: Option<BmPos> = None;
                            if fl_item(ui, false, tr("At the Top of List")).clicked() { pick = Some(BmPos::Top); }
                            // "after selected" is greyed out until a bookmark is selected
                            if has_sel {
                                if fl_item(ui, false, tr("After Selected Bookmark")).clicked() { pick = Some(BmPos::AfterSel); }
                            } else {
                                let (rc, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 40.0), Sense::hover());
                                let (tx, ta) = if rtl() { (rc.max.x - 18.0, Align2::RIGHT_CENTER) } else { (rc.min.x + 18.0, Align2::LEFT_CENTER) };
                                ui.painter().text(Pos2::new(tx, rc.center().y), ta, tr("After Selected Bookmark"), FontId::proportional(14.0), c_muted().gamma_multiply(0.6));
                            }
                            if fl_item(ui, false, tr("At the Bottom of List")).clicked() { pick = Some(BmPos::Bottom); }
                            if pick.is_some() {
                                add_bm = pick;
                                ui.memory_mut(|mm| mm.close_popup());
                            }
                        });
                        // pin button: pins the selected bookmark to the top of the list, toggles
                        let (pr, presp) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::click());
                        if sel_pinned {
                            ui.painter().rect_filled(pr, Rounding::same(R_S), accent());
                        } else if presp.hovered() && has_sel {
                            ui.painter().rect_filled(pr, Rounding::same(R_S), c_border());
                        }
                        let pcol = if sel_pinned { on_acc() } else if has_sel { c_txt() } else { c_muted().gamma_multiply(0.6) };
                        paint_icon(ui.painter(), pr.center(), 8.0, Icon::Pin, pcol);
                        presp.clone().on_hover_text(if sel_pinned { tr("Unpin bookmark") } else { tr("Pin bookmark") });
                        if presp.clicked() && has_sel {
                            pin_tog = true;
                        }
                        // delete button: removes the selected bookmark
                        let (dr, dresp) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::click());
                        if dresp.hovered() && has_sel {
                            ui.painter().rect_filled(dr, Rounding::same(R_S), c_border());
                        }
                        let dcol = if !has_sel { c_muted().gamma_multiply(0.6) } else if dresp.hovered() { Color32::from_rgb(230, 70, 70) } else { c_txt() };
                        paint_icon(ui.painter(), dr.center(), 8.0, Icon::Trash, dcol);
                        dresp.clone().on_hover_text(tr("Delete bookmark"));
                        if dresp.clicked() && has_sel {
                            if let Some(sk) = self.bm_sel.clone() {
                                if let Some((t, pg, _)) = self.bm.iter().find(|(t, pg, _)| bm_key(t, *pg) == sk) { del_bm = Some((t.clone(), *pg)); }
                            }
                        }
                    });
                    ui.add_space(4.0);
                    if self.bm.is_empty() {
                        hz(ui, |ui| {
                            ui.add_space(10.0);
                            ui.label(egui::RichText::new(tr("This file has no bookmarks")).size(12.5).color(c_muted()));
                        });
                    }
                    let bq = self.bm_q.trim().to_lowercase();
                    let list: Vec<(String, Option<usize>, usize)> = self.bm.iter().filter(|(t, _, _)| bq.is_empty() || t.to_lowercase().contains(&bq)).cloned().collect();
                    rs_rows(ui, "k4618", egui::ScrollArea::vertical().auto_shrink([false, false]), 30.0, list.len(), |ui, range| {
                        for k in range {
                            let (t, pg, depth) = &list[k];
                            let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 30.0), Sense::click());
                            let key = bm_key(t, *pg);
                            let is_sel = self.bm_sel.as_ref() == Some(&key);
                            let is_pin = self.bm_pins.contains(&key);
                            if is_sel {
                                ui.painter().rect_filled(rect, Rounding::ZERO, c_hover());
                                let bx = if rtl() { rect.max.x - 2.0 } else { rect.min.x + 2.0 };
                                ui.painter().rect_filled(Rect::from_center_size(Pos2::new(bx, rect.center().y), Vec2::new(3.0, 16.0)), Rounding::same(1.5), accent());
                            } else if resp.hovered() {
                                ui.painter().rect_filled(rect, Rounding::ZERO, c_hover());
                            }
                            let sn = clip_shape(t, 30);
                            let ui_rtl = rtl();
                            let rtl = ui_rtl || arabic::has_arabic(t);
                            let ind = *depth as f32 * 14.0;
                            // right-to-left UI: everything mirrored (title on the right, page number and delete on the left)
                            let pin_off = if is_pin { 18.0 } else { 0.0 };
                            let (al, x) = if ui_rtl { (Align2::RIGHT_CENTER, rect.max.x - 12.0 - ind - pin_off) } else if rtl { (Align2::RIGHT_CENTER, rect.max.x - 52.0 - ind - pin_off) } else { (Align2::LEFT_CENTER, rect.min.x + 12.0 + ind + pin_off) };
                            if is_pin {
                                let px = if ui_rtl || rtl { rect.max.x - if ui_rtl { 12.0 } else { 52.0 } - ind - 6.0 } else { rect.min.x + 12.0 + ind + 6.0 };
                                paint_icon(ui.painter(), Pos2::new(px, rect.center().y), 6.0, Icon::Pin, accent());
                            }
                            ui.painter().text(Pos2::new(x, rect.center().y), al, sn, FontId::proportional(12.5), c_txt());
                            if let Some(p) = pg {
                                let (pa, px) = if ui_rtl { (Align2::LEFT_CENTER, rect.min.x + 12.0) } else { (Align2::RIGHT_CENTER, rect.max.x - 12.0) };
                                ui.painter().text(Pos2::new(px, rect.center().y), pa, format!("{}", p + 1), FontId::proportional(11.0), c_muted());
                            }
                            if resp.clicked() {
                                jump = *pg;
                                sel_new = Some(key.clone());
                            }
                        }
                    });
                }
                _ => {
                    // three filters over the list: everything, the notes, the highlights
                    let labels = [tr("All"), tr("Notes"), tr("Highlights")];
                    hz(ui, |ui| {
                        ui.add_space(10.0);
                        lite_filter(ui, &mut self.cm_filter, &labels);
                    });
                    ui.add_space(8.0);
                    side_filter(ui, "cm_q_te", &mut self.cm_q);
                    let cq = self.cm_q.trim().to_lowercase();
                    let f = self.cm_filter.min(2);
                    // (kind, page, colour, text, note index); kind 0 = note, 1 = text carried by the file, 2 = highlight
                    let mut rows: Vec<(u8, usize, Option<Color32>, String, Option<usize>, Option<[f32; 4]>)> = vec![];
                    if f != 2 {
                        for (i, n) in self.docs[d].notes.iter().enumerate() {
                            if cq.is_empty() || n.text.to_lowercase().contains(&cq) {
                                rows.push((0, n.page, Some(n.color), n.text.clone(), Some(i), None));
                            }
                        }
                        for (pg, t) in self.docs[d].file_comments.iter() {
                            if cq.is_empty() || t.to_lowercase().contains(&cq) {
                                rows.push((1, *pg, None, t.clone(), None, None));
                            }
                        }
                    }
                    if f != 1 {
                        rows.extend(self.highlight_rows(d, &cq));
                    }
                    let total = rows.len();
                    if total == 0 {
                        hz(ui, |ui| {
                            ui.add_space(10.0);
                            wl(ui, "No comments or notes in this file", 12.5, |t| egui::RichText::new(t).size(12.5).color(c_muted()));
                        });
                    }
                    rs_rows(ui, "k4650", egui::ScrollArea::vertical().auto_shrink([false, false]), 52.0, total, |ui, range| {
                        for k in range {
                            let (kind, page, color, text, note_idx, prect) = (rows[k].0, rows[k].1, rows[k].2, rows[k].3.clone(), rows[k].4, rows[k].5);
                            let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 52.0), Sense::click());
                            if resp.hovered() {
                                ui.painter().rect_filled(rect, Rounding::ZERO, c_hover());
                            }
                            let ui_rtl = rtl();
                            let dot_x = if ui_rtl { rect.max.x - 20.0 } else { rect.min.x + 20.0 };
                            ui.painter().circle_filled(Pos2::new(dot_x, rect.min.y + 18.0), 7.0, color.unwrap_or(Color32::from_gray(150)));
                            let infile = if kind == 1 { tr("(in file)") } else { String::new() };
                            // visual (left to right) strings: in RTL the word "page" is at the right, then the number, then the suffix
                            let lbl = if ui_rtl {
                                format!("{}{} {}", if infile.is_empty() { String::new() } else { format!("{}  ", infile) }, page + 1, tr("Page"))
                            } else {
                                format!("{} {}{}", tr("Page"), page + 1, if infile.is_empty() { String::new() } else { format!("  {}", infile) })
                            };
                            // a highlight over a picture or a scan has no text to show, so it says what it is
                            let body = if kind == 2 && text.trim().is_empty() { tr("Highlight") } else { text.clone() };
                            let sn = clip_shape(&body, 34);
                            let (al, tx) = if ui_rtl { (Align2::RIGHT_TOP, rect.max.x - 36.0) } else { (Align2::LEFT_TOP, rect.min.x + 36.0) };
                            ui.painter().text(Pos2::new(tx, rect.min.y + 9.0), al, lbl, FontId::proportional(11.0), c_muted());
                            ui.painter().text(Pos2::new(tx, rect.min.y + 28.0), al, sn, note_font_id(NOTE_FONT.with(|t| t.get())), c_txt());
                            if resp.clicked() {
                                jump = Some(page);
                                open_n = note_idx;
                                // land on the spot itself, not the top of the page, and frame it for a moment
                                if kind == 0 {
                                    if let Some(ni) = note_idx {
                                        jump_y = self.docs[d].notes.get(ni).map(|n| n.pos.y);
                                        reveal = Some(Reveal::Note(page, ni));
                                    }
                                } else if let Some(q) = prect {
                                    jump_y = Some(((q[1] + q[3]) * 0.5).clamp(0.0, 1.0));
                                    reveal = Some(Reveal::Rect(page, q));
                                }
                            }
                        }
                    });
                }
            }
        })});
        if do_clear {
            self.search_q.clear();
            self.clear_search();
        } else if do_search {
            self.run_search(d);
        }
        if let Some(k) = sel_new {
            self.bm_sel = Some(k);
        }
        if add_bm.is_some() || del_bm.is_some() || pin_tog {
            let me = self.docs[d].path.to_string_lossy().to_string();
            let mut all = read_bm();
            if let Some(pos) = add_bm {
                let pg = self.docs[d].current;
                let ti = format!("{} {}", tr("Page"), pg + 1);
                if !all.iter().any(|(k, fp, p, t)| *k == 'a' && *fp == me && *p == pg && *t == ti) {
                    all.push(('a', me.clone(), pg, ti.clone()));
                    let mut base = self.bm_base.clone();
                    bm_insert(&mut base, (ti.clone(), Some(pg), 0), pos, self.bm_sel.as_ref());
                    let keys: Vec<BmKey> = base.iter().map(|(t, p, _)| bm_key(t, *p)).collect();
                    bm_set_state(&mut all, &me, Some(&keys), None);
                    self.bm_sel = Some(bm_key(&ti, Some(pg)));
                }
            }
            if pin_tog {
                if let Some(k) = self.bm_sel.clone() {
                    let mut pins = self.bm_pins.clone();
                    if let Some(i) = pins.iter().position(|x| *x == k) { pins.remove(i); } else { pins.push(k); }
                    // the order of the unpinned list is saved too, so unpinning puts it back where it was
                    let keys: Vec<BmKey> = self.bm_base.iter().map(|(t, p, _)| bm_key(t, *p)).collect();
                    bm_set_state(&mut all, &me, Some(&keys), Some(&pins));
                }
            }
            if let Some((t, pg)) = del_bm {
                let pgn = pg.unwrap_or(0);
                if let Some(ix) = all.iter().position(|(k, fp, p, ti)| *k == 'a' && *fp == me && *p == pgn && *ti == t) {
                    all.remove(ix);
                } else {
                    all.push(('h', me.clone(), pgn, t));
                }
            }
            write_bm(&all);
            self.load_bookmarks(d);
        }
        if let Some(p) = jump {
            self.docs[d].jump = Some(p);
            self.docs[d].jump_y = jump_y;
        }
        if let Some(rv) = reveal {
            self.reveal = Some((rv, ctx.input(|i| i.time)));
        }
        if let Some(ni) = open_n {
            self.note_anchor = Pos2::new(ctx.screen_rect().center().x, ctx.screen_rect().center().y - 80.0);
            self.open_note(d, ni);
        }
    }

    // ---------------- page organizer
    // The organizer works on a staged page list (order, turns, deleted and inserted pages). The document itself is not
    // touched until "Done": then the list is applied once, on a worker thread.
    fn plan_identity(&self, d: usize) -> bool {
        self.org_plan.len() == self.docs[d].sizes.len()
            && self.org_plan.iter().enumerate().all(|(i, p)| matches!(p, Plan::Old { idx, rot } if *idx == i && *rot == 0))
    }

    fn org_item_size(&self, d: usize, it: &Plan) -> (f32, f32) {
        let (w, h, rot) = match it {
            Plan::Old { idx, rot } => { let s = self.docs[d].sizes.get(*idx).copied().unwrap_or((595.0, 842.0)); (s.0, s.1, *rot) }
            Plan::Blank { w, h } => (*w, *h, 0),
            Plan::Ext { doc, idx, rot } => { let s = self.org_ext.get(*doc).and_then(|e| e.sizes.get(*idx as usize)).copied().unwrap_or((595.0, 842.0)); (s.0, s.1, *rot) }
        };
        if rot.rem_euclid(2) == 1 { (h, w) } else { (w, h) }
    }

    fn org_stage_reset(&mut self, d: usize) {
        let n = self.docs[d].sizes.len();
        self.org_plan = (0..n).map(|i| Plan::Old { idx: i, rot: 0 }).collect();
        self.org_st_undo.clear();
        self.org_st_redo.clear();
        self.org_ext.clear();
        self.org_ext_thumbs.clear();
        self.org_base = (Vec::new(), Vec::new(), 0);
        self.org_ins_rx = None;
        self.org_sel = vec![false; n];
        self.org_plan_uid = self.docs[d].uid;
    }

    fn org_apply(&mut self, d: usize, act: OrgAct) {
        if self.org_ins_rx.is_some() { return; }
        let t0 = std::time::Instant::now();
        self.org_stage_switch(d);
        let n = self.org_plan.len();
        let before = self.org_plan.clone();
        let mut sel = self.org_sel.clone();
        sel.resize(n, false);
        let any = sel.iter().any(|b| *b);
        match act {
            OrgAct::Undo => { self.org_undo_redo(d, false); return; }
            OrgAct::Redo => { self.org_undo_redo(d, true); return; }
            OrgAct::SelectAll => {
                let all = sel.iter().all(|b| *b);
                self.org_sel = vec![!all; n];
                return;
            }
            OrgAct::Done => {
                // Done opens the save dialog (Save as / Save / Cancel). Cancel there keeps the organizer and the pending list.
                if self.plan_identity(d) { self.organizer = false; return; }
                self.docs[d].pend = true;
                self.save_dlg = Some(d);
                return;
            }
            OrgAct::Cancel => {
                if self.plan_identity(d) { self.organizer = false; } else { self.org_cancel_ask = true; }
                return;
            }
            OrgAct::Rotate => {
                if !any { return; }
                for i in 0..n {
                    if sel[i] {
                        match &mut self.org_plan[i] {
                            Plan::Old { rot, .. } | Plan::Ext { rot, .. } => *rot = (*rot + 1) % 4,
                            Plan::Blank { w, h } => std::mem::swap(w, h),
                        }
                    }
                }
            }
            OrgAct::Delete => {
                if !any { return; }
                if sel.iter().all(|b| *b) {
                    self.status = tr_inner("A file needs at least one page", false);
                    return;
                }
                let mut np = vec![];
                for i in 0..n {
                    if !sel[i] { np.push(self.org_plan[i].clone()); }
                }
                self.org_plan = np;
                sel = vec![false; self.org_plan.len()];
            }
            OrgAct::Insert => {
                self.org_ins_dlg = Some(InsDlg::new());
                return;
            }
            OrgAct::Up => {
                for i in 1..n {
                    if sel[i] && !sel[i - 1] {
                        self.org_plan.swap(i, i - 1);
                        sel.swap(i, i - 1);
                    }
                }
            }
            OrgAct::Down => {
                if n > 1 {
                    for i in (0..n - 1).rev() {
                        if sel[i] && !sel[i + 1] {
                            self.org_plan.swap(i, i + 1);
                            sel.swap(i, i + 1);
                        }
                    }
                }
            }
        }
        if self.org_plan != before {
            self.org_st_undo.push(before);
            if self.org_st_undo.len() > 300 { self.org_st_undo.remove(0); }
            self.org_st_redo.clear();
        }
        self.org_sel = sel;
        self.org_sync_pend();
        if tlog_on() { tlog(&format!("organizer op (staged): {} pages, {:?}", self.org_plan.len(), t0.elapsed())); }
    }

    /// Undo / redo of the staged list; with nothing staged it undoes an earlier applied page change of the document.
    fn org_undo_redo(&mut self, d: usize, redo: bool) {
        self.org_stage_switch(d);
        let p = if redo { self.org_st_redo.pop() } else { self.org_st_undo.pop() };
        if let Some(p) = p {
            let cur = std::mem::replace(&mut self.org_plan, p);
            if redo { self.org_st_undo.push(cur); } else { self.org_st_redo.push(cur); }
            self.org_sel = vec![false; self.org_plan.len()];
            self.org_sync_pend();
            return;
        }
        if self.plan_identity(d) { self.org_step(d, redo); }
    }

    /// Where inserted pages go: before the first / after the last selected page; with no selection the start / the end.
    fn org_ins_pos(&self, after: bool) -> usize {
        let n = self.org_plan.len();
        if after {
            self.org_sel.iter().rposition(|b| *b).map(|l| l + 1).unwrap_or(n)
        } else {
            self.org_sel.iter().position(|b| *b).unwrap_or(0)
        }
    }

    fn org_ins_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.org_ins_dlg.take() else { return };
        let Some(d) = self.active else { return };
        if d >= self.docs.len() || !self.organizer { return; }
        if let Some(rx) = &self.org_dlg_rx {
            match rx.try_recv() {
                Ok(DlgMsg::Pdf(p, b, n)) => { dlg.pdf = Some((p, Arc::new(b), n)); dlg.pdf_loading = false; dlg.from = "1".into(); dlg.to = n.to_string(); dlg.all = true; self.org_dlg_rx = None; }
                Ok(DlgMsg::Fail) | Err(mpsc::TryRecvError::Disconnected) => { dlg.pdf_loading = false; self.org_dlg_rx = None; self.status = tr_inner("Could not open that PDF", false); }
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(std::time::Duration::from_millis(60)),
            }
        }
        let n_imgs = dlg.images.len();
        let pdf_pages = dlg.pdf.as_ref().map(|p| p.2).unwrap_or(0);
        let (from_v, to_v) = (dlg.from.parse::<usize>().unwrap_or(0), dlg.to.parse::<usize>().unwrap_or(0));
        let range_ok = dlg.all || (from_v >= 1 && to_v >= from_v && to_v <= pdf_pages);
        let ready = match dlg.tab { 0 => n_imgs > 0, 1 => dlg.pdf.is_some() && range_ok && !dlg.pdf_loading, _ => true } && self.org_ins_rx.is_none();
        let btns = [(tr("Insert"), true, ready), (tr("Cancel"), false, true)];
        let (mut pick_imgs, mut pick_pdf, mut clear_imgs) = (false, false, false);
        let res = content_dialog(ctx, "orgins", 540.0, &tr("Insert pages"), |ui| {
            let labels = [tr("From image"), tr("From PDF file"), tr("Blank page")];
            let mut sel = dlg.tab;
            fl_seg(ui, &mut sel, &labels);
            dlg.tab = sel;
            ui.add_space(12.0);
            let (body_rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 0.0), Sense::hover());
            let top_y = body_rect.min.y;
            match dlg.tab {
                0 => {
                    hz(ui, |ui| {
                        if fl_button(ui, &tr("Choose images"), true, 170.0).clicked() { pick_imgs = true; }
                        if n_imgs > 0 && fl_button(ui, &tr("Clear"), false, 90.0).clicked() { clear_imgs = true; }
                    });
                    if n_imgs > 0 {
                        ui.add_space(4.0);
                        for p in dlg.images.iter().take(3) {
                            let nm = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                            ui.label(egui::RichText::new(sh(&nm)).size(12.0).color(c_muted()));
                        }
                        if n_imgs > 3 { ui.label(egui::RichText::new(format!("+{}", n_imgs - 3)).size(12.0).color(c_muted())); }
                    } else {
                        wl(ui, "No image chosen yet", 12.0, |t| egui::RichText::new(t).size(12.0).color(c_muted()));
                    }
                    ui.add_space(10.0);
                    ui.label(egui::RichText::new(tr("Page size")).size(13.0).color(c_txt()));
                    for (k, lab) in ["Image size", "Specific size", "Paper size"].iter().enumerate() {
                        if fl_radio(ui, dlg.size_mode == k as u8, &tr(*lab)) { dlg.size_mode = k as u8; }
                    }
                    if dlg.size_mode == 1 {
                        hz(ui, |ui| {
                            num_field(ui, "ins_fw", &mut dlg.fw, 70.0);
                            ui.label(egui::RichText::new("x").size(13.0).color(c_muted()));
                            num_field(ui, "ins_fh", &mut dlg.fh, 70.0);
                            ui.label(egui::RichText::new("mm").size(12.0).color(c_muted()));
                        });
                    } else if dlg.size_mode == 2 {
                        fl_combo(ui, "ins_paper", 150.0, PAPERS_PT[dlg.paper as usize].0.to_string(), |ui| {
                            for (k, p) in PAPERS_PT.iter().enumerate() { fl_val(ui, &mut dlg.paper, k as u8, p.0.to_string()); }
                        });
                    }
                }
                1 => {
                    hz(ui, |ui| {
                        if fl_button(ui, &tr("Choose PDF file"), true, 170.0).clicked() { pick_pdf = true; }
                    });
                    ui.add_space(4.0);
                    if dlg.pdf_loading {
                        wl(ui, "Loading...", 12.0, |t| egui::RichText::new(t).size(12.0).color(c_muted()));
                    } else if let Some((p, _, np)) = &dlg.pdf {
                        let nm = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                        ui.label(egui::RichText::new(sh(&nm)).size(12.0).color(c_muted()));
                        wl(ui, "Pages in the file:", 12.0, |t| egui::RichText::new(t).size(12.0).color(c_muted()));
                        ui.label(egui::RichText::new(format!("{}", np)).size(12.0).color(c_muted()));
                    } else {
                        wl(ui, "No file chosen yet", 12.0, |t| egui::RichText::new(t).size(12.0).color(c_muted()));
                    }
                    ui.add_space(8.0);
                    let has = dlg.pdf.is_some() && !dlg.pdf_loading;
                    if fl_radio(ui, dlg.all, &tr("All pages")) && has { dlg.all = true; }
                    if fl_radio(ui, !dlg.all, &tr("Page range")) && has { dlg.all = false; }
                    let en = has && !dlg.all;
                    hz(ui, |ui| {
                        ui.label(egui::RichText::new(tr("From")).size(13.0).color(if en { c_txt() } else { c_muted() }));
                        range_box(ui, "ins_from", &mut dlg.from, 70.0, en);
                        ui.label(egui::RichText::new(tr("To")).size(13.0).color(if en { c_txt() } else { c_muted() }));
                        range_box(ui, "ins_to", &mut dlg.to, 70.0, en);
                    });
                    if en && !range_ok { wl(ui, "Enter a valid range", 11.5, |t| egui::RichText::new(t).size(11.5).color(Color32::from_rgb(230, 150, 60))); }
                }
                _ => {
                    ui.label(egui::RichText::new(tr("Color")).size(13.0).color(c_txt()));
                    ui.add_space(6.0);
                    hzw(ui, |ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(10.0, 10.0);
                        for (k, c) in BLANK_COLORS.iter().enumerate() {
                            let (r, rs) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::click());
                            ui.painter().rect_filled(r, Rounding::same(8.0), Color32::from_rgb(c[0], c[1], c[2]));
                            ui.painter().rect_stroke(r, Rounding::same(8.0), Stroke::new(1.0_f32, c_border()));
                            if dlg.color == k as u8 { ui.painter().rect_stroke(r.expand(3.0), Rounding::same(10.0), Stroke::new(2.0_f32, accent())); }
                            if rs.clicked() { dlg.color = k as u8; }
                        }
                        let (r, rs) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::click());
                        ui.painter().rect_filled(r, Rounding::same(8.0), dlg.custom);
                        ui.painter().rect_stroke(r, Rounding::same(8.0), Stroke::new(1.0_f32, c_border()));
                        ui.painter().text(r.center(), Align2::CENTER_CENTER, "+", FontId::proportional(20.0), if dlg.custom.r() as u32 + dlg.custom.g() as u32 + dlg.custom.b() as u32 > 380 { Color32::from_gray(40) } else { Color32::WHITE });
                        if dlg.color == 5 { ui.painter().rect_stroke(r.expand(3.0), Rounding::same(10.0), Stroke::new(2.0_f32, accent())); }
                        if rs.clicked() { dlg.color = 5; }
                    });
                    if dlg.color == 5 {
                        ui.add_space(10.0);
                        let mut c = dlg.custom;
                        fl_color_panel(ui, egui::Id::new("ins_custom_cp"), &mut c);
                        dlg.custom = Color32::from_rgb(c.r(), c.g(), c.b());
                    }
                }
            }
            let used = ui.min_rect().max.y - top_y;
            ui.add_space((INS_BODY_H - used).max(0.0));
            ui.add_space(12.0);
            ui.label(egui::RichText::new(tr("Position")).size(13.0).color(c_txt()));
            if fl_radio(ui, !dlg.after, &tr("Before the selected page")) { dlg.after = false; }
            if fl_radio(ui, dlg.after, &tr("After the selected page")) { dlg.after = true; }
        }, &btns);
        if clear_imgs { dlg.images.clear(); }
        if pick_imgs {
            if let Some(v) = rfd::FileDialog::new().add_filter("Images", &["png", "jpg", "jpeg", "bmp", "gif", "webp"]).pick_files() {
                dlg.images = v;
            }
        }
        if pick_pdf {
            if let (Some(path), Ok(p)) = (rfd::FileDialog::new().add_filter("PDF", &["pdf"]).pick_file(), self.pdfium.clone()) {
                let (tx, rx) = mpsc::channel::<DlgMsg>();
                dlg.pdf_loading = true;
                dlg.pdf = None;
                let _ = std::thread::Builder::new().name("org-pick".into()).stack_size(16 << 20).spawn(move || {
                    let m = (|| {
                        let bytes = std::fs::read(&path).ok()?;
                        let n = p.load_pdf_from_byte_vec(bytes.clone(), None).ok()?.pages().len() as usize;
                        if n == 0 { return None; }
                        Some(DlgMsg::Pdf(path, bytes, n))
                    })();
                    let _ = tx.send(m.unwrap_or(DlgMsg::Fail));
                });
                self.org_dlg_rx = Some(rx);
            }
        }
        match res {
            Some(0) => {
                let after = dlg.after;
                match dlg.tab {
                    0 => {
                        let Ok(p) = self.pdfium.clone() else { self.org_ins_dlg = Some(dlg); return };
                        let (paths, mode, paper) = (dlg.images.clone(), dlg.size_mode, dlg.paper);
                        let (fw, fh) = (dlg.fw.parse::<f32>().unwrap_or(210.0), dlg.fh.parse::<f32>().unwrap_or(297.0));
                        let (tx, rx) = mpsc::channel::<InsRes>();
                        let _ = std::thread::Builder::new().name("org-images".into()).stack_size(32 << 20).spawn(move || { let _ = tx.send(build_images_pdf(p, &paths, mode, paper, fw, fh)); });
                        self.org_ins_opts = Some((after, 0, usize::MAX));
                        self.org_ins_rx = Some(rx);
                    }
                    1 => {
                        let Ok(p) = self.pdfium.clone() else { self.org_ins_dlg = Some(dlg); return };
                        let Some((_, bytes, np)) = dlg.pdf.clone() else { self.org_ins_dlg = Some(dlg); return };
                        let (f, t) = if dlg.all { (0, np - 1) } else { (from_v - 1, to_v - 1) };
                        let (tx, rx) = mpsc::channel::<InsRes>();
                        let _ = std::thread::Builder::new().name("org-insert".into()).stack_size(16 << 20).spawn(move || {
                            let r: InsRes = (|| {
                                let doc = p.load_pdf_from_byte_vec((*bytes).clone(), None).map_err(|e| format!("{e:?}"))?;
                                let mut sizes = vec![];
                                for i in 0..doc.pages().len() {
                                    sizes.push(doc.pages().get(i).map(|pg| (pg.width().value, pg.height().value)).unwrap_or((595.0, 842.0)));
                                }
                                if sizes.is_empty() { return Err("no pages".into()); }
                                Ok((Src::shared(bytes), sizes))
                            })();
                            let _ = tx.send(r);
                        });
                        self.org_ins_opts = Some((after, f, t));
                        self.org_ins_rx = Some(rx);
                    }
                    _ => {
                        self.org_stage_switch(d);
                        let n = self.org_plan.len();
                        let pos = self.org_ins_pos(after).min(n);
                        let refp = if after { pos.saturating_sub(1) } else { pos }.min(n.saturating_sub(1));
                        let (w, h) = self.org_plan.get(refp).map(|pl| self.org_item_size(d, pl)).unwrap_or((595.0, 842.0));
                        let rgb = if dlg.color == 5 { [dlg.custom.r(), dlg.custom.g(), dlg.custom.b()] } else { BLANK_COLORS[(dlg.color as usize).min(4)] };
                        if rgb == [255, 255, 255] {
                            let before = self.org_plan.clone();
                            self.org_plan.insert(pos, Plan::Blank { w, h });
                            self.org_st_undo.push(before);
                            self.org_st_redo.clear();
                            self.org_sel = vec![false; self.org_plan.len()];
                            self.org_sync_pend();
                        } else if let Ok(p) = self.pdfium.clone() {
                            let (tx, rx) = mpsc::channel::<InsRes>();
                            let _ = std::thread::Builder::new().name("org-blank".into()).stack_size(16 << 20).spawn(move || { let _ = tx.send(build_blank_pdf(p, w, h, rgb)); });
                            self.org_ins_opts = Some((after, 0, 0));
                            self.org_ins_rx = Some(rx);
                        }
                    }
                }
                self.org_dlg_rx = None;
            }
            Some(_) => { self.org_dlg_rx = None; }
            None => { self.org_ins_dlg = Some(dlg); }
        }
    }

    /// Takes the PDF chosen with "Insert PDF" once the worker has read it, and stages its pages.
    fn poll_org_insert(&mut self, _d: usize) {
        let Some(rx) = &self.org_ins_rx else { return };
        let r = match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("stopped".to_string()),
            Ok(r) => r,
        };
        self.org_ins_rx = None;
        match r {
            Ok((src, sizes)) => {
                let before = self.org_plan.clone();
                let n = self.org_plan.len();
                let (after, from, to) = self.org_ins_opts.take().unwrap_or((true, 0, usize::MAX));
                let pos = self.org_ins_pos(after).min(n);
                let ei = self.org_ext.len();
                let m = sizes.len();
                let to = to.min(m.saturating_sub(1));
                self.org_ext.push(ExtDoc { uid: next_uid(), src, sizes, tmp: None });
                let mut k2 = 0;
                for k in from.min(to)..=to {
                    self.org_plan.insert(pos + k2, Plan::Ext { doc: ei, idx: k as i32, rot: 0 });
                    k2 += 1;
                }
                self.org_st_undo.push(before);
                self.org_st_redo.clear();
                self.org_sel = vec![false; self.org_plan.len()];
                self.org_sync_pend();
            }
            Err(_) => self.status = tr("Could not open that PDF"),
        }
    }

    /// Switches the staged list to the one of document `d` (each open document keeps its own pending list).
    fn org_stage_switch(&mut self, d: usize) {
        let uid = self.docs[d].uid;
        if self.org_plan_uid == uid && !self.org_plan.is_empty() { return; }
        if self.org_plan_uid != 0 && !self.org_plan.is_empty() {
            let s = Stage {
                plan: std::mem::take(&mut self.org_plan),
                undo: std::mem::take(&mut self.org_st_undo),
                redo: std::mem::take(&mut self.org_st_redo),
                ext: std::mem::take(&mut self.org_ext),
                ext_thumbs: std::mem::take(&mut self.org_ext_thumbs),
                base: std::mem::take(&mut self.org_base),
            };
            self.org_stash.insert(self.org_plan_uid, s);
        }
        let live: Vec<u64> = self.docs.iter().map(|x| x.uid).collect();
        self.org_stash.retain(|u, _| live.contains(u));
        if let Some(s) = self.org_stash.remove(&uid) {
            self.org_plan = s.plan;
            self.org_st_undo = s.undo;
            self.org_st_redo = s.redo;
            self.org_ext = s.ext;
            self.org_ext_thumbs = s.ext_thumbs;
            self.org_base = s.base;
            self.org_ins_rx = None;
            self.org_sel = vec![false; self.org_plan.len()];
            self.org_plan_uid = uid;
        } else {
            self.org_stage_reset(d);
        }
    }

    /// Marks the documents whose staged list is not the identity (their pending page changes count as unsaved changes).
    fn org_sync_pend(&mut self) {
        for doc in self.docs.iter_mut() {
            if doc.uid == self.org_plan_uid {
                doc.pend = !plan_is_identity(&self.org_plan, doc.sizes.len());
            }
        }
    }

    /// Applies the pending page list to the open document. Only called while saving (after the target is chosen).
    /// Pages that the list deletes are first copied (only those pages) to a temp file so that Undo can bring them back.
    fn org_apply_pending(&mut self, d: usize) -> Result<(), String> {
        self.org_stage_switch(d);
        if plan_is_identity(&self.org_plan, self.docs[d].sizes.len()) { return Ok(()); }
        let p = self.pdfium.clone()?;
        self.org_ext_load();
        let src = self.docs[d].src.clone();
        let plan = self.org_plan.clone();
        let exts: Vec<Arc<Src>> = self.org_ext.iter().map(|e| e.src.clone()).collect();
        let t0 = std::time::Instant::now();
        let b = build_pages(p, &src, &plan, &exts)?;
        let n_old = self.docs[d].sizes.len();
        let kept: std::collections::HashSet<usize> = plan.iter().filter_map(|x| if let Plan::Old { idx, .. } = x { Some(*idx) } else { None }).collect();
        let dels: Vec<usize> = (0..n_old).filter(|i| !kept.contains(i)).collect();
        let mut del_ext = None;
        let mut del_idx: HashMap<usize, usize> = HashMap::new();
        if !dels.is_empty() {
            let dp: Vec<Plan> = dels.iter().map(|&i| Plan::Old { idx: i, rot: 0 }).collect();
            let made = build_pages(p, &src, &dp, &[]).and_then(|db| {
                let dir = undo_dir();
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let uid = next_uid();
                let path = dir.join(format!("{}-{}.pdf", std::process::id(), uid));
                std::fs::write(&path, &db.bytes).map_err(|e| e.to_string())?;
                Ok((db.sizes, path, uid))
            });
            match made {
                Ok((sizes, path, uid)) => {
                    del_ext = Some(self.org_ext.len());
                    for (k, i) in dels.iter().enumerate() { del_idx.insert(*i, k); }
                    self.org_ext.push(ExtDoc { uid, src: Src::bytes(Vec::new()), sizes, tmp: Some(path) });
                }
                Err(e) => { tlog(&format!("deleted-pages temp copy failed: {e}")); }
            }
        }
        self.finish_commit(d, b, plan, del_ext, del_idx);
        if del_ext.is_none() && !dels.is_empty() { self.status = tr_inner("Undo of the deleted pages is not available (no space for the temporary copy).", false); }
        tlog(&format!("pending page changes applied for saving: {:?}", t0.elapsed()));
        Ok(())
    }

    fn org_snapshot(&self, d: usize) -> Option<OrgSnap> {
        let doc = &self.docs[d];
        // the document bytes always match the open pdf (they are rewritten with every applied page change)
        let Src::Bytes(b) = &*doc.src;
        if b.is_empty() { return None; }
        Some(OrgSnap { id: doc.org_ops, src: doc.src.clone(), ink: doc.ink.clone(), notes: doc.notes.clone(), stickers: doc.stickers.clone(), extras: doc.extras.clone(), file_comments: doc.file_comments.clone(), sizes: doc.sizes.clone() })
    }

    /// Undo (redo = true: redo) of an earlier APPLIED page change. The current state goes onto the opposite stack.
    fn org_step(&mut self, d: usize, redo: bool) {
        if d >= self.docs.len() { return; }
        let has = if redo { !self.docs[d].org_redo.is_empty() } else { !self.docs[d].org_undo.is_empty() };
        if !has { return; }
        let Some(cur) = self.org_snapshot(d) else { self.status = tr_inner("Cannot undo this page change.", false); return };
        let target = if redo { self.docs[d].org_redo.pop() } else { self.docs[d].org_undo.pop() };
        let Some(sn) = target else { return; };
        if !self.org_restore(d, sn.clone()) {
            if redo { self.docs[d].org_redo.push(sn); } else { self.docs[d].org_undo.push(sn); }
            self.status = tr_inner("Cannot undo this page change.", false);
            return;
        }
        if redo { self.docs[d].org_undo.push(cur); } else { self.docs[d].org_redo.push(cur); }
    }

    fn org_restore(&mut self, d: usize, sn: OrgSnap) -> bool {
        if d >= self.docs.len() { return false; }
        let Ok(p) = self.pdfium.clone() else { return false };
        let Src::Bytes(b) = &*sn.src;
        let Ok(pdf) = p.load_pdf_from_byte_vec((**b).clone(), None) else { return false };
        let doc = &mut self.docs[d];
        doc.org_ops = sn.id;
        doc.ink = sn.ink;
        doc.notes = sn.notes;
        doc.stickers = sn.stickers;
        doc.extras = sn.extras;
        doc.file_comments = sn.file_comments;
        doc.sizes = sn.sizes;
        doc.redo.clear();
        doc.uid = next_uid();
        doc.src = sn.src;
        doc.pdf = pdf;
        doc.current = 0;
        doc.jump = None;
        self.org_sel.clear();
        self.editing = None;
        self.tex.clear(); self.cpu_pg.clear();
        self.thumbs.clear();
        self.hl_tex.clear();
        self.search_hits.clear();
        self.search_job = None;
        self.search_msg.clear();
        self.bm.clear();
        self.bm_doc = None;
        true
    }

    /// Cancel changes: drops the staged list. Nothing was applied, so this is instant.
    fn org_discard(&mut self, d: usize) {
        self.org_stage_switch(d);
        let n = self.docs[d].sizes.len();
        self.org_plan = (0..n).map(|i| Plan::Old { idx: i, rot: 0 }).collect();
        self.org_st_undo = self.org_base.0.clone();
        self.org_st_redo = self.org_base.1.clone();
        let el = self.org_base.2.min(self.org_ext.len());
        self.org_ext.truncate(el);
        self.org_ext_thumbs.retain(|k, _| k.0 < el);
        self.org_ins_rx = None;
        self.org_sel = vec![false; n];
        self.docs[d].pend = false;
        self.organizer = false;
        self.status = tr_inner("Page changes discarded.", false);
    }

    /// Reads the temp copies of earlier deleted pages back while the organizer needs them.
    fn org_ext_load(&mut self) {
        for x in self.org_ext.iter_mut() {
            if let Some(p) = &x.tmp {
                let Src::Bytes(b) = &*x.src;
                if b.is_empty() { if let Ok(v) = std::fs::read(p) { x.src = Src::bytes(v); } }
            }
        }
    }

    /// Drops them from memory again (they stay on disk).
    fn org_ext_unload(&mut self) {
        for x in self.org_ext.iter_mut() {
            if x.tmp.is_some() {
                let Src::Bytes(b) = &*x.src;
                if !b.is_empty() { x.src = Src::bytes(Vec::new()); }
            }
        }
    }

    fn ext_thumb(&mut self, e: usize, page: usize) -> Option<egui::TextureId> {
        if let Some(t) = self.org_ext_thumbs.get(&(e, page)) { return Some(t.id()); }
        if self.queue.is_none() { return None; }
        let x = self.org_ext.get(e)?;
        let (uid, src, p) = (x.uid, x.src.clone(), paper());
        if !self.wanted.iter().any(|j| j.uid == uid && j.page == page && j.thumb) {
            self.wanted.push(Job { uid, src, page, w: 220, thumb: true, paper: p, prio: 1 });
        }
        None
    }

    /// Takes the result of Done: the old pdf is replaced by the new one and everything attached to pages follows its page.
    fn finish_commit(&mut self, d: usize, b: Built, fin: Vec<Plan>, del_ext: Option<usize>, del_idx: HashMap<usize, usize>) {
        let Built { bytes, pdf: nd, sizes, map } = b;
        let doc = &mut self.docs[d];
        // Undo goes through the edit log (staged lists), not through copies of the file
        doc.org_undo.clear();
        doc.org_redo.clear();
        let old_thumbs = std::mem::take(&mut self.thumbs);
        let mut kept: HashMap<(usize, usize), egui::TextureHandle> = HashMap::new();
        for (k, t) in old_thumbs.iter() { if k.0 != d { kept.insert(*k, t.clone()); } }
        for (i, m) in map.iter().enumerate() {
            if let Some((o, 0)) = m {
                if let Some(t) = old_thumbs.get(&(d, *o)) { kept.insert((d, i), t.clone()); }
            }
        }
        let doc = &mut self.docs[d];
        let old_sizes = std::mem::take(&mut doc.sizes);
        let old_ink = std::mem::take(&mut doc.ink);
        doc.ink = map.iter().map(|m| m.map(|(o, k)| {
            let mut v = old_ink.get(o).cloned().unwrap_or_default();
            for st in v.iter_mut() { for p in st.pts.iter_mut().chain(st.raw.iter_mut()) { *p = rot_rel(*p, k); } }
            v
        }).unwrap_or_default()).collect();
        let mut pos_of: HashMap<usize, (usize, i32)> = HashMap::new();
        for (j, m) in map.iter().enumerate() { if let Some((o, k)) = m { pos_of.insert(*o, (j, *k)); } }
        let find = |pg: usize| pos_of.get(&pg).map(|x| x.0);
        let krot = |pg: usize| pos_of.get(&pg).map(|x| x.1).unwrap_or(0);
        let notes = std::mem::take(&mut doc.notes);
        doc.notes = notes.into_iter().filter_map(|mut n| find(n.page).map(|j| { n.pos = rot_rel(n.pos, krot(n.page)); n.page = j; n })).collect();
        let st = std::mem::take(&mut doc.stickers);
        doc.stickers = st.into_iter().filter_map(|mut x| find(x.page).map(|j| { let k = krot(x.page); x.pos = rot_rel(x.pos, k); x.rot += k as f32 * std::f32::consts::FRAC_PI_2; x.page = j; x })).collect();
        let ex = std::mem::take(&mut doc.extras);
        doc.extras = ex.into_iter().filter_map(|mut x| find(x.page).map(|j| {
            let k = krot(x.page);
            let (mut pw, mut ph) = old_sizes.get(x.page).copied().unwrap_or((595.0, 842.0));
            for _ in 0..k.rem_euclid(4) { rot_extra(&mut x, pw, ph); std::mem::swap(&mut pw, &mut ph); }
            x.page = j; x
        })).collect();
        let fc = std::mem::take(&mut doc.file_comments);
        doc.file_comments = fc.into_iter().filter_map(|(pg, t)| find(pg).map(|j| (j, t))).collect();
        doc.redo.clear();
        doc.org_seq += 1;
        doc.org_ops = doc.org_seq;
        doc.uid = next_uid();
        doc.src = Src::bytes(bytes);
        doc.pdf = nd;
        doc.sizes = sizes;
        doc.current = 0;
        doc.jump = None;
        self.editing = None;
        self.tex.clear(); self.cpu_pg.clear();
        self.thumbs = kept;
        self.hl_tex.clear();
        self.search_hits.clear();
        self.search_job = None;
        self.search_msg.clear();
        self.bm.clear();
        self.bm_doc = None;
        let nn = self.docs[d].sizes.len();
        let tu: Vec<Vec<Plan>> = std::mem::take(&mut self.org_st_undo).iter().map(|s| plan_translate(s, &fin, del_ext, &del_idx)).collect();
        let tr_: Vec<Vec<Plan>> = std::mem::take(&mut self.org_st_redo).iter().map(|s| plan_translate(s, &fin, del_ext, &del_idx)).collect();
        self.org_plan = (0..nn).map(|i| Plan::Old { idx: i, rot: 0 }).collect();
        self.org_plan_uid = self.docs[d].uid;
        self.org_sel = vec![false; nn];
        self.org_base = (tu.clone(), tr_.clone(), self.org_ext.len());
        self.org_st_undo = tu;
        self.org_st_redo = tr_;
        self.docs[d].pend = false;
        self.organizer = false;
    }

    fn organizer_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, d: usize, area: Rect) {
        self.org_stage_switch(d);
        self.org_ext_load();
        self.poll_org_insert(d);
        let n = self.org_plan.len();
        if self.org_sel.len() != n {
            self.org_sel = vec![false; n];
        }
        ui.painter().rect_filled(area, Rounding::ZERO, pick3((28, 28, 28), (243, 243, 243), (16, 16, 19)));
        let busy = self.org_ins_rx.is_some();
        if busy { ctx.request_repaint_after(std::time::Duration::from_millis(50)); }
        let dirty = !self.plan_identity(d);
        let any = self.org_sel.iter().any(|b| *b);
        let can_undo = !self.org_st_undo.is_empty() || (!dirty && !self.docs[d].org_undo.is_empty());
        let can_redo = !self.org_st_redo.is_empty() || (!dirty && !self.docs[d].org_redo.is_empty());
        let labels: [(OrgAct, &str, bool); 10] = [(OrgAct::Undo, "Undo", can_undo), (OrgAct::Redo, "Redo", can_redo), (OrgAct::SelectAll, "Select all", true), (OrgAct::Rotate, "Rotate", any), (OrgAct::Delete, "Delete", any), (OrgAct::Insert, "Insert PDF", true), (OrgAct::Up, "Move earlier", any), (OrgAct::Down, "Move later", any), (OrgAct::Done, "Done", true), (OrgAct::Cancel, "Cancel changes", true)];
        let mut act = None;
        let mut x = area.min.x + 16.0;
        let wof = |name: &str, has: bool| 12.0 + tr(name).chars().count() as f32 * 8.4 + 20.0 + if has { 34.0 } else { 0.0 };
        let tot: f32 = labels.iter().map(|(a, n, _)| wof(n, matches!(a, OrgAct::Undo | OrgAct::Redo | OrgAct::SelectAll | OrgAct::Rotate | OrgAct::Delete | OrgAct::Insert | OrgAct::Up | OrgAct::Down))).sum::<f32>() + 10.0 * 10.0;
        let osc = ((area.width() - 32.0 - 150.0) / tot).min(1.0).max(0.5);
        for (a, name, en) in labels {
            let en = en && !busy;
            let oic = match a { OrgAct::Undo => Some(Icon::Undo), OrgAct::Redo => Some(Icon::Redo), OrgAct::SelectAll => Some(Icon::SelBox), OrgAct::Rotate => Some(Icon::Rotate), OrgAct::Delete => Some(Icon::Trash), OrgAct::Insert => Some(Icon::FileAdd), OrgAct::Up => Some(Icon::Fwd), OrgAct::Down => Some(Icon::Back), _ => None };
            let tname = tr(name);
            let w = (12.0 + tname.chars().count() as f32 * 8.4 + 20.0 + if oic.is_some() { 34.0 } else { 0.0 }) * osc;
            let r = mr(area, Rect::from_min_size(Pos2::new(x, area.min.y + 10.0), Vec2::new(w, 40.0)));
            let resp = ui.interact(r, egui::Id::new(("orgbtn", name)), Sense::click());
            let fill = if !en { c_tab_off() } else if a == OrgAct::Done { accent() } else if resp.hovered() { c_hover() } else { pick3((50, 50, 50), (255, 255, 255), (36, 36, 40)) };
            ui.painter().rect_filled(r, Rounding::same(R_M), fill);
            let tcol = if !en { pick3((110, 110, 110), (160, 160, 160), (110, 110, 110)) } else if a == OrgAct::Done { on_acc() } else { c_txt() };
            if let Some(oi) = oic {
                paint_icon(ui.painter(), Pos2::new(if rtl() { r.max.x - 22.0 } else { r.min.x + 22.0 }, r.center().y), 8.5, oi, tcol);
                ui.painter().text(Pos2::new(r.center().x + sx(16.0), r.center().y), Align2::CENTER_CENTER, &tname, FontId::proportional(14.0 * osc.max(0.88)), tcol);
            } else {
                ui.painter().text(r.center(), Align2::CENTER_CENTER, &tname, FontId::proportional(14.0 * osc.max(0.88)), tcol);
            }
            if en && resp.clicked() {
                act = Some(a);
            }
            x += w + 10.0 * osc;
        }
        ui.painter().text(Pos2::new(if rtl() { area.min.x + 16.0 } else { area.max.x - 16.0 }, area.min.y + 30.0), ax(Align2::RIGHT_CENTER), if rtl() { sh(&tr_inner("{} pages, {} selected", false).replacen("{}", &n.to_string(), 1).replacen("{}", &self.org_sel.iter().filter(|b| **b).count().to_string(), 1)) } else { format!("{} pages, {} selected", n, self.org_sel.iter().filter(|b| **b).count()) }, FontId::proportional(12.0), c_muted());
        if busy {
            let sp = Rect::from_center_size(Pos2::new(if rtl() { area.min.x + 150.0 } else { area.max.x - 150.0 }, area.min.y + 30.0), Vec2::splat(18.0));
            egui::Spinner::new().size(18.0).color(c_txt()).paint_at(ui, sp);
        }
        let (cw, ch, gap) = (150.0f32, 230.0f32, 16.0f32);
        let mut focus: Option<usize> = None;
        let grid = Rect::from_min_max(Pos2::new(area.min.x, area.min.y + 64.0), area.max);
        let cols = (((grid.width() - 32.0) / (cw + gap)).floor() as usize).max(1);
        let rows = (n + cols - 1) / cols;
        let mods = ui.input(|i| i.modifiers);
        let mut clicked: Option<usize> = None;
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(grid), |ui| {
            rs_rows(ui, "k4893", egui::ScrollArea::vertical().auto_shrink([false, false]), ch + gap, rows, |ui, range| {
                for row in range {
                    let (rrect, _) = ui.allocate_exact_size(Vec2::new(grid.width(), ch + gap), Sense::hover());
                    for c in 0..cols {
                        let idx = row * cols + c;
                        if idx >= n {
                            break;
                        }
                        let cell = mr(grid, Rect::from_min_size(Pos2::new(grid.min.x + 16.0 + c as f32 * (cw + gap), rrect.min.y), Vec2::new(cw, ch)));
                        let resp = ui.interact(cell, egui::Id::new(("orgcell", idx)), Sense::click());
                        let on = self.org_sel[idx];
                        ui.painter().rect_filled(cell, Rounding::same(R_M), if on { pick3((52, 56, 100), (204, 228, 247), (52, 56, 100)) } else { pick3((38, 38, 38), (255, 255, 255), (28, 28, 32)) });
                        if on {
                            ui.painter().rect_stroke(cell, Rounding::same(R_M), Stroke::new(2.0_f32, accent()));
                        }
                        let item = self.org_plan[idx].clone();
                        let (w, h) = self.org_item_size(d, &item);
                        let tw = 120.0f32;
                        let th = (tw * h / w).min(176.0);
                        let tw2 = if th < tw * h / w { th * w / h } else { tw };
                        let tr = Rect::from_center_size(cell.center_top() + Vec2::new(0.0, 10.0 + th / 2.0), Vec2::new(tw2, th));
                        match &item {
                            Plan::Old { idx: o, rot } => {
                                if let Some(id) = self.thumb(ctx, d, *o) { paint_rot(ui.painter(), id, tr, *rot); }
                                focus = Some(*o);
                            }
                            Plan::Ext { doc, idx: pi, rot } => {
                                if let Some(id) = self.ext_thumb(*doc, *pi as usize) { paint_rot(ui.painter(), id, tr, *rot); }
                            }
                            Plan::Blank { .. } => {
                                ui.painter().rect_filled(tr, Rounding::ZERO, Color32::WHITE);
                                ui.painter().rect_stroke(tr, Rounding::ZERO, Stroke::new(1.0_f32, c_border()));
                            }
                        }
                        ui.painter().text(Pos2::new(cell.center().x, cell.max.y - 18.0), Align2::CENTER_CENTER, format!("{}", idx + 1), FontId::proportional(12.0), Color32::from_gray(210));
                        if resp.clicked() {
                            clicked = Some(idx);
                        }
                    }
                }
            });
        });
        if let Some(f) = focus { self.thumb_focus = f; }
        if busy { clicked = None; }
        if let Some(idx) = clicked {
            if mods.shift {
                let anchor = self.org_sel.iter().position(|b| *b).unwrap_or(idx);
                let (a, b) = (anchor.min(idx), anchor.max(idx));
                for i in 0..n {
                    self.org_sel[i] = i >= a && i <= b;
                }
            } else if mods.command || mods.ctrl {
                self.org_sel[idx] = !self.org_sel[idx];
            } else {
                let was = self.org_sel[idx] && self.org_sel.iter().filter(|b| **b).count() == 1;
                self.org_sel = vec![false; n];
                self.org_sel[idx] = !was;
            }
        }
        if let Some(a) = act {
            self.org_apply(d, a);
        }
    }


}

fn dashed(pts: Vec<Pos2>, stroke: Stroke, dash: u8, out: &mut Vec<egui::Shape>) {
    match dash {
        1 => out.extend(egui::Shape::dashed_line(&pts, stroke, 10.0, 6.0)),
        2 => out.extend(egui::Shape::dashed_line(&pts, stroke, 2.0, 5.0)),
        _ => out.push(egui::Shape::line(pts, stroke)),
    }
}

fn one_euro(p: &[Pos2], lvl: f32) -> Vec<Pos2> {
    // One Euro style adaptive filter: slow movement gets strong smoothing, fast movement keeps up.
    // Run forward and backward and average, so the result has no lag.
    let run = |src: &[Pos2]| -> Vec<Pos2> {
        let mut out = vec![src[0]];
        let mut dx = 0.0f32;
        let mut prev_raw = src[0];
        let mut prev = src[0];
        for q in &src[1..] {
            let sp = ((q.x - prev_raw.x).powi(2) + ((q.y - prev_raw.y) * 1.4).powi(2)).sqrt() * 600.0; // approx px per sample
            dx = dx + 0.5 * (sp - dx);
            let cutoff = 0.04 + (1.0 - lvl) * 0.4 + (0.012 + (1.0 - lvl) * 0.06) * dx; // low base cutoff = strong smoothing
            let al = (cutoff / (cutoff + 1.0)).clamp(0.03, 1.0);
            prev = Pos2::new(prev.x + al * (q.x - prev.x), prev.y + al * (q.y - prev.y));
            prev_raw = *q;
            out.push(prev);
        }
        out
    };
    let f = run(p);
    let rev: Vec<Pos2> = p.iter().rev().copied().collect();
    let mut bk = run(&rev);
    bk.reverse();
    let mut o: Vec<Pos2> = f.iter().zip(bk.iter()).map(|(a, b)| Pos2::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5)).collect();
    o[0] = p[0];
    let n = o.len();
    o[n - 1] = p[n - 1];
    o
}

fn resample(p: &[Pos2], step: f32) -> Vec<Pos2> {
    if p.is_empty() { return vec![]; }
    let mut out = vec![p[0]];
    let mut carry = 0.0f32;
    for w in p.windows(2) {
        let (a, b) = (w[0], w[1]);
        let seg = ((b.x - a.x).powi(2) + ((b.y - a.y) * 1.4).powi(2)).sqrt();
        if seg <= 0.0 {
            continue;
        }
        let mut d = step - carry;
        while d <= seg {
            let t = d / seg;
            out.push(Pos2::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t));
            d += step;
        }
        carry = seg - (d - step);
    }
    let Some(l) = p.last().copied() else { return out };
    if out.last().map_or(true, |q| (q.x - l.x).abs() + (q.y - l.y).abs() > 1e-6) {
        out.push(l);
    }
    out
}


fn smooth_pts(p: &[Pos2], lvl: f32) -> Vec<Pos2> {
    if p.len() < 3 || lvl < 0.03 {
        return p.to_vec();
    }
    // 1. adaptive filter on the pointer input, then even spacing (about 2.5 px), then a final low-pass
    let mut v = resample(&one_euro(p, lvl), 0.004);
    if v.len() < 3 {
        return v;
    }
    let passes = (lvl * 3.0).round().clamp(1.0, 3.0) as usize;
    let rad = if lvl > 0.6 { 3 } else { 2 };
    for _ in 0..passes {
        let src = v.clone();
        for i in 1..src.len() - 1 {
            let lo = i.saturating_sub(rad);
            let hi = (i + rad).min(src.len() - 1);
            let mut sx = 0.0;
            let mut sy = 0.0;
            let mut sw = 0.0;
            for j in lo..=hi {
                let w = (rad as f32 + 1.0) - (j as f32 - i as f32).abs();
                sx += src[j].x * w;
                sy += src[j].y * w;
                sw += w;
            }
            v[i] = Pos2::new(sx / sw, sy / sw);
        }
    }
    // 2. Catmull-Rom spline through the filtered points
    let n = v.len();
    let mut out = Vec::with_capacity(n * 3);
    for i in 0..n - 1 {
        let p0 = v[i.saturating_sub(1)];
        let p1 = v[i];
        let p2 = v[i + 1];
        let p3 = v[(i + 2).min(n - 1)];
        for k in 0..3 {
            let t = k as f32 / 3.0;
            let (t2, t3) = (t * t, t * t * t);
            let f = |a: f32, b: f32, c: f32, d: f32| 0.5 * ((2.0 * b) + (-a + c) * t + (2.0 * a - 5.0 * b + 4.0 * c - d) * t2 + (-a + 3.0 * b - 3.0 * c + d) * t3);
            out.push(Pos2::new(f(p0.x, p1.x, p2.x, p3.x), f(p0.y, p1.y, p2.y, p3.y)));
        }
    }
    out.push(v[n - 1]);
    out
}

fn ink_dist(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let l2 = ab.length_sq();
    let t = if l2 <= 0.0 { 0.0 } else { (((p - a).dot(ab)) / l2).clamp(0.0, 1.0) };
    (p - (a + ab * t)).length()
}

fn draw_stroke(p: &egui::Painter, r: Rect, st: &Ink, zoom: f32) {
    let ps: Vec<Pos2> = st.pts.iter().map(|q| Pos2::new(r.min.x + q.x * r.width(), r.min.y + q.y * r.height())).collect();
    if let Some(f) = st.fill {
        if ps.len() > 3 {
            p.add(egui::Shape::convex_polygon(ps.clone(), f, Stroke::NONE));
        }
    }
    let mut v = vec![];
    let first = ps.first().copied();
    let last = ps.last().copied();
    dashed(ps, Stroke::new(st.w * zoom, st.color), st.dash, &mut v);
    p.extend(v);
    if st.dash == 0 && st.w * zoom > 3.0 && st.pts.len() > 2 && st.fill.is_none() {
        for e in [first, last].into_iter().flatten() {
            p.circle_filled(e, st.w * zoom * 0.5, st.color);
        }
    }
}

impl App {
    fn make_shape(&self, a: Pos2, b: Pos2, w: f32, h: f32) -> Ink {
        let b = if self.shape_kind == ShapeKind::Square { let (dx, dy) = ((b.x - a.x) * w, (b.y - a.y) * h); let sd = dx.abs().max(dy.abs()); Pos2::new(a.x + sd * if dx < 0.0 { -1.0 } else { 1.0 } / w, a.y + sd * if dy < 0.0 { -1.0 } else { 1.0 } / h) } else { b };
        let op = (self.shape_opacity * 255.0) as u8;
        let c = self.shape_border;
        let color = Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), op);
        let fill = self.shape_fill.map(|f| Color32::from_rgba_unmultiplied(f.r(), f.g(), f.b(), op));
        let (x0, x1) = (a.x.min(b.x), a.x.max(b.x));
        let (y0, y1) = (a.y.min(b.y), a.y.max(b.y));
        let (cx, cy, rx, ry) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0, (x1 - x0) / 2.0, (y1 - y0) / 2.0);
        let px = |p: Pos2| Pos2::new(p.x * w, p.y * h);
        let un = |p: Pos2| Pos2::new(p.x / w, p.y / h);
        let mut closed_fill = fill;
        let pts: Vec<Pos2> = match self.shape_kind {
            ShapeKind::Triangle => vec![Pos2::new(x0, y1), Pos2::new(cx, y0), Pos2::new(x1, y1), Pos2::new(x0, y1)],
            ShapeKind::Rectangle | ShapeKind::Square => vec![Pos2::new(x0, y0), Pos2::new(x1, y0), Pos2::new(x1, y1), Pos2::new(x0, y1), Pos2::new(x0, y0)],
            ShapeKind::Oval => (0..=48).map(|k| { let t = k as f32 / 48.0 * std::f32::consts::TAU; Pos2::new(cx + rx * t.cos(), cy + ry * t.sin()) }).collect(),
            ShapeKind::Polygon => (0..=5).map(|k| { let t = k as f32 / 5.0 * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2; Pos2::new(cx + rx * t.cos(), cy + ry * t.sin()) }).collect(),
            ShapeKind::Line => { closed_fill = None; vec![a, b] }
            ShapeKind::Arrow => {
                closed_fill = None;
                let (pa, pb) = (px(a), px(b));
                let d = pb - pa;
                let len = d.length().max(1.0);
                let dir = d / len;
                let head = (len * 0.25).clamp(8.0, 28.0);
                let n = Vec2::new(-dir.y, dir.x);
                let l = pb - dir * head + n * head * 0.5;
                let rr = pb - dir * head - n * head * 0.5;
                vec![a, b, un(l), b, un(rr)]
            }
            ShapeKind::Connected => { closed_fill = None; vec![Pos2::new(x0, y1), Pos2::new(cx, y0), Pos2::new(x1, y1), Pos2::new(x0, y1)] }
            ShapeKind::Cloud => {
                closed_fill = None;
                let bumps = 14;
                let perim = [Pos2::new(x0, y0), Pos2::new(x1, y0), Pos2::new(x1, y1), Pos2::new(x0, y1), Pos2::new(x0, y0)];
                let mut v = vec![];
                for e in 0..4 {
                    let (p, q) = (perim[e], perim[e + 1]);
                    let per_edge = bumps / 4 + 1;
                    for k in 0..per_edge * 6 {
                        let t = k as f32 / (per_edge * 6) as f32;
                        let base = Pos2::new(p.x + (q.x - p.x) * t, p.y + (q.y - p.y) * t);
                        let off = ((t * per_edge as f32 * std::f32::consts::PI).sin()).abs() * 0.012;
                        let out = match e { 0 => Vec2::new(0.0, -off), 1 => Vec2::new(off * h / w, 0.0), 2 => Vec2::new(0.0, off), _ => Vec2::new(-off * h / w, 0.0) };
                        v.push(base + out);
                    }
                }
                v.push(v[0]);
                v
            }
        };
        let convex = matches!(self.shape_kind, ShapeKind::Rectangle | ShapeKind::Square | ShapeKind::Triangle | ShapeKind::Oval | ShapeKind::Polygon);
        Ink { color, base: [c.r(), c.g(), c.b()], w: self.shape_w * 1.33, pts, fill: if convex { closed_fill } else { None }, dash: self.shape_dash, hl: false, raw: Vec::new(), smooth: 0.0 }
    }
}

/// Closed convex outline (rectangle, square, oval, triangle, pentagon...) that can take an interior colour.
fn ink_fillable(st: &Ink) -> bool {
    if st.hl || !st.raw.is_empty() || st.pts.len() < 4 { return false; }
    let (f, l) = (st.pts[0], st.pts[st.pts.len() - 1]);
    if (f - l).length() > 1e-4 { return false; }
    let n = st.pts.len() - 1;
    let mut sign = 0.0f32;
    for i in 0..n {
        let (a, b, c) = (st.pts[i], st.pts[(i + 1) % n], st.pts[(i + 2) % n]);
        let cr = (b.x - a.x) * (c.y - b.y) - (b.y - a.y) * (c.x - b.x);
        if cr.abs() < 1e-9 { continue; }
        if sign == 0.0 { sign = cr.signum(); } else if cr.signum() != sign { return false; }
    }
    sign != 0.0
}

fn point_in_poly(p: Pos2, v: &[Pos2]) -> bool {
    let mut inside = false;
    let mut j = v.len() - 1;
    for i in 0..v.len() {
        if (v[i].y > p.y) != (v[j].y > p.y) && p.x < (v[j].x - v[i].x) * (p.y - v[i].y) / (v[j].y - v[i].y) + v[i].x {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn handle_pts(bb: Rect) -> ([Pos2; 4], Pos2, Pos2) {
    ([bb.left_top(), bb.right_top(), bb.right_bottom(), bb.left_bottom()], Pos2::new(bb.center().x, bb.min.y - 26.0), Pos2::new(bb.center().x, bb.max.y + 26.0))
}

fn draw_handles(p: &egui::Painter, bb: Rect) {
    let (cs, rp, mp) = handle_pts(bb);
    let st = Stroke::new(1.5_f32, accent());
    p.line_segment([Pos2::new(bb.center().x, bb.min.y), rp], st);
    for c in cs {
        let hr = Rect::from_center_size(c, Vec2::splat(10.0));
        p.rect_filled(hr, Rounding::same(2.0), Color32::WHITE);
        p.rect_stroke(hr, Rounding::same(2.0), st);
    }
    p.circle_filled(rp, 7.0, Color32::WHITE);
    p.circle_stroke(rp, 7.0, st);
    p.add(egui::Shape::line(egui::epaint::PathShape::line(vec![rp + Vec2::new(-3.0, -1.5), rp + Vec2::new(0.0, -4.0), rp + Vec2::new(3.0, -1.5)], st).points, Stroke::new(1.3_f32, accent())));
    p.circle_filled(mp, 9.0, accent());
    for (dx, dy) in [(1.0f32, 0.0f32), (0.0, 1.0)] {
        p.line_segment([mp + Vec2::new(-dx * 5.5, -dy * 5.5), mp + Vec2::new(dx * 5.5, dy * 5.5)], Stroke::new(1.4_f32, on_acc()));
    }
}

/// Fonts the app's own text is drawn with, in order. Segoe UI first: it is the Windows UI face and it carries
/// Arabic glyphs, so Arabic labels and the Arabic presentation forms the shaper produces come from the same
/// font as the rest of the interface. The rest only fill in glyphs it lacks, and egui's own faces stay behind
/// them exactly as they were; Noto Naskh is appended last of all so Arabic always has a font.
const UI_FONTS: [&str; 4] = ["segoeui.ttf", "SegoeUIVariable.ttf", "arial.ttf", "tahoma.ttf"];

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    // the Windows faces go in front of egui's built-in ones, in order
    let mut front: Vec<String> = Vec::new();
    for (i, f) in UI_FONTS.iter().enumerate() {
        if let Ok(bytes) = std::fs::read(format!("{windir}\\Fonts\\{f}")) {
            let name = format!("sys{i}");
            fonts.font_data.insert(name.clone(), egui::FontData::from_owned(bytes));
            front.push(name);
        }
    }
    // symbols and emoji the UI font leaves out (arrows, shapes, emoji outlines)
    for (key, f) in [("segsym", "seguisym.ttf"), ("segemj", "seguiemj.ttf")] {
        if let Ok(bytes) = std::fs::read(format!("{windir}\\Fonts\\{f}")) {
            fonts.font_data.insert(key.to_string(), egui::FontData::from_owned(bytes));
            front.push(key.to_string());
        }
    }
    for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        let mut chain = front.clone();
        chain.extend(fonts.families.get(&fam).cloned().unwrap_or_default());
        fonts.families.insert(fam, chain);
    }
    let chain = fonts.families.get(&egui::FontFamily::Proportional).cloned().unwrap_or_default();
    let cands: [(&str, &str, &str); 10] = [
        ("Segoe UI Variable", "SegoeUIVariable.ttf", ""),
        ("Segoe UI", "segoeui.ttf", ""),
        ("Arial", "arial.ttf", ""),
        ("Tahoma", "tahoma.ttf", ""),
        ("Verdana", "verdana.ttf", ""),
        ("Times New Roman", "times.ttf", ""),
        ("Georgia", "georgia.ttf", ""),
        ("Courier New", "cour.ttf", ""),
        ("Comic Sans", "comic.ttf", ""),
        ("DejaVu Serif", "", "/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf"),
    ];
    let mut avail: Vec<(String, String)> = vec![("Default".to_string(), String::new())];
    for (k, (label, file, abs)) in cands.iter().enumerate() {
        let path = if abs.is_empty() { format!("{windir}\\Fonts\\{file}") } else { abs.to_string() };
        if let Ok(bytes) = std::fs::read(&path) {
            let dname = format!("nf{k}");
            fonts.font_data.insert(dname.clone(), egui::FontData::from_owned(bytes));
            let mut c = vec![dname.clone()];
            c.extend(chain.iter().cloned());
            fonts.families.insert(egui::FontFamily::Name(dname.clone().into()), c);
            avail.push((label.to_string(), dname));
        }
    }
    // Segoe Fluent Icons (Win11) or Segoe MDL2 Assets (Win10), loaded at runtime, never embedded.
    for f in ["SegoeIcons.ttf", "segmdl2.ttf"] {
        if let Ok(bytes) = std::fs::read(format!("{windir}\\Fonts\\{f}")) {
            fonts.font_data.insert("segicons".to_string(), egui::FontData::from_owned(bytes));
            fonts.families.insert(egui::FontFamily::Name("segicons".into()), vec!["segicons".to_string()]);
            SEGI.with(|s| s.set(true));
            break;
        }
    }
    // Arabic-capable font (Noto Naskh, OFL): last resort in every chain so Arabic letters always render.
    fonts.font_data.insert("arnaskh".to_string(), egui::FontData::from_static(NASKH));
    for (_, chain) in fonts.families.iter_mut() {
        if !chain.iter().any(|c| c == "arnaskh") {
            chain.push("arnaskh".to_string());
        }
    }
    FAMS.with(|f| *f.borrow_mut() = avail);
    ctx.set_fonts(fonts);
}

fn main() -> eframe::Result<()> {
    // Windows' own dialogs follow the thread's UI language; set it before anything opens one.
    print::set_ui_language();
    tlog_init();
    undo_cleanup_stale();
    // a windowed app has no console: keep a crash note next to the settings so a crash can be diagnosed
    std::panic::set_hook(Box::new(|info| {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(app_dir().join("crash.log")) {
            let _ = writeln!(f, "{info}");
        }
    }));
    let icon = image::load_from_memory(include_bytes!("../ui/img/app_128.png")).ok().map(|i| {
        let r = i.to_rgba8();
        egui::IconData { width: r.width(), height: r.height(), rgba: r.into_raw() }
    });
    let mut vb = egui::ViewportBuilder::default().with_inner_size([1280.0, 720.0]).with_min_inner_size([700.0, 400.0]).with_decorations(false).with_title("ypdf");
    if let Some(i) = icon {
        vb = vb.with_icon(i);
    }
    let opts = eframe::NativeOptions { viewport: vb, ..Default::default() };
    let r = eframe::run_native(
        "ypdf",
        opts,
        Box::new(|cc| {
            setup_fonts(&cc.egui_ctx);
            apply_theme(&cc.egui_ctx);
            { let mut st = (*cc.egui_ctx.style()).clone(); st.spacing.item_spacing = Vec2::new(8.0, 8.0); st.spacing.button_padding = Vec2::new(12.0, 5.0); st.spacing.slider_width = 160.0; st.spacing.interact_size.y = 32.0; st.spacing.combo_height = 320.0; st.interaction.selectable_labels = false; cc.egui_ctx.set_style(st); }
            let pdf_lib = pdfium();
            let (open_tx, open_rx) = mpsc::channel();
            let (queue, inflight, results) = match &pdf_lib { Ok(p) => { let (a, f, b) = spawn_worker(p, cc.egui_ctx.clone()); (Some(a), Some(f), Some(b)) } Err(_) => (None, None, None) };
            let mut app = App {
                pdfium: pdf_lib,
                docs: vec![],
                active: None,
                zoom: 1.0,
                last_zoom: -10.0,
                settings_open: false,
                tex: HashMap::new(),
                queue,
                inflight,
                results,
                wanted: vec![],
                open_q: std::collections::VecDeque::new(),
                open_busy: false,
                open_tx: open_tx.clone(),
                open_rx,
                thumbs: HashMap::new(),
                tool: Tool::Select,
                popup: false,
                popup_pinned: false,
                er_snap: false,
                er_part: false,
                er_size: 10.0,
                hl_color: Color32::from_rgb(255, 247, 140),
                hl_w: 10.0,
                hl_w_touched: false,
                emoji_on: true,
                def_notify: false,
                scroll_cont: false,
                keep_tool: false,
                tool_sticky: false,
                annot_hidden: false,
                annot_open: true,
                align_auto: true,
                snap_off: Vec2::ZERO,
                info_extra: vec![],
                doc_dirs: vec![],
                doc_zooms: vec![],
                view_zoom: 0,
                always_scale: false,
                res_mode: 0,
                res_txt: "96".into(),
                res_dpi: 96.0,
                view_two: false,
                cover_pg: false,
                rc_wait: false,
                rc_clean: std::sync::Arc::new(std::sync::Mutex::new(None)),
                def_dismissed: false,
                def_focus: true,
                def_hint: false,
                emoji_font: None,
                hwnd: 0,
                emoji_rgba: HashMap::new(),
                emoji_tex: HashMap::new(),
                emoji_q: String::new(),
                hl_opacity: 1.0,
                pen_smooth: 0.1,
                hl_smooth: 0.1,
                hl_tex: HashMap::new(),
                save_dlg: None,
                close_dlg: None,
                close_ask: 0,
                home_ctx: None,
                home_ren: None,
                home_info: None,
                after_save: None,
                cpu_pg: HashMap::new(),
                pen_color: Color32::from_rgb(24, 24, 32),
                pen_w: 1.0,
                pen_opacity: 1.0,
                pen_tip: 0,
                note_color: Color32::from_rgb(255, 238, 120),
                recents: load_recents(),
                home_tab: 0,
                home_old_first: false,
                home_list: false,
                home_search: false,
                home_q: String::new(),
                page_edit: None,
                page_focus: false,
                set_tab: 0,
                set_opts: [false, false, true, false, true],
                print_annots: false,
                print_ui: 0,
                print_keep: None,
                set_tog: [true, false, true],
                author: String::new(),
                covers: HashMap::new(),
                shape_kind: ShapeKind::Rectangle,
                shape_border: Color32::from_rgb(24, 24, 32),
                shape_fill: None,
                shape_w: 3.0,
                shape_opacity: 1.0,
                shape_dash: 0,
                sticker_sel: 0,
                text_color: Color32::from_rgb(24, 24, 32),
                text_size: 18.0,
                text_fam: 0,
                text_border: None,
                text_bg: None,
                text_bw: 1.0,
                text_opacity: 1.0,
                text_dash: 0,
                tb_edit: None,
                tb_focus: false,
                tb_caret: 0,
                tb_scr: None,
                stamp_sel: 0,
                meas_drag: None,
                meas_unit: 0,
                meas_color: Color32::from_rgb(235, 90, 40),
                mark_col: Color32::from_rgb(220, 40, 40),
                meas_fill: None,
                meas_w: 1.5,
                meas_opacity: 1.0,
                meas_dash: 0,
                meas_ls: 6,
                meas_le: 6,
                meas_loaded: None,
                sigs: load_sigs(),
                sig_sel: 0,
                sig_dlg: false,
                sig_tab: 0,
                sig_draw: vec![],
                sig_col: Color32::from_rgb(24, 40, 140),
                sig_wpx: 2.5,
                sig_text: String::new(),
                sig_font: 0,
                sig_fonts: None,
                sig_prev: None,
                sig_key: String::new(),
                sig_img: None,
                sig_msg: String::new(),
                sign_color: Color32::from_rgb(24, 40, 140),
                shape_drag: None,
                editing: None,
                status: String::new(),
                copy_toast_t: None,
                outline_sel: None,
                side: Side::Thumbs,
                organizer: false,
                org_plan: vec![],
                org_plan_uid: 0,
                org_st_undo: vec![],
                org_st_redo: vec![],
                org_ext: vec![],
                org_ext_thumbs: HashMap::new(),
                org_ins_rx: None,
                org_stash: HashMap::new(),
                org_base: (Vec::new(), Vec::new(), 0),
                thumb_focus: 0,
                org_cancel_ask: false,
                org_ins_dlg: None,
                org_dlg_rx: None,
                org_ins_opts: None,
                org_sel: vec![],
                search_q: String::new(),
                bm_q: String::new(),
                bm_base: vec![],
                bm_sel: None,
                bm_pins: vec![],
                cm_q: String::new(),
                search_hits: vec![],
                tsel: None,
                search_doc: None,
                search_job: None,
                search_msg: String::new(),
                bm: vec![],
                bm_doc: None,
                note_anchor: Pos2::new(300.0, 200.0),
                menu_note: None,
                menu_sub: 0,
                menu_rect: Rect::NOTHING,
                menu_anchor: Rect::NOTHING,
                sel_ink: None,
                sel_stk: None,
                sel_ex: None,
                mv: None,
                hd: None,
                sel_bb: Rect::NOTHING,
                nudge: Vec2::ZERO,
                stk_rect: Rect::NOTHING,
                ink_rect: Rect::NOTHING,
                ink_menu_rect: Rect::NOTHING,
                ink_sub: 0,
                drawing: None,
                hl_cache: HashMap::new(),
                cm_filter: 0,
                hl_txt: HashMap::new(),
                reveal: None,
                error: None,
                maximized: false,
            };
            load_settings();
            apply_theme(&cc.egui_ctx);
            app.apply_saved();
            defapp::check_async(&cc.egui_ctx);
            if let Some(a) = std::env::args_os().nth(1) {
                app.open(PathBuf::from(a));
            }
            Ok(Box::new(app))
        }),
    );
    if let Err(e) = &r {
        startup_failed(&format!("ypdf could not start its window.\n\nThis usually means the graphics driver does not provide OpenGL 2.0 or newer (common in remote desktop sessions, virtual machines and old drivers). Updating the graphics driver usually fixes it.\n\nDetails: {e}"));
    }
    r
}

#[cfg(windows)]
mod win_round {
    use std::ffi::c_void;
    #[link(name = "dwmapi")]
    extern "system" {
        pub fn DwmSetWindowAttribute(hwnd: *mut c_void, attr: u32, val: *const c_void, size: u32) -> i32;
    }
    #[link(name = "user32")]
    extern "system" {
        pub fn FindWindowW(class: *const u16, title: *const u16) -> *mut c_void;
    }
}

/// Asks Windows 11 to round the window corners. On older Windows the call fails and nothing changes.
fn round_corners_once() {
    #[cfg(windows)]
    {
        use std::sync::atomic::AtomicU32;
        static TRIES: AtomicU32 = AtomicU32::new(0);
        if TRIES.load(Ordering::Relaxed) >= 30 {
            return;
        }
        TRIES.fetch_add(1, Ordering::Relaxed);
        let title: Vec<u16> = "ypdf\0".encode_utf16().collect();
        unsafe {
            let h = win_round::FindWindowW(std::ptr::null(), title.as_ptr());
            if !h.is_null() {
                let pref: u32 = 2; // DWMWCP_ROUND
                let _ = win_round::DwmSetWindowAttribute(h, 33, &pref as *const u32 as *const std::ffi::c_void, 4);
                TRIES.store(30, Ordering::Relaxed);
            }
        }
    }
}

fn stamp_size(w: f32, idx: usize) -> Vec2 {
    if idx == 6 || idx == 7 { Vec2::splat(w * 0.09) } else { Vec2::new(w * 0.28, w * 0.095) }
}

fn stamp_col(idx: usize) -> Color32 {
    match idx {
        0 | 6 => Color32::from_rgb(30, 150, 70),
        1 | 7 => Color32::from_rgb(205, 45, 45),
        2 => Color32::from_rgb(90, 104, 140),
        3 => Color32::from_rgb(165, 30, 30),
        4 => Color32::from_rgb(40, 100, 210),
        5 => Color32::from_rgb(230, 125, 20),
        _ => Color32::from_rgb(60, 80, 150),
    }
}

fn stamp_label(idx: usize) -> &'static str {
    ["APPROVED", "REJECTED", "DRAFT", "CONFIDENTIAL", "REVIEWED", "IMPORTANT", "", "", ""][idx.min(8)]
}

const TB_PAD: f32 = 3.0; // text-box padding, in points

fn text_galley(ctx: &egui::Context, ex: &Extra, kf: f32, max_w_pt: f32) -> std::sync::Arc<egui::Galley> {
    let shown = AR_FACE.with(|f| wrapped_lines(ex, max_w_pt, f.as_ref()).iter().map(|w| wline_disp(ex, w)).collect::<Vec<_>>().join("\n"));
    let fid = text_fid((ex.size * kf).max(4.0), ex.fam);
    let col = Color32::from_rgba_unmultiplied(ex.color.r(), ex.color.g(), ex.color.b(), ex.alpha);
    ctx.fonts(|f| f.layout(shown, fid, col, f32::INFINITY))
}

/// Paints a Text box (background, border, shaped text) and returns its outer rect.
fn draw_text_extra(p: &egui::Painter, ctx: &egui::Context, p0: Pos2, ex: &Extra, kf: f32, max_w_pt: f32) -> Rect {
    let g = text_galley(ctx, ex, kf, max_w_pt);
    let pad = TB_PAD * kf;
    let boxr = Rect::from_min_size(p0 - Vec2::splat(pad), g.size() + Vec2::splat(pad * 2.0));
    if let Some(bg) = ex.bg {
        p.rect_filled(boxr, Rounding::same(3.0), Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), ex.alpha));
    }
    if let Some(bd) = ex.border {
        let col = Color32::from_rgba_unmultiplied(bd.r(), bd.g(), bd.b(), ex.alpha);
        let st = Stroke::new((ex.bw * kf).max(0.5), col);
        match ex.dash {
            1 => dashed_rect(p, boxr, st, 7.0, 5.0),
            2 => dashed_rect(p, boxr, st, 2.0, 3.5),
            _ => { p.rect_stroke(boxr, Rounding::same(3.0), st); }
        }
    }
    p.galley(p0, g, ex.color);
    boxr
}

fn dashed_rect(p: &egui::Painter, r: Rect, st: Stroke, on: f32, off: f32) {
    for (a, b) in [(r.left_top(), r.right_top()), (r.right_top(), r.right_bottom()), (r.right_bottom(), r.left_bottom()), (r.left_bottom(), r.left_top())] {
        let d = b - a;
        let len = d.length();
        if len < 1.0 {
            continue;
        }
        let dir = d / len;
        let mut t = 0.0;
        while t < len {
            let t2 = (t + on).min(len);
            p.line_segment([a + dir * t, a + dir * t2], st);
            t = t2 + off;
        }
    }
}

fn draw_stamp(p: &egui::Painter, r: Rect, idx: usize, date: &str) {
    let col = stamp_col(idx);
    let lw = (r.height() * 0.07).clamp(1.2, 4.0);
    if idx == 6 || idx == 7 {
        let c = r.center();
        let rad = r.width().min(r.height()) * 0.48;
        p.circle_stroke(c, rad, Stroke::new(lw, col));
        let k = rad * 0.45;
        if idx == 6 {
            p.add(egui::Shape::line(vec![c + Vec2::new(-k, 0.0), c + Vec2::new(-k * 0.3, k * 0.75), c + Vec2::new(k, -k * 0.7)], Stroke::new(lw * 1.4, col)));
        } else {
            p.line_segment([c + Vec2::new(-k, -k), c + Vec2::new(k, k)], Stroke::new(lw * 1.4, col));
            p.line_segment([c + Vec2::new(-k, k), c + Vec2::new(k, -k)], Stroke::new(lw * 1.4, col));
        }
        return;
    }
    p.rect_stroke(r, Rounding::same(r.height() * 0.15), Stroke::new(lw, col));
    p.rect_stroke(r.shrink(lw * 1.6), Rounding::same(r.height() * 0.1), Stroke::new(lw * 0.5, col));
    let label = if idx == 8 { if date.is_empty() { "DATE" } else { date } } else { stamp_label(idx) };
    let fs = if idx == 8 { r.height() * 0.42 } else { (r.height() * 0.42).min(r.width() / (label.len() as f32 * 0.78)) };
    p.text(r.center(), Align2::CENTER_CENTER, label, FontId::proportional(fs), col);
}

/// Byte index of the `ci`-th char of s (s.len() when past the end).
fn byte_of(s: &str, ci: usize) -> usize {
    s.char_indices().nth(ci).map(|(b, _)| b).unwrap_or(s.len())
}

fn insert_at(text: &mut String, ci: usize, s: &str) {
    let b = byte_of(text, ci);
    text.insert_str(b, s);
}

fn remove_at(text: &mut String, ci: usize) {
    let b = byte_of(text, ci);
    let e = byte_of(text, ci + 1);
    if b < e {
        text.replace_range(b..e, "");
    }
}

/// (line, column in chars) of a caret given as a char index.
fn line_col_of(text: &str, caret: usize) -> (usize, usize) {
    let mut line = 0usize;
    let mut col = 0usize;
    for (i, c) in text.chars().enumerate() {
        if i >= caret {
            break;
        }
        if c == '\n' {
            line += 1;
            col = 0;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// Caret char index of (line, column in chars); an oversized column stops at the line end.
fn caret_of_line_col(text: &str, line: usize, col: usize) -> usize {
    let mut l = 0usize;
    let mut start = 0usize;
    for (i, c) in text.chars().enumerate() {
        if l == line {
            break;
        }
        if c == '\n' {
            l += 1;
            start = i + 1;
        }
    }
    let mut n = 0usize;
    let mut idx = start;
    for c in text.chars().skip(start) {
        if c == '\n' || n >= col {
            break;
        }
        n += 1;
        idx += 1;
    }
    idx
}

/// One display row of a text extra after word wrap: a segment of one logical line.
#[derive(Clone)]
struct WrLine {
    log_line: usize,
    start: usize, // char offset of the segment inside its logical line
    len: usize,
}

thread_local! {
    static AR_FACE: Option<rustybuzz::Face<'static>> = rustybuzz::Face::from_slice(NASKH, 0);
}

/// Width estimate in points, good enough to pick wrap points (identical on screen and in the PDF).
struct PathB {
    out: String,
    sc: f32,
    ox: f32,
    oy: f32,
    cx: f32,
    cy: f32,
}
impl PathB {
    fn p(&self, x: f32, y: f32) -> (f32, f32) {
        (self.ox + x * self.sc, self.oy + y * self.sc)
    }
}
impl rustybuzz::ttf_parser::OutlineBuilder for PathB {
    fn move_to(&mut self, x: f32, y: f32) {
        let (a, b) = self.p(x, y);
        self.out.push_str(&format!("{} {} m ", pdfinc::num(a as f64), pdfinc::num(b as f64)));
        self.cx = a;
        self.cy = b;
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let (a, b) = self.p(x, y);
        self.out.push_str(&format!("{} {} l ", pdfinc::num(a as f64), pdfinc::num(b as f64)));
        self.cx = a;
        self.cy = b;
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (qx, qy) = self.p(x1, y1);
        let (ex, ey) = self.p(x, y);
        let (c1x, c1y) = (self.cx + 2.0 / 3.0 * (qx - self.cx), self.cy + 2.0 / 3.0 * (qy - self.cy));
        let (c2x, c2y) = (ex + 2.0 / 3.0 * (qx - ex), ey + 2.0 / 3.0 * (qy - ey));
        self.out.push_str(&format!("{} {} {} {} {} {} c ", pdfinc::num(c1x as f64), pdfinc::num(c1y as f64), pdfinc::num(c2x as f64), pdfinc::num(c2y as f64), pdfinc::num(ex as f64), pdfinc::num(ey as f64)));
        self.cx = ex;
        self.cy = ey;
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (a1, b1) = self.p(x1, y1);
        let (a2, b2) = self.p(x2, y2);
        let (a, b) = self.p(x, y);
        self.out.push_str(&format!("{} {} {} {} {} {} c ", pdfinc::num(a1 as f64), pdfinc::num(b1 as f64), pdfinc::num(a2 as f64), pdfinc::num(b2 as f64), pdfinc::num(a as f64), pdfinc::num(b as f64)));
        self.cx = a;
        self.cy = b;
    }
    fn close(&mut self) {
        self.out.push_str("h ");
    }
}

/// Glyph outlines of a text box (Arabic with Noto Naskh, Latin and digits with the UI font) as PDF path operators.
/// Each line is split into BiDi runs; every run is shaped with the font that covers it, so mixed text keeps all glyphs.
/// Origin is the top-left corner of the box, y grows upwards (so lines have negative y).
fn ar_outline(text: &str, size: f32, maxw: f32) -> Option<String> {
    let fonts = egui::FontDefinitions::default();
    let lat_bytes: Vec<u8> = fonts.font_data.get("Ubuntu-Light").or_else(|| fonts.font_data.values().next())?.font.to_vec();
    let lat = rustybuzz::Face::from_slice(&lat_bytes, 0)?;
    let ar = rustybuzz::Face::from_slice(NASKH, 0)?;
    let mut all = String::new();
    let mut li = 0usize;
    for log in text.split('\n') {
        for (ws, wl) in wrap_segments(log, size, maxw, Some(&ar)) {
            let line: String = log.chars().skip(ws).take(wl).collect();
            let base_rtl = arabic::has_arabic(&line);
            let info = unicode_bidi::BidiInfo::new(&line, if base_rtl { Some(unicode_bidi::Level::rtl()) } else { Some(unicode_bidi::Level::ltr()) });
            let base_y = -(size * (li as f32 + 0.85)) - 3.0;
            // shape every run first, to know the line width for right alignment
            struct G { gid: u16, face_ar: bool, x: f32, y: f32 }
            let mut glyphs: Vec<G> = vec![];
            let mut x = 0.0f32;
            for para in &info.paragraphs {
                let (levels, runs) = info.visual_runs(para, para.range.clone());
                for run in runs {
                    let slice = &line[run.clone()];
                    if slice.is_empty() { continue; }
                    let rtl = levels[run.start].is_rtl();
                    let use_ar = arabic::has_arabic(slice);
                    let face = if use_ar { &ar } else { &lat };
                    let sc = size / face.units_per_em().max(1) as f32;
                    let mut b = rustybuzz::UnicodeBuffer::new();
                    b.push_str(slice);
                    b.set_direction(if rtl { rustybuzz::Direction::RightToLeft } else { rustybuzz::Direction::LeftToRight });
                    let out = rustybuzz::shape(face, &[], b);
                    for (g, p) in out.glyph_infos().iter().zip(out.glyph_positions().iter()) {
                        glyphs.push(G { gid: g.glyph_id as u16, face_ar: use_ar, x: x + p.x_offset as f32 * sc, y: p.y_offset as f32 * sc });
                        x += p.x_advance as f32 * sc;
                    }
                }
            }
            let shift = if base_rtl { (maxw - x).max(0.0) } else { 0.0 } + 3.0;
            for g in &glyphs {
                let face = if g.face_ar { &ar } else { &lat };
                let sc = size / face.units_per_em().max(1) as f32;
                let mut pb = PathB { out: String::new(), sc, ox: shift + g.x, oy: base_y + g.y, cx: 0.0, cy: 0.0 };
                let _ = face.outline_glyph(rustybuzz::ttf_parser::GlyphId(g.gid), &mut pb);
                if !pb.out.is_empty() {
                    all.push_str(&pb.out);
                    all.push_str("f\n");
                }
            }
            li += 1;
        }
    }
    Some(all)
}

/// Normalized displayed position (x right, y down, 0..1) of a default-user-space point, honouring /Rotate and the crop box.
/// Page index and page-relative height of a destination, when the file gives one.
fn dest_frac(pdf: &PdfDocument<'static>, dest: &PdfDestination) -> Option<(usize, Option<f32>)> {
    let page = dest.page_index().ok()? as usize;
    let h = pdf.pages().get(page as i32).map(|p| p.height().value.max(1.0)).unwrap_or(842.0);
    let frac = |top: PdfPoints| (1.0 - top.value / h).clamp(0.0, 1.0);
    let y = match dest.view_settings().ok()? {
        PdfDestinationViewSettings::SpecificCoordinatesAndZoom(_, Some(top), _) => Some(frac(top)),
        PdfDestinationViewSettings::FitPageHorizontallyToWindow(Some(top)) => Some(frac(top)),
        _ => None,
    };
    Some((page, y))
}

/// Where a link annotation points: inside the file, or a web/mail address.
fn link_target(pdf: &PdfDocument<'static>, link: &PdfLink) -> Option<LinkTarget> {
    if let Some(dst) = link.destination() {
        if let Some((p, y)) = dest_frac(pdf, &dst) {
            return Some(LinkTarget::Page(p, y));
        }
    }
    let act = link.action()?;
    if let Some(u) = act.as_uri_action() {
        if let Ok(s) = u.uri() {
            if !s.trim().is_empty() {
                return Some(LinkTarget::Uri(s));
            }
        }
    }
    if let Some(ld) = act.as_local_destination_action() {
        if let Ok(dst) = ld.destination() {
            if let Some((p, y)) = dest_frac(pdf, &dst) {
                return Some(LinkTarget::Page(p, y));
            }
        }
    }
    None
}

/// Hands a web or mail address to the system. Only these schemes are passed on.
fn open_url(u: &str) {
    let u = u.trim();
    let low = u.to_ascii_lowercase();
    if !(low.starts_with("http://") || low.starts_with("https://") || low.starts_with("mailto:")) {
        return;
    }
    // The address goes to the system as ONE argument and never through cmd.exe: its & | ^ % would run whatever a
    // link inside a PDF puts after the address (https://x.com/&calc.exe).
    if u.len() > 2048 || u.chars().any(|c| c.is_control() || c == '"') {
        return;
    }
    let u = u.replace(' ', "%20");
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", u.as_str()]).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(&u).spawn();
    }
}

fn user_to_norm(page: &PdfPage) -> impl Fn(f32, f32) -> (f32, f32) {
    let (pw, ph) = (page.width().value.max(1.0), page.height().value.max(1.0));
    let rot = page.rotation().map(|r| r.as_degrees() as i32).unwrap_or(0).rem_euclid(360);
    let (bx0, by0) = page.boundaries().bounding().map(|r| (r.bounds.left().value, r.bounds.bottom().value)).unwrap_or((0.0, 0.0));
    let (bwu, bhu) = if rot == 90 || rot == 270 { (ph, pw) } else { (pw, ph) };
    move |ux: f32, uy: f32| {
        let (ax, ay) = (ux - bx0, uy - by0);
        match rot {
            90 => (ay / bhu, ax / bwu),
            180 => (1.0 - ax / bwu, ay / bhu),
            270 => (1.0 - ay / bhu, 1.0 - ax / bwu),
            _ => (ax / bwu, 1.0 - ay / bhu),
        }
    }
}

/// Text-snapped highlight: characters touched by the marker stroke, merged into one rectangle per text line.
/// Returns page-relative (left, right, top, bottom) rectangles, or an empty list when the stroke touches no text.
fn page_boxes(page: &PdfPage) -> Vec<(f32, f32, f32, f32)> {
    // one box per WORD (whitespace separated, same line), so highlights start and end on word edges in LTR and RTL text
    let Ok(text) = page.text() else { return vec![] };
    let to = user_to_norm(page);
    let mut boxes: Vec<(f32, f32, f32, f32)> = vec![];
    let mut cur: Option<(f32, f32, f32, f32)> = None;
    for ch in text.chars().iter() {
        if ch.unicode_char().map_or(true, |c| c.is_whitespace() || c.is_control()) {
            if let Some(w) = cur.take() { boxes.push(w); }
            continue;
        }
        let Ok(b) = ch.loose_bounds() else { continue };
        let (a, c) = (to(b.left().value, b.bottom().value), to(b.right().value, b.top().value));
        let nb = (a.0.min(c.0), a.0.max(c.0), a.1.min(c.1), a.1.max(c.1));
        match cur.as_mut() {
            Some(w) => {
                let h = (w.3 - w.2).max(nb.3 - nb.2);
                let same_line = ((nb.2 + nb.3) / 2.0 - (w.2 + w.3) / 2.0).abs() < h * 0.5;
                let gap = if nb.0 > w.1 { nb.0 - w.1 } else if w.0 > nb.1 { w.0 - nb.1 } else { 0.0 };
                if same_line && gap < h * 1.2 {
                    w.0 = w.0.min(nb.0); w.1 = w.1.max(nb.1); w.2 = w.2.min(nb.2); w.3 = w.3.max(nb.3);
                } else {
                    boxes.push(*w);
                    *w = nb;
                }
            }
            None => cur = Some(nb),
        }
    }
    if let Some(w) = cur { boxes.push(w); }
    boxes
}

/// Merge touching or overlapping single-line highlights that share colour and thickness into one.
fn merge_hl(list: &mut Vec<Ink>) {
    let mut i = 0;
    while i < list.len() {
        let mut merged = false;
        if list[i].hl && list[i].pts.len() == 2 && (list[i].pts[0].y - list[i].pts[1].y).abs() < 0.01 {
            for j in 0..list.len() {
                if j == i { continue; }
                let (a, b) = (&list[i], &list[j]);
                if !(b.hl && b.pts.len() == 2 && (b.pts[0].y - b.pts[1].y).abs() < 0.01) { continue; }
                // same colour, same thickness, and the same text line: the y is page-relative, so a line
                // apart is a few thousandths. The old 0.5 folded the next line's highlight into the one above it.
                if a.color != b.color || a.base != b.base || (a.w - b.w).abs() > 0.01 || (a.pts[0].y - b.pts[0].y).abs() > 0.004 { continue; }
                let (a0, a1) = (a.pts[0].x.min(a.pts[1].x), a.pts[0].x.max(a.pts[1].x));
                let (b0, b1) = (b.pts[0].x.min(b.pts[1].x), b.pts[0].x.max(b.pts[1].x));
                if a0 <= b1 + 1.5 && b0 <= a1 + 1.5 {
                    let (lo, hi, y) = (a0.min(b0), a1.max(b1), a.pts[0].y);
                    list[i].pts = vec![Pos2::new(lo, y), Pos2::new(hi, y)];
                    list[i].raw = list[i].pts.clone();
                    list.remove(j);
                    merged = true;
                    break;
                }
            }
        }
        if !merged { i += 1; }
    }
}

fn snap_highlight(page: &PdfPage, pts: &[Pos2], half_w: f32, half_h: f32) -> Vec<[f64; 4]> {
    snap_boxes(&page_boxes(page), pts, half_w, half_h)
}

fn snap_boxes(boxes: &[(f32, f32, f32, f32)], pts: &[Pos2], half_w: f32, half_h: f32) -> Vec<[f64; 4]> {
    // sample the stroke densely
    let mut samples: Vec<Pos2> = vec![];
    for (k, p) in pts.iter().enumerate() {
        if k > 0 {
            let a = pts[k - 1];
            let n = (((p.x - a.x).abs() / 0.002).max((p.y - a.y).abs() / 0.002)).ceil().max(1.0) as usize;
            for m in 1..n {
                let t = m as f32 / n as f32;
                samples.push(Pos2::new(a.x + (p.x - a.x) * t, a.y + (p.y - a.y) * t));
            }
        }
        samples.push(*p);
    }
    let mut hit: Vec<(f32, f32, f32, f32)> = vec![];
    for b in boxes.iter() {
        let cy = (b.2 + b.3) / 2.0;
        let hh = (b.3 - b.2) * 0.3;
        // the marker has to cover the middle of the glyph box
        if samples.iter().any(|s| s.x >= b.0 - half_w * 0.2 && s.x <= b.1 + half_w * 0.2 && (s.y - cy).abs() <= half_h + hh * 0.0 && s.x + half_w >= b.0) {
            hit.push(*b);
        }
    }
    if hit.is_empty() { return vec![]; }
    // group by line: the vertical centres of a line are within half a line height
    hit.sort_by(|a, b| ((a.2 + a.3) / 2.0).partial_cmp(&((b.2 + b.3) / 2.0)).unwrap_or(std::cmp::Ordering::Equal));
    let mut lines: Vec<(f32, f32, f32, f32)> = vec![];
    for b in hit {
        let cy = (b.2 + b.3) / 2.0;
        match lines.last_mut() {
            Some(l) if (cy - (l.2 + l.3) / 2.0).abs() < (l.3 - l.2).max(b.3 - b.2) * 0.5 => {
                l.0 = l.0.min(b.0);
                l.1 = l.1.max(b.1);
                l.2 = l.2.min(b.2);
                l.3 = l.3.max(b.3);
            }
            _ => lines.push(b),
        }
    }
    lines.into_iter().map(|l| [l.0 as f64, l.1 as f64, l.2 as f64, l.3 as f64]).collect()
}

/// The text a highlight covers, read from the page's text layer in reading order, so the comments
/// panel can show what was marked. Empty when nothing there carries text, as on a scan.
fn hl_text(pt: &PageText, x0: f32, x1: f32, yc: f32, half: f32) -> String {
    let mut lo = usize::MAX;
    let mut hi = 0usize;
    for (i, r) in pt.rects.iter().enumerate() {
        let cx = (r[0] + r[2]) * 0.5;
        let cy = (r[1] + r[3]) * 0.5;
        if cx >= x0 - 0.003 && cx <= x1 + 0.003 && (cy - yc).abs() <= half {
            lo = lo.min(i);
            hi = hi.max(i);
        }
    }
    if lo == usize::MAX {
        String::new()
    } else {
        pt.range(lo, hi)
    }
}

impl App {
    /// The highlights of the open document as comments-panel rows. Each page's text is read once and
    /// kept, so switching the filter only rebuilds a list and never reads the file again.
    fn highlight_rows(&mut self, d: usize, cq: &str) -> Vec<(u8, usize, Option<Color32>, String, Option<usize>, Option<[f32; 4]>)> {
        let uid = self.docs[d].uid;
        let pages: Vec<usize> = self.docs[d].ink.iter().enumerate().filter(|(_, l)| l.iter().any(|x| x.hl)).map(|(p, _)| p).collect();
        let mut out = vec![];
        for pi in pages {
            if !self.hl_txt.contains_key(&(uid, pi)) {
                let pt = self.docs[d].pdf.pages().get(pi as i32).map(|pg| std::rc::Rc::new(page_text_order(&pg))).unwrap_or_default();
                self.hl_txt.insert((uid, pi), pt);
            }
            let pt = self.hl_txt.get(&(uid, pi)).cloned().unwrap_or_default();
            let ph = self.docs[d].sizes.get(pi).map(|s| s.1).unwrap_or(842.0).max(1.0);
            for it in self.docs[d].ink[pi].iter().filter(|x| x.hl) {
                let x0 = it.pts.iter().map(|q| q.x).fold(f32::MAX, f32::min);
                let x1 = it.pts.iter().map(|q| q.x).fold(f32::MIN, f32::max);
                let yc = it.pts.iter().map(|q| q.y).sum::<f32>() / it.pts.len().max(1) as f32;
                let half = (it.w * 0.5 / ph).max(0.004);
                let t = hl_text(&pt, x0, x1, yc, half);
                if cq.is_empty() || t.to_lowercase().contains(cq) {
                    out.push((2, pi, Some(it.color), t, None, Some([x0, (yc - half).clamp(0.0, 1.0), x1, (yc + half).clamp(0.0, 1.0)])));
                }
            }
        }
        out
    }

    fn emoji_px(&mut self, k: usize) -> Option<Arc<Vec<u8>>> {
        if let Some(v) = self.emoji_rgba.get(&k) { return v.clone(); }
        if self.emoji_font.is_none() { self.emoji_font = Some(emoji::load_font().map(Arc::new)); }
        let font = self.emoji_font.clone().flatten();
        let px = font.and_then(|f| emoji::EMOJI.get(k).and_then(|e| emoji::render(&f, e.0, 128))).map(Arc::new);
        self.emoji_rgba.insert(k, px.clone());
        px
    }

    fn emoji_id(&mut self, ctx: &egui::Context, k: usize) -> Option<egui::TextureId> {
        if let Some(t) = self.emoji_tex.get(&k) { return t.as_ref().map(|h| h.id()); }
        let h = self.emoji_px(k).map(|px| ctx.load_texture(format!("emoji{k}"), egui::ColorImage::from_rgba_unmultiplied([128, 128], &px), egui::TextureOptions::LINEAR));
        let id = h.as_ref().map(|h| h.id());
        self.emoji_tex.insert(k, h);
        id
    }

    /// Text pages: the marker follows the characters. Returns (left, right, centre y, height in pt) per line,
    /// page-relative; None on a page without text (scans), where the marker follows the mouse.
    fn snap_live(&mut self, d: usize, pg: usize, pts: &[Pos2], sw: f32) -> Option<Vec<(f32, f32, f32, f32)>> {
        let uid = self.docs[d].uid;
        if !self.hl_cache.contains_key(&(uid, pg)) {
            let b = self.docs[d].pdf.pages().get(pg as i32).map(|p| page_boxes(&p)).unwrap_or_default();
            self.hl_cache.insert((uid, pg), b);
        }
        let boxes = self.hl_cache.get(&(uid, pg))?;
        if boxes.len() < 3 { return None; }
        let (pw, ph) = self.docs[d].sizes[pg];
        let q = snap_boxes(boxes, pts, (sw * 0.75 / 2.0) / pw, (sw * 0.75 / 2.0) / ph);
        let touched = self.hl_w_touched;
        Some(q.into_iter().map(|l| { let lh = (l[3] - l[2]) as f32 * ph; (l[0] as f32, l[1] as f32, ((l[2] + l[3]) / 2.0) as f32, if touched { sw * 0.75 } else { lh * 0.8 }) }).collect())
    }

    /// The in-app annotations as standard PDF annotations. The second value counts objects this version
    /// cannot write yet (stickers and stamps).
    fn build_anns(&self, d: usize) -> (Vec<(usize, Vec<pdfinc::Ann>)>, usize) {
        let doc = &self.docs[d];
        let n = doc.sizes.len();
        let mut out: Vec<(usize, Vec<pdfinc::Ann>)> = vec![];
        let mut skipped = 0usize;
        for p in 0..n {
            let (pw, ph) = (doc.sizes[p].0 as f64, doc.sizes[p].1 as f64);
            let mut v: Vec<pdfinc::Ann> = vec![];
            for pl in doc.stickers.iter().filter(|x| x.page == p) {
                match self.emoji_rgba.get(&pl.idx).cloned().flatten() {
                    Some(px) => v.push(pdfinc::Ann::Emoji { cp: emoji::EMOJI[pl.idx.min(emoji::EMOJI.len() - 1)].0, center: (pl.pos.x as f64, pl.pos.y as f64), w: pw * 0.16 * pl.scale as f64, rot: pl.rot as f64, scale: pl.scale as f64, rgba: px.to_vec() }),
                    None => skipped += 1,
                }
            }
            for m in doc.marks.get(p).map(|x| x.as_slice()).unwrap_or(&[]) {
                if m.quads.is_empty() { continue; }
                let quads: Vec<[f64; 4]> = m.quads.iter().map(|q| [q[0] as f64, q[2] as f64, q[1] as f64, q[3] as f64]).collect();
                if m.kind == 0 {
                    v.push(pdfinc::Ann::Highlight { quads, color: m.base, alpha: 0.35 });
                } else {
                    v.push(pdfinc::Ann::TextMark { kind: m.kind, quads, color: m.base });
                }
            }
            for st in doc.ink.get(p).map(|x| x.as_slice()).unwrap_or(&[]) {
                if st.pts.is_empty() {
                    continue;
                }
                if st.hl {
                    let r = (st.w as f64 * 0.75 / 2.0) / ph;
                    let mut quads = vec![];
                    if let Ok(pg) = doc.pdf.pages().get(p as i32) {
                        for q in snap_highlight(&pg, &st.pts, (st.w * 0.75 / 2.0) / pw as f32, (st.w * 0.75 / 2.0) / ph as f32) {
                            quads.push(q);
                        }
                    }
                    for w in st.pts.windows(2) {
                        if !quads.is_empty() { break; }
                        let (a, b) = (w[0], w[1]);
                        // thickness goes across the stroke: vertical strokes (e.g. on a turned page) get it in x
                        if (b.y - a.y).abs() as f64 * ph > (b.x - a.x).abs() as f64 * pw {
                            let rx = (st.w as f64 * 0.75 / 2.0) / pw;
                            quads.push([a.x.min(b.x) as f64 - rx, a.x.max(b.x) as f64 + rx, a.y.min(b.y) as f64, a.y.max(b.y) as f64]);
                        } else {
                            quads.push([a.x.min(b.x) as f64, a.x.max(b.x) as f64, a.y.min(b.y) as f64 - r, a.y.max(b.y) as f64 + r]);
                        }

                    }
                    if !quads.is_empty() {
                        v.push(pdfinc::Ann::Highlight { quads, color: st.base, alpha: st.color.a() as f64 / 255.0 });
                    }
                } else {
                    let path: Vec<(f64, f64)> = st.pts.iter().map(|q| (q.x as f64, q.y as f64)).collect();
                    let n = st.pts.len();
                    let alpha = st.color.a() as f64 / 255.0;
                    let fillc = st.fill.map(|f| [f.r(), f.g(), f.b()]);
                    if n == 2 && fillc.is_none() && st.dash == 0 {
                        v.push(pdfinc::Ann::Line { a: path[0], b: path[1], color: st.base, alpha, width: st.w as f64 * 0.75, fill: None, dash: 0, ls: 0, le: 0 });
                        continue;
                    }
                    if n == 5 || n == 49 {
                        let (mut x0, mut x1, mut y0, mut y1) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
                        for q in &path { x0 = x0.min(q.0); x1 = x1.max(q.0); y0 = y0.min(q.1); y1 = y1.max(q.1); }
                        let closed = (path[0].0 - path[n - 1].0).abs() < 1e-6 && (path[0].1 - path[n - 1].1).abs() < 1e-6;
                        let (cx, cy, rx, ry) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0, (x1 - x0) / 2.0, (y1 - y0) / 2.0);
                        let is_rect = n == 5 && closed && path[0].1 == path[1].1 && path[1].0 == path[2].0 && path[2].1 == path[3].1 && path[3].0 == path[4].0;
                        let is_oval = n == 49 && closed && rx > 0.0 && ry > 0.0 && path.iter().all(|q| (((q.0 - cx) / rx).powi(2) + ((q.1 - cy) / ry).powi(2) - 1.0).abs() < 0.01);
                        if (is_rect || is_oval) && st.dash == 0 {
                            v.push(pdfinc::Ann::Shape { circle: is_oval, rect: [x0, y0, x1, y1], color: st.base, fill: fillc, alpha, width: st.w as f64 * 0.75 });
                            continue;
                        }
                    }
                    v.push(pdfinc::Ann::Ink { paths: vec![path], color: st.base, alpha: st.color.a() as f64 / 255.0, width: st.w as f64 * 0.75, fill: st.fill.map(|f| [f.r(), f.g(), f.b()]) });
                }
            }
            for nt in doc.notes.iter().filter(|x| x.page == p) {
                v.push(pdfinc::Ann::Note { pos: (nt.pos.x as f64, nt.pos.y as f64), color: [nt.color.r(), nt.color.g(), nt.color.b()], text: nt.text.clone() });
            }
            for e in doc.extras.iter().filter(|x| x.page == p) {
                match e.kind {
                    0 => {
                        let pad = TB_PAD as f64;
                        let (l, t) = (e.pos.x as f64 - pad / pw, e.pos.y as f64 - pad / ph);
                        let (bw, bh) = if e.b.x > 0.0005 && e.b.y > 0.0005 { (e.b.x as f64, e.b.y as f64) } else {
                            let lines = e.text.lines().count().max(1) as f64;
                            let longest = e.text.lines().map(|x| x.chars().count()).max().unwrap_or(1).max(1) as f64;
                            ((longest * e.size as f64 * 0.6 + 2.0 * pad) / pw, (lines * e.size as f64 * 1.3 + 2.0 * pad) / ph)
                        };
                        let outline = if arabic::has_arabic(&e.text) { ar_outline(&e.text, e.size, (bw * pw - 2.0 * pad).max(40.0) as f32) } else { None };
                        v.push(pdfinc::Ann::FreeText { rect: [l, t, l + bw, t + bh], text: e.text.clone(), color: [e.color.r(), e.color.g(), e.color.b()], size: e.size as f64, outline });
                    }
                    1 => {
                        let (mc, mw) = if e.bw <= 0.0 { (Color32::from_rgb(235, 90, 40), 1.5) } else { (e.color, e.bw) };
                        v.push(pdfinc::Ann::Line { a: (e.pos.x as f64, e.pos.y as f64), b: (e.b.x as f64, e.b.y as f64), color: [mc.r(), mc.g(), mc.b()], alpha: if e.bw <= 0.0 { 1.0 } else { e.alpha as f64 / 255.0 }, width: mw as f64, fill: e.bg.map(|f| [f.r(), f.g(), f.b()]), dash: e.dash, ls: if e.bw <= 0.0 { 6 } else { e.ls }, le: if e.bw <= 0.0 { 6 } else { e.le } });
                    }
                    2 => {
                        let sc = if e.size > 0.0 { e.size } else { 1.0 };
                        let sz = stamp_size(pw as f32, e.idx) * sc;
                        let names = ["Approved", "NotApproved", "Draft", "Confidential", "Reviewed", "Important", "Approved", "NotApproved", "Date"];
                        let (kind, label) = match e.idx { 6 => (1u8, String::new()), 7 => (2u8, String::new()), 8 => (0u8, e.text.clone()), i => (0u8, stamp_label(i).to_string()) };
                        let col = stamp_col(e.idx);
                        v.push(pdfinc::Ann::Stamp { idx: e.idx, center: (e.pos.x as f64, e.pos.y as f64), w: sz.x as f64, h: sz.y as f64, kind, label, name: names[e.idx.min(8)].to_string(), color: [col.r(), col.g(), col.b()] });
                    }
                    _ => skipped += 1,
                }
            }
            if !v.is_empty() {
                out.push((p, v));
            }
        }
        (out, skipped)
    }

    /// Standard-annotation save as an incremental update appended to the file. `target` None = into the file itself,
    /// Some(path) = a new file (the original is not touched). With page-organizer changes the file is rewritten:
    /// the new file is built and checked first, the original is copied to a backup, and only then replaced.
    /// Returns true when the document is saved.
    fn save_std(&mut self, d: usize, target: Option<PathBuf>) -> bool {
        if self.docs[d].pend {
            // the file to write is chosen: only now the pending page changes are applied (to the open copy)
            if let Err(e) = self.org_apply_pending(d) {
                self.status = format!("Page edit failed: {e}");
                return false;
            }
        }
        for k in self.docs[d].stickers.iter().map(|p| p.idx).collect::<Vec<_>>() { let _ = self.emoji_px(k); }
        pdfinc::set_author(&self.author);
        let (anns, skipped) = self.build_anns(d);
        let path = self.docs[d].path.clone();
        let rewrite = self.docs[d].org_ops != self.docs[d].org_written;
        let info = self.docs[d].info.clone();
        let want_pages = self.docs[d].sizes.len();
        let pdfium = self.pdfium.clone();
        // a damaged file must never take the window down with it (and the marks that are not saved yet): a panic in
        // the reader or the writer comes back as an ordinary save error
        let res: Result<(PathBuf, usize), String> = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(PathBuf, usize), String> {
            let base = if rewrite {
                self.docs[d].pdf.save_to_bytes().map_err(|e| format!("page rewrite failed: {e:?}"))?
            } else {
                std::fs::read(&path).map_err(|e| format!("read failed: {e}"))?
            };
            let pdf = pdfinc::Pdf::open(base)?;
            if pdf.pages().len() != want_pages {
                return Err(if rewrite { "the rewritten file has a different page count".into() } else { "the page structure of the file changed (reopen it)".into() });
            }
            let mut bytes = pdfinc::apply(&pdf, &anns, true)?;
            if let Some(v) = &info {
                let p2 = pdfinc::Pdf::open(bytes)?;
                bytes = pdfinc::apply_info(&p2, v)?;
            }
            // check the result before anything on disk is touched
            let chk = pdfinc::Pdf::open(bytes.clone())?;
            if chk.pages().len() != want_pages {
                return Err("check failed: the page count of the new file is wrong".into());
            }
            if rewrite {
                if let Ok(p) = &pdfium {
                    match p.load_pdf_from_byte_vec(bytes.clone(), None) {
                        Ok(doc) if doc.pages().len() as usize == want_pages => {}
                        _ => return Err("check failed: the new file does not reopen correctly".into()),
                    }
                }
            }
            let out = target.clone().unwrap_or_else(|| path.clone());
            // written next to the target and moved over it in one step, so a failure never leaves a half-written original
            let tmp = out.with_extension("pdf.tmp");
            let wr = (|| -> std::io::Result<()> {
                use std::io::Write;
                let mut f = std::fs::File::create(&tmp)?;
                f.write_all(&bytes)?;
                f.sync_all()?;
                Ok(())
            })();
            if let Err(e) = wr { let _ = std::fs::remove_file(&tmp); return Err(format!("write failed: {e}")); }
            if let Err(e) = std::fs::rename(&tmp, &out) { let _ = std::fs::remove_file(&tmp); return Err(format!("replace failed: {e}")); }
            Ok((out, bytes.len()))
        })).unwrap_or_else(|_| Err("internal error while saving".to_string()));
        let ok = res.is_ok();
        if ok {
            if rewrite {
                self.docs[d].org_written = self.docs[d].org_ops;
                // saved under a new name: the tab now belongs to the new file (a later Save never touches the original)
                if let Ok((t, _)) = &res {
                    if target.is_some() {
                        self.docs[d].title = t.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                        self.docs[d].path = t.clone();
                    }
                }
            }
            self.docs[d].saved_sig = doc_sig(&self.docs[d]);
        }
        self.status = match res {
            Ok((t, _)) => format!("Saved: {}{}", t.display(), if skipped > 0 { format!(" ({skipped} stickers/stamps not written yet)") } else { String::new() }),
            Err(e) => save_fail_text(&e),
        };
        ok
    }

    /// "Save as": asks for a new file name (never the document's own file) and saves a copy there.
    fn save_as(&mut self, d: usize) -> bool {
        let path = self.docs[d].path.clone();
        let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let pages = self.docs[d].org_ops != self.docs[d].org_written || self.docs[d].pend;
        let mut dlg = rfd::FileDialog::new().add_filter("PDF", &["pdf"]).set_file_name(format!("{stem}_{}.pdf", if pages { "edited" } else { "copy" }));
        if let Some(dir) = path.parent() { dlg = dlg.set_directory(dir); }
        #[cfg(not(windows))]
        let forced = std::env::var("YPDF_TEST_SAVEAS").ok().map(PathBuf::from); // Linux test hook only, not in the Windows build
        #[cfg(windows)]
        let forced: Option<PathBuf> = None;
        let picked = match forced { Some(f) => Some(f), None => dlg.save_file() };
        let Some(mut out) = picked else { return false };
        if out.extension().is_none() { out.set_extension("pdf"); }
        if out == path {
            self.status = tr_inner("Choose a different file name. Use Save to save into the same file.", false);
            return false;
        }
        self.save_std(d, Some(out))
    }

    /// Quit: asks about the first document with unsaved changes, otherwise closes the window.
    fn request_quit(&mut self, ctx: &egui::Context) {
        // Edge behaviour: closing the window while several tabs are open asks first, unless the question is silenced
        if self.close_ask == 0 && self.docs.len() > 1 && !self.set_opts[0] {
            self.close_ask = 1;
            return;
        }
        self.close_ask = 2;
        if let Some(d) = self.docs.iter().find(|d| doc_dirty(d)) {
            self.close_dlg = Some((d.uid, true));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// Home page file menu (right click): Open, Rename, Show in folder, favourite toggle, Remove from recent.
    fn home_menu(&mut self, ctx: &egui::Context) {
        if self.active.is_some() { self.home_ctx = None; self.home_ren = None; return; }
        // rename dialog: sets the Title in the file properties (pending until saved)
        if let Some((path, mut text, inited)) = self.home_ren.take() {
            let btns = [(tr("Rename"), true, true), (tr("Cancel"), false, true)];
            let res = content_dialog(ctx, "ren", 440.0, &tr("Rename"), |ui| {
                let mut so = aredit::Opts::new(FontId::proportional(14.0), c_txt());
                so.width = 392.0;
                so.margin = Vec2::new(10.0, 7.0);
                so.fluent = Some(accent());
                so.ui_rtl = rtl();
                so.fill = Some(c_panel());
                so.stroke = Some(Stroke::new(1.0_f32, c_border()));
                so.focus_stroke = Some(Stroke::new(1.0_f32, accent()));
                fluent_box(&mut so);
                let out = aredit::edit(ui, egui::Id::new("ren_te"), &mut text, &so);
                let tnow = ui.ctx().input(|i| i.time);
                ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new("dlg_text_field"), tnow));
                if !inited { out.response.request_focus(); }
                ui.add_space(8.0);
                wl(ui, "Sets the Title in the file properties. Nothing is written to the file until you save it (Save or Save as).", 12.0, |t| egui::RichText::new(t).size(12.0).color(c_muted()));
            }, &btns);
            match res {
                Some(0) => {
                    let title = clean_display_name(&text).unwrap_or_default();
                    self.set_pending_info(&path, |v| v[0] = title.clone());
                }
                Some(_) => {}
                None => self.home_ren = Some((path, text, true)),
            }
            return;
        }
        // file information dialog (document properties: Title, Author, Subject, Keywords)
        if let Some((path, mut vals, inited)) = self.home_info.take() {
            let btns = [(tr("OK"), true, true), (tr("Cancel"), false, true)];
            let labels = [tr("Title"), tr("Author"), tr("Subject"), tr("Keywords")];
            let res = content_dialog(ctx, "pinfo", 460.0, &tr("File information"), |ui| {
                for (i, lb) in labels.iter().enumerate() {
                    ui.label(egui::RichText::new(lb.clone()).size(12.0).color(c_muted()));
                    let mut so = aredit::Opts::new(FontId::proportional(14.0), c_txt());
                    so.width = 424.0;
                    so.margin = Vec2::new(10.0, 6.0);
                    so.fluent = Some(accent());
                    so.ui_rtl = rtl();
                    so.fill = Some(c_panel());
                    so.stroke = Some(Stroke::new(1.0_f32, c_border()));
                    so.focus_stroke = Some(Stroke::new(1.0_f32, accent()));
                    fluent_box(&mut so);
                    let o = aredit::edit(ui, egui::Id::new(("pinfo_te", i)), &mut vals[i], &so);
                    if !inited && i == 0 { o.response.request_focus(); }
                    ui.add_space(4.0);
                }
                let tnow = ui.ctx().input(|i| i.time);
                ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new("dlg_text_field"), tnow));
                ui.add_space(2.0);
                ui.label(egui::RichText::new(tr("Reading direction")).size(12.0).color(c_muted()));
                let dl = [tr("Not specified"), tr("Right to left"), tr("Left to right")];
                let mut sel = match vals[4].as_str() { "R2L" => 1usize, "L2R" => 2, _ => 0 };
                if fl_chips(ui, &mut sel, &dl) { vals[4] = ["", "R2L", "L2R"][sel].to_string(); }
                ui.add_space(8.0);
                for (k, v) in self.info_extra.iter() {
                    hz(ui, |ui| {
                        ui.label(egui::RichText::new(tr(k)).size(12.0).color(c_muted()));
                        ui.label(egui::RichText::new(v.clone()).size(12.0).color(c_txt()));
                    });
                }
                ui.add_space(4.0);
                wl(ui, "Nothing is written to the file until you save it (Save or Save as). The pages are not changed.", 12.0, |t| egui::RichText::new(t).size(12.0).color(c_muted()));
            }, &btns);
            match res {
                Some(0) => { let v = vals.clone(); self.set_pending_info(&path, |x| *x = v.clone()); }
                Some(_) => {}
                None => self.home_info = Some((path, vals, true)),
            }
            return;
        }
        let Some((path, pos)) = self.home_ctx.clone() else { return };
        let Some(rec) = self.recents.iter().find(|r| r.path == path).cloned() else { self.home_ctx = None; return };
        let items: [(String, char, Icon); 6] = [
            (tr("Open"), '\u{E8E5}', Icon::FolderOpen),
            (tr("Rename"), '\u{E8AC}', Icon::Pencil),
            (tr("File information"), '\u{E946}', Icon::Bookmark),
            (tr("Show in folder"), '\u{E838}', Icon::Page),
            if rec.starred { (tr("Remove from favorites"), '\u{E735}', Icon::Star) } else { (tr("Add to favorites"), '\u{E734}', Icon::Star) },
            (tr("Remove from recent"), '\u{EA99}', Icon::Close),
        ];
        let (w, ih) = (260.0f32, 40.0f32);
        let h = items.len() as f32 * ih + 12.0;
        let scr = ctx.screen_rect();
        let mut p0 = pos;
        if p0.x + w > scr.max.x - 4.0 { p0.x = pos.x - w; }
        if p0.y + h > scr.max.y - 4.0 { p0.y = (scr.max.y - 4.0 - h).max(4.0); }
        let mrect = Rect::from_min_size(p0, Vec2::new(w, h));
        let mut act: Option<usize> = None;
        AnimArea::new("home_ctx").fixed_pos(p0).order(egui::Order::Tooltip).show(ctx, |ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
            ui.painter().add(bar_shadow().as_shape(r, Rounding::same(R_M)));
            ui.painter().rect_filled(r, Rounding::same(R_M), c_pop());
            ui.painter().rect_stroke(r, Rounding::same(R_M), Stroke::new(1.0_f32, c_border()));
            for (k, (label, code, fb)) in items.iter().enumerate() {
                let ir = Rect::from_min_size(Pos2::new(r.min.x + 4.0, r.min.y + 6.0 + k as f32 * ih), Vec2::new(w - 8.0, ih));
                let resp = ui.interact(ir, egui::Id::new(("home_ctx_i", k)), Sense::click());
                if resp.hovered() { ui.painter().rect_filled(ir.shrink2(Vec2::new(0.0, 2.0)), Rounding::same(R_S), c_hover()); }
                let (ix, tx, ta) = if rtl() { (ir.max.x - 20.0, ir.max.x - 42.0, Align2::RIGHT_CENTER) } else { (ir.min.x + 20.0, ir.min.x + 42.0, Align2::LEFT_CENTER) };
                let col = c_txt();
                if !seg_glyph(ui.painter(), Pos2::new(ix, ir.center().y), 16.0, *code, col) {
                    paint_icon(ui.painter(), Pos2::new(ix, ir.center().y), 6.5, *fb, col);
                }
                ui.painter().text(Pos2::new(tx, ir.center().y), ta, label, FontId::proportional(14.0), c_txt());
                if resp.clicked() { act = Some(k); }
            }
        });
        let pressed_out = ctx.input(|i| (i.pointer.primary_pressed() || i.pointer.secondary_pressed()) && i.pointer.interact_pos().map_or(false, |p| !mrect.contains(p)));
        if act.is_none() && (pressed_out || ctx.input(|i| i.key_pressed(egui::Key::Escape))) {
            // a right click on another card re-opens the menu there (set earlier this frame); only clear when unchanged
            if self.home_ctx.as_ref().map_or(false, |c| c.1 == pos) { self.home_ctx = None; }
            return;
        }
        let Some(k) = act else { return };
        self.home_ctx = None;
        match k {
            0 => {
                if let Some(i) = self.docs.iter().position(|d| d.path == path) { self.active = Some(i); } else { self.open(path); }
            }
            1 => {
                let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                let cur = match self.current_info(&path) { Some(v) if !v[0].is_empty() => v[0].clone(), _ => stem };
                self.home_ren = Some((path, cur, false));
            }
            2 => {
                match self.current_info(&path) {
                    Some(v) => {
                        // read-only facts, read once when the dialog opens
                        let mut ex: Vec<(String, String)> = vec![];
                        if let Ok(b) = std::fs::read(&path) {
                            let mb = format!("{:.1} MB", b.len() as f64 / 1048576.0);
                            if let Ok(p) = pdfinc::Pdf::open(b) {
                                ex.push(("File size".into(), mb.clone()));
                                ex.push(("Pages".into(), p.pages().len().to_string()));
                                let mut extra = pdfinc::read_extra(&p);
                                if let (Some(c), Some(pr)) = (extra.iter().find(|e| e.0 == "Creator").cloned(), extra.iter().find(|e| e.0 == "Producer").cloned()) {
                                    if c.1 == pr.1 { extra.retain(|e| e.0 != "Producer"); }
                                }
                                for (k, v) in extra.iter_mut() {
                                    if k.ends_with("Date") {
                                        // D:YYYYMMDDHHmmSS... -> YYYY-MM-DD HH:mm
                                        let d: String = v.trim_start_matches("D:").chars().take_while(|c| c.is_ascii_digit()).collect();
                                        if d.len() >= 8 {
                                            *v = format!("{}-{}-{}", &d[0..4], &d[4..6], &d[6..8]);
                                        }
                                    }
                                }
                                ex.extend(extra);
                            } else {
                                ex.push(("File size".into(), mb));
                            }
                        }
                        self.info_extra = ex;
                        self.home_info = Some((path, v, false));
                    }
                    None => self.status = tr_inner(open_fail_msg(&path, ""), false),
                }
            }
            3 => show_in_folder(&path),
            4 => {
                if let Some(r) = self.recents.iter_mut().find(|r| r.path == path) { r.starred = !r.starred; }
                save_recents(&self.recents);
            }
            _ => {
                self.recents.retain(|r| r.path != path);
                self.covers.remove(&path);
                save_recents(&self.recents);
            }
        }
    }

    /// File information as it stands now: the pending change if the file is open with one, else what the file says.
    fn current_info(&self, path: &Path) -> Option<[String; 5]> {
        if let Some(d) = self.docs.iter().find(|d| d.path == path) {
            if let Some(v) = &d.info { return Some(v.clone()); }
        }
        let b = std::fs::read(path).ok()?;
        let mut v = pdfinc::Pdf::open(b).ok().map(|p| pdfinc::read_info(&p))?;
        if v[4].is_empty() {
            // a direction the user answered for this file earlier (kept in settings) is shown as the current value
            let key = path.to_string_lossy().to_string();
            if let Some((_, r)) = self.doc_dirs.iter().find(|(p, _)| *p == key) { v[4] = if *r { "R2L".into() } else { "L2R".into() }; }
        }
        Some(v)
    }

    /// Records a change of the file information as a pending change on the document (opening the file in a tab
    /// when it is not open). Nothing is written until the document is saved.
    fn set_pending_info(&mut self, path: &Path, f: impl Fn(&mut [String; 5])) {
        let Some(mut v) = self.current_info(path) else { self.status = tr_inner("Cannot edit the properties of this file.", false); return };
        let disk = std::fs::read(path).ok().and_then(|b| pdfinc::Pdf::open(b).ok()).map(|p| pdfinc::read_info(&p));
        f(&mut v);
        if !self.docs.iter().any(|d| d.path == path) {
            self.open(path.to_path_buf());
        }
        let Some(i) = self.docs.iter().position(|d| d.path == path) else { return };
        let nd = match v[4].as_str() { "R2L" => Some(true), "L2R" => Some(false), _ => None };
        self.docs[i].dir = nd;
        if nd.is_none() { self.docs[i].dir_asked = true; }
        let key = path.to_string_lossy().to_string();
        self.doc_dirs.retain(|(p, _)| *p != key);
        if let Some(r) = nd { self.doc_dirs.push((key, r)); }
        self.docs[i].info = if Some(&v) == disk.as_ref() { None } else { Some(v) };
        self.active = Some(i);
    }

    fn close_doc_at(&mut self, i: usize) {
        if i >= self.docs.len() { return; }
        if print_modern::is_busy() {
            self.status = tr("A print window is open. Close it before closing a tab.");
            return;
        }
        let (pth, pg) = (self.docs[i].path.clone(), self.docs[i].current);
        if self.docs[i].zoom_init {
            let key = pth.to_string_lossy().to_string();
            self.doc_zooms.retain(|(p, _)| *p != key);
            self.doc_zooms.push((key, self.zoom));
            if self.doc_zooms.len() > 200 { self.doc_zooms.remove(0); }
        }
        if let Some(r) = self.recents.iter_mut().find(|r| r.path == pth) {
            r.page = pg;
        }
        save_recents(&self.recents);
        let cuid = self.docs[i].uid;
        if self.org_plan_uid == cuid {
            self.org_plan_uid = 0; self.org_plan.clear(); self.org_st_undo.clear(); self.org_st_redo.clear(); self.org_ext.clear(); self.org_ext_thumbs.clear(); self.org_base = (Vec::new(), Vec::new(), 0);
        }
        self.org_stash.remove(&cuid);
        self.docs.remove(i);
        self.tex.clear(); self.cpu_pg.clear();
        self.thumbs.clear();
        self.hl_tex.clear();
        self.active = if self.docs.is_empty() { None } else { Some(self.docs.len().saturating_sub(1).min(i)) };
    }

    /// Unsaved-changes prompt (tab close, window close, quit). Save goes through the normal save-annotations
    /// dialog and the close continues once the document is clean again.
    fn unsaved_flow(&mut self, ctx: &egui::Context) {
        // window close / quit: ask about the open tabs first (Edge behaviour), then intercept while a
        // document has unsaved changes
        if ctx.input(|i| i.viewport().close_requested()) && self.close_dlg.is_none() && self.after_save.is_none() && self.close_ask != 1 {
            if self.close_ask == 0 && self.docs.len() > 1 && !self.set_opts[0] {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_ask = 1;
            } else if let Some(d) = self.docs.iter().find(|d| doc_dirty(d)) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_dlg = Some((d.uid, true));
            }
        }
        // "Do you want to close all tabs?" — three answers and no checkbox: the switch lives in Settings only,
        // so this dialog can no longer change a setting on its way out
        if self.close_ask == 1 {
            let btns = [(tr("Close all"), true, true), (tr("Close this one"), false, true), (tr("Cancel"), false, true)];
            let res = content_dialog(ctx, "closeall", 470.0, &tr("Do you want to close all tabs?"), |ui| {
                ui.add_space(2.0);
            }, &btns);
            match res {
                // the whole program goes, exactly like the X used to behave with the switch on
                Some(0) => { self.close_ask = 2; self.request_quit(ctx); }
                // the file on screen goes and its neighbour takes its place; unsaved changes still get their prompt
                Some(1) => {
                    self.close_ask = 0;
                    if let Some(i) = self.active {
                        if doc_dirty(&self.docs[i]) {
                            self.close_dlg = Some((self.docs[i].uid, false));
                        } else {
                            self.close_doc_at(i);
                        }
                    }
                }
                Some(_) => { self.close_ask = 0; }
                None => {}
            }
        }
        // continuation after the save dialog
        if let Some((uid, quit)) = self.after_save {
            if self.save_dlg.is_none() {
                self.after_save = None;
                if let Some(i) = self.docs.iter().position(|d| d.uid == uid) {
                    if !doc_dirty(&self.docs[i]) {
                        if quit { self.request_quit(ctx); } else { self.close_doc_at(i); }
                    }
                }
            }
        }
        let Some((uid, quit)) = self.close_dlg else { return };
        let Some(i) = self.docs.iter().position(|d| d.uid == uid) else { self.close_dlg = None; return };
        let name = self.docs[i].title.clone();
        let pg_note = self.docs[i].org_ops != self.docs[i].org_written || self.docs[i].pend;
        let btns = [(tr("Save"), true, true), (tr("Don't save"), false, true), (tr("Cancel"), false, true)];
        let msg = format!("{} \"{}\".", tr_inner("You have unsaved changes in", false), name);
        let res = content_dialog(ctx, "unsaved", 440.0, &tr("Do you want to save your work?"), |ui| {
            wl_text(ui, &Logical::text(&msg), 14.0, |t| egui::RichText::new(t).size(14.0).color(c_txt()));
            if pg_note {
                ui.add_space(6.0);
                wl(ui, "Save writes the page changes into the original file.", 12.5, |t| egui::RichText::new(t).size(12.5).color(Color32::from_rgb(230, 150, 60)));
            }
        }, &btns);
        match res {
            Some(0) => {
                if self.save_std(i, None) {
                    self.close_dlg = None;
                    if quit { self.request_quit(ctx); } else { self.close_doc_at(i); }
                } else if self.status.starts_with("Save failed") || self.status.starts_with("Choose") {
                    self.close_dlg = None;
                    self.close_ask = 0;
                }
            }
            Some(1) => {
                self.close_dlg = None;
                self.close_doc_at(i);
                if quit { self.request_quit(ctx); }
            }
            Some(_) => { self.close_dlg = None; self.close_ask = 0; }
            None => {}
        }
    }

    /// Status message in the Windows 11 notification style: rounded card, status icon, title, and for a saved file the
    /// path as its own left-to-right line, cut in the middle when long.
    fn toast_ui(&mut self, ctx: &egui::Context, st: &str) {
        let low = st.to_lowercase();
        let err = low.contains("failed") || low.contains("cannot") || low.contains("could not") || low.contains("never saved") || low.starts_with("choose a different");
        let saved = st.strip_prefix("Saved: ");
        let (kind, title_l, path): (u8, String, Option<String>) = if let Some(p) = saved {
            let p = if p.ends_with("not written yet)") { p.rfind(" (").map(|k| &p[..k]).unwrap_or(p) } else { p };
            (0, tr_inner("Saved", false), Some(p.to_string()))
        } else if err { (1, tr_inner(st, false), None) } else if st == "Copied" { (0, tr_inner(st, false), None) } else { (2, tr_inner(st, false), None) };
        let maxw = (ctx.screen_rect().width() - 140.0).clamp(160.0, 460.0);
        let (ts, ss) = (14.0f32, 12.0f32);
        // text that already came out of tr() is shaped; shaping it again would mirror it
        let pre_shaped = title_l.chars().any(|c| ('\u{FE70}'..='\u{FEFF}').contains(&c));
        let lines: Vec<String> = if pre_shaped { vec![title_l.clone()] } else { wrap_logical(ctx, &title_l, ts, maxw).iter().map(|l| sh(l)).collect() };
        let sub = path.as_ref().map(|p| path_fit(ctx, p, ss, maxw));
        let wof = |t: &str, s: f32| ctx.fonts(|f| f.layout_no_wrap(t.to_string(), FontId::proportional(s), Color32::WHITE).size().x);
        let mut tw = lines.iter().map(|l| wof(l, ts)).fold(0.0f32, f32::max);
        if let Some(s) = &sub { tw = tw.max(wof(s, ss)); }
        let h = 18.0 + lines.len() as f32 * 20.0 + if sub.is_some() { 20.0 } else { 0.0 } + 6.0;
        let size = Vec2::new(16.0 + 20.0 + 12.0 + tw.max(80.0) + 18.0, h.max(48.0));
        let dark = theme() != 1;
        let isr = rtl();
        AnimArea::new("status").anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -16.0)).order(egui::Order::Foreground).show(ctx, |ui| {
            let (r, _) = ui.allocate_exact_size(size, Sense::hover());
            let rd = Rounding::same(R_M);
            let p = ui.painter();
            p.add(bar_shadow().as_shape(r, rd));
            p.rect_filled(r, rd, pick3((44, 44, 44), (252, 252, 252), (32, 32, 36)));
            p.rect_stroke(r, rd, Stroke::new(1.0_f32, c_border()));
            let ex = if isr { r.max.x - 16.0 } else { r.min.x + 16.0 };
            let dx = if isr { -1.0 } else { 1.0 };
            let c = Pos2::new(ex + dx * 10.0, r.min.y + 9.0 + 10.0 + 1.0);
            let (fill, glyph) = match kind {
                0 => (if dark { Color32::from_rgb(0x6C, 0xCB, 0x5F) } else { Color32::from_rgb(0x0F, 0x7B, 0x0F) }, if dark { Color32::from_rgb(28, 28, 28) } else { Color32::WHITE }),
                1 => (if dark { Color32::from_rgb(0xFF, 0x99, 0xA4) } else { Color32::from_rgb(0xC4, 0x2B, 0x1C) }, if dark { Color32::from_rgb(28, 28, 28) } else { Color32::WHITE }),
                _ => (accent(), on_acc()),
            };
            p.circle_filled(c, 10.0, fill);
            let gs = Stroke::new(1.8_f32, glyph);
            match kind {
                0 => { p.line_segment([c + Vec2::new(-4.2, 0.4), c + Vec2::new(-1.4, 3.4)], gs); p.line_segment([c + Vec2::new(-1.4, 3.4), c + Vec2::new(4.4, -3.4)], gs); }
                1 => { p.line_segment([c + Vec2::new(0.0, -5.0), c + Vec2::new(0.0, 1.5)], gs); p.circle_filled(c + Vec2::new(0.0, 4.6), 1.1, glyph); }
                _ => { p.circle_filled(c + Vec2::new(0.0, -4.6), 1.1, glyph); p.line_segment([c + Vec2::new(0.0, -1.6), c + Vec2::new(0.0, 5.0)], gs); }
            }
            let tx = ex + dx * (20.0 + 12.0);
            let al = if isr { Align2::RIGHT_TOP } else { Align2::LEFT_TOP };
            let mut y = r.min.y + 9.0;
            for l in &lines { p.text(Pos2::new(tx, y), al, l, FontId::proportional(ts), c_txt()); y += 20.0; }
            if let Some(s) = &sub { p.text(Pos2::new(tx, y + 1.0), al, s, FontId::proportional(ss), c_muted()); }
        });
    }

    fn org_cancel_dialog(&mut self, ctx: &egui::Context) {
        if !self.org_cancel_ask { return; }
        let Some(d) = self.active else { self.org_cancel_ask = false; return };
        if d >= self.docs.len() { self.org_cancel_ask = false; return; }
        let btns = [(tr("Discard changes"), false, true), (tr("Cancel"), true, true)];
        let res = content_dialog(ctx, "orgcancel", 440.0, &tr("Discard page changes?"), |ui| {
            wl(ui, "All page changes made in the organizer will be discarded.", 14.0, |t| egui::RichText::new(t).size(14.0).color(c_txt()));
        }, &btns);
        match res {
            Some(0) => { self.org_cancel_ask = false; self.org_discard(d); }
            Some(_) => self.org_cancel_ask = false,
            None => {}
        }
    }

    /// The pages as they should reach paper: the tab's own document, or — when «طباعة التعليقات والتظليل» is on — a
    /// copy with every comment, highlight, pen stroke, signature and stamp written into it, so they land where they
    /// sit on screen at whatever scale the paper is drawn at, and the preview shows what prints. The copy is kept in
    /// `print_keep` for as long as the print window can still read it.
    fn print_pick_doc(&mut self, d: usize) {
        self.print_keep = None;
        if !self.print_annots {
            return;
        }
        for k in self.docs[d].stickers.iter().map(|p| p.idx).collect::<Vec<_>>() { let _ = self.emoji_px(k); }
        pdfinc::set_author(&self.author);
        let (anns, _) = self.build_anns(d);
        if anns.iter().all(|(_, v)| v.is_empty()) {
            return;
        }
        let Ok(base) = self.docs[d].pdf.save_to_bytes() else { return };
        let Ok(pdf) = pdfinc::Pdf::open(base) else { return };
        let Ok(bytes) = pdfinc::apply(&pdf, &anns, true) else { return };
        let Ok(p) = self.pdfium else { return };
        if let Ok(doc) = p.load_pdf_from_byte_vec(bytes, None) {
            self.print_keep = Some(doc);
        }
    }

    /// Ctrl+P: hands printing to the Windows dialog, which owns printer, copies, page range,
    /// orientation and the driver's own options. We only render the pages and give them over.
    fn print_now(&mut self) {
        let Some(d) = self.active else { return };
        if d >= self.docs.len() {
            return;
        }
        let total = self.docs[d].sizes.len().max(1);
        // One dialog at a time: a second Ctrl+P while it is open says so instead of stacking the
        // older dialog on top of it.
        if print_modern::is_busy() {
            self.status = "A print job is already open".to_string();
            return;
        }
        self.print_pick_doc(d);
        // The modern dialog first: it draws the pages itself, so the preview follows the paper and
        // the orientation she picks. If any step of it fails before the dialog is up, the older
        // dialog below takes over and printing still works.
        // It runs on its own thread and never blocks this one; the status line speaks when the
        // dialog actually asks for the document.
        let doc = match &self.print_keep { Some(p) => p, None => &self.docs[d].pdf };
        if self.print_ui == 0 && print_modern::modern_dialog(doc, self.hwnd, total, print::DPI_TEXT).is_ok() {
            return;
        }
        match print::print_dialog(doc, self.hwnd, total, print::DPI_TEXT) {
            Ok(print::Printed::Cancelled) => {}
            Ok(print::Printed::Sent) => self.status = "Sent to the printer".to_string(),
            Err(e) => self.status = e,
        }
    }

    /// The modern dialog never asked us for the document, so it is not going to work: take the
    /// older dialog that prints.
    fn print_after_modern_timeout(&mut self) {
        let Some(d) = self.active else { return };
        if d >= self.docs.len() {
            return;
        }
        let total = self.docs[d].sizes.len().max(1);
        self.status = "The modern print dialog did not answer. Using the older one.".to_string();
        let doc = match &self.print_keep { Some(p) => p, None => &self.docs[d].pdf };
        match print::print_dialog(doc, self.hwnd, total, print::DPI_TEXT) {
            Ok(print::Printed::Cancelled) => {}
            Ok(print::Printed::Sent) => self.status = "Sent to the printer".to_string(),
            Err(e) => self.status = e,
        }
    }

    /// Ctrl+Shift+P: every page straight to the default printer, one copy, no dialog.
    fn print_quick(&mut self, d: usize) {
        if d >= self.docs.len() {
            return;
        }
        let total = self.docs[d].sizes.len().max(1);
        let (w, h) = self.docs[d].sizes.first().copied().unwrap_or((595.0, 842.0));
        let job = print::PrintJob { printer: String::new(), from: 0, to: total - 1, copies: 1, landscape: w > h, dpi: print::DPI_TEXT };
        self.print_pick_doc(d);
        let doc = match &self.print_keep { Some(p) => p, None => &self.docs[d].pdf };
        match print::print_doc(doc, &job) {
            Ok(()) => self.status = "Sent to the printer".to_string(),
            Err(e) => self.status = e,
        }
    }

    fn save_dialog(&mut self, ctx: &egui::Context) {
        let Some(d) = self.save_dlg else { return };
        if d >= self.docs.len() {
            self.save_dlg = None;
            return;
        }
        let skipped = self.docs[d].extras.iter().filter(|e| e.kind > 2).count();
        let mut act = 0u8;
        let page_changes = self.docs[d].org_ops != self.docs[d].org_written || self.docs[d].pend;
        // viewer save: "Save" first and default; with page changes (organizer) the decided layout stays: "Save as" first and default
        let btns = if page_changes { [(tr("Save as"), true, true), (tr("Save"), false, true), (tr("Cancel"), false, true)] } else { [(tr("Save"), true, true), (tr("Save as"), false, true), (tr("Cancel"), false, true)] };
        let res = content_dialog(ctx, "save", 480.0, &tr("Save changes"), |ui| {
            if skipped > 0 {
                ui.add_space(8.0);
                wl_text(ui, &Logical::text(&format!("{} {}", skipped, tr_inner("stickers or stamps are not written in this version.", false))), 14.0, |t| egui::RichText::new(t).size(14.0).color(Color32::from_rgb(230, 150, 60)));
            }
            if page_changes {
                if skipped > 0 { ui.add_space(8.0); }
                wl(ui, "Save writes the page changes into the original file.", 14.0, |t| egui::RichText::new(t).size(14.0).color(Color32::from_rgb(230, 150, 60)));
                ui.label(egui::RichText::new(tr("Save as writes a new file.")).size(14.0).color(Color32::from_rgb(230, 150, 60)));
            }
        }, &btns);
        if let Some(i) = res {
            act = if page_changes { [2u8, 1, 3][i.min(2)] } else { [1u8, 2, 3][i.min(2)] };
        }
        match act {
            1 => { self.save_dlg = None; self.save_std(d, None); }
            2 => { self.save_dlg = None; self.save_as(d); }
            3 => self.save_dlg = None,
            _ => {}
        }
    }
}

/// New path for renaming `path` to `text` (extension kept, same folder), or None when the name is not usable.
/// The rename itself is not wired up in the window yet; its rules are covered by the tests.
#[cfg(test)]
fn rename_target(path: &std::path::Path, text: &str) -> Option<PathBuf> {
    let t = text.trim();
    if t.is_empty() || t.ends_with('.') || t.chars().any(|c| "\\/:*?\"<>|".contains(c) || c.is_control()) { return None; }
    let ext = path.extension().map(|e| e.to_string_lossy().to_string());
    let name = match ext { Some(e) => format!("{t}.{e}"), None => t.to_string() };
    let np = path.with_file_name(name);
    if np == path { None } else { Some(np) }
}

/// Windows path for Explorer: backslashes, no \\?\ (or \\?\UNC\) prefix.
fn explorer_path(path: &std::path::Path) -> String {
    let s = path.to_string_lossy().to_string();
    let s = if let Some(r) = s.strip_prefix("\\\\?\\UNC\\") { format!("\\\\{r}") } else if let Some(r) = s.strip_prefix("\\\\?\\") { r.to_string() } else { s };
    s.replace('/', "\\")
}

fn show_in_folder(path: &std::path::Path) {
    #[cfg(windows)]
    {
        // Rust quotes a whole argument that has spaces ("/select,C:\a b\c.pdf"), which Explorer does not parse and
        // answers by opening Documents. The argument must be /select,"path" with the quotes around the path only.
        use std::os::windows::process::CommandExt;
        let p = explorer_path(path);
        let _ = std::process::Command::new("explorer").raw_arg(format!("/select,\"{}\"", p)).spawn();
    }
    #[cfg(not(windows))]
    { if let Some(d) = path.parent() { let _ = std::process::Command::new("xdg-open").arg(d).spawn(); } }
}

fn hash_f(h: &mut std::collections::hash_map::DefaultHasher, v: f32) { std::hash::Hash::hash(&v.to_bits(), h); }
fn hash_p(h: &mut std::collections::hash_map::DefaultHasher, p: Pos2) { hash_f(h, p.x); hash_f(h, p.y); }
fn hash_c(h: &mut std::collections::hash_map::DefaultHasher, c: Color32) { std::hash::Hash::hash(&c.to_array(), h); }
/// Signature of everything the user can change in a document (strokes, text boxes, stamps, stickers, notes, comments).
/// Equal to the value taken at open/save means "no unsaved changes". Only computed when a close is requested.
fn content_sig(ink: &[Vec<Ink>], marks: &[Vec<Markup>], extras: &[Extra], stk: &[Placed], notes: &[Note], fc: &[(usize, String)]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for (pg, v) in ink.iter().enumerate() {
        pg.hash(&mut h);
        v.len().hash(&mut h);
        for s in v {
            hash_c(&mut h, s.color); s.base.hash(&mut h); hash_f(&mut h, s.w); hash_f(&mut h, s.smooth);
            s.fill.map(|c| c.to_array()).hash(&mut h); s.dash.hash(&mut h); s.hl.hash(&mut h);
            s.pts.len().hash(&mut h);
            for p in &s.pts { hash_p(&mut h, *p); }
        }
    }
    for (pg, v) in marks.iter().enumerate() {
        pg.hash(&mut h);
        v.len().hash(&mut h);
        for m in v {
            m.kind.hash(&mut h); m.base.hash(&mut h); m.quads.len().hash(&mut h);
            for q in &m.quads { for f in q { hash_f(&mut h, *f); } }
        }
    }
    extras.len().hash(&mut h);
    for e in extras {
        e.page.hash(&mut h); hash_p(&mut h, e.pos); hash_p(&mut h, e.b); e.kind.hash(&mut h); e.text.hash(&mut h);
        hash_c(&mut h, e.color); hash_f(&mut h, e.size); e.idx.hash(&mut h); e.fam.hash(&mut h);
        e.border.map(|c| c.to_array()).hash(&mut h); e.bg.map(|c| c.to_array()).hash(&mut h);
        hash_f(&mut h, e.bw); e.alpha.hash(&mut h); e.dash.hash(&mut h); e.ls.hash(&mut h); e.le.hash(&mut h);
    }
    stk.len().hash(&mut h);
    for s in stk { hash_f(&mut h, s.rot); hash_f(&mut h, s.scale); s.page.hash(&mut h); hash_p(&mut h, s.pos); s.idx.hash(&mut h); }
    notes.len().hash(&mut h);
    for n in notes { n.size.hash(&mut h); n.alpha.hash(&mut h); n.page.hash(&mut h); hash_p(&mut h, n.pos); hash_c(&mut h, n.color); n.text.hash(&mut h); }
    fc.hash(&mut h);
    h.finish()
}
/// Content fingerprint plus the pending file information and the number of page-organizer actions.
/// A page-relative point after the page is turned `k` times 90 degrees clockwise.
fn rot_rel(p: Pos2, k: i32) -> Pos2 {
    let mut p = p;
    for _ in 0..k.rem_euclid(4) { p = Pos2::new(1.0 - p.y, p.x); }
    p
}

/// One 90 degree clockwise turn of a page that was `pw` x `ph` points: moves the extra along with the page.
fn rot_extra(x: &mut Extra, pw: f32, ph: f32) {
    match x.kind {
        0 => {
            let pad = TB_PAD;
            let (l, t) = (x.pos.x - pad / pw, x.pos.y - pad / ph);
            let (bw, bh) = if x.b.x > 0.0005 && x.b.y > 0.0005 { (x.b.x, x.b.y) } else {
                let lines = x.text.lines().count().max(1) as f32;
                let longest = x.text.lines().map(|v| v.chars().count()).max().unwrap_or(1).max(1) as f32;
                ((longest * x.size * 0.6 + 2.0 * pad) / pw, (lines * x.size * 1.3 + 2.0 * pad) / ph)
            };
            // rectangle [l, l+bw] x [t, t+bh] -> [1-(t+bh), 1-t] x [l, l+bw]; new page is ph x pw
            let (nl, nt, nbw, nbh) = (1.0 - (t + bh), l, bh, bw);
            x.pos = Pos2::new(nl + pad / ph, nt + pad / pw);
            x.b = Pos2::new(nbw, nbh);
        }
        1 => { x.pos = rot_rel(x.pos, 1); x.b = rot_rel(x.b, 1); }
        _ => { x.pos = rot_rel(x.pos, 1); }
    }
}

fn final_sig(content: u64, info: &Option<[String; 5]>, org_ops: u32) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    content.hash(&mut h);
    info.hash(&mut h);
    org_ops.hash(&mut h);
    h.finish()
}
fn doc_sig(d: &Doc) -> u64 { final_sig(content_sig(&d.ink, &d.marks, &d.extras, &d.stickers, &d.notes, &d.file_comments), &d.info, d.org_ops.wrapping_add(if d.pend { 1_000_000 } else { 0 })) }
fn doc_dirty(d: &Doc) -> bool { doc_sig(d) != d.saved_sig }

/// WinUI 3 ContentDialog: smoke overlay, 8px corners, 1px border, shadow, 24px padding, title 20 semibold,
/// body 14, and a separate command bar (24px padding, 8px gaps) with EQUAL-width 32px buttons. Primary (the
/// first button flagged primary) is accent-filled and carries the focus ring; Enter = primary, Esc = the last
/// button (cancel). Buttons run start to end: in RTL the primary sits on the right. Returns the clicked index.
fn content_dialog(ctx: &egui::Context, id: &str, width: f32, title: &str, body: impl FnOnce(&mut egui::Ui), buttons: &[(String, bool, bool)]) -> Option<usize> {
    let scr = ctx.screen_rect();
    let sm_t = anim_open(ctx, egui::Id::new((id, "dlg")));
    egui::Area::new(egui::Id::new((id, "smoke"))).fixed_pos(scr.min).order(egui::Order::Foreground).show(ctx, |ui| {
        let (rr, _) = ui.allocate_exact_size(scr.size(), Sense::click_and_drag());
        ui.painter().rect_filled(rr, Rounding::ZERO, Color32::from_black_alpha((77.0 * sm_t) as u8));
    });
    let mut clicked: Option<usize> = None;
    let body_fill = pick3((43, 43, 43), (249, 249, 249), (32, 32, 36));
    let bar_fill = pick3((32, 32, 32), (243, 243, 243), (24, 24, 28));
    let ctrl = pick3((52, 52, 52), (254, 254, 254), (42, 43, 48));
    let ctrl_hv = pick3((60, 60, 60), (246, 246, 246), (50, 51, 57));
    let prim = buttons.iter().position(|b| b.1 && b.2);
    // keyboard focus: starts on the primary button, ring only after keyboard input (Tab / arrows), like WinUI 3
    let st_id = egui::Id::new((id, "kbfocus"));
    let fnr = ctx.input(|i| i.time);
    ctx.request_repaint_after(std::time::Duration::from_millis(100));
    let (mut foc, mut kb, last) = ctx.data(|d| d.get_temp::<(usize, bool, f64)>(st_id)).unwrap_or((prim.unwrap_or(0), false, -10.0));
    if fnr > last + 0.6 { foc = prim.unwrap_or(0); kb = false; }
    let n_b = buttons.len();
    let typing = ctx.data(|d| d.get_temp::<f64>(egui::Id::new("dlg_text_field"))).map_or(false, |t| fnr - t < 0.4);
    let mut space = false;
    if !typing && n_b > 0 {
        let step = |foc: usize, fwd: bool| -> usize {
            let mut f = foc;
            for _ in 0..n_b {
                f = if fwd { (f + 1) % n_b } else { (f + n_b - 1) % n_b };
                if buttons[f].2 { break; }
            }
            f
        };
        let (l, r, tab, stab, up, dn) = ctx.input(|i| (i.key_pressed(egui::Key::ArrowLeft), i.key_pressed(egui::Key::ArrowRight), i.key_pressed(egui::Key::Tab) && !i.modifiers.shift, i.key_pressed(egui::Key::Tab) && i.modifiers.shift, i.key_pressed(egui::Key::ArrowUp), i.key_pressed(egui::Key::ArrowDown)));
        // buttons run start to end: LTR left = previous, RTL left = next
        let (prev_k, next_k) = if rtl() { (r || up, l || dn) } else { (l || up, r || dn) };
        if next_k || tab { foc = step(foc, true); kb = true; }
        else if prev_k || stab { foc = step(foc, false); kb = true; }
        space = ctx.input(|i| i.key_pressed(egui::Key::Space)) && kb;
    }
    ctx.data_mut(|d| d.insert_temp(st_id, (foc, kb, fnr)));
    AnimArea::new((id, "dlg")).order(egui::Order::Tooltip).anchor(Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| { vid(ui, |ui| {
        egui::Frame::none()
            .fill(body_fill)
            .rounding(Rounding::same(R_L))
            .stroke(Stroke::new(1.0_f32, c_border()))
            .shadow(egui::epaint::Shadow { offset: Vec2::new(0.0, 8.0), blur: 32.0, spread: 0.0, color: Color32::from_black_alpha(90) })
            .show(ui, |ui| {
                ui.set_width(width);
                egui::Frame::none().inner_margin(egui::Margin::same(24.0)).show(ui, |ui| {
                    ui.set_width(width - 48.0);
                    let lay = if rtl() { egui::Layout::top_down(egui::Align::Max) } else { egui::Layout::top_down(egui::Align::Min) };
                    ui.with_layout(lay, |ui| {
                        ui.label(egui::RichText::new(title).size(20.0).strong().color(c_txt()));
                        ui.add_space(12.0);
                        body(ui);
                    });
                });
                egui::Frame::none().fill(bar_fill).rounding(Rounding { nw: 0.0, ne: 0.0, sw: R_L, se: R_L }).inner_margin(egui::Margin::same(24.0)).show(ui, |ui| {
                    ui.set_width(width - 48.0);
                    let n = buttons.len().max(1) as f32;
                    let (row, _) = ui.allocate_exact_size(Vec2::new(width - 48.0, 32.0), Sense::hover());
                    let bw = ((width - 48.0 - 8.0 * (n - 1.0)) / n).floor();
                    for (i, (label, primary, enabled)) in buttons.iter().enumerate() {
                        let x = if rtl() { row.max.x - (i as f32 + 1.0) * bw - i as f32 * 8.0 } else { row.min.x + i as f32 * (bw + 8.0) };
                        let rc = Rect::from_min_size(Pos2::new(x, row.min.y), Vec2::new(bw, 32.0));
                        let resp = ui.interact(rc, egui::Id::new((id, "btn", i)), if *enabled { Sense::click() } else { Sense::hover() });
                        let (fill, txt, stroke) = if !*enabled {
                            (c_pill(), c_muted().gamma_multiply(0.6), Stroke::NONE)
                        } else if *primary {
                            let a = if resp.is_pointer_button_down_on() { accent().gamma_multiply(0.8) } else { mixc(accent(), accent().gamma_multiply(0.9), hov_t(ctx, resp.id.with("hv"), resp.hovered())) };
                            (a, on_acc(), Stroke::NONE)
                        } else {
                            (if resp.is_pointer_button_down_on() { c_hover() } else { mixc(ctrl, ctrl_hv, hov_t(ctx, resp.id.with("hv"), resp.hovered())) }, c_txt(), Stroke::new(1.0_f32, c_border()))
                        };
                        ui.painter().rect_filled(rc, Rounding::same(R_S), fill);
                        if stroke.width > 0.0 {
                            ui.painter().rect_stroke(rc, Rounding::same(R_S), stroke);
                        }
                        ui.painter().text(rc.center(), Align2::CENTER_CENTER, label, FontId::proportional(14.0), txt);
                        if kb && i == foc && *enabled {
                            // keyboard focus ring (only after keyboard input)
                            ui.painter().rect_stroke(rc.expand(2.0), Rounding::same(R_S + 2.0), Stroke::new(2.0_f32, c_txt()));
                        }
                        if *enabled && resp.clicked() {
                            clicked = Some(i);
                        }
                    }
                });
            });
    })});
    if clicked.is_none() {
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            clicked = Some(buttons.len().saturating_sub(1));
        } else if ctx.input(|i| i.key_pressed(egui::Key::Enter)) || space {
            // Enter presses the default (primary) button; Space presses the focused one
            clicked = if space { Some(foc) } else if kb && buttons.get(foc).map_or(false, |b| b.2) && !typing { Some(foc) } else { prim };
        }
    }
    clicked
}

fn measure_w(s: &str, size: f32, face: Option<&rustybuzz::Face>) -> f32 {
    if s.is_empty() {
        return 0.0;
    }
    if arabic::has_arabic(s) {
        if let Some(f) = face {
            let mut b = rustybuzz::UnicodeBuffer::new();
            b.push_str(s);
            b.set_direction(rustybuzz::Direction::RightToLeft);
            let out = rustybuzz::shape(f, &[], b);
            let upem = f.units_per_em().max(1) as f32;
            return out.glyph_positions().iter().map(|p| p.x_advance as f32 * size / upem).sum();
        }
    }
    let mut w = 0.0f32;
    for c in s.chars() {
        w += if c == ' ' { 0.30 } else if c.is_ascii() { 0.52 } else { 0.62 };
    }
    w * size
}

/// Greedy word wrap of one logical line; returns (start, len) char segments.
fn wrap_segments(log: &str, size: f32, max_w: f32, face: Option<&rustybuzz::Face>) -> Vec<(usize, usize)> {
    let chars: Vec<char> = log.chars().collect();
    if chars.is_empty() {
        return vec![(0, 0)];
    }
    let sub = |a: usize, b: usize| -> String { chars[a..b].iter().collect() };
    let mut segs: Vec<(usize, usize)> = vec![];
    let mut cur_start = 0usize;
    let mut cur_len = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        let word_start = i;
        while i < chars.len() && chars[i] == ' ' {
            i += 1;
        }
        while i < chars.len() && chars[i] != ' ' {
            i += 1;
        }
        let wlen = i - word_start;
        if cur_len > 0 && measure_w(&sub(cur_start, cur_start + cur_len + wlen), size, face) > max_w {
            segs.push((cur_start, cur_len));
            let mut ns = word_start;
            while ns < i && chars[ns] == ' ' {
                ns += 1;
            }
            cur_start = ns;
            cur_len = i - ns;
            // a single word wider than the box is split hard
            while cur_len > 1 && measure_w(&sub(cur_start, cur_start + cur_len), size, face) > max_w {
                let mut fit = 1usize;
                while fit < cur_len && measure_w(&sub(cur_start, cur_start + fit + 1), size, face) <= max_w {
                    fit += 1;
                }
                segs.push((cur_start, fit));
                cur_start += fit;
                cur_len -= fit;
            }
        } else {
            cur_len += wlen;
        }
    }
    if cur_len > 0 || segs.is_empty() {
        segs.push((cur_start, cur_len));
    }
    segs
}

/// Width available to a text box: from its left edge to the page edge, minus padding and a margin.
fn wrap_max_pt(pw_pt: f32, ex: &Extra) -> f32 {
    ((1.0 - ex.pos.x) * pw_pt - TB_PAD * 2.0 - 6.0).max(40.0)
}

fn wrapped_lines(ex: &Extra, max_w: f32, face: Option<&rustybuzz::Face>) -> Vec<WrLine> {
    let mut out = vec![];
    for (li, log) in ex.text.split('\n').enumerate() {
        for (s, l) in wrap_segments(log, ex.size, max_w, face) {
            out.push(WrLine { log_line: li, start: s, len: l });
        }
    }
    if out.is_empty() {
        out.push(WrLine { log_line: 0, start: 0, len: 0 });
    }
    out
}

/// Display string of one wrapped row (shaped for Arabic).
fn wline_disp(ex: &Extra, w: &WrLine) -> String {
    let log = ex.text.split('\n').nth(w.log_line).unwrap_or("");
    let seg: String = log.chars().skip(w.start).take(w.len).collect();
    sh(&seg)
}

fn ex_same(a: &Extra, b: &Extra) -> bool {
    a.page == b.page && a.pos == b.pos && a.b == b.b && a.kind == b.kind && a.text == b.text && a.color == b.color && a.size == b.size && a.idx == b.idx && a.fam == b.fam && a.border == b.border && a.bg == b.bg && a.bw == b.bw && a.alpha == b.alpha && a.dash == b.dash
}

fn measure_label(len_pt: f32, unit: u8) -> String {
    match unit {
        1 => format!("{:.2} in", len_pt / 72.0),
        2 => format!("{:.0} pt", len_pt),
        _ => format!("{:.1} cm", len_pt / 72.0 * 2.54),
    }
}

#[derive(Clone, Copy)]
struct MStyle {
    color: Color32,
    fill: Option<Color32>,
    w: f32,   // pt
    ppt: f32, // screen px per pt
    dash: u8,
    ls: u8,
    le: u8,
}

const MEND_NAMES: [&str; 8] = ["None", "Open Arrow", "Closed Arrow", "Circle", "Square", "Diamond", "Butt", "Slash"];

fn mstyle_of(e: &Extra, ppt: f32) -> MStyle {
    if e.bw <= 0.0 {
        return MStyle { color: Color32::from_rgb(235, 90, 40), fill: None, w: 1.5, ppt, dash: 0, ls: 6, le: 6 };
    }
    MStyle { color: Color32::from_rgba_unmultiplied(e.color.r(), e.color.g(), e.color.b(), e.alpha), fill: e.bg, w: e.bw, ppt, dash: e.dash, ls: e.ls, le: e.le }
}

fn mend_shape(p: &egui::Painter, tip: Pos2, out: Vec2, style: u8, st: &MStyle) {
    if style == 0 {
        return;
    }
    let wpx = (st.w * st.ppt).max(1.0);
    let stroke = Stroke::new(wpx, st.color);
    let s = (st.w * 4.0).max(6.0) * st.ppt;
    let u = out;
    let n = Vec2::new(-u.y, u.x);
    let rot = |v: Vec2, t: f32| Vec2::new(v.x * t.cos() - v.y * t.sin(), v.x * t.sin() + v.y * t.cos());
    let fill = st.fill.map(|f| Color32::from_rgba_unmultiplied(f.r(), f.g(), f.b(), st.color.a())).unwrap_or(Color32::TRANSPARENT);
    match style {
        1 | 2 => {
            let a = tip + rot(-u, 0.45) * s;
            let b = tip + rot(-u, -0.45) * s;
            if style == 1 {
                p.line_segment([a, tip], stroke);
                p.line_segment([tip, b], stroke);
            } else {
                p.add(egui::Shape::convex_polygon(vec![tip, a, b], fill, stroke));
            }
        }
        3 => { p.circle(tip, s * 0.4, fill, stroke); }
        4 => {
            let h = s * 0.4;
            p.add(egui::Shape::convex_polygon(vec![tip + u * h + n * h, tip + u * h - n * h, tip - u * h - n * h, tip - u * h + n * h], fill, stroke));
        }
        5 => {
            let h = s * 0.5;
            p.add(egui::Shape::convex_polygon(vec![tip + u * h, tip + n * h, tip - u * h, tip - n * h], fill, stroke));
        }
        6 => { p.line_segment([tip + n * s * 0.9, tip - n * s * 0.9], stroke); }
        _ => {
            // 0.7071 is 1/sqrt(2) rounded to four places on purpose: the exact constant draws a very slightly
            // different mitre, and the arrowheads are calibrated against this one
            #[allow(clippy::approx_constant)]
            let d = (u + n) * 0.7071 * s * 0.7;
            p.line_segment([tip + d, tip - d], stroke);
        }
    }
}

fn draw_measure(p: &egui::Painter, a: Pos2, b: Pos2, label: &str, st: &MStyle) {
    let col = st.color;
    let wpx = (st.w * st.ppt).max(1.0);
    let stroke = Stroke::new(wpx, col);
    let d = b - a;
    let len = d.length();
    if st.dash == 0 || len < 1.0 {
        p.line_segment([a, b], stroke);
    } else {
        let (on, off) = if st.dash == 1 { (wpx * 3.0 + 3.0, wpx * 2.0 + 2.0) } else { (wpx.max(1.0), wpx * 2.0 + 2.0) };
        let u = d / len;
        let mut t = 0.0;
        while t < len {
            let e = (t + on).min(len);
            p.line_segment([a + u * t, a + u * e], stroke);
            t += on + off;
        }
    }
    if len > 1.0 {
        let u = d / len;
        mend_shape(p, a, -u, st.ls, st);
        mend_shape(p, b, u, st.le, st);
    }
    let m = a + d * 0.5;
    let solid = Color32::from_rgb(col.r(), col.g(), col.b());
    let lum = (col.r() as u32 * 3 + col.g() as u32 * 6 + col.b() as u32) / 10;
    let tc = if lum > 185 { Color32::from_rgb(30, 30, 36) } else { Color32::WHITE };
    let g = p.layout_no_wrap(label.to_string(), FontId::proportional(12.0), tc);
    let rr = Rect::from_center_size(m, g.size() + Vec2::new(12.0, 6.0));
    p.rect_filled(rr, Rounding::same(6.0), solid);
    p.galley(rr.center() - g.size() * 0.5, g, tc);
}

/// Local civil date (year, month, day) from the OS clock, no external crates.
#[cfg(target_os = "windows")]
fn local_ymd() -> (i32, u32, u32) {
    #[repr(C)]
    struct SysTime {
        year: u16,
        month: u16,
        dow: u16,
        day: u16,
        hour: u16,
        min: u16,
        sec: u16,
        ms: u16,
    }
    extern "C" {
        fn GetLocalTime(out: *mut SysTime);
    }
    let mut st = SysTime { year: 1970, month: 1, dow: 0, day: 1, hour: 0, min: 0, sec: 0, ms: 0 };
    unsafe { GetLocalTime(&mut st) };
    if st.year < 1970 || st.month == 0 || st.month > 12 || st.day == 0 || st.day > 31 {
        return (1970, 1, 1);
    }
    (st.year as i32, st.month as u32, st.day as u32)
}

#[cfg(not(target_os = "windows"))]
fn local_ymd() -> (i32, u32, u32) {
    #[repr(C)]
    struct Tm {
        sec: i32,
        min: i32,
        hour: i32,
        mday: i32,
        mon: i32,
        year: i32,
        wday: i32,
        yday: i32,
        isdst: i32,
        gmtoff: i64,
        zone: *const u8,
    }
    extern "C" {
        fn time(t: *mut i64) -> i64;
        fn localtime_r(t: *const i64, out: *mut Tm) -> *mut Tm;
    }
    unsafe {
        let now = time(std::ptr::null_mut());
        let mut tm: Tm = std::mem::zeroed();
        if now <= 0 || localtime_r(&now, &mut tm).is_null() {
            return (1970, 1, 1);
        }
        (tm.year + 1900, (tm.mon + 1) as u32, tm.mday as u32)
    }
}

fn today_str() -> String {
    let (y, m, dd) = local_ymd();
    format!("{:02}/{:02}/{}", dd, m, y)
}

fn rs_prep(ui: &egui::Ui, key: &str, sa: egui::ScrollArea) -> egui::ScrollArea {
    if !rtl() { return sa; }
    let id = egui::Id::new(("rsb", key));
    let mut sa = sa.scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden);
    if let Some(o) = ui.ctx().data_mut(|d| d.get_temp::<f32>(id)) {
        sa = sa.vertical_scroll_offset(o);
        ui.ctx().data_mut(|d| d.remove::<f32>(id));
    }
    sa
}

/// The page view's scrollbar. It is there whenever the document is taller than the view, on the side the reading
/// direction puts it (left in Arabic, right otherwise), and it is drawn as a thin rounded thumb in the app's own
/// grey so it sits in the page area without a track frame.
fn page_bar(ui: &egui::Ui, area: Rect, out: &egui::scroll_area::ScrollAreaOutput<Rect>, id: egui::Id) {
    let vis = out.inner_rect;
    let content = out.content_size.y;
    if content <= vis.height() + 1.0 {
        return;
    }
    let range = content - vis.height();
    let th = (vis.height() * vis.height() / content).max(48.0).min(vis.height());
    let off = out.state.offset.y.clamp(0.0, range);
    // the side away from the floating toolbars (they sit at the start edge: top left in Arabic, top right in
    // English), and a little in from the frame so the thumb reads as a bar and not as part of the frame
    let x = if rtl() { area.max.x - 44.0 } else { area.min.x + 32.0 };
    let track = Rect::from_min_max(Pos2::new(x, vis.min.y + 6.0), Pos2::new(x + 12.0, vis.max.y - 6.0));
    if track.height() < th + 1.0 {
        return;
    }
    let ty = track.min.y + (track.height() - th) * (off / range);
    let thumb = Rect::from_min_size(Pos2::new(track.min.x + 2.0, ty), Vec2::new(track.width() - 4.0, th));
    let resp = ui.interact(track.expand2(Vec2::new(6.0, 0.0)), id, Sense::click_and_drag());
    if resp.dragged() || resp.clicked() {
        if let Some(p) = resp.interact_pointer_pos() {
            let f = ((p.y - track.min.y - th / 2.0) / (track.height() - th).max(1.0)).clamp(0.0, 1.0);
            ui.ctx().data_mut(|dd| dd.insert_temp(id, f * range));
            ui.ctx().request_repaint();
        }
    }
    let hot = resp.dragged() || resp.hovered();
    let col = match (theme() == 1, hot) {
        (true, false) => Color32::from_gray(132),
        (true, true) => Color32::from_gray(96),
        (false, false) => Color32::from_gray(118),
        (false, true) => Color32::from_gray(162),
    };
    let p = ui.painter().with_clip_rect(area);
    // a very quiet track: it is what tells this bar apart from the pages panel's bare thumb beside it
    p.rect_filled(track, Rounding::same(6.0), Color32::from_gray(150).linear_multiply(0.70));
    p.rect_filled(thumb, Rounding::same(4.0), col);
}

fn rs_bar<R>(ui: &mut egui::Ui, key: &str, bar: Rect, out: &egui::scroll_area::ScrollAreaOutput<R>) {
    let vis = out.inner_rect;
    let content = out.content_size.y;
    if content <= vis.height() + 1.0 { return; }
    let id = egui::Id::new(("rsb", key));
    let track = Rect::from_min_max(Pos2::new(bar.min.x + 2.0, vis.min.y), Pos2::new(bar.min.x + 12.0, vis.max.y));
    let range = content - vis.height();
    let th = (vis.height() * vis.height() / content).max(28.0).min(vis.height());
    let off = out.state.offset.y.clamp(0.0, range);
    let ty = track.min.y + (track.height() - th) * (off / range);
    let thumb = Rect::from_min_size(Pos2::new(track.min.x, ty), Vec2::new(track.width(), th));
    let resp = ui.interact(track.expand2(Vec2::new(4.0, 0.0)), id.with("drag"), Sense::click_and_drag());
    if resp.dragged() || resp.clicked() {
        if let Some(p) = resp.interact_pointer_pos() {
            let f = ((p.y - track.min.y - th / 2.0) / (track.height() - th).max(1.0)).clamp(0.0, 1.0);
            ui.ctx().data_mut(|d| d.insert_temp(id, f * range));
            ui.ctx().request_repaint();
        }
    }
    let col = if resp.dragged() || resp.hovered() { Color32::from_gray(170) } else { Color32::from_gray(110) };
    ui.painter().rect_filled(thumb, Rounding::same(5.0), col);
}

fn rs_show<R>(ui: &mut egui::Ui, key: &str, sa: egui::ScrollArea, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    if !rtl() { return sa.show(ui, add).inner; }
    let full = ui.available_rect_before_wrap();
    let inner = Rect::from_min_max(Pos2::new(full.min.x + 16.0, full.min.y), full.max);
    let sa = rs_prep(ui, key, sa);
    ui.allocate_new_ui(egui::UiBuilder::new().max_rect(inner), |ui| {
        let out = sa.show(ui, add);
        let r = out.inner_rect;
        rs_bar(ui, key, full, &out);
        let _ = r;
        out.inner
    }).inner
}

fn rs_rows<R>(ui: &mut egui::Ui, key: &str, sa: egui::ScrollArea, rh: f32, n: usize, add: impl FnOnce(&mut egui::Ui, std::ops::Range<usize>) -> R) -> R {
    if !rtl() { return sa.show_rows(ui, rh, n, add).inner; }
    let full = ui.available_rect_before_wrap();
    let inner = Rect::from_min_max(Pos2::new(full.min.x + 16.0, full.min.y), full.max);
    let sa = rs_prep(ui, key, sa);
    ui.allocate_new_ui(egui::UiBuilder::new().max_rect(inner), |ui| {
        let out = sa.show_rows(ui, rh, n, add);
        rs_bar(ui, key, full, &out);
        out.inner
    }).inner
}

/// Caret after an arrow key in a text box: one visual step, following the reading direction of the line.
fn tb_move(ctx: &egui::Context, ex: &Extra, caret: usize, kf: f32, page_w: f32, right: bool) -> usize {
    let max_w_pt = wrap_max_pt(page_w / kf, ex);
    let fid = text_fid((ex.size * kf).max(4.0), ex.fam);
    let (li, col) = line_col_of(&ex.text, caret);
    let wl = AR_FACE.with(|f| wrapped_lines(ex, max_w_pt, f.as_ref()));
    let mut row = 0usize;
    for (k, w) in wl.iter().enumerate() {
        if w.log_line < li || (w.log_line == li && w.start <= col) {
            row = k;
        }
    }
    let w = &wl[row];
    let log_line = ex.text.split('\n').nth(w.log_line).unwrap_or("");
    let seg: String = log_line.chars().skip(w.start).take(w.len).collect();
    let rtl = arabic::has_arabic(&seg);
    let col_in = col.saturating_sub(w.start);
    match aredit::seg_step(ctx, &fid, &seg, rtl, col_in, right) {
        Some(nc) => caret_of_line_col(&ex.text, w.log_line, w.start + nc),
        None => {
            let total = ex.text.chars().count();
            if right != rtl { (caret + 1).min(total) } else { caret.saturating_sub(1) }
        }
    }
}
