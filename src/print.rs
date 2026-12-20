//! Printing. pdfium does not print, so each page is rendered by pdfium at print resolution and
//! drawn into a Windows printer device context with GDI, one StartPage/EndPage per copy.
//!
//! Two ways in. Ctrl+P shows the Windows print dialog: it owns the printer, the copies, the page
//! range, the orientation and the driver's own options, and hands back a device context that is
//! already set up. Ctrl+Shift+P prints every page to the default printer with no dialog.
//!
//! Resolution: 300 dpi for text (an A4 page becomes 2480x3508 pixels). Bitmaps are produced one
//! page at a time, so memory stays flat.

use pdfium_render::prelude::*;

/// What the silent path asked for.
#[derive(Clone)]
pub struct PrintJob {
    /// empty = the default printer
    pub printer: String,
    /// 0-based, inclusive
    pub from: usize,
    pub to: usize,
    pub copies: u16,
    pub landscape: bool,
    pub dpi: u32,
}

/// What the system print dialog ended in.
pub enum Printed {
    /// dismissed; nothing was sent
    Cancelled,
    /// pages handed to the printer, copies included
    Sent,
}

pub const DPI_TEXT: u32 = 300;

/// Clamps a 1-based page range from the print dialog to our 0-based page indexes. `0, 0` means every page.
pub fn clamp_range(from_1: usize, to_1: usize, total: usize) -> (usize, usize) {
    let total = total.max(1);
    if from_1 == 0 && to_1 == 0 {
        return (0, total - 1);
    }
    let a = from_1.clamp(1, total);
    let b = to_1.clamp(1, total);
    (a.min(b) - 1, a.max(b) - 1)
}

/// pdfium is not re-entrant: one page render at a time across the whole app, because the print
/// dialog renders on its own thread while the window may be rendering the same document.
pub static PDF_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The page bitmap at the chosen resolution, as bottom-up BGRA (the layout StretchDIBits wants).
pub fn render_page_bgra(pdf: &PdfDocument<'static>, page: usize, dpi: u32) -> Option<(u32, u32, Vec<u8>)> {
    let _one = PDF_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let pg = pdf.pages().get(page as i32).ok()?;
    let w_pt = pg.width().value.max(1.0);
    let mut target_w = ((w_pt * dpi as f32 / 72.0).round() as i32).max(1);
    // 64 million pixels is about a 300 dpi A2 sheet: past that the bitmap is worth more memory than the page is
    // worth ink, and a 300 dpi plotter page would ask for gigabytes
    const MAX_PIXELS: f64 = 64_000_000.0;
    let ratio = (pg.height().value / w_pt).max(0.01) as f64;
    if (target_w as f64) * (target_w as f64) * ratio > MAX_PIXELS {
        target_w = (MAX_PIXELS / ratio).sqrt().max(16.0) as i32;
    }
    let bmp = pg
        .render_with_config(&PdfRenderConfig::new().set_target_width(target_w).rotate_if_landscape(PdfPageRenderRotation::None, false))
        .ok()?;
    let img = bmp.as_image().ok()?.to_rgba8();
    let (w, h) = (img.width(), img.height());
    Some((w, h, bgra_flipped(img.as_raw(), w, h)))
}

/// The page pixels in the order GDI wants them: BGRA and bottom row first. One pass over the rows instead of a
/// `get_pixel` call per pixel, which is what a 300 dpi page made slow.
pub(crate) fn bgra_flipped(rgba: &[u8], w: u32, h: u32) -> Vec<u8> {
    let row = (w as usize) * 4;
    let mut out = vec![0u8; row * h as usize];
    for y in 0..h as usize {
        let src_start = (h as usize - 1 - y) * row;
        let src = &rgba[src_start..src_start + row];
        let dst = &mut out[y * row..(y + 1) * row];
        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
    }
    out
}

/// Windows' own dialogs take their words from the thread's UI language. Left alone the thread runs in
/// the system default, which came out English; this puts the user's own language in place before any
/// common dialog is created. Every thread that can open one calls it.
#[cfg(windows)]
pub fn set_ui_language() {
    use windows::Win32::Globalization::{
        GetUserDefaultLocaleName, GetUserDefaultUILanguage, SetProcessPreferredUILanguages, SetThreadUILanguage,
    };
    const MUI_LANGUAGE_NAME: u32 = 0x8;
    unsafe {
        let mut buf = [0u16; 85];
        let n = GetUserDefaultLocaleName(&mut buf);
        if n > 1 {
            let mut list: Vec<u16> = buf[..(n as usize - 1)].to_vec();
            list.push(0);
            list.push(0);
            let mut count = 0u32;
            let _ = SetProcessPreferredUILanguages(MUI_LANGUAGE_NAME, windows::core::PCWSTR(list.as_ptr()), Some(&mut count));
        }
        SetThreadUILanguage(GetUserDefaultUILanguage());
    }
}

#[cfg(not(windows))]
pub fn set_ui_language() {}

#[cfg(not(windows))]
pub fn default_printer() -> String {
    String::new()
}

#[cfg(not(windows))]
pub fn print_doc(_pdf: &PdfDocument<'static>, _job: &PrintJob) -> Result<(), String> {
    Err("Printing is available in the Windows build.".to_string())
}

#[cfg(not(windows))]
pub fn print_dialog(_pdf: &PdfDocument<'static>, _hwnd: isize, _total: usize, _dpi: u32) -> Result<Printed, String> {
    Err("Printing is available in the Windows build.".to_string())
}

#[cfg(windows)]
pub fn default_printer() -> String {
    use windows_sys::Win32::Graphics::Printing::GetDefaultPrinterW;
    let mut len: u32 = 0;
    unsafe { GetDefaultPrinterW(std::ptr::null_mut(), &mut len) };
    if len == 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize];
    let ok = unsafe { GetDefaultPrinterW(buf.as_mut_ptr(), &mut len) };
    if ok == 0 {
        return String::new();
    }
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Draws pages `from..=to`, `copies` times each, into a printer device context that is already set up.
/// Returns how many pages were handed over (copies included).
#[cfg(windows)]
fn draw_pages(pdf: &PdfDocument<'static>, hdc: windows_sys::Win32::Graphics::Gdi::HDC, from: usize, to: usize, copies: u16, dpi: u32) -> Result<usize, String> {
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::Storage::Xps::*;

    let (horz, vert) = unsafe { (GetDeviceCaps(hdc, HORZRES as i32).max(1), GetDeviceCaps(hdc, VERTRES as i32).max(1)) };
    let docname: Vec<u16> = "ypdf\0".encode_utf16().collect();
    let info = DOCINFOW {
        cbSize: std::mem::size_of::<DOCINFOW>() as i32,
        lpszDocName: docname.as_ptr(),
        lpszOutput: std::ptr::null(),
        lpszDatatype: std::ptr::null(),
        fwType: 0,
    };
    if unsafe { StartDocW(hdc, &info) } <= 0 {
        return Err("The printer refused the job.".to_string());
    }
    unsafe { SetStretchBltMode(hdc, HALFTONE) };
    let mut sent = 0usize;
    // The copies loop is outside the page loop on purpose: the driver's own order for "1, 2, 3" with two copies
    // is 1, 2, 3, 1, 2, 3. Inside it, every page came out twice in a row (1, 1, 2, 2), which is a different stack.
    for _copy in 0..copies.max(1) {
    for page in from..=to {
        let Some((w, h, bits)) = render_page_bgra(pdf, page, dpi) else {
            unsafe { AbortDoc(hdc) };
            return Err("A page could not be rendered.".to_string());
        };
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: h as i32,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD { rgbBlue: 0, rgbGreen: 0, rgbRed: 0, rgbReserved: 0 }],
        };
        let s = (horz as f32 / w as f32).min(vert as f32 / h as f32);
        let (dw, dh) = (((w as f32 * s).round() as i32).max(1), ((h as f32 * s).round() as i32).max(1));
        let (x, y) = (((horz - dw) / 2).max(0), ((vert - dh) / 2).max(0));
        if unsafe { StartPage(hdc) } <= 0 {
            unsafe { AbortDoc(hdc) };
            return Err("The printer stopped accepting pages.".to_string());
        }
        let drawn = unsafe {
            StretchDIBits(hdc, x, y, dw, dh, 0, 0, w as i32, h as i32, bits.as_ptr() as *const core::ffi::c_void, &bmi, DIB_RGB_COLORS, SRCCOPY)
        };
        if drawn == 0 {
            unsafe { AbortDoc(hdc) };
            return Err("A page did not reach the printer.".to_string());
        }
        unsafe { EndPage(hdc) };
        sent += 1;
    }
    }
    unsafe { EndDoc(hdc) };
    Ok(sent)
}

/// Ctrl+Shift+P: every page to the default printer, no dialog, one copy.
#[cfg(windows)]
pub fn print_doc(pdf: &PdfDocument<'static>, job: &PrintJob) -> Result<(), String> {
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::Graphics::Printing::*;

    let name = if job.printer.trim().is_empty() { default_printer() } else { job.printer.trim().to_string() };
    if name.is_empty() {
        return Err("No printer found.".to_string());
    }
    let driver: Vec<u16> = "WINSPOOL\0".encode_utf16().collect();
    let device: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut hdc = unsafe { CreateDCW(driver.as_ptr(), device.as_ptr(), std::ptr::null(), std::ptr::null()) };
    if hdc == 0 {
        return Err("The printer could not be opened.".to_string());
    }
    // orientation goes to the printer itself (DEVMODE), not to the bitmap, so the paper matches
    let need = unsafe { DocumentPropertiesW(0, 0, device.as_ptr(), std::ptr::null_mut(), std::ptr::null(), 0) };
    if need > 0 {
        let mut buf = vec![0u8; need as usize];
        let dm = buf.as_mut_ptr() as *mut DEVMODEW;
        let got = unsafe { DocumentPropertiesW(0, 0, device.as_ptr(), dm, std::ptr::null(), DM_OUT_BUFFER) };
        if got >= 0 {
            unsafe {
                (*dm).dmFields |= DM_ORIENTATION;
                (*dm).Anonymous1.Anonymous1.dmOrientation = if job.landscape { DMORIENT_LANDSCAPE as i16 } else { DMORIENT_PORTRAIT as i16 };
            }
            let ndc = unsafe { ResetDCW(hdc, dm) };
            if ndc != 0 {
                hdc = ndc;
            }
        }
    }
    let from = job.from.min(job.to);
    let out = draw_pages(pdf, hdc, from, job.to, job.copies, job.dpi);
    unsafe { DeleteDC(hdc) };
    out.map(|_| ())
}

/// Whether the calling thread is in a single-threaded apartment. PrintDlgEx wants one, so this only
/// decides which fallback to try first; it is never shown.
#[cfg(windows)]
fn in_sta() -> bool {
    use windows_sys::Win32::System::Com::CoGetApartmentType;
    let (mut a, mut q): (i32, i32) = (0, 0);
    let hr = unsafe { CoGetApartmentType(&mut a, &mut q) };
    hr >= 0 && matches!(a, 0 | 3)
}

/// What one attempt at the dialog came back with.
#[cfg(windows)]
#[derive(Clone, Copy)]
struct Att {
    hr: i32,
    action: u32,
    hdc: isize,
    devmode: isize,
    devnames: isize,
    pages: bool,
    from1: u32,
    to1: u32,
    copies: u32,
}

#[cfg(windows)]
fn free_att(a: &Att) {
    use windows_sys::Win32::Foundation::GlobalFree;
    unsafe {
        if a.hdc != 0 {
            windows_sys::Win32::Graphics::Gdi::DeleteDC(a.hdc);
        }
        if a.devmode != 0 {
            GlobalFree(a.devmode as *mut core::ffi::c_void);
        }
        if a.devnames != 0 {
            GlobalFree(a.devnames as *mut core::ffi::c_void);
        }
    }
}

/// One PrintDlgExW call, on whichever thread runs it. The COM apartment is taken and given back here.
#[cfg(windows)]
fn try_ex(hwnd: isize, total: usize, flags: u32) -> Att {
    set_ui_language();
    use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows_sys::Win32::UI::Controls::Dialogs::{PrintDlgExW, PD_PAGENUMS, PRINTDLGEXW, PRINTPAGERANGE};

    let com = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    let mut range = PRINTPAGERANGE { nFromPage: 1, nToPage: total.max(1) as u32 };
    let mut pd = PRINTDLGEXW {
        lStructSize: std::mem::size_of::<PRINTDLGEXW>() as u32,
        hwndOwner: hwnd as _,
        hDevMode: std::ptr::null_mut(),
        hDevNames: std::ptr::null_mut(),
        hDC: 0,
        Flags: flags,
        Flags2: 0,
        ExclusionFlags: 0,
        nPageRanges: 0,
        nMaxPageRanges: 1,
        lpPageRanges: &mut range,
        nMinPage: 1,
        nMaxPage: total.max(1) as u32,
        nCopies: 1,
        hInstance: 0,
        lpPrintTemplateName: std::ptr::null(),
        lpCallback: std::ptr::null_mut(),
        nPropertyPages: 0,
        lphPropertyPages: std::ptr::null_mut(),
        nStartPage: 1,
        dwResultAction: 0,
    };
    let hr = unsafe { PrintDlgExW(&mut pd) };
    let a = Att {
        hr,
        action: pd.dwResultAction,
        hdc: pd.hDC,
        devmode: pd.hDevMode as isize,
        devnames: pd.hDevNames as isize,
        pages: (pd.Flags & PD_PAGENUMS) != 0 && pd.nPageRanges > 0,
        from1: range.nFromPage,
        to1: range.nToPage,
        copies: pd.nCopies,
    };
    if com >= 0 {
        unsafe { CoUninitialize() };
    }
    a
}

/// The older PrintDlgW dialog: no COM, no property pages of its own, but the same printer, copies and range.
#[cfg(windows)]
fn try_classic(hwnd: isize, total: usize) -> Att {
    set_ui_language();
    use windows_sys::Win32::UI::Controls::Dialogs::{CommDlgExtendedError, PrintDlgW, PD_PAGENUMS, PRINTDLGW};

    let pages = total.max(1).min(u16::MAX as usize) as u16;
    let mut pd = PRINTDLGW {
        lStructSize: std::mem::size_of::<PRINTDLGW>() as u32,
        hwndOwner: hwnd as _,
        hDevMode: std::ptr::null_mut(),
        hDevNames: std::ptr::null_mut(),
        hDC: 0,
        Flags: FLAGS_CLASSIC,
        nFromPage: 1,
        nToPage: pages,
        nMinPage: 1,
        nMaxPage: pages,
        nCopies: 1,
        hInstance: 0,
        lCustData: 0,
        lpfnPrintHook: None,
        lpfnSetupHook: None,
        lpPrintTemplateName: std::ptr::null(),
        lpSetupTemplateName: std::ptr::null(),
        hPrintTemplate: std::ptr::null_mut(),
        hSetupTemplate: std::ptr::null_mut(),
    };
    let ok = unsafe { PrintDlgW(&mut pd) };
    let err = unsafe { CommDlgExtendedError() };
    let hr = if ok != 0 {
        0
    } else if err != 0 {
        (0x8007_0000u32 | (err & 0xFFFF)) as i32
    } else {
        0 // dismissed by the user
    };
    Att {
        hr,
        action: if ok != 0 { 1 } else { 0 },
        hdc: pd.hDC,
        devmode: pd.hDevMode as isize,
        devnames: pd.hDevNames as isize,
        pages: (pd.Flags & PD_PAGENUMS) != 0,
        from1: pd.nFromPage as u32,
        to1: pd.nToPage as u32,
        copies: pd.nCopies as u32,
    }
}

#[cfg(windows)]
use windows_sys::Win32::UI::Controls::Dialogs::{PD_HIDEPRINTTOFILE, PD_NOSELECTION, PD_RETURNDC, PD_USEDEVMODECOPIESANDCOLLATE};

#[cfg(windows)]
const FLAGS_EX_FULL: u32 = PD_RETURNDC | PD_USEDEVMODECOPIESANDCOLLATE | PD_NOSELECTION | PD_HIDEPRINTTOFILE;
/// The smallest set PrintDlgEx accepts, used when the full set is refused.
#[cfg(windows)]
const FLAGS_EX_MIN: u32 = PD_RETURNDC | PD_USEDEVMODECOPIESANDCOLLATE;
/// The older dialog's own "no print to file" flag.
#[cfg(windows)]
const FLAGS_CLASSIC: u32 = PD_RETURNDC | PD_USEDEVMODECOPIESANDCOLLATE | PD_NOSELECTION | 524288;

/// Ctrl+P: the Windows print dialog. It returns a device context already configured for the chosen
/// printer and its driver options, so nothing here decides paper, orientation or quality.
///
/// If PrintDlgEx refuses, a thread we know is a single-threaded apartment and then the older PrintDlgW
/// are tried, in the order the apartment makes most likely, before giving up. Neither fallback says
/// anything on screen: a print either comes out or the same Arabic message appears as before.
#[cfg(windows)]
pub fn print_dialog(pdf: &PdfDocument<'static>, hwnd: isize, total: usize, dpi: u32) -> Result<Printed, String> {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::Graphics::Gdi::{DeleteDC, ResetDCW, DEVMODEW, DM_COPIES};
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};

    let total = total.max(1);

    // the normal path: PrintDlgExW on the ui thread, with the window as its owner
    let a1 = try_ex(hwnd, total, FLAGS_EX_FULL);
    let mut pick: Option<Att> = None;
    if a1.hr == 0 && a1.action == 1 && a1.hdc != 0 {
        pick = Some(a1);
    } else if a1.hr == 0 {
        free_att(&a1);
        return Ok(Printed::Cancelled);
    } else {
        free_att(&a1);
    }

    // silent fallbacks: a thread that is certainly a single-threaded apartment, and the older dialog
    if pick.is_none() {
        let steps: [u8; 2] = if in_sta() { [2, 1] } else { [1, 2] };
        for st in steps {
            if pick.is_some() {
                break;
            }
            let got: Option<Att> = match st {
                1 => {
                    let n = total;
                    std::thread::spawn(move || try_ex(0, n, FLAGS_EX_MIN)).join().ok()
                }
                _ => Some(try_classic(hwnd, total)),
            };
            let Some(a) = got else { continue };
            if a.hr == 0 && a.action == 1 && a.hdc != 0 {
                pick = Some(a);
            } else if a.hr == 0 {
                free_att(&a);
                return Ok(Printed::Cancelled);
            } else {
                free_att(&a);
            }
        }
    }

    let Some(a) = pick else {
        return Err("The print dialog could not be opened.".to_string());
    };

    // Copies come from the dialog and we send them ourselves, so the driver is told to print one. Only
    // the copy count changes: every other field keeps the value she chose, so paper, orientation and
    // duplex reach the printer exactly as the dialog left them.
    let hdc = a.hdc;
    let mut copies: u16 = a.copies.clamp(1, 99) as u16;
    if a.devmode != 0 {
        let p = unsafe { GlobalLock(a.devmode as *mut core::ffi::c_void) } as *const DEVMODEW;
        if !p.is_null() {
            let dm_copies = unsafe { (*p).Anonymous1.Anonymous1.dmCopies };
            if dm_copies > 0 {
                copies = dm_copies.min(99) as u16;
            }
            // A DEVMODE is followed by the driver's own private block (dmDriverExtra bytes) and ResetDCW reads
            // that block: copying only the fixed part hands the driver a shorter buffer than it expects. The whole
            // block is copied and only the copy count is changed.
            let fixed = unsafe { (*p).dmSize as usize }.max(std::mem::size_of::<DEVMODEW>());
            let extra = unsafe { (*p).dmDriverExtra as usize };
            let mut buf = vec![0u8; fixed + extra];
            unsafe { std::ptr::copy_nonoverlapping(p as *const u8, buf.as_mut_ptr(), fixed + extra) };
            let dm = buf.as_mut_ptr() as *mut DEVMODEW;
            unsafe {
                (*dm).dmFields |= DM_COPIES;
                (*dm).Anonymous1.Anonymous1.dmCopies = 1;
                if ResetDCW(hdc, dm) == 0 {
                    copies = 1; // the driver keeps its own copy count
                }
            }
            unsafe { GlobalUnlock(a.devmode as *mut core::ffi::c_void) };
        }
    }
    let (from, to) = if a.pages { clamp_range(a.from1 as usize, a.to1 as usize, total) } else { clamp_range(0, 0, total) };

    let out = draw_pages(pdf, hdc, from, to, copies, dpi);
    unsafe { DeleteDC(hdc) };
    if a.devmode != 0 {
        unsafe { GlobalFree(a.devmode as *mut core::ffi::c_void) };
    }
    if a.devnames != 0 {
        unsafe { GlobalFree(a.devnames as *mut core::ffi::c_void) };
    }
    out.map(|_| Printed::Sent)
}

// ------------------------------------------------ modern print path probe (branch build only)
//
// Nothing here runs by itself: it waits for Ctrl+Alt+P. The call into the print runtime happens on a
// thread of its own, and every step is written to ypdf-modern-probe.txt beside the exe before and
// after it happens, so if the process dies inside the call the file still says where it stopped.

#[cfg(windows)]
#[repr(C)]
struct Guid {
    d1: u32,
    d2: u16,
    d3: u16,
    d4: [u8; 8],
}

#[cfg(windows)]
const IID_IPRINTMANAGERINTEROP: Guid = Guid { d1: 0xc543_5a42, d2: 0x8d43, d3: 0x4e7b, d4: [0xa6, 0x8a, 0xef, 0x31, 0x1e, 0x39, 0x20, 0x87] };
#[cfg(windows)]
const IID_IPRINTMANAGER: Guid = Guid { d1: 0xff2a_9694, d2: 0x8c99, d3: 0x44fd, d4: [0xae, 0x4a, 0x19, 0xd9, 0xaa, 0x9a, 0x0f, 0x0a] };

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryW(name: *const u16) -> isize;
    fn GetProcAddress(lib: isize, name: *const u8) -> *const core::ffi::c_void;
}

/// One line, written and closed at once, in the app's own folder: a distributed build must not write beside the exe.
#[cfg(windows)]
fn probe_log(line: &str) {
    use std::io::Write;
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let text = format!("t={} {}\n", secs, line);
    let near = Some(crate::app_dir().join("ypdf-modern-probe.txt"));
    for p in near.into_iter().chain(std::iter::once(std::env::temp_dir().join("ypdf-modern-probe.txt"))) {
        if std::fs::OpenOptions::new().create(true).append(true).open(&p).and_then(|mut f| f.write_all(text.as_bytes())).is_ok() {
            return;
        }
    }
}

#[cfg(windows)]
unsafe fn com_release(p: *mut core::ffi::c_void) {
    if p.is_null() {
        return;
    }
    let vt = *(p as *mut *const usize);
    let release: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32 = std::mem::transmute(*vt.add(2));
    release(p);
}

/// The runtime is entered from here. Everything it touches is loaded by name, so the exe imports
/// nothing new and a missing export can only return, never stop the program from starting.
#[cfg(windows)]
fn probe_inner(hwnd: isize) -> u8 {
    use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    type CreateString = unsafe extern "system" fn(*const u16, u32, *mut *mut core::ffi::c_void) -> i32;
    type DeleteString = unsafe extern "system" fn(*mut core::ffi::c_void) -> i32;
    type RoGetFactory = unsafe extern "system" fn(*mut core::ffi::c_void, *const Guid, *mut *mut core::ffi::c_void) -> i32;

    probe_log(&format!("before hwnd=0x{:X}", hwnd as usize));
    unsafe {
        let dll: Vec<u16> = "combase.dll\0".encode_utf16().collect();
        let lib = LoadLibraryW(dll.as_ptr());
        if lib == 0 {
            probe_log("combase.dll did not load");
            return 1;
        }
        let f_create = GetProcAddress(lib, b"WindowsCreateString\0".as_ptr());
        let f_del = GetProcAddress(lib, b"WindowsDeleteString\0".as_ptr());
        let f_rof = GetProcAddress(lib, b"RoGetActivationFactory\0".as_ptr());
        if f_create.is_null() || f_del.is_null() || f_rof.is_null() {
            probe_log("combase export missing");
            return 1;
        }
        let create: CreateString = std::mem::transmute(f_create);
        let del: DeleteString = std::mem::transmute(f_del);
        let rof: RoGetFactory = std::mem::transmute(f_rof);

        let com = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        probe_log(&format!("com=0x{:08X}", com as u32));

        let name: Vec<u16> = "Windows.Graphics.Printing.PrintManager".encode_utf16().collect();
        let mut hs: *mut core::ffi::c_void = std::ptr::null_mut();
        let hr_s = create(name.as_ptr(), name.len() as u32, &mut hs);
        if hr_s < 0 {
            probe_log(&format!("string hr=0x{:08X}", hr_s as u32));
            if com >= 0 {
                CoUninitialize();
            }
            return 2;
        }
        let mut interop: *mut core::ffi::c_void = std::ptr::null_mut();
        let hr_f = rof(hs, &IID_IPRINTMANAGERINTEROP, &mut interop);
        del(hs);
        probe_log(&format!("factory hr=0x{:08X} interop=0x{:X}", hr_f as u32, interop as usize));
        if hr_f < 0 || interop.is_null() {
            if com >= 0 {
                CoUninitialize();
            }
            return 1;
        }
        // IInspectable puts GetIids, GetRuntimeClassName and GetTrustLevel after Release, so
        // GetForWindow is slot 6. Slot 3 is GetIids, which is what the first attempt called.
        let vt = *(interop as *mut *const usize);
        let get: unsafe extern "system" fn(*mut core::ffi::c_void, isize, *const Guid, *mut *mut core::ffi::c_void) -> i32 = std::mem::transmute(*vt.add(6));
        let mut pm: *mut core::ffi::c_void = std::ptr::null_mut();
        let hr_g = get(interop, hwnd, &IID_IPRINTMANAGER, &mut pm);
        probe_log(&format!("getforwindow hr=0x{:08X} pm=0x{:X}", hr_g as u32, pm as usize));
        com_release(interop);
        let ok = hr_g >= 0 && !pm.is_null();
        com_release(pm);
        if com >= 0 {
            CoUninitialize();
        }
        probe_log(&format!("after result={}", if ok { 0 } else { 2 }));
        if ok { 0 } else { 2 }
    }
}

/// 0 = a PrintManager came back, 1 = the interop interface is not offered to this program,
/// 2 = the runtime is there but refused the window, 3 = not Windows.
#[cfg(windows)]
pub fn modern_probe(hwnd: isize) -> u8 {
    match std::thread::spawn(move || probe_inner(hwnd)).join() {
        Ok(r) => r,
        Err(_) => {
            probe_log("the probe thread panicked");
            2
        }
    }
}

#[cfg(not(windows))]
pub fn modern_probe(_hwnd: isize) -> u8 {
    3
}
