// SPDX-License-Identifier: GPL-3.0-or-later

//! Arabic text for PDFium's plain text drawing, which does not shape or reorder by itself: letters
//! are replaced by their joined presentation forms and each line is put into visual (right to left)
//! order, so a font with Arabic presentation forms (Segoe UI, Arial) shows the text correctly.

use arabic_reshaper::ArabicReshaper;
use unicode_bidi::{BidiInfo, Level};

/// Whether the text has any Arabic letters at all.
pub fn has_arabic(text: &str) -> bool {
    text.chars().any(|c| matches!(c as u32, 0x0600..=0x06FF | 0x0750..=0x077F | 0x0870..=0x089F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF))
}

/// Like `shape`, but with a left-to-right base direction: a path or URL that holds Arabic words keeps its
/// left-to-right order and only the Arabic runs inside it are reordered.
pub fn shape_ltr(text: &str) -> String {
    if !has_arabic(text) {
        return text.to_string();
    }
    text.split('\n')
        .map(|line| marks_first(&layout_line(line.trim_end_matches('\r'), false).vis.iter().map(|g| g.ch).collect::<String>()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A path for display: folders stay in left-to-right order (the separators are not allowed to glue Arabic folder names
/// into one right-to-left run); each name is shaped on its own.
pub fn shape_path(path: &str) -> String {
    let mut out = String::new();
    let mut cur = String::new();
    for c in path.chars() {
        if c == '\\' || c == '/' { out.push_str(&shape_ltr(&cur)); cur.clear(); out.push(c); } else { cur.push(c); }
    }
    out.push_str(&shape_ltr(&cur));
    out
}

/// One paragraph reshaped and reordered for left-to-right drawing. Text without Arabic comes back
/// as it was.
pub fn shape(text: &str) -> String {
    if !has_arabic(text) {
        return text.to_string();
    }
    // One right-to-left paragraph per line, drawn with the same layout the editors use.
    text.split('\n')
        .map(|line| marks_first(&layout_line(line.trim_end_matches('\r'), true).vis.iter().map(|g| g.ch).collect::<String>()))
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------------------------
// Core line layout shared by every editable field: joins letters, applies the bidi algorithm, and
// keeps the map between logical characters (what is stored and edited) and visual glyphs (what is
// drawn), so caret, selection and hit testing work on the same data as the drawing.

/// One drawn glyph, in visual (left to right) order.
#[derive(Clone, Copy)]
pub struct VG {
    /// Index of the shaped character this glyph is.
    pub sj: usize,
    pub ch: char,
    /// The glyph sits in a right-to-left run.
    pub rtl: bool,
}

pub struct Lay {
    pub vis: Vec<VG>,
    /// For every logical boundary 0..=n, the shaped boundary it falls on.
    pub bmap: Vec<usize>,
    pub m: usize,
    /// Visual position of each shaped character.
    pub vpos: Vec<usize>,
}

/// Marks that sit under their letter (kasra, kasratan, subscript alef and the like); the others sit above it.
pub fn mark_below(c: char) -> bool {
    matches!(c as u32, 0x0650 | 0x064D | 0x0655 | 0x0656 | 0x065C | 0x065F | 0x061A | 0x06E3 | 0x06ED)
}

/// egui draws glyphs one after another and knows nothing of the font's mark positioning (GPOS). A mark has no
/// width and its outline starts at its own origin, so a mark drawn AFTER its letter lands on the NEXT letter;
/// drawn BEFORE it, it sits over the letter it belongs to. For display strings only: the editing fields keep the
/// letter first (their caret map is one to one with it) and place the marks themselves.
fn marks_first(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut base: Option<char> = None;
    for c in s.chars() {
        if is_mark(c) {
            out.push(c);
        } else if let Some(b) = base.replace(c) {
            out.push(b);
        }
    }
    if let Some(b) = base {
        out.push(b);
    }
    out
}

pub fn is_mark(c: char) -> bool {
    matches!(c as u32, 0x0610..=0x061A | 0x064B..=0x065F | 0x0670 | 0x08CA..=0x08E1 | 0x08E3..=0x08FF | 0x06D6..=0x06DC | 0x06DF..=0x06E4 | 0x06E7 | 0x06E8 | 0x06EA..=0x06ED)
}

/// Direction of the first strong letter, if there is one.
pub fn first_strong_rtl(t: &str) -> Option<bool> {
    for c in t.chars() {
        let u = c as u32;
        if matches!(u, 0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF) && c.is_alphabetic() {
            return Some(true);
        }
        if c.is_alphabetic() {
            return Some(false);
        }
    }
    None
}

fn mirror_ch(c: char) -> char {
    match c {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        '\u{00AB}' => '\u{00BB}',
        '\u{00BB}' => '\u{00AB}',
        c => c,
    }
}

fn build_lay(text: &str, base_rtl: bool) -> Lay {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let (shaped, mut bmap): (Vec<char>, Vec<usize>) = if has_arabic(text) {
        let mut r = ArabicReshaper::new();
        r.configuration.insert("delete_harakat", false);
        let s: Vec<char> = r.reshape(text).chars().collect();
        let mut b = Vec::with_capacity(n + 1);
        let mut prev = 0usize;
        // Joining never crosses whitespace, so reshape per word prefix (linear, not quadratic).
        let mut seg_start = 0usize;
        let mut base = 0usize;
        for k in 0..=n {
            if k > seg_start && k <= n && k > 0 && chars[k - 1].is_whitespace() {
                let whole: String = chars[seg_start..k].iter().collect();
                base += r.reshape(&whole).chars().count();
                seg_start = k;
            }
            let pre: String = chars[seg_start..k].iter().collect();
            let v = if k == n { s.len() } else { base + r.reshape(&pre).chars().count() };
            let v = v.max(prev).min(s.len());
            prev = v;
            b.push(v);
        }
        (s, b)
    } else {
        (chars.clone(), (0..=n).collect())
    };
    let m = shaped.len();
    if bmap.is_empty() {
        bmap.push(0);
    }
    let mut vis: Vec<VG> = Vec::with_capacity(m);
    if m > 0 {
        let st: String = shaped.iter().collect();
        let bidi = BidiInfo::new(&st, Some(if base_rtl { Level::rtl() } else { Level::ltr() }));
        let mut byte_to_char = vec![0usize; st.len() + 1];
        let mut bi = 0usize;
        for (ci, c) in shaped.iter().enumerate() {
            for _ in 0..c.len_utf8() {
                byte_to_char[bi] = ci;
                bi += 1;
            }
        }
        byte_to_char[st.len()] = m;
        if let Some(para) = bidi.paragraphs.first() {
            let (levels, runs) = bidi.visual_runs(para, para.range.clone());
            for run in runs {
                let (lo, hi) = (byte_to_char[run.start], byte_to_char[run.end.min(st.len())]);
                let rtl = levels[run.start].is_rtl();
                let mut clusters: Vec<Vec<usize>> = Vec::new();
                for j in lo..hi {
                    if is_mark(shaped[j]) && !clusters.is_empty() {
                        clusters.last_mut().unwrap().push(j);
                    } else {
                        clusters.push(vec![j]);
                    }
                }
                if rtl {
                    clusters.reverse();
                }
                for cl in clusters {
                    for j in cl {
                        vis.push(VG { sj: j, ch: if rtl { mirror_ch(shaped[j]) } else { shaped[j] }, rtl });
                    }
                }
            }
        }
        if vis.len() != m {
            vis = shaped.iter().enumerate().map(|(j, c)| VG { sj: j, ch: *c, rtl: false }).collect();
        }
    }
    let mut vpos = vec![0usize; m];
    for (i, g) in vis.iter().enumerate() {
        vpos[g.sj] = i;
    }
    Lay { vis, bmap, m, vpos }
}

thread_local! {
    // one map per base direction, so a lookup can use the &str as it is (a (String, bool) key meant building a
    // String for every lookup, on every frame, for every line on screen)
    static LAY_CACHE: std::cell::RefCell<[std::collections::HashMap<String, std::rc::Rc<Lay>>; 2]> = std::cell::RefCell::new([std::collections::HashMap::new(), std::collections::HashMap::new()]);
}

/// Layout of one line, cached while the text does not change.
pub fn layout_line(text: &str, base_rtl: bool) -> std::rc::Rc<Lay> {
    LAY_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let m = &mut c[base_rtl as usize];
        if let Some(l) = m.get(text) {
            return l.clone();
        }
        // a page of Arabic text easily holds more than 400 different lines: clearing at that size rebuilt every
        // layout on every frame
        if m.len() > 3000 {
            m.clear();
        }
        let l = std::rc::Rc::new(build_lay(text, base_rtl));
        m.insert(text.to_string(), l.clone());
        l
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_untouched() {
        assert_eq!(shape("Hello"), "Hello");
        assert!(!has_arabic("Hello"));
    }

    #[test]
    fn arabic_is_joined_and_reversed() {
        let shaped = shape("سلام");
        // Every letter is now a presentation form, and the visual order starts with the first
        // letter of the word (seen on the right), so the codepoints read back to front.
        assert!(shaped.chars().all(|c| (c as u32) >= 0xFE70 || c == ' '));
        assert!(shaped.chars().count() >= 3);
        let reshaped_only = arabic_reshaper::arabic_reshape("سلام");
        assert_ne!(shaped, reshaped_only, "bidi must reverse the order");
        assert_eq!(shaped, reshaped_only.chars().rev().collect::<String>());
    }

    #[test]
    fn lam_alef_becomes_the_ligature() {
        let shaped = shape("لا");
        assert_eq!(shaped.chars().count(), 1, "lam-alef must be one glyph: {:?}", shaped);
        assert!((0xFEF5..=0xFEFC).contains(&(shaped.chars().next().unwrap() as u32)));
    }

    #[test]
    fn harakat_are_kept() {
        let shaped = shape("سَلَام");
        assert!(shaped.contains('\u{064E}'), "fatha must survive: {:?}", shaped);
    }

    #[test]
    fn a_mark_is_drawn_before_its_letter() {
        let chars: Vec<char> = shape("بَ").chars().collect();
        assert_eq!(chars.len(), 2);
        assert!(is_mark(chars[0]) && !is_mark(chars[1]), "{:?}", chars);
        // two marks on one letter keep their order, both before it
        let two: Vec<char> = shape("بَّ").chars().collect();
        assert_eq!(two.len(), 3);
        assert!(is_mark(two[0]) && is_mark(two[1]) && !is_mark(two[2]), "{:?}", two);
    }

    #[test]
    fn quranic_and_extended_marks_are_marks() {
        for c in ['\u{0610}', '\u{0611}', '\u{061A}', '\u{08D3}', '\u{08F0}'] {
            assert!(is_mark(c), "{:04X}", c as u32);
        }
        assert!(!is_mark('ب') && !is_mark('a'));
    }

    #[test]
    fn a_carriage_return_is_not_drawn() {
        assert!(!shape("مرحبا\r\nبكم").contains('\r'));
    }

    #[test]
    fn numbers_stay_between_the_words() {
        let shaped = shape("صفحة 3 من 10");
        assert!(shaped.contains('3'));
        assert!(shaped.contains("10"));
    }
}

/// Presentation forms (U+FB50..U+FEFF) taken from the Unicode compatibility decomposition: the shaped
/// glyph a producer stored comes back as the letters it was made of. Lam-alef ligatures give two letters,
/// the hamza forms give their base letter, and the ligatures in the U+FB50..U+FDFF block come apart too.
/// Sorted by code point.
const PF_DECOMP: &[(u32, &str)] = &[
    (0xFB50, "\u{671}"),
    (0xFB51, "\u{671}"),
    (0xFB52, "\u{67B}"),
    (0xFB53, "\u{67B}"),
    (0xFB54, "\u{67B}"),
    (0xFB55, "\u{67B}"),
    (0xFB56, "\u{67E}"),
    (0xFB57, "\u{67E}"),
    (0xFB58, "\u{67E}"),
    (0xFB59, "\u{67E}"),
    (0xFB5A, "\u{680}"),
    (0xFB5B, "\u{680}"),
    (0xFB5C, "\u{680}"),
    (0xFB5D, "\u{680}"),
    (0xFB5E, "\u{67A}"),
    (0xFB5F, "\u{67A}"),
    (0xFB60, "\u{67A}"),
    (0xFB61, "\u{67A}"),
    (0xFB62, "\u{67F}"),
    (0xFB63, "\u{67F}"),
    (0xFB64, "\u{67F}"),
    (0xFB65, "\u{67F}"),
    (0xFB66, "\u{679}"),
    (0xFB67, "\u{679}"),
    (0xFB68, "\u{679}"),
    (0xFB69, "\u{679}"),
    (0xFB6A, "\u{6A4}"),
    (0xFB6B, "\u{6A4}"),
    (0xFB6C, "\u{6A4}"),
    (0xFB6D, "\u{6A4}"),
    (0xFB6E, "\u{6A6}"),
    (0xFB6F, "\u{6A6}"),
    (0xFB70, "\u{6A6}"),
    (0xFB71, "\u{6A6}"),
    (0xFB72, "\u{684}"),
    (0xFB73, "\u{684}"),
    (0xFB74, "\u{684}"),
    (0xFB75, "\u{684}"),
    (0xFB76, "\u{683}"),
    (0xFB77, "\u{683}"),
    (0xFB78, "\u{683}"),
    (0xFB79, "\u{683}"),
    (0xFB7A, "\u{686}"),
    (0xFB7B, "\u{686}"),
    (0xFB7C, "\u{686}"),
    (0xFB7D, "\u{686}"),
    (0xFB7E, "\u{687}"),
    (0xFB7F, "\u{687}"),
    (0xFB80, "\u{687}"),
    (0xFB81, "\u{687}"),
    (0xFB82, "\u{68D}"),
    (0xFB83, "\u{68D}"),
    (0xFB84, "\u{68C}"),
    (0xFB85, "\u{68C}"),
    (0xFB86, "\u{68E}"),
    (0xFB87, "\u{68E}"),
    (0xFB88, "\u{688}"),
    (0xFB89, "\u{688}"),
    (0xFB8A, "\u{698}"),
    (0xFB8B, "\u{698}"),
    (0xFB8C, "\u{691}"),
    (0xFB8D, "\u{691}"),
    (0xFB8E, "\u{6A9}"),
    (0xFB8F, "\u{6A9}"),
    (0xFB90, "\u{6A9}"),
    (0xFB91, "\u{6A9}"),
    (0xFB92, "\u{6AF}"),
    (0xFB93, "\u{6AF}"),
    (0xFB94, "\u{6AF}"),
    (0xFB95, "\u{6AF}"),
    (0xFB96, "\u{6B3}"),
    (0xFB97, "\u{6B3}"),
    (0xFB98, "\u{6B3}"),
    (0xFB99, "\u{6B3}"),
    (0xFB9A, "\u{6B1}"),
    (0xFB9B, "\u{6B1}"),
    (0xFB9C, "\u{6B1}"),
    (0xFB9D, "\u{6B1}"),
    (0xFB9E, "\u{6BA}"),
    (0xFB9F, "\u{6BA}"),
    (0xFBA0, "\u{6BB}"),
    (0xFBA1, "\u{6BB}"),
    (0xFBA2, "\u{6BB}"),
    (0xFBA3, "\u{6BB}"),
    (0xFBA4, "\u{6C0}"),
    (0xFBA5, "\u{6C0}"),
    (0xFBA6, "\u{6C1}"),
    (0xFBA7, "\u{6C1}"),
    (0xFBA8, "\u{6C1}"),
    (0xFBA9, "\u{6C1}"),
    (0xFBAA, "\u{6BE}"),
    (0xFBAB, "\u{6BE}"),
    (0xFBAC, "\u{6BE}"),
    (0xFBAD, "\u{6BE}"),
    (0xFBAE, "\u{6D2}"),
    (0xFBAF, "\u{6D2}"),
    (0xFBB0, "\u{6D3}"),
    (0xFBB1, "\u{6D3}"),
    (0xFBD3, "\u{6AD}"),
    (0xFBD4, "\u{6AD}"),
    (0xFBD5, "\u{6AD}"),
    (0xFBD6, "\u{6AD}"),
    (0xFBD7, "\u{6C7}"),
    (0xFBD8, "\u{6C7}"),
    (0xFBD9, "\u{6C6}"),
    (0xFBDA, "\u{6C6}"),
    (0xFBDB, "\u{6C8}"),
    (0xFBDC, "\u{6C8}"),
    (0xFBDD, "\u{6C7}\u{674}"),
    (0xFBDE, "\u{6CB}"),
    (0xFBDF, "\u{6CB}"),
    (0xFBE0, "\u{6C5}"),
    (0xFBE1, "\u{6C5}"),
    (0xFBE2, "\u{6C9}"),
    (0xFBE3, "\u{6C9}"),
    (0xFBE4, "\u{6D0}"),
    (0xFBE5, "\u{6D0}"),
    (0xFBE6, "\u{6D0}"),
    (0xFBE7, "\u{6D0}"),
    (0xFBE8, "\u{649}"),
    (0xFBE9, "\u{649}"),
    (0xFBEA, "\u{626}\u{627}"),
    (0xFBEB, "\u{626}\u{627}"),
    (0xFBEC, "\u{626}\u{6D5}"),
    (0xFBED, "\u{626}\u{6D5}"),
    (0xFBEE, "\u{626}\u{648}"),
    (0xFBEF, "\u{626}\u{648}"),
    (0xFBF0, "\u{626}\u{6C7}"),
    (0xFBF1, "\u{626}\u{6C7}"),
    (0xFBF2, "\u{626}\u{6C6}"),
    (0xFBF3, "\u{626}\u{6C6}"),
    (0xFBF4, "\u{626}\u{6C8}"),
    (0xFBF5, "\u{626}\u{6C8}"),
    (0xFBF6, "\u{626}\u{6D0}"),
    (0xFBF7, "\u{626}\u{6D0}"),
    (0xFBF8, "\u{626}\u{6D0}"),
    (0xFBF9, "\u{626}\u{649}"),
    (0xFBFA, "\u{626}\u{649}"),
    (0xFBFB, "\u{626}\u{649}"),
    (0xFBFC, "\u{6CC}"),
    (0xFBFD, "\u{6CC}"),
    (0xFBFE, "\u{6CC}"),
    (0xFBFF, "\u{6CC}"),
    (0xFC00, "\u{626}\u{62C}"),
    (0xFC01, "\u{626}\u{62D}"),
    (0xFC02, "\u{626}\u{645}"),
    (0xFC03, "\u{626}\u{649}"),
    (0xFC04, "\u{626}\u{64A}"),
    (0xFC05, "\u{628}\u{62C}"),
    (0xFC06, "\u{628}\u{62D}"),
    (0xFC07, "\u{628}\u{62E}"),
    (0xFC08, "\u{628}\u{645}"),
    (0xFC09, "\u{628}\u{649}"),
    (0xFC0A, "\u{628}\u{64A}"),
    (0xFC0B, "\u{62A}\u{62C}"),
    (0xFC0C, "\u{62A}\u{62D}"),
    (0xFC0D, "\u{62A}\u{62E}"),
    (0xFC0E, "\u{62A}\u{645}"),
    (0xFC0F, "\u{62A}\u{649}"),
    (0xFC10, "\u{62A}\u{64A}"),
    (0xFC11, "\u{62B}\u{62C}"),
    (0xFC12, "\u{62B}\u{645}"),
    (0xFC13, "\u{62B}\u{649}"),
    (0xFC14, "\u{62B}\u{64A}"),
    (0xFC15, "\u{62C}\u{62D}"),
    (0xFC16, "\u{62C}\u{645}"),
    (0xFC17, "\u{62D}\u{62C}"),
    (0xFC18, "\u{62D}\u{645}"),
    (0xFC19, "\u{62E}\u{62C}"),
    (0xFC1A, "\u{62E}\u{62D}"),
    (0xFC1B, "\u{62E}\u{645}"),
    (0xFC1C, "\u{633}\u{62C}"),
    (0xFC1D, "\u{633}\u{62D}"),
    (0xFC1E, "\u{633}\u{62E}"),
    (0xFC1F, "\u{633}\u{645}"),
    (0xFC20, "\u{635}\u{62D}"),
    (0xFC21, "\u{635}\u{645}"),
    (0xFC22, "\u{636}\u{62C}"),
    (0xFC23, "\u{636}\u{62D}"),
    (0xFC24, "\u{636}\u{62E}"),
    (0xFC25, "\u{636}\u{645}"),
    (0xFC26, "\u{637}\u{62D}"),
    (0xFC27, "\u{637}\u{645}"),
    (0xFC28, "\u{638}\u{645}"),
    (0xFC29, "\u{639}\u{62C}"),
    (0xFC2A, "\u{639}\u{645}"),
    (0xFC2B, "\u{63A}\u{62C}"),
    (0xFC2C, "\u{63A}\u{645}"),
    (0xFC2D, "\u{641}\u{62C}"),
    (0xFC2E, "\u{641}\u{62D}"),
    (0xFC2F, "\u{641}\u{62E}"),
    (0xFC30, "\u{641}\u{645}"),
    (0xFC31, "\u{641}\u{649}"),
    (0xFC32, "\u{641}\u{64A}"),
    (0xFC33, "\u{642}\u{62D}"),
    (0xFC34, "\u{642}\u{645}"),
    (0xFC35, "\u{642}\u{649}"),
    (0xFC36, "\u{642}\u{64A}"),
    (0xFC37, "\u{643}\u{627}"),
    (0xFC38, "\u{643}\u{62C}"),
    (0xFC39, "\u{643}\u{62D}"),
    (0xFC3A, "\u{643}\u{62E}"),
    (0xFC3B, "\u{643}\u{644}"),
    (0xFC3C, "\u{643}\u{645}"),
    (0xFC3D, "\u{643}\u{649}"),
    (0xFC3E, "\u{643}\u{64A}"),
    (0xFC3F, "\u{644}\u{62C}"),
    (0xFC40, "\u{644}\u{62D}"),
    (0xFC41, "\u{644}\u{62E}"),
    (0xFC42, "\u{644}\u{645}"),
    (0xFC43, "\u{644}\u{649}"),
    (0xFC44, "\u{644}\u{64A}"),
    (0xFC45, "\u{645}\u{62C}"),
    (0xFC46, "\u{645}\u{62D}"),
    (0xFC47, "\u{645}\u{62E}"),
    (0xFC48, "\u{645}\u{645}"),
    (0xFC49, "\u{645}\u{649}"),
    (0xFC4A, "\u{645}\u{64A}"),
    (0xFC4B, "\u{646}\u{62C}"),
    (0xFC4C, "\u{646}\u{62D}"),
    (0xFC4D, "\u{646}\u{62E}"),
    (0xFC4E, "\u{646}\u{645}"),
    (0xFC4F, "\u{646}\u{649}"),
    (0xFC50, "\u{646}\u{64A}"),
    (0xFC51, "\u{647}\u{62C}"),
    (0xFC52, "\u{647}\u{645}"),
    (0xFC53, "\u{647}\u{649}"),
    (0xFC54, "\u{647}\u{64A}"),
    (0xFC55, "\u{64A}\u{62C}"),
    (0xFC56, "\u{64A}\u{62D}"),
    (0xFC57, "\u{64A}\u{62E}"),
    (0xFC58, "\u{64A}\u{645}"),
    (0xFC59, "\u{64A}\u{649}"),
    (0xFC5A, "\u{64A}\u{64A}"),
    (0xFC5B, "\u{630}\u{670}"),
    (0xFC5C, "\u{631}\u{670}"),
    (0xFC5D, "\u{649}\u{670}"),
    (0xFC5E, "\u{20}\u{64C}\u{651}"),
    (0xFC5F, "\u{20}\u{64D}\u{651}"),
    (0xFC60, "\u{20}\u{64E}\u{651}"),
    (0xFC61, "\u{20}\u{64F}\u{651}"),
    (0xFC62, "\u{20}\u{650}\u{651}"),
    (0xFC63, "\u{20}\u{651}\u{670}"),
    (0xFC64, "\u{626}\u{631}"),
    (0xFC65, "\u{626}\u{632}"),
    (0xFC66, "\u{626}\u{645}"),
    (0xFC67, "\u{626}\u{646}"),
    (0xFC68, "\u{626}\u{649}"),
    (0xFC69, "\u{626}\u{64A}"),
    (0xFC6A, "\u{628}\u{631}"),
    (0xFC6B, "\u{628}\u{632}"),
    (0xFC6C, "\u{628}\u{645}"),
    (0xFC6D, "\u{628}\u{646}"),
    (0xFC6E, "\u{628}\u{649}"),
    (0xFC6F, "\u{628}\u{64A}"),
    (0xFC70, "\u{62A}\u{631}"),
    (0xFC71, "\u{62A}\u{632}"),
    (0xFC72, "\u{62A}\u{645}"),
    (0xFC73, "\u{62A}\u{646}"),
    (0xFC74, "\u{62A}\u{649}"),
    (0xFC75, "\u{62A}\u{64A}"),
    (0xFC76, "\u{62B}\u{631}"),
    (0xFC77, "\u{62B}\u{632}"),
    (0xFC78, "\u{62B}\u{645}"),
    (0xFC79, "\u{62B}\u{646}"),
    (0xFC7A, "\u{62B}\u{649}"),
    (0xFC7B, "\u{62B}\u{64A}"),
    (0xFC7C, "\u{641}\u{649}"),
    (0xFC7D, "\u{641}\u{64A}"),
    (0xFC7E, "\u{642}\u{649}"),
    (0xFC7F, "\u{642}\u{64A}"),
    (0xFC80, "\u{643}\u{627}"),
    (0xFC81, "\u{643}\u{644}"),
    (0xFC82, "\u{643}\u{645}"),
    (0xFC83, "\u{643}\u{649}"),
    (0xFC84, "\u{643}\u{64A}"),
    (0xFC85, "\u{644}\u{645}"),
    (0xFC86, "\u{644}\u{649}"),
    (0xFC87, "\u{644}\u{64A}"),
    (0xFC88, "\u{645}\u{627}"),
    (0xFC89, "\u{645}\u{645}"),
    (0xFC8A, "\u{646}\u{631}"),
    (0xFC8B, "\u{646}\u{632}"),
    (0xFC8C, "\u{646}\u{645}"),
    (0xFC8D, "\u{646}\u{646}"),
    (0xFC8E, "\u{646}\u{649}"),
    (0xFC8F, "\u{646}\u{64A}"),
    (0xFC90, "\u{649}\u{670}"),
    (0xFC91, "\u{64A}\u{631}"),
    (0xFC92, "\u{64A}\u{632}"),
    (0xFC93, "\u{64A}\u{645}"),
    (0xFC94, "\u{64A}\u{646}"),
    (0xFC95, "\u{64A}\u{649}"),
    (0xFC96, "\u{64A}\u{64A}"),
    (0xFC97, "\u{626}\u{62C}"),
    (0xFC98, "\u{626}\u{62D}"),
    (0xFC99, "\u{626}\u{62E}"),
    (0xFC9A, "\u{626}\u{645}"),
    (0xFC9B, "\u{626}\u{647}"),
    (0xFC9C, "\u{628}\u{62C}"),
    (0xFC9D, "\u{628}\u{62D}"),
    (0xFC9E, "\u{628}\u{62E}"),
    (0xFC9F, "\u{628}\u{645}"),
    (0xFCA0, "\u{628}\u{647}"),
    (0xFCA1, "\u{62A}\u{62C}"),
    (0xFCA2, "\u{62A}\u{62D}"),
    (0xFCA3, "\u{62A}\u{62E}"),
    (0xFCA4, "\u{62A}\u{645}"),
    (0xFCA5, "\u{62A}\u{647}"),
    (0xFCA6, "\u{62B}\u{645}"),
    (0xFCA7, "\u{62C}\u{62D}"),
    (0xFCA8, "\u{62C}\u{645}"),
    (0xFCA9, "\u{62D}\u{62C}"),
    (0xFCAA, "\u{62D}\u{645}"),
    (0xFCAB, "\u{62E}\u{62C}"),
    (0xFCAC, "\u{62E}\u{645}"),
    (0xFCAD, "\u{633}\u{62C}"),
    (0xFCAE, "\u{633}\u{62D}"),
    (0xFCAF, "\u{633}\u{62E}"),
    (0xFCB0, "\u{633}\u{645}"),
    (0xFCB1, "\u{635}\u{62D}"),
    (0xFCB2, "\u{635}\u{62E}"),
    (0xFCB3, "\u{635}\u{645}"),
    (0xFCB4, "\u{636}\u{62C}"),
    (0xFCB5, "\u{636}\u{62D}"),
    (0xFCB6, "\u{636}\u{62E}"),
    (0xFCB7, "\u{636}\u{645}"),
    (0xFCB8, "\u{637}\u{62D}"),
    (0xFCB9, "\u{638}\u{645}"),
    (0xFCBA, "\u{639}\u{62C}"),
    (0xFCBB, "\u{639}\u{645}"),
    (0xFCBC, "\u{63A}\u{62C}"),
    (0xFCBD, "\u{63A}\u{645}"),
    (0xFCBE, "\u{641}\u{62C}"),
    (0xFCBF, "\u{641}\u{62D}"),
    (0xFCC0, "\u{641}\u{62E}"),
    (0xFCC1, "\u{641}\u{645}"),
    (0xFCC2, "\u{642}\u{62D}"),
    (0xFCC3, "\u{642}\u{645}"),
    (0xFCC4, "\u{643}\u{62C}"),
    (0xFCC5, "\u{643}\u{62D}"),
    (0xFCC6, "\u{643}\u{62E}"),
    (0xFCC7, "\u{643}\u{644}"),
    (0xFCC8, "\u{643}\u{645}"),
    (0xFCC9, "\u{644}\u{62C}"),
    (0xFCCA, "\u{644}\u{62D}"),
    (0xFCCB, "\u{644}\u{62E}"),
    (0xFCCC, "\u{644}\u{645}"),
    (0xFCCD, "\u{644}\u{647}"),
    (0xFCCE, "\u{645}\u{62C}"),
    (0xFCCF, "\u{645}\u{62D}"),
    (0xFCD0, "\u{645}\u{62E}"),
    (0xFCD1, "\u{645}\u{645}"),
    (0xFCD2, "\u{646}\u{62C}"),
    (0xFCD3, "\u{646}\u{62D}"),
    (0xFCD4, "\u{646}\u{62E}"),
    (0xFCD5, "\u{646}\u{645}"),
    (0xFCD6, "\u{646}\u{647}"),
    (0xFCD7, "\u{647}\u{62C}"),
    (0xFCD8, "\u{647}\u{645}"),
    (0xFCD9, "\u{647}\u{670}"),
    (0xFCDA, "\u{64A}\u{62C}"),
    (0xFCDB, "\u{64A}\u{62D}"),
    (0xFCDC, "\u{64A}\u{62E}"),
    (0xFCDD, "\u{64A}\u{645}"),
    (0xFCDE, "\u{64A}\u{647}"),
    (0xFCDF, "\u{626}\u{645}"),
    (0xFCE0, "\u{626}\u{647}"),
    (0xFCE1, "\u{628}\u{645}"),
    (0xFCE2, "\u{628}\u{647}"),
    (0xFCE3, "\u{62A}\u{645}"),
    (0xFCE4, "\u{62A}\u{647}"),
    (0xFCE5, "\u{62B}\u{645}"),
    (0xFCE6, "\u{62B}\u{647}"),
    (0xFCE7, "\u{633}\u{645}"),
    (0xFCE8, "\u{633}\u{647}"),
    (0xFCE9, "\u{634}\u{645}"),
    (0xFCEA, "\u{634}\u{647}"),
    (0xFCEB, "\u{643}\u{644}"),
    (0xFCEC, "\u{643}\u{645}"),
    (0xFCED, "\u{644}\u{645}"),
    (0xFCEE, "\u{646}\u{645}"),
    (0xFCEF, "\u{646}\u{647}"),
    (0xFCF0, "\u{64A}\u{645}"),
    (0xFCF1, "\u{64A}\u{647}"),
    (0xFCF2, "\u{640}\u{64E}\u{651}"),
    (0xFCF3, "\u{640}\u{64F}\u{651}"),
    (0xFCF4, "\u{640}\u{650}\u{651}"),
    (0xFCF5, "\u{637}\u{649}"),
    (0xFCF6, "\u{637}\u{64A}"),
    (0xFCF7, "\u{639}\u{649}"),
    (0xFCF8, "\u{639}\u{64A}"),
    (0xFCF9, "\u{63A}\u{649}"),
    (0xFCFA, "\u{63A}\u{64A}"),
    (0xFCFB, "\u{633}\u{649}"),
    (0xFCFC, "\u{633}\u{64A}"),
    (0xFCFD, "\u{634}\u{649}"),
    (0xFCFE, "\u{634}\u{64A}"),
    (0xFCFF, "\u{62D}\u{649}"),
    (0xFD00, "\u{62D}\u{64A}"),
    (0xFD01, "\u{62C}\u{649}"),
    (0xFD02, "\u{62C}\u{64A}"),
    (0xFD03, "\u{62E}\u{649}"),
    (0xFD04, "\u{62E}\u{64A}"),
    (0xFD05, "\u{635}\u{649}"),
    (0xFD06, "\u{635}\u{64A}"),
    (0xFD07, "\u{636}\u{649}"),
    (0xFD08, "\u{636}\u{64A}"),
    (0xFD09, "\u{634}\u{62C}"),
    (0xFD0A, "\u{634}\u{62D}"),
    (0xFD0B, "\u{634}\u{62E}"),
    (0xFD0C, "\u{634}\u{645}"),
    (0xFD0D, "\u{634}\u{631}"),
    (0xFD0E, "\u{633}\u{631}"),
    (0xFD0F, "\u{635}\u{631}"),
    (0xFD10, "\u{636}\u{631}"),
    (0xFD11, "\u{637}\u{649}"),
    (0xFD12, "\u{637}\u{64A}"),
    (0xFD13, "\u{639}\u{649}"),
    (0xFD14, "\u{639}\u{64A}"),
    (0xFD15, "\u{63A}\u{649}"),
    (0xFD16, "\u{63A}\u{64A}"),
    (0xFD17, "\u{633}\u{649}"),
    (0xFD18, "\u{633}\u{64A}"),
    (0xFD19, "\u{634}\u{649}"),
    (0xFD1A, "\u{634}\u{64A}"),
    (0xFD1B, "\u{62D}\u{649}"),
    (0xFD1C, "\u{62D}\u{64A}"),
    (0xFD1D, "\u{62C}\u{649}"),
    (0xFD1E, "\u{62C}\u{64A}"),
    (0xFD1F, "\u{62E}\u{649}"),
    (0xFD20, "\u{62E}\u{64A}"),
    (0xFD21, "\u{635}\u{649}"),
    (0xFD22, "\u{635}\u{64A}"),
    (0xFD23, "\u{636}\u{649}"),
    (0xFD24, "\u{636}\u{64A}"),
    (0xFD25, "\u{634}\u{62C}"),
    (0xFD26, "\u{634}\u{62D}"),
    (0xFD27, "\u{634}\u{62E}"),
    (0xFD28, "\u{634}\u{645}"),
    (0xFD29, "\u{634}\u{631}"),
    (0xFD2A, "\u{633}\u{631}"),
    (0xFD2B, "\u{635}\u{631}"),
    (0xFD2C, "\u{636}\u{631}"),
    (0xFD2D, "\u{634}\u{62C}"),
    (0xFD2E, "\u{634}\u{62D}"),
    (0xFD2F, "\u{634}\u{62E}"),
    (0xFD30, "\u{634}\u{645}"),
    (0xFD31, "\u{633}\u{647}"),
    (0xFD32, "\u{634}\u{647}"),
    (0xFD33, "\u{637}\u{645}"),
    (0xFD34, "\u{633}\u{62C}"),
    (0xFD35, "\u{633}\u{62D}"),
    (0xFD36, "\u{633}\u{62E}"),
    (0xFD37, "\u{634}\u{62C}"),
    (0xFD38, "\u{634}\u{62D}"),
    (0xFD39, "\u{634}\u{62E}"),
    (0xFD3A, "\u{637}\u{645}"),
    (0xFD3B, "\u{638}\u{645}"),
    (0xFD3C, "\u{627}\u{64B}"),
    (0xFD3D, "\u{627}\u{64B}"),
    (0xFD50, "\u{62A}\u{62C}\u{645}"),
    (0xFD51, "\u{62A}\u{62D}\u{62C}"),
    (0xFD52, "\u{62A}\u{62D}\u{62C}"),
    (0xFD53, "\u{62A}\u{62D}\u{645}"),
    (0xFD54, "\u{62A}\u{62E}\u{645}"),
    (0xFD55, "\u{62A}\u{645}\u{62C}"),
    (0xFD56, "\u{62A}\u{645}\u{62D}"),
    (0xFD57, "\u{62A}\u{645}\u{62E}"),
    (0xFD58, "\u{62C}\u{645}\u{62D}"),
    (0xFD59, "\u{62C}\u{645}\u{62D}"),
    (0xFD5A, "\u{62D}\u{645}\u{64A}"),
    (0xFD5B, "\u{62D}\u{645}\u{649}"),
    (0xFD5C, "\u{633}\u{62D}\u{62C}"),
    (0xFD5D, "\u{633}\u{62C}\u{62D}"),
    (0xFD5E, "\u{633}\u{62C}\u{649}"),
    (0xFD5F, "\u{633}\u{645}\u{62D}"),
    (0xFD60, "\u{633}\u{645}\u{62D}"),
    (0xFD61, "\u{633}\u{645}\u{62C}"),
    (0xFD62, "\u{633}\u{645}\u{645}"),
    (0xFD63, "\u{633}\u{645}\u{645}"),
    (0xFD64, "\u{635}\u{62D}\u{62D}"),
    (0xFD65, "\u{635}\u{62D}\u{62D}"),
    (0xFD66, "\u{635}\u{645}\u{645}"),
    (0xFD67, "\u{634}\u{62D}\u{645}"),
    (0xFD68, "\u{634}\u{62D}\u{645}"),
    (0xFD69, "\u{634}\u{62C}\u{64A}"),
    (0xFD6A, "\u{634}\u{645}\u{62E}"),
    (0xFD6B, "\u{634}\u{645}\u{62E}"),
    (0xFD6C, "\u{634}\u{645}\u{645}"),
    (0xFD6D, "\u{634}\u{645}\u{645}"),
    (0xFD6E, "\u{636}\u{62D}\u{649}"),
    (0xFD6F, "\u{636}\u{62E}\u{645}"),
    (0xFD70, "\u{636}\u{62E}\u{645}"),
    (0xFD71, "\u{637}\u{645}\u{62D}"),
    (0xFD72, "\u{637}\u{645}\u{62D}"),
    (0xFD73, "\u{637}\u{645}\u{645}"),
    (0xFD74, "\u{637}\u{645}\u{64A}"),
    (0xFD75, "\u{639}\u{62C}\u{645}"),
    (0xFD76, "\u{639}\u{645}\u{645}"),
    (0xFD77, "\u{639}\u{645}\u{645}"),
    (0xFD78, "\u{639}\u{645}\u{649}"),
    (0xFD79, "\u{63A}\u{645}\u{645}"),
    (0xFD7A, "\u{63A}\u{645}\u{64A}"),
    (0xFD7B, "\u{63A}\u{645}\u{649}"),
    (0xFD7C, "\u{641}\u{62E}\u{645}"),
    (0xFD7D, "\u{641}\u{62E}\u{645}"),
    (0xFD7E, "\u{642}\u{645}\u{62D}"),
    (0xFD7F, "\u{642}\u{645}\u{645}"),
    (0xFD80, "\u{644}\u{62D}\u{645}"),
    (0xFD81, "\u{644}\u{62D}\u{64A}"),
    (0xFD82, "\u{644}\u{62D}\u{649}"),
    (0xFD83, "\u{644}\u{62C}\u{62C}"),
    (0xFD84, "\u{644}\u{62C}\u{62C}"),
    (0xFD85, "\u{644}\u{62E}\u{645}"),
    (0xFD86, "\u{644}\u{62E}\u{645}"),
    (0xFD87, "\u{644}\u{645}\u{62D}"),
    (0xFD88, "\u{644}\u{645}\u{62D}"),
    (0xFD89, "\u{645}\u{62D}\u{62C}"),
    (0xFD8A, "\u{645}\u{62D}\u{645}"),
    (0xFD8B, "\u{645}\u{62D}\u{64A}"),
    (0xFD8C, "\u{645}\u{62C}\u{62D}"),
    (0xFD8D, "\u{645}\u{62C}\u{645}"),
    (0xFD8E, "\u{645}\u{62E}\u{62C}"),
    (0xFD8F, "\u{645}\u{62E}\u{645}"),
    (0xFD92, "\u{645}\u{62C}\u{62E}"),
    (0xFD93, "\u{647}\u{645}\u{62C}"),
    (0xFD94, "\u{647}\u{645}\u{645}"),
    (0xFD95, "\u{646}\u{62D}\u{645}"),
    (0xFD96, "\u{646}\u{62D}\u{649}"),
    (0xFD97, "\u{646}\u{62C}\u{645}"),
    (0xFD98, "\u{646}\u{62C}\u{645}"),
    (0xFD99, "\u{646}\u{62C}\u{649}"),
    (0xFD9A, "\u{646}\u{645}\u{64A}"),
    (0xFD9B, "\u{646}\u{645}\u{649}"),
    (0xFD9C, "\u{64A}\u{645}\u{645}"),
    (0xFD9D, "\u{64A}\u{645}\u{645}"),
    (0xFD9E, "\u{628}\u{62E}\u{64A}"),
    (0xFD9F, "\u{62A}\u{62C}\u{64A}"),
    (0xFDA0, "\u{62A}\u{62C}\u{649}"),
    (0xFDA1, "\u{62A}\u{62E}\u{64A}"),
    (0xFDA2, "\u{62A}\u{62E}\u{649}"),
    (0xFDA3, "\u{62A}\u{645}\u{64A}"),
    (0xFDA4, "\u{62A}\u{645}\u{649}"),
    (0xFDA5, "\u{62C}\u{645}\u{64A}"),
    (0xFDA6, "\u{62C}\u{62D}\u{649}"),
    (0xFDA7, "\u{62C}\u{645}\u{649}"),
    (0xFDA8, "\u{633}\u{62E}\u{649}"),
    (0xFDA9, "\u{635}\u{62D}\u{64A}"),
    (0xFDAA, "\u{634}\u{62D}\u{64A}"),
    (0xFDAB, "\u{636}\u{62D}\u{64A}"),
    (0xFDAC, "\u{644}\u{62C}\u{64A}"),
    (0xFDAD, "\u{644}\u{645}\u{64A}"),
    (0xFDAE, "\u{64A}\u{62D}\u{64A}"),
    (0xFDAF, "\u{64A}\u{62C}\u{64A}"),
    (0xFDB0, "\u{64A}\u{645}\u{64A}"),
    (0xFDB1, "\u{645}\u{645}\u{64A}"),
    (0xFDB2, "\u{642}\u{645}\u{64A}"),
    (0xFDB3, "\u{646}\u{62D}\u{64A}"),
    (0xFDB4, "\u{642}\u{645}\u{62D}"),
    (0xFDB5, "\u{644}\u{62D}\u{645}"),
    (0xFDB6, "\u{639}\u{645}\u{64A}"),
    (0xFDB7, "\u{643}\u{645}\u{64A}"),
    (0xFDB8, "\u{646}\u{62C}\u{62D}"),
    (0xFDB9, "\u{645}\u{62E}\u{64A}"),
    (0xFDBA, "\u{644}\u{62C}\u{645}"),
    (0xFDBB, "\u{643}\u{645}\u{645}"),
    (0xFDBC, "\u{644}\u{62C}\u{645}"),
    (0xFDBD, "\u{646}\u{62C}\u{62D}"),
    (0xFDBE, "\u{62C}\u{62D}\u{64A}"),
    (0xFDBF, "\u{62D}\u{62C}\u{64A}"),
    (0xFDC0, "\u{645}\u{62C}\u{64A}"),
    (0xFDC1, "\u{641}\u{645}\u{64A}"),
    (0xFDC2, "\u{628}\u{62D}\u{64A}"),
    (0xFDC3, "\u{643}\u{645}\u{645}"),
    (0xFDC4, "\u{639}\u{62C}\u{645}"),
    (0xFDC5, "\u{635}\u{645}\u{645}"),
    (0xFDC6, "\u{633}\u{62E}\u{64A}"),
    (0xFDC7, "\u{646}\u{62C}\u{64A}"),
    (0xFDF0, "\u{635}\u{644}\u{6D2}"),
    (0xFDF1, "\u{642}\u{644}\u{6D2}"),
    (0xFDF2, "\u{627}\u{644}\u{644}\u{647}"),
    (0xFDF3, "\u{627}\u{643}\u{628}\u{631}"),
    (0xFDF4, "\u{645}\u{62D}\u{645}\u{62F}"),
    (0xFDF5, "\u{635}\u{644}\u{639}\u{645}"),
    (0xFDF6, "\u{631}\u{633}\u{648}\u{644}"),
    (0xFDF7, "\u{639}\u{644}\u{64A}\u{647}"),
    (0xFDF8, "\u{648}\u{633}\u{644}\u{645}"),
    (0xFDF9, "\u{635}\u{644}\u{649}"),
    (0xFDFA, "\u{635}\u{644}\u{649}\u{20}\u{627}\u{644}\u{644}\u{647}\u{20}\u{639}\u{644}\u{64A}\u{647}\u{20}\u{648}\u{633}\u{644}\u{645}"),
    (0xFDFB, "\u{62C}\u{644}\u{20}\u{62C}\u{644}\u{627}\u{644}\u{647}"),
    (0xFDFC, "\u{631}\u{6CC}\u{627}\u{644}"),
    (0xFE70, "\u{20}\u{64B}"),
    (0xFE71, "\u{640}\u{64B}"),
    (0xFE72, "\u{20}\u{64C}"),
    (0xFE74, "\u{20}\u{64D}"),
    (0xFE76, "\u{20}\u{64E}"),
    (0xFE77, "\u{640}\u{64E}"),
    (0xFE78, "\u{20}\u{64F}"),
    (0xFE79, "\u{640}\u{64F}"),
    (0xFE7A, "\u{20}\u{650}"),
    (0xFE7B, "\u{640}\u{650}"),
    (0xFE7C, "\u{20}\u{651}"),
    (0xFE7D, "\u{640}\u{651}"),
    (0xFE7E, "\u{20}\u{652}"),
    (0xFE7F, "\u{640}\u{652}"),
    (0xFE80, "\u{621}"),
    (0xFE81, "\u{622}"),
    (0xFE82, "\u{622}"),
    (0xFE83, "\u{623}"),
    (0xFE84, "\u{623}"),
    (0xFE85, "\u{624}"),
    (0xFE86, "\u{624}"),
    (0xFE87, "\u{625}"),
    (0xFE88, "\u{625}"),
    (0xFE89, "\u{626}"),
    (0xFE8A, "\u{626}"),
    (0xFE8B, "\u{626}"),
    (0xFE8C, "\u{626}"),
    (0xFE8D, "\u{627}"),
    (0xFE8E, "\u{627}"),
    (0xFE8F, "\u{628}"),
    (0xFE90, "\u{628}"),
    (0xFE91, "\u{628}"),
    (0xFE92, "\u{628}"),
    (0xFE93, "\u{629}"),
    (0xFE94, "\u{629}"),
    (0xFE95, "\u{62A}"),
    (0xFE96, "\u{62A}"),
    (0xFE97, "\u{62A}"),
    (0xFE98, "\u{62A}"),
    (0xFE99, "\u{62B}"),
    (0xFE9A, "\u{62B}"),
    (0xFE9B, "\u{62B}"),
    (0xFE9C, "\u{62B}"),
    (0xFE9D, "\u{62C}"),
    (0xFE9E, "\u{62C}"),
    (0xFE9F, "\u{62C}"),
    (0xFEA0, "\u{62C}"),
    (0xFEA1, "\u{62D}"),
    (0xFEA2, "\u{62D}"),
    (0xFEA3, "\u{62D}"),
    (0xFEA4, "\u{62D}"),
    (0xFEA5, "\u{62E}"),
    (0xFEA6, "\u{62E}"),
    (0xFEA7, "\u{62E}"),
    (0xFEA8, "\u{62E}"),
    (0xFEA9, "\u{62F}"),
    (0xFEAA, "\u{62F}"),
    (0xFEAB, "\u{630}"),
    (0xFEAC, "\u{630}"),
    (0xFEAD, "\u{631}"),
    (0xFEAE, "\u{631}"),
    (0xFEAF, "\u{632}"),
    (0xFEB0, "\u{632}"),
    (0xFEB1, "\u{633}"),
    (0xFEB2, "\u{633}"),
    (0xFEB3, "\u{633}"),
    (0xFEB4, "\u{633}"),
    (0xFEB5, "\u{634}"),
    (0xFEB6, "\u{634}"),
    (0xFEB7, "\u{634}"),
    (0xFEB8, "\u{634}"),
    (0xFEB9, "\u{635}"),
    (0xFEBA, "\u{635}"),
    (0xFEBB, "\u{635}"),
    (0xFEBC, "\u{635}"),
    (0xFEBD, "\u{636}"),
    (0xFEBE, "\u{636}"),
    (0xFEBF, "\u{636}"),
    (0xFEC0, "\u{636}"),
    (0xFEC1, "\u{637}"),
    (0xFEC2, "\u{637}"),
    (0xFEC3, "\u{637}"),
    (0xFEC4, "\u{637}"),
    (0xFEC5, "\u{638}"),
    (0xFEC6, "\u{638}"),
    (0xFEC7, "\u{638}"),
    (0xFEC8, "\u{638}"),
    (0xFEC9, "\u{639}"),
    (0xFECA, "\u{639}"),
    (0xFECB, "\u{639}"),
    (0xFECC, "\u{639}"),
    (0xFECD, "\u{63A}"),
    (0xFECE, "\u{63A}"),
    (0xFECF, "\u{63A}"),
    (0xFED0, "\u{63A}"),
    (0xFED1, "\u{641}"),
    (0xFED2, "\u{641}"),
    (0xFED3, "\u{641}"),
    (0xFED4, "\u{641}"),
    (0xFED5, "\u{642}"),
    (0xFED6, "\u{642}"),
    (0xFED7, "\u{642}"),
    (0xFED8, "\u{642}"),
    (0xFED9, "\u{643}"),
    (0xFEDA, "\u{643}"),
    (0xFEDB, "\u{643}"),
    (0xFEDC, "\u{643}"),
    (0xFEDD, "\u{644}"),
    (0xFEDE, "\u{644}"),
    (0xFEDF, "\u{644}"),
    (0xFEE0, "\u{644}"),
    (0xFEE1, "\u{645}"),
    (0xFEE2, "\u{645}"),
    (0xFEE3, "\u{645}"),
    (0xFEE4, "\u{645}"),
    (0xFEE5, "\u{646}"),
    (0xFEE6, "\u{646}"),
    (0xFEE7, "\u{646}"),
    (0xFEE8, "\u{646}"),
    (0xFEE9, "\u{647}"),
    (0xFEEA, "\u{647}"),
    (0xFEEB, "\u{647}"),
    (0xFEEC, "\u{647}"),
    (0xFEED, "\u{648}"),
    (0xFEEE, "\u{648}"),
    (0xFEEF, "\u{649}"),
    (0xFEF0, "\u{649}"),
    (0xFEF1, "\u{64A}"),
    (0xFEF2, "\u{64A}"),
    (0xFEF3, "\u{64A}"),
    (0xFEF4, "\u{64A}"),
    (0xFEF5, "\u{644}\u{622}"),
    (0xFEF6, "\u{644}\u{622}"),
    (0xFEF7, "\u{644}\u{623}"),
    (0xFEF8, "\u{644}\u{623}"),
    (0xFEF9, "\u{644}\u{625}"),
    (0xFEFA, "\u{644}\u{625}"),
    (0xFEFB, "\u{644}\u{627}"),
    (0xFEFC, "\u{644}\u{627}")
];

fn pf_decomp(u: u32) -> Option<&'static str> {
    PF_DECOMP.binary_search_by_key(&u, |&(c, _)| c).ok().map(|i| PF_DECOMP[i].1)
}

/// One character folded to its comparable letter: marks, tatweel and joiners vanish, alef variants become
/// alef, alef maqsura becomes ya, ta marbuta becomes ha.
fn fold_base(c: char, out: &mut Vec<char>) {
    if is_mark(c) {
        return;
    }
    match c as u32 {
        0x0640 => {}
        0x0622 | 0x0623 | 0x0625 | 0x0671 | 0x0672 | 0x0673 => out.push('ا'),
        0x0624 => out.push('و'),
        0x0626 => out.push('ي'),
        0x0649 | 0x06CC => out.push('ي'),
        0x0629 => out.push('ه'),
        0x06A9 => out.push('ك'),
        _ => out.extend(c.to_lowercase()),
    }
}

/// Search folding: appends the comparable form of one character (nothing for marks, tatweel and joiners).
pub fn fold_into(c: char, out: &mut Vec<char>) {
    let u = c as u32;
    if u == 0x0640 || matches!(u, 0x200B..=0x200F | 0x202A..=0x202E | 0x2066..=0x2069 | 0xFEFF | 0x00AD) {
        return;
    }
    if let Some(rep) = pf_decomp(u) {
        for ch in rep.chars() {
            fold_base(ch, out);
        }
        return;
    }
    fold_base(c, out);
}

/// Copy form: the letters a PDF's presentation forms stand for, with nothing else changed. Unlike the search
/// fold this keeps every letter as it was written (alef with hamza stays alef with hamza, ta marbuta stays ta
/// marbuta) and only expands ligatures and drops the invisible characters a PDF leaves behind.
pub fn copy_into(c: char, out: &mut Vec<char>) {
    let u = c as u32;
    if u == 0x0640 || matches!(u, 0x200B..=0x200F | 0x202A..=0x202E | 0x2066..=0x2069 | 0xFEFF | 0x00AD) {
        return;
    }
    if let Some(rep) = pf_decomp(u) {
        // harakat forms decompose to a space plus the mark; the space is an artefact
        for ch in rep.chars() {
            if !ch.is_whitespace() {
                out.push(ch);
            }
        }
        return;
    }
    out.push(c);
}

pub fn fold_str(s: &str) -> Vec<char> {
    let mut v = Vec::with_capacity(s.len());
    for c in s.chars() {
        fold_into(c, &mut v);
    }
    v
}
