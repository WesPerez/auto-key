use crate::config::Config;
use crate::hotkey::{is_modifier, key_display_name};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, Ordering};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::Ime::ImmGetVirtualKey;
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
use windows::Win32::UI::WindowsAndMessaging::*;

const PREVIOUS_KEY_STATE: isize = 1 << 30;
const ALT_CONTEXT: isize = 1 << 29;
const ESCAPE: u16 = 0x1B;
const PROCESS_KEY: u16 = 0xE5;
const PACKET_KEY: u16 = 0xE7;

// Only the main window's UI thread can record. The global shortcuts thread
// uses this HWND solely to avoid running its own shortcuts while recording.
static ARMED_WINDOW: AtomicIsize = AtomicIsize::new(0);

pub fn recording_in(hwnd: isize) -> bool {
    hwnd != 0 && ARMED_WINDOW.load(Ordering::Acquire) == hwnd
}

#[derive(Default)]
struct Recording {
    slot: Option<usize>,
    result: Option<(usize, u16)>,
    swallow_until_up: Option<u16>,
}

impl Recording {
    fn handle_key(&mut self, key: u16, down: bool, repeat: bool, system_shortcut: bool) -> bool {
        if self.swallow_until_up == Some(key) {
            if !down || repeat {
                if !down {
                    self.swallow_until_up = None;
                }
                return true;
            }
            // A fresh press means the old release was missed.
            self.swallow_until_up = None;
        }
        if !down {
            return false;
        }
        let Some(slot) = self.slot else {
            return false;
        };
        if system_shortcut {
            self.slot = None;
            return false;
        }
        if is_modifier(key) || !(1..=254).contains(&key) || matches!(key, PROCESS_KEY | PACKET_KEY)
        {
            return false;
        }
        if repeat {
            return true;
        }
        self.slot = None;
        self.result = Some((slot, if key == ESCAPE { 0 } else { key }));
        self.swallow_until_up = Some(key);
        true
    }
}

#[derive(Default)]
struct State {
    hwnd: isize,
    recording: Recording,
    context: Option<egui::Context>,
}

#[derive(Clone, Default)]
pub struct WindowKeyCapture(Rc<RefCell<State>>);

impl WindowKeyCapture {
    pub fn attach(&self, hwnd: isize, context: egui::Context) {
        let mut state = self.0.borrow_mut();
        state.hwnd = hwnd;
        state.context = Some(context);
    }

    pub fn arm(&self, slot: usize) -> bool {
        self.arm_in_window(slot, foreground())
    }

    fn arm_in_window(&self, slot: usize, foreground: isize) -> bool {
        let mut state = self.0.borrow_mut();
        if state.hwnd == 0 || foreground != state.hwnd {
            return false;
        }
        state.recording.slot = Some(slot);
        state.recording.result = None;
        ARMED_WINDOW.store(state.hwnd, Ordering::Release);
        true
    }

    pub fn cancel(&self) {
        self.0.borrow_mut().recording = Recording::default();
        ARMED_WINDOW.store(0, Ordering::Release);
    }

    pub fn active_slot(&self) -> Option<usize> {
        self.0.borrow().recording.slot
    }

    pub fn apply_result(&self, config: &parking_lot::RwLock<Config>) {
        let Some((index, key)) = self.0.borrow_mut().recording.result.take() else {
            return;
        };
        if let Some(slot) = config.write().keys.get_mut(index) {
            slot.vk_code = key;
            if key == 0 {
                slot.enabled = false;
            }
            slot.key_name = if key == 0 {
                "未设置".into()
            } else {
                key_display_name(key)
            };
        }
    }

    pub fn handle_message(&self, msg: &MSG) -> bool {
        self.handle_message_with(msg, foreground, key_down, |hwnd| {
            // Ask the IME for the original key before winit translates the message.
            unsafe { ImmGetVirtualKey(hwnd) as u16 }
        })
    }

    fn handle_message_with(
        &self,
        msg: &MSG,
        foreground: impl FnOnce() -> isize,
        key_down: impl Fn(i32) -> bool,
        ime_key: impl FnOnce(HWND) -> u16,
    ) -> bool {
        let down = matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN);
        if !down && !matches!(msg.message, WM_KEYUP | WM_SYSKEYUP) {
            return false;
        }
        let hwnd = msg.hwnd.0 as isize;
        let (handled, repaint) = {
            let mut state = self.0.borrow_mut();
            if hwnd == 0 || hwnd != state.hwnd {
                return false;
            }
            if state.recording.slot.is_none() && state.recording.swallow_until_up.is_none() {
                return false;
            }
            let was_armed = state.recording.slot.is_some();
            let handled = if foreground() != hwnd {
                state.recording.slot = None;
                state.recording.swallow_until_up = None;
                false
            } else {
                let key = if msg.wParam.0 == usize::from(PROCESS_KEY) {
                    ime_key(msg.hwnd)
                } else {
                    u16::try_from(msg.wParam.0).unwrap_or_default()
                };
                let alt = msg.lParam.0 & ALT_CONTEXT != 0;
                let win = down && (key_down(0x5B) || key_down(0x5C));
                let alt_shortcut = alt && matches!(key, 0x09 | ESCAPE | 0x20 | 0x73);
                let system_shortcut = down
                    && !is_modifier(key)
                    && (alt_shortcut || win || key == ESCAPE && key_down(0x11));
                state.recording.handle_key(
                    key,
                    down,
                    msg.lParam.0 & PREVIOUS_KEY_STATE != 0,
                    system_shortcut,
                )
            };
            let finished = was_armed && state.recording.slot.is_none();
            if finished {
                ARMED_WINDOW.store(0, Ordering::Release);
            }
            (handled, finished.then(|| state.context.clone()).flatten())
        };
        if let Some(context) = repaint {
            context.request_repaint();
        }
        handled
    }
}

fn foreground() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

fn key_down(key: i32) -> bool {
    unsafe { GetKeyState(key) < 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{KeyConfig, KEY_SLOT_COUNT};
    use parking_lot::RwLock;
    use windows::Win32::Foundation::{LPARAM, WPARAM};

    #[test]
    fn window_messages_record_into_armed_slot_and_round_trip_without_a_global_hook() {
        const EDITOR: isize = 101;
        const OTHER: isize = 202;
        let capture = WindowKeyCapture::default();
        capture.attach(EDITOR, egui::Context::default());
        let config = RwLock::new(Config {
            keys: vec![KeyConfig::default(); KEY_SLOT_COUNT],
            ..Config::default()
        });
        let message = |receiver: isize, vk: u16, modifiers: isize| MSG {
            hwnd: HWND(receiver as *mut _),
            message: WM_KEYDOWN,
            wParam: WPARAM(usize::from(vk)),
            lParam: LPARAM(modifiers),
            ..Default::default()
        };
        let dispatch =
            |msg: &MSG, front| capture.handle_message_with(msg, || front, |_| false, |_| 0x41);

        assert!(!capture.arm_in_window(19, OTHER));
        assert!(capture.arm_in_window(19, EDITOR));
        assert!(!dispatch(&message(OTHER, 0x41, 0), EDITOR));
        assert!(dispatch(&message(EDITOR, PROCESS_KEY, 0), EDITOR));
        capture.apply_result(&config);
        assert!(capture.arm_in_window(0, EDITOR));
        assert!(dispatch(&message(EDITOR, 0x63, 0), EDITOR));
        capture.apply_result(&config);
        assert!(capture.arm_in_window(1, EDITOR));
        assert!(dispatch(&message(EDITOR, 0x87, 0), EDITOR));
        capture.apply_result(&config);
        assert!(capture.arm_in_window(2, EDITOR));
        assert!(!dispatch(&message(EDITOR, 0x09, ALT_CONTEXT), EDITOR));
        assert_eq!(capture.active_slot(), None);
        assert!(capture.arm_in_window(3, EDITOR));
        assert!(!dispatch(&message(EDITOR, 0x42, 0), OTHER));
        assert_eq!(capture.active_slot(), None);
        capture.apply_result(&config);

        let json = serde_json::to_string(&*config.read()).unwrap();
        let restored: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.keys[0].vk_code, 0x63);
        assert_eq!(restored.keys[0].key_name, "小键盘3");
        assert_eq!(restored.keys[1].key_name, "F24键");
        assert_eq!(restored.keys[19].key_name, "A键");
        assert_eq!(restored.keys[2], KeyConfig::default());
        assert_eq!(restored.keys[3], KeyConfig::default());
        assert!(!recording_in(EDITOR));
    }

    #[test]
    fn records_one_fresh_vk_and_consumes_its_repeat_and_release() {
        let mut recording = Recording {
            slot: Some(19),
            ..Default::default()
        };
        assert!(recording.handle_key(0x63, true, true, false));
        assert_eq!(recording.result, None);
        assert!(recording.handle_key(0x63, true, false, false));
        assert_eq!(recording.result.take(), Some((19, 0x63)));
        assert!(recording.handle_key(0x63, true, true, false));
        assert!(recording.handle_key(0x63, false, true, false));
        assert!(!recording.handle_key(0x63, true, false, false));
        recording.slot = Some(18);
        assert!(recording.handle_key(0x87, true, false, false));
        assert_eq!(recording.result.take(), Some((18, 0x87)));
    }

    #[test]
    fn escape_clears_while_system_shortcuts_cancel_without_editing() {
        let mut recording = Recording {
            slot: Some(0),
            ..Default::default()
        };
        assert!(!recording.handle_key(0xA4, true, false, false));
        assert!(!recording.handle_key(0x09, true, false, true));
        assert_eq!(recording.slot, None);
        assert_eq!(recording.result, None);
        recording.slot = Some(1);
        assert!(!recording.handle_key(PACKET_KEY, true, false, false));
        assert!(recording.handle_key(ESCAPE, true, false, false));
        assert_eq!(recording.result.take(), Some((1, 0)));
    }
}
