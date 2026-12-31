//! Main-thread owner of the ARC-retained virtual display session.
#![allow(unsafe_code)]
use super::{Side, Status};
use std::{ffi::c_void, ptr::NonNull};

unsafe extern "C" {
    fn unbezel_virtual_start(left: bool, error: *mut i32) -> *mut c_void;
    fn unbezel_virtual_status(handle: *mut c_void) -> i32;
    fn unbezel_virtual_stop(handle: *mut c_void);
}

#[derive(Debug)]
pub(super) struct Session(NonNull<c_void>);

fn detail(code: i32) -> String {
    match code {
        2 => "请先在「系统权限」中允许屏幕录制，再重新开启虚拟屏幕。",
        3 => "此版本的 macOS 不支持创建虚拟显示器。",
        4 => "显示器排列发生变化，请检查扩展屏设置后重试。",
        5 => "虚拟屏幕采集已停止，请检查屏幕录制权限后重试。",
        _ => "无法创建虚拟屏幕，请检查显示器设置后重试。",
    }
    .into()
}

impl Session {
    pub(super) fn start(side: Side) -> Result<Self, String> {
        let mut error = 0;
        // SAFETY: the bridge validates the main thread, and transfers one retain on success.
        let handle = unsafe { unbezel_virtual_start(side == Side::Left, &raw mut error) };
        NonNull::new(handle).map(Self).ok_or_else(|| detail(error))
    }
    pub(super) fn status(&self) -> Status {
        // SAFETY: the non-Send owner holds this reference until Drop.
        match unsafe { unbezel_virtual_status(self.0.as_ptr()) } {
            0 => Status::Starting,
            1 => Status::Ready,
            code => Status::Failed(detail(code)),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: consume the only retain exactly once.
        unsafe {
            unbezel_virtual_stop(self.0.as_ptr());
        }
    }
}
