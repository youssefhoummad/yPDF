// SPDX-License-Identifier: GPL-3.0-or-later

//! The page copies the page organiser keeps for undo, sealed at rest.
//!
//! A copy holds whole pages of the document, so it is never written in the clear. Each file is sealed with
//! ChaCha20-Poly1305 under a random 32-byte key; the key never sits on disk unwrapped. On Windows it is wrapped
//! with DPAPI under the current user (`CryptProtectData`, no `CRYPTPROTECT_LOCAL_MACHINE`), so the key file is
//! bound to that user on that machine and another account cannot unwrap it. On other systems the key lives in
//! memory for the run only: the test build keeps no key on disk, so it keeps no undo copy across a restart.
//!
//! When the key cannot be protected the caller gets `None` and the copy is not kept at all: there is no plaintext
//! fallback anywhere in this module. A file that fails to open (tampered with, cut short, or written by another
//! key) also comes back as `None`, so the caller falls back to the document as saved instead of loading garbage.

use std::path::PathBuf;

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};

/// Name of the wrapped key inside the app's own folder.
const KEY_FILE: &str = "undo.key";
const NONCE_LEN: usize = 12;

fn key_path() -> PathBuf {
    crate::app_dir().join(KEY_FILE)
}

/// Fresh random bytes. `/dev/urandom` on Unix, `RtlGenRandom` (advapi32) on Windows.
fn random(buf: &mut [u8]) -> bool {
    #[cfg(unix)]
    {
        use std::io::Read;
        match std::fs::File::open("/dev/urandom") {
            Ok(mut f) => f.read_exact(buf).is_ok(),
            Err(_) => false,
        }
    }
    #[cfg(windows)]
    {
        #[link(name = "advapi32")]
        extern "system" {
            #[link_name = "SystemFunction036"]
            fn RtlGenRandom(buf: *mut core::ffi::c_void, len: u32) -> u8;
        }
        unsafe { RtlGenRandom(buf.as_mut_ptr() as *mut core::ffi::c_void, buf.len() as u32) != 0 }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = buf;
        false
    }
}

#[cfg(windows)]
mod platform {
    /// DPAPI under the current user. `CRYPTPROTECT_LOCAL_MACHINE` is deliberately not passed: the wrapped key must
    /// not be openable by another account on the same machine.
    pub fn protect(plain: &[u8]) -> Option<Vec<u8>> {
        #[repr(C)]
        struct Blob {
            cb_data: u32,
            pb_data: *mut u8,
        }
        #[link(name = "crypt32")]
        extern "system" {
            fn CryptProtectData(
                data_in: *const Blob,
                desc: *const u16,
                entropy: *const Blob,
                reserved: *mut core::ffi::c_void,
                prompt: *mut core::ffi::c_void,
                flags: u32,
                data_out: *mut Blob,
            ) -> i32;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn LocalFree(p: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        }
        let mut out = Blob { cb_data: 0, pb_data: core::ptr::null_mut() };
        let input = Blob { cb_data: plain.len() as u32, pb_data: plain.as_ptr() as *mut u8 };
        let ok = unsafe { CryptProtectData(&input, core::ptr::null(), core::ptr::null(), core::ptr::null_mut(), core::ptr::null_mut(), 0, &mut out) };
        if ok == 0 || out.pb_data.is_null() {
            return None;
        }
        let v = unsafe { std::slice::from_raw_parts(out.pb_data, out.cb_data as usize).to_vec() };
        unsafe { LocalFree(out.pb_data as *mut core::ffi::c_void) };
        Some(v)
    }

    pub fn unprotect(sealed: &[u8]) -> Option<Vec<u8>> {
        #[repr(C)]
        struct Blob {
            cb_data: u32,
            pb_data: *mut u8,
        }
        #[link(name = "crypt32")]
        extern "system" {
            fn CryptUnprotectData(
                data_in: *const Blob,
                desc: *mut *mut u16,
                entropy: *const Blob,
                reserved: *mut core::ffi::c_void,
                prompt: *mut core::ffi::c_void,
                flags: u32,
                data_out: *mut Blob,
            ) -> i32;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn LocalFree(p: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        }
        let mut out = Blob { cb_data: 0, pb_data: core::ptr::null_mut() };
        let input = Blob { cb_data: sealed.len() as u32, pb_data: sealed.as_ptr() as *mut u8 };
        let ok = unsafe { CryptUnprotectData(&input, core::ptr::null_mut(), core::ptr::null(), core::ptr::null_mut(), core::ptr::null_mut(), 0, &mut out) };
        if ok == 0 || out.pb_data.is_null() {
            return None;
        }
        let v = unsafe { std::slice::from_raw_parts(out.pb_data, out.cb_data as usize).to_vec() };
        unsafe { LocalFree(out.pb_data as *mut core::ffi::c_void) };
        Some(v)
    }
}

#[cfg(not(windows))]
mod platform {
    /// No protected store outside Windows. The caller keeps the key in memory for the run, so nothing is ever
    /// written unwrapped; the price is that a restart cannot open an earlier copy, which the test build accepts.
    pub fn protect(_plain: &[u8]) -> Option<Vec<u8>> {
        None
    }
    pub fn unprotect(_sealed: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

/// The sealing key, created on first use and kept wrapped on disk (in memory only where there is no DPAPI).
fn key() -> Option<[u8; 32]> {
    use std::sync::OnceLock;
    static RUN_KEY: OnceLock<Option<[u8; 32]>> = OnceLock::new();
    *RUN_KEY.get_or_init(|| {
        if let Ok(blob) = std::fs::read(key_path()) {
            if let Some(raw) = platform::unprotect(&blob) {
                if raw.len() == 32 {
                    let mut k = [0u8; 32];
                    k.copy_from_slice(&raw);
                    return Some(k);
                }
            }
            // an unreadable key is not replaced behind her back: the copies it protected are simply not kept
            return None;
        }
        let mut k = [0u8; 32];
        if !random(&mut k) {
            return None;
        }
        match platform::protect(&k) {
            Some(blob) => {
                if crate::write_atomic(&key_path(), &blob).is_err() {
                    return None;
                }
                Some(k)
            }
            None => {
                #[cfg(windows)]
                {
                    // the key could not be protected: keep no undo copy rather than one with a key in the clear
                    None
                }
                #[cfg(not(windows))]
                {
                    Some(k)
                }
            }
        }
    })
}

/// Seals one copy: `nonce || ciphertext || tag`. `None` when there is no key to seal with.
pub fn seal(plain: &[u8]) -> Option<Vec<u8>> {
    let k = key()?;
    let mut nonce = [0u8; NONCE_LEN];
    if !random(&mut nonce) {
        return None;
    }
    let c = ChaCha20Poly1305::new(Key::from_slice(&k));
    let mut out = Vec::with_capacity(NONCE_LEN + plain.len() + 16);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&c.encrypt(Nonce::from_slice(&nonce), plain).ok()?);
    Some(out)
}

/// Opens one sealed copy. `None` for a short, tampered or foreign file.
pub fn open(sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < NONCE_LEN + 16 {
        return None;
    }
    let k = key()?;
    let c = ChaCha20Poly1305::new(Key::from_slice(&k));
    c.decrypt(Nonce::from_slice(&sealed[..NONCE_LEN]), &sealed[NONCE_LEN..]).ok()
}
