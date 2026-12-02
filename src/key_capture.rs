use crate::config::Config;
use crate::hotkey::{is_modifier, key_display_name, VK_ALT, VK_CONTROL, VK_SHIFT};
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
const REPEAT_KEY: usize = 0x5A;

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
    repeat_shortcut_held: bool,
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
        let front = self.current_window();
        self.arm_in_window(slot, front)
    }

    fn current_window(&self) -> isize {
        let front = foreground();
        let known = self.0.borrow().hwnd;
        // The native handler may outlive a recreated root viewport. Trust the
        // foreground replacement only after identifying our own main HWND.
        if front != 0
            && front != known
            && !crate::window::is_window_valid(known)
            && crate::window::find_own_hwnd() == Some(front)
        {
            self.0.borrow_mut().hwnd = front;
            if self.active_slot().is_some() {
                ARMED_WINDOW.store(front, Ordering::Release);
            }
        }
        front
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

    pub fn cancel_unfinished(&self) {
        let mut state = self.0.borrow_mut();
        state.recording.slot = None;
        state.recording.swallow_until_up = None;
        // A native keydown accepted while focused still belongs to this slot
        // if the window lost focus before the next redraw.
        ARMED_WINDOW.store(0, Ordering::Release);
    }

    pub fn active_slot(&self) -> Option<usize> {
        self.0.borrow().recording.slot
    }

    pub fn update(&self, config: &parking_lot::RwLock<Config>) {
        self.update_in_window(config, self.current_window());
    }

    fn update_in_window(&self, config: &parking_lot::RwLock<Config>, front: isize) -> bool {
        let focused = front != 0 && front == self.0.borrow().hwnd;
        if !focused {
            self.cancel_unfinished();
        }
        self.apply_result(config);
        focused
    }

    fn apply_result(&self, config: &parking_lot::RwLock<Config>) {
        let Some((index, key)) = self.0.borrow_mut().recording.result.take() else {
            return;
        };
        if let Some(slot) = config.write().keys.get_mut(index) {
            slot.vk_code = key;
            if key == 0 {
                slot.enabled = false;
                slot.rapid_fire = false;
            }
            slot.key_name = if key == 0 {
                "未设置".into()
            } else {
                key_display_name(key)
            };
            slot.sanitize_combo();
            crate::resident::settings_changed();
        }
    }

    pub fn handle_message(&self, msg: &MSG) -> bool {
        self.handle_message_with(
            msg,
            || self.current_window(),
            key_down,
            |hwnd| {
                // Ask the IME for the original key before winit translates the message.
                unsafe { ImmGetVirtualKey(hwnd) as u16 }
            },
            crate::resident::toggle_master,
        )
    }

    fn handle_repeat_shortcut(
        &self,
        msg: &MSG,
        is_foreground: bool,
        down: bool,
        key_down: impl Fn(i32) -> bool,
        toggle: impl FnOnce(),
    ) -> bool {
        if msg.wParam.0 != REPEAT_KEY {
            return false;
        }
        let context = {
            let mut state = self.0.borrow_mut();
            if state.recording.slot.is_some() {
                return false;
            }
            if !down {
                return std::mem::take(&mut state.repeat_shortcut_held);
            }
            if msg.lParam.0 & PREVIOUS_KEY_STATE != 0 {
                return state.repeat_shortcut_held;
            }
            // A fresh press supersedes a release that went to another application.
            state.repeat_shortcut_held = is_foreground
                && msg.message == WM_KEYDOWN
                && msg.lParam.0 & ALT_CONTEXT == 0
                && key_down(i32::from(VK_CONTROL))
                && key_down(i32::from(VK_SHIFT))
                && ![i32::from(VK_ALT), 0x5B, 0x5C].into_iter().any(key_down);
            if !state.repeat_shortcut_held {
                return false;
            }
            state.context.clone()
        };
        // The global hook consumes its own Z messages before they reach this window.
        toggle();
        if let Some(context) = context {
            context.request_repaint();
        }
        true
    }

    fn handle_message_with(
        &self,
        msg: &MSG,
        foreground: impl FnOnce() -> isize,
        key_down: impl Fn(i32) -> bool,
        ime_key: impl FnOnce(HWND) -> u16,
        toggle: impl FnOnce(),
    ) -> bool {
        let down = matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN);
        if !down && !matches!(msg.message, WM_KEYUP | WM_SYSKEYUP) {
            return false;
        }
        {
            let state = self.0.borrow();
            if msg.wParam.0 != REPEAT_KEY
                && state.recording.slot.is_none()
                && state.recording.swallow_until_up.is_none()
            {
                return false;
            }
        }
        let hwnd = msg.hwnd.0 as isize;
        let front = foreground();
        let (handled, repaint) = {
            let mut state = self.0.borrow_mut();
            if hwnd == 0 || hwnd != state.hwnd {
                return false;
            }
            let was_armed = state.recording.slot.is_some();
            let handled = if front != hwnd {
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
        handled || self.handle_repeat_shortcut(msg, front == hwnd, down, key_down, toggle)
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
    use std::cell::Cell;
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
        let dispatch = |msg: &MSG, front| {
            capture.handle_message_with(msg, || front, |_| false, |_| 0x41, || unreachable!())
        };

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
    fn foreground_ctrl_shift_z_handles_the_chord_once_and_yields_to_an_armed_slot() {
        const EDITOR: isize = 606;
        const OTHER: isize = 707;
        let capture = WindowKeyCapture::default();
        capture.attach(EDITOR, egui::Context::default());
        let toggles = Cell::new(0);
        let dispatch = |hwnd, front, message, flags, modifiers: &[u16]| {
            let msg = MSG {
                hwnd: HWND(hwnd as *mut _),
                message,
                wParam: WPARAM(REPEAT_KEY),
                lParam: LPARAM(flags),
                ..Default::default()
            };
            capture.handle_message_with(
                &msg,
                || front,
                |key| modifiers.contains(&(key as u16)),
                |_| unreachable!(),
                || toggles.set(toggles.get() + 1),
            )
        };
        let chord = &[VK_CONTROL, VK_SHIFT];

        assert!(!dispatch(OTHER, EDITOR, WM_KEYDOWN, 0, chord));
        assert!(!dispatch(EDITOR, OTHER, WM_KEYDOWN, 0, chord));
        assert!(!dispatch(EDITOR, EDITOR, WM_KEYDOWN, 0, &[]));
        assert!(!dispatch(EDITOR, EDITOR, WM_KEYDOWN, 0, &[VK_CONTROL],));
        assert!(!dispatch(EDITOR, EDITOR, WM_SYSKEYDOWN, ALT_CONTEXT, chord));
        assert_eq!(toggles.get(), 0);

        assert!(dispatch(EDITOR, EDITOR, WM_KEYDOWN, 0, chord));
        assert!(dispatch(
            EDITOR,
            EDITOR,
            WM_KEYDOWN,
            PREVIOUS_KEY_STATE,
            chord
        ));
        assert!(dispatch(EDITOR, EDITOR, WM_KEYUP, PREVIOUS_KEY_STATE, &[]));
        assert!(!dispatch(EDITOR, EDITOR, WM_KEYUP, PREVIOUS_KEY_STATE, &[]));
        assert_eq!(toggles.get(), 1);

        assert!(dispatch(EDITOR, EDITOR, WM_KEYDOWN, 0, chord));
        assert!(dispatch(
            EDITOR,
            EDITOR,
            WM_KEYUP,
            PREVIOUS_KEY_STATE,
            chord
        ));
        assert_eq!(toggles.get(), 2);

        assert!(capture.arm_in_window(0, EDITOR));
        assert!(dispatch(EDITOR, EDITOR, WM_KEYDOWN, 0, chord));
        assert!(dispatch(
            EDITOR,
            EDITOR,
            WM_KEYUP,
            PREVIOUS_KEY_STATE,
            chord
        ));
        let config = RwLock::new(Config::default());
        capture.apply_result(&config);
        assert_eq!(config.read().keys[0].vk_code, REPEAT_KEY as u16);
        assert_eq!(toggles.get(), 2);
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
    fn focus_loss_preserves_a_completed_capture_and_revalidates_the_combo() {
        const EDITOR: isize = 303;
        let capture = WindowKeyCapture::default();
        capture.attach(EDITOR, egui::Context::default());
        let mut config = Config::default();
        config.keys[0].vk_code = 0x53;
        config.keys[0].combo_prefix = vec![0x41, 0x44, 0x47];
        let config = RwLock::new(config);
        let message = |vk| MSG {
            hwnd: HWND(EDITOR as *mut _),
            message: WM_KEYDOWN,
            wParam: WPARAM(vk),
            ..Default::default()
        };
        let dispatch = |msg: &MSG| {
            capture.handle_message_with(msg, || EDITOR, |_| false, |_| 0, || unreachable!())
        };

        assert!(capture.arm_in_window(0, EDITOR));
        assert!(dispatch(&message(0x41)));
        capture.cancel_unfinished();
        capture.apply_result(&config);
        {
            let config = config.read();
            assert_eq!(config.keys[0].vk_code, 0x41);
            assert_eq!(config.keys[0].combo_prefix, [0x44, 0x47]);
        }

        assert!(capture.arm_in_window(0, EDITOR));
        capture.cancel_unfinished();
        assert!(!dispatch(&message(0x42)));
        capture.apply_result(&config);
        assert_eq!(config.read().keys[0].vk_code, 0x41);
        assert!(capture.arm_in_window(0, EDITOR));
        assert!(dispatch(&message(usize::from(ESCAPE))));
        capture.apply_result(&config);
        assert!(config.read().keys[0].combo_prefix.is_empty());
    }

    #[test]
    fn first_capture_after_restore_survives_a_batched_focus_loss_and_gain() {
        const EDITOR: isize = 404;
        const OTHER: isize = 505;
        const RECORDED: u16 = 0x47;
        let context = egui::Context::default();
        let capture = WindowKeyCapture::default();
        capture.attach(EDITOR, context.clone());
        let config = RwLock::new(Config::default());
        let dispatch = |message| {
            let msg = MSG {
                hwnd: HWND(EDITOR as *mut _),
                message,
                wParam: WPARAM(usize::from(RECORDED)),
                ..Default::default()
            };
            capture.handle_message_with(&msg, || EDITOR, |_| false, |_| 0, || unreachable!())
        };

        let _ = context.run(
            egui::RawInput {
                focused: false,
                ..Default::default()
            },
            |_| assert!(!capture.update_in_window(&config, OTHER)),
        );
        assert!(capture.arm_in_window(0, EDITOR));
        assert!(dispatch(WM_KEYDOWN));
        assert!(dispatch(WM_KEYUP));
        assert_eq!(capture.active_slot(), None);
        assert_eq!(config.read().keys[0].vk_code, 0);

        let _ = context.run(
            egui::RawInput {
                focused: true,
                events: vec![
                    egui::Event::WindowFocused(false),
                    egui::Event::WindowFocused(true),
                ],
                ..Default::default()
            },
            |ctx| {
                assert!(ctx.input(|input| input.focused
                    && input.events.contains(&egui::Event::WindowFocused(false))));
                assert!(capture.update_in_window(&config, EDITOR));
                assert_eq!(config.read().keys[0].vk_code, RECORDED);
                assert_eq!(config.read().keys[0].key_name, "G键");
            },
        );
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
