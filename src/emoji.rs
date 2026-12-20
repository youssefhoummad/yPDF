//! Emoji stickers drawn at run time from the system emoji font (Segoe UI Emoji on Windows). No emoji font is
//! bundled in the program. Colour glyphs of the COLR/CPAL kind are rasterised here into an RGBA bitmap.
//! Experimental: the Windows font path has never been run on real Windows.
use ab_glyph_rasterizer::{point, Rasterizer};
use ttf_parser::{colr, GlyphId, RgbaColor};

pub const EMOJI: &[(u32, &str)] = &[
    (0x1F600, "grinning face smile happy"), (0x1F603, "smiley happy"), (0x1F604, "smile happy eyes"), (0x1F601, "beaming grin"),
    (0x1F606, "laughing squint"), (0x1F605, "sweat smile"), (0x1F923, "rofl laugh rolling"), (0x1F602, "joy tears laugh"),
    (0x1F642, "slightly smiling"), (0x1F643, "upside down"), (0x1F609, "wink"), (0x1F60A, "blush smile"),
    (0x1F607, "angel innocent halo"), (0x1F970, "love hearts face"), (0x1F60D, "heart eyes love"), (0x1F929, "star struck wow"),
    (0x1F618, "kiss blow"), (0x1F617, "kissing"), (0x1F60B, "yum tasty"), (0x1F61B, "tongue"), (0x1F61C, "wink tongue silly"),
    (0x1F92A, "zany crazy"), (0x1F917, "hug hugging"), (0x1F914, "thinking hmm"), (0x1F928, "raised eyebrow doubt"),
    (0x1F610, "neutral"), (0x1F611, "expressionless"), (0x1F636, "no mouth silent"), (0x1F60F, "smirk"), (0x1F612, "unamused"),
    (0x1F644, "eye roll"), (0x1F62C, "grimace"), (0x1F60C, "relieved"), (0x1F614, "pensive sad"), (0x1F634, "sleeping zzz"),
    (0x1F637, "mask sick"), (0x1F912, "thermometer sick fever"), (0x1F975, "hot face"), (0x1F976, "cold freezing"),
    (0x1F635, "dizzy"), (0x1F920, "cowboy"), (0x1F60E, "cool sunglasses"), (0x1F913, "nerd glasses"), (0x1F615, "confused"),
    (0x1F61F, "worried"), (0x1F641, "frown"), (0x1F62E, "open mouth surprised"), (0x1F632, "astonished"), (0x1F633, "flushed"),
    (0x1F97A, "pleading puppy eyes"), (0x1F622, "cry sad tear"), (0x1F62D, "sob loud cry"), (0x1F631, "scream fear"),
    (0x1F616, "confounded"), (0x1F61E, "disappointed"), (0x1F629, "weary tired"), (0x1F624, "triumph steam"), (0x1F621, "angry red"),
    (0x1F620, "angry"), (0x1F92C, "swearing cursing"), (0x1F608, "devil smiling imp"), (0x1F480, "skull death"), (0x1F4A9, "poop"),
    (0x1F921, "clown"), (0x1F47B, "ghost"), (0x1F47D, "alien"), (0x1F916, "robot"), (0x1F63A, "cat smile"), (0x1F63B, "cat heart eyes"),
    (0x1F44D, "thumbs up like yes approve"), (0x1F44E, "thumbs down dislike no"), (0x1F44C, "ok hand"), (0x270C, "victory peace"),
    (0x1F91E, "fingers crossed luck"), (0x1F44F, "clap applause"), (0x1F64C, "raised hands celebrate"), (0x1F64F, "pray thanks please folded hands"),
    (0x1F4AA, "muscle strong flexed biceps"), (0x1F448, "point left"), (0x1F449, "point right"), (0x1F446, "point up"), (0x1F447, "point down"),
    (0x261D, "index up"), (0x270B, "raised hand stop"), (0x1F44B, "wave hello bye"), (0x1F91D, "handshake deal"), (0x270D, "writing hand"),
    (0x1F440, "eyes look"), (0x1F9E0, "brain"), (0x1F441, "eye"),
    (0x2764, "red heart love"), (0x1F9E1, "orange heart"), (0x1F49B, "yellow heart"), (0x1F49A, "green heart"), (0x1F499, "blue heart"),
    (0x1F49C, "purple heart"), (0x1F5A4, "black heart"), (0x1F494, "broken heart"), (0x1F495, "two hearts"), (0x1F496, "sparkling heart"),
    (0x1F525, "fire hot lit"), (0x2728, "sparkles"), (0x1F31F, "glowing star"), (0x2B50, "star"), (0x1F4A5, "boom collision"),
    (0x1F4AF, "hundred perfect score"), (0x1F389, "party popper celebration tada"), (0x1F38A, "confetti ball"), (0x1F381, "gift present"),
    (0x1F3C6, "trophy winner"), (0x1F947, "gold medal first"), (0x1F3AF, "bullseye target"), (0x1F4A1, "light bulb idea"),
    (0x2705, "check mark done yes"), (0x274C, "cross mark no wrong"), (0x2757, "exclamation important"), (0x2753, "question"),
    (0x26A0, "warning caution"), (0x1F6AB, "prohibited forbidden"), (0x1F6D1, "stop sign"), (0x1F4CC, "pushpin pin"), (0x1F4CE, "paperclip"),
    (0x1F4DD, "memo note write"), (0x1F4D6, "open book read"), (0x1F4DA, "books"), (0x1F4C5, "calendar date"), (0x1F4CA, "bar chart"),
    (0x1F4C8, "chart up increase"), (0x1F4C9, "chart down decrease"), (0x1F512, "lock locked secure"), (0x1F511, "key"), (0x1F514, "bell notification"),
    (0x1F4E7, "email mail"), (0x1F4DE, "telephone phone"), (0x1F4BB, "laptop computer"), (0x1F4F1, "mobile phone"), (0x2699, "gear settings"),
    (0x1F50D, "magnifying glass search"), (0x23F0, "alarm clock time"), (0x231B, "hourglass wait"), (0x1F4B0, "money bag"), (0x1F4B5, "dollar cash"),
    (0x2600, "sun sunny"), (0x1F324, "sun cloud"), (0x2601, "cloud"), (0x1F327, "rain cloud"), (0x26A1, "lightning bolt zap"), (0x2744, "snowflake cold"),
    (0x1F308, "rainbow"), (0x1F319, "crescent moon night"), (0x1F30D, "earth globe"), (0x1F331, "seedling plant"), (0x1F333, "tree"), (0x1F339, "rose flower"),
    (0x1F33B, "sunflower"), (0x1F34E, "apple red"), (0x1F34C, "banana"), (0x1F355, "pizza"), (0x1F354, "burger hamburger"), (0x2615, "coffee tea hot drink"),
    (0x1F382, "birthday cake"), (0x1F436, "dog puppy"), (0x1F431, "cat kitten"), (0x1F98B, "butterfly"), (0x1F697, "car"), (0x2708, "airplane plane travel"),
    (0x1F680, "rocket launch"), (0x1F3E0, "house home"), (0x1F3B5, "music note"), (0x26BD, "soccer football"), (0x1F3AE, "video game"),
];

pub fn load_font() -> Option<Vec<u8>> {
    if let Ok(p) = std::env::var("BACA_EMOJI_FONT") {
        return std::fs::read(p).ok();
    }
    let mut paths = vec![];
    if let Ok(w) = std::env::var("WINDIR") {
        paths.push(format!("{}\\Fonts\\seguiemj.ttf", w));
    }
    paths.push("C:\\Windows\\Fonts\\seguiemj.ttf".to_string());
    paths.into_iter().find_map(|p| std::fs::read(p).ok())
}

struct Path {
    segs: Vec<Seg>,
}
#[derive(Clone, Copy)]
enum Seg {
    M(f32, f32),
    L(f32, f32),
    Q(f32, f32, f32, f32),
    C(f32, f32, f32, f32, f32, f32),
    Z,
}
impl ttf_parser::OutlineBuilder for Path {
    fn move_to(&mut self, x: f32, y: f32) { self.segs.push(Seg::M(x, y)); }
    fn line_to(&mut self, x: f32, y: f32) { self.segs.push(Seg::L(x, y)); }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) { self.segs.push(Seg::Q(x1, y1, x, y)); }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) { self.segs.push(Seg::C(x1, y1, x2, y2, x, y)); }
    fn close(&mut self) { self.segs.push(Seg::Z); }
}
// Affine matrix: x' = a x + c y + e, y' = b x + d y + f
#[derive(Clone, Copy)]
struct M6 { a: f32, b: f32, c: f32, d: f32, e: f32, f: f32 }
impl M6 {
    fn mul(&self, t: &M6) -> M6 {
        M6 {
            a: self.a * t.a + self.c * t.b, b: self.b * t.a + self.d * t.b,
            c: self.a * t.c + self.c * t.d, d: self.b * t.c + self.d * t.d,
            e: self.a * t.e + self.c * t.f + self.e, f: self.b * t.e + self.d * t.f + self.f,
        }
    }
    fn apply(&self, x: f32, y: f32) -> (f32, f32) { (self.a * x + self.c * y + self.e, self.b * x + self.d * y + self.f) }
    fn inv(&self) -> Option<M6> {
        let det = self.a * self.d - self.b * self.c;
        if det.abs() < 1e-12 { return None; }
        let (a, b, c, d) = (self.d / det, -self.b / det, -self.c / det, self.a / det);
        Some(M6 { a, b, c, d, e: -(a * self.e + c * self.f), f: -(b * self.e + d * self.f) })
    }
}

fn coverage(path: &Path, m: &M6, n: usize) -> Vec<f32> {
    let mut r = Rasterizer::new(n, n);
    let tf = |x: f32, y: f32| { let (px, py) = m.apply(x, y); point(px, py) };
    let mut start = (0.0f32, 0.0f32);
    let mut cur = (0.0f32, 0.0f32);
    for s in &path.segs {
        match *s {
            Seg::M(x, y) => {
                if cur != start { r.draw_line(tf(cur.0, cur.1), tf(start.0, start.1)); }
                start = (x, y);
                cur = (x, y);
            }
            Seg::L(x, y) => { r.draw_line(tf(cur.0, cur.1), tf(x, y)); cur = (x, y); }
            Seg::Q(a, b, x, y) => { r.draw_quad(tf(cur.0, cur.1), tf(a, b), tf(x, y)); cur = (x, y); }
            Seg::C(a, b, c, d, x, y) => { r.draw_cubic(tf(cur.0, cur.1), tf(a, b), tf(c, d), tf(x, y)); cur = (x, y); }
            Seg::Z => { r.draw_line(tf(cur.0, cur.1), tf(start.0, start.1)); cur = start; }
        }
    }
    if cur != start { r.draw_line(tf(cur.0, cur.1), tf(start.0, start.1)); }
    let mut out = vec![0.0f32; n * n];
    r.for_each_pixel(|i, cov| { if i < out.len() { out[i] = cov.abs().min(1.0); } });
    out
}

struct Canvas<'a> {
    face: &'a ttf_parser::Face<'a>,
    px: usize,
    m: M6,
    mstack: Vec<M6>,
    clips: Vec<Vec<f32>>,
    layers: Vec<(colr::CompositeMode, Vec<f32>)>, // premultiplied RGBA; layers[0] is the canvas
    cur: Option<Path>,
    fills: usize,
}

fn extend_t(t: f32, e: colr::GradientExtend) -> f32 {
    match e {
        colr::GradientExtend::Pad => t.clamp(0.0, 1.0),
        colr::GradientExtend::Repeat => t - t.floor(),
        colr::GradientExtend::Reflect => {
            let u = t.rem_euclid(2.0);
            if u > 1.0 { 2.0 - u } else { u }
        }
    }
}

fn stop_color(stops: &[(f32, [f32; 4])], t: f32) -> [f32; 4] {
    // stops hold straight-alpha colours; interpolate premultiplied
    if stops.is_empty() { return [0.0; 4]; }
    let pm = |c: [f32; 4]| [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]];
    let mut out = if t <= stops[0].0 { pm(stops[0].1) } else if t >= stops[stops.len() - 1].0 { pm(stops[stops.len() - 1].1) } else {
        let mut o = pm(stops[0].1);
        for w in stops.windows(2) {
            if t >= w[0].0 && t <= w[1].0 {
                let span = (w[1].0 - w[0].0).max(1e-9);
                let k = (t - w[0].0) / span;
                let (a, b) = (pm(w[0].1), pm(w[1].1));
                o = [a[0] + (b[0] - a[0]) * k, a[1] + (b[1] - a[1]) * k, a[2] + (b[2] - a[2]) * k, a[3] + (b[3] - a[3]) * k];
                break;
            }
        }
        o
    };
    for v in out.iter_mut() { *v = v.clamp(0.0, 1.0); }
    out
}

fn col4(c: RgbaColor) -> [f32; 4] { [c.red as f32 / 255.0, c.green as f32 / 255.0, c.blue as f32 / 255.0, c.alpha as f32 / 255.0] }

fn composite(mode: colr::CompositeMode, s: [f32; 4], d: [f32; 4]) -> [f32; 4] {
    use colr::CompositeMode as C;
    let (sa, da) = (s[3], d[3]);
    let (fs, fd): (f32, f32) = match mode {
        C::Clear => (0.0, 0.0),
        C::Source => (1.0, 0.0),
        C::Destination => (0.0, 1.0),
        C::DestinationOver => (1.0 - da, 1.0),
        C::SourceIn => (da, 0.0),
        C::DestinationIn => (0.0, sa),
        C::SourceOut => (1.0 - da, 0.0),
        C::DestinationOut => (0.0, 1.0 - sa),
        C::SourceAtop => (da, 1.0 - sa),
        C::DestinationAtop => (1.0 - da, sa),
        C::Xor => (1.0 - da, 1.0 - sa),
        C::Plus => (1.0, 1.0),
        _ => (1.0, 1.0 - sa), // SourceOver and the blend modes (approximated as SourceOver)
    };
    if matches!(mode, C::Multiply | C::Screen) {
        // separable blend on premultiplied values
        let mut o = [0.0; 4];
        for i in 0..3 {
            o[i] = match mode {
                C::Multiply => s[i] * (1.0 - da) + d[i] * (1.0 - sa) + s[i] * d[i],
                _ => s[i] + d[i] - s[i] * d[i],
            };
        }
        o[3] = sa + da - sa * da;
        return o;
    }
    [
        (s[0] * fs + d[0] * fd).min(1.0), (s[1] * fs + d[1] * fd).min(1.0),
        (s[2] * fs + d[2] * fd).min(1.0), (s[3] * fs + d[3] * fd).min(1.0),
    ]
}

impl<'a> colr::Painter<'a> for Canvas<'a> {
    fn outline_glyph(&mut self, glyph_id: GlyphId) {
        let mut p = Path { segs: vec![] };
        self.cur = self.face.outline_glyph(glyph_id, &mut p).map(|_| p);
    }
    fn paint(&mut self, paint: colr::Paint<'a>) {
        let n = self.px;
        let clip = self.clips.last().cloned().unwrap_or_else(|| vec![1.0; n * n]);
        // v0 layers: a stored outline that was not turned into a clip is the region itself
        let region: Vec<f32> = match self.cur.take() {
            Some(p) => {
                let cv = coverage(&p, &self.m, n);
                cv.iter().zip(clip.iter()).map(|(a, b)| a * b).collect()
            }
            None => clip,
        };
        let inv = self.m.inv();
        // prepare per-pixel colour source
        enum Src { Solid([f32; 4]), Lin(f32, f32, f32, f32, f32, f32, colr::GradientExtend, Vec<(f32, [f32; 4])>),
                   Rad(f32, f32, f32, f32, f32, f32, colr::GradientExtend, Vec<(f32, [f32; 4])>),
                   Swp(f32, f32, f32, f32, colr::GradientExtend, Vec<(f32, [f32; 4])>) }
        let collect = |it: &mut dyn Iterator<Item = colr::ColorStop>| -> Vec<(f32, [f32; 4])> {
            let mut v: Vec<(f32, [f32; 4])> = it.map(|s| (s.stop_offset, col4(s.color))).collect();
            v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            v
        };
        let src = match paint {
            colr::Paint::Solid(c) => Src::Solid(col4(c)),
            colr::Paint::LinearGradient(g) => {
                let st = collect(&mut g.stops(0, &[]));
                Src::Lin(g.x0, g.y0, g.x1, g.y1, g.x2, g.y2, g.extend, st)
            }
            colr::Paint::RadialGradient(g) => {
                let st = collect(&mut g.stops(0, &[]));
                Src::Rad(g.x0, g.y0, g.r0, g.x1, g.y1, g.r1, g.extend, st)
            }
            colr::Paint::SweepGradient(g) => {
                let st = collect(&mut g.stops(0, &[]));
                Src::Swp(g.center_x, g.center_y, g.start_angle, g.end_angle, g.extend, st)
            }
        };
        let top = self.layers.len() - 1;
        for py in 0..n {
            for pxl in 0..n {
                let i = py * n + pxl;
                let cov = region[i];
                if cov <= 0.0 { continue; }
                let col: [f32; 4] = match &src {
                    Src::Solid(c) => [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]],
                    other => {
                        let Some(iv) = inv else { continue };
                        let (x, y) = iv.apply(pxl as f32 + 0.5, py as f32 + 0.5);
                        match other {
                            Src::Lin(x0, y0, x1, y1, x2, y2, ext, st) => {
                                let (dx, dy) = (x1 - x0, y1 - y0);
                                let (ex, ey) = (x2 - x0, y2 - y0);
                                let ee = ex * ex + ey * ey;
                                let (vx, vy) = if ee > 1e-9 { let k = (dx * ex + dy * ey) / ee; (dx - ex * k, dy - ey * k) } else { (dx, dy) };
                                let vv = vx * vx + vy * vy;
                                let t = if vv > 1e-9 { ((x - x0) * vx + (y - y0) * vy) / vv } else { 0.0 };
                                stop_color(st, extend_t(t, *ext))
                            }
                            Src::Rad(x0, y0, r0, x1, y1, r1, ext, st) => {
                                let (cdx, cdy, dr) = (x1 - x0, y1 - y0, r1 - r0);
                                let (px_, py_) = (x - x0, y - y0);
                                let a = cdx * cdx + cdy * cdy - dr * dr;
                                let b = px_ * cdx + py_ * cdy + r0 * dr;
                                let c = px_ * px_ + py_ * py_ - r0 * r0;
                                let mut best: Option<f32> = None;
                                if a.abs() < 1e-9 {
                                    if b.abs() > 1e-9 { let s = c / (2.0 * b); if r0 + s * dr >= 0.0 { best = Some(s); } }
                                } else {
                                    let disc = b * b - a * c;
                                    if disc >= 0.0 {
                                        let sq = disc.sqrt();
                                        let (s1, s2) = ((b + sq) / a, (b - sq) / a);
                                        let (hi, lo) = if s1 > s2 { (s1, s2) } else { (s2, s1) };
                                        if r0 + hi * dr >= 0.0 { best = Some(hi); } else if r0 + lo * dr >= 0.0 { best = Some(lo); }
                                    }
                                }
                                match best { Some(s) => stop_color(st, extend_t(s, *ext)), None => continue }
                            }
                            Src::Swp(cx, cy, sa, ea, ext, st) => {
                                // angles are F2Dot14 where 1.0 = 180 degrees; counter-clockwise in a y-up space
                                let ang = (-(y - cy)).atan2(x - cx).to_degrees();
                                let ang = if ang < 0.0 { ang + 360.0 } else { ang };
                                let (s0, e0) = (sa * 180.0, ea * 180.0);
                                let span = e0 - s0;
                                let t = if span.abs() < 1e-6 { 0.0 } else {
                                    let mut a2 = ang - s0.rem_euclid(360.0);
                                    if a2 < 0.0 { a2 += 360.0 }
                                    a2 / span
                                };
                                stop_color(st, extend_t(t, *ext))
                            }
                            Src::Solid(_) => unreachable!(),
                        }
                    }
                };
                let s = [col[0] * cov, col[1] * cov, col[2] * cov, col[3] * cov];
                let o = i * 4;
                let buf = &mut self.layers[top].1;
                let d = [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]];
                let r = composite(colr::CompositeMode::SourceOver, s, d);
                buf[o..o + 4].copy_from_slice(&r);
            }
        }
        self.fills += 1;
    }
    fn push_clip(&mut self) {
        let n = self.px;
        let prev = self.clips.last().cloned().unwrap_or_else(|| vec![1.0; n * n]);
        let cv = match self.cur.take() {
            Some(p) => coverage(&p, &self.m, n),
            None => vec![0.0; n * n],
        };
        self.clips.push(cv.iter().zip(prev.iter()).map(|(a, b)| a * b).collect());
    }
    fn push_clip_box(&mut self, b: colr::ClipBox) {
        let n = self.px;
        let prev = self.clips.last().cloned().unwrap_or_else(|| vec![1.0; n * n]);
        let p = Path { segs: vec![Seg::M(b.x_min, b.y_min), Seg::L(b.x_max, b.y_min), Seg::L(b.x_max, b.y_max), Seg::L(b.x_min, b.y_max), Seg::Z] };
        let cv = coverage(&p, &self.m, n);
        self.clips.push(cv.iter().zip(prev.iter()).map(|(a, b)| a * b).collect());
    }
    fn pop_clip(&mut self) { self.clips.pop(); }
    fn push_layer(&mut self, mode: colr::CompositeMode) {
        self.layers.push((mode, vec![0.0; self.px * self.px * 4]));
    }
    fn pop_layer(&mut self) {
        if self.layers.len() < 2 { return; }
        let (mode, src) = self.layers.pop().unwrap();
        let dst = &mut self.layers.last_mut().unwrap().1;
        for i in 0..self.px * self.px {
            let o = i * 4;
            let s = [src[o], src[o + 1], src[o + 2], src[o + 3]];
            let d = [dst[o], dst[o + 1], dst[o + 2], dst[o + 3]];
            let r = composite(mode, s, d);
            dst[o..o + 4].copy_from_slice(&r);
        }
    }
    fn push_transform(&mut self, t: ttf_parser::Transform) {
        self.mstack.push(self.m);
        self.m = self.m.mul(&M6 { a: t.a, b: t.b, c: t.c, d: t.d, e: t.e, f: t.f });
    }
    fn pop_transform(&mut self) {
        if let Some(m) = self.mstack.pop() { self.m = m; }
    }
}

/// Straight-alpha RGBA, `px` x `px`. None when the font has no colour glyph for the character.
/// Handles COLR v0 and v1 (solid, linear/radial/sweep gradients, transforms, clips, layers).
pub fn render(font: &[u8], cp: u32, px: usize) -> Option<Vec<u8>> {
    let face = ttf_parser::Face::parse(font, 0).ok()?;
    let ch = char::from_u32(cp)?;
    let gid = face.glyph_index(ch)?;
    let upm = face.units_per_em() as f32;
    let adv = face.glyph_hor_advance(gid).map(|a| a as f32).unwrap_or(upm).max(1.0);
    let em = adv.max(upm * 0.9);
    let scale = px as f32 * 0.94 / em;
    let asc = face.ascender() as f32;
    let desc = face.descender() as f32;
    let hgt = (asc - desc).max(1.0) * scale;
    let oy = (px as f32 - hgt) / 2.0 + asc * scale;
    let ox = (px as f32 - adv * scale) / 2.0;
    let m = M6 { a: scale, b: 0.0, c: 0.0, d: -scale, e: ox, f: oy };
    let mut cv = Canvas { face: &face, px, m, mstack: vec![], clips: vec![], layers: vec![(colr::CompositeMode::SourceOver, vec![0.0; px * px * 4])], cur: None, fills: 0 };
    face.paint_color_glyph(gid, 0, RgbaColor::new(0, 0, 0, 255), &mut cv)?;
    while cv.layers.len() > 1 { colr::Painter::pop_layer(&mut cv); }
    if cv.fills == 0 { return None; }
    let pix = &cv.layers[0].1;
    let mut out = vec![0u8; px * px * 4];
    for i in 0..px * px {
        let a = pix[i * 4 + 3];
        if a > 0.0 {
            for c in 0..3 {
                out[i * 4 + c] = ((pix[i * 4 + c] / a).clamp(0.0, 1.0) * 255.0).round() as u8;
            }
            out[i * 4 + 3] = (a.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn dump_grid() {
        // a debug helper, not a test of the app: it dumps a grid of the emoji font to /tmp and skips
        // when that font is not there, the way the pdfium tests skip without pdfium
        let Ok(font) = std::fs::read("/tmp/colr1.ttf") else { return };
        let Ok(face) = ttf_parser::Face::parse(&font, 0) else { return };
        let Some(cmap) = face.tables().cmap else { return };
        let mut cps = vec![];
        for t in cmap.subtables { t.codepoints(|c| cps.push(c)); }
        cps.sort(); cps.dedup();
        let (cols, px) = (16usize, 64usize);
        let rows = (cps.len().min(224) + cols - 1) / cols;
        let mut img = vec![255u8; cols * px * rows * px * 3];
        let mut ok = 0;
        for (k, cp) in cps.iter().take(224).enumerate() {
            if let Some(b) = super::render(&font, *cp, px) {
                ok += 1;
                let (gx, gy) = ((k % cols) * px, (k / cols) * px);
                for y in 0..px { for x in 0..px {
                    let s = (y * px + x) * 4; let a = b[s + 3] as f32 / 255.0;
                    let d = ((gy + y) * cols * px + gx + x) * 3;
                    for c in 0..3 { img[d + c] = (b[s + c] as f32 * a + 255.0 * (1.0 - a)) as u8; }
                }}
            }
        }
        let mut out = format!("P6\n{} {}\n255\n", cols * px, rows * px).into_bytes();
        out.extend(img);
        let _ = std::fs::write("/tmp/grid.ppm", out);
        eprintln!("rendered {}/{}", ok, cps.len().min(224));
    }
}
