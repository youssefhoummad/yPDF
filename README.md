# yPDF

A PDF reader for Windows written in Rust with egui/eframe, with Arabic shaping and harakat handling,
annotations (highlights, notes, pen, shapes, signatures, stamps), a page organiser, printing, and a
light/dark theme.

- `src/main.rs` — the window, the page view, every panel
- `src/arabic.rs`, `src/aredit.rs` — Arabic shaping and the text field widget
- `src/pdfinc.rs` — the in-house PDF object layer (annotation writing, incremental updates)
- `src/print.rs`, `src/print_modern.rs` — the classic and modern Windows print dialogs
- `src/defapp.rs`, `src/emoji.rs`, `src/sigtrace.rs` — default-app registration, colour emoji, signature tracing
- `src/tests.rs` — the test suite

## What it needs on a Windows machine

Nothing. `ypdf.exe` is built with the static MSVC runtime (`-C target-feature=+crt-static`, see
`.cargo/config.toml` and the workflow), so no VC++ redistributable has to be installed, and `pdfium.dll`
links only against Windows itself (KERNEL32, USER32, GDI32, ADVAPI32). Unzip both files into one folder
and run `ypdf.exe`. Windows shows an "unknown publisher" warning because the exe is not code-signed.

## Build

Windows x64, from Windows with the MSVC toolchain:

    cargo build --release --target x86_64-pc-windows-msvc

The exe needs `pdfium.dll` in the same folder. `BUILD.md` has the cross-compile recipe and the Linux
build notes.

GitHub Actions builds both files on every push to `main` and attaches them to a release when a tag is
pushed: see `.github/workflows/build-windows-x64.yml`.

## Licence

GPL-3.0-or-later (see the SPDX headers in the source). `assets/NotoNaskh.ttf` is under the SIL Open Font
License.
