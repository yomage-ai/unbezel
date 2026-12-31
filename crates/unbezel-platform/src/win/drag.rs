//! Native, copy-only Shell drag source. Existing files use `CF_HDROP`. A remote
//! card advertises its tree up front, but only renders file contents on drop.
//! Keep the OLE apartment alive for the entire transfer, off the CPUI thread.
// The Windows COM implementation macro generates inline conversions and raw vtable pointers.
#![allow(clippy::inline_always, clippy::ref_as_ptr)]

use std::{
    mem::{ManuallyDrop, size_of, size_of_val},
    os::windows::ffi::OsStrExt,
    path::PathBuf,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{PlatformError, PrepareDroppedFile};
use windows::Win32::{
    Foundation::{
        DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC, E_FAIL,
        E_NOTIMPL, E_POINTER, GlobalFree, OLE_E_ADVISENOTSUPPORTED, S_OK,
    },
    Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL},
    System::{
        Com::{
            DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject, IDataObject_Impl,
            IEnumFORMATETC, IEnumSTATDATA, STGM_SHARE_DENY_WRITE, STGMEDIUM, STGMEDIUM_0,
            TYMED_HGLOBAL, TYMED_ISTREAM,
        },
        DataExchange::RegisterClipboardFormatW,
        Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock},
        Ole::{
            CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DoDragDrop, IDropSource, IDropSource_Impl,
            OleInitialize, OleUninitialize,
        },
        SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS},
    },
    UI::Shell::{
        CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, DROPFILES, FD_ATTRIBUTES, FD_PROGRESSUI,
        FILEDESCRIPTORW, SHCreateStdEnumFmtEtc, SHCreateStreamOnFileW,
    },
};
use windows_core::{BOOL, HRESULT, PCWSTR, Ref, Result as WinResult, implement};
use windows_sys::Win32::{
    Foundation::POINT,
    System::Threading::{AttachThreadInput, GetCurrentThreadId},
    UI::{
        Input::KeyboardAndMouse::{GetCapture, ReleaseCapture},
        WindowsAndMessaging::{
            GetCursorPos, GetWindowThreadProcessId, PostMessageW, WM_LBUTTONUP, WindowFromPoint,
        },
    },
};

static ACTIVE: AtomicBool = AtomicBool::new(false);

pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

// An external OLE drag exposes its data object only to a registered target.
// Briefly probe the cursor on a private STA. Never accept a move or a drop.
use windows::Win32::{
    Foundation::POINTL,
    System::Ole::{
        DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl, RegisterDragDrop, ReleaseStgMedium,
        RevokeDragDrop,
    },
};

#[implement(IDropTarget)]
struct Probe(std::sync::mpsc::SyncSender<Vec<PathBuf>>);

impl IDropTarget_Impl for Probe_Impl {
    fn DragEnter(
        &self,
        data: Ref<'_, IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> WinResult<()> {
        // SAFETY: OLE supplies an effect pointer valid throughout DragEnter.
        unsafe { *effect = DROPEFFECT_NONE };
        let _ = self
            .0
            .try_send(data.as_ref().map_or_else(Vec::new, read_hdrop));
        Ok(())
    }

    fn DragOver(
        &self,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> WinResult<()> {
        // SAFETY: valid in/out parameter supplied by OLE.
        unsafe { *effect = DROPEFFECT_NONE };
        Ok(())
    }

    fn DragLeave(&self) -> WinResult<()> {
        Ok(())
    }

    fn Drop(
        &self,
        _: Ref<'_, IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> WinResult<()> {
        self.DragOver(keys, pt, effect)
    }
}

fn read_hdrop(object: &IDataObject) -> Vec<PathBuf> {
    let fmt = FORMATETC {
        cfFormat: CF_HDROP.0,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    };
    // SAFETY: the medium owns the HDROP for the duration of the bounded read.
    unsafe {
        let Ok(mut medium) = object.GetData(&raw const fmt) else {
            return Vec::new();
        };
        let result = if medium.tymed == fmt.tymed {
            super::hdrop_paths(medium.u.hGlobal.0)
        } else {
            Vec::new()
        };
        ReleaseStgMedium(&raw mut medium);
        result
    }
}

pub(crate) fn read_drag() -> Vec<PathBuf> {
    use std::time::{Duration, Instant};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, LWA_ALPHA, MSG, PM_REMOVE, PeekMessageW,
        SW_SHOWNOACTIVATE, SetLayeredWindowAttributes, ShowWindow, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let _ = std::thread::Builder::new()
        .name("unbezel-ole-probe".into())
        .spawn(move || {
            // SAFETY: all window, COM and message operations belong to this private STA.
            unsafe {
                let mut pt = POINT { x: 0, y: 0 };
                if GetCursorPos(&raw mut pt) == 0 || OleInitialize(None).is_err() {
                    return;
                }
                let hwnd = CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    windows_core::w!("STATIC").0,
                    ptr::null(),
                    WS_POPUP,
                    pt.x - 12,
                    pt.y - 12,
                    25,
                    25,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null(),
                );
                if !hwnd.is_null() {
                    let window = windows::Win32::Foundation::HWND(hwnd);
                    let target: IDropTarget = Probe(tx).into();
                    if RegisterDragDrop(window, &target).is_ok() {
                        SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA);
                        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        let start = Instant::now();
                        let mut msg: MSG = std::mem::zeroed();
                        while !stopped.load(Ordering::Acquire)
                            && start.elapsed() < Duration::from_millis(120)
                        {
                            if PeekMessageW(&raw mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                                DispatchMessageW(&raw const msg);
                            } else {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                        }
                        let _ = RevokeDragDrop(window);
                    }
                    DestroyWindow(hwnd);
                }
                OleUninitialize();
            }
        });
    let paths = rx
        .recv_timeout(Duration::from_millis(140))
        .unwrap_or_default();
    stop.store(true, Ordering::Release);
    paths
}

enum Files {
    Local(Vec<u16>),
    Virtual {
        descriptors: Vec<FILEDESCRIPTORW>,
        entries: Vec<(PathBuf, bool)>,
        prepare: PrepareDroppedFile,
    },
}

pub(crate) fn start_local(paths: &[PathBuf]) -> Result<(), PlatformError> {
    let mut names = Vec::new();
    for path in paths {
        let path = std::path::absolute(path).map_err(|e| PlatformError::Os(e.to_string()))?;
        names.extend(path.as_os_str().encode_wide());
        names.push(0);
    }
    if names.is_empty() {
        return Err(PlatformError::Os("没有可拖出的文件".into()));
    }
    names.push(0);
    start(Files::Local(names), None)
}

pub(crate) fn start_promised(
    entries: &[(PathBuf, bool)],
    prepare: &PrepareDroppedFile,
) -> Result<(), PlatformError> {
    start(virtual_files(entries, prepare)?, None)
}

fn virtual_files(
    entries: &[(PathBuf, bool)],
    prepare: &PrepareDroppedFile,
) -> Result<Files, PlatformError> {
    let mut descriptors = Vec::with_capacity(entries.len());
    for (path, directory) in entries {
        let name: Vec<_> = path.as_os_str().encode_wide().collect();
        let mut descriptor = FILEDESCRIPTORW {
            dwFlags: (FD_ATTRIBUTES.0 | FD_PROGRESSUI.0) as u32,
            dwFileAttributes: if *directory {
                FILE_ATTRIBUTE_DIRECTORY
            } else {
                FILE_ATTRIBUTE_NORMAL
            }
            .0,
            ..Default::default()
        };
        if name.is_empty()
            || name.len() >= 260
            || path.is_absolute()
            || path
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
            || path.to_string_lossy().contains([':', '\0'])
        {
            return Err(PlatformError::Os(
                "文件名过长或不适用于 Windows，请点击下载".into(),
            ));
        }
        // FILEDESCRIPTORW is packed. Copy through a local, aligned array.
        let mut filename = [0u16; 260];
        filename[..name.len()].copy_from_slice(&name);
        descriptor.cFileName = filename;
        descriptors.push(descriptor);
    }
    Ok(Files::Virtual {
        descriptors,
        entries: entries.to_vec(),
        prepare: prepare.clone(),
    })
}

pub(crate) fn start_peer_drag(
    entries: &[(PathBuf, bool)],
    prepare: &PrepareDroppedFile,
    control: crate::DragControl,
    local_mouse: bool,
) -> Result<(), PlatformError> {
    start(
        virtual_files(entries, prepare)?,
        Some((control, local_mouse)),
    )
}

// A network drop has no physical WM_LBUTTONUP. Wake the OLE tracking
// loop at the cursor without injecting a click into the target application.
fn wake_tracking_loop(worker: u32, ctrl: &crate::DragControl, local: bool, done: &AtomicBool) {
    use windows_sys::Win32::{
        Graphics::Gdi::ScreenToClient,
        UI::WindowsAndMessaging::{GUITHREADINFO, GetGUIThreadInfo, WM_MOUSEMOVE},
    };
    let started = std::time::Instant::now();
    while !done.load(Ordering::Acquire) {
        std::thread::sleep(std::time::Duration::from_millis(12));
        if started.elapsed().as_secs() > 120 {
            ctrl.cancel();
        }
        if local && !ctrl.cancelled() {
            continue;
        }
        // SAFETY: the initialized buffers live through each Win32 call. Only
        // post to this STA's capture window while DoDragDrop is on the stack.
        unsafe {
            let mut info: GUITHREADINFO = std::mem::zeroed();
            info.cbSize = size_of_val(&info) as u32;
            let mut point = POINT { x: 0, y: 0 };
            if GetGUIThreadInfo(worker, &raw mut info) != 0
                && !info.hwndCapture.is_null()
                && GetCursorPos(&raw mut point) != 0
                && ScreenToClient(info.hwndCapture, &raw mut point) != 0
                && !done.load(Ordering::Acquire)
            {
                let xy = (point.x & 0xffff) | (point.y << 16);
                PostMessageW(info.hwndCapture, WM_MOUSEMOVE, 0, xy as isize);
            }
        }
    }
}

fn start(files: Files, peer: Option<(crate::DragControl, bool)>) -> Result<(), PlatformError> {
    if ACTIVE.swap(true, Ordering::AcqRel) {
        return Err(PlatformError::Os("另一个拖放尚未结束".into()));
    }
    // SAFETY: GetCapture returns only a window owned by this UI thread. End
    // native capture now, then end the local press after OLE releases capture.
    let (ui_thread, origin) = unsafe {
        let origin = GetCapture();
        if !origin.is_null() {
            ReleaseCapture();
        }
        (GetCurrentThreadId(), origin as usize)
    };
    let (ready, started) = std::sync::mpsc::sync_channel(1);
    let spawn = std::thread::Builder::new()
        .name("unbezel-shell-drag".into())
        .spawn(move || {
            // SAFETY: the worker owns this STA. OLE creates its message queue. Share
            // input with the foreground window only during the drag, then detach.
            unsafe {
                if let Err(error) = OleInitialize(None) {
                    let _ = ready.send(Err(error.to_string()));
                } else {
                    if let Ok(data) = FileData::new(files) {
                        let source: IDropSource =
                            Source(data.released.clone(), peer.clone(), AtomicBool::new(false))
                                .into();
                        let object: IDataObject = data.into();
                        let _ = ready.send(Ok(()));
                        // The UI must be pumping messages before the queues are attached.
                        let worker = GetCurrentThreadId();
                        let attached =
                            peer.is_none() && AttachThreadInput(worker, ui_thread, 1) != 0;
                        let done = Arc::new(AtomicBool::new(false));
                        if let Some((ctrl, local)) = peer {
                            let finished = done.clone();
                            std::thread::spawn(move || {
                                wake_tracking_loop(worker, &ctrl, local, &finished);
                            });
                        }
                        let mut effect = DROPEFFECT::default();
                        let _ = DoDragDrop(&object, &source, DROPEFFECT_COPY, &raw mut effect);
                        done.store(true, Ordering::Release);
                        if attached {
                            AttachThreadInput(worker, ui_thread, 0);
                        }
                    } else {
                        let _ = ready.send(Err("无法注册文件拖放格式".into()));
                    }
                    OleUninitialize();
                }
                let hwnd = origin as windows_sys::Win32::Foundation::HWND;
                if !hwnd.is_null() && GetWindowThreadProcessId(hwnd, ptr::null_mut()) == ui_thread {
                    PostMessageW(hwnd, WM_LBUTTONUP, 0, 0);
                }
            }
            ACTIVE.store(false, Ordering::Release);
        });
    if let Err(error) = spawn {
        ACTIVE.store(false, Ordering::Release);
        return Err(PlatformError::Os(error.to_string()));
    }
    started
        .recv()
        .map_err(|e| PlatformError::Os(e.to_string()))?
        .map_err(PlatformError::Os)
}

#[implement(IDropSource)]
struct Source(
    Arc<AtomicBool>,
    Option<(crate::DragControl, bool)>,
    AtomicBool,
);

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        if let Some((control, local)) = &self.1 {
            if control.cancelled() {
                return DRAGDROP_S_CANCEL;
            }
            if !local && (!control.released() || !self.2.load(Ordering::Acquire)) {
                return S_OK;
            }
        }
        if self.1.as_ref().is_none_or(|(_, local)| *local) && keys.contains(MK_LBUTTON) {
            return S_OK;
        }
        // Returning a card to our own window must never publish it a second time.
        let mut point = POINT { x: 0, y: 0 };
        let mut pid = 0;
        // SAFETY: both out pointers refer to live locals, queried only on mouse-up.
        unsafe {
            if GetCursorPos(&raw mut point) != 0 {
                GetWindowThreadProcessId(WindowFromPoint(point), &raw mut pid);
            }
        }
        if pid == std::process::id() {
            return DRAGDROP_S_CANCEL;
        }
        if let Some((control, _)) = &self.1 {
            control.release();
        }
        self.0.store(true, Ordering::Release);
        DRAGDROP_S_DROP
    }

    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        self.2.store(true, Ordering::Release);
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

#[implement(IDataObject)]
struct FileData {
    files: Files,
    formats: Vec<FORMATETC>,
    released: Arc<AtomicBool>,
}

impl FileData {
    fn new(files: Files) -> WinResult<Self> {
        let format = |cf, medium, index| FORMATETC {
            cfFormat: cf,
            tymed: medium,
            dwAspect: DVASPECT_CONTENT.0,
            lindex: index,
            ..Default::default()
        };
        let formats = match &files {
            Files::Local(_) => vec![format(CF_HDROP.0, TYMED_HGLOBAL.0 as u32, -1)],
            Files::Virtual { .. } => {
                // SAFETY: these are static NUL-terminated Shell format names.
                let (group, contents) = unsafe {
                    (
                        RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW),
                        RegisterClipboardFormatW(CFSTR_FILECONTENTS),
                    )
                };
                if group == 0 || contents == 0 {
                    return Err(E_FAIL.into());
                }
                vec![
                    format(group as u16, TYMED_HGLOBAL.0 as u32, -1),
                    format(contents as u16, TYMED_ISTREAM.0 as u32, 0),
                ]
            }
        };
        Ok(Self {
            files,
            formats,
            released: Arc::new(AtomicBool::new(false)),
        })
    }

    fn supports(&self, request: &FORMATETC) -> bool {
        self.formats.iter().any(|f| {
            f.cfFormat == request.cfFormat
                && f.dwAspect == request.dwAspect
                && f.tymed & request.tymed != 0
        })
    }
}

// The receiver owns the HGLOBAL through ReleaseStgMedium. Only fixed-size,
// pointer-free Shell structs and UTF-16 names are written here.
fn global_data<H: Copy, T: Copy>(header: H, items: &[T]) -> WinResult<STGMEDIUM> {
    let size = size_of::<H>() + size_of_val(items);
    // SAFETY: the header and contiguous items fit exactly. The payload can be
    // unaligned after the header, so copy as bytes, never through typed refs.
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size)?;
        let bytes = GlobalLock(mem).cast::<u8>();
        if bytes.is_null() {
            let _ = GlobalFree(Some(mem));
            return Err(E_FAIL.into());
        }
        ptr::write_unaligned(bytes.cast::<H>(), header);
        ptr::copy_nonoverlapping(
            items.as_ptr().cast::<u8>(),
            bytes.add(size_of::<H>()),
            size_of_val(items),
        );
        let _ = GlobalUnlock(mem);
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: mem },
            ..Default::default()
        })
    }
}

impl IDataObject_Impl for FileData_Impl {
    fn GetData(&self, request: *const FORMATETC) -> WinResult<STGMEDIUM> {
        // SAFETY: COM passes a FORMATETC valid for this call.
        let request = unsafe { request.as_ref() }.ok_or(E_POINTER)?;
        if !self.supports(request) {
            return Err(DV_E_FORMATETC.into());
        }
        match &self.files {
            Files::Local(names) => global_data(
                DROPFILES {
                    pFiles: size_of::<DROPFILES>() as u32,
                    fWide: BOOL(1),
                    ..Default::default()
                },
                names,
            ),
            Files::Virtual { descriptors, .. } if request.cfFormat == self.formats[0].cfFormat => {
                global_data(descriptors.len() as u32, descriptors)
            }
            Files::Virtual {
                entries, prepare, ..
            } => {
                let Some((relative, false)) = entries.get(request.lindex as usize) else {
                    return Err(DV_E_FORMATETC.into());
                };
                if !self.released.load(Ordering::Acquire) {
                    return Err(E_FAIL.into());
                }
                let path = prepare(relative).map_err(|_| E_FAIL)?;
                let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
                // SAFETY: the path remains valid through the call. Ownership of
                // the read-only stream moves into the returned storage medium.
                let stream = unsafe {
                    SHCreateStreamOnFileW(PCWSTR(wide.as_ptr()), STGM_SHARE_DENY_WRITE.0)?
                };
                Ok(STGMEDIUM {
                    tymed: TYMED_ISTREAM.0 as u32,
                    u: STGMEDIUM_0 {
                        pstm: ManuallyDrop::new(Some(stream)),
                    },
                    ..Default::default()
                })
            }
        }
    }

    fn QueryGetData(&self, request: *const FORMATETC) -> HRESULT {
        // SAFETY: COM passes a FORMATETC valid for the duration of this query.
        if unsafe { request.as_ref() }.is_some_and(|f| self.supports(f)) {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn EnumFormatEtc(&self, direction: u32) -> WinResult<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        // SAFETY: the Shell enumerator copies the formats; none has a target device.
        unsafe { SHCreateStdEnumFmtEtc(&self.formats) }
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, _: *mut FORMATETC) -> HRESULT {
        E_NOTIMPL
    }
    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }
    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<'_, IAdviseSink>) -> WinResult<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> WinResult<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> WinResult<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// OLE requires the owner STA to dispatch messages for delayed `GetData` calls.
pub(crate) fn install_clipboard(
    entries: &[(PathBuf, bool)],
    prepare: &PrepareDroppedFile,
) -> Result<(), PlatformError> {
    // OleIsCurrentClipboard returns S_FALSE on ownership loss. The high-level
    // windows wrapper maps both S_OK and S_FALSE to Ok(()).
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn OleIsCurrentClipboard(object: *mut std::ffi::c_void) -> i32;
    }
    use windows::Win32::System::Ole::OleSetClipboard;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };
    let files = virtual_files(entries, prepare)?;
    let (ready, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("unbezel-file-clipboard".into())
        .spawn(move || {
            // SAFETY: all COM handles stay on this dedicated apartment until ownership changes.
            unsafe {
                if let Err(e) = OleInitialize(None) {
                    let _ = ready.send(Err(e.to_string()));
                    return;
                }
                let result = FileData::new(files).and_then(|data| {
                    data.released.store(true, Ordering::Release);
                    let object: IDataObject = data.into();
                    OleSetClipboard(&object)?;
                    let _ = ready.send(Ok(()));
                    let mut msg: MSG = std::mem::zeroed();
                    while OleIsCurrentClipboard(windows_core::Interface::as_raw(&object)) == 0 {
                        while PeekMessageW(&raw mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                            TranslateMessage(&raw const msg);
                            DispatchMessageW(&raw const msg);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    Ok(())
                });
                if let Err(e) = result {
                    let _ = ready.send(Err(e.to_string()));
                }
                OleUninitialize();
            }
        })
        .map_err(|e| PlatformError::Clipboard(e.to_string()))?;
    rx.recv()
        .map_err(|e| PlatformError::Clipboard(e.to_string()))?
        .map_err(PlatformError::Clipboard)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Ole::ReleaseStgMedium;

    #[test]
    fn peer_probe_reads_real_hdrop_and_rejects_non_file_data() {
        let path = std::env::current_exe().unwrap();
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.extend([0, 0]);
        let obj: IDataObject = FileData::new(Files::Local(wide)).unwrap().into();
        assert_eq!(read_hdrop(&obj), vec![path]);
        let prepare: PrepareDroppedFile = Arc::new(|_| panic!("must not fetch contents on hover"));
        let virtuals = virtual_files(&[(PathBuf::from("virtual.txt"), false)], &prepare).unwrap();
        let obj: IDataObject = FileData::new(virtuals).unwrap().into();
        assert!(read_hdrop(&obj).is_empty());
    }

    #[test]
    fn explorer_can_probe_names_but_cannot_fetch_contents_before_drop() {
        let requested = Arc::new(AtomicBool::new(false));
        let flag = requested.clone();
        let prepare: PrepareDroppedFile = Arc::new(move |path| {
            flag.store(true, Ordering::Release);
            assert_eq!(path, PathBuf::from("相册").join("图.png"));
            std::env::current_exe().map_err(|e| e.to_string())
        });
        let entries = [
            (PathBuf::from("相册"), true),
            (PathBuf::from("相册").join("图.png"), false),
        ];
        let data = FileData::new(virtual_files(&entries, &prepare).unwrap()).unwrap();
        let released = data.released.clone();
        let descriptor = data.formats[0];
        let mut contents = data.formats[1];
        let object: IDataObject = data.into();
        // SAFETY: all formats are valid for each call. Release each returned medium once.
        unsafe {
            let mut names = object.GetData(&raw const descriptor).unwrap();
            let mem = names.u.hGlobal;
            let header = GlobalLock(mem).cast::<u32>();
            assert!(!header.is_null());
            assert_eq!(header.read_unaligned(), 2);
            let _ = GlobalUnlock(mem);
            ReleaseStgMedium(&raw mut names);
            contents.lindex = 1;
            assert!(object.GetData(&raw const contents).is_err());
            assert!(!requested.load(Ordering::Acquire));
            released.store(true, Ordering::Release);
            for invalid in [-1, 0, 2] {
                contents.lindex = invalid;
                assert!(object.GetData(&raw const contents).is_err());
            }
            assert!(!requested.load(Ordering::Acquire));
            contents.lindex = 1;
            let mut file = object.GetData(&raw const contents).unwrap();
            assert_eq!(file.tymed, TYMED_ISTREAM.0 as u32);
            ReleaseStgMedium(&raw mut file);
            assert!(requested.load(Ordering::Acquire));
        }
    }

    #[implement(IDropSource)]
    struct CancelAtOnce;

    impl IDropSource_Impl for CancelAtOnce_Impl {
        fn QueryContinueDrag(&self, _: BOOL, _: MODIFIERKEYS_FLAGS) -> HRESULT {
            DRAGDROP_S_CANCEL
        }
        fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }

    // The test source is in this process. Use PID 0 as the excluded process
    // so the same probe as production can observe our test window.
    fn ole_drag_process(thread: u32) -> Option<u32> {
        // SAFETY: read-only query of a GUI thread, which may already have exited.
        let sample = unsafe { crate::win::sample_gui_thread(thread, 0) }?;
        sample.capture_pid.filter(|_| sample.capture_is_ole_drag)
    }

    // Guards the undocumented window class that tells a system drag from selecting text.
    #[test]
    fn a_real_ole_drag_is_recognized_and_plain_mouse_capture_is_not() {
        use std::time::{Duration, Instant};
        use windows_sys::Win32::UI::{
            Input::KeyboardAndMouse::SetCapture,
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, GUITHREADINFO, GetGUIThreadInfo, WM_MOUSEMOVE,
            },
        };

        let (send, thread) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            // SAFETY: this thread owns its apartment, window and capture. The drop
            // source cancels before any window is offered the data.
            unsafe {
                OleInitialize(None).unwrap();
                let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
                let window = CreateWindowExW(
                    0,
                    class.as_ptr(),
                    ptr::null(),
                    0,
                    0,
                    0,
                    10,
                    10,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null(),
                );
                assert!(!window.is_null());
                SetCapture(window);
                assert_eq!(GetCapture(), window);
                let selecting = ole_drag_process(GetCurrentThreadId());
                ReleaseCapture();
                send.send(GetCurrentThreadId()).unwrap();
                let object: IDataObject = FileData::new(Files::Local(vec![0, 0])).unwrap().into();
                let source: IDropSource = CancelAtOnce.into();
                let mut effect = DROPEFFECT::default();
                let result = DoDragDrop(&object, &source, DROPEFFECT_COPY, &raw mut effect);
                DestroyWindow(window);
                drop((object, source));
                OleUninitialize();
                (selecting, result)
            }
        });
        let thread = thread.recv().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = None;
        while !worker.is_finished() && Instant::now() < deadline {
            seen = seen.or_else(|| ole_drag_process(thread));
            if seen.is_some() {
                // OLE only consults the drop source when input arrives. Nudge it to cancel.
                // SAFETY: the query fills a live local, and the message carries no pointers.
                unsafe {
                    let mut info: GUITHREADINFO = std::mem::zeroed();
                    info.cbSize = size_of::<GUITHREADINFO>() as u32;
                    GetGUIThreadInfo(thread, &raw mut info);
                    PostMessageW(info.hwndCapture, WM_MOUSEMOVE, 0, 0);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(seen, Some(std::process::id()));
        assert!(worker.is_finished(), "the drag never ended");
        assert_eq!(worker.join().unwrap(), (None, DRAGDROP_S_CANCEL));
    }
}
