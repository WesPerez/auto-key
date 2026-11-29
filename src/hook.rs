use crate::hotkey::{normalize_vk, VK_ALT, VK_CONTROL};
use crate::key_capture::recording_in;
use crate::profiles::ProfileHandle;
use crate::{window, AppCommand};
use anyhow::{anyhow, Result};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, MOD_CONTROL, MOD_NOREPEAT,
};
use windows::Win32::UI::WindowsAndMessaging::*;

const NEXT_CONFIG_HOTKEY_ID: i32 = 1;
const RIGHT_DRAG_THRESHOLD_SQUARED: i64 = 64;
// Longer than the configured Windows repeat delay and rate. If we miss a
// release, do not keep treating all future presses as repeats indefinitely.
const MAX_REPEAT_GAP_MS: u32 = 2000;
const VK_LEFT_ALT: u16 = 0xA4;
const VK_LEFT_CTRL: u16 = 0xA2;
const VK_RIGHT_CTRL: u16 = 0xA3;
const VK_SPACE: u16 = 0x20;
const VK_Z: u16 = 0x5A;

static KEYBOARD_AVAILABLE: AtomicBool = AtomicBool::new(false);
static MOUSE_AVAILABLE: AtomicBool = AtomicBool::new(false);
static NATIVE_CONFIG_HOTKEY: AtomicBool = AtomicBool::new(false);

thread_local! {
    // Low level hooks are delivered on the thread which installed them.
    static HOOK_STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

struct HookState {
    commands: Sender<AppCommand>,
    profiles: ProfileHandle,
    bindings: mpsc::SyncSender<Option<isize>>,
    input: KeyboardState,
    right_drag: Option<POINT>,
}

#[derive(Default)]
struct KeyboardState {
    // Only recognized shortcut keys can be swallowed. Alt and the other
    // modifiers must reach Windows unchanged.
    suppressed: Vec<SuppressedKey>,
    pressed: Vec<u16>,
    solo_alt_foreground: Option<isize>,
}

struct SuppressedKey {
    key: u16,
    foreground: isize,
    timestamp: u32,
}

impl KeyboardState {
    fn cancel_alt(&mut self) {
        self.solo_alt_foreground = None;
    }

    fn alt_down(&mut self, first_press: bool, other_input_down: bool, foreground: isize) {
        if first_press {
            self.solo_alt_foreground = (!other_input_down && foreground != 0).then_some(foreground);
        }
    }

    fn alt_up(&mut self, foreground: isize) -> bool {
        self.solo_alt_foreground.take() == Some(foreground)
    }

    fn repeat_is_suppressed(&mut self, key: u16, foreground: isize, timestamp: u32) -> bool {
        self.suppressed.retain(|entry| {
            entry.foreground == foreground
                && timestamp.wrapping_sub(entry.timestamp) < MAX_REPEAT_GAP_MS
        });
        if let Some(entry) = self.suppressed.iter_mut().find(|entry| entry.key == key) {
            entry.timestamp = timestamp;
            true
        } else {
            false
        }
    }

    fn release(&mut self, key: u16) -> bool {
        self.pressed.retain(|pressed| *pressed != key);
        let count = self.suppressed.len();
        self.suppressed.retain(|entry| entry.key != key);
        self.suppressed.len() != count
    }

    fn other_input_down(
        &mut self,
        key: u16,
        allow_ctrl: bool,
        allow_alt: bool,
        include_mouse: bool,
        key_is_down: impl Fn(u16) -> bool,
    ) -> bool {
        // Ordinary keys primarily come from input observed by this hook.
        // Query their current state, discarding any stale entries. Always
        // inspect both physical sides of each system modifier; the generic
        // Alt virtual key would count Left Alt again.
        self.pressed
            .retain(|pressed| *pressed == key || key_is_down(*pressed));
        self.pressed
            .iter()
            .copied()
            .chain([
                0xA0,
                0xA1,
                VK_LEFT_CTRL,
                VK_RIGHT_CTRL,
                VK_LEFT_ALT,
                0xA5,
                0x5B,
                0x5C,
            ])
            .chain(
                [0x01, 0x02, 0x04, 0x05, 0x06]
                    .into_iter()
                    .filter(|_| include_mouse),
            )
            .any(|other| {
                if other == key {
                    return false;
                }
                match normalize_vk(other) {
                    VK_CONTROL if allow_ctrl => false,
                    VK_ALT if allow_alt => false,
                    _ => key_is_down(other),
                }
            })
    }
}

pub struct GlobalHooks {
    thread_id: u32,
    hooks: Option<JoinHandle<()>>,
    bindings: Option<JoinHandle<()>>,
}

impl GlobalHooks {
    pub fn install(
        command_sender: Sender<AppCommand>,
        profile_handle: ProfileHandle,
        bound_window: Arc<window::WindowBinding>,
        status: Arc<parking_lot::RwLock<String>>,
    ) -> Result<Self> {
        // Hooks capture the candidate handle only for the binding gestures.
        // Opening the process and validating its identity belong to the
        // worker; it won't resolve the pointer to a different window later.
        let (binding_tx, binding_rx) = mpsc::sync_channel::<Option<isize>>(8);
        let bind_commands = command_sender.clone();
        let bindings = thread::Builder::new()
            .name("window-binding".to_owned())
            .spawn(move || {
                while let Ok(candidate) = binding_rx.recv() {
                    let result = candidate
                        .ok_or_else(|| anyhow!("无法读取鼠标位置"))
                        .and_then(|hwnd| bound_window.bind_candidate(hwnd));
                    match result {
                        Ok(snapshot) => {
                            let _ = bind_commands.send(AppCommand::Stop);
                            let title = snapshot.target().title();
                            *status.write() = if title.is_empty() {
                                format!("已绑定窗口 {:#x}", snapshot.target().hwnd())
                            } else {
                                format!("已绑定: {title}")
                            };
                        }
                        Err(error) => {
                            *status.write() = format!("未更改绑定窗口: {error}");
                        }
                    }
                }
            })?;

        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let hooks = thread::Builder::new()
            .name(crate::stealth::random_thread_name())
            .spawn(move || {
                HOOK_STATE.with(|state| {
                    *state.borrow_mut() = Some(HookState {
                        commands: command_sender,
                        profiles: profile_handle,
                        bindings: binding_tx,
                        input: KeyboardState::default(),
                        right_drag: None,
                    });
                });

                let thread_id = unsafe { GetCurrentThreadId() };
                let mut message = MSG::default();
                let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
                let mut installed = install_hooks();
                if installed.keyboard.is_none()
                    && installed.mouse.is_none()
                    && !installed.profile_registered
                {
                    let _ = ready_tx.send(Err("无法安装全局输入快捷键"));
                } else if ready_tx.send(Ok(thread_id)).is_ok() {
                    let mut retried = false;
                    loop {
                        let result = unsafe { GetMessageW(&mut message, None, 0, 0) }.0;
                        if result == 0 {
                            break;
                        }
                        if result < 0 {
                            crate::logging::log_error(
                                "hook_message_loop",
                                &windows::core::Error::from_win32(),
                            );
                            // An error in the message pump is detectable. Give
                            // the same queue a fresh registration once.
                            if retried {
                                break;
                            }
                            retried = true;
                            drop(installed);
                            installed = install_hooks();
                            continue;
                        }
                        if message.message == WM_HOTKEY
                            && message.wParam.0 == NEXT_CONFIG_HOTKEY_ID as usize
                        {
                            with_hook_state(|state| state.handle_native_profile_shortcut());
                        } else {
                            unsafe {
                                let _ = TranslateMessage(&message);
                                DispatchMessageW(&message);
                            }
                        }
                    }
                }
                HOOK_STATE.with(|state| *state.borrow_mut() = None);
                crate::logging::log_event("global_hooks", "message loop stopped");
            });

        let hooks = match hooks {
            Ok(hooks) => hooks,
            Err(error) => {
                let _ = bindings.join();
                return Err(error.into());
            }
        };
        let ready = ready_rx.recv();
        match ready {
            Ok(Ok(thread_id)) => Ok(Self {
                thread_id,
                hooks: Some(hooks),
                bindings: Some(bindings),
            }),
            unsuccessful => {
                let _ = hooks.join();
                let _ = bindings.join();
                Err(match unsuccessful {
                    Ok(Err(error)) => anyhow!(error),
                    Err(error) => error.into(),
                    Ok(Ok(_)) => unreachable!(),
                })
            }
        }
    }

    /// Reports installation and message-thread health. Windows does not tell
    /// a process when an over-budget low level callback is silently removed.
    pub fn keyboard_available() -> bool {
        KEYBOARD_AVAILABLE.load(Ordering::Acquire)
    }

    pub fn profile_shortcut_available() -> bool {
        NATIVE_CONFIG_HOTKEY.load(Ordering::Acquire) || Self::keyboard_available()
    }

    pub fn mouse_available() -> bool {
        MOUSE_AVAILABLE.load(Ordering::Acquire)
    }
}

impl Drop for GlobalHooks {
    fn drop(&mut self) {
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(hooks) = self.hooks.take() {
            let _ = hooks.join();
        }
        if let Some(bindings) = self.bindings.take() {
            let _ = bindings.join();
        }
    }
}

struct InstalledHooks {
    keyboard: Option<HHOOK>,
    mouse: Option<HHOOK>,
    profile_registered: bool,
}

impl Drop for InstalledHooks {
    fn drop(&mut self) {
        KEYBOARD_AVAILABLE.store(false, Ordering::Release);
        MOUSE_AVAILABLE.store(false, Ordering::Release);
        NATIVE_CONFIG_HOTKEY.store(false, Ordering::Release);
        unsafe {
            if let Some(keyboard) = self.keyboard {
                let _ = UnhookWindowsHookEx(keyboard);
            }
            if let Some(mouse) = self.mouse {
                let _ = UnhookWindowsHookEx(mouse);
            }
            if self.profile_registered {
                let _ = UnregisterHotKey(None, NEXT_CONFIG_HOTKEY_ID);
            }
        }
    }
}

fn install_hooks() -> InstalledHooks {
    with_hook_state(|state| {
        state.input = KeyboardState::default();
        state.right_drag = None;
    });
    let (keyboard, mouse) = unsafe {
        match GetModuleHandleW(None) {
            Ok(module) => (
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0)
                    .map_err(|error| crate::logging::log_error("keyboard_hook", &error))
                    .ok(),
                SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0)
                    .map_err(|error| crate::logging::log_error("mouse_hook", &error))
                    .ok(),
            ),
            Err(error) => {
                crate::logging::log_error("global_hooks", &error);
                (None, None)
            }
        }
    };
    let profile_registered = match unsafe {
        RegisterHotKey(
            None,
            NEXT_CONFIG_HOTKEY_ID,
            MOD_CONTROL | MOD_NOREPEAT,
            u32::from(VK_Z),
        )
    } {
        Ok(()) => {
            crate::logging::log_event("global_hooks", "Ctrl+Z registered with MOD_NOREPEAT");
            true
        }
        Err(error) => {
            crate::logging::log_error("register_ctrl_z", &error);
            if keyboard.is_some() {
                crate::logging::log_event("global_hooks", "Ctrl+Z uses keyboard hook fallback");
            }
            false
        }
    };
    KEYBOARD_AVAILABLE.store(keyboard.is_some(), Ordering::Release);
    MOUSE_AVAILABLE.store(mouse.is_some(), Ordering::Release);
    NATIVE_CONFIG_HOTKEY.store(profile_registered, Ordering::Release);
    InstalledHooks {
        keyboard,
        mouse,
        profile_registered,
    }
}

fn with_hook_state<T>(action: impl FnOnce(&mut HookState) -> T) -> Option<T> {
    HOOK_STATE.with(|slot| {
        slot.try_borrow_mut()
            .ok()
            .and_then(|mut state| state.as_mut().map(action))
    })
}

unsafe extern "system" fn keyboard_proc(code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if code >= 0 && l_param.0 != 0 {
        let event = &*(l_param.0 as *const KBDLLHOOKSTRUCT);
        if matches!(
            w_param.0 as u32,
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP
        ) && with_hook_state(|state| state.handle_keyboard(event, w_param.0 as u32))
            .unwrap_or(false)
        {
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, w_param, l_param)
}

impl HookState {
    fn handle_native_profile_shortcut(&self) {
        if !recording_in(foreground_window()) {
            self.profiles.request_next();
        }
    }

    fn handle_keyboard(&mut self, event: &KBDLLHOOKSTRUCT, message: u32) -> bool {
        let key = physical_vk(event);
        let normalized = normalize_vk(key);
        let is_down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
        let injected = event.flags.0 & LLKHF_INJECTED.0 != 0;
        if injected {
            if is_down {
                self.input.cancel_alt();
            }
            return false;
        }

        if !is_down {
            let swallowed = self.input.release(key);
            if matches!(key, VK_LEFT_CTRL | VK_RIGHT_CTRL) {
                let other_ctrl = if key == VK_LEFT_CTRL {
                    VK_RIGHT_CTRL
                } else {
                    VK_LEFT_CTRL
                };
                if !key_is_down(other_ctrl) {
                    self.right_drag = None;
                }
            }
            if key == VK_LEFT_ALT {
                let foreground = foreground_window();
                let solo = self.input.alt_up(foreground);
                if solo && !recording_in(foreground) {
                    let _ = self.commands.send(AppCommand::ToggleRunning);
                }
            }
            return swallowed;
        }

        if !self.input.pressed.contains(&key) {
            self.input.pressed.push(key);
        }
        if key != VK_LEFT_ALT {
            self.input.cancel_alt();
        }

        let needs_foreground =
            !self.input.suppressed.is_empty() || matches!(normalized, VK_ALT | VK_SPACE | VK_Z);
        let foreground = if needs_foreground {
            foreground_window()
        } else {
            0
        };
        if recording_in(foreground) {
            self.input.cancel_alt();
            return false;
        }
        if self.input.repeat_is_suppressed(key, foreground, event.time) {
            return true;
        }

        if key == VK_LEFT_ALT {
            // Windows has not yet updated the async state for this callback's
            // event. Read the current physical state instead of trusting that
            // we saw every prior key-up (e.g. across a desktop transition).
            let first_press = !key_is_down(key);
            let other_input_down = first_press
                && self
                    .input
                    .other_input_down(key, false, false, true, key_is_down);
            self.input
                .alt_down(first_press, other_input_down, foreground);
            return false;
        }

        if (normalized == VK_SPACE
            || normalized == VK_Z && !NATIVE_CONFIG_HOTKEY.load(Ordering::Acquire))
            && !key_is_down(key)
            && ctrl_is_down()
            && !self
                .input
                .other_input_down(key, true, normalized == VK_SPACE, false, key_is_down)
        {
            let handled = if normalized == VK_SPACE && alt_is_down(event) {
                let mut point = POINT::default();
                let candidate = unsafe { GetCursorPos(&mut point) }
                    .ok()
                    .map(|()| window_at_point(point));
                self.bindings.try_send(candidate).is_ok()
            } else if normalized == VK_Z {
                self.profiles.request_next()
            } else {
                false
            };
            if handled {
                self.input.suppressed.push(SuppressedKey {
                    key,
                    foreground,
                    timestamp: event.time,
                });
            }
            return handled;
        }
        false
    }
}

fn foreground_window() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

fn window_at_point(point: POINT) -> isize {
    unsafe { WindowFromPoint(point).0 as isize }
}

fn key_is_down(key: u16) -> bool {
    unsafe { GetAsyncKeyState(i32::from(key)) < 0 }
}

fn ctrl_is_down() -> bool {
    key_is_down(VK_LEFT_CTRL) || key_is_down(VK_RIGHT_CTRL)
}

fn alt_is_down(event: &KBDLLHOOKSTRUCT) -> bool {
    event.flags.0 & LLKHF_ALTDOWN.0 != 0 || key_is_down(VK_LEFT_ALT) || key_is_down(0xA5)
}

fn physical_vk(event: &KBDLLHOOKSTRUCT) -> u16 {
    let raw = event.vkCode as u16;
    let extended = event.flags.0 & LLKHF_EXTENDED.0 != 0;
    match raw {
        0x10 if event.scanCode == 0x36 => 0xA1,
        0x10 => 0xA0,
        0x11 if extended => VK_RIGHT_CTRL,
        0x11 => VK_LEFT_CTRL,
        0x12 if extended => 0xA5,
        0x12 => VK_LEFT_ALT,
        _ => raw,
    }
}

unsafe extern "system" fn mouse_proc(code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if code >= 0 && l_param.0 != 0 {
        let event = &*(l_param.0 as *const MSLLHOOKSTRUCT);
        let message = w_param.0 as u32;
        with_hook_state(|state| {
            if matches!(
                message,
                WM_LBUTTONDOWN
                    | WM_RBUTTONDOWN
                    | WM_MBUTTONDOWN
                    | WM_XBUTTONDOWN
                    | WM_MOUSEWHEEL
                    | WM_MOUSEHWHEEL
            ) {
                state.input.cancel_alt();
            }
            match message {
                WM_RBUTTONDOWN => {
                    state.right_drag = ctrl_is_down().then_some(event.pt);
                }
                WM_RBUTTONUP => {
                    if let Some(start) = state.right_drag.take() {
                        if ctrl_is_down() && is_binding_drag(start, event.pt) {
                            let _ = state.bindings.try_send(Some(window_at_point(event.pt)));
                        }
                    }
                }
                _ => {}
            }
        });
    }
    CallNextHookEx(None, code, w_param, l_param)
}

fn is_binding_drag(start: POINT, end: POINT) -> bool {
    let dx = i64::from(end.x) - i64::from(start.x);
    let dy = i64::from(end.y) - i64::from(start.y);
    // Saturation covers the full i32 coordinate range.
    dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy)) >= RIGHT_DRAG_THRESHOLD_SQUARED
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyboard_event(vk: u32, scan_code: u32, extended: bool) -> KBDLLHOOKSTRUCT {
        KBDLLHOOKSTRUCT {
            vkCode: vk,
            scanCode: scan_code,
            flags: if extended {
                LLKHF_EXTENDED
            } else {
                KBDLLHOOKSTRUCT_FLAGS(0)
            },
            time: 0,
            dwExtraInfo: 0,
        }
    }

    #[test]
    fn maps_generic_modifiers_to_physical_sides() {
        assert_eq!(physical_vk(&keyboard_event(0x10, 0x2A, false)), 0xA0);
        assert_eq!(physical_vk(&keyboard_event(0x10, 0x36, false)), 0xA1);
        assert_eq!(
            physical_vk(&keyboard_event(0x11, 0x1D, false)),
            VK_LEFT_CTRL
        );
        assert_eq!(
            physical_vk(&keyboard_event(0x11, 0x1D, true)),
            VK_RIGHT_CTRL
        );
        assert_eq!(physical_vk(&keyboard_event(0x12, 0x38, false)), VK_LEFT_ALT);
        assert_eq!(physical_vk(&keyboard_event(0x12, 0x38, true)), 0xA5);
    }

    #[test]
    fn solo_alt_fires_once_and_requires_same_foreground_window() {
        let mut input = KeyboardState::default();
        assert!(!input.alt_up(1));
        input.alt_down(true, false, 1);
        input.alt_down(false, false, 1);
        assert!(input.alt_up(1));
        assert!(!input.alt_up(1));
        input.alt_down(true, false, 1);
        assert!(!input.alt_up(2));
    }

    #[test]
    fn a_new_physical_press_replaces_state_from_a_missing_release() {
        let mut input = KeyboardState::default();
        input.alt_down(true, true, 1);
        input.alt_down(true, false, 2);
        assert!(input.alt_up(2));
        input.alt_down(true, false, 2);
        input.alt_down(true, true, 2);
        assert!(!input.alt_up(2));
    }

    #[test]
    fn combinations_and_repeats_do_not_turn_into_solo_alt() {
        let mut input = KeyboardState::default();
        input.alt_down(true, false, 1);
        input.cancel_alt();
        input.alt_down(false, false, 1);
        assert!(!input.alt_up(1));
        input.alt_down(true, true, 1);
        assert!(!input.alt_up(1));
    }

    #[test]
    fn stale_keys_do_not_cancel_alt_and_live_modifiers_still_do() {
        let mut input = KeyboardState {
            pressed: vec![0x09, VK_LEFT_CTRL],
            ..KeyboardState::default()
        };
        assert!(!input.other_input_down(VK_LEFT_ALT, false, false, true, |_| false));
        assert!(input.pressed.is_empty());
        assert!(input.other_input_down(VK_LEFT_ALT, false, false, true, |key| key == VK_RIGHT_CTRL));
        assert!(input.other_input_down(VK_LEFT_ALT, false, false, true, |key| key == 0x02));
    }

    #[test]
    fn suppressed_shortcut_keys_recover_after_focus_loss_or_missing_release() {
        let mut input = KeyboardState::default();
        input.suppressed.push(SuppressedKey {
            key: VK_Z,
            foreground: 1,
            timestamp: u32::MAX - 10,
        });
        assert!(input.repeat_is_suppressed(VK_Z, 1, 10));
        assert!(!input.repeat_is_suppressed(VK_Z, 2, 20));
        input.suppressed.push(SuppressedKey {
            key: VK_Z,
            foreground: 1,
            timestamp: 30,
        });
        assert!(!input.repeat_is_suppressed(VK_Z, 1, 30 + MAX_REPEAT_GAP_MS));
        assert!(!input.release(VK_Z));
    }

    #[test]
    fn binding_drag_threshold_works_at_negative_screen_coordinates() {
        let start = POINT { x: -200, y: 10 };
        assert!(!is_binding_drag(start, POINT { x: -193, y: 10 }));
        assert!(is_binding_drag(start, POINT { x: -192, y: 10 }));
        assert!(is_binding_drag(
            start,
            POINT {
                x: i32::MAX,
                y: i32::MIN
            }
        ));
    }
}
