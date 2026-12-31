//! Capture just the selected HMONITOR. No network, encoder, CPU pixel readback
//! or input forwarding. All objects live on the worker's window thread.
use std::time::{Duration, Instant};
use windows::{
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::{E_FAIL, HMODULE, HWND, POINT},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::{
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDeviceAndSwapChain,
                ID3D11DeviceContext, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_DESC, DXGI_SAMPLE_DESC},
                DXGI_PRESENT, DXGI_SWAP_CHAIN_DESC, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGISwapChain,
            },
            Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint},
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
            RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize,
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_TOPMOST, MSG, PM_REMOVE,
            PeekMessageW, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
            SetWindowPos, ShowWindow, WS_DISABLED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_EX_TRANSPARENT, WS_POPUP,
        },
    },
    core::{Error, Interface, Result, factory, w},
};

pub(super) struct Apartment;
impl Apartment {
    pub(super) fn enter() -> Result<Self> {
        // SAFETY: dedicated worker thread, initialized once for its entire lifetime.
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED)?;
        }
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balanced on the thread that initialized WinRT.
        unsafe {
            RoUninitialize();
        }
    }
}

struct Overlay(HWND);
impl Drop for Overlay {
    fn drop(&mut self) {
        // SAFETY: the helper owns this window and never shares the handle.
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

pub(super) struct View {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    context: ID3D11DeviceContext,
    swap: IDXGISwapChain,
    overlay: Overlay,
    shown: bool,
    size: windows::Graphics::SizeInt32,
}

impl View {
    pub(super) fn new(
        layout: &super::topology::Layout,
        cancelled: impl Fn() -> bool,
    ) -> Result<Self> {
        let host = layout.host;
        let origin = POINT {
            x: layout.target.left,
            y: layout.target.top,
        };
        // CCD can report an active path before DWM accepts its HMONITOR.
        // Re-resolve it on each attempt, without ever capturing a nearest substitute.
        let deadline = Instant::now() + Duration::from_secs(6);
        let interop: IGraphicsCaptureItemInterop = factory::<GraphicsCaptureItem, _>()?;
        // SAFETY: neither COM objects nor the non-activating popup leave this thread.
        // Each out parameter points at initialized storage for its declared type.
        unsafe {
            let (item, size) = loop {
                if cancelled() || !layout.valid() {
                    return Err(Error::new(E_FAIL, "display layout changed"));
                }
                let monitor = MonitorFromPoint(origin, MONITOR_DEFAULTTONULL);
                if !monitor.is_invalid() {
                    let result: Result<GraphicsCaptureItem> = interop.CreateForMonitor(monitor);
                    match result {
                        Ok(item) => {
                            let size = item.Size()?;
                            if size.Width == host.right - host.left
                                && size.Height == host.bottom - host.top
                            {
                                break (item, size);
                            }
                        }
                        Err(e) if Instant::now() >= deadline => return Err(e),
                        Err(_) => {}
                    }
                }
                if Instant::now() >= deadline {
                    return Err(Error::new(E_FAIL, "virtual monitor not ready"));
                }
                std::thread::sleep(Duration::from_millis(80));
            };
            let overlay = Overlay(CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
                w!("STATIC"),
                w!("Unbezel · Virtual Screen"),
                WS_POPUP | WS_DISABLED,
                host.left,
                host.top,
                size.Width,
                size.Height,
                None,
                None,
                None,
                None,
            )?);
            let desc = DXGI_SWAP_CHAIN_DESC {
                BufferDesc: DXGI_MODE_DESC {
                    Width: size.Width as u32,
                    Height: size.Height as u32,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    ..Default::default()
                },
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                OutputWindow: overlay.0,
                Windowed: true.into(),
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                ..Default::default()
            };
            let (mut swap, mut device, mut context) = (None, None, None);
            D3D11CreateDeviceAndSwapChain(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&raw const desc),
                Some(&raw mut swap),
                Some(&raw mut device),
                None,
                Some(&raw mut context),
            )?;
            let device: IDXGIDevice = device.ok_or(E_FAIL)?.cast()?;
            let runtime: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&device)?.cast()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &runtime,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                size,
            )?;
            let session = pool.CreateCaptureSession(&item)?;
            session.SetIsCursorCaptureEnabled(true)?;
            session.StartCapture()?;
            Ok(Self {
                session,
                pool,
                context: context.ok_or(E_FAIL)?,
                swap: swap.ok_or(E_FAIL)?,
                overlay,
                shown: false,
                size,
            })
        }
    }

    #[cfg(test)]
    pub(super) fn is_visible(&self) -> bool {
        // SAFETY: the overlay lives until this view is dropped.
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(self.overlay.0).as_bool()
        }
    }

    pub(super) fn visible(&mut self, show: bool) -> Result<()> {
        if show != self.shown {
            // SAFETY: the overlay has no controls and cannot take activation.
            unsafe {
                if show {
                    SetWindowPos(
                        self.overlay.0,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOMOVE | SWP_SHOWWINDOW,
                    )?;
                } else {
                    let _ = ShowWindow(self.overlay.0, SW_HIDE);
                }
            }
            self.shown = show;
        }
        Ok(())
    }

    pub(super) fn refresh(&self) -> Result<bool> {
        // SAFETY: pump only the worker queue and copy equal-size BGRA8 textures
        // from the same device before returning the frame to the free-threaded pool.
        unsafe {
            let mut message = MSG::default();
            while PeekMessageW(&raw mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&raw const message);
            }
            let frame = match self.pool.TryGetNextFrame() {
                Ok(frame) => frame,
                // WinRT returns a null object and S_OK when the pool is empty.
                Err(e) if e.code().is_ok() => return Ok(false),
                Err(e) => return Err(e),
            };
            if frame.ContentSize()? != self.size {
                return Err(Error::from(E_FAIL));
            }
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let source: ID3D11Texture2D = access.GetInterface()?;
            let back: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            self.context.CopyResource(&back, &source);
            frame.Close()?;
            self.swap.Present(0, DXGI_PRESENT(0)).ok()?;
            Ok(true)
        }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
