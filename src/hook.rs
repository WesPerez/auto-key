use crate::hotkey::{is_modifier, normalize_vk, VK_ALT, VK_CONTROL};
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
    profiles: ProfileHandle,
    bound_window: Arc<window::WindowBinding>,
    actions: Sender<HookAction>,
    input: KeyboardState,
    right_drag: Option<POINT>,
}

enum HookAction {
    Bind(Option<isize>),
    Toggle,
}

impl HookAction {
    // Binding and the next Alt release are observed by one hook thread. Keep
    // that order through validation, the binding change and the subsequent Toggle.
    fn dispatch(self, commands: &Sender<AppCommand>, bind: impl FnOnce(Option<isize>) -> bool) {
        let command = match self {
            Self::Toggle => {
                crate::alt_diagnostics::record("release=accepted");
                AppCommand::ToggleRunning
            }
            Self::Bind(candidate) if bind(candidate) => AppCommand::BindingChanged,
            Self::Bind(_) => return,
        };
        if commands.send(command).is_err() && command == AppCommand::ToggleRunning {
            crate::alt_diagnostics::record("engine=unavailable");
        }
    }
}

#[derive(Default)]
struct KeyboardState {
    // Only recognized shortcut keys can be swallowed. Alt and the other
    // modifiers must reach Windows unchanged.
    suppressed: Vec<SuppressedKey>,
    pressed: Vec<u16>,
    combo_held: Vec<(u16, u64)>,
    repeat_shortcut_held: bool,
    alt: Option<Result<Foreground, AltSkip>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Foreground {
    hwnd: isize,
    pid: u32,
}

impl Foreground {
    fn at(hwnd: isize) -> Self {
        let mut pid = 0;
        if hwnd != 0 {
            unsafe { GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid)) };
        }
        Self { hwnd, pid }
    }

    fn same_app(self, other: Self) -> bool {
        if self.pid != 0 && other.pid != 0 {
            self.pid == other.pid
        } else {
            self.hwnd != 0 && self.hwnd == other.hwnd
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AltSkip {
    Chord,
    Recording,
    NoForeground,
    ForegroundChanged,
    MissingDown,
}

impl AltSkip {
    fn trace(self) -> &'static str {
        match self {
            Self::Chord => "release=other_input",
            Self::Recording => "release=recording",
            Self::NoForeground => "release=no_foreground",
            Self::ForegroundChanged => "release=foreground_changed",
            Self::MissingDown => "release=missing_down",
        }
    }
}

struct SuppressedKey {
    key: u16,
    foreground: isize,
    timestamp: u32,
}

impl KeyboardState {
    fn combo_release(&mut self, key: u16) -> Option<u64> {
        let pos = self.combo_held.iter().position(|(held, _)| *held == key)?;
        Some(self.combo_held.swap_remove(pos).1)
    }

    fn repeat_shortcut_down(
        &mut self,
        key: u16,
        first_press: bool,
        chord: impl FnOnce() -> bool,
        toggle: impl FnOnce(),
    ) -> bool {
        if key != VK_Z {
            return false;
        }
        if self.repeat_shortcut_held {
            return true;
        }
        if first_press && chord() {
            self.repeat_shortcut_held = true;
            toggle();
            return true;
        }
        false
    }

    fn repeat_shortcut_up(&mut self, key: u16) -> bool {
        key == VK_Z && std::mem::take(&mut self.repeat_shortcut_held)
    }

    fn cancel_alt(&mut self) {
        if matches!(self.alt, Some(Ok(_))) {
            self.alt = Some(Err(AltSkip::Chord));
        }
    }

    fn alt_down(&mut self, first_press: bool, other_input_down: bool, foreground: Foreground) {
        if first_press {
            self.alt = Some(if other_input_down {
                Err(AltSkip::Chord)
            } else if foreground.hwnd == 0 {
                Err(AltSkip::NoForeground)
            } else {
                Ok(foreground)
            });
        }
    }

    fn alt_up(&mut self, foreground: Foreground) -> Result<(), AltSkip> {
        let start = self.alt.take().unwrap_or(Err(AltSkip::MissingDown))?;
        if foreground.hwnd == 0 {
            Err(AltSkip::NoForeground)
        } else if start.same_app(foreground) {
            Ok(())
        } else {
            Err(AltSkip::ForegroundChanged)
        }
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
        // Only completed selection gestures and accepted Alt releases enter this
        // FIFO. A pending binding check must not drop a later Start/Stop.
        let (action_tx, action_rx) = mpsc::channel::<HookAction>();
        let binding_worker_window = bound_window.clone();
        let bindings = thread::Builder::new()
            .name("window-binding".to_owned())
            .spawn(move || {
                while let Ok(action) = action_rx.recv() {
                    action.dispatch(&command_sender, |candidate| {
                        let result = candidate
                            .ok_or_else(|| anyhow!("无法读取鼠标位置"))
                            .and_then(|hwnd| binding_worker_window.bind_candidate(hwnd));
                        match result {
                            Ok(snapshot) => {
                                let title = snapshot.target().title();
                                *status.write() = if title.is_empty() {
                                    format!("已绑定窗口 {:#x}", snapshot.target().hwnd())
                                } else {
                                    format!("已绑定: {title}")
                                };
                                true
                            }
                            Err(error) => {
                                *status.write() = format!("未更改绑定窗口: {error}");
                                false
                            }
                        }
                    });
                }
            })?;

        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let hooks = thread::Builder::new()
            .name(crate::stealth::random_thread_name())
            .spawn(move || {
                HOOK_STATE.with(|state| {
                    *state.borrow_mut() = Some(HookState {
                        profiles: profile_handle,
                        bound_window,
                        actions: action_tx,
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
        crate::resident::settings_changed();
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
    crate::resident::settings_changed();
    crate::alt_diagnostics::record(if keyboard.is_some() {
        "hook=installed"
    } else {
        "hook=unavailable"
    });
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
            if key == VK_LEFT_ALT && !is_down {
                crate::alt_diagnostics::record("release=injected_ignored");
            }
            if is_down {
                crate::rapid_fire::injected_down(key);
                self.input.cancel_alt();
            }
            return false;
        }

        if !is_down {
            let combo = self.input.combo_release(key);
            if let Some(capture) = combo {
                crate::rapid_fire::capture_combo_up(key, capture);
            } else {
                crate::rapid_fire::observe(key, false);
            }
            let shortcut = self.input.repeat_shortcut_up(key);
            let swallowed = self.input.release(key);
            if key == VK_LEFT_ALT {
                let foreground = foreground_window();
                let decision = self.input.alt_up(Foreground::at(foreground));
                match decision {
                    Ok(()) if recording_in(foreground) => {
                        crate::alt_diagnostics::record(AltSkip::Recording.trace())
                    }
                    Ok(()) => {
                        if self.actions.send(HookAction::Toggle).is_err() {
                            crate::alt_diagnostics::record("release=queue_unavailable");
                        }
                    }
                    Err(reason) => crate::alt_diagnostics::record(reason.trace()),
                }
            }
            return swallowed || shortcut || combo.is_some();
        }

        let first_press = !self.input.pressed.contains(&key);
        if first_press {
            self.input.pressed.push(key);
        }
        if key != VK_LEFT_ALT {
            self.input.cancel_alt();
        }

        // Keep repeats of a captured physical key paired with its original
        // down, even if the foreground or enabled profile has since changed.
        if self.input.combo_held.iter().any(|(held, _)| *held == key) {
            return true;
        }
        let needs_foreground =
            !self.input.suppressed.is_empty() || matches!(normalized, VK_ALT | VK_SPACE | VK_Z);
        let foreground = if needs_foreground {
            foreground_window()
        } else {
            0
        };
        if self.input.repeat_shortcut_down(
            key,
            key == VK_Z && first_press && !key_is_down(key),
            || {
                !recording_in(foreground)
                    && ctrl_is_down()
                    && !alt_is_down(event)
                    && (key_is_down(0xA0) || key_is_down(0xA1))
                    && !key_is_down(0x5B)
                    && !key_is_down(0x5C)
            },
            || {
                crate::resident::toggle_master();
            },
        ) {
            return true;
        }
        if first_press && crate::resident::master_enabled() {
            if let Some(capture) = crate::rapid_fire::capture_combo_down(
                key,
                || {
                    if needs_foreground {
                        foreground
                    } else {
                        foreground_window()
                    }
                },
                || {
                    !key_is_down(key)
                        && !ctrl_is_down()
                        && !alt_is_down(event)
                        && !other_shortcut_modifier_down()
                },
            ) {
                self.input.combo_held.push((key, capture));
                return true;
            }
        }
        crate::rapid_fire::observe(key, true);
        if recording_in(foreground) {
            if key == VK_LEFT_ALT {
                self.input.alt = Some(Err(AltSkip::Recording));
            } else {
                self.input.cancel_alt();
            }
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
            if first_press {
                crate::alt_diagnostics::record("press=received");
                let other_input_down =
                    self.input
                        .other_input_down(key, false, false, true, key_is_down);
                self.input
                    .alt_down(true, other_input_down, Foreground::at(foreground));
            }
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
                self.actions.send(HookAction::Bind(candidate)).is_ok()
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
                return true;
            }
        }
        // Windows consumes a registered profile shortcut after this hook.
        let native_profile_shortcut = normalized == VK_Z
            && NATIVE_CONFIG_HOTKEY.load(Ordering::Acquire)
            && ctrl_is_down()
            && !alt_is_down(event)
            && !other_shortcut_modifier_down();
        if !is_modifier(key) && !native_profile_shortcut {
            self.bound_window.observe_physical_down(key, || {
                // The callback runs before Windows applies this event. An
                // already-down key here is an OS repeat, not a new press.
                if key_is_down(key) {
                    return 0;
                }
                if needs_foreground {
                    foreground
                } else {
                    foreground_window()
                }
            });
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

fn other_shortcut_modifier_down() -> bool {
    [0xA0, 0xA1, 0x5B, 0x5C].into_iter().any(key_is_down)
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
            if let Some(point) = right_drag_release(&mut state.right_drag, message, event.pt) {
                let _ = state
                    .actions
                    .send(HookAction::Bind(Some(window_at_point(point))));
            }
        });
    }
    CallNextHookEx(None, code, w_param, l_param)
}

fn right_drag_release(start: &mut Option<POINT>, message: u32, point: POINT) -> Option<POINT> {
    match message {
        WM_RBUTTONDOWN => {
            *start = Some(point);
            None
        }
        WM_RBUTTONUP => start
            .take()
            .filter(|&start| is_binding_drag(start, point))
            .map(|_| point),
        _ => None,
    }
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

    fn focus(hwnd: isize, pid: u32) -> Foreground {
        Foreground { hwnd, pid }
    }

    #[test]
    fn solo_alt_fires_once_across_windows_of_one_app_but_not_between_apps() {
        let mut input = KeyboardState::default();
        let main = focus(101, 12);
        let popup = focus(202, 12);
        let other = focus(303, 13);
        assert_eq!(input.alt_up(main), Err(AltSkip::MissingDown));
        input.alt_down(true, false, main);
        input.alt_down(false, false, main);
        assert_eq!(input.alt_up(popup), Ok(()));
        assert_eq!(input.alt_up(popup), Err(AltSkip::MissingDown));
        input.alt_down(true, false, main);
        assert_eq!(input.alt_up(other), Err(AltSkip::ForegroundChanged));
        input.alt_down(true, false, main);
        assert_eq!(input.alt_up(focus(0, 0)), Err(AltSkip::NoForeground));
        input.alt_down(true, false, focus(0, 0));
        assert_eq!(input.alt_up(main), Err(AltSkip::NoForeground));
        input.alt_down(true, false, focus(101, 0));
        assert_eq!(input.alt_up(focus(202, 0)), Err(AltSkip::ForegroundChanged));
        input.alt_down(true, false, focus(101, 0));
        assert_eq!(input.alt_up(main), Ok(()));
    }

    #[test]
    fn a_new_physical_press_replaces_state_from_a_missing_release() {
        let mut input = KeyboardState::default();
        let main = focus(101, 12);
        let other = focus(303, 13);
        input.alt_down(true, true, main);
        input.alt_down(true, false, other);
        assert_eq!(input.alt_up(other), Ok(()));
        input.alt_down(true, false, other);
        input.alt_down(true, true, other);
        assert_eq!(input.alt_up(other), Err(AltSkip::Chord));
    }

    #[test]
    fn combinations_and_repeats_do_not_turn_into_solo_alt() {
        let mut input = KeyboardState::default();
        let main = focus(101, 12);
        input.alt_down(true, false, main);
        input.cancel_alt();
        input.alt_down(false, false, main);
        assert_eq!(input.alt_up(focus(202, 12)), Err(AltSkip::Chord));
        input.alt_down(true, true, main);
        assert_eq!(input.alt_up(main), Err(AltSkip::Chord));
    }

    #[test]
    fn alt_after_a_slow_binding_reaches_engine_after_the_binding_change() {
        use std::time::Duration;
        let (actions, incoming) = mpsc::channel::<HookAction>();
        let (engine, received) = mpsc::channel();
        let (started, wait_started) = mpsc::channel();
        let (proceed, wait_proceed) = mpsc::channel();
        let worker = thread::spawn(move || {
            for action in incoming {
                action.dispatch(&engine, |candidate| {
                    assert_eq!(candidate, Some(42));
                    started.send(()).unwrap();
                    wait_proceed.recv_timeout(Duration::from_secs(3)).unwrap();
                    true
                });
            }
        });
        actions.send(HookAction::Bind(Some(42))).unwrap();
        wait_started.recv_timeout(Duration::from_secs(3)).unwrap();
        actions.send(HookAction::Toggle).unwrap();
        assert_eq!(received.try_recv(), Err(mpsc::TryRecvError::Empty));
        proceed.send(()).unwrap();
        drop(actions);
        worker.join().unwrap();
        assert_eq!(
            received.into_iter().collect::<Vec<_>>(),
            [AppCommand::BindingChanged, AppCommand::ToggleRunning]
        );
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
        assert!(!input.release(0x58));
    }

    #[test]
    fn ctrl_shift_z_toggles_once_per_hold_and_yields_to_recording() {
        let mut input = KeyboardState::default();
        let mut toggles = 0;
        let mut toggle = || toggles += 1;

        // An armed recording owns this chord.
        assert!(!input.repeat_shortcut_down(VK_Z, true, || false, &mut toggle));
        assert!(!input.repeat_shortcut_up(VK_Z));

        assert!(input.repeat_shortcut_down(VK_Z, true, || true, &mut toggle));
        assert!(input.repeat_shortcut_down(VK_Z, false, || false, &mut toggle));
        assert!(!input.repeat_shortcut_down(0x58, true, || true, &mut toggle));
        assert!(!input.repeat_shortcut_up(0x58));
        assert!(input.repeat_shortcut_up(VK_Z));
        assert!(!input.repeat_shortcut_up(VK_Z));
        assert!(input.repeat_shortcut_down(VK_Z, true, || true, &mut toggle));
        assert_eq!(toggles, 2);
    }

    #[test]
    fn mouse_only_right_drag_selects_release_point_without_turning_clicks_into_bindings() {
        let mut start = None;
        let origin = POINT { x: -200, y: 10 };
        let near = POINT { x: -193, y: 10 };
        let destination = POINT { x: -192, y: 10 };
        assert_eq!(
            right_drag_release(&mut start, WM_RBUTTONUP, destination),
            None
        );

        assert_eq!(right_drag_release(&mut start, WM_RBUTTONDOWN, origin), None);
        assert_eq!(right_drag_release(&mut start, WM_RBUTTONUP, near), None);

        assert_eq!(right_drag_release(&mut start, WM_RBUTTONDOWN, origin), None);
        assert_eq!(
            right_drag_release(&mut start, WM_MOUSEMOVE, destination),
            None
        );
        assert_eq!(
            right_drag_release(&mut start, WM_RBUTTONUP, destination),
            Some(destination)
        );
        assert_eq!(
            right_drag_release(&mut start, WM_RBUTTONUP, destination),
            None
        );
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
