//! Textures shared between D3D11 devices, and the GPU ordering that keeps them correct.
//!
//! Capture, encoding, decoding and presentation each own a D3D11 device and hand textures to one
//! another. `ID3D11DeviceContext::Flush` only submits work: it does not make another device wait
//! for it. With a busy GPU (a game in the foreground) the reader overtakes the writer and sees
//! whatever the pooled texture held before, which shows up as the picture jumping back in time.
//!
//! A [`SharedTexture`] therefore carries the fence point its contents become valid at, and the
//! points at which other devices finish reading it. The DXGI handle never leaves this module, so
//! the only way to read a texture on another device is [`SharedTexture::read_on`], which queues
//! the wait on the GPU.

/// D3D11 fence and shared texture FFI.
#[allow(unsafe_code)]
mod ffi {
    use std::ops::Deref;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_FENCE_FLAG_SHARED, D3D11_QUERY_DESC, D3D11_QUERY_EVENT, D3D11_RESOURCE_MISC_SHARED,
        D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Device5, ID3D11DeviceContext,
        ID3D11DeviceContext4, ID3D11Fence, ID3D11Query, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::IDXGIResource;
    use windows_core::Interface;

    use crate::error::{HwError, HwResult};
    use crate::win::map_win_err;

    /// Longest the CPU waits for the GPU when fences are unavailable. Past this the device is
    /// hung or removed, and its next call reports the error.
    const CPU_WAIT_LIMIT: Duration = Duration::from_secs(1);
    const CPU_WAIT_POLL: Duration = Duration::from_micros(200);
    /// Fences of other devices a timeline keeps open.
    const MAX_OPENED_FENCES: usize = 8;

    static NEXT_FENCE_ID: AtomicU64 = AtomicU64::new(1);

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    struct SharedFence {
        id: u64,
        fence: ID3D11Fence,
        handle: HANDLE,
    }

    // SAFETY: `ID3D11Fence` is free-threaded and `handle` is an NT handle owned by this struct.
    unsafe impl Send for SharedFence {}
    // SAFETY: Same invariant.
    unsafe impl Sync for SharedFence {}

    impl Drop for SharedFence {
        fn drop(&mut self) {
            // SAFETY: Closes the handle returned by `CreateSharedHandle` exactly once.
            let _ = unsafe { CloseHandle(self.handle) };
        }
    }

    impl SharedFence {
        fn create(device: &ID3D11Device) -> Option<Self> {
            let device: ID3D11Device5 = device.cast().ok()?;
            let mut fence: Option<ID3D11Fence> = None;
            // SAFETY: Valid device and output pointer.
            unsafe { device.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &raw mut fence) }.ok()?;
            let fence = fence?;
            // SAFETY: The fence was created with `D3D11_FENCE_FLAG_SHARED`.
            let handle = unsafe { fence.CreateSharedHandle(None, GENERIC_ALL.0, None) }.ok()?;
            Some(Self {
                id: NEXT_FENCE_ID.fetch_add(1, Ordering::Relaxed),
                fence,
                handle,
            })
        }

        fn reached(&self, value: u64) -> bool {
            // SAFETY: Read-only query on a live fence.
            unsafe { self.fence.GetCompletedValue() >= value }
        }

        fn wait_on_cpu(&self, value: u64) {
            let start = Instant::now();
            while !self.reached(value) && start.elapsed() < CPU_WAIT_LIMIT {
                std::thread::sleep(CPU_WAIT_POLL);
            }
        }
    }

    /// A moment in one device's GPU work.
    #[derive(Clone)]
    struct GpuPoint {
        fence: Arc<SharedFence>,
        value: u64,
    }

    /// The ordered GPU work of one D3D11 device, as other devices can wait for it.
    ///
    /// Every method takes the device's immediate context; callers hold the lock guarding it.
    pub(crate) struct GpuTimeline {
        device: ID3D11Device,
        /// `None` before Windows 10 1703; the CPU then waits in place of the GPU.
        own: Option<Arc<SharedFence>>,
        last: AtomicU64,
        opened: Mutex<Vec<(u64, ID3D11Fence)>>,
    }

    // SAFETY: D3D11 devices and fences are free-threaded; context use is serialized by callers.
    unsafe impl Send for GpuTimeline {}
    // SAFETY: Same invariant.
    unsafe impl Sync for GpuTimeline {}

    impl GpuTimeline {
        pub(crate) fn new(device: &ID3D11Device) -> Arc<Self> {
            Arc::new(Self::with_fence(device, SharedFence::create(device)))
        }

        fn with_fence(device: &ID3D11Device, fence: Option<SharedFence>) -> Self {
            Self {
                device: device.clone(),
                own: fence.map(Arc::new),
                last: AtomicU64::new(0),
                opened: Mutex::new(Vec::new()),
            }
        }

        #[cfg(test)]
        pub(super) fn without_fence(device: &ID3D11Device) -> Arc<Self> {
            Arc::new(Self::with_fence(device, None))
        }

        /// Submits the work recorded so far and returns the point at which it is finished, or
        /// `None` when it already is.
        fn mark(&self, context: &ID3D11DeviceContext) -> Option<GpuPoint> {
            if let Some(own) = &self.own
                && let Ok(context4) = context.cast::<ID3D11DeviceContext4>()
            {
                let value = self.last.fetch_add(1, Ordering::Relaxed) + 1;
                // SAFETY: The fence belongs to this context's device and `value` only grows.
                if unsafe { context4.Signal(&own.fence, value) }.is_ok() {
                    // SAFETY: Valid context. Without the submit, the signal could stay queued
                    // while another device waits for it.
                    unsafe { context.Flush() };
                    return Some(GpuPoint {
                        fence: Arc::clone(own),
                        value,
                    });
                }
            }
            self.finish_on_cpu(context);
            None
        }

        /// Makes all later work on `context` start after `point`.
        fn wait(&self, context: &ID3D11DeviceContext, point: &GpuPoint) {
            let own_point = self
                .own
                .as_ref()
                .is_some_and(|own| own.id == point.fence.id);
            if own_point || point.fence.reached(point.value) {
                return;
            }
            if let Some(fence) = self.open(&point.fence)
                && let Ok(context4) = context.cast::<ID3D11DeviceContext4>()
                // SAFETY: `fence` was opened on this context's device.
                && unsafe { context4.Wait(&fence, point.value) }.is_ok()
            {
                return;
            }
            point.fence.wait_on_cpu(point.value);
        }

        fn open(&self, fence: &SharedFence) -> Option<ID3D11Fence> {
            let mut opened = lock(&self.opened);
            if let Some((_, known)) = opened.iter().find(|(id, _)| *id == fence.id) {
                return Some(known.clone());
            }
            let device: ID3D11Device5 = self.device.cast().ok()?;
            let mut local: Option<ID3D11Fence> = None;
            // SAFETY: `fence.handle` stays open for as long as `fence` is borrowed.
            unsafe { device.OpenSharedFence(fence.handle, &raw mut local) }.ok()?;
            let local = local?;
            if opened.len() == MAX_OPENED_FENCES {
                opened.remove(0);
            }
            opened.push((fence.id, local.clone()));
            Some(local)
        }

        fn finish_on_cpu(&self, context: &ID3D11DeviceContext) {
            let desc = D3D11_QUERY_DESC {
                Query: D3D11_QUERY_EVENT,
                MiscFlags: 0,
            };
            let mut query: Option<ID3D11Query> = None;
            // SAFETY: Valid descriptor and output pointer.
            let created = unsafe {
                self.device
                    .CreateQuery(&raw const desc, Some(&raw mut query))
            };
            // SAFETY: Valid context; submits everything recorded before the query.
            let (Ok(()), Some(query)) = (created, query) else {
                unsafe { context.Flush() };
                return;
            };
            // SAFETY: The query belongs to this context's device.
            unsafe {
                context.End(&query);
                context.Flush();
            }
            let start = Instant::now();
            let mut done = 0i32;
            while done == 0 && start.elapsed() < CPU_WAIT_LIMIT {
                // SAFETY: An event query writes one `BOOL`; it stays zero until the GPU is done.
                let polled = unsafe {
                    context.GetData(
                        &query,
                        Some((&raw mut done).cast()),
                        size_of::<i32>() as u32,
                        0,
                    )
                };
                if polled.is_err() {
                    return;
                }
                if done == 0 {
                    std::thread::sleep(CPU_WAIT_POLL);
                }
            }
        }
    }

    #[derive(Default)]
    struct Access {
        /// Contents are complete, and readable on other devices.
        written: bool,
        /// When that happens on the GPU; `None` once it has.
        ready: Option<GpuPoint>,
        /// Reads by other devices that may still be running, latest per device.
        reads: Vec<GpuPoint>,
    }

    /// A GPU texture that other D3D11 devices can read.
    ///
    /// Pools reuse a texture once nobody else holds its `Arc`. Reads still queued on the GPU by
    /// then are waited for in [`Self::begin_write`].
    pub(crate) struct SharedTexture {
        texture: ID3D11Texture2D,
        /// Legacy DXGI handle, or `0` when the adapter cannot share textures.
        handle: usize,
        timeline: Arc<GpuTimeline>,
        access: Mutex<Access>,
    }

    // SAFETY: D3D11 textures are free-threaded and every context use is serialized by callers.
    unsafe impl Send for SharedTexture {}
    // SAFETY: Same invariant.
    unsafe impl Sync for SharedTexture {}

    impl SharedTexture {
        /// Creates a texture on `timeline`'s device, sharable if the adapter allows it.
        /// `local_bind_flags` are used when it does not.
        pub(crate) fn create(
            timeline: &Arc<GpuTimeline>,
            desc: &D3D11_TEXTURE2D_DESC,
            local_bind_flags: u32,
        ) -> HwResult<Arc<Self>> {
            let create = |bind_flags: u32, misc_flags: u32| {
                let desc = D3D11_TEXTURE2D_DESC {
                    BindFlags: bind_flags,
                    MiscFlags: misc_flags,
                    ..*desc
                };
                let mut texture: Option<ID3D11Texture2D> = None;
                // SAFETY: Valid descriptor and output pointer on a live device.
                unsafe {
                    timeline
                        .device
                        .CreateTexture2D(&raw const desc, None, Some(&raw mut texture))
                }
                .map_err(|e| map_win_err("CreateTexture2D (shared) failed", &e))?;
                texture.ok_or_else(|| HwError::Surface("CreateTexture2D returned null".to_owned()))
            };
            let (texture, handle) =
                match create(desc.BindFlags, D3D11_RESOURCE_MISC_SHARED.0 as u32) {
                    Ok(texture) => {
                        let handle = texture
                            .cast::<IDXGIResource>()
                            .ok()
                            // SAFETY: Created with `D3D11_RESOURCE_MISC_SHARED`.
                            .and_then(|resource| unsafe { resource.GetSharedHandle() }.ok())
                            .map_or(0, |handle| handle.0 as usize);
                        (texture, handle)
                    }
                    Err(_) => (create(local_bind_flags, 0)?, 0),
                };
            Ok(Arc::new(Self {
                texture,
                handle,
                timeline: Arc::clone(timeline),
                access: Mutex::new(Access::default()),
            }))
        }

        /// Whether another device can read this texture.
        pub(crate) const fn is_shareable(&self) -> bool {
            self.handle != 0
        }

        /// The texture as its own device sees it, in the order of that device's context.
        pub(crate) const fn local(&self) -> &ID3D11Texture2D {
            &self.texture
        }

        /// Lets the writes recorded next on `context` start once earlier readers are done.
        pub(crate) fn begin_write(&self, context: &ID3D11DeviceContext) {
            let reads = {
                let mut access = lock(&self.access);
                access.written = false;
                access.ready = None;
                std::mem::take(&mut access.reads)
            };
            for read in &reads {
                self.timeline.wait(context, read);
            }
        }

        /// Publishes the writes recorded since [`Self::begin_write`] to other devices.
        pub(crate) fn publish(&self, context: &ID3D11DeviceContext) {
            if !self.is_shareable() {
                return;
            }
            let ready = self.timeline.mark(context);
            let mut access = lock(&self.access);
            access.written = true;
            access.ready = ready;
        }

        /// Opens the texture on `reader`'s device. Commands recorded on `context` while the
        /// returned value lives see the published contents, and nothing overwrites them before
        /// those commands have run.
        pub(crate) fn read_on<'a>(
            &'a self,
            reader: &'a GpuTimeline,
            context: &'a ID3D11DeviceContext,
        ) -> HwResult<SharedRead<'a>> {
            if self.timeline.device.as_raw() == reader.device.as_raw() {
                return Ok(SharedRead {
                    texture: self.texture.clone(),
                    release: None,
                });
            }
            if !self.is_shareable() {
                return Err(HwError::Unsupported(
                    "texture cannot be shared with another D3D11 device".to_owned(),
                ));
            }
            let ready = {
                let access = lock(&self.access);
                if !access.written {
                    return Err(HwError::Surface(
                        "shared texture read before it was published".to_owned(),
                    ));
                }
                access.ready.clone()
            };
            let mut texture: Option<ID3D11Texture2D> = None;
            // SAFETY: `handle` belongs to `self.texture`, which outlives this call.
            unsafe {
                reader
                    .device
                    .OpenSharedResource(HANDLE(self.handle as *mut _), &raw mut texture)
            }
            .map_err(|e| map_win_err("ID3D11Device::OpenSharedResource failed", &e))?;
            let texture = texture
                .ok_or_else(|| HwError::Surface("OpenSharedResource returned null".to_owned()))?;
            if let Some(ready) = &ready {
                reader.wait(context, ready);
            }
            Ok(SharedRead {
                texture,
                release: Some((self, reader, context)),
            })
        }
    }

    /// A [`SharedTexture`] opened for reading. Dropping it ends the read.
    pub(crate) struct SharedRead<'a> {
        texture: ID3D11Texture2D,
        release: Option<(&'a SharedTexture, &'a GpuTimeline, &'a ID3D11DeviceContext)>,
    }

    impl Deref for SharedRead<'_> {
        type Target = ID3D11Texture2D;

        fn deref(&self) -> &ID3D11Texture2D {
            &self.texture
        }
    }

    impl Drop for SharedRead<'_> {
        fn drop(&mut self) {
            if let Some((source, reader, context)) = self.release
                && let Some(read) = reader.mark(context)
            {
                let mut access = lock(&source.access);
                access.reads.retain(|r| r.fence.id != read.fence.id);
                access.reads.push(read);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ,
            D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
            ID3D11RenderTargetView,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
        };

        use super::*;

        const SIDE: u32 = 2048;
        const ROUNDS: u32 = 12;

        fn desc() -> D3D11_TEXTURE2D_DESC {
            D3D11_TEXTURE2D_DESC {
                Width: SIDE,
                Height: SIDE,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            }
        }

        /// One D3D11 device with a solid-color source and a private copy target.
        struct Gpu {
            context: ID3D11DeviceContext,
            timeline: Arc<GpuTimeline>,
            source: ID3D11Texture2D,
            source_view: ID3D11RenderTargetView,
            copy: ID3D11Texture2D,
            staging: ID3D11Texture2D,
        }

        impl Gpu {
            /// `None` on machines without a D3D11 adapter.
            fn new(fences: bool) -> Option<Self> {
                let (device, context, _) = crate::win::create_d3d11_device().ok()?;
                let texture = |desc: D3D11_TEXTURE2D_DESC| {
                    let mut texture = None;
                    // SAFETY: Valid descriptor and output pointer.
                    unsafe {
                        device.CreateTexture2D(&raw const desc, None, Some(&raw mut texture))
                    }
                    .expect("test texture");
                    texture.expect("test texture")
                };
                let source = texture(desc());
                let mut view = None;
                // SAFETY: `source` is a render target on this device.
                unsafe { device.CreateRenderTargetView(&source, None, Some(&raw mut view)) }
                    .expect("test view");
                Some(Self {
                    timeline: if fences {
                        GpuTimeline::new(&device)
                    } else {
                        GpuTimeline::without_fence(&device)
                    },
                    source_view: view.expect("test view"),
                    copy: texture(desc()),
                    staging: texture(D3D11_TEXTURE2D_DESC {
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        ..desc()
                    }),
                    source,
                    context,
                })
            }

            /// Queues several milliseconds of GPU work, so everything recorded next runs late.
            fn keep_busy(&self) {
                for _ in 0..48 {
                    // SAFETY: Same-size textures on this device.
                    unsafe { self.context.CopyResource(&self.copy, &self.source) };
                }
            }

            fn write(&self, target: &SharedTexture, shade: u32) {
                let color = [shade as f32 / 255.0, 0.0, 0.0, 1.0];
                target.begin_write(&self.context);
                // SAFETY: Same-size textures on this device.
                unsafe {
                    self.context
                        .ClearRenderTargetView(&self.source_view, &color);
                    self.context.CopyResource(target.local(), &self.source);
                }
                target.publish(&self.context);
            }

            fn read(&self, source: &SharedTexture) {
                let source = source
                    .read_on(&self.timeline, &self.context)
                    .expect("shared texture opens");
                // SAFETY: Same-size textures on this device.
                unsafe { self.context.CopyResource(&self.copy, &*source) };
            }

            fn copied_shade(&self) -> u32 {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                // SAFETY: `staging` is a CPU-readable texture; the last pixel is inside the map.
                unsafe {
                    self.context.CopyResource(&self.staging, &self.copy);
                    self.context
                        .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))
                        .expect("staging maps");
                    let last = (SIDE - 1) as usize * (mapped.RowPitch as usize + 4);
                    let red = *mapped.pData.cast::<u8>().add(last + 2);
                    self.context.Unmap(&self.staging, 0);
                    u32::from(red)
                }
            }
        }

        fn pair(fences: bool) -> Option<(Gpu, Gpu, Arc<SharedTexture>)> {
            let (writer, reader) = (Gpu::new(fences)?, Gpu::new(fences)?);
            let desc = desc();
            let shared = SharedTexture::create(&writer.timeline, &desc, desc.BindFlags).ok()?;
            shared.is_shareable().then_some((writer, reader, shared))
        }

        #[test]
        fn reader_never_sees_the_previous_frame_of_a_busy_writer() {
            for fences in [true, false] {
                let Some((writer, reader, shared)) = pair(fences) else {
                    return;
                };
                for shade in 1..=ROUNDS {
                    writer.keep_busy();
                    writer.write(&shared, shade);
                    reader.read(&shared);
                    assert_eq!(reader.copied_shade(), shade, "fences={fences}");
                }
            }
        }

        #[test]
        fn writer_never_overwrites_a_frame_a_busy_reader_still_needs() {
            for fences in [true, false] {
                let Some((writer, reader, shared)) = pair(fences) else {
                    return;
                };
                writer.write(&shared, 1);
                for shade in 1..=ROUNDS {
                    reader.keep_busy();
                    reader.read(&shared);
                    writer.write(&shared, shade + 1);
                    assert_eq!(reader.copied_shade(), shade, "fences={fences}");
                }
            }
        }

        #[test]
        fn unpublished_texture_is_refused_on_other_devices() {
            let Some((writer, reader, shared)) = pair(true) else {
                return;
            };
            assert!(shared.read_on(&reader.timeline, &reader.context).is_err());
            writer.write(&shared, 1);
            assert!(shared.read_on(&reader.timeline, &reader.context).is_ok());
            shared.begin_write(&writer.context);
            assert!(shared.read_on(&reader.timeline, &reader.context).is_err());
        }
    }
}

pub(crate) use ffi::{GpuTimeline, SharedRead, SharedTexture};
