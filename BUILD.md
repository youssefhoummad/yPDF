# ypdf build

## Windows build (the exe that ships)

    . ~/.cargo/env
    export XW=$HOME/xwin
    export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=rust-lld
    export CARGO_TARGET_DIR=$HOME/tgt4
    export CARGO_PROFILE_RELEASE_LTO=off
    export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
    export RUSTFLAGS="-C target-feature=+crt-static -L native=$XW/crt/lib/x86_64 -L native=$XW/sdk/lib/um/x86_64 -L native=$XW/sdk/lib/ucrt/x86_64"
    cargo build --release --target x86_64-pc-windows-msvc -j4 --offline

The exe lands in `$CARGO_TARGET_DIR/x86_64-pc-windows-msvc/release/ypdf.exe`.

## Linux build for testing

    PDFIUM_DIR=$HOME/run CARGO_TARGET_DIR=$HOME/tgtl2 cargo build --release -j4 --offline
    PDFIUM_DIR=$HOME/run CARGO_TARGET_DIR=$HOME/tgtl2 cargo test --release -j4 --offline

`pdfium` must be present in `PDFIUM_DIR`. The test suite is 78 tests; some need `pdfium` and skip without it.

## What is in this zip

- `src/`: the app. `main.rs` holds the window, the page view and every panel; the other files are
  Arabic shaping (`arabic.rs`), the text field widget (`aredit.rs`), the default-app registration
  (`defapp.rs`), colour emoji (`emoji.rs`), the PDF object layer (`pdfinc.rs`), printing
  (`print.rs`, `print_modern.rs`), signature tracing (`sigtrace.rs`) and the tests (`tests.rs`).
- `assets/`: `NotoNaskh.ttf` (OFL) and the PNG icons the code embeds with `asset!`.
- `ui/img/`: the app icon that `build.rs` embeds.
- `build.rs`: the exe icon and the Windows manifest as resources.
