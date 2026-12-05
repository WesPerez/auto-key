use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::Duration;
use windows::Win32::Foundation::{HANDLE, WAIT_FAILED};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimer, WaitForMultipleObjects,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
};

pub(crate) struct HighResolutionTimer(OwnedHandle);

impl HighResolutionTimer {
    pub(crate) fn new() -> Option<Self> {
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .ok()?;
        Some(Self(unsafe { OwnedHandle::from_raw_handle(handle.0) }))
    }

    pub(crate) fn wait(&self, timeout: Duration, wake_event: Option<&OwnedHandle>) -> bool {
        if timeout.is_zero() {
            return true;
        }
        let timer = HANDLE(self.0.as_raw_handle());
        let relative = -(timeout.as_nanos().div_ceil(100) as i64);
        let handles = [
            timer,
            wake_event
                .map(|h| HANDLE(h.as_raw_handle()))
                .unwrap_or_default(),
        ];
        let count = if wake_event.is_some() { 2 } else { 1 };
        unsafe {
            SetWaitableTimer(timer, &relative, 0, None, None, false).is_ok()
                && WaitForMultipleObjects(&handles[..count], false, 50) != WAIT_FAILED
        }
    }
}
