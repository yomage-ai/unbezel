//! GPU scheduling priority while this PC's screen is being streamed.
//!
//! A game that keeps the GPU busy queues whole frames ahead of everyone else, and at normal
//! priority the copy and encode of each captured frame wait behind them. Streaming needs little
//! GPU time but needs it promptly, so the process moves up for as long as a capture is running.

use std::sync::{Mutex, MutexGuard, PoisonError};

use windows::Win32::Graphics::Direct3D11::ID3D11Device;

const VENDOR_NVIDIA: u32 = 0x10DE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GpuClass {
    Normal,
    AboveNormal,
    High,
    Realtime,
}

impl GpuClass {
    const fn label(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::AboveNormal => "above_normal",
            Self::High => "high",
            Self::Realtime => "realtime",
        }
    }
}

/// Classes to try, best first.
///
/// NVIDIA drivers can hang NVENC for good at realtime class under hardware-accelerated GPU
/// scheduling (OBS and Sunshine hit the same bug), so realtime is used only when that is known
/// to be off.
const fn preferred_classes(
    vendor_id: u32,
    hardware_scheduling: Option<bool>,
) -> &'static [GpuClass] {
    if vendor_id == VENDOR_NVIDIA && !matches!(hardware_scheduling, Some(false)) {
        &[GpuClass::High, GpuClass::AboveNormal]
    } else {
        &[GpuClass::Realtime, GpuClass::High, GpuClass::AboveNormal]
    }
}

struct Active {
    holds: u32,
    previous: GpuClass,
    summary: Option<String>,
}

static ACTIVE: Mutex<Active> = Mutex::new(Active {
    holds: 0,
    previous: GpuClass::Normal,
    summary: None,
});

fn active() -> MutexGuard<'static, Active> {
    ACTIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps the process at streaming priority on the GPU until dropped. Holds nest.
pub(crate) struct GpuPriorityHold(());

impl GpuPriorityHold {
    pub(crate) fn acquire(device: &ID3D11Device) -> Self {
        let mut active = active();
        active.holds += 1;
        if active.holds == 1 {
            active.previous = ffi::process_class().unwrap_or(GpuClass::Normal);
            let adapter = ffi::adapter_info(device);
            let vendor_id = adapter.as_ref().map_or(0, |a| a.vendor_id);
            let hardware_scheduling = adapter.as_ref().and_then(|a| a.hardware_scheduling);
            let class = preferred_classes(vendor_id, hardware_scheduling)
                .iter()
                .copied()
                .find(|class| ffi::set_process_class(*class))
                .unwrap_or(active.previous);
            active.summary = Some(format!(
                "{} hags={} gpu_class={}",
                adapter.as_ref().map_or("unknown", |a| a.name.as_str()),
                match hardware_scheduling {
                    Some(true) => "on",
                    Some(false) => "off",
                    None => "unknown",
                },
                class.label(),
            ));
        }
        Self(())
    }
}

impl Drop for GpuPriorityHold {
    fn drop(&mut self) {
        let mut active = active();
        active.holds -= 1;
        if active.holds == 0 {
            ffi::set_process_class(active.previous);
            active.summary = None;
        }
    }
}

/// GPU, its scheduling mode and our priority class while a capture is running.
pub(crate) fn summary() -> Option<String> {
    active().summary.clone()
}

/// GPU scheduler FFI.
#[allow(unsafe_code)]
mod ffi {
    use windows::Wdk::Graphics::Direct3D::{
        D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMLUID, D3DKMT_QUERYADAPTERINFO,
        D3DKMT_SCHEDULINGPRIORITYCLASS, D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL,
        D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH, D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL,
        D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME, D3DKMTCloseAdapter,
        D3DKMTGetProcessSchedulingPriorityClass, D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo,
        D3DKMTSetProcessSchedulingPriorityClass, KMTQAITYPE_WDDM_2_7_CAPS,
    };
    use windows::Win32::Foundation::LUID;
    use windows::Win32::Graphics::Direct3D11::ID3D11Device;
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    use windows::Win32::System::Threading::GetCurrentProcess;
    use windows_core::Interface;

    use super::GpuClass;

    /// `HwSchEnabled` in `D3DKMT_WDDM_2_7_CAPS`.
    const HARDWARE_SCHEDULING_ENABLED: u32 = 1 << 1;

    pub(super) struct AdapterInfo {
        pub(super) name: String,
        pub(super) vendor_id: u32,
        /// `None` when Windows cannot tell, as before Windows 10 2004.
        pub(super) hardware_scheduling: Option<bool>,
    }

    pub(super) fn adapter_info(device: &ID3D11Device) -> Option<AdapterInfo> {
        let device: IDXGIDevice = device.cast().ok()?;
        // SAFETY: Read-only queries on a live device and its adapter.
        let desc = unsafe { device.GetAdapter().and_then(|adapter| adapter.GetDesc()) }.ok()?;
        let name_len = desc
            .Description
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(desc.Description.len());
        Some(AdapterInfo {
            name: String::from_utf16_lossy(&desc.Description[..name_len]),
            vendor_id: desc.VendorId,
            hardware_scheduling: hardware_scheduling(desc.AdapterLuid),
        })
    }

    fn hardware_scheduling(luid: LUID) -> Option<bool> {
        let mut open = D3DKMT_OPENADAPTERFROMLUID {
            AdapterLuid: luid,
            hAdapter: 0,
        };
        // SAFETY: Valid in/out struct; the handle is closed below.
        if unsafe { D3DKMTOpenAdapterFromLuid(&raw mut open) }.is_err() {
            return None;
        }
        let mut caps = 0u32;
        let mut query = D3DKMT_QUERYADAPTERINFO {
            hAdapter: open.hAdapter,
            Type: KMTQAITYPE_WDDM_2_7_CAPS,
            pPrivateDriverData: (&raw mut caps).cast(),
            PrivateDriverDataSize: size_of::<u32>() as u32,
        };
        // SAFETY: `caps` is the 32-bit `D3DKMT_WDDM_2_7_CAPS` bit field this query writes.
        let status = unsafe { D3DKMTQueryAdapterInfo(&raw mut query) };
        let close = D3DKMT_CLOSEADAPTER {
            hAdapter: open.hAdapter,
        };
        // SAFETY: Closes the handle opened above.
        let _ = unsafe { D3DKMTCloseAdapter(&raw const close) };
        status
            .is_ok()
            .then_some(caps & HARDWARE_SCHEDULING_ENABLED != 0)
    }

    pub(super) fn process_class() -> Option<GpuClass> {
        let mut class = D3DKMT_SCHEDULINGPRIORITYCLASS::default();
        // SAFETY: Current-process pseudo handle and a valid output pointer.
        unsafe { D3DKMTGetProcessSchedulingPriorityClass(GetCurrentProcess(), &raw mut class) }
            .is_ok()
            .then_some(match class {
                D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME => GpuClass::Realtime,
                D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH => GpuClass::High,
                D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL => GpuClass::AboveNormal,
                _ => GpuClass::Normal,
            })
    }

    pub(super) fn set_process_class(class: GpuClass) -> bool {
        let class = match class {
            GpuClass::Normal => D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL,
            GpuClass::AboveNormal => D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL,
            GpuClass::High => D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
            GpuClass::Realtime => D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME,
        };
        // SAFETY: Changes only the current process's GPU scheduling class.
        unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), class) }.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvidia_never_gets_realtime_unless_hardware_scheduling_is_known_off() {
        const AMD: u32 = 0x1002;
        for scheduling in [Some(true), None] {
            assert_eq!(
                preferred_classes(VENDOR_NVIDIA, scheduling)[0],
                GpuClass::High
            );
            assert!(!preferred_classes(VENDOR_NVIDIA, scheduling).contains(&GpuClass::Realtime));
        }
        assert_eq!(
            preferred_classes(VENDOR_NVIDIA, Some(false))[0],
            GpuClass::Realtime
        );
        assert_eq!(preferred_classes(AMD, Some(true))[0], GpuClass::Realtime);
    }

    #[test]
    fn priority_is_raised_while_held_and_restored_by_the_last_hold() {
        let Ok((device, _, _)) = crate::win::create_d3d11_device() else {
            return; // No D3D11 adapter on this machine.
        };
        let before = ffi::process_class();
        let first = GpuPriorityHold::acquire(&device);
        let second = GpuPriorityHold::acquire(&device);
        let raised = ffi::process_class();
        assert!(summary().is_some_and(|s| s.contains("gpu_class=")));
        drop(first);
        assert_eq!(ffi::process_class(), raised);
        drop(second);
        assert_eq!(ffi::process_class(), before);
        assert!(summary().is_none());
    }
}
