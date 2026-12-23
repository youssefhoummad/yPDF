# ypdf 2.0.0 — round five: a scrollbar in the page view

`src/main.rs` only, and only the page view: `page_bar` (new) plus four lines around the reading area's scroll
area. Nothing else in the app is touched, and the diff is `ypdf-fixes-7.diff` in this zip.

## What was wrong

The reading area scrolled with egui's own scrollbar, which is a thin floating bar that only appears while the
pointer is over the area, and it was not being drawn at all on the page view: a document taller than the window
could be scrolled with the wheel, the keyboard or the page buttons, with nothing on screen saying where in the
file the reader was. The pages panel beside it did have a bar; the page itself did not.

## What changed

- `page_bar`: the page view draws its own vertical scrollbar whenever the document is taller than the view. A
  12 px track with a quiet grey groove and a rounded thumb in the app's grey (132 in the light theme, 118 in the
  dark one, darker while the pointer is over it or it is being dragged). The thumb is proportional to the
  document with a 48 px floor so a long book still leaves something to grab.
- It sits at the end side of the reading area: the right edge in Arabic, the left edge in English. That is the
  side away from the floating toolbars, which take the start edge (top left in Arabic, top right in English),
  and it is where the reader's eye already is in an Arabic page.
- It is drawn 44 px in from the page area's edge in Arabic (32 px in English) so it clears the pages panel's own
  bar beside it, and the groove is what tells the two apart at a glance.
- Clicking the track jumps to that place in the document, dragging the thumb scrolls with it.
- It is there whenever the document is taller than the view, whatever the pointer is doing: egui's own bar is
  hidden in that area (`.scroll_bar_visibility(AlwaysHidden)`) so there is exactly one.
- Nothing else moves: the bar is drawn over the page area's margin and reserves no width, so the page keeps the
  size and position it had.

## Checked, and how

- `cargo test`: 98 passed, 0 failed (unchanged from round four; this round adds no test, it is a drawing change).
- Built and run on Linux with the real pdfium, Arabic UI, pointer parked over the pages panel:
  - a 16-page book in continuous scrolling shows the bar at the reading area's right edge, thumb at the top;
  - clicking the middle of the track jumped the document to page 9 of 16 and the thumb moved with it;
  - one page zoomed past the window height shows the longer thumb.
  Screenshots in the zip.
- The Windows exe was cross-built with the recipe in `BUILD.md` and passes the workflow's runtime check.

## Found and not changed

- The page area can also scroll sideways when a page is wider than the window (zoomed in), and there is still no
  horizontal bar there. Adding one changes the corner where the two bars meet, so it is left for a decision.
- The panels keep egui's own scrollbar in English and the drawn one in Arabic, as before.

# ypdf 2.0.0 — round four: what the writer does with a file that was itself updated

This round touches `src/pdfinc.rs` (the in-house reader/writer) and `src/tests.rs` only. `Cargo.toml`,
`Cargo.lock`, `build.rs`, `assets/`, `ui/` and every screen are untouched: the look and the behaviour are the
same, and the diff is `ypdf-fixes-6.diff` in this zip.

## 1. An object keeps its own generation when it is written

`src/pdfinc.rs`, `Pdf::open` records the generation each object number sits at, and `Inc::set` writes the
object back at that generation instead of always at generation 0.

A PDF can hold an object at a generation other than 0 (`3 1 obj`), and the file then refers to it as
`3 1 R`. That happens in files another program already saved, and in scanned books that came through an
editor. When such a page was rewritten by a save, it was written as `3 0 obj` and the new table entry said
generation 0, so the file's own `3 1 R` no longer answered: the page came back without the annotations that
had just been saved. A reader that resolves references strictly (poppler does) shows the page bare.

    before:  the page is written as "3 0 obj", the table entry says 00000, the annotation is gone in a
             render of the saved file
    after:   "3 1 obj" and a table entry that says 00001, and the annotation is there

Test: `a_page_at_a_generation_other_than_zero_keeps_it_when_written` (no pdfium needed).

## 2. A cross-reference entry that leads to another object is refused

`src/pdfinc.rs`, `parse_at` now reads the object number in the header, and `Pdf::get` refuses an entry whose
offset leads to a different object. Before, a damaged table handed back whatever object sat at that offset,
and a save would then have rewritten that object, which is a corrupted file rather than an error.

Test: `a_cross_reference_offset_that_points_at_another_object_is_refused`.

## 3. An object a newer revision deleted stays deleted

`src/pdfinc.rs`, `Pdf::open` and `read_xref_stream` now record free entries (`f` in a table, type 0 in a
cross-reference stream) and refuse to take an older revision's definition of that number. Before, the free
entry was skipped, so the previous revision's copy of the object was used: a page or an annotation the file
had deleted came back.

Test: `an_object_freed_in_a_later_revision_is_not_resurrected`.

## 4. A plain PDF text string is PDFDocEncoding, not Latin-1

`src/pdfinc.rs` `pdfdoc_char`, used by `pdf_text` and by `pdf_text_dec` in `src/main.rs`. The two ranges that
differ from Latin-1 (0x18-0x1F and 0x80-0xA0) are mapped, so a title or an author written by another program
shows its dash, its quotes and its euro sign instead of a control character.

Test: `pdfdoc_encoding_is_not_latin1_in_its_two_special_ranges`.

## Checked, and how

- `cargo test`: **98 passed, 0 failed** (94 before this round).
- Reverting only `src/pdfinc.rs` to the previous commit makes exactly the four new tests fail, so they test
  the fixes rather than passing beside them.
- The app was built and run on Linux with the real pdfium: the window, the Arabic UI, the page view, the
  thumbnails and the annotation toolbar come up as before (screenshots in the zip).
- The Windows exe was cross-built with the recipe in `BUILD.md` (MSVC libraries, `rust-lld`, static CRT) and
  passes the workflow's check: it imports nothing from the VC++ runtime.
- **Not done here:** the exe was not run on a Windows machine in this environment, so the printing path and
  the default-app registration are compile-checked only, as they were in the previous round.

## Found and not changed

- Saving still runs on the UI thread, and still reads the file from disk at save time rather than using the
  bytes the tab has open. On a file that changed on disk between open and save (a synced folder), the
  annotations are applied to the new content. Fixing that changes the save path itself, so it is left for a
  round of its own.
- The space threshold for text copied out of a PDF (0.45 x the median character height) is unchanged; the
  note about joined words in the previous round still stands.
- The Linux build reports 15 warnings, all of them Windows-only code compiled on Linux (`print.rs`,
  `print_modern.rs`, `defapp.rs`, `explorer_path`). They do not appear in the Windows build.

# ypdf 2.0.0 — round three: the file is copied once, not six times

`Cargo.toml` and `Cargo.lock` are untouched. The diff of this round is `ypdf-fixes-3.diff` in this zip.
It touches three files and each one can be reverted on its own.

## What was wrong

Opening a file allocated six full copies of it and had four of them alive at the same moment. For a 192 MB
scanned book: 1153 MB allocated, 769 MB peak, 576 MB resident afterwards.

1. `main.rs` `build_doc`: `std::fs::read` — the file itself.
2. `main.rs` `build_doc`: `load_pdf_from_byte_vec(file_bytes.clone())` — the copy pdfium owns.
3. `main.rs` `disk_annots`: `Pdf::open(data.to_vec())` — a copy handed to the in-house parser.
4. `pdfinc.rs` `Pdf::open`: `data.clone()` into `Pdf.data` — the parser copied it again.
5. `main.rs` `build_doc`: `src_bytes.clone()` for the direction read.
6. `pdfinc.rs` `Pdf::open`: `data.clone()` again, for the same read.

Plus, per open document, the render thread loaded its own document with `b.clone()`: a third resident copy.

## What changed

- `src/pdfinc.rs`: `Pdf.data` is `Arc<Vec<u8>>`; `open()` takes `impl Into<Arc<Vec<u8>>>`, so a `Vec` is moved in
  and an `Arc` is reused and neither is copied. The two places that build new output bytes still copy on purpose.
- `src/main.rs`: `Src::Bytes` holds `Arc<Vec<u8>>` (`Src::bytes` / `Src::shared`); `disk_annots` takes the shared
  buffer; `build_doc` reads the file once and only pdfium gets a copy; the direction read reuses it. The render
  thread loads its document with `SharedDoc`, which lets pdfium borrow the tab's buffer
  (`load_pdf_from_byte_slice`) and keeps the `Arc` next to the document so it outlives it. That is the one `unsafe`
  in this change, commented at the site.
- `src/tests.rs`: three measurement tests (`YP_MEASURE=1`, `--test-threads=1`) that report bytes allocated, peak and
  resident for one call, so the numbers below can be reproduced rather than trusted.

## Measured, same 192 MB scanned-style PDF (20 pages, one 10 MB image each)

| | before | after |
|---|---|---|
| whole open: allocated / peak | 1153 MB / 769 MB | 384 MB / 384 MB |
| parser path (annotation import + direction) | 769 MB / 384 MB | 0 / 0 |
| render thread's document, per open document | 192 MB | 0 MB |
| resident after open and first render | 576 MB | 384 MB |

Two copies are the floor: the tab's `Arc` and the buffer pdfium takes by value. `cargo test`: 92 passed, 0 failed.

## Note on building on Linux

`rfd` with `default-features = false` has no backend on Linux; `cargo build` there fails with
"choose at least one backend". Add `features = ["xdg-portal", "async-std"]` to build and test on Linux. The
Windows build is unaffected.

# ypdf 2.0.0 — analysis, cleanup and fixes

This is the source she sent (`ypdf-modern-src-69fc9b6b`) plus the changes below.
`Cargo.toml` and `Cargo.lock` are byte for byte the ones she sent: no dependency was added,
removed or upgraded, and nothing here touches `build.rs`, `assets/` or `ui/`.

## What was verified, and how

- `cargo check --target x86_64-pc-windows-msvc`: **0 errors, 0 warnings** (was 0 errors, 17 warnings).
- `cargo test`: **81 passed, 0 failed** (her 78 plus the 3 added here). Reverting only the two Arabic
  fixes makes two of the three new tests fail, with the strings quoted below; with the fixes in place
  all three pass. The third test guards the line grouping against over-reach.
- The tests that need a real PDF still skip themselves when pdfium is absent, as they always did.

Not verified in the environment this was done in:

- **No ypdf.exe was produced.** There is no MSVC linker/SDK and no pdfium there. Build it with the
  recipe in `BUILD.md`; nothing in this change alters the build.
- **No window was opened**, so the threading change in §2 is compile-checked and logic-checked, not
  seen running. It needs a real open on her machine.

## 1. Arabic text selection and copy — two defects fixed

The reading-order rebuild (sorting a line by where the characters sit, then turning it round for
Arabic and turning Latin and numeric runs back) is **unchanged**: it reproduces the right text for
both stored orders, and for Latin and digits inside an Arabic line. Two other things were wrong.

### 1a. Digits were voting on the direction of a line

`src/main.rs`, `char_class` / `emit_line` / `page_text_order`. The direction of a line that mixes
Arabic with something else was decided by counting characters, and **every digit counted as a Latin
letter**. On a page where digits or Latin outnumber the Arabic letters (a table of numbers, an index,
a numbered list), the page was declared left-to-right, and from then on every mixed line was read
left to right, so the Arabic letters came out reversed.

A digit is not a direction. It no longer counts in the vote, and it still reads left to right inside
an Arabic line.

    before:  "ناكرأ 5 ناميإلا"
    after:   "الإيمان 5 أركان"

### 1b. A haraka started a line of its own

`src/main.rs`, line grouping in `page_text_order`, now in `group_lines`. A line was built by comparing
each character's **bounding-box centre** with the first character's, within 0.4 x the median character
height. A haraka sits above the letter it belongs to, so its centre is a good fraction of a line
higher: it opened a new line, and the rest of the vocalised line followed it. The copy then had the
marks on one line and the letters on the next, with a stray line break between them.

A mark now never starts a line and never moves the line's anchor. Everything else about the grouping
is the same, and a third test proves that two ordinary lines still stay apart.

    before:  two lines — " َ َ َ َ َ َ" then "السلام"
    after:   one line — "السَّلام", each mark on its own letter

New tests (in `src/tests.rs`, no pdfium and no fixture file needed — they feed the real code the
geometry a PDF's text layer reports):

- `arabic_copy_keeps_its_direction_when_the_page_holds_many_digits`
- `arabic_copy_keeps_harakat_on_the_letter_line`
- `arabic_copy_keeps_separate_lines_apart`

Run just them with `cargo test arabic_copy`.

### Not changed, but worth knowing

A space that is missing from the text layer is inferred from a horizontal gap wider than
0.45 x the median character height. An Arabic space is narrower than that in some files, so words can
come out joined. Lowering it risks inventing spaces inside kashida-justified words, so it was left
alone rather than guessed at. If she sees joined words in a specific PDF, that is the number to look
at, and the file would settle it.

## 2. Opening a file no longer blocks the window

`src/main.rs`: `App::open` did everything on the UI thread — read the whole file, load it in pdfium,
import the annotations, walk every page's annotations, measure every page, and parse the file a
second time with the in-house parser. On a large PDF the window froze for the whole of that.

It is now `open` (queue) + `pump_open` (one worker thread) + `poll_open` (picked up in the frame
loop) + `build_doc` (the work itself). Behaviour deliberately unchanged:

- one file at a time, in the order asked for, so restored session tabs and a multi-file drop still
  arrive in the same order;
- same error message for an unreadable or damaged file;
- same recents entry (size, starred, last page) and the same jump to the last-read page;
- same comment-toolbar state on open.

If a damaged file panics the worker, the failure comes back as an open error instead of leaving the
queue waiting forever. The window asks for a repaint every 60 ms while a file is being read, so the
document appears as soon as it is ready.

No progress indicator was added: that would be a new UI string and a new translation entry, which is
a visible change rather than a fix.

## 3. The test that failed on a clean machine

`src/emoji.rs`: `dump_grid` read `/tmp/colr1.ttf` with `.unwrap()` and wrote `/tmp/grid.ppm`. It is a
debug helper, not a test of the app, and it made `cargo test` fail on any machine without that file.
It now skips when the font is missing, the way the pdfium tests skip without pdfium.

## 4. Cleanup (no behaviour change)

- `src/print_modern.rs`: `#[allow(non_snake_case)]` on the four COM vtable structs. Those field names
  are the COM method names Windows calls through the vtable; renaming them would break printing.
- `src/main.rs`: `rename_target` is only called by a test, so it is `#[cfg(test)]` now.
- `src/main.rs`: `#[allow(dead_code)]` on `Icon`. Nine variants (`Hand, DocBar, Clip, HBox, PgBrk,
  PentS, PlusC, Max, Min`) are never built yet, but each has artwork in `assets/` and a code point, so
  they were kept rather than deleted.
- `src/print.rs`: removed `px_size`, which nothing called.
- `src/aredit.rs`: removed `Out.changed`, which was written but never read (callers use
  `response.changed()`).
- `src/tests.rs`: two `let ... else { panic!() }` on an irrefutable pattern.

## 5. Found and not changed

- **The fixture-based tests pass silently when their PDFs are absent.** Tests such as
  `copy_text_reads_arabic_in_reading_order` begin `let Ok(bytes) = std::fs::read("/home/sandbox/run/...")
  else { return }`, so on a machine without those files they report "ok" without testing anything.
  That is why "78 tests pass" says nothing about the Arabic copy on a clean checkout. Left as it is
  because changing it turns green tests red on machines without the fixtures; the three new tests
  above need no fixture for exactly this reason.
- **`App::open`'s neighbours.** Saving still runs on the UI thread (`save_as` / `save_std`), as does
  the page-organizer's final write. Same class of freeze as §2 for a very large file, but it is a
  bigger job than opening and was out of scope here.
- **Linux-only warnings.** Built for Linux, `print.rs`, `defapp.rs` and `explorer_path` report 14
  warnings because they are Windows code. They do not appear in the Windows build, which is the one
  that ships.

## Files touched

    src/main.rs          Arabic direction, line grouping, range() guard, open off the UI thread
    src/tests.rs         three Arabic-copy tests, two irrefutable `else` clauses
    src/emoji.rs         debug test skips without its font
    src/aredit.rs        unused field removed
    src/print.rs         unused function removed
    src/print_modern.rs  allow for the COM vtable names
