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
pub const RECORD_SHORTCUT_KEY_MESSAGE: u32 = WM_APP + 1;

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
    external: Option<u64>,
    shortcut: bool,
    modifiers: u32,
    external_result: Option<(u64, u16)>,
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
        if self.slot.is_none() && self.external.is_none() {
            return false;
        }
        if system_shortcut {
            self.slot = None;
            self.external = None;
            return false;
        }
        if is_modifier(key) && (self.external.is_none() || self.shortcut)
            || !(1..=254).contains(&key)
            || matches!(key, PROCESS_KEY | PACKET_KEY)
        {
            return false;
        }
        if repeat {
            return true;
        }
        if let Some(tag) = self.external.take() {
            self.external_result = Some((tag, key));
        } else if let Some(slot) = self.slot.take() {
            self.result = Some((slot, if key == ESCAPE { 0 } else { key }));
        }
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
            if self.is_armed() {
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
        state.recording.external = None;
        state.recording.external_result = None;
        ARMED_WINDOW.store(state.hwnd, Ordering::Release);
        true
    }

    /// Capture a physical virtual key for a modal editor, separately from the
    /// original key slots. Escape is a real key in this channel.
    pub fn arm_external(&self, tag: u64) -> bool {
        self.arm_external_in_window(tag, self.current_window())
    }

    fn arm_external_in_window(&self, tag: u64, foreground: isize) -> bool {
        let mut state = self.0.borrow_mut();
        if state.hwnd == 0 || foreground != state.hwnd {
            return false;
        }
        state.recording.slot = None;
        state.recording.result = None;
        state.recording.external = Some(tag);
        state.recording.shortcut = false;
        state.recording.external_result = None;
        ARMED_WINDOW.store(state.hwnd, Ordering::Release);
        true
    }

    pub fn arm_shortcut(&self, tag: u64) -> bool {
        if !self.arm_external(tag) {
            return false;
        }
        self.0.borrow_mut().recording.shortcut = true;
        true
    }
    pub fn take_shortcut(&self, tag: u64) -> Option<crate::workflow::shortcut::Shortcut> {
        let modifiers = self.0.borrow().recording.modifiers;
        self.take_external(tag)
            .map(|key| crate::workflow::shortcut::Shortcut { key, modifiers })
    }

    pub fn external_active(&self, tag: u64) -> bool {
        self.0.borrow().recording.external == Some(tag)
    }
    #[cfg(test)]
    pub(crate) fn arm_shortcut_for_test(&self, tag: u64) {
        let mut state = self.0.borrow_mut();
        state.recording.external = Some(tag);
        state.recording.shortcut = true;
    }

    pub fn take_external(&self, tag: u64) -> Option<u16> {
        let mut state = self.0.borrow_mut();
        if state
            .recording
            .external_result
            .is_some_and(|(owner, _)| owner == tag)
        {
            state.recording.external_result.take().map(|(_, key)| key)
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(crate) fn inject_external_result(&self, tag: u64, key: u16) {
        let mut state = self.0.borrow_mut();
        state.recording.external = None;
        state.recording.external_result = Some((tag, key));
        ARMED_WINDOW.store(0, Ordering::Release);
    }

    pub fn cancel_external(&self, tag: u64) {
        let mut state = self.0.borrow_mut();
        if state.recording.external == Some(tag) {
            state.recording.external = None;
            state.recording.swallow_until_up = None;
            ARMED_WINDOW.store(0, Ordering::Release);
        }
        if state
            .recording
            .external_result
            .is_some_and(|(owner, _)| owner == tag)
        {
            state.recording.external_result = None;
        }
    }

    fn is_armed(&self) -> bool {
        let state = self.0.borrow();
        state.recording.slot.is_some() || state.recording.external.is_some()
    }

    pub fn cancel(&self) {
        self.0.borrow_mut().recording = Recording::default();
        ARMED_WINDOW.store(0, Ordering::Release);
    }

    pub fn cancel_unfinished(&self) {
        let mut state = self.0.borrow_mut();
        state.recording.slot = None;
        state.recording.external = None;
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
        )
    }

    fn handle_message_with(
        &self,
        msg: &MSG,
        foreground: impl FnOnce() -> isize,
        key_down: impl Fn(i32) -> bool,
        ime_key: impl FnOnce(HWND) -> u16,
    ) -> bool {
        let from_shortcut = msg.message == RECORD_SHORTCUT_KEY_MESSAGE;
        let down = from_shortcut || matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN);
        if !down && !matches!(msg.message, WM_KEYUP | WM_SYSKEYUP) {
            return false;
        }
        {
            let state = self.0.borrow();
            if state.recording.slot.is_none()
                && state.recording.external.is_none()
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
            let was_armed = state.recording.slot.is_some() || state.recording.external.is_some();
            let handled = if front != hwnd {
                state.recording.slot = None;
                state.recording.external = None;
                state.recording.swallow_until_up = None;
                false
            } else if !from_shortcut || was_armed {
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
                if state.recording.shortcut && down && !is_modifier(key) {
                    state.recording.modifiers = if from_shortcut {
                        ((msg.lParam.0 >> 24) & 7) as u32
                    } else {
                        u32::from(alt || key_down(0x12))
                            | (u32::from(key_down(0x11)) << 1)
                            | (u32::from(key_down(0x10)) << 2)
                    };
                }
                let handled = state.recording.handle_key(
                    key,
                    down,
                    msg.lParam.0 & PREVIOUS_KEY_STATE != 0,
                    system_shortcut,
                );
                if from_shortcut {
                    state.recording.swallow_until_up = None;
                }
                handled
            } else {
                false
            };
            let finished =
                was_armed && state.recording.slot.is_none() && state.recording.external.is_none();
            if finished {
                ARMED_WINDOW.store(0, Ordering::Release);
            }
            (handled, finished.then(|| state.context.clone()).flatten())
        };
        if let Some(context) = repaint {
            context.request_repaint();
        }
        handled || from_shortcut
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
    fn shortcut_capture_waits_for_terminal_key_and_preserves_modifiers() {
        let capture = WindowKeyCapture::default();
        let editor = 818;
        capture.attach(editor, egui::Context::default());
        assert!(capture.arm_external_in_window(12, editor));
        capture.0.borrow_mut().recording.shortcut = true;
        let msg = |key, message, flags| MSG {
            hwnd: HWND(editor as *mut _),
            message,
            wParam: WPARAM(key),
            lParam: LPARAM(flags),
            ..Default::default()
        };
        assert!(!capture.handle_message_with(
            &msg(0x11, WM_KEYDOWN, 0),
            || editor,
            |k| k == 0x11,
            |_| 0
        ));
        assert!(capture.external_active(12));
        assert!(capture.handle_message_with(
            &msg(0x58, WM_KEYDOWN, PREVIOUS_KEY_STATE),
            || editor,
            |k| k == 0x11 || k == 0x10,
            |_| 0
        ));
        assert!(capture.take_shortcut(12).is_none());
        assert!(capture.handle_message_with(
            &msg(0x58, RECORD_SHORTCUT_KEY_MESSAGE, 6 << 24),
            || editor,
            |_| false,
            |_| 0
        ));
        assert_eq!(
            capture.take_shortcut(12),
            Some(crate::workflow::shortcut::Shortcut {
                key: 0x58,
                modifiers: 6
            })
        );
        capture.cancel();
    }

    #[test]
    fn external_capture_is_tagged_and_never_changes_the_original_key_slots() {
        const EDITOR: isize = 808;
        let capture = WindowKeyCapture::default();
        capture.attach(EDITOR, egui::Context::default());
        let config = RwLock::new(Config::default());
        let original = config.read().clone();
        let message = |vk, message, flags| MSG {
            hwnd: HWND(EDITOR as *mut _),
            message,
            wParam: WPARAM(vk),
            lParam: LPARAM(flags),
            ..Default::default()
        };
        let dispatch = |msg: &MSG| capture.handle_message_with(msg, || EDITOR, |_| false, |_| 0);

        assert!(capture.arm_external_in_window(7, EDITOR));
        assert!(capture.external_active(7));
        assert!(dispatch(&message(0x63, WM_KEYDOWN, PREVIOUS_KEY_STATE)));
        assert_eq!(capture.take_external(7), None);
        assert!(dispatch(&message(0x63, WM_KEYDOWN, 0)));
        capture.apply_result(&config);
        assert_eq!(*config.read(), original);
        assert_eq!(capture.take_external(8), None);
        assert_eq!(capture.take_external(7), Some(0x63));
        assert!(dispatch(&message(0x63, WM_KEYUP, 0)));
        assert!(!capture.external_active(7));

        assert!(capture.arm_external_in_window(9, EDITOR));
        assert!(dispatch(&message(usize::from(ESCAPE), WM_KEYDOWN, 0)));
        capture.cancel_unfinished();
        assert_eq!(capture.take_external(9), Some(ESCAPE));
        assert_eq!(*config.read(), original);

        assert!(capture.arm_external_in_window(12, EDITOR));
        assert!(dispatch(&message(0x11, WM_KEYDOWN, 0)));
        assert_eq!(capture.take_external(12), Some(0x11));

        assert!(capture.arm_external_in_window(10, EDITOR));
        capture.cancel_external(9);
        assert!(capture.external_active(10));
        capture.cancel_external(10);
        assert!(!capture.is_armed());
        assert!(!dispatch(&message(0x41, WM_KEYDOWN, 0)));

        assert!(capture.arm_external_in_window(11, EDITOR));
        capture.cancel_unfinished();
        assert!(!dispatch(&message(0x42, WM_KEYDOWN, 0)));
        assert_eq!(capture.take_external(11), None);
    }

    #[test]
    fn external_capture_rearming_discards_an_old_editors_completed_result() {
        const EDITOR: isize = 909;
        let capture = WindowKeyCapture::default();
        capture.attach(EDITOR, egui::Context::default());
        let msg = MSG {
            hwnd: HWND(EDITOR as *mut _),
            message: RECORD_SHORTCUT_KEY_MESSAGE,
            wParam: WPARAM(0x58),
            ..Default::default()
        };
        assert!(capture.arm_external_in_window(1, EDITOR));
        assert!(capture.handle_message_with(&msg, || EDITOR, |_| false, |_| 0));
        assert!(capture.arm_external_in_window(2, EDITOR));
        assert_eq!(capture.take_external(1), None);
        assert!(capture.handle_message_with(&msg, || EDITOR, |_| false, |_| 0));
        assert_eq!(capture.take_external(2), Some(0x58));
    }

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
    fn registered_chords_can_yield_to_an_armed_slot() {
        const EDITOR: isize = 606;
        const OTHER: isize = 707;
        let capture = WindowKeyCapture::default();
        capture.attach(EDITOR, egui::Context::default());
        let dispatch = |hwnd, front, vk, flags| {
            let msg = MSG {
                hwnd: HWND(hwnd as *mut _),
                message: RECORD_SHORTCUT_KEY_MESSAGE,
                wParam: WPARAM(vk),
                lParam: LPARAM(flags),
                ..Default::default()
            };
            capture.handle_message_with(&msg, || front, |_| false, |_| unreachable!())
        };
        assert!(!dispatch(EDITOR, EDITOR, 0x5A, 0));
        assert!(capture.arm_in_window(0, EDITOR));
        assert!(!dispatch(OTHER, EDITOR, 0x5A, 0));
        assert!(dispatch(EDITOR, EDITOR, 0x5A, 0));
        assert!(!dispatch(EDITOR, EDITOR, 0x5A, 0));
        let config = RwLock::new(Config::default());
        capture.apply_result(&config);
        assert_eq!(config.read().keys[0].vk_code, 0x5A);

        assert!(capture.arm_in_window(1, EDITOR));
        assert!(dispatch(EDITOR, EDITOR, 0x20, ALT_CONTEXT));
        assert_eq!(capture.active_slot(), None);
        capture.apply_result(&config);
        assert_eq!(config.read().keys[1].vk_code, 0);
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
        let dispatch = |msg: &MSG| capture.handle_message_with(msg, || EDITOR, |_| false, |_| 0);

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
            capture.handle_message_with(&msg, || EDITOR, |_| false, |_| 0)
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
