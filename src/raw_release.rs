//! Reuse winit's Raw Input receiver; do not steal its process-wide registration.
//! This channel only recovers releases of existing physical combinations.
use std::collections::BTreeMap;
use windows::Win32::UI::Input::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub fn enable_background_keyboard() -> windows::core::Result<()> {
    let mut devices = [RAWINPUTDEVICE::default(); 16];
    let mut count = devices.len() as u32;
    let size = std::mem::size_of::<RAWINPUTDEVICE>() as u32;
    let found =
        unsafe { GetRegisteredRawInputDevices(Some(devices.as_mut_ptr()), &mut count, size) };
    if found == u32::MAX {
        return Err(windows::core::Error::from_win32());
    }
    if let Some(device) = devices[..found as usize]
        .iter_mut()
        .find(|d| d.usUsagePage == 1 && d.usUsage == 6 && !d.hwndTarget.0.is_null())
    {
        device.dwFlags |= RIDEV_INPUTSINK | RIDEV_DEVNOTIFY;
        unsafe { RegisterRawInputDevices(&[*device], size) }
    } else {
        Err(windows::core::Error::from_hresult(windows::core::HRESULT(
            0x80004005u32 as i32,
        )))
    }
}

#[derive(Default)]
pub struct RawReleases {
    // Bounded by real keyboards/held keys. Multiple keyboards may hold one VK.
    held: BTreeMap<(isize, u16), u32>,
    overflowed: bool,
}

impl RawReleases {
    pub fn message(&mut self, message: &MSG) {
        if message.message == WM_INPUT_DEVICE_CHANGE && message.wParam.0 == GIDC_REMOVAL as usize {
            for vk in self.remove_device(message.lParam.0) {
                crate::hook::raw_release(vk, message.time);
            }
        }
        if message.message != WM_INPUT {
            return;
        }
        let mut raw = RAWINPUT::default();
        let mut size = std::mem::size_of::<RAWINPUT>() as u32;
        let read = unsafe {
            GetRawInputData(
                HRAWINPUT(message.lParam.0 as *mut _),
                RID_INPUT,
                Some((&mut raw as *mut RAWINPUT).cast()),
                &mut size,
                std::mem::size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        if read == u32::MAX || raw.header.dwType != RIM_TYPEKEYBOARD.0 {
            return;
        }
        let key = unsafe { raw.data.keyboard };
        let vk = key.VKey;
        if !(1..=254).contains(&vk) {
            return;
        }
        let device = raw.header.hDevice.0 as isize;
        let up = u32::from(key.Flags) & RI_KEY_BREAK != 0;
        if self.observe(device, vk, up, message.time) {
            crate::hook::raw_release(vk, message.time);
        }
    }

    fn remove_device(&mut self, device: isize) -> Vec<u16> {
        let keys: Vec<_> = self
            .held
            .keys()
            .filter(|(d, _)| *d == device)
            .map(|(_, vk)| *vk)
            .collect();
        self.held.retain(|(d, _), _| *d != device);
        if self.overflowed {
            return Vec::new();
        }
        keys.into_iter()
            .filter(|vk| !self.held.keys().any(|(_, key)| key == vk))
            .collect()
    }

    fn observe(&mut self, device: isize, vk: u16, up: bool, time: u32) -> bool {
        // Incomplete device bookkeeping cannot safely decide that all keyboards
        // released a key. Keep the ordinary hook path if the safety bound is hit.
        if self.overflowed {
            return false;
        }
        if up {
            self.held.remove(&(device, vk));
            return !self.held.keys().any(|(_, key)| *key == vk);
        } else if self.held.len() < 512 || self.held.contains_key(&(device, vk)) {
            self.held.insert((device, vk), time);
        } else {
            self.overflowed = true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_keyboard_hold_survives_release_and_device_removal() {
        let mut raw = RawReleases::default();
        assert!(!raw.observe(1, 83, false, 1));
        assert!(!raw.observe(2, 83, false, 2));
        assert!(!raw.observe(1, 83, true, 3));
        assert_eq!(raw.remove_device(2), [83]);
        assert!(raw.held.is_empty());
        raw.observe(1, 83, false, 4);
        raw.observe(2, 83, false, 5);
        assert!(raw.remove_device(1).is_empty());
        assert!(raw.observe(2, 83, true, 6));
    }

    #[test]
    fn incomplete_device_tracking_never_causes_a_false_release() {
        let mut raw = RawReleases::default();
        for device in 0..512 {
            raw.observe(device, 83, false, 1);
        }
        raw.observe(512, 83, false, 2);
        for device in 0..512 {
            assert!(!raw.observe(device, 83, true, 3));
        }
        assert_eq!(raw.held.len(), 512);
        assert!(raw.remove_device(512).is_empty());
    }
}
