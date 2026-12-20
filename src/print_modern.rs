//! The modern print path (branch `modern-print`).
//!
//! The Windows print dialog is asked for the app's own print task: `PrintManager` is fetched for the
//! app window through `IPrintManagerInterop`, and when the system asks for a document source we hand
//! back an object of our own. That object answers with a preview page collection (the dialog draws
//! our pages into its preview pane) and with the real job, which is written as XPS pages by
//! `ID2D1PrintControl`.
//!
//! Two of the interfaces the object has to implement are not in the windows crate, so their vtables
//! are written by hand below: `IPrintDocumentPageSource` and `IPrintPreviewPageCollection`. One
//! object, three interface pointers, one reference count. The first three fields of `Obj` are those
//! three vtables, so an interface pointer is the address of its own field and the object is found
//! again by subtracting that field's offset.
//!
//! Nothing here runs unless Ctrl+P reaches it, and every failure returns an error so the caller can
//! fall back to the GDI dialog. The window never sees a panic: each callback is wrapped in
//! `catch_unwind`, because a panic crossing into the print stack would take the app down.

#[cfg(not(windows))]
pub fn take_result() -> Option<String> {
    None
}

#[cfg(not(windows))]
pub fn is_busy() -> bool {
    false
}

#[cfg(not(windows))]
pub fn watchdog() -> Option<bool> {
    None
}

#[cfg(not(windows))]
pub fn modern_dialog(
    _pdf: &pdfium_render::prelude::PdfDocument<'static>,
    _hwnd: isize,
    _total: usize,
    _dpi: u32,
) -> Result<(), String> {
    Err("The modern print path is Windows only.".to_string())
}

#[cfg(windows)]
pub use win::{is_busy, modern_dialog, take_result, watchdog};

#[cfg(windows)]
mod win {
    use pdfium_render::prelude::PdfDocument;
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
    use std::sync::{Mutex, OnceLock};
    use windows::core::{
        factory, IInspectable, IUnknown, IUnknown_Vtbl, Interface, Result as WResult, GUID, HSTRING, HRESULT,
    };
    use windows::Foundation::TypedEventHandler;
    use windows_future::IAsyncOperation;
    use windows::Graphics::Printing::{
        IPrintDocumentSource, IPrintTaskOptionsCore, PrintManager, PrintPageDescription, PrintTask,
        PrintTaskCompletedEventArgs, PrintTaskCompletion, PrintTaskOptions, PrintTaskRequestedEventArgs, PrintTaskSourceRequestedHandler, StandardPrintTaskOptions,
    };
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D_SIZE_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT};
    use windows::Win32::Graphics::Direct2D::{
        D2D1CreateFactory, ID2D1Bitmap1, ID2D1CommandList, ID2D1Device, ID2D1DeviceContext, ID2D1Factory1,
        ID2D1Image, ID2D1PrintControl, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1,
        D2D1_COLOR_SPACE_SRGB, D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_MULTI_THREADED,
        D2D1_INTERPOLATION_MODE_LINEAR, D2D1_PRINT_CONTROL_PROPERTIES, D2D1_PRINT_FONT_SUBSET_MODE_DEFAULT,
    };
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource,
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface};
    use windows::Win32::Graphics::Imaging::{IWICImagingFactory, CLSID_WICImagingFactory2};
    use windows::Win32::Graphics::Printing::{IPrintPreviewDxgiPackageTarget, FinalPageCount};
    use windows::Win32::Storage::Xps::Printing::IPrintDocumentPackageTarget;
    use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemAlloc, CoTaskMemFree, CLSCTX_INPROC_SERVER};
    use windows::Win32::System::WinRT::Printing::IPrintManagerInterop;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;

    use crate::print::{render_page_bgra, Printed};

    // The three interface ids the object answers to.
    const IID_PAGE_SOURCE: GUID = GUID::from_u128(0xa96bb1db_172e_4667_82b5_ad97a252318f);
    const IID_PREVIEW_COLLECTION: GUID = GUID::from_u128(0x0b31cc62_d7ec_4747_9d6e_f2537d870f2b);
    const IID_UNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
    const IID_AGILE: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);

    const E_NOINTERFACE: HRESULT = HRESULT(0x80004002u32 as i32);
    const E_POINTER: HRESULT = HRESULT(0x80004003u32 as i32);
    const E_NOTIMPL: HRESULT = HRESULT(0x80004001u32 as i32);
    const E_FAIL: HRESULT = HRESULT(0x80004005u32 as i32);
    const S_OK: HRESULT = HRESULT(0);

    // A page is never rendered wider than this, whatever the printer resolution says. Beyond it the
    // gain is invisible and the bitmap gets big.
    /// Preview pages: enough for the dialog's pane, cheap to redraw while the settings are changed.
    const MAX_PAGE_PX: u32 = 1400;
    /// Real printed pages: 3600 px across A4 is about 300 dpi, where small Arabic text and its marks stay solid.
    const MAX_PRINT_PX: u32 = 3600;

    // set the moment the print stack first calls into our object: that is the proof the dialog is
    // really using us, and it is what the watchdog waits for.
    static ALIVE: AtomicBool = AtomicBool::new(false);
    static STARTED: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    // how long the dialog may take to ask for the document before we give up on it
    const DIALOG_GRACE: std::time::Duration = std::time::Duration::from_secs(6);
    static RESULT: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    static KEEP: OnceLock<Mutex<Vec<usize>>> = OnceLock::new();

    fn result_slot() -> &'static Mutex<Option<String>> {
        RESULT.get_or_init(|| Mutex::new(None))
    }
    fn keep_slot() -> &'static Mutex<Vec<usize>> {
        KEEP.get_or_init(|| Mutex::new(Vec::new()))
    }

    /// Keep an object alive by holding one reference on it. The address is stored, never used.
    fn keep<T: Interface>(o: &T) {
        let raw = o.as_raw();
        unsafe {
            let vt = *(raw as *mut *const IUnknown_Vtbl);
            ((*vt).AddRef)(raw);
        }
        if let Ok(mut k) = keep_slot().lock() {
            k.push(raw as usize);
        }
    }

    fn drop_kept() {
        if let Ok(mut k) = keep_slot().lock() {
            for a in k.drain(..) {
                let p = a as *mut core::ffi::c_void;
                unsafe {
                    let vt = *(p as *mut *const IUnknown_Vtbl);
                    ((*vt).Release)(p);
                }
            }
        }
    }

    /// One line per step of the modern path, in the app's own folder (never beside the exe, never in the window).
    pub(crate) fn plog(line: &str) {
        use std::io::Write;
        let path = crate::app_dir().join("ypdf-print-modern.txt");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "[{:?}] {}", std::thread::current().id(), line);
        }
    }

    /// The log is kept for the whole session, so a second print attempt is as visible as the first,
    /// and is only cut when it gets big.
    pub(crate) fn plog_reset() {
        use std::io::Write;
        let path = crate::app_dir().join("ypdf-print-modern.txt");
        let big = std::fs::metadata(&path).map(|m| m.len() > 512 * 1024).unwrap_or(false);
        if big {
            if let Ok(mut f) = std::fs::File::create(path) {
                let _ = writeln!(f, "--- log restarted");
            }
        }
    }

    fn say(msg: impl Into<String>) {
        if let Ok(mut g) = result_slot().lock() {
            *g = Some(msg.into());
        }
    }

    /// Polled once per frame by the app. `Some(true)` means the modern path is not going to work and
    /// the older dialog should be used; the modern attempt is already torn down.
    pub fn watchdog() -> Option<bool> {
        match STATE.load(Ordering::SeqCst) {
            ST_FAIL => {
                if FALLBACK_TAKEN.swap(true, Ordering::SeqCst) {
                    return None;
                }
                STATE.store(ST_IDLE, Ordering::SeqCst);
                plog("watchdog: the modern path failed, the older dialog takes over");
                // The objects of this attempt are released by the print thread that made them, not
                // from here: a single threaded apartment only lets go of its own objects.
                Some(true)
            }
            ST_START => {
                let started = STARTED.lock().ok().and_then(|g| *g);
                if let Some(t) = started {
                    if t.elapsed() > DIALOG_GRACE {
                        if FALLBACK_TAKEN.swap(true, Ordering::SeqCst) {
                            return None;
                        }
                        plog("watchdog: the dialog never asked for the document, giving up on it");
                        STATE.store(ST_IDLE, Ordering::SeqCst);
                        return Some(true);
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Whether a modern print dialog is open right now.
    pub fn is_busy() -> bool {
        matches!(STATE.load(Ordering::SeqCst), ST_START | ST_ALIVE)
    }

    /// The newest line for the app's status bar, if there is one waiting.
    pub fn take_result() -> Option<String> {
        let mut g = result_slot().lock().ok()?;
        g.take()
    }

    // ---------------------------------------------------------------- the document source object

    #[repr(C)]
    #[allow(non_snake_case)] // the field names are the COM method names Windows calls
    struct InspectableVtbl {
        QueryInterface: unsafe extern "system" fn(*mut core::ffi::c_void, *const GUID, *mut *mut core::ffi::c_void) -> HRESULT,
        AddRef: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
        Release: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
        GetIids: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32, *mut *mut GUID) -> HRESULT,
        GetRuntimeClassName: unsafe extern "system" fn(*mut core::ffi::c_void, *mut *mut core::ffi::c_void) -> HRESULT,
        GetTrustLevel: unsafe extern "system" fn(*mut core::ffi::c_void, *mut i32) -> HRESULT,
    }

    /// The base of an interface that derives from IUnknown only. `DocumentSource.idl` declares both
    /// IPrintDocumentPageSource and IPrintPreviewPageCollection as `: IUnknown`, NOT IInspectable, so
    /// their methods start at slot 3. Putting the three IInspectable slots in front moves every method
    /// three slots late, and Windows then calls GetIids where GetPreviewPageCollection should be.
    #[repr(C)]
    #[allow(non_snake_case)]
    struct UnknownVtbl {
        QueryInterface: unsafe extern "system" fn(*mut core::ffi::c_void, *const GUID, *mut *mut core::ffi::c_void) -> HRESULT,
        AddRef: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
        Release: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
    }

    #[repr(C)]
    #[allow(non_snake_case)]
    struct PagesVtbl {
        base: UnknownVtbl,
        GetPreviewPageCollection:
            unsafe extern "system" fn(*mut core::ffi::c_void, *mut core::ffi::c_void, *mut *mut core::ffi::c_void) -> HRESULT,
        MakeDocument: unsafe extern "system" fn(*mut core::ffi::c_void, *mut core::ffi::c_void, *mut core::ffi::c_void) -> HRESULT,
    }

    #[repr(C)]
    #[allow(non_snake_case)]
    struct PreviewVtbl {
        base: UnknownVtbl,
        Paginate: unsafe extern "system" fn(*mut core::ffi::c_void, u32, *mut core::ffi::c_void) -> HRESULT,
        MakePage: unsafe extern "system" fn(*mut core::ffi::c_void, u32, f32, f32) -> HRESULT,
    }

    static DOC_VTBL: InspectableVtbl = InspectableVtbl {
        QueryInterface: qi_doc,
        AddRef: add_doc,
        Release: rel_doc,
        GetIids: get_iids,
        GetRuntimeClassName: get_runtime_class_name,
        GetTrustLevel: get_trust_level,
    };
    static PAGES_VTBL: PagesVtbl = PagesVtbl {
        base: UnknownVtbl {
            QueryInterface: qi_pages,
            AddRef: add_pages,
            Release: rel_pages,
        },
        GetPreviewPageCollection: get_preview_page_collection,
        MakeDocument: make_document,
    };
    static PREVIEW_VTBL: PreviewVtbl = PreviewVtbl {
        base: UnknownVtbl {
            QueryInterface: qi_prev,
            AddRef: add_prev,
            Release: rel_prev,
        },
        Paginate: paginate,
        MakePage: make_page,
    };

    struct Gpu {
        dev: ID3D11Device,
        #[allow(dead_code)]
        ctx: ID3D11DeviceContext,
    }

    struct State {
        pdf: *const PdfDocument<'static>,
        total: usize,
        // The screen dpi of our window: the preview surface is sized in physical pixels from it.
        dpi: f32,
        preview: Mutex<Option<IPrintPreviewDxgiPackageTarget>>,
        desc: Mutex<Option<PrintPageDescription>>,
        gpu: Mutex<Option<Gpu>>,
    }

    unsafe impl Send for State {}
    unsafe impl Sync for State {}

    #[repr(C)]
    struct Obj {
        vt_doc: *const InspectableVtbl,
        vt_pages: *const PagesVtbl,
        vt_prev: *const PreviewVtbl,
        refs: AtomicU32,
        state: State,
    }

    unsafe impl Send for Obj {}
    unsafe impl Sync for Obj {}

    const OFF_PAGES: usize = core::mem::offset_of!(Obj, vt_pages);
    const OFF_PREV: usize = core::mem::offset_of!(Obj, vt_prev);

    impl Obj {
        fn new(pdf: &PdfDocument<'static>, total: usize, dpi: f32) -> Box<Obj> {
            Box::new(Obj {
                vt_doc: &DOC_VTBL,
                vt_pages: &PAGES_VTBL,
                vt_prev: &PREVIEW_VTBL,
                refs: AtomicU32::new(1),
                state: State {
                    pdf: pdf as *const PdfDocument<'static>,
                    total: total.max(1),
                    dpi,
                    preview: Mutex::new(None),
                    desc: Mutex::new(None),
                    gpu: Mutex::new(None),
                },
            })
        }
    }

    /// The interface pointer for one of the three vtable fields: the ADDRESS of that field, because a
    /// COM pointer points at the vtable pointer. Taking the field's value instead would hand out the
    /// static vtable itself, and the first call through it would jump into code.
    unsafe fn field_addr(o: &Obj, off: usize) -> *mut core::ffi::c_void {
        (o as *const Obj as *mut u8).add(off) as *mut core::ffi::c_void
    }

    /// The object behind an interface pointer, given which vtable field the pointer came from.
    unsafe fn obj_at<'a>(this: *mut core::ffi::c_void, off: usize) -> &'a Obj {
        &*((this as *mut u8).sub(off) as *const Obj)
    }

    unsafe fn addref_obj(o: &Obj) -> u32 {
        o.refs.fetch_add(1, Ordering::SeqCst) + 1
    }

    unsafe fn release_obj(o: &Obj) -> u32 {
        let left = o.refs.fetch_sub(1, Ordering::SeqCst) - 1;
        if left == 0 {
            drop(Box::from_raw(o as *const Obj as *mut Obj));
        }
        left
    }

    unsafe fn qi_at(this: *mut core::ffi::c_void, off: usize, iid: *const GUID, out: *mut *mut core::ffi::c_void) -> HRESULT {
        if !iid.is_null() {
            let g = *iid;
            plog(&format!("QueryInterface {:08x}-{:04x}-{:04x}", g.data1, g.data2, g.data3));
        }
        if out.is_null() {
            return E_POINTER;
        }
        *out = core::ptr::null_mut();
        if iid.is_null() {
            return E_POINTER;
        }
        let iid = *iid;
        let o = obj_at(this, off);
        let p: *mut core::ffi::c_void = if iid == IID_UNKNOWN
            || iid == IInspectable::IID
            || iid == IPrintDocumentSource::IID
            || iid == IID_AGILE
        {
            field_addr(o, 0)
        } else if iid == IID_PAGE_SOURCE {
            field_addr(o, OFF_PAGES)
        } else if iid == IID_PREVIEW_COLLECTION {
            field_addr(o, OFF_PREV)
        } else {
            return E_NOINTERFACE;
        };
        addref_obj(o);
        *out = p;
        S_OK
    }

    // Each interface pointer is the address of its own vtable field inside `Obj`, so the object is
    // found again by subtracting that field's offset. One set per interface.
    unsafe extern "system" fn qi_doc(this: *mut core::ffi::c_void, iid: *const GUID, out: *mut *mut core::ffi::c_void) -> HRESULT {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| qi_at(this, 0, iid, out))).unwrap_or(E_FAIL)
    }
    unsafe extern "system" fn qi_pages(this: *mut core::ffi::c_void, iid: *const GUID, out: *mut *mut core::ffi::c_void) -> HRESULT {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| qi_at(this, OFF_PAGES, iid, out))).unwrap_or(E_FAIL)
    }
    unsafe extern "system" fn qi_prev(this: *mut core::ffi::c_void, iid: *const GUID, out: *mut *mut core::ffi::c_void) -> HRESULT {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| qi_at(this, OFF_PREV, iid, out))).unwrap_or(E_FAIL)
    }
    unsafe extern "system" fn add_doc(this: *mut core::ffi::c_void) -> u32 {
        addref_obj(obj_at(this, 0))
    }
    unsafe extern "system" fn add_pages(this: *mut core::ffi::c_void) -> u32 {
        addref_obj(obj_at(this, OFF_PAGES))
    }
    unsafe extern "system" fn add_prev(this: *mut core::ffi::c_void) -> u32 {
        addref_obj(obj_at(this, OFF_PREV))
    }
    unsafe extern "system" fn rel_doc(this: *mut core::ffi::c_void) -> u32 {
        release_obj(obj_at(this, 0))
    }
    unsafe extern "system" fn rel_pages(this: *mut core::ffi::c_void) -> u32 {
        release_obj(obj_at(this, OFF_PAGES))
    }
    unsafe extern "system" fn rel_prev(this: *mut core::ffi::c_void) -> u32 {
        release_obj(obj_at(this, OFF_PREV))
    }

    unsafe extern "system" fn get_iids(this: *mut core::ffi::c_void, count: *mut u32, list: *mut *mut GUID) -> HRESULT {
        plog("GetIids");
        if count.is_null() || list.is_null() {
            return E_POINTER;
        }
        let ids = [IPrintDocumentSource::IID, IID_PAGE_SOURCE, IID_PREVIEW_COLLECTION];
        let p = CoTaskMemAlloc(core::mem::size_of_val(&ids)) as *mut GUID;
        if p.is_null() {
            return E_FAIL;
        }
        core::ptr::copy_nonoverlapping(ids.as_ptr(), p, ids.len());
        *count = ids.len() as u32;
        *list = p;
        let _ = this;
        S_OK
    }

    unsafe extern "system" fn get_runtime_class_name(
        _this: *mut core::ffi::c_void,
        _out: *mut *mut core::ffi::c_void,
    ) -> HRESULT {
        plog("GetRuntimeClassName -> E_NOTIMPL");
        E_NOTIMPL
    }

    unsafe extern "system" fn get_trust_level(_this: *mut core::ffi::c_void, out: *mut i32) -> HRESULT {
        plog("GetTrustLevel");
        if out.is_null() {
            return E_POINTER;
        }
        *out = 0; // BaseTrust
        S_OK
    }

    /// An interface address that may cross threads: only the number travels, the interface is taken
    /// again with a reference of its own wherever it is needed.
    #[derive(Clone, Copy)]
    struct Ptr(usize);
    unsafe impl Send for Ptr {}
    unsafe impl Sync for Ptr {}

    unsafe fn iface<T: Interface>(p: Ptr) -> T {
        let raw = p.0 as *mut core::ffi::c_void;
        let vt = *(raw as *mut *const IUnknown_Vtbl);
        ((*vt).AddRef)(raw);
        T::from_raw(raw)
    }

    /// A reference we own for a pointer the caller only lent us.
    unsafe fn clone_unknown(p: *mut core::ffi::c_void) -> Option<IUnknown> {
        if p.is_null() {
            return None;
        }
        let vt = *(p as *mut *const IUnknown_Vtbl);
        ((*vt).AddRef)(p);
        Some(IUnknown::from_raw(p))
    }

    // ---------------------------------------------------------------- the three callbacks

    unsafe extern "system" fn get_preview_page_collection(
        this: *mut core::ffi::c_void,
        package_target: *mut core::ffi::c_void,
        out: *mut *mut core::ffi::c_void,
    ) -> HRESULT {
        plog("GetPreviewPageCollection enter");
        let r = std::panic::catch_unwind(|| {
            ALIVE.store(true, Ordering::SeqCst);
            STATE.store(ST_ALIVE, Ordering::SeqCst);
            if !SAID_OPEN.swap(true, Ordering::SeqCst) {
                say("Print dialog opened");
            }
            plog("GetPreviewPageCollection");
            if out.is_null() {
                return E_POINTER;
            }
            *out = core::ptr::null_mut();
            let o = obj_at(this, OFF_PAGES);
            let Some(target) = clone_unknown(package_target) else { return E_POINTER };
            let Ok(pkg) = target.cast::<IPrintDocumentPackageTarget>() else {
                plog("GetPreviewPageCollection: not a document package target");
                return E_NOINTERFACE;
            };
            // Ask the package target which target types it offers and keep the one that answers as a
            // DXGI preview target. That is the documented flow, and it avoids trusting a GUID from
            // memory: whatever the printer supports is what we get.
            let mut count = 0u32;
            let mut types: *mut GUID = core::ptr::null_mut();
            let mut prev: Option<IPrintPreviewDxgiPackageTarget> = None;
            if pkg.GetPackageTargetTypes(&mut count, &mut types).is_ok() && !types.is_null() {
                for i in 0..count as usize {
                    let g = *types.add(i);
                    let r = pkg.GetPackageTarget::<IPrintPreviewDxgiPackageTarget>(&g);
                    match &r {
                        Ok(_) => plog(&format!("package target type {} -> dxgi preview", i)),
                        Err(e) => plog(&format!("package target type {} -> {e}", i)),
                    }
                    if let Ok(t) = r {
                        prev = Some(t);
                        break;
                    }
                }
                CoTaskMemFree(Some(types as *const core::ffi::c_void));
            } else {
                plog("GetPackageTargetTypes failed");
            }
            let Some(prev) = prev else {
                plog("GetPreviewPageCollection: no dxgi preview target");
                if !SAID_PREVIEW.swap(true, Ordering::SeqCst) {
                    say("The preview could not be drawn in the modern dialog.");
                }
                return E_NOINTERFACE;
            };
            if let Ok(mut g) = o.state.preview.lock() {
                *g = Some(prev);
            }
            addref_obj(o);
            *out = field_addr(o, OFF_PREV);
            S_OK
        });
        r.unwrap_or(E_FAIL)
    }

    unsafe extern "system" fn paginate(
        this: *mut core::ffi::c_void,
        _current: u32,
        options: *mut core::ffi::c_void,
    ) -> HRESULT {
        let r = std::panic::catch_unwind(|| {
            ALIVE.store(true, Ordering::SeqCst);
            let o = obj_at(this, OFF_PREV);
            let total = o.state.total as u32;
            plog(&format!("Paginate current={} total={}", _current, total));
            // The page size and the printable area come from the options the dialog passes in, so the
            // preview follows the paper and the orientation she picks.
            if let Some(opts) = clone_unknown(options) {
                if let Ok(core_opts) = opts.cast::<IPrintTaskOptionsCore>() {
                    let page = if _current == u32::MAX { 0 } else { _current };
                    match core_opts.GetPageDescription(page) {
                        Ok(d) => {
                            plog(&format!("page {} size {:.1}x{:.1} dpi {}x{}", page, d.PageSize.Width, d.PageSize.Height, d.DpiX, d.DpiY));
                            if let Ok(mut g) = o.state.desc.lock() {
                                *g = Some(d);
                            }
                        }
                        Err(e) => plog(&format!("GetPageDescription failed: {e}")),
                    }
                }
            }
            // Tell the dialog how long the job is, so the preview has the right number of pages.
            if let Ok(g) = o.state.preview.lock() {
                if let Some(p) = g.as_ref() {
                    let _ = p.InvalidatePreview();
                    match p.SetJobPageCount(FinalPageCount, total) {
                        Ok(()) => plog("SetJobPageCount ok"),
                        Err(e) => plog(&format!("SetJobPageCount failed: {e}")),
                    }
                }
            }
            S_OK
        });
        r.unwrap_or(E_FAIL)
    }

    unsafe extern "system" fn make_page(
        this: *mut core::ffi::c_void,
        job_page: u32,
        width: f32,
        height: f32,
    ) -> HRESULT {
        plog(&format!("MakePage enter {} {}x{}", job_page, width, height));
        ALIVE.store(true, Ordering::SeqCst);
        let r = std::panic::catch_unwind(|| match draw_preview_page(this, job_page, width, height) {
            Ok(()) => {
                        plog(&format!("MakePage {} ok", job_page));
                S_OK
            }
            Err(e) => {
                plog(&format!("MakePage {} failed: {e}", job_page));
                if !SAID_PREVIEW.swap(true, Ordering::SeqCst) {
                    say("The preview could not be drawn in the modern dialog.");
                }
                E_FAIL
            }
        });
        r.unwrap_or(E_FAIL)
    }

    unsafe extern "system" fn make_document(
        this: *mut core::ffi::c_void,
        options: *mut core::ffi::c_void,
        package_target: *mut core::ffi::c_void,
    ) -> HRESULT {
        plog("MakeDocument enter");
        ALIVE.store(true, Ordering::SeqCst);
        let r = std::panic::catch_unwind(|| {
            let o = obj_at(this, OFF_PAGES);
            match write_job(o, options, package_target) {
                Ok(()) => {
                    plog("MakeDocument done");
                    S_OK
                }
                Err(e) => {
                    plog(&format!("MakeDocument failed: {e}"));
                    say("The print job could not be prepared.");
                    E_FAIL
                }
            }
        });
        r.unwrap_or(E_FAIL)
    }

    // ---------------------------------------------------------------- drawing

    /// Bilinear scale of a bottom-up BGRA page into a top-down buffer of the wanted pixel size.
    fn scaled_topdown(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
        let mut out = vec![0u8; (dw as usize) * (dh as usize) * 4];
        if sw == 0 || sh == 0 || dw == 0 || dh == 0 || src.len() < (sw as usize) * (sh as usize) * 4 {
            return out;
        }
        let (swf, shf) = (sw as f32, sh as f32);
        let stride = sw as usize * 4;
        for dy in 0..dh as usize {
            let sy = (((dy as f32 + 0.5) * shf / dh as f32) - 0.5).clamp(0.0, shf - 1.0);
            let y0 = sy.floor() as u32;
            let y1 = (y0 + 1).min(sh - 1);
            let fy = sy - y0 as f32;
            // the source is bottom-up, so row 0 of the image is the last row of the buffer
            let r0 = (sh - 1 - y0) as usize * stride;
            let r1 = (sh - 1 - y1) as usize * stride;
            for dx in 0..dw as usize {
                let sx = (((dx as f32 + 0.5) * swf / dw as f32) - 0.5).clamp(0.0, swf - 1.0);
                let x0 = sx.floor() as u32 as usize;
                let x1 = (x0 + 1).min(sw as usize - 1);
                let fx = sx - x0 as f32;
                let (i00, i01) = (r0 + x0 * 4, r0 + x1 * 4);
                let (i10, i11) = (r1 + x0 * 4, r1 + x1 * 4);
                let o = (dy * dw as usize + dx) * 4;
                for c in 0..4 {
                    let a = src[i00 + c] as f32 * (1.0 - fx) + src[i01 + c] as f32 * fx;
                    let b = src[i10 + c] as f32 * (1.0 - fx) + src[i11 + c] as f32 * fx;
                    out[o + c] = (a * (1.0 - fy) + b * fy).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        out
    }

    /// The page as pixels, rendered at whatever resolution gives about `want_w` pixels across.
    fn page_pixels(pdf: &PdfDocument<'static>, page: usize, want_w: u32, cap: u32) -> Option<(u32, u32, Vec<u8>)> {
        let w_pt = {
            let p = pdf.pages().get(page as i32).ok()?;
            p.width().value.max(1.0)
        };
        let want = want_w.clamp(16, cap);
        let dpi = ((want as f32 * 72.0 / w_pt).round() as u32).clamp(24, 1200);
        render_page_bgra(pdf, page, dpi)
    }

    fn gpu_of(o: &Obj) -> WResult<ID3D11Device> {
        let mut g = o.state.gpu.lock().map_err(|_| windows::core::Error::from(E_FAIL))?;
        if g.is_none() {
            let mut dev: Option<ID3D11Device> = None;
            let mut ctx: Option<ID3D11DeviceContext> = None;
            let mut r = unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )
            };
            if r.is_err() {
                dev = None;
                ctx = None;
                r = unsafe {
                    D3D11CreateDevice(
                        None,
                        D3D_DRIVER_TYPE_WARP,
                        Default::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut dev),
                        None,
                        Some(&mut ctx),
                    )
                };
            }
            r?;
            let dev = dev.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            let ctx = ctx.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            *g = Some(Gpu { dev, ctx });
        }
        Ok(g.as_ref().unwrap().dev.clone())
    }

    /// The device and its immediate context: the context uploads the page into the preview surface.
    fn gpu_both(o: &Obj) -> WResult<(ID3D11Device, ID3D11DeviceContext)> {
        let dev = gpu_of(o)?;
        let g = o.state.gpu.lock().map_err(|_| windows::core::Error::from(E_FAIL))?;
        let ctx = g.as_ref().ok_or_else(|| windows::core::Error::from(E_FAIL))?.ctx.clone();
        Ok((dev, ctx))
    }

    /// The dialog only shows the settings the app declares. These are the names Microsoft's printing
    /// sample uses: the copies box, the page range control, media size, orientation and print quality.
    unsafe fn show_options(task: &PrintTask) {
        let opts: PrintTaskOptions = match task.Options() {
            Ok(o) => o,
            Err(e) => {
                plog(&format!("print options unavailable: {e}"));
                return;
            }
        };
        if let Ok(list) = opts.DisplayedOptions() {
            let mut have: Vec<String> = Vec::new();
            for i in 0..list.Size().unwrap_or(0) {
                if let Ok(s) = list.GetAt(i) {
                    have.push(s.to_string_lossy());
                }
            }
            plog(&format!("shown options before: {have:?}"));
            let wanted = [
                ("copies", StandardPrintTaskOptions::Copies()),
                ("custom page ranges", StandardPrintTaskOptions::CustomPageRanges()),
                ("media size", StandardPrintTaskOptions::MediaSize()),
                ("orientation", StandardPrintTaskOptions::Orientation()),
                ("print quality", StandardPrintTaskOptions::PrintQuality()),
            ];
            for (label, name) in wanted {
                match name {
                    Ok(name) => {
                        if have.iter().any(|h| *h == name.to_string_lossy()) {
                            plog(&format!("shown option already there: {label}"));
                        } else {
                            match list.Append(&name) {
                                Ok(()) => plog(&format!("shown option added: {label}")),
                                Err(e) => plog(&format!("shown option {label} failed: {e}")),
                            }
                        }
                    }
                    Err(e) => plog(&format!("option name {label} unavailable: {e}")),
                }
            }
        } else {
            plog("DisplayedOptions unavailable");
        }
        match opts.PageRangeOptions() {
            Ok(range) => {
                let all = range.SetAllowAllPages(true).is_ok();
                let cur = range.SetAllowCurrentPage(true).is_ok();
                let custom = range.SetAllowCustomSetOfPages(true).is_ok();
                plog(&format!("page range flags: all {all} current {cur} custom {custom}"));
            }
            Err(e) => plog(&format!("PageRangeOptions unavailable: {e}")),
        }
        plog(&format!("copies now {}", opts.NumberOfCopies().unwrap_or(0)));
    }

    /// The pages to print, read from the options MakeDocument receives: the user can change the
    /// selection after the preview, so nothing kept from Paginate counts. An empty range list means
    /// all pages, exactly as the printing sample reads it.
    unsafe fn chosen_pages(opts: &PrintTaskOptions, total: usize) -> Vec<usize> {
        let mut out: Vec<usize> = Vec::new();
        match opts.CustomPageRanges() {
            Ok(ranges) => {
                let n = ranges.Size().unwrap_or(0);
                let mut shown = String::new();
                for i in 0..n {
                    if let Ok(r) = ranges.GetAt(i) {
                        let a = r.FirstPageNumber().unwrap_or(0);
                        let b = r.LastPageNumber().unwrap_or(0);
                        shown.push_str(&format!(" {a}-{b}"));
                        let mut p = a.max(1);
                        while p <= b.min(total as i32) {
                            out.push((p - 1) as usize);
                            p += 1;
                        }
                    }
                }
                plog(&format!("selected ranges:{shown}"));
                if n > 0 && out.is_empty() {
                    plog("the selection holds no page of this document: printing all pages instead");
                }
            }
            Err(e) => plog(&format!("CustomPageRanges failed: {e}")),
        }
        if out.is_empty() {
            out = (0..total).collect();
        }
        out
    }

    /// One page of the preview: our pixels become a DXGI surface, and the dialog draws it.
    unsafe fn draw_preview_page(this: *mut core::ffi::c_void, job_page: u32, width: f32, height: f32) -> WResult<()> {
        let o = obj_at(this, OFF_PREV);
        let preview = {
            let g = o.state.preview.lock().map_err(|_| windows::core::Error::from(E_FAIL))?;
            g.clone().ok_or_else(|| windows::core::Error::from(E_FAIL))?
        };
        // The dialog works in dips and the preview surface has to match the dpi handed to DrawPage:
        // physical pixels = dip * dpi / 96. Use the window's screen dpi, as the d2d printing sample does.
        let dpi = if o.state.dpi >= 72.0 { o.state.dpi } else { 96.0 };
        let (mut w_dip, mut h_dip) = (width, height);
        if let Ok(g) = o.state.desc.lock() {
            if let Some(d) = g.as_ref() {
                if d.PageSize.Width > 1.0 && d.PageSize.Height > 1.0 {
                    // keep the page's own proportions, fitted inside the area the dialog offers
                    let s = (width / d.PageSize.Width).min(height / d.PageSize.Height);
                    w_dip = d.PageSize.Width * s;
                    h_dip = d.PageSize.Height * s;
                }
            }
        }
        let dw = ((w_dip * dpi / 96.0).round() as u32).clamp(16, 4000);
        let dh = ((h_dip * dpi / 96.0).round() as u32).clamp(16, 4000);
        // Job page numbers are 1 based. JOB_PAGE_APPLICATION_DEFINED means "whatever page the app
        // decides", which after Paginate is the first one; the sample maps it to 1 exactly like this,
        // and it has to happen before anything is validated or clamped.
        let total = o.state.total.max(1) as u32;
        let mut job = job_page;
        if job == u32::MAX {
            job = 1;
        }
        let job = job.clamp(1, total);
        let page = (job - 1) as usize;
        let pdf = &*o.state.pdf;
        let (sw, sh, px) = page_pixels(pdf, page, dw, MAX_PAGE_PX).ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        let img = scaled_topdown(&px, sw, sh, dw, dh);
        let (dev, ctx) = gpu_both(o)?;
        // DrawPage takes a surface it renders itself: a plain shader resource is not enough, the
        // texture has to be a render target as well, and such a texture is created without data.
        let bind = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: dw,
            Height: dh,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        plog(&format!(
            "surface {}x{} fmt {} samples {} bind 0x{:x} dip {:.1}x{:.1} dpi {:.1}",
            dw, dh, DXGI_FORMAT_B8G8R8A8_UNORM.0, desc.SampleDesc.Count, bind, w_dip, h_dip, dpi
        ));
        let mut tex: Option<ID3D11Texture2D> = None;
        if let Err(e) = dev.CreateTexture2D(&desc, None, Some(&mut tex)) {
            plog(&format!("CreateTexture2D failed 0x{:08X}", e.code().0 as u32));
            return Err(e);
        }
        let tex = tex.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        let res: ID3D11Resource = tex.cast()?;
        ctx.UpdateSubresource(&res, 0, None, img.as_ptr() as *const core::ffi::c_void, dw * 4, 0);
        let surface: IDXGISurface = tex.cast()?;
        plog(&format!("DrawPage {} of {} at {:.1} dpi", job, total, dpi));
        let hr = preview.DrawPage(job, &surface, dpi, dpi);
        match &hr {
            Ok(()) => plog("DrawPage ok"),
            Err(e) => plog(&format!("DrawPage failed 0x{:08X}", e.code().0 as u32)),
        }
        hr
    }

    /// The real job: every page is written by a D2D print control as XPS into the package target.
    unsafe fn write_job(o: &Obj, options: *mut core::ffi::c_void, package_target: *mut core::ffi::c_void) -> WResult<()> {
        let opts = clone_unknown(options).ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        let target = clone_unknown(package_target).ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        let target: IPrintDocumentPackageTarget = target.cast()?;
        let core_opts: IPrintTaskOptionsCore = opts.cast()?;
        let full_opts: PrintTaskOptions = opts.cast()?;

        let dev = gpu_of(o)?;
        let dxgi: IDXGIDevice = dev.cast()?;
        let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None)?;
        let d2d: ID2D1Device = factory.CreateDevice(&dxgi)?;
        let ctx: ID2D1DeviceContext = d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory2, None, CLSCTX_INPROC_SERVER)?;
        let props = D2D1_PRINT_CONTROL_PROPERTIES {
            fontSubset: D2D1_PRINT_FONT_SUBSET_MODE_DEFAULT,
            rasterDPI: 300.0,
            colorSpace: D2D1_COLOR_SPACE_SRGB,
        };
        let control: ID2D1PrintControl = d2d.CreatePrintControl(&wic, &target, Some(&props))?;

        let pdf = &*o.state.pdf;
        let total = o.state.total;
        let pages = chosen_pages(&full_opts, total);
        // The copies box is a standard option: the print ticket carries it and the print stack makes
        // the copies. Repeating the pages here would multiply them again.
        let copies = full_opts.NumberOfCopies().unwrap_or(1).max(1);
        plog(&format!(
            "printing {} of {} page(s), {copies} copy(ies), order {:?}",
            pages.len(),
            total,
            pages.iter().map(|p| p + 1).take(40).collect::<Vec<usize>>()
        ));
        for page in pages.iter().copied() {
            let desc: PrintPageDescription = match core_opts.GetPageDescription(page as u32) {
                Ok(d) => d,
                Err(_) => PrintPageDescription {
                    PageSize: windows::Foundation::Size { Width: 793.7, Height: 1122.5 },
                    ImageableRect: windows::Foundation::Rect { X: 0.0, Y: 0.0, Width: 793.7, Height: 1122.5 },
                    DpiX: 600,
                    DpiY: 600,
                },
            };
            let pw = desc.PageSize.Width.max(1.0);
            let ph = desc.PageSize.Height.max(1.0);
            // The page keeps its own shape and is centred on the sheet: an A4 page on Letter paper, or a landscape
            // page on portrait paper, must not be stretched to the paper (that squeezed the text and the marks).
            let (pgw, pgh) = pdf
                .pages()
                .get(page as i32)
                .map(|p| (p.width().value.max(1.0), p.height().value.max(1.0)))
                .unwrap_or((pw, ph));
            let fit = (pw / pgw).min(ph / pgh);
            let (iw, ih) = (pgw * fit, pgh * fit);
            let (ox, oy) = ((pw - iw) / 2.0, (ph - ih) / 2.0);
            let mut want_w = ((pw * desc.DpiX.max(96) as f32) / 96.0).round() as u32;
            // A very long document is rendered a little smaller per page: the paper still gets a
            // sharp page, and a 700 page job does not spend minutes producing it.
            if pages.len() > 150 {
                want_w = want_w.min(1000);
            }
            let (sw, sh, px) = page_pixels(pdf, page, want_w, MAX_PRINT_PX).ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            let dw = want_w.clamp(16, MAX_PRINT_PX);
            let dh = (((dw as f32) * ih / iw).round() as u32).max(16);
            let img = scaled_topdown(&px, sw, sh, dw, dh);
            let bmp_props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.0 * dw as f32 / iw,
                dpiY: 96.0 * dh as f32 / ih,
                bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                colorContext: core::mem::ManuallyDrop::new(None),
            };
            let bmp: ID2D1Bitmap1 = ctx.CreateBitmap(
                D2D_SIZE_U { width: dw, height: dh },
                Some(img.as_ptr() as *const core::ffi::c_void),
                dw * 4,
                &bmp_props,
            )?;
            let list: ID2D1CommandList = ctx.CreateCommandList()?;
            let list_img: ID2D1Image = list.cast()?;
            ctx.SetTarget(&list_img);
            ctx.BeginDraw();
            let rect = D2D_RECT_F { left: ox, top: oy, right: ox + iw, bottom: oy + ih };
            ctx.DrawBitmap(&bmp, Some(&rect), 1.0, D2D1_INTERPOLATION_MODE_LINEAR, None, None);
            let _ = ctx.EndDraw(None, None);
            ctx.SetTarget(None::<&ID2D1Image>);
            list.Close()?;
            control.AddPage(
                &list,
                D2D_SIZE_F { width: pw, height: ph },
                None::<&windows::Win32::System::Com::IStream>,
                None,
                None,
            )?;
        }
        control.Close()?;
        Ok(())
    }

    // ---------------------------------------------------------------- starting it

    // 0 idle, 1 starting, 2 the dialog is using us, 3 it never came, 4 finished
    const ST_IDLE: u8 = 0;
    const ST_START: u8 = 1;
    const ST_ALIVE: u8 = 2;
    const ST_FAIL: u8 = 3;
    const ST_DONE: u8 = 4;
    static STATE: AtomicU8 = AtomicU8::new(ST_IDLE);
    static FINISHED: AtomicBool = AtomicBool::new(false);
    static SAID_OPEN: AtomicBool = AtomicBool::new(false);
    static SAID_PREVIEW: AtomicBool = AtomicBool::new(false);
    // Set when the dialog itself has closed: from then on a job that never hears from the print stack
    // is over too, so the next print is not blocked behind it.
    static DIALOG_DONE: AtomicBool = AtomicBool::new(false);
    static DIALOG_DONE_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    static FALLBACK_TAKEN: AtomicBool = AtomicBool::new(false);

    /// Everything the modern path does happens on one thread of its own, and that thread is a single
    /// threaded apartment that pumps messages. The print dialog is created and driven from the thread
    /// that asks for it, and that thread must be free to pump; calling any of this from the window's
    /// own thread is what froze the app. The app's thread only starts this one and never waits.
    pub fn modern_dialog(
        pdf: &PdfDocument<'static>,
        hwnd: isize,
        total: usize,
        _dpi: u32,
    ) -> Result<(), String> {
        if hwnd == 0 {
            return Err("The window is not ready for printing.".to_string());
        }
        if is_busy() {
            return Err("A print job is already open.".to_string());
        }
        let job = Job { pdf: pdf as *const PdfDocument<'static> as usize, hwnd, total };
        STATE.store(ST_START, Ordering::SeqCst);
        ALIVE.store(false, Ordering::SeqCst);
        FINISHED.store(false, Ordering::SeqCst);
        SAID_OPEN.store(false, Ordering::SeqCst);
        SAID_PREVIEW.store(false, Ordering::SeqCst);
        DIALOG_DONE.store(false, Ordering::SeqCst);
        if let Ok(mut g) = DIALOG_DONE_AT.lock() {
            *g = None;
        }
        FALLBACK_TAKEN.store(false, Ordering::SeqCst);
        if let Ok(mut g) = STARTED.lock() {
            *g = Some(std::time::Instant::now());
        }
        plog_reset();
        let n = ATTEMPT.fetch_add(1, Ordering::SeqCst) + 1;
        plog(&format!("=== print requested #{n}"));
        if let Err(e) = submit(job) {
            STATE.store(ST_IDLE, Ordering::SeqCst);
            return Err(e);
        }
        Ok(())
    }

    #[derive(Clone, Copy)]
    struct Job {
        pdf: usize,
        hwnd: isize,
        total: usize,
    }

    static QUEUE: OnceLock<Mutex<Option<std::sync::mpsc::Sender<Job>>>> = OnceLock::new();
    static ATTEMPT: AtomicU32 = AtomicU32::new(0);

    fn queue() -> &'static Mutex<Option<std::sync::mpsc::Sender<Job>>> {
        QUEUE.get_or_init(|| Mutex::new(None))
    }

    /// Hands one print job to the print thread, making that thread the first time and keeping it for
    /// the whole session. The print manager for a window belongs to the apartment that first asked
    /// for it, so a fresh apartment per print handed the second job a manager from a dead one: that
    /// is why a second print needed a restart.
    fn submit(job: Job) -> Result<(), String> {
        let mut g = queue().lock().map_err(|_| "The print queue is not available.".to_string())?;
        if let Some(tx) = g.as_ref() {
            if tx.send(job).is_ok() {
                plog("job handed to the print thread");
                return Ok(());
            }
            plog("the print thread was gone, starting a new one");
        }
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("ypdf-print".to_string())
            .spawn(move || {
                let _ = std::panic::catch_unwind(|| unsafe { pump_loop(rx) });
                plog("print thread exit");
            })
            .map_err(|e| format!("The print thread could not be started ({e})."))?;
        tx.send(job).map_err(|_| "The print thread could not take the job.".to_string())?;
        *g = Some(tx);
        plog("print thread started, job handed over");
        Ok(())
    }

    /// The session's print apartment: one thread, its own message pump, one job at a time. It lives
    /// as long as the app, so every job meets the same apartment and the same manager.
    unsafe fn pump_loop(rx: std::sync::mpsc::Receiver<Job>) {
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
        use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE};

        struct CoGuard(bool);
        impl Drop for CoGuard {
            fn drop(&mut self) {
                if self.0 {
                    unsafe { CoUninitialize() };
                }
            }
        }
        let co = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        plog(&format!("print thread CoInitializeEx: {co:?}"));
        if co.is_err() {
            fail("the print thread could not enter a single threaded apartment");
            return;
        }
        let _co = CoGuard(true);
        loop {
            // Between jobs the apartment still has to deliver its messages: the print stack holds
            // the objects of the last job until it lets go of them.
            let job = loop {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                match rx.recv_timeout(std::time::Duration::from_millis(10)) {
                    Ok(j) => break Some(j),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break None,
                }
            };
            let Some(job) = job else { break };
            plog("--- print job start");
            let _ = std::panic::catch_unwind(|| one_job(job));
            // Everything this job created is let go here, on the thread that made it, so the next
            // job starts from nothing and the finished job cannot answer a call any more.
            drop_kept();
            if let Ok(mut g) = STARTED.lock() {
                *g = None;
            }
            STATE.store(ST_DONE, Ordering::SeqCst);
            plog("--- print job end");
        }
        plog("print thread exit");
    }

    fn fail(why: &str) {
        plog(why);
        STATE.store(ST_FAIL, Ordering::SeqCst);
    }

    /// One print job: the dialog for one request, run on the session's print thread.
    unsafe fn one_job(job: Job) {
        use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE};

        let interop: IPrintManagerInterop = match factory::<PrintManager, IPrintManagerInterop>() {
            Ok(i) => i,
            Err(e) => {
                fail(&format!("activation factory failed: {e}"));
                return;
            }
        };
        plog("activation factory ok");
        let hw = HWND(job.hwnd as *mut core::ffi::c_void);
        let dpi = {
            let d = GetDpiForWindow(hw);
            if d >= 72 { d as f32 } else { 96.0 }
        };
        plog(&format!("window dpi {dpi}"));
        let manager: PrintManager = match interop.GetForWindow(hw) {
            Ok(m) => m,
            Err(e) => {
                fail(&format!("GetForWindow failed: {e}"));
                return;
            }
        };
        plog("GetForWindow ok");

        let pdf: &PdfDocument<'static> = &*(job.pdf as *const PdfDocument<'static>);
        let raw = Box::into_raw(Obj::new(pdf, job.total, dpi));
        let doc_source: IPrintDocumentSource = IPrintDocumentSource::from_raw(field_addr(&*raw, 0));
        let doc_ptr = Ptr(doc_source.as_raw() as usize);
        keep(&doc_source);

        let handler = TypedEventHandler::<PrintManager, PrintTaskRequestedEventArgs>::new(move |_sender, args| {
            let Some(args) = args.as_ref() else { return Ok(()) };
            plog("PrintTaskRequested event");
            let request = args.Request()?;
            let handler_src = PrintTaskSourceRequestedHandler::new(move |a| {
                let Some(a) = a.as_ref() else { return Ok(()) };
                let src: IPrintDocumentSource = iface(doc_ptr);
                a.SetSource(&src)?;
                plog("source handed over");
                Ok(())
            });
            let task: PrintTask = request.CreatePrintTask(&HSTRING::from("ypdf"), &handler_src)?;
            keep(&handler_src);
            let _ = task.SetIsPreviewEnabled(true);
            show_options(&task);
            let done_handler = TypedEventHandler::<PrintTask, PrintTaskCompletedEventArgs>::new(|_t, e| {
                let done = e.as_ref().and_then(|e| e.Completion().ok());
                match done {
                    Some(PrintTaskCompletion::Submitted) => say("Sent to the printer"),
                    Some(PrintTaskCompletion::Canceled) => {}
                    Some(PrintTaskCompletion::Abandoned) => say("The print job was abandoned."),
                    Some(_) => say("The print job failed."),
                    None => {}
                }
                plog(&format!("print task completed: {done:?}"));
                FINISHED.store(true, Ordering::SeqCst);
                Ok(())
            });
            let _ = task.Completed(&done_handler);
            keep(&task);
            Ok(())
        });

        // The handler is taken off the manager again when this job ends, on every path: a manager
        // that keeps the last job's handler would answer the next job with a source object that is
        // already gone.
        struct Unsub<'a>(&'a PrintManager, i64);
        impl Drop for Unsub<'_> {
            fn drop(&mut self) {
                let _ = self.0.RemovePrintTaskRequested(self.1);
            }
        }
        let cookie = match manager.PrintTaskRequested(&handler) {
            Ok(c) => c,
            Err(e) => {
                fail(&format!("PrintTaskRequested failed: {e}"));
                return;
            }
        };
        let _unsub = Unsub(&manager, cookie);
        keep(&handler);
        plog("PrintTaskRequested ok");

        let op: IAsyncOperation<bool> = match interop.ShowPrintUIForWindowAsync(hw) {
            Ok(o) => o,
            Err(e) => {
                fail(&format!("ShowPrintUIForWindowAsync failed: {e}"));
                drop_kept();
                return;
            }
        };
        plog("ShowPrintUIForWindowAsync returned");

        let op_done = windows_future::AsyncOperationCompletedHandler::<bool>::new(|o, _st| {
            if let Some(o) = o.as_ref() {
                if o.GetResults().is_err() {
                    say("The print dialog could not be opened.");
                    FINISHED.store(true, Ordering::SeqCst);
                }
            }
            DIALOG_DONE.store(true, Ordering::SeqCst);
            if let Ok(mut g) = DIALOG_DONE_AT.lock() {
                *g = Some(std::time::Instant::now());
            }
            plog("print dialog closed");
            Ok(())
        });
        let _ = op.SetCompleted(&op_done);

        keep(&manager);
        keep(&op);
        keep(&handler);
        keep(&op_done);

        // Pump until the print stack is done with us. Nothing here waits on an operation: the
        // messages are what deliver the print stack's calls to this apartment.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(900);
        let mut msg = MSG::default();
        loop {
            if FINISHED.load(Ordering::SeqCst) {
                break;
            }
            if std::time::Instant::now() > deadline {
                plog("pump: deadline reached");
                break;
            }
            // The dialog has closed and the print stack has said nothing since: the job is over. A
            // job left hanging would keep the next print out until the deadline above.
            if DIALOG_DONE.load(Ordering::SeqCst) {
                let closed = DIALOG_DONE_AT.lock().ok().and_then(|g| *g);
                if let Some(t) = closed {
                    if t.elapsed() > std::time::Duration::from_secs(20) {
                        plog("pump: the dialog closed and the job went quiet");
                        break;
                    }
                }
            }
            if FALLBACK_TAKEN.load(Ordering::SeqCst) && !ALIVE.load(Ordering::SeqCst) {
                plog("pump: the older dialog took over");
                break;
            }
            let mut pumped = 0;
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
                pumped += 1;
                if pumped > 64 {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        plog("pump exit");
    }

    // keep the `Printed` import used on every build of this module
    #[allow(dead_code)]
    fn _unused(_p: Printed) {}
}
