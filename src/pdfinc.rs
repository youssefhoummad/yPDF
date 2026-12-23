//! Minimal PDF reader and incremental writer. Standard annotations only, written as an appended update
//! so the original bytes (and digital signatures) stay untouched.
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub enum Obj {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Name(String),
    Str(Vec<u8>),
    Arr(Vec<Obj>),
    Dict(Vec<(String, Obj)>),
    Ref(u32, u16),
    Stream(Vec<(String, Obj)>, Vec<u8>),
}

impl Obj {
    pub fn get(&self, k: &str) -> Option<&Obj> {
        match self {
            Obj::Dict(d) | Obj::Stream(d, _) => d.iter().find(|(n, _)| n == k).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn name(&self) -> Option<&str> {
        if let Obj::Name(n) = self { Some(n) } else { None }
    }
    pub fn int(&self) -> Option<i64> {
        match self {
            Obj::Int(i) => Some(*i),
            Obj::Real(r) => Some(*r as i64),
            _ => None,
        }
    }
    pub fn arr(&self) -> Option<&Vec<Obj>> {
        if let Obj::Arr(a) = self { Some(a) } else { None }
    }
    pub fn num(&self) -> Option<f64> {
        match self {
            Obj::Int(i) => Some(*i as f64),
            Obj::Real(r) => Some(*r),
            _ => None,
        }
    }
}

pub fn name_esc(n: &str) -> String {
    let mut s = String::from("/");
    for b in n.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.+".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("#{:02X}", b));
        }
    }
    s
}

pub fn ser(o: &Obj, out: &mut Vec<u8>) {
    match o {
        Obj::Null => out.extend_from_slice(b"null"),
        Obj::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        Obj::Int(i) => out.extend_from_slice(i.to_string().as_bytes()),
        Obj::Real(r) => out.extend_from_slice(num(*r).as_bytes()),
        Obj::Name(n) => out.extend_from_slice(name_esc(n).as_bytes()),
        Obj::Str(s) => {
            out.push(b'<');
            for b in s {
                out.extend_from_slice(format!("{:02X}", b).as_bytes());
            }
            out.push(b'>');
        }
        Obj::Arr(a) => {
            out.push(b'[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(b' ');
                }
                ser(x, out);
            }
            out.push(b']');
        }
        Obj::Dict(d) => {
            out.extend_from_slice(b"<<");
            for (k, v) in d {
                out.extend_from_slice(name_esc(k).as_bytes());
                out.push(b' ');
                ser(v, out);
                out.push(b' ');
            }
            out.extend_from_slice(b">>");
        }
        Obj::Ref(n, g) => out.extend_from_slice(format!("{} {} R", n, g).as_bytes()),
        Obj::Stream(d, data) => {
            let mut dd: Vec<(String, Obj)> = d.iter().filter(|(k, _)| k != "Length").cloned().collect();
            dd.push(("Length".into(), Obj::Int(data.len() as i64)));
            ser(&Obj::Dict(dd), out);
            out.extend_from_slice(b"\nstream\n");
            out.extend_from_slice(data);
            out.extend_from_slice(b"\nendstream");
        }
    }
}

pub fn num(v: f64) -> String {
    if !v.is_finite() {
        return "0".into();
    }
    let s = format!("{:.3}", v);
    let s = s.trim_end_matches('0').trim_end_matches('.').to_string();
    if s.is_empty() || s == "-" || s == "-0" { "0".into() } else { s }
}

/// PDF text string: PDFDocEncoding for plain ASCII, otherwise UTF-16BE with a BOM.
pub fn text_str(s: &str) -> Obj {
    if s.is_ascii() {
        Obj::Str(s.as_bytes().to_vec())
    } else {
        let mut v = vec![0xFE, 0xFF];
        for u in s.encode_utf16() {
            v.push((u >> 8) as u8);
            v.push(u as u8);
        }
        Obj::Str(v)
    }
}

// ---------------------------------------------------------------- parser

struct P<'a> {
    d: &'a [u8],
    i: usize,
}

fn is_ws(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}
fn is_delim(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

impl<'a> P<'a> {
    fn ws(&mut self) {
        while self.i < self.d.len() {
            if is_ws(self.d[self.i]) {
                self.i += 1;
            } else if self.d[self.i] == b'%' {
                while self.i < self.d.len() && self.d[self.i] != 10 && self.d[self.i] != 13 {
                    self.i += 1;
                }
            } else {
                break;
            }
        }
    }
    fn tok(&mut self) -> &'a [u8] {
        self.ws();
        if self.i > self.d.len() { self.i = self.d.len(); }
        let s = self.i;
        while self.i < self.d.len() && !is_ws(self.d[self.i]) && !is_delim(self.d[self.i]) {
            self.i += 1;
        }
        &self.d[s..self.i]
    }
    fn obj(&mut self, depth: u32) -> Option<Obj> {
        if depth > 40 {
            return None;
        }
        self.ws();
        let c = *self.d.get(self.i)?;
        match c {
            b'/' => {
                self.i += 1;
                let t = self.tok();
                let mut n = Vec::new();
                let mut k = 0;
                while k < t.len() {
                    // two hex digits must follow the '#', so the slice below is inside the name
                    if t[k] == b'#' && k + 2 < t.len() {
                        let h = std::str::from_utf8(&t[k + 1..k + 3]).ok().and_then(|x| u8::from_str_radix(x, 16).ok());
                        if let Some(h) = h {
                            n.push(h);
                            k += 3;
                            continue;
                        }
                    }
                    n.push(t[k]);
                    k += 1;
                }
                Some(Obj::Name(String::from_utf8_lossy(&n).to_string()))
            }
            b'(' => {
                self.i += 1;
                let mut out = Vec::new();
                let mut lvl = 1;
                while self.i < self.d.len() {
                    let b = self.d[self.i];
                    self.i += 1;
                    match b {
                        b'\\' => {
                            let e = *self.d.get(self.i)?;
                            self.i += 1;
                            match e {
                                b'n' => out.push(10),
                                b'r' => out.push(13),
                                b't' => out.push(9),
                                b'b' => out.push(8),
                                b'f' => out.push(12),
                                b'0'..=b'7' => {
                                    let mut v = (e - b'0') as u32;
                                    for _ in 0..2 {
                                        if let Some(&n) = self.d.get(self.i) {
                                            if (b'0'..=b'7').contains(&n) {
                                                v = v * 8 + (n - b'0') as u32;
                                                self.i += 1;
                                            }
                                        }
                                    }
                                    out.push(v as u8);
                                }
                                10 => {}
                                13 => {
                                    if self.d.get(self.i) == Some(&10) {
                                        self.i += 1;
                                    }
                                }
                                o => out.push(o),
                            }
                        }
                        b'(' => {
                            lvl += 1;
                            out.push(b);
                        }
                        b')' => {
                            lvl -= 1;
                            if lvl == 0 {
                                break;
                            }
                            out.push(b);
                        }
                        _ => out.push(b),
                    }
                }
                Some(Obj::Str(out))
            }
            b'<' => {
                if self.d.get(self.i + 1) == Some(&b'<') {
                    self.i += 2;
                    let mut v = Vec::new();
                    loop {
                        self.ws();
                        if self.d.get(self.i) == Some(&b'>') {
                            self.i += 2;
                            break;
                        }
                        let k = self.obj(depth + 1)?;
                        let Obj::Name(k) = k else { return None };
                        let val = self.obj(depth + 1)?;
                        v.push((k, val));
                    }
                    Some(Obj::Dict(v))
                } else {
                    self.i += 1;
                    let mut hex = Vec::new();
                    while self.i < self.d.len() && self.d[self.i] != b'>' {
                        if self.d[self.i].is_ascii_hexdigit() {
                            hex.push(self.d[self.i]);
                        }
                        self.i += 1;
                    }
                    self.i += 1;
                    if hex.len() % 2 == 1 {
                        hex.push(b'0');
                    }
                    let b = hex.chunks(2).filter_map(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()).collect();
                    Some(Obj::Str(b))
                }
            }
            b'[' => {
                self.i += 1;
                let mut v = Vec::new();
                loop {
                    self.ws();
                    if self.d.get(self.i) == Some(&b']') {
                        self.i += 1;
                        break;
                    }
                    v.push(self.obj(depth + 1)?);
                }
                Some(Obj::Arr(v))
            }
            _ => {
                let save = self.i;
                let t = self.tok();
                if t.is_empty() {
                    self.i += 1;
                    return None;
                }
                let s = std::str::from_utf8(t).ok()?;
                match s {
                    "true" => return Some(Obj::Bool(true)),
                    "false" => return Some(Obj::Bool(false)),
                    "null" => return Some(Obj::Null),
                    _ => {}
                }
                if let Ok(i) = s.parse::<i64>() {
                    // maybe "n g R"
                    let s2 = self.i;
                    let t2 = self.tok();
                    if let Ok(g) = std::str::from_utf8(t2).unwrap_or("").parse::<u32>() {
                        let t3 = self.tok();
                        if t3 == b"R" && i >= 0 {
                            return Some(Obj::Ref(i as u32, g as u16));
                        }
                    }
                    self.i = s2;
                    return Some(Obj::Int(i));
                }
                // a PDF number is digits, a sign and a point; `parse` alone would also take "nan", "inf" and "infinity"
                if t.iter().all(|c| matches!(c, b'0'..=b'9' | b'+' | b'-' | b'.')) {
                    if let Ok(r) = s.parse::<f64>() {
                        return Some(Obj::Real(r));
                    }
                }
                self.i = save;
                let _ = self.tok();
                None
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Ent {
    Off(usize),
    InStm(u32, u32),
}

/// A decoded object stream: its bytes, its table of contents (object number, offset) and where the objects start.
struct OStm {
    data: Vec<u8>,
    offs: Vec<(u32, usize)>,
    first: usize,
}

pub struct Pdf {
    /// The whole file, shared and never copied: the tab, the annotation import and the direction read all hold
    /// this one buffer.
    pub data: std::sync::Arc<Vec<u8>>,
    xref: HashMap<u32, Ent>,
    pub trailer: Vec<(String, Obj)>,
    pub last_xref: usize,
    pub xref_is_stream: bool,
    cache: std::cell::RefCell<HashMap<u32, Obj>>,
    ostm: std::cell::RefCell<HashMap<u32, std::sync::Arc<OStm>>>,
    /// Generation of each object number, as the cross-reference table (or the object header) states it. A page or
    /// annotation object that another program rewrote can sit at a generation other than 0, and the file refers to
    /// it with that generation: writing it back as generation 0 would leave the reference pointing at nothing.
    gen: std::cell::RefCell<HashMap<u32, u16>>,
}

/// Largest decoded size accepted for the structural streams this reader opens (cross-reference and object
/// streams). A few kilobytes of deflate can otherwise expand to gigabytes.
const MAX_INFLATE: usize = 256 << 20;

fn inflate(d: &[u8]) -> Option<Vec<u8>> {
    // Tolerant: leading whitespace, trailing garbage, bad checksum, truncated data and raw deflate are all accepted
    // when they still yield data.
    let mut d = d;
    while let Some((&c, rest)) = d.split_first() {
        if c == b'\r' || c == b'\n' || c == b' ' { d = rest } else { break }
    }
    match miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(d, MAX_INFLATE) {
        Ok(v) => Some(v),
        Err(e) => {
            if !e.output.is_empty() {
                return Some(e.output);
            }
            if d.len() > 2 {
                let r = miniz_oxide::inflate::decompress_to_vec_with_limit(&d[2..], MAX_INFLATE);
                match r {
                    Ok(v) => return Some(v),
                    Err(e2) if !e2.output.is_empty() => return Some(e2.output),
                    _ => {}
                }
            }
            miniz_oxide::inflate::decompress_to_vec_with_limit(d, MAX_INFLATE).ok().filter(|v| !v.is_empty())
        }
    }
}

fn unpredict(data: Vec<u8>, cols: usize, colors_bpc_bytes: usize) -> Vec<u8> {
    // PNG predictors (row filter byte first)
    let rowlen = cols + 1;
    let n = data.len() / rowlen;
    let mut out: Vec<u8> = Vec::with_capacity(n * cols);
    let mut prev = vec![0u8; cols];
    for r in 0..n {
        let f = data[r * rowlen];
        let row = &data[r * rowlen + 1..(r + 1) * rowlen];
        let mut cur = vec![0u8; cols];
        for i in 0..cols {
            let a = if i >= colors_bpc_bytes { cur[i - colors_bpc_bytes] as i32 } else { 0 };
            let b = prev[i] as i32;
            let c = if i >= colors_bpc_bytes { prev[i - colors_bpc_bytes] as i32 } else { 0 };
            let x = row[i] as i32;
            cur[i] = match f {
                0 => x,
                1 => x + a,
                2 => x + b,
                3 => x + (a + b) / 2,
                4 => {
                    let p = a + b - c;
                    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                    x + if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c }
                }
                _ => x,
            } as u8;
        }
        out.extend_from_slice(&cur);
        prev = cur;
    }
    out
}

impl Pdf {
    /// A `Vec` is moved into the shared buffer and an `Arc` is used as it is: neither copies the bytes.
    pub fn open(data: impl Into<std::sync::Arc<Vec<u8>>>) -> Result<Pdf, String> {
        let data = data.into();
        let tail_start = data.len().saturating_sub(2048);
        let tail = &data[tail_start..];
        let pos = tail.windows(9).rposition(|w| w == b"startxref").ok_or("no startxref")?;
        let mut p = P { d: &data[..], i: tail_start + pos + 9 };
        let last_xref = p.tok();
        let last_xref: usize = std::str::from_utf8(last_xref).ok().and_then(|s| s.parse().ok()).ok_or("bad startxref")?;
        let mut pdf = Pdf { data: data.clone(), xref: HashMap::new(), trailer: vec![], last_xref, xref_is_stream: false, cache: Default::default(), ostm: Default::default(), gen: Default::default() };
        let mut off = last_xref;
        let mut first = true;
        let mut seen = std::collections::HashSet::new();
        // objects a newer revision deleted: an older revision that still defines them must not bring them back
        let mut freed = std::collections::HashSet::new();
        loop {
            if !seen.insert(off) || off >= data.len() {
                break;
            }
            let mut p = P { d: &data[..], i: off };
            p.ws();
            let tr: Obj;
            if data[p.i..].starts_with(b"xref") {
                p.i += 4;
                loop {
                    p.ws();
                    if data[p.i..].starts_with(b"trailer") {
                        p.i += 7;
                        break;
                    }
                    let start: u32 = std::str::from_utf8(p.tok()).ok().and_then(|s| s.parse().ok()).ok_or("bad xref")?;
                    let cnt: u32 = std::str::from_utf8(p.tok()).ok().and_then(|s| s.parse().ok()).ok_or("bad xref")?;
                    for k in 0..cnt {
                        let o = std::str::from_utf8(p.tok()).ok().and_then(|s| s.parse::<usize>().ok()).ok_or("bad xref entry")?;
                        let g = std::str::from_utf8(p.tok()).ok().and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
                        let t = p.tok();
                        let num = start.saturating_add(k);
                        match t {
                            b"n" => {
                                if !freed.contains(&num) {
                                    pdf.xref.entry(num).or_insert(Ent::Off(o));
                                    pdf.gen.borrow_mut().entry(num).or_insert(g);
                                }
                            }
                            // a free entry in a newer section deletes the object for good: an older section that
                            // still defines it is history, not the current file
                            b"f" => {
                                if !pdf.xref.contains_key(&num) {
                                    freed.insert(num);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                tr = p.obj(0).ok_or("bad trailer")?;
                if let Some(Obj::Int(x)) = tr.get("XRefStm") {
                    // hybrid file: entries of the stream take lower priority than the table
                    let _ = pdf.read_xref_stream(*x as usize, &mut freed);
                }
            } else {
                tr = pdf.read_xref_stream(off, &mut freed)?;
                if first {
                    pdf.xref_is_stream = true;
                }
            }
            if first {
                if let Obj::Dict(d) = &tr {
                    pdf.trailer = d.clone();
                }
                first = false;
            }
            match tr.get("Prev").and_then(|x| x.int()) {
                Some(pv) => off = pv as usize,
                None => break,
            }
        }
        if pdf.trailer.iter().any(|(k, _)| k == "Encrypt") {
            return Err("encrypted".into());
        }
        if pdf.trailer.iter().all(|(k, _)| k != "Root") {
            return Err("no Root".into());
        }
        Ok(pdf)
    }

    fn read_xref_stream(&mut self, off: usize, freed: &mut std::collections::HashSet<u32>) -> Result<Obj, String> {
        let o = self.parse_at(off, false).ok_or("bad xref stream")?.2;
        let Obj::Stream(d, raw) = &o else { return Err("xref not a stream".into()) };
        let dict = Obj::Dict(d.clone());
        let mut data = if dict.get("Filter").is_some() { inflate(raw).ok_or("xref inflate")? } else { raw.clone() };
        let w: Vec<usize> = dict.get("W").and_then(|x| x.arr()).ok_or("no W")?.iter().filter_map(|x| x.int()).filter(|x| (0..=8).contains(x)).map(|x| x as usize).collect();
        // every field is 0..=8 bytes wide (a negative or wider one is a damaged or hostile file) and a row can not be
        // empty: with a zero-width row the loop below would run once per /Index entry, billions of times
        if w.len() != 3 || w.iter().sum::<usize>() == 0 {
            return Err("bad W".into());
        }
        let rl = w[0] + w[1] + w[2];
        let dpo = dict.get("DecodeParms").or_else(|| dict.get("DP"));
        let dpo = match dpo { Some(Obj::Arr(a)) => a.first().cloned(), Some(x) => Some(x.clone()), None => None };
        if let Some(dp) = dpo {
            let pred = dp.get("Predictor").and_then(|x| x.int()).unwrap_or(1);
            if pred >= 10 {
                data = unpredict(data, rl, 1);
            }
        }
        let size = dict.get("Size").and_then(|x| x.int()).unwrap_or(0) as u32;
        let index: Vec<u32> = match dict.get("Index").and_then(|x| x.arr()) {
            Some(a) => a.iter().filter_map(|x| x.int()).filter(|x| (0..=u32::MAX as i64).contains(x)).map(|x| x as u32).collect(),
            None => vec![0, size],
        };
        let rd = |b: &[u8]| b.iter().fold(0u64, |a, x| a * 256 + *x as u64);
        let mut pos = 0;
        for ch in index.chunks(2) {
            if ch.len() < 2 {
                break;
            }
            for k in 0..ch[1] {
                if pos + rl > data.len() {
                    break;
                }
                let t = if w[0] == 0 { 1 } else { rd(&data[pos..pos + w[0]]) };
                let f2 = rd(&data[pos + w[0]..pos + w[0] + w[1]]);
                let f3 = rd(&data[pos + w[0] + w[1]..pos + rl]);
                pos += rl;
                let num = ch[0].saturating_add(k);
                match t {
                    1 => {
                        if !freed.contains(&num) {
                            self.xref.entry(num).or_insert(Ent::Off(f2 as usize));
                            self.gen.borrow_mut().entry(num).or_insert(f3 as u16);
                        }
                    }
                    2 => {
                        if !freed.contains(&num) {
                            self.xref.entry(num).or_insert(Ent::InStm(f2 as u32, f3 as u32));
                        }
                    }
                    // type 0 is a free entry: this revision deleted the object
                    0 => {
                        if !self.xref.contains_key(&num) {
                            freed.insert(num);
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(dict)
    }

    /// Value of an indirect /Length, read without following any further reference: a /Length that points at its own
    /// stream, or at another stream whose /Length points back, must not recurse. 0 = unknown, and the caller then
    /// looks for `endstream` instead.
    fn len_of(&self, n: u32) -> usize {
        match self.xref.get(&n) {
            Some(Ent::Off(o)) => match self.parse_at(*o, false) {
                Some((_, _, Obj::Int(l))) => l.max(0) as usize,
                _ => 0,
            },
            _ => 0,
        }
    }

    /// The decoded object stream `sn` with its table of contents, decoded once and kept. (Before, every single
    /// object read from a compressed stream inflated the whole stream again.)
    fn obj_stream(&self, sn: u32) -> Option<std::sync::Arc<OStm>> {
        if let Some(st) = self.ostm.borrow().get(&sn) {
            return Some(st.clone());
        }
        // an object stream is a plain object of the file: one that claims to sit inside a stream (itself, say)
        // would send `get` round in a circle until the stack ends
        if !matches!(self.xref.get(&sn), Some(Ent::Off(_))) {
            return None;
        }
        let Obj::Stream(d, raw) = self.get(sn)? else { return None };
        let dict = Obj::Dict(d);
        let data = if dict.get("Filter").is_some() { inflate(&raw)? } else { raw };
        let nn = dict.get("N")?.int()?.clamp(0, 1_000_000) as usize;
        let first = dict.get("First")?.int()?.max(0) as usize;
        let mut p = P { d: &data, i: 0 };
        let mut offs = Vec::new();
        for _ in 0..nn {
            let a: u32 = std::str::from_utf8(p.tok()).ok()?.parse().ok()?;
            let b: usize = std::str::from_utf8(p.tok()).ok()?.parse().ok()?;
            offs.push((a, b));
        }
        let st = std::sync::Arc::new(OStm { data, offs, first });
        self.ostm.borrow_mut().insert(sn, st.clone());
        Some(st)
    }

    /// Parses "n g obj ... endobj" at an offset.
    fn parse_at(&self, off: usize, resolve_len: bool) -> Option<(u32, u16, Obj)> {
        let mut p = P { d: &self.data, i: off };
        let n: u32 = std::str::from_utf8(p.tok()).ok()?.trim().parse().ok()?;
        let g: u16 = std::str::from_utf8(p.tok()).ok()?.trim().parse().ok()?;
        if p.tok() != b"obj" {
            return None;
        }
        let o = p.obj(0)?;
        let t = p.tok();
        if t == b"stream" {
            let Obj::Dict(d) = o else { return None };
            let mut s = p.i;
            if self.data.get(s) == Some(&13) {
                s += 1;
            }
            if self.data.get(s) == Some(&10) {
                s += 1;
            }
            let mut len = match d.iter().find(|(k, _)| k == "Length").map(|(_, v)| v) {
                Some(Obj::Int(l)) => (*l).max(0) as usize,
                Some(Obj::Ref(n, _)) if resolve_len => self.len_of(*n),
                _ => 0,
            };
            let ends_ok = len > 0 && s.checked_add(len).map_or(false, |e| e <= self.data.len()) && {
                let t = &self.data[s + len..];
                let k = t.iter().take(8).position(|c| !matches!(c, b'\r' | b'\n' | b' ')).unwrap_or(0);
                t[k..].starts_with(b"endstream")
            };
            if !ends_ok {
                let end = self.data[s..].windows(9).position(|w| w == b"endstream").map(|x| x + s).unwrap_or(self.data.len());
                len = end - s;
            }
            return Some((n, g, Obj::Stream(d, self.data[s..s + len].to_vec())));
        }
        Some((n, g, o))
    }

    pub fn get(&self, n: u32) -> Option<Obj> {
        if let Some(o) = self.cache.borrow().get(&n) {
            return Some(o.clone());
        }
        let r = match *self.xref.get(&n)? {
            Ent::Off(o) => {
                // the offset must lead to the object it is filed under: a damaged cross-reference would otherwise
                // hand back a different object, and a save would then rewrite that one
                let (m, g, o) = self.parse_at(o, true)?;
                if m != n {
                    return None;
                }
                self.gen.borrow_mut().entry(n).or_insert(g);
                Some(o)
            }
            Ent::InStm(sn, idx) => {
                let st = self.obj_stream(sn)?;
                let (_, bo) = *st.offs.get(idx as usize)?;
                let mut q = P { d: &st.data, i: st.first.saturating_add(bo) };
                q.obj(0)
            }
        };
        if let Some(o) = &r {
            self.cache.borrow_mut().insert(n, o.clone());
        }
        r
    }

    pub fn resolve(&self, o: &Obj) -> Option<Obj> {
        match o {
            Obj::Ref(n, _) => self.get(*n),
            x => Some(x.clone()),
        }
    }

    pub fn trailer_get(&self, k: &str) -> Option<&Obj> {
        self.trailer.iter().find(|(n, _)| n == k).map(|(_, v)| v)
    }

    pub fn max_obj(&self) -> u32 {
        let from_trailer = self.trailer_get("Size").and_then(|x| x.int()).unwrap_or(0) as u32;
        from_trailer.max(self.xref.keys().copied().max().unwrap_or(0) + 1)
    }

    /// Object numbers of the pages in reading order.
    pub fn pages(&self) -> Vec<u32> {
        let mut out = vec![];
        let Some(Obj::Ref(root, _)) = self.trailer_get("Root") else { return out };
        let Some(cat) = self.get(*root) else { return out };
        let Some(Obj::Ref(pn, _)) = cat.get("Pages") else { return out };
        let mut seen = std::collections::HashSet::new();
        self.walk(*pn, &mut out, &mut seen, 0);
        out
    }

    fn walk(&self, n: u32, out: &mut Vec<u32>, seen: &mut std::collections::HashSet<u32>, depth: u32) {
        if depth > 30 || !seen.insert(n) {
            return;
        }
        let Some(o) = self.get(n) else { return };
        match o.get("Kids") {
            Some(k) => {
                let kids = self.resolve(k).and_then(|x| x.arr().cloned()).unwrap_or_default();
                for c in kids {
                    if let Obj::Ref(cn, _) = c {
                        self.walk(cn, out, seen, depth + 1);
                    }
                }
            }
            None => out.push(n),
        }
    }
}

// ---------------------------------------------------------------- incremental writer

pub struct Inc<'a> {
    pub pdf: &'a Pdf,
    next: u32,
    objs: Vec<(u32, u16, Vec<u8>)>,
    /// Replacement for the trailer /Info entry (only set when a new Info object is created).
    info: Option<Obj>,
}

impl<'a> Inc<'a> {
    pub fn new(pdf: &'a Pdf) -> Inc<'a> {
        Inc { pdf, next: pdf.max_obj(), objs: vec![], info: None }
    }
    pub fn add(&mut self, o: &Obj) -> u32 {
        let n = self.next;
        self.next += 1;
        self.set(n, o);
        n
    }
    pub fn set(&mut self, n: u32, o: &Obj) {
        let mut b = Vec::new();
        ser(o, &mut b);
        // the object's own generation is kept: the file refers to it as "n g R", so a replacement written as
        // generation 0 would answer no reference in that file
        let g = self.pdf.gen.borrow().get(&n).copied().unwrap_or(0);
        self.objs.retain(|(k, _, _)| *k != n);
        self.objs.push((n, g, b));
    }
    pub fn finish(mut self) -> Vec<u8> {
        let mut out = (*self.pdf.data).clone();
        if out.last() != Some(&10) {
            out.push(10);
        }
        self.objs.sort_by_key(|(n, _, _)| *n);
        let mut offs: Vec<(u32, u16, usize)> = vec![];
        for (n, g, b) in &self.objs {
            offs.push((*n, *g, out.len()));
            out.extend_from_slice(format!("{} {} obj\n", n, g).as_bytes());
            out.extend_from_slice(b);
            out.extend_from_slice(b"\nendobj\n");
        }
        let size = self.next;
        let mut tr: Vec<(String, Obj)> = vec![("Size".into(), Obj::Int(size as i64)), ("Root".into(), self.pdf.trailer_get("Root").cloned().unwrap_or(Obj::Null)), ("Prev".into(), Obj::Int(self.pdf.last_xref as i64))];
        for k in ["Info", "ID"] {
            if k == "Info" && self.info.is_some() {
                tr.push((k.into(), self.info.clone().unwrap()));
            } else if let Some(v) = self.pdf.trailer_get(k) {
                tr.push((k.into(), v.clone()));
            }
        }
        let xpos = out.len();
        if self.pdf.xref_is_stream {
            // cross-reference stream: type 1 entries, W [1 4 2]
            let xr = size;
            offs.push((xr, 0, xpos));
            offs.sort_by_key(|(n, _, _)| *n);
            let mut idx: Vec<Obj> = vec![];
            let mut data: Vec<u8> = vec![];
            let mut k = 0;
            while k < offs.len() {
                let mut j = k;
                while j + 1 < offs.len() && offs[j + 1].0 == offs[j].0 + 1 {
                    j += 1;
                }
                idx.push(Obj::Int(offs[k].0 as i64));
                idx.push(Obj::Int((j - k + 1) as i64));
                for e in &offs[k..=j] {
                    data.push(1);
                    data.extend_from_slice(&(e.2 as u32).to_be_bytes());
                    data.extend_from_slice(&e.1.to_be_bytes());
                }
                k = j + 1;
            }
            let mut d = tr.clone();
            d[0].1 = Obj::Int(size as i64 + 1);
            d.push(("Type".into(), Obj::Name("XRef".into())));
            d.push(("W".into(), Obj::Arr(vec![Obj::Int(1), Obj::Int(4), Obj::Int(2)])));
            d.push(("Index".into(), Obj::Arr(idx)));
            out.extend_from_slice(format!("{} 0 obj\n", xr).as_bytes());
            ser(&Obj::Stream(d, data), &mut out);
            out.extend_from_slice(b"\nendobj\n");
        } else {
            out.extend_from_slice(b"xref\n");
            out.extend_from_slice(b"0 1\n0000000000 65535 f \n");
            let mut k = 0;
            while k < offs.len() {
                let mut j = k;
                while j + 1 < offs.len() && offs[j + 1].0 == offs[j].0 + 1 {
                    j += 1;
                }
                out.extend_from_slice(format!("{} {}\n", offs[k].0, j - k + 1).as_bytes());
                for e in &offs[k..=j] {
                    out.extend_from_slice(format!("{:010} {:05} n \n", e.2, e.1).as_bytes());
                }
                k = j + 1;
            }
            out.extend_from_slice(b"trailer\n");
            ser(&Obj::Dict(tr), &mut out);
            out.push(b'\n');
        }
        out.extend_from_slice(format!("startxref\n{}\n%%EOF\n", xpos).as_bytes());
        out
    }
}

// ---------------------------------------------------------------- annotations

pub const OURS: [&str; 10] = ["Line", "Text", "Highlight", "Underline", "Squiggly", "StrikeOut", "Ink", "FreeText", "Square", "Circle"];

fn rgb(c: [u8; 3]) -> Obj {
    Obj::Arr(c.iter().map(|v| Obj::Real(*v as f64 / 255.0)).collect())
}
fn rect_obj(r: [f64; 4]) -> Obj {
    Obj::Arr(r.iter().map(|v| Obj::Real(*v)).collect())
}
fn nm(s: &str) -> Obj {
    Obj::Name(s.into())
}
fn k(s: &str, o: Obj) -> (String, Obj) {
    (s.to_string(), o)
}

/// A form XObject used as the appearance stream (/AP /N).
fn form(inc: &mut Inc, bbox: [f64; 4], content: String, ca: f64, blend: Option<&str>, extra_res: Vec<(String, Obj)>) -> u32 {
    let mut gs = vec![k("Type", nm("ExtGState")), k("CA", Obj::Real(ca)), k("ca", Obj::Real(ca))];
    if let Some(b) = blend {
        gs.push(k("BM", nm(b)));
    }
    let mut res = vec![k("ExtGState", Obj::Dict(vec![k("GS", Obj::Dict(gs))]))];
    res.extend(extra_res);
    inc.add(&Obj::Stream(
        vec![k("Type", nm("XObject")), k("Subtype", nm("Form")), k("BBox", rect_obj(bbox)), k("Resources", Obj::Dict(res))],
        content.into_bytes(),
    ))
}

fn now_secs() -> (u64, u32) {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    (d.as_secs(), d.subsec_nanos())
}

fn stamp_hex() -> String {
    let (s, n) = now_secs();
    format!("{:x}{:08x}", s, n)
}

/// PDF date string (UTC), e.g. D:20261207135200Z
fn pdf_date() -> String {
    let (s, _) = now_secs();
    let days = (s / 86400) as i64;
    let rem = s % 86400;
    // civil from days (Howard Hinnant)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("D:{:04}{:02}{:02}{:02}{:02}{:02}Z", y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

static AUTHOR: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// Name written as /T (author) of annotations; "ypdf" when empty.
pub fn set_author(a: &str) { if let Ok(mut g) = AUTHOR.lock() { *g = a.trim().to_string(); } }
fn author_name() -> String {
    let a = AUTHOR.lock().map(|g| g.clone()).unwrap_or_default();
    if a.is_empty() { "ypdf".to_string() } else { a }
}

fn base_annot(sub: &str, rect: [f64; 4], page: u32, color: [u8; 3], ca: f64, contents: &str, ap: u32) -> Vec<(String, Obj)> {
    let mut d = vec![
        k("Type", nm("Annot")),
        k("Subtype", nm(sub)),
        k("Rect", rect_obj(rect)),
        k("F", Obj::Int(4)),
        k("P", Obj::Ref(page, 0)),
        k("C", rgb(color)),
        k("CA", Obj::Real(ca)),
        k("AP", Obj::Dict(vec![k("N", Obj::Ref(ap, 0))])),
        k("NM", Obj::Str(format!("baca-{}-{}", stamp_hex(), ap).into_bytes())),
        k("M", Obj::Str(pdf_date().into_bytes())),
        k("T", text_str(&author_name())),
    ];
    if !contents.is_empty() {
        d.push(k("Contents", text_str(contents)));
    }
    d
}

pub struct PageBox {
    pub obj: u32,
    /// Page origin and size in default user space (from /CropBox or /MediaBox) and /Rotate.
    pub x0: f64,
    pub y0: f64,
    pub w: f64,
    pub h: f64,
    pub rot: i32,
}

impl PageBox {
    /// Page-relative point (0..1 from the top-left of the *displayed* page) to default user space.
    pub fn pt(&self, nx: f64, ny: f64) -> (f64, f64) {
        match self.rot.rem_euclid(360) {
            90 => (self.x0 + ny * self.w, self.y0 + nx * self.h),
            180 => (self.x0 + (1.0 - nx) * self.w, self.y0 + ny * self.h),
            270 => (self.x0 + (1.0 - ny) * self.w, self.y0 + (1.0 - nx) * self.h),
            _ => (self.x0 + nx * self.w, self.y0 + (1.0 - ny) * self.h),
        }
    }
}

pub fn page_box(pdf: &Pdf, page: u32) -> Option<PageBox> {
    let mut cur = pdf.get(page)?;
    let mut mb: Option<Vec<f64>> = None;
    let mut cb: Option<Vec<f64>> = None;
    let mut rot: Option<i32> = None;
    for _ in 0..20 {
        let rd = |key: &str, cur: &Obj| -> Option<Vec<f64>> {
            let o = pdf.resolve(cur.get(key)?)?;
            let a = o.arr()?;
            let v: Vec<f64> = a.iter().filter_map(|x| pdf.resolve(x).and_then(|y| y.num())).collect();
            if v.len() == 4 { Some(v) } else { None }
        };
        if cb.is_none() {
            cb = rd("CropBox", &cur);
        }
        if mb.is_none() {
            mb = rd("MediaBox", &cur);
        }
        if rot.is_none() {
            rot = cur.get("Rotate").and_then(|x| pdf.resolve(x)).and_then(|x| x.int()).map(|x| x as i32);
        }
        match cur.get("Parent") {
            Some(p) => match pdf.resolve(p) {
                Some(n) => cur = n,
                None => break,
            },
            None => break,
        }
    }
    let m = mb.unwrap_or(vec![0.0, 0.0, 612.0, 792.0]);
    let b = cb.unwrap_or(m.clone());
    let (x0, y0, x1, y1) = (b[0].min(b[2]), b[1].min(b[3]), b[0].max(b[2]), b[1].max(b[3]));
    Some(PageBox { obj: page, x0, y0, w: x1 - x0, h: y1 - y0, rot: rot.unwrap_or(0) })
}

pub enum Ann {
    /// Highlight quads, each as page-relative (left, right, top, bottom).
    Highlight { quads: Vec<[f64; 4]>, color: [u8; 3], alpha: f64 },
    /// Text underline (kind 1) or strikethrough (kind 2): the same quads as a highlight, drawn as a line.
    TextMark { kind: u8, quads: Vec<[f64; 4]>, color: [u8; 3] },
    Ink { paths: Vec<Vec<(f64, f64)>>, color: [u8; 3], alpha: f64, width: f64, fill: Option<[u8; 3]> },
    /// kind 0 = square, 1 = circle; rect page-relative (left, top, right, bottom)
    Shape { circle: bool, rect: [f64; 4], color: [u8; 3], fill: Option<[u8; 3]>, alpha: f64, width: f64 },
    /// Straight line between two page-relative points.
    Line { a: (f64, f64), b: (f64, f64), color: [u8; 3], alpha: f64, width: f64, fill: Option<[u8; 3]>, dash: u8, ls: u8, le: u8 },
    /// Stamp centred at a page-relative point, `w` x `h` points; `kind` 0 = text label, 1 = check mark, 2 = cross.
    Stamp { idx: usize, center: (f64, f64), w: f64, h: f64, kind: u8, label: String, name: String, color: [u8; 3] },
    Note { pos: (f64, f64), color: [u8; 3], text: String },
    /// Emoji sticker: a stamp whose appearance is an RGBA image (128 x 128), `w` points wide, rotated clockwise by `rot` radians.
    Emoji { cp: u32, center: (f64, f64), w: f64, rot: f64, scale: f64, rgba: Vec<u8> },
    /// A text box. `paths` are pre-built glyph outlines in points relative to the box top-left (y down) for text that
    /// needs shaping (Arabic); `latin` draws with Helvetica when `paths` is empty.
    FreeText { rect: [f64; 4], text: String, color: [u8; 3], size: f64, outline: Option<String> },
}

/// Writes one annotation (object + appearance) and returns its object number.
pub fn write_ann(inc: &mut Inc, pb: &PageBox, a: &Ann) -> Option<u32> {
    match a {
        Ann::Highlight { quads, color, alpha } => {
            let mut qp: Vec<Obj> = vec![];
            let mut content = String::new();
            let mut all: Vec<(f64, f64)> = vec![];
            let mut qs: Vec<[(f64, f64); 4]> = vec![];
            for q in quads {
                let (l, r, t, b) = (q[0], q[1], q[2], q[3]);
                // user space corners: top-left, top-right, bottom-left, bottom-right (as Acrobat writes them)
                let p = [pb.pt(l, t), pb.pt(r, t), pb.pt(l, b), pb.pt(r, b)];
                for (x, y) in p {
                    qp.push(Obj::Real(x));
                    qp.push(Obj::Real(y));
                    all.push((x, y));
                }
                qs.push(p);
            }
            if all.is_empty() {
                return None;
            }
            let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
            for (x, y) in &all {
                x0 = x0.min(*x);
                y0 = y0.min(*y);
                x1 = x1.max(*x);
                y1 = y1.max(*y);
            }
            let rect = [x0, y0, x1, y1];
            content.push_str(&format!("/GS gs {} {} {} rg\n", num(color[0] as f64 / 255.0), num(color[1] as f64 / 255.0), num(color[2] as f64 / 255.0)));
            for p in &qs {
                // fill the quad: TL, TR, BR, BL
                content.push_str(&format!("{} {} m {} {} l {} {} l {} {} l h f\n", num(p[0].0), num(p[0].1), num(p[1].0), num(p[1].1), num(p[3].0), num(p[3].1), num(p[2].0), num(p[2].1)));
            }
            let ap = form(inc, rect, content, *alpha, Some("Multiply"), vec![]);
            let mut d = base_annot("Highlight", rect, pb.obj, *color, *alpha, "", ap);
            d.push(k("QuadPoints", Obj::Arr(qp)));
            Some(inc.add(&Obj::Dict(d)))
        }
        Ann::TextMark { kind, quads, color } => {
            let mut qp: Vec<Obj> = vec![];
            let mut all: Vec<(f64, f64)> = vec![];
            let mut qs: Vec<[(f64, f64); 4]> = vec![];
            for q in quads {
                let (l, r, t, b) = (q[0], q[1], q[2], q[3]);
                let p = [pb.pt(l, t), pb.pt(r, t), pb.pt(l, b), pb.pt(r, b)];
                for (x, y) in p {
                    qp.push(Obj::Real(x));
                    qp.push(Obj::Real(y));
                    all.push((x, y));
                }
                qs.push(p);
            }
            if all.is_empty() {
                return None;
            }
            let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
            for (x, y) in &all {
                x0 = x0.min(*x);
                y0 = y0.min(*y);
                x1 = x1.max(*x);
                y1 = y1.max(*y);
            }
            let rect = [x0, y0, x1, y1];
            let mut content = format!("/GS gs {} {} {} RG 1 w\n", num(color[0] as f64 / 255.0), num(color[1] as f64 / 255.0), num(color[2] as f64 / 255.0));
            for p in &qs {
                // p: top-left, top-right, bottom-left, bottom-right in user space (y up)
                let (top, bot) = (p[0].1.max(p[1].1), p[2].1.min(p[3].1));
                let y = if *kind == 1 { bot + 0.8 } else { (top + bot) / 2.0 };
                content.push_str(&format!("{} {} m {} {} l S\n", num(p[0].0), num(y), num(p[1].0), num(y)));
            }
            let ap = form(inc, rect, content, 1.0, None, vec![]);
            let sub = if *kind == 1 { "Underline" } else { "StrikeOut" };
            let mut d = base_annot(sub, rect, pb.obj, *color, 1.0, "", ap);
            d.push(k("QuadPoints", Obj::Arr(qp)));
            Some(inc.add(&Obj::Dict(d)))
        }
        Ann::Ink { paths, color, alpha, width, fill } => {
            let w = width.max(0.5);
            let mut list: Vec<Obj> = vec![];
            let mut content = format!("/GS gs {} {} {} RG {} w 1 J 1 j\n", num(color[0] as f64 / 255.0), num(color[1] as f64 / 255.0), num(color[2] as f64 / 255.0), num(w));
            if let Some(f) = fill {
                content.push_str(&format!("{} {} {} rg\n", num(f[0] as f64 / 255.0), num(f[1] as f64 / 255.0), num(f[2] as f64 / 255.0)));
            }
            let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
            for p in paths {
                if p.is_empty() {
                    continue;
                }
                let mut pl: Vec<Obj> = vec![];
                for (i, (nx, ny)) in p.iter().enumerate() {
                    let (x, y) = pb.pt(*nx, *ny);
                    x0 = x0.min(x);
                    y0 = y0.min(y);
                    x1 = x1.max(x);
                    y1 = y1.max(y);
                    pl.push(Obj::Real(x));
                    pl.push(Obj::Real(y));
                    content.push_str(&format!("{} {} {}\n", num(x), num(y), if i == 0 { "m" } else { "l" }));
                }
                if p.len() == 1 {
                    let (x, y) = pb.pt(p[0].0, p[0].1);
                    content.push_str(&format!("{} {} l\n", num(x + 0.01), num(y)));
                }
                content.push_str(if fill.is_some() && p.len() > 2 { "h B\n" } else { "S\n" });
                list.push(Obj::Arr(pl));
            }
            if list.is_empty() {
                return None;
            }
            let rect = [x0 - w, y0 - w, x1 + w, y1 + w];
            let ap = form(inc, rect, content, *alpha, None, vec![]);
            // /Ink has no interior colour: a filled closed outline is written as a standard /Polygon with /IC
            let poly = fill.is_some() && paths.len() == 1 && paths[0].len() >= 4 && paths[0].first() == paths[0].last();
            let mut d = base_annot(if poly { "Polygon" } else { "Ink" }, rect, pb.obj, *color, *alpha, "", ap);
            if poly {
                let mut vs = match list.pop() { Some(Obj::Arr(v)) => v, _ => vec![] };
                vs.truncate(vs.len().saturating_sub(2));
                d.push(k("Vertices", Obj::Arr(vs)));
                if let Some(f) = fill {
                    d.push(k("IC", rgb(*f)));
                }
            } else {
                d.push(k("InkList", Obj::Arr(list)));
            }
            d.push(k("BS", Obj::Dict(vec![k("W", Obj::Real(w)), k("S", nm("S"))])));
            Some(inc.add(&Obj::Dict(d)))
        }
        Ann::Line { a, b, color, alpha, width, fill, dash, ls, le } => {
            let w = width.max(0.5);
            let (p0, p1) = (pb.pt(a.0, a.1), pb.pt(b.0, b.1));
            let sz = (w * 4.0).max(6.0);
            let m = w + sz;
            let r = [p0.0.min(p1.0) - m, p0.1.min(p1.1) - m, p0.0.max(p1.0) + m, p0.1.max(p1.1) + m];
            let mut c = format!("/GS gs {} {} {} RG {} w 0 J 1 j\n", num(color[0] as f64 / 255.0), num(color[1] as f64 / 255.0), num(color[2] as f64 / 255.0), num(w));
            if let Some(f) = fill {
                c.push_str(&format!("{} {} {} rg\n", num(f[0] as f64 / 255.0), num(f[1] as f64 / 255.0), num(f[2] as f64 / 255.0)));
            }
            let darr: Vec<f64> = match dash { 1 => vec![w * 3.0 + 3.0, w * 2.0 + 2.0], 2 => vec![w.max(1.0), w * 2.0 + 2.0], _ => vec![] };
            if !darr.is_empty() {
                c.push_str(&format!("[{}] 0 d\n", darr.iter().map(|x| num(*x)).collect::<Vec<_>>().join(" ")));
            }
            c.push_str(&format!("{} {} m {} {} l S\n[] 0 d\n", num(p0.0), num(p0.1), num(p1.0), num(p1.1)));
            c.push_str(&end_ops(p0, p1, *ls, w, fill.is_some()));
            c.push_str(&end_ops(p1, p0, *le, w, fill.is_some()));
            let ap = form(inc, r, c, *alpha, None, vec![]);
            let mut d = base_annot("Line", r, pb.obj, *color, *alpha, "", ap);
            d.push(k("L", Obj::Arr(vec![Obj::Real(p0.0), Obj::Real(p0.1), Obj::Real(p1.0), Obj::Real(p1.1)])));
            let le_name = |s: u8| nm(["None", "OpenArrow", "ClosedArrow", "Circle", "Square", "Diamond", "Butt", "Slash"].get(s as usize).copied().unwrap_or("None"));
            d.push(k("LE", Obj::Arr(vec![le_name(*ls), le_name(*le)])));
            if let Some(f) = fill {
                d.push(k("IC", rgb(*f)));
            }
            let mut bs = vec![k("W", Obj::Real(w)), k("S", nm(if darr.is_empty() { "S" } else { "D" }))];
            if !darr.is_empty() {
                bs.push(k("D", Obj::Arr(darr.iter().map(|x| Obj::Real(*x)).collect())));
            }
            d.push(k("BS", Obj::Dict(bs)));
            Some(inc.add(&Obj::Dict(d)))
        }
        Ann::Shape { circle, rect, color, fill, alpha, width } => {
            let w = width.max(0.5);
            let pts = [pb.pt(rect[0], rect[1]), pb.pt(rect[2], rect[3])];
            let (x0, x1) = (pts[0].0.min(pts[1].0), pts[0].0.max(pts[1].0));
            let (y0, y1) = (pts[0].1.min(pts[1].1), pts[0].1.max(pts[1].1));
            let r = [x0 - w / 2.0, y0 - w / 2.0, x1 + w / 2.0, y1 + w / 2.0];
            let mut c = format!("/GS gs {} {} {} RG {} w\n", num(color[0] as f64 / 255.0), num(color[1] as f64 / 255.0), num(color[2] as f64 / 255.0), num(w));
            if let Some(f) = fill {
                c.push_str(&format!("{} {} {} rg\n", num(f[0] as f64 / 255.0), num(f[1] as f64 / 255.0), num(f[2] as f64 / 255.0)));
            }
            let op = if fill.is_some() { "B" } else { "S" };
            if *circle {
                let (cx, cy, rx, ry) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0, (x1 - x0) / 2.0, (y1 - y0) / 2.0);
                let kk = 0.5522847498;
                c.push_str(&format!(
                    "{} {} m {} {} {} {} {} {} c {} {} {} {} {} {} c {} {} {} {} {} {} c {} {} {} {} {} {} c h {}\n",
                    num(cx + rx), num(cy),
                    num(cx + rx), num(cy + ry * kk), num(cx + rx * kk), num(cy + ry), num(cx), num(cy + ry),
                    num(cx - rx * kk), num(cy + ry), num(cx - rx), num(cy + ry * kk), num(cx - rx), num(cy),
                    num(cx - rx), num(cy - ry * kk), num(cx - rx * kk), num(cy - ry), num(cx), num(cy - ry),
                    num(cx + rx * kk), num(cy - ry), num(cx + rx), num(cy - ry * kk), num(cx + rx), num(cy),
                    op
                ));
            } else {
                c.push_str(&format!("{} {} {} {} re {}\n", num(x0), num(y0), num(x1 - x0), num(y1 - y0), op));
            }
            let ap = form(inc, r, c, *alpha, None, vec![]);
            let mut d = base_annot(if *circle { "Circle" } else { "Square" }, r, pb.obj, *color, *alpha, "", ap);
            d.push(k("RD", rect_obj([w / 2.0, w / 2.0, w / 2.0, w / 2.0])));
            d.push(k("BS", Obj::Dict(vec![k("W", Obj::Real(w)), k("S", nm("S"))])));
            if let Some(f) = fill {
                d.push(k("IC", rgb(*f)));
            }
            // /Rect already holds the stroke outset; /RD describes the inner rectangle
            Some(inc.add(&Obj::Dict(d)))
        }
        Ann::Stamp { idx, center, w, h, kind, label, name, color } => {
            let c0 = pb.pt(center.0, center.1);
            let dx = pb.pt(center.0 + 0.1, center.1);
            let dy = pb.pt(center.0, center.1 + 0.1);
            let norm = |a: (f64, f64)| { let l = ((a.0 - c0.0).powi(2) + (a.1 - c0.1).powi(2)).sqrt().max(1e-9); ((a.0 - c0.0) / l, (a.1 - c0.1) / l) };
            let ex = norm(dx);
            let dn = norm(dy);
            let up = (-dn.0, -dn.1);
            let mut xs = vec![];
            let mut ys = vec![];
            for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                xs.push(c0.0 + ex.0 * sx * w / 2.0 + up.0 * sy * h / 2.0);
                ys.push(c0.1 + ex.1 * sx * w / 2.0 + up.1 * sy * h / 2.0);
            }
            let r = [xs.iter().cloned().fold(f64::MAX, f64::min), ys.iter().cloned().fold(f64::MAX, f64::min), xs.iter().cloned().fold(f64::MIN, f64::max), ys.iter().cloned().fold(f64::MIN, f64::max)];
            let col = format!("{} {} {}", num(color[0] as f64 / 255.0), num(color[1] as f64 / 255.0), num(color[2] as f64 / 255.0));
            let mut c = format!("/GS gs q {} {} {} {} {} {} cm {} RG {} rg\n", num(ex.0), num(ex.1), num(up.0), num(up.1), num(c0.0), num(c0.1), col, col);
            let mut res = vec![];
            let (hw, hh) = (w / 2.0, h / 2.0);
            match kind {
                0 => {
                    let bw = (h * 0.07).max(1.0);
                    let rr = h * 0.18;
                    let (x0, y0, x1, y1) = (-hw + bw / 2.0, -hh + bw / 2.0, hw - bw / 2.0, hh - bw / 2.0);
                    c.push_str(&format!("{} w {} {} m {} {} l {} {} {} {} {} {} c {} {} l {} {} {} {} {} {} c {} {} l {} {} {} {} {} {} c {} {} l {} {} {} {} {} {} c h S\n",
                        num(bw), num(x0 + rr), num(y0), num(x1 - rr), num(y0),
                        num(x1), num(y0), num(x1), num(y0), num(x1), num(y0 + rr),
                        num(x1), num(y1 - rr),
                        num(x1), num(y1), num(x1), num(y1), num(x1 - rr), num(y1),
                        num(x0 + rr), num(y1),
                        num(x0), num(y1), num(x0), num(y1), num(x0), num(y1 - rr),
                        num(x0), num(y0 + rr),
                        num(x0), num(y0), num(x0), num(y0), num(x0 + rr), num(y0)));
                    // Helvetica-Bold advance widths (per 1000 em) for the characters a stamp can carry
                    let wd = |ch: char| -> f64 {
                        match ch {
                            'A' | 'B' | 'C' | 'D' | 'H' | 'K' | 'N' | 'R' | 'U' => 722.0,
                            'E' | 'P' | 'S' | 'V' | 'X' | 'Y' => 667.0,
                            'F' | 'L' | 'T' | 'Z' => 611.0,
                            'G' | 'O' | 'Q' => 778.0,
                            'I' | ' ' | '/' | '.' => 278.0,
                            'J' => 556.0,
                            'M' => 833.0,
                            'W' => 944.0,
                            '-' => 333.0,
                            _ => 556.0,
                        }
                    };
                    let text: String = label.chars().filter(|c| c.is_ascii() && !c.is_control()).collect();
                    let tw1000: f64 = text.chars().map(wd).sum();
                    let mut fs = h * 0.42;
                    if tw1000 > 0.0 && tw1000 / 1000.0 * fs > w * 0.82 {
                        fs = w * 0.82 * 1000.0 / tw1000;
                    }
                    let tw = tw1000 / 1000.0 * fs;
                    let esc: String = text.chars().flat_map(|ch| match ch { '(' | ')' | '\\' => vec!['\\', ch], _ => vec![ch] }).collect();
                    c.push_str(&format!("BT /HelvB {} Tf {} {} Td ({}) Tj ET\n", num(fs), num(-tw / 2.0), num(-fs * 0.35), esc));
                    res.push(k("Font", Obj::Dict(vec![k("HelvB", Obj::Dict(vec![k("Type", nm("Font")), k("Subtype", nm("Type1")), k("BaseFont", nm("Helvetica-Bold")), k("Encoding", nm("WinAnsiEncoding"))]))])));
                }
                _ => {
                    // ring plus mark, same proportions as the on-screen stamp
                    let rad = w.min(*h) * 0.48;
                    let lw = (h * 0.07).max(1.0);
                    let kk = rad * 0.45;
                    let kap = 0.5522847 * rad;
                    let pts = [(rad, 0.0, rad, kap, kap, rad, 0.0, rad), (0.0, rad, -kap, rad, -rad, kap, -rad, 0.0), (-rad, 0.0, -rad, -kap, -kap, -rad, 0.0, -rad), (0.0, -rad, kap, -rad, rad, -kap, rad, 0.0)];
                    c.push_str(&format!("{} w {} 0 m\n", num(lw), num(rad)));
                    for (_, _, x1, y1, x2, y2, x3, y3) in pts {
                        c.push_str(&format!("{} {} {} {} {} {} c\n", num(x1), num(y1), num(x2), num(y2), num(x3), num(y3)));
                    }
                    c.push_str("h S\n");
                    if *kind == 1 {
                        c.push_str(&format!("{} w 1 J 1 j {} 0 m {} {} l {} {} l S\n", num(lw * 1.4), num(-kk), num(-kk * 0.3), num(-kk * 0.75), num(kk), num(kk * 0.7)));
                    } else {
                        c.push_str(&format!("{} w 1 J {} {} m {} {} l S {} {} m {} {} l S\n", num(lw * 1.4), num(-kk), num(-kk), num(kk), num(kk), num(-kk), num(kk), num(kk), num(-kk)));
                    }
                }
            }
            c.push_str("Q\n");
            let ap = form(inc, r, c, 1.0, None, res);
            let mut d = base_annot("Stamp", r, pb.obj, *color, 1.0, label, ap);
            d.push(k("Name", nm(name)));
            for e in d.iter_mut() {
                if e.0 == "NM" {
                    e.1 = Obj::Str(format!("baca-stamp{}-{}-{}", idx, stamp_hex(), ap).into_bytes());
                }
            }
            Some(inc.add(&Obj::Dict(d)))
        }
        Ann::Emoji { cp, center, w, rot, scale, rgba } => {
            let px = 128usize;
            if rgba.len() < px * px * 4 {
                return None;
            }
            let c0 = pb.pt(center.0, center.1);
            let dx = pb.pt(center.0 + 0.1, center.1);
            let dy = pb.pt(center.0, center.1 + 0.1);
            let norm = |a: (f64, f64)| { let l = ((a.0 - c0.0).powi(2) + (a.1 - c0.1).powi(2)).sqrt().max(1e-9); ((a.0 - c0.0) / l, (a.1 - c0.1) / l) };
            let ex0 = norm(dx);
            let dn = norm(dy);
            let up0 = (-dn.0, -dn.1);
            let (sn, cs) = rot.sin_cos();
            let ex = (cs * ex0.0 - sn * up0.0, cs * ex0.1 - sn * up0.1);
            let up = (sn * ex0.0 + cs * up0.0, sn * ex0.1 + cs * up0.1);
            let h = *w;
            let mut xs = vec![];
            let mut ys = vec![];
            for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                xs.push(c0.0 + ex.0 * sx * w / 2.0 + up.0 * sy * h / 2.0);
                ys.push(c0.1 + ex.1 * sx * w / 2.0 + up.1 * sy * h / 2.0);
            }
            let r = [xs.iter().cloned().fold(f64::MAX, f64::min), ys.iter().cloned().fold(f64::MAX, f64::min), xs.iter().cloned().fold(f64::MIN, f64::max), ys.iter().cloned().fold(f64::MIN, f64::max)];
            let mut rgb = Vec::with_capacity(px * px * 3);
            let mut al = Vec::with_capacity(px * px);
            for q in rgba.chunks(4).take(px * px) {
                rgb.extend_from_slice(&q[..3]);
                al.push(q[3]);
            }
            let z = |d: &[u8]| miniz_oxide::deflate::compress_to_vec_zlib(d, 6);
            let img_dict = |cs: &str| vec![k("Type", nm("XObject")), k("Subtype", nm("Image")), k("Width", Obj::Int(px as i64)), k("Height", Obj::Int(px as i64)), k("ColorSpace", nm(cs)), k("BitsPerComponent", Obj::Int(8)), k("Filter", nm("FlateDecode"))];
            let sm = inc.add(&Obj::Stream(img_dict("DeviceGray"), z(&al)));
            let mut idict = img_dict("DeviceRGB");
            idict.push(k("SMask", Obj::Ref(sm, 0)));
            let img = inc.add(&Obj::Stream(idict, z(&rgb)));
            let c = format!("q {} {} {} {} {} {} cm {} 0 0 {} {} {} cm /Im0 Do Q\n", num(ex.0), num(ex.1), num(up.0), num(up.1), num(c0.0), num(c0.1), num(*w), num(h), num(-w / 2.0), num(-h / 2.0));
            let ap = form(inc, r, c, 1.0, None, vec![k("XObject", Obj::Dict(vec![k("Im0", Obj::Ref(img, 0))]))]);
            let mut d = base_annot("Stamp", r, pb.obj, [128, 128, 128], 1.0, "", ap);
            d.push(k("Name", nm("Emoji")));
            for e in d.iter_mut() {
                if e.0 == "NM" {
                    e.1 = Obj::Str(format!("baca-emoji{:x}-r{}-s{}-{}-{}", cp, (rot * 100.0).round() as i64, (scale * 100.0).round() as i64, stamp_hex(), ap).into_bytes());
                }
            }
            Some(inc.add(&Obj::Dict(d)))
        }
        Ann::Note { pos, color, text } => {
            let (x, y) = pb.pt(pos.0, pos.1);
            let rect = [x, y - 24.0, x + 24.0, y];
            let c = format!(
                "/GS gs {} {} {} rg 0.2 0.2 0.1 RG 1 w {} {} 22 18 re B {} {} m {} {} l {} {} l h f\n0.2 0.2 0.1 RG {} {} m {} {} l S {} {} m {} {} l S\n",
                num(color[0] as f64 / 255.0), num(color[1] as f64 / 255.0), num(color[2] as f64 / 255.0),
                num(x + 1.0), num(y - 20.0),
                num(x + 5.0), num(y - 20.0), num(x + 5.0), num(y - 24.0), num(x + 11.0), num(y - 20.0),
                num(x + 5.0), num(y - 7.0), num(x + 19.0), num(y - 7.0), num(x + 5.0), num(y - 12.0), num(x + 19.0), num(y - 12.0)
            );
            let ap = form(inc, rect, c, 1.0, None, vec![]);
            let mut d = base_annot("Text", rect, pb.obj, *color, 1.0, text, ap);
            d.push(k("Name", nm("Comment")));
            // not zoomable/rotatable like a standard note icon
            for e in d.iter_mut() {
                if e.0 == "F" {
                    e.1 = Obj::Int(28);
                }
            }
            Some(inc.add(&Obj::Dict(d)))
        }
        Ann::FreeText { rect, text, color, size, outline } => {
            let p0 = pb.pt(rect[0], rect[1]);
            let p1 = pb.pt(rect[2], rect[3]);
            let (x0, x1) = (p0.0.min(p1.0), p0.0.max(p1.0));
            let (y0, y1) = (p0.1.min(p1.1), p0.1.max(p1.1));
            let r = [x0, y0, x1, y1];
            let col = format!("{} {} {} rg", num(color[0] as f64 / 255.0), num(color[1] as f64 / 255.0), num(color[2] as f64 / 255.0));
            let mut res = vec![];
            let (wp, hp) = (x1 - x0, y1 - y0);
            let rotq = pb.rot.rem_euclid(360);
            // size of the box as it is displayed (turned for 90/270)
            let (dw, hh) = if rotq == 90 || rotq == 270 { (hp, wp) } else { (wp, hp) };
            let c = match outline {
                Some(path) => format!("/GS gs {}\n1 0 0 1 0 {} cm\n{}\n", col, num(hh), path),
                None => {
                    res.push(k("Font", Obj::Dict(vec![k("Helv", Obj::Dict(vec![k("Type", nm("Font")), k("Subtype", nm("Type1")), k("BaseFont", nm("Helvetica")), k("Encoding", nm("WinAnsiEncoding"))]))])));
                    let mut s = format!("/GS gs BT /Helv {} Tf {} 3 {} Td\n", num(*size), col, num(hh - size - 3.0));
                    let lead = size * 1.2;
                    let mut first = true;
                    for line in text.lines() {
                        if !first {
                            s.push_str(&format!("0 {} Td\n", num(-lead)));
                        }
                        first = false;
                        let mut esc = String::new();
                        for ch in line.chars() {
                            let b = if (ch as u32) < 256 { ch as u8 } else { b'?' };
                            match b {
                                b'(' | b')' | b'\\' => {
                                    esc.push('\\');
                                    esc.push(b as char);
                                }
                                32..=126 => esc.push(b as char),
                                _ => esc.push_str(&format!("\\{:03o}", b)),
                            }
                        }
                        s.push_str(&format!("({}) Tj\n", esc));
                    }
                    s.push_str("ET\n");
                    s
                }
            };
            // the content above is laid out upright in the displayed box; turn it into user space for rotated pages
            let c = match rotq {
                90 => format!("0 1 -1 0 {} 0 cm\n{}", num(hh), c),
                270 => format!("0 -1 1 0 0 {} cm\n{}", num(dw), c),
                180 => format!("-1 0 0 -1 {} {} cm\n{}", num(dw), num(hh), c),
                _ => c,
            };
            let ap = form(inc, [0.0, 0.0, wp, hp], c, 1.0, None, res);
            let mut d = base_annot("FreeText", r, pb.obj, *color, 1.0, text, ap);
            d.push(k("DA", Obj::Str(format!("/Helv {} Tf {}", num(*size), col).into_bytes())));
            d.push(k("Q", Obj::Int(0)));
            Some(inc.add(&Obj::Dict(d)))
        }
    }
}

/// Builds the incremental update: for every page, removes the annotations of the types we write ourselves
/// (they are re-created from the in-app model) and appends the new ones. Returns the whole new file.
pub fn apply(pdf: &Pdf, per_page: &[(usize, Vec<Ann>)], also_clear: bool) -> Result<Vec<u8>, String> {
    let pages = pdf.pages();
    let mut inc = Inc::new(pdf);
    for (pi, pnum) in pages.iter().enumerate() {
        let anns: Vec<&Ann> = per_page.iter().filter(|(p, _)| *p == pi).flat_map(|(_, a)| a.iter()).collect();
        let Some(pdict) = pdf.get(*pnum) else { continue };
        let old = match pdict.get("Annots") {
            Some(a) => pdf.resolve(a).and_then(|x| x.arr().cloned()).unwrap_or_default(),
            None => vec![],
        };
        let mut keep: Vec<Obj> = vec![];
        let mut removed = false;
        for r in old {
            let sub = pdf.resolve(&r).and_then(|a| a.get("Subtype").and_then(|s| s.name().map(|x| x.to_string())));
            match sub {
                Some(s) if also_clear && (OURS.contains(&s.as_str()) || (s == "Stamp" && pdf.resolve(&r).and_then(|a| a.get("NM").and_then(|n| if let Obj::Str(b) = n { Some(b.starts_with(b"baca-")) } else { None })).unwrap_or(false))) => removed = true,
                _ => keep.push(r),
            }
        }
        if anns.is_empty() && !removed {
            continue;
        }
        let pb = page_box(pdf, *pnum).ok_or("page box")?;
        for a in anns {
            if let Some(n) = write_ann(&mut inc, &pb, a) {
                keep.push(Obj::Ref(n, 0));
            }
        }
        let mut nd: Vec<(String, Obj)> = match &pdict {
            Obj::Dict(d) => d.iter().filter(|(k, _)| k != "Annots").cloned().collect(),
            _ => continue,
        };
        nd.push(("Annots".into(), Obj::Arr(keep)));
        inc.set(*pnum, &Obj::Dict(nd));
    }
    if inc.objs.is_empty() {
        return Ok((*pdf.data).clone());
    }
    Ok(inc.finish())
}

/// Content-stream operators for a line-ending shape at `tip`, pointing away from `other`.
fn end_ops(tip: (f64, f64), other: (f64, f64), style: u8, w: f64, filled: bool) -> String {
    if style == 0 {
        return String::new();
    }
    let (dx, dy) = (tip.0 - other.0, tip.1 - other.1);
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1e-6 {
        return String::new();
    }
    let u = (dx / len, dy / len);
    let n = (-u.1, u.0);
    let s = (w * 4.0).max(6.0);
    let op = if filled { "B" } else { "S" };
    let pt = |x: f64, y: f64| format!("{} {}", num(x), num(y));
    let rot = |v: (f64, f64), t: f64| (v.0 * t.cos() - v.1 * t.sin(), v.0 * t.sin() + v.1 * t.cos());
    let back = (-u.0, -u.1);
    match style {
        1 | 2 => {
            let (w1, w2) = (rot(back, 0.45), rot(back, -0.45));
            let a = (tip.0 + w1.0 * s, tip.1 + w1.1 * s);
            let b = (tip.0 + w2.0 * s, tip.1 + w2.1 * s);
            if style == 1 {
                format!("{} m {} l {} l S\n", pt(a.0, a.1), pt(tip.0, tip.1), pt(b.0, b.1))
            } else {
                format!("{} m {} l {} l h {}\n", pt(tip.0, tip.1), pt(a.0, a.1), pt(b.0, b.1), op)
            }
        }
        3 => {
            let r = s * 0.4;
            let kk = 0.5523 * r;
            let (cx, cy) = tip;
            format!(
                "{} m {} {} {} c {} {} {} c {} {} {} c {} {} {} c h {}\n",
                pt(cx + r, cy), pt(cx + r, cy + kk), pt(cx + kk, cy + r), pt(cx, cy + r),
                pt(cx - kk, cy + r), pt(cx - r, cy + kk), pt(cx - r, cy),
                pt(cx - r, cy - kk), pt(cx - kk, cy - r), pt(cx, cy - r),
                pt(cx + kk, cy - r), pt(cx + r, cy - kk), pt(cx + r, cy), op
            )
        }
        4 => {
            let h = s * 0.4;
            let c = |a: f64, b: f64| (tip.0 + u.0 * h * a + n.0 * h * b, tip.1 + u.1 * h * a + n.1 * h * b);
            let (p1, p2, p3, p4) = (c(1.0, 1.0), c(1.0, -1.0), c(-1.0, -1.0), c(-1.0, 1.0));
            format!("{} m {} l {} l {} l h {}\n", pt(p1.0, p1.1), pt(p2.0, p2.1), pt(p3.0, p3.1), pt(p4.0, p4.1), op)
        }
        5 => {
            let h = s * 0.5;
            let c = |a: f64, b: f64| (tip.0 + u.0 * h * a + n.0 * h * b, tip.1 + u.1 * h * a + n.1 * h * b);
            let (p1, p2, p3, p4) = (c(1.0, 0.0), c(0.0, 1.0), c(-1.0, 0.0), c(0.0, -1.0));
            format!("{} m {} l {} l {} l h {}\n", pt(p1.0, p1.1), pt(p2.0, p2.1), pt(p3.0, p3.1), pt(p4.0, p4.1), op)
        }
        6 => {
            let h = s * 0.9;
            format!("{} m {} l S\n", pt(tip.0 + n.0 * h, tip.1 + n.1 * h), pt(tip.0 - n.0 * h, tip.1 - n.1 * h))
        }
        _ => {
            let h = s * 0.7;
            // rounded on purpose, like the arrowheads in main.rs: the exact constant moves the mitre
            #[allow(clippy::approx_constant)]
            let d = ((u.0 + n.0) * 0.7071, (u.1 + n.1) * 0.7071);
            format!("{} m {} l S\n", pt(tip.0 + d.0 * h, tip.1 + d.1 * h), pt(tip.0 - d.0 * h, tip.1 - d.1 * h))
        }
    }
}

// ---------------------------------------------------------------- document information (/Info)

pub const INFO_KEYS: [&str; 4] = ["Title", "Author", "Subject", "Keywords"];

/// Decodes a PDF text string: UTF-16BE (BOM FE FF), UTF-16LE (FF FE), UTF-8 (BOM) or PDFDocEncoding (taken as Latin-1).
/// One byte of PDFDocEncoding, the encoding a plain (non-UTF-16) PDF text string uses. It is Latin-1 everywhere
/// except two ranges, where a title written by another program would otherwise show up as a control character or
/// the wrong symbol.
pub fn pdfdoc_char(b: u8) -> char {
    match b {
        0x18 => '\u{2d8}',
        0x19 => '\u{2c7}',
        0x1a => '\u{2c6}',
        0x1b => '\u{2d9}',
        0x1c => '\u{2dd}',
        0x1d => '\u{2db}',
        0x1e => '\u{2da}',
        0x1f => '\u{2dc}',
        0x80 => '\u{2022}',
        0x81 => '\u{2020}',
        0x82 => '\u{2021}',
        0x83 => '\u{2026}',
        0x84 => '\u{2014}',
        0x85 => '\u{2013}',
        0x86 => '\u{192}',
        0x87 => '\u{2044}',
        0x88 => '\u{2039}',
        0x89 => '\u{203a}',
        0x8a => '\u{2212}',
        0x8b => '\u{2030}',
        0x8c => '\u{201e}',
        0x8d => '\u{201c}',
        0x8e => '\u{201d}',
        0x8f => '\u{2018}',
        0x90 => '\u{2019}',
        0x91 => '\u{201a}',
        0x92 => '\u{2122}',
        0x93 => '\u{fb01}',
        0x94 => '\u{fb02}',
        0x95 => '\u{141}',
        0x96 => '\u{152}',
        0x97 => '\u{160}',
        0x98 => '\u{178}',
        0x99 => '\u{17d}',
        0x9a => '\u{131}',
        0x9b => '\u{142}',
        0x9c => '\u{153}',
        0x9d => '\u{161}',
        0x9e => '\u{17e}',
        0xa0 => '\u{20ac}',
        _ => b as char,
    }
}

pub fn pdf_text(b: &[u8]) -> String {
    if b.starts_with(&[0xFE, 0xFF]) {
        let u: Vec<u16> = b[2..].chunks(2).filter(|c| c.len() == 2).map(|c| ((c[0] as u16) << 8) | c[1] as u16).collect();
        String::from_utf16_lossy(&u)
    } else if b.starts_with(&[0xFF, 0xFE]) {
        let u: Vec<u16> = b[2..].chunks(2).filter(|c| c.len() == 2).map(|c| ((c[1] as u16) << 8) | c[0] as u16).collect();
        String::from_utf16_lossy(&u)
    } else if b.starts_with(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8_lossy(&b[3..]).to_string()
    } else {
        b.iter().map(|&c| pdfdoc_char(c)).collect()
    }
}

fn info_dict(pdf: &Pdf) -> (Option<u32>, Vec<(String, Obj)>) {
    match pdf.trailer_get("Info") {
        Some(Obj::Ref(n, _)) => match pdf.get(*n) {
            Some(Obj::Dict(d)) => (Some(*n), d),
            _ => (None, vec![]),
        },
        Some(Obj::Dict(d)) => (None, d.clone()),
        _ => (None, vec![]),
    }
}

/// Reading direction from /ViewerPreferences /Direction: Some(true) = R2L, Some(false) = L2R, None = not set.
pub fn read_direction(pdf: &Pdf) -> Option<bool> {
    let root = pdf.resolve(pdf.trailer_get("Root")?)?;
    let vp = pdf.resolve(root.get("ViewerPreferences")?)?;
    let d = pdf.resolve(vp.get("Direction")?)?;
    match d.name()? {
        "R2L" => Some(true),
        "L2R" => Some(false),
        _ => None,
    }
}

/// Title, Author, Subject, Keywords from the document information dictionary (empty when missing).
pub fn read_info(pdf: &Pdf) -> [String; 5] {
    let (_, d) = info_dict(pdf);
    let mut out: [String; 5] = Default::default();
    for (i, k) in INFO_KEYS.iter().enumerate() {
        if let Some((_, v)) = d.iter().find(|(n, _)| n == k) {
            if let Some(Obj::Str(b)) = pdf.resolve(v) {
                out[i] = pdf_text(&b);
            }
        }
    }
    out[4] = match read_direction(pdf) { Some(true) => "R2L".into(), Some(false) => "L2R".into(), None => String::new() };
    out
}

/// Read-only /Info entries (Creator, Producer, dates) as (key, text), skipping the empty ones.
pub fn read_extra(pdf: &Pdf) -> Vec<(String, String)> {
    let (_, d) = info_dict(pdf);
    let mut out = vec![];
    for k in ["Creator", "Producer", "CreationDate", "ModDate"] {
        if let Some((_, v)) = d.iter().find(|(n, _)| n == k) {
            if let Some(Obj::Str(b)) = pdf.resolve(v) {
                let t = pdf_text(&b);
                if !t.trim().is_empty() { out.push((k.to_string(), t)); }
            }
        }
    }
    out
}

/// Sets or removes /ViewerPreferences /Direction in the catalog (incremental update object list).
fn set_direction(inc: &mut Inc, pdf: &Pdf, dir: &str) {
    let Some(Obj::Ref(rn, _)) = pdf.trailer_get("Root").cloned() else { return };
    let Some(Obj::Dict(mut cat)) = pdf.get(rn) else { return };
    let mut vp_ref: Option<u32> = None;
    let mut vp: Vec<(String, Obj)> = vec![];
    if let Some((_, v)) = cat.iter().find(|(k, _)| k == "ViewerPreferences") {
        match v {
            Obj::Ref(n, _) => { vp_ref = Some(*n); if let Some(Obj::Dict(d)) = pdf.get(*n) { vp = d; } }
            Obj::Dict(d) => vp = d.clone(),
            _ => {}
        }
    }
    vp.retain(|(k, _)| k != "Direction");
    if !dir.is_empty() { vp.push(("Direction".to_string(), Obj::Name(dir.to_string()))); }
    match vp_ref {
        Some(n) => inc.set(n, &Obj::Dict(vp)),
        None => {
            cat.retain(|(k, _)| k != "ViewerPreferences");
            if !vp.is_empty() { cat.push(("ViewerPreferences".to_string(), Obj::Dict(vp))); }
            inc.set(rn, &Obj::Dict(cat));
        }
    }
}

/// Appends an update that sets Title, Author, Subject and Keywords in /Info (empty = removed). Other Info
/// entries, the page content and everything before the update stay byte for byte as they were.
pub fn apply_info(pdf: &Pdf, vals: &[String; 5]) -> Result<Vec<u8>, String> {
    let (num, old) = info_dict(pdf);
    let mut nd: Vec<(String, Obj)> = old.into_iter().filter(|(k, _)| !INFO_KEYS.contains(&k.as_str())).collect();
    for (i, k) in INFO_KEYS.iter().enumerate() {
        let v = vals[i].trim();
        if !v.is_empty() {
            nd.push(((*k).to_string(), text_str(v)));
        }
    }
    let mut inc = Inc::new(pdf);
    let want_dir = match vals[4].as_str() { "R2L" | "L2R" => vals[4].as_str(), _ => "" };
    let cur_dir = match read_direction(pdf) { Some(true) => "R2L", Some(false) => "L2R", None => "" };
    if want_dir != cur_dir { set_direction(&mut inc, pdf, want_dir); }
    match num {
        Some(n) => inc.set(n, &Obj::Dict(nd)),
        None => {
            let n = inc.add(&Obj::Dict(nd));
            inc.info = Some(Obj::Ref(n, 0));
        }
    }
    Ok(inc.finish())
}

#[cfg(test)]
mod hostile_input {
    use super::*;

    /// A classic-xref file whose objects are the given bodies (object n is `objs[n-1]`, object 1 is the catalog).
    fn build(objs: &[&str]) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offs = vec![];
        for (i, o) in objs.iter().enumerate() {
            offs.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{}\nendobj\n", i + 1, o).as_bytes());
        }
        let x = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
        for o in &offs {
            out.extend_from_slice(format!("{:010} 00000 n \n", o).as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n", objs.len() + 1, x).as_bytes());
        out
    }

    #[test]
    fn a_length_that_points_at_its_own_stream_does_not_recurse() {
        let d = build(&["<< /Type /Catalog /Pages 2 0 R >>", "<< /Type /Pages /Kids [] /Count 0 >>", "<< /Length 3 0 R >>\nstream\nabc\nendstream"]);
        let p = Pdf::open(d).unwrap();
        assert!(matches!(p.get(3), Some(Obj::Stream(_, _))));
    }

    #[test]
    fn a_negative_or_huge_length_does_not_panic() {
        for l in ["-5", "9223372036854775807", "99999999999999999"] {
            let body = format!("<< /Length {} >>\nstream\nabc\nendstream", l);
            let d = build(&["<< /Type /Catalog /Pages 2 0 R >>", "<< /Type /Pages /Kids [] /Count 0 >>", body.as_str()]);
            let p = Pdf::open(d).unwrap();
            assert!(p.get(3).is_some(), "length {l}");
        }
    }

    #[test]
    fn an_object_stream_that_sits_inside_itself_is_refused() {
        let mut p = Pdf { data: Default::default(), xref: HashMap::new(), trailer: vec![], last_xref: 0, xref_is_stream: false, cache: Default::default(), ostm: Default::default(), gen: Default::default() };
        p.xref.insert(5, Ent::InStm(5, 0));
        assert!(p.get(5).is_none());
        p.xref.insert(6, Ent::InStm(7, 0));
        p.xref.insert(7, Ent::InStm(6, 0));
        assert!(p.get(6).is_none());
    }

    #[test]
    fn an_xref_stream_with_empty_rows_is_an_error_and_not_a_loop() {
        for w in ["[0 0 0]", "[1 -1 2]", "[9 9 9]"] {
            let body = format!("1 0 obj\n<< /Type /XRef /W {} /Size 10 /Index [0 4000000000] /Root 1 0 R /Length 0 >>\nstream\n\nendstream\nendobj\nstartxref\n9\n%%EOF\n", w);
            let d = format!("%PDF-1.5\n{}", body).into_bytes();
            assert!(Pdf::open(d).is_err(), "W {w}");
        }
    }

    #[test]
    fn nan_and_inf_are_not_numbers() {
        assert!(P { d: b"inf", i: 0 }.obj(0).is_none());
        assert!(P { d: b"-nan", i: 0 }.obj(0).is_none());
        assert!(matches!(P { d: b"-1.5", i: 0 }.obj(0), Some(Obj::Real(r)) if r == -1.5));
        assert_eq!(num(f64::NAN), "0");
        assert_eq!(num(f64::INFINITY), "0");
    }
}
