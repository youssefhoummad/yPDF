//! Turns typed text or a picture of a signature into pen strokes: a 1-pixel skeleton of the dark pixels,
//! traced into polylines. The strokes then behave like any other drawn ink.
use ab_glyph_rasterizer::{point, Rasterizer};

pub struct Bits {
    pub w: usize,
    pub h: usize,
    pub on: Vec<bool>,
}

struct Pth {
    sx: f32,
    sy: f32,
    cx: f32,
    cy: f32,
    scale: f32,
    ox: f32,
    oy: f32,
    r: Rasterizer,
}
impl Pth {
    fn t(&self, x: f32, y: f32) -> ab_glyph_rasterizer::Point {
        point(self.ox + x * self.scale, self.oy - y * self.scale)
    }
}
impl ttf_parser::OutlineBuilder for Pth {
    fn move_to(&mut self, x: f32, y: f32) {
        self.close_open();
        self.sx = x;
        self.sy = y;
        self.cx = x;
        self.cy = y;
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let (a, b) = (self.t(self.cx, self.cy), self.t(x, y));
        self.r.draw_line(a, b);
        self.cx = x;
        self.cy = y;
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (a, b, c) = (self.t(self.cx, self.cy), self.t(x1, y1), self.t(x, y));
        self.r.draw_quad(a, b, c);
        self.cx = x;
        self.cy = y;
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (a, b, c, d) = (self.t(self.cx, self.cy), self.t(x1, y1), self.t(x2, y2), self.t(x, y));
        self.r.draw_cubic(a, b, c, d);
        self.cx = x;
        self.cy = y;
    }
    fn close(&mut self) {
        self.close_open();
    }
}
impl Pth {
    fn close_open(&mut self) {
        if (self.cx, self.cy) != (self.sx, self.sy) {
            let (a, b) = (self.t(self.cx, self.cy), self.t(self.sx, self.sy));
            self.r.draw_line(a, b);
            self.cx = self.sx;
            self.cy = self.sy;
        }
    }
}

/// Dark pixels of `text` set in `font` (shaped, so Arabic joins and Latin script fonts connect), about `px_h` tall.
pub fn text_bits(font: &[u8], text: &str, px_h: f32) -> Option<Bits> {
    let face = ttf_parser::Face::parse(font, 0).ok()?;
    let rb = rustybuzz::Face::from_slice(font, 0)?;
    let upm = face.units_per_em() as f32;
    let scale = px_h * 0.7 / upm;
    let rtl = text.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c) || ('\u{0750}'..='\u{077F}').contains(&c));
    let mut buf = rustybuzz::UnicodeBuffer::new();
    buf.push_str(text);
    buf.set_direction(if rtl { rustybuzz::Direction::RightToLeft } else { rustybuzz::Direction::LeftToRight });
    let out = rustybuzz::shape(&rb, &[], buf);
    let total: f32 = out.glyph_positions().iter().map(|p| p.x_advance as f32).sum::<f32>() * scale;
    let pad = px_h * 0.25;
    let w = (total + pad * 2.0).ceil().max(8.0) as usize;
    let h = (px_h * 1.3).ceil() as usize;
    if w > 4000 {
        return None;
    }
    let base = px_h * 0.85;
    let mut pen = pad;
    let mut r = Rasterizer::new(w, h);
    let mut any = false;
    for (g, p) in out.glyph_infos().iter().zip(out.glyph_positions().iter()) {
        let mut pt = Pth { sx: 0.0, sy: 0.0, cx: 0.0, cy: 0.0, scale, ox: pen + p.x_offset as f32 * scale, oy: base - p.y_offset as f32 * scale, r: Rasterizer::new(w, h) };
        if face.outline_glyph(ttf_parser::GlyphId(g.glyph_id as u16), &mut pt).is_some() {
            pt.close_open();
            // merge this glyph's coverage
            let mut cov = vec![0.0f32; w * h];
            pt.r.for_each_pixel(|i, c| { if i < cov.len() { cov[i] = c.abs().min(1.0); } });
            let _ = &mut r;
            ACC.with(|a| {
                let mut a = a.borrow_mut();
                if a.len() != w * h { *a = vec![0.0; w * h]; }
                for (d, s) in a.iter_mut().zip(cov.iter()) { if *s > *d { *d = *s; } }
            });
            any = true;
        }
        pen += p.x_advance as f32 * scale;
    }
    let acc = ACC.with(|a| std::mem::take(&mut *a.borrow_mut()));
    if !any || acc.len() != w * h {
        return None;
    }
    Some(Bits { w, h, on: acc.iter().map(|c| *c > 0.5).collect() })
}

thread_local! {
    static ACC: std::cell::RefCell<Vec<f32>> = std::cell::RefCell::new(vec![]);
}

/// Dark pixels of a picture: anything clearly darker than the (white) paper and not transparent.
pub fn image_bits(rgba: &[u8], w: usize, h: usize) -> Bits {
    let mut on = vec![false; w * h];
    // paper level: the bright end of the picture
    let mut hist = [0usize; 256];
    for q in rgba.chunks(4).take(w * h) {
        let a = q[3] as f32 / 255.0;
        let l = ((q[0] as u32 * 3 + q[1] as u32 * 6 + q[2] as u32) / 10) as f32;
        let l = (l * a + 255.0 * (1.0 - a)) as usize;
        hist[l.min(255)] += 1;
    }
    let total: usize = hist.iter().sum();
    let mut acc = 0;
    let mut paper = 255usize;
    for (i, c) in hist.iter().enumerate().rev() {
        acc += c;
        if acc * 100 >= total * 40 {
            paper = i;
            break;
        }
    }
    let thr = (paper as f32 * 0.62) as u32;
    for (i, q) in rgba.chunks(4).take(w * h).enumerate() {
        let a = q[3] as f32 / 255.0;
        let l = ((q[0] as u32 * 3 + q[1] as u32 * 6 + q[2] as u32) / 10) as f32;
        let l = (l * a + 255.0 * (1.0 - a)) as u32;
        on[i] = l < thr;
    }
    Bits { w, h, on }
}

/// Zhang-Suen thinning. Returns the skeleton and the pen thickness in pixels.
fn thin(b: &Bits) -> (Vec<bool>, f32) {
    let (w, h) = (b.w + 4, b.h + 4);
    let mut g = vec![false; w * h];
    let mut area = 0usize;
    for y in 0..b.h {
        for x in 0..b.w {
            if b.on[y * b.w + x] {
                g[(y + 2) * w + x + 2] = true;
                area += 1;
            }
        }
    }
    let nb = |g: &Vec<bool>, i: usize| -> [bool; 8] {
        [g[i - w], g[i - w + 1], g[i + 1], g[i + w + 1], g[i + w], g[i + w - 1], g[i - 1], g[i - w - 1]]
    };
    loop {
        let mut changed = false;
        for pass in 0..2 {
            let mut del = vec![];
            for y in 1..h - 1 {
                for x in 1..w - 1 {
                    let i = y * w + x;
                    if !g[i] {
                        continue;
                    }
                    let n = nb(&g, i);
                    let c = n.iter().filter(|v| **v).count();
                    if !(2..=6).contains(&c) {
                        continue;
                    }
                    let mut t = 0;
                    for k in 0..8 {
                        if !n[k] && n[(k + 1) % 8] {
                            t += 1;
                        }
                    }
                    if t != 1 {
                        continue;
                    }
                    let (p2, p4, p6, p8) = (n[0], n[2], n[4], n[6]);
                    let ok = if pass == 0 { !(p2 && p4 && p6) && !(p4 && p6 && p8) } else { !(p2 && p4 && p8) && !(p2 && p6 && p8) };
                    if ok {
                        del.push(i);
                    }
                }
            }
            if !del.is_empty() {
                changed = true;
                for i in del {
                    g[i] = false;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let len = g.iter().filter(|v| **v).count().max(1);
    (g, area as f32 / len as f32)
}

fn rdp(p: &[(f32, f32)], eps: f32, out: &mut Vec<(f32, f32)>) {
    if p.len() < 3 {
        out.extend_from_slice(p);
        return;
    }
    let (a, b) = (p[0], p[p.len() - 1]);
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let l = (dx * dx + dy * dy).sqrt().max(1e-6);
    let (mut mi, mut md) = (0, 0.0f32);
    for (i, q) in p.iter().enumerate().skip(1).take(p.len() - 2) {
        let d = ((q.0 - a.0) * dy - (q.1 - a.1) * dx).abs() / l;
        if d > md {
            md = d;
            mi = i;
        }
    }
    if md > eps {
        let mut l1 = vec![];
        rdp(&p[..=mi], eps, &mut l1);
        l1.pop();
        out.extend(l1);
        rdp(&p[mi..], eps, out);
    } else {
        out.push(a);
        out.push(b);
    }
}

/// Pen strokes (pixel coordinates) and the pen thickness in pixels.
pub fn strokes(b: &Bits) -> (Vec<Vec<(f32, f32)>>, f32) {
    let (g, thick) = thin(b);
    let (w, h) = (b.w + 4, b.h + 4);
    let neigh = |i: usize| -> Vec<usize> {
        let (x, y) = ((i % w) as i32, (i / w) as i32);
        let mut v = vec![];
        for dy in -1i32..=1 {
            for dx in -1i32..=1 {
                if (dx, dy) == (0, 0) {
                    continue;
                }
                let (nx, ny) = (x + dx, y + dy);
                if nx >= 0 && ny >= 0 && (nx as usize) < w && (ny as usize) < h && g[ny as usize * w + nx as usize] {
                    v.push(ny as usize * w + nx as usize);
                }
            }
        }
        // prefer 4-neighbours: drop a diagonal neighbour that is also reachable through a 4-neighbour
        let four: Vec<usize> = v.iter().cloned().filter(|j| (*j as i64 - i as i64).abs() == 1 || (*j as i64 - i as i64).abs() == w as i64).collect();
        v.retain(|j| {
            let diag = !((*j as i64 - i as i64).abs() == 1 || (*j as i64 - i as i64).abs() == w as i64);
            !diag || !four.iter().any(|f| neigh_adj(*f, *j, w))
        });
        v
    };
    let deg: Vec<usize> = (0..w * h).map(|i| if g[i] { neigh(i).len() } else { 0 }).collect();
    let mut used: std::collections::HashSet<(usize, usize)> = std::collections::HashSet::new();
    let mut out: Vec<Vec<(f32, f32)>> = vec![];
    let pt = |i: usize| ((i % w) as f32 - 2.0 + 0.5, (i / w) as f32 - 2.0 + 0.5);
    let walk = |start: usize, first: usize, used: &mut std::collections::HashSet<(usize, usize)>| -> Vec<(f32, f32)> {
        let mut path = vec![pt(start)];
        let (mut prev, mut cur) = (start, first);
        used.insert((start, first));
        used.insert((first, start));
        loop {
            path.push(pt(cur));
            if deg[cur] != 2 {
                break;
            }
            let nx = neigh(cur).into_iter().find(|j| *j != prev && !used.contains(&(cur, *j)));
            let Some(nx) = nx else { break };
            used.insert((cur, nx));
            used.insert((nx, cur));
            prev = cur;
            cur = nx;
            if cur == start {
                path.push(pt(cur));
                break;
            }
        }
        path
    };
    for i in 0..w * h {
        if g[i] && deg[i] != 2 {
            for j in neigh(i) {
                if !used.contains(&(i, j)) {
                    out.push(walk(i, j, &mut used));
                }
            }
        }
    }
    for i in 0..w * h {
        if g[i] && deg[i] == 2 {
            for j in neigh(i) {
                if !used.contains(&(i, j)) {
                    out.push(walk(i, j, &mut used));
                }
            }
        }
    }
    let mut res: Vec<Vec<(f32, f32)>> = vec![];
    for p in out {
        if p.len() < 3 {
            continue;
        }
        let mut s = vec![];
        if p.len() > 6 && p[0] == p[p.len() - 1] {
            let m = p.len() / 2;
            let mut s1 = vec![];
            rdp(&p[..=m], 0.9, &mut s1);
            let mut s2 = vec![];
            rdp(&p[m..], 0.9, &mut s2);
            s1.extend(s2.into_iter().skip(1));
            s = s1;
        } else {
            rdp(&p, 0.9, &mut s);
        }
        s.dedup();
        if s.len() >= 2 {
            res.push(s);
        }
    }
    (res, thick.max(1.0))
}

fn neigh_adj(a: usize, b: usize, w: usize) -> bool {
    let (ax, ay, bx, by) = ((a % w) as i32, (a / w) as i32, (b % w) as i32, (b / w) as i32);
    (ax - bx).abs() <= 1 && (ay - by).abs() <= 1 && a != b
}
