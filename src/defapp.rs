// SPDX-License-Identifier: GPL-3.0-or-later

//! Default PDF application: detect whether this exe is the current handler for .pdf, and register it as a
//! handler under HKEY_CURRENT_USER (no admin). Windows 10/11 do not let an app set the default silently, so
//! "make default" only registers the app and opens the Windows Default apps page for the user to confirm.
//! The registry access is Windows only; the parsing and the list of registry entries are plain functions with tests.

use std::sync::atomic::{AtomicU8, Ordering};

/// 0 = not checked yet, 1 = ypdf is the default, 2 = it is not.
pub static STATE: AtomicU8 = AtomicU8::new(0);
pub const PROGID: &str = "YPDF.Document";
pub const APP_NAME: &str = "YPDF";
pub const SETTINGS_URI: &str = "ms-settings:defaultapps?registeredAppUser=YPDF";

/// The program path inside a shell command line: `"C:\a b\x.exe" "%1"`, `C:\x.exe "%1"` or `C:\x.exe %1`.
pub fn cmd_exe(cmd: &str) -> String {
    let c = cmd.trim();
    if let Some(r) = c.strip_prefix('"') {
        return r.split('"').next().unwrap_or("").to_string();
    }
    let l = c.to_ascii_lowercase();
    match l.find(".exe") {
        Some(i) => c[..i + 4].to_string(),
        None => c.split(' ').next().unwrap_or("").to_string(),
    }
}

fn norm(p: &str) -> String {
    p.trim().trim_matches('"').replace('/', "\\").to_lowercase()
}

/// True when the shell command starts this exe.
pub fn cmd_is_ours(cmd: &str, exe: &str) -> bool {
    let a = norm(&cmd_exe(cmd));
    !a.is_empty() && a == norm(exe)
}

pub fn open_command(exe: &str) -> String {
    format!("\"{}\" \"%1\"", exe)
}

/// Registry values (key under HKEY_CURRENT_USER, value name ("" = the default value), text) that make the exe a PDF handler.
pub fn entries(exe: &str) -> Vec<(String, String, String)> {
    let fname = exe.rsplit(|c| c == '\\' || c == '/').next().unwrap_or("ypdf.exe").to_string();
    let e = |k: String, n: &str, v: String| (k, n.to_string(), v);
    let cmd = open_command(exe);
    vec![
        e(format!("Software\\Classes\\{PROGID}"), "", "PDF Document".into()),
        e(format!("Software\\Classes\\{PROGID}\\DefaultIcon"), "", format!("\"{}\",0", exe)),
        e(format!("Software\\Classes\\{PROGID}\\shell\\open\\command"), "", cmd.clone()),
        e(format!("Software\\Classes\\Applications\\{fname}\\shell\\open\\command"), "", cmd),
        e(format!("Software\\Classes\\Applications\\{fname}\\SupportedTypes"), ".pdf", String::new()),
        e("Software\\Classes\\.pdf\\OpenWithProgids".into(), PROGID, String::new()),
        e(format!("Software\\{APP_NAME}\\Capabilities"), "ApplicationName", "ypdf".into()),
        e(format!("Software\\{APP_NAME}\\Capabilities"), "ApplicationDescription", "ypdf PDF reader and editor".into()),
        e(format!("Software\\{APP_NAME}\\Capabilities\\FileAssociations"), ".pdf", PROGID.into()),
        e("Software\\RegisteredApplications".into(), APP_NAME, format!("Software\\{APP_NAME}\\Capabilities")),
    ]
}

#[cfg(windows)]
mod sys {
    use std::ffi::c_void;
    pub const HKCU: isize = 0x8000_0001u32 as i32 as isize;
    pub const HKCR: isize = 0x8000_0000u32 as i32 as isize;
    #[link(name = "advapi32")]
    extern "system" {
        pub fn RegCreateKeyExW(h: isize, sub: *const u16, res: u32, class: *const u16, opts: u32, sam: u32, sec: *const c_void, out: *mut isize, disp: *mut u32) -> i32;
        pub fn RegOpenKeyExW(h: isize, sub: *const u16, opts: u32, sam: u32, out: *mut isize) -> i32;
        pub fn RegSetValueExW(h: isize, name: *const u16, res: u32, kind: u32, data: *const u8, len: u32) -> i32;
        pub fn RegQueryValueExW(h: isize, name: *const u16, res: *mut u32, kind: *mut u32, data: *mut u8, len: *mut u32) -> i32;
        pub fn RegCloseKey(h: isize) -> i32;
    }
    #[link(name = "shell32")]
    extern "system" {
        pub fn SHChangeNotify(event: i32, flags: u32, a: *const c_void, b: *const c_void);
        pub fn ShellExecuteW(h: *mut c_void, op: *const u16, file: *const u16, params: *const u16, dir: *const u16, show: i32) -> isize;
    }
}

#[cfg(windows)]
fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Text value (REG_SZ / REG_EXPAND_SZ) of `name` ("" = default) under `root\sub`.
#[cfg(windows)]
fn read_str(root: isize, sub: &str, name: &str) -> Option<String> {
    unsafe {
        let mut h: isize = 0;
        if sys::RegOpenKeyExW(root, w(sub).as_ptr(), 0, 0x20019, &mut h) != 0 { return None; }
        let nm = w(name);
        let mut len: u32 = 0;
        let mut kind: u32 = 0;
        let mut out = None;
        if sys::RegQueryValueExW(h, nm.as_ptr(), std::ptr::null_mut(), &mut kind, std::ptr::null_mut(), &mut len) == 0 && (kind == 1 || kind == 2) && len >= 2 && len < 32768 {
            let mut buf = vec![0u16; (len as usize + 1) / 2 + 1];
            let mut len2 = (buf.len() * 2) as u32;
            if sys::RegQueryValueExW(h, nm.as_ptr(), std::ptr::null_mut(), &mut kind, buf.as_mut_ptr() as *mut u8, &mut len2) == 0 {
                let n = (len2 as usize / 2).min(buf.len());
                let end = buf[..n].iter().position(|&c| c == 0).unwrap_or(n);
                out = Some(String::from_utf16_lossy(&buf[..end]));
            }
        }
        sys::RegCloseKey(h);
        out
    }
}

/// Number value (REG_DWORD) of `name` under `root\sub`.
#[cfg(windows)]
fn read_dword(root: isize, sub: &str, name: &str) -> Option<u32> {
    unsafe {
        let mut h: isize = 0;
        if sys::RegOpenKeyExW(root, w(sub).as_ptr(), 0, 0x20019, &mut h) != 0 { return None; }
        let (mut kind, mut len, mut v) = (0u32, 4u32, 0u32);
        let ok = sys::RegQueryValueExW(h, w(name).as_ptr(), std::ptr::null_mut(), &mut kind, &mut v as *mut u32 as *mut u8, &mut len) == 0 && kind == 4 && len == 4;
        sys::RegCloseKey(h);
        if ok { Some(v) } else { None }
    }
}

/// The Windows accent colour (Settings > Personalization > Colors), as RGB. Stored as 0xAABBGGRR.
pub fn system_accent() -> Option<[u8; 3]> {
    #[cfg(windows)]
    {
        let v = read_dword(sys::HKCU, "Software\\Microsoft\\Windows\\DWM", "AccentColor")?;
        Some([(v & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, ((v >> 16) & 0xFF) as u8])
    }
    #[cfg(not(windows))]
    {
        // Linux test hook: there is no Windows accent here
        let t = std::env::var("YPDF_TEST_ACCENT").ok()?;
        let n = u32::from_str_radix(t.trim().trim_start_matches('#'), 16).ok()?;
        Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
    }
}

/// ProgId Windows really uses for .pdf: the user's choice, else the machine-wide association.
#[cfg(windows)]
fn current_progid() -> Option<String> {
    read_str(sys::HKCU, "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\FileExts\\.pdf\\UserChoice", "ProgId")
        .filter(|s| !s.is_empty())
        .or_else(|| read_str(sys::HKCR, ".pdf", "").filter(|s| !s.is_empty()))
}

/// True when the current default for .pdf starts this exe.
pub fn is_default() -> bool {
    #[cfg(windows)]
    {
        let Ok(exe) = std::env::current_exe() else { return false };
        let exe = exe.to_string_lossy().to_string();
        let Some(pid) = current_progid() else { return false };
        if pid.eq_ignore_ascii_case(PROGID) { return true; }
        match read_str(sys::HKCR, &format!("{pid}\\shell\\open\\command"), "") {
            Some(cmd) => cmd_is_ours(&cmd, &exe),
            None => false,
        }
    }
    #[cfg(not(windows))]
    {
        std::env::var("YPDF_TEST_DEFAULT").map_or(false, |v| v == "1") // Linux test hook: there is no registry here
    }
}

/// Checks once in a background thread (a few registry reads); the result lands in STATE and a repaint is asked.
pub fn check_async(ctx: &eframe::egui::Context) {
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let v = if is_default() { 1 } else { 2 };
        if STATE.swap(v, Ordering::Relaxed) != v { ctx.request_repaint(); }
    });
}

/// Writes the handler registration (HKCU only) and tells Explorer the associations changed.
pub fn register() -> Result<(), String> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?.to_string_lossy().to_string();
        for (key, name, val) in entries(&exe) {
            unsafe {
                let mut h: isize = 0;
                let r = sys::RegCreateKeyExW(sys::HKCU, w(&key).as_ptr(), 0, std::ptr::null(), 0, 0x20006, std::ptr::null(), &mut h, std::ptr::null_mut());
                if r != 0 { return Err(format!("registry error {r}")); }
                let data = w(&val);
                let r = sys::RegSetValueExW(h, w(&name).as_ptr(), 0, 1, data.as_ptr() as *const u8, (data.len() * 2) as u32);
                sys::RegCloseKey(h);
                if r != 0 { return Err(format!("registry error {r}")); }
            }
        }
        unsafe { sys::SHChangeNotify(0x0800_0000, 0, std::ptr::null(), std::ptr::null()); }
        Ok(())
    }
    #[cfg(not(windows))]
    { Err("Windows only".into()) }
}

/// Opens Settings > Default apps for this app.
pub fn open_settings() {
    #[cfg(windows)]
    unsafe {
        sys::ShellExecuteW(std::ptr::null_mut(), w("open").as_ptr(), w(SETTINGS_URI).as_ptr(), std::ptr::null(), std::ptr::null(), 1);
    }
}

/// Register, open the Windows page, then re-check when the user comes back. Runs off the UI thread.
pub fn make_default(ctx: &eframe::egui::Context) {
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = register();
        open_settings();
        ctx.request_repaint();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_command_lines() {
        assert_eq!(cmd_exe("\"C:\\Program Files\\ypdf\\ypdf.exe\" \"%1\""), "C:\\Program Files\\ypdf\\ypdf.exe");
        assert_eq!(cmd_exe("C:\\x\\ypdf.exe \"%1\""), "C:\\x\\ypdf.exe");
        assert_eq!(cmd_exe("C:\\x\\ypdf.exe %1"), "C:\\x\\ypdf.exe");
        assert_eq!(cmd_exe("\"D:\\برامج\\ypdf.exe\" \"%1\""), "D:\\برامج\\ypdf.exe");
        assert_eq!(cmd_exe(""), "");
    }

    #[test]
    fn matches_our_exe_loosely() {
        let exe = "C:\\Users\\Me\\ypdf.exe";
        assert!(cmd_is_ours("\"c:/users/me/YPDF.EXE\" \"%1\"", exe));
        assert!(!cmd_is_ours("\"C:\\Program Files\\Other\\other.exe\" \"%1\"", exe));
        assert!(!cmd_is_ours("", exe));
        assert!(!cmd_is_ours("\"C:\\Users\\Me\\ypdf.exe.bak\" \"%1\"", exe));
    }

    #[test]
    fn registry_entries_are_complete_and_user_only() {
        let exe = "D:\\مجلد عربي\\ypdf.exe";
        let en = entries(exe);
        for (k, _, _) in &en {
            assert!(k.starts_with("Software\\"), "{k}");
        }
        let get = |k: &str, n: &str| en.iter().find(|(a, b, _)| a == k && b == n).map(|x| x.2.clone());
        assert_eq!(get("Software\\Classes\\YPDF.Document\\shell\\open\\command", "").unwrap(), "\"D:\\مجلد عربي\\ypdf.exe\" \"%1\"");
        assert!(cmd_is_ours(&get("Software\\Classes\\YPDF.Document\\shell\\open\\command", "").unwrap(), exe));
        assert_eq!(get("Software\\RegisteredApplications", "YPDF").unwrap(), "Software\\YPDF\\Capabilities");
        assert_eq!(get("Software\\YPDF\\Capabilities\\FileAssociations", ".pdf").unwrap(), "YPDF.Document");
        assert!(get("Software\\Classes\\.pdf\\OpenWithProgids", "YPDF.Document").is_some());
        assert!(get("Software\\Classes\\Applications\\ypdf.exe\\SupportedTypes", ".pdf").is_some());
    }
}
