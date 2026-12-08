use crate::hotkey::is_modifier;
use crate::key_capture::{recording_in, RECORD_SHORTCUT_KEY_MESSAGE};
use crate::profiles::ProfileHandle;
use crate::{window, AppCommand};
use anyhow::{anyhow, Result};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL,
    MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
};
use windows::Win32::UI::WindowsAndMessaging::*;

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
static INPUT_THREAD: AtomicU32 = AtomicU32::new(0);
const RECOVER_RAW_UP: u32 = WM_APP + 73;
const REFRESH_TASK_KEYS: u32 = WM_APP + 74;
pub(crate) fn refresh_task_keys() {
    let thread = INPUT_THREAD.load(Ordering::Acquire);
    if thread != 0 {
        let _ = unsafe { PostThreadMessageW(thread, REFRESH_TASK_KEYS, WPARAM(0), LPARAM(0)) };
    }
}

pub(crate) fn raw_release(vk: u16, time: u32) {
    let thread = INPUT_THREAD.load(Ordering::Acquire);
    if thread != 0 {
        // Serialize timestamps with hook Down/Up events, not on the GUI thread.
        let _ = unsafe {
            PostThreadMessageW(
                thread,
                RECOVER_RAW_UP,
                WPARAM(vk as usize),
                LPARAM(time as isize),
            )
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
enum ChordAction {
    NextProfile = 1,
    ToggleRepeat,
    BindWindow,
}

struct Chord {
    action: ChordAction,
    key: u16,
    modifiers: HOT_KEY_MODIFIERS,
    name: &'static str,
}

const CHORDS: [Chord; 3] = [
    Chord {
        action: ChordAction::NextProfile,
        key: VK_Z,
        modifiers: MOD_CONTROL,
        name: "Ctrl+Z",
    },
    Chord {
        action: ChordAction::ToggleRepeat,
        key: VK_Z,
        modifiers: HOT_KEY_MODIFIERS(MOD_CONTROL.0 | MOD_SHIFT.0),
        name: "Ctrl+Shift+Z",
    },
    Chord {
        action: ChordAction::BindWindow,
        key: VK_SPACE,
        modifiers: HOT_KEY_MODIFIERS(MOD_CONTROL.0 | MOD_ALT.0),
        name: "Ctrl+Alt+Space",
    },
];

impl ChordAction {
    fn bit(self) -> u8 {
        1 << (self as u8 - 1)
    }
}

fn matching_chord(key: u16, modifiers: HOT_KEY_MODIFIERS) -> Option<ChordAction> {
    CHORDS
        .iter()
        .find(|chord| chord.key == key && chord.modifiers == modifiers)
        .map(|chord| chord.action)
}

thread_local! {
    // Low level hooks are delivered on the thread which installed them.
    static HOOK_STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

struct HookState {
    bound_window: Arc<window::WindowBinding>,
    actions: Sender<HookAction>,
    input: KeyboardState,
    registered_chords: u8,
    right_drag: Option<POINT>,
}

enum HookAction {
    Bind(Option<isize>),
    NextProfile,
    Toggle,
    ToggleRepeat,
    StartTask(u64, u64),
    StopTask(u64),
}

impl HookAction {
    // Binding and the next Alt release are observed by one hook thread. Keep
    // that order through validation, the binding change and the subsequent Toggle.
    fn dispatch(
        self,
        commands: &Sender<AppCommand>,
        next_profile: impl FnOnce(),
        bind: impl FnOnce(Option<isize>) -> bool,
    ) {
        let command = match self {
            Self::NextProfile => {
                next_profile();
                return;
            }
            Self::Toggle => {
                crate::alt_diagnostics::record("release=accepted");
                AppCommand::ToggleRunning
            }
            Self::StartTask(id, epoch) => AppCommand::StartTaskShortcut(id, epoch),
            Self::StopTask(id) => AppCommand::StopTask(id),
            Self::Bind(candidate) if bind(candidate) => AppCommand::BindingChanged,
            Self::Bind(_) => return,
            Self::ToggleRepeat => {
                crate::resident::toggle_master();
                crate::logging::log_event("global_hooks", "Ctrl+Shift+Z toggled repeat");
                window::wake_own_main_window();
                return;
            }
        };
        if commands.send(command).is_err()
            && matches!(
                command,
                AppCommand::ToggleRunning
                    | AppCommand::StartTaskShortcut(..)
                    | AppCommand::StopTask(_)
            )
        {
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
    alt: Option<AltPress>,
}

struct AltPress {
    injected: bool,
    start: Result<Foreground, AltSkip>,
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
    SourceChanged,
}

impl AltSkip {
    fn trace(self) -> &'static str {
        match self {
            Self::Chord => "release=other_input",
            Self::Recording => "release=recording",
            Self::NoForeground => "release=no_foreground",
            Self::ForegroundChanged => "release=foreground_changed",
            Self::MissingDown => "release=missing_down",
            Self::SourceChanged => "release=source_changed",
        }
    }
}

struct SuppressedKey {
    key: u16,
    injected: bool,
    timestamp: u32,
}

impl KeyboardState {
    fn combo_release(&mut self, key: u16) -> Option<u64> {
        let pos = self.combo_held.iter().position(|(held, _)| *held == key)?;
        Some(self.combo_held.swap_remove(pos).1)
    }

    fn cancel_alt(&mut self) {
        if let Some(press) = self.alt.as_mut().filter(|press| press.start.is_ok()) {
            press.start = Err(AltSkip::Chord);
        }
    }

    fn alt_down(&mut self, injected: bool, other_input_down: bool, foreground: Foreground) {
        let start = if other_input_down {
            Err(AltSkip::Chord)
        } else if foreground.hwnd == 0 {
            Err(AltSkip::NoForeground)
        } else {
            Ok(foreground)
        };
        self.alt = Some(AltPress { injected, start });
    }

    fn alt_up(&mut self, injected: bool, foreground: Foreground) -> Result<(), AltSkip> {
        let press = self.alt.take().ok_or(AltSkip::MissingDown)?;
        if press.injected != injected {
            return Err(AltSkip::SourceChanged);
        }
        let start = press.start?;
        if foreground.hwnd == 0 {
            Err(AltSkip::NoForeground)
        } else if start.same_app(foreground) {
            Ok(())
        } else {
            Err(AltSkip::ForegroundChanged)
        }
    }

    fn repeat_is_suppressed(&mut self, key: u16, injected: bool, timestamp: u32) -> bool {
        self.suppressed
            .retain(|entry| timestamp.wrapping_sub(entry.timestamp) < MAX_REPEAT_GAP_MS);
        if let Some(entry) = self
            .suppressed
            .iter_mut()
            .find(|entry| entry.key == key && entry.injected == injected)
        {
            entry.timestamp = timestamp;
            true
        } else {
            false
        }
    }

    fn release(&mut self, key: u16, injected: bool) -> bool {
        self.pressed.retain(|pressed| *pressed != key);
        let count = self.suppressed.len();
        self.suppressed
            .retain(|entry| entry.key != key || entry.injected != injected);
        self.suppressed.len() != count
    }

    fn other_input_down(&mut self, key: u16, key_is_down: impl Fn(u16) -> bool) -> bool {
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
            .chain([0x01, 0x02, 0x04, 0x05, 0x06])
            .any(|other| other != key && key_is_down(other))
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
        // Keep a pending binding check ahead of the next Start/Stop.
        let (action_tx, action_rx) = mpsc::channel::<HookAction>();
        let binding_worker_window = bound_window.clone();
        let bindings = thread::Builder::new()
            .name("shortcut-actions".to_owned())
            .spawn(move || {
                while let Ok(action) = action_rx.recv() {
                    action.dispatch(
                        &command_sender,
                        || {
                            profile_handle.request_next();
                        },
                        |candidate| {
                            let result = candidate
                                .ok_or_else(|| anyhow!("无法读取鼠标位置"))
                                .and_then(|hwnd| binding_worker_window.bind_candidate(hwnd));
                            match result {
                                Ok(snapshot) => {
                                    crate::logging::log_event("window_binding", "gesture=accepted");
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
                        },
                    );
                }
            })?;

        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let hooks = thread::Builder::new()
            .name(crate::stealth::random_thread_name())
            .spawn(move || {
                HOOK_STATE.with(|state| {
                    *state.borrow_mut() = Some(HookState {
                        bound_window,
                        actions: action_tx,
                        input: KeyboardState::default(),
                        registered_chords: 0,
                        right_drag: None,
                    });
                });

                let thread_id = unsafe { GetCurrentThreadId() };
                let mut message = MSG::default();
                let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
                INPUT_THREAD.store(thread_id, Ordering::Release);
                let mut task_keys = crate::workflow::shortcut::Registry::default();
                task_keys.refresh();
                let mut task_release = crate::workflow::shortcut::ReleaseGate::default();
                let mut task_release_timer = 0usize;
                let mut installed = install_hooks();
                if installed.keyboard.is_none()
                    && installed.mouse.is_none()
                    && installed.chords == 0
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
                        if message.message == REFRESH_TASK_KEYS {
                            let retired = task_keys.refresh();
                            task_release.retire(&retired);
                        } else if message.message == WM_TIMER
                            && task_release_timer != 0
                            && message.wParam.0 == task_release_timer
                        {
                            let recording = recording_in(foreground_window());
                            for (id, shortcut, ready, waited, epoch) in task_release.poll(
                                std::time::Instant::now(),
                                key_is_down,
                                |registration, id, shortcut| {
                                    !recording
                                        && task_keys.resolve(registration) == Some((id, shortcut))
                                },
                            ) {
                                crate::alt_diagnostics::task_shortcut(
                                    id,
                                    shortcut,
                                    if ready {
                                        "released_dispatch"
                                    } else {
                                        "release_timeout"
                                    },
                                    waited,
                                );
                                if ready {
                                    with_hook_state(|state| {
                                        let _ =
                                            state.actions.send(HookAction::StartTask(id, epoch));
                                    });
                                }
                            }
                        } else if message.message == WM_HOTKEY
                            && task_keys.contains(message.wParam.0 as i32)
                        {
                            if let Some((id, shortcut)) = task_keys.resolve(message.wParam.0 as i32)
                            {
                                let front = foreground_window();
                                if recording_in(front) {
                                    let _ = unsafe {
                                        PostMessageW(
                                            HWND(front as *mut _),
                                            RECORD_SHORTCUT_KEY_MESSAGE,
                                            WPARAM(shortcut.key as usize),
                                            LPARAM((shortcut.modifiers as isize) << 24),
                                        )
                                    };
                                } else {
                                    with_hook_state(|state| {
                                        state.input.cancel_alt();
                                    });
                                    // Stop an active task immediately. A new run waits until
                                    // the shortcut has been released, so Alt+Q cannot turn
                                    // its first F4/F5 into an Alt-modified application action.
                                    let active = crate::workflow::scheduler::RUNTIME
                                        .read()
                                        .get(&id)
                                        .is_some_and(|view| view.active);
                                    if active {
                                        task_release.cancel(id);
                                        crate::alt_diagnostics::task_shortcut(
                                            id,
                                            shortcut,
                                            "stop_dispatch",
                                            0,
                                        );
                                        with_hook_state(|state| {
                                            let _ = state.actions.send(HookAction::StopTask(id));
                                        });
                                    } else {
                                        if task_release_timer == 0 {
                                            task_release_timer =
                                                unsafe { SetTimer(None, 0, 10, None) };
                                        }
                                        if task_release_timer != 0 {
                                            task_release.arm(
                                                message.wParam.0 as i32,
                                                id,
                                                shortcut,
                                                std::time::Instant::now(),
                                            );
                                            crate::alt_diagnostics::task_shortcut(
                                                id,
                                                shortcut,
                                                "waiting_release",
                                                0,
                                            );
                                        } else {
                                            crate::alt_diagnostics::task_shortcut(
                                                id,
                                                shortcut,
                                                "release_timer_failed",
                                                0,
                                            );
                                        }
                                    }
                                }
                            }
                        } else if message.message == RECOVER_RAW_UP {
                            crate::rapid_fire::raw_combo_up(
                                message.wParam.0 as u16,
                                message.lParam.0 as u32,
                            );
                        } else if message.message == WM_HOTKEY {
                            with_hook_state(|state| state.handle_native_shortcut(&message));
                        } else {
                            unsafe {
                                let _ = TranslateMessage(&message);
                                DispatchMessageW(&message);
                            }
                        }
                        if task_release.is_empty() && task_release_timer != 0 {
                            let _ = unsafe { KillTimer(None, task_release_timer) };
                            task_release_timer = 0;
                        }
                    }
                }
                if task_release_timer != 0 {
                    let _ = unsafe { KillTimer(None, task_release_timer) };
                }
                INPUT_THREAD.store(0, Ordering::Release);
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
    chords: u8,
}

impl Drop for InstalledHooks {
    fn drop(&mut self) {
        KEYBOARD_AVAILABLE.store(false, Ordering::Release);
        crate::resident::settings_changed();
        MOUSE_AVAILABLE.store(false, Ordering::Release);
        unsafe {
            if let Some(keyboard) = self.keyboard {
                let _ = UnhookWindowsHookEx(keyboard);
            }
            if let Some(mouse) = self.mouse {
                let _ = UnhookWindowsHookEx(mouse);
            }
            for chord in &CHORDS {
                if self.chords & chord.action.bit() != 0 {
                    let _ = UnregisterHotKey(None, chord.action as i32);
                }
            }
        }
    }
}

fn register_chords(keyboard_available: bool) -> u8 {
    let mut registered = 0;
    for chord in &CHORDS {
        let result = unsafe {
            RegisterHotKey(
                None,
                chord.action as i32,
                chord.modifiers | MOD_NOREPEAT,
                u32::from(chord.key),
            )
        };
        match result {
            Ok(()) => {
                registered |= chord.action.bit();
                crate::logging::log_event(
                    "global_hooks",
                    &format!("{} registered with MOD_NOREPEAT", chord.name),
                );
            }
            Err(error) => {
                crate::logging::log_error("register_hotkey", &format!("{}: {error}", chord.name));
                if keyboard_available {
                    crate::logging::log_event(
                        "global_hooks",
                        &format!("{} uses keyboard hook fallback", chord.name),
                    );
                }
            }
        }
    }
    registered
}

fn install_hooks() -> InstalledHooks {
    with_hook_state(|state| {
        state.input = KeyboardState::default();
        state.registered_chords = 0;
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
    let chords = register_chords(keyboard.is_some());
    KEYBOARD_AVAILABLE.store(keyboard.is_some(), Ordering::Release);
    crate::resident::settings_changed();
    crate::alt_diagnostics::record(if keyboard.is_some() {
        "hook=installed"
    } else {
        "hook=unavailable"
    });
    MOUSE_AVAILABLE.store(mouse.is_some(), Ordering::Release);
    with_hook_state(|state| state.registered_chords = chords);
    InstalledHooks {
        keyboard,
        mouse,
        chords,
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
        ) {
            if with_hook_state(|state| state.handle_keyboard(event, w_param.0 as u32))
                .unwrap_or(false)
            {
                return LRESULT(1);
            }
            crate::release_recovery::passed_input(
                physical_vk(event),
                matches!(w_param.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN),
            );
        }
    }
    CallNextHookEx(None, code, w_param, l_param)
}

impl HookState {
    fn handle_native_shortcut(&self, message: &MSG) {
        let Some(chord) = CHORDS.iter().find(|chord| {
            chord.action as usize == message.wParam.0
                && self.registered_chords & chord.action.bit() != 0
        }) else {
            return;
        };
        let foreground = foreground_window();
        if recording_in(foreground) {
            // Windows consumes registered chords before the editor sees them.
            // Give the editor the keys it would have received with only a hook.
            if chord.action != ChordAction::NextProfile {
                let _ = unsafe {
                    PostMessageW(
                        HWND(foreground as *mut _),
                        RECORD_SHORTCUT_KEY_MESSAGE,
                        WPARAM(usize::from(chord.key)),
                        LPARAM(
                            ((chord.modifiers.0 as isize) << 24)
                                | if chord.action == ChordAction::BindWindow {
                                    1 << 29
                                } else {
                                    0
                                },
                        ),
                    )
                };
            }
            return;
        }
        self.dispatch_chord(chord.action, Some(message.pt));
    }

    fn dispatch_chord(&self, chord: ChordAction, point: Option<POINT>) -> bool {
        let action = match chord {
            ChordAction::NextProfile => HookAction::NextProfile,
            ChordAction::ToggleRepeat => HookAction::ToggleRepeat,
            ChordAction::BindWindow => HookAction::Bind(point.map(window_at_point)),
        };
        self.actions.send(action).is_ok()
    }

    fn finish_alt(&self, decision: Result<(), AltSkip>, foreground: isize) {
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

    fn handle_keyboard(&mut self, event: &KBDLLHOOKSTRUCT, message: u32) -> bool {
        let key = physical_vk(event);
        let is_down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
        let injected = event.flags.0 & LLKHF_INJECTED.0 != 0;

        if !is_down {
            let swallowed = self.input.release(key, injected);
            if key == VK_LEFT_ALT {
                let foreground = foreground_window();
                let decision = self.input.alt_up(injected, Foreground::at(foreground));
                self.finish_alt(decision, foreground);
            }
            if let Some(capture) = self.input.combo_release(key) {
                let active = crate::rapid_fire::combo_capture_current(key, capture);
                crate::rapid_fire::capture_combo_up(key, capture);
                crate::rapid_fire::observe_combo_release(key);
                // An injected release may end an existing physical capture,
                // but injected Down still cannot create one.
                return (active && !injected) || swallowed;
            }
            crate::rapid_fire::observe_combo_release(key);
            if injected {
                return swallowed;
            }
            crate::rapid_fire::observe(key, false);
            return swallowed;
        }

        if injected {
            crate::rapid_fire::injected_down(key);
        }
        if !self.input.pressed.contains(&key) {
            self.input.pressed.push(key);
        }
        if key != VK_LEFT_ALT {
            self.input.cancel_alt();
        }
        if !injected {
            self.input
                .combo_held
                .retain(|&(vk, epoch)| crate::rapid_fire::combo_capture_current(vk, epoch));
            if self.input.combo_held.iter().any(|(held, _)| *held == key) {
                crate::rapid_fire::stamp_combo_down(key, event.time);
                return true;
            }
        }

        let needs_foreground = matches!(key, VK_LEFT_ALT | VK_Z | VK_SPACE);
        let foreground = if needs_foreground {
            foreground_window()
        } else {
            0
        };
        if key == VK_LEFT_ALT {
            // GetAsyncKeyState still describes the state before this event.
            // This lets a fresh down replace a stale gesture after reconnecting.
            if !key_is_down(key) {
                if recording_in(foreground) {
                    self.input.alt = Some(AltPress {
                        injected,
                        start: Err(AltSkip::Recording),
                    });
                } else {
                    crate::alt_diagnostics::record(if injected {
                        "press=injected_received"
                    } else {
                        "press=received"
                    });
                    let other_input = self.input.other_input_down(key, key_is_down);
                    self.input
                        .alt_down(injected, other_input, Foreground::at(foreground));
                }
            }
            return false;
        }

        if needs_foreground {
            if self.input.repeat_is_suppressed(key, injected, event.time) {
                return true;
            }
            if recording_in(foreground) {
                return false;
            }
            if let Some(action) = matching_chord(key, shortcut_modifiers(event)) {
                if self.registered_chords & action.bit() == 0 && !key_is_down(key) {
                    let point = if action == ChordAction::BindWindow {
                        let mut point = POINT::default();
                        unsafe { GetCursorPos(&mut point) }.ok().map(|()| point)
                    } else {
                        None
                    };
                    if self.dispatch_chord(action, point) {
                        self.input.suppressed.push(SuppressedKey {
                            key,
                            injected,
                            timestamp: event.time,
                        });
                        return true;
                    }
                }
                // Registered chords must reach Windows to produce WM_HOTKEY.
                return false;
            }
        }

        if crate::workflow::shortcut::matches(key, shortcut_modifiers(event).0) {
            // Registered task shortcuts must reach Windows, without arming rapid fire.
            return false;
        }
        // Remote input can invoke commands but cannot arm physical-key repeat.
        if injected {
            return false;
        }
        if crate::resident::master_enabled() && !crate::output_gate::workflow_active() {
            let capture = crate::rapid_fire::capture_combo_down(key, foreground_window, || {
                !key_is_down(key) && shortcut_modifiers(event).0 == 0
            });
            if let Some(capture) = capture {
                crate::rapid_fire::stamp_combo_down(key, event.time);
                self.input.combo_held.push((key, capture));
                return true;
            }
        }
        crate::rapid_fire::observe(key, true);
        if !is_modifier(key) {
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
    #[cfg(test)]
    if let Some(hwnd) = DIAGNOSTIC_INPUT.with(|input| input.borrow().map(|input| input.0)) {
        return hwnd;
    }
    unsafe { GetForegroundWindow().0 as isize }
}

fn window_at_point(point: POINT) -> isize {
    unsafe { WindowFromPoint(point).0 as isize }
}

fn key_is_down(key: u16) -> bool {
    #[cfg(test)]
    if let Some(down) =
        DIAGNOSTIC_INPUT.with(|input| input.borrow().map(|input| input.1 == Some(key)))
    {
        return down;
    }
    unsafe { GetAsyncKeyState(i32::from(key)) < 0 }
}

// Only the isolated diagnostic test overrides observations. It calls the real
// handler without installing hooks, activating windows or injecting desktop input.
#[cfg(test)]
thread_local! {
    static DIAGNOSTIC_INPUT: RefCell<Option<(isize, Option<u16>)>> = const { RefCell::new(None) };
}

fn shortcut_modifiers(event: &KBDLLHOOKSTRUCT) -> HOT_KEY_MODIFIERS {
    let mut modifiers = HOT_KEY_MODIFIERS(0);
    if key_is_down(VK_LEFT_CTRL) || key_is_down(VK_RIGHT_CTRL) {
        modifiers |= MOD_CONTROL;
    }
    if key_is_down(0xA0) || key_is_down(0xA1) {
        modifiers |= MOD_SHIFT;
    }
    if event.flags.0 & LLKHF_ALTDOWN.0 != 0 || key_is_down(VK_LEFT_ALT) || key_is_down(0xA5) {
        modifiers |= MOD_ALT;
    }
    if key_is_down(0x5B) || key_is_down(0x5C) {
        modifiers |= MOD_WIN;
    }
    modifiers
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
        with_hook_state(|state| state.handle_mouse(message, event.pt));
    }
    CallNextHookEx(None, code, w_param, l_param)
}

impl HookState {
    fn handle_mouse(&mut self, message: u32, point: POINT) {
        if matches!(
            message,
            WM_LBUTTONDOWN
                | WM_RBUTTONDOWN
                | WM_MBUTTONDOWN
                | WM_XBUTTONDOWN
                | WM_MOUSEWHEEL
                | WM_MOUSEHWHEEL
        ) {
            self.input.cancel_alt();
        }
        if let Some(point) = right_drag_release(&mut self.right_drag, message, point) {
            let _ = self
                .actions
                .send(HookAction::Bind(Some(window_at_point(point))));
        }
    }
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

    #[test]
    fn injected_up_and_independent_raw_up_retire_combo_capture() {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                DIAGNOSTIC_INPUT.with(|i| *i.borrow_mut() = None);
            }
        }
        let _restore = Restore;
        let (window, mut hook, _) = isolated_hook();
        let hwnd = window.0 .0 as isize;
        DIAGNOSTIC_INPUT.with(|i| *i.borrow_mut() = Some((hwnd, None)));
        let (_, master) = crate::resident::master_state();
        let mut watch = crate::rapid_fire::ComboWatch::start(
            83,
            hwnd,
            crate::resident::settings_revision(),
            master,
        );
        let mut event = KBDLLHOOKSTRUCT {
            vkCode: 83,
            scanCode: 0x1f,
            time: 100,
            ..Default::default()
        };
        assert!(hook.handle_keyboard(&event, WM_KEYDOWN));
        assert_eq!(watch.pop(), Some(crate::rapid_fire::ComboEdge::Down));
        event.flags = LLKHF_INJECTED | LLKHF_UP;
        hook.handle_keyboard(&event, WM_KEYUP);
        assert_eq!(watch.pop(), Some(crate::rapid_fire::ComboEdge::Up));
        assert!(hook.input.combo_held.is_empty());
        event.flags = KBDLLHOOKSTRUCT_FLAGS(0);
        event.time = 200;
        assert!(hook.handle_keyboard(&event, WM_KEYDOWN));
        assert_eq!(watch.pop(), Some(crate::rapid_fire::ComboEdge::Down));
        crate::rapid_fire::raw_combo_up(83, 150); // stale release cannot end the new hold
        assert!(watch.pop().is_none());
        crate::rapid_fire::raw_combo_up(83, 210); // missing hook Up, independent release
        assert_eq!(watch.pop(), Some(crate::rapid_fire::ComboEdge::Up));
        event.time = 220;
        assert!(hook.handle_keyboard(&event, WM_KEYDOWN));
        assert_eq!(watch.pop(), Some(crate::rapid_fire::ComboEdge::Down));
        watch.cancel_capture(); // focus/profile cancellation requires release before rearming
        event.time = 230;
        assert!(!hook.handle_keyboard(&event, WM_KEYDOWN));
        assert_eq!(watch.pop(), None);
        event.flags = LLKHF_UP;
        hook.handle_keyboard(&event, WM_KEYUP);
        event.flags = KBDLLHOOKSTRUCT_FLAGS(0);
        event.time = 240;
        assert!(hook.handle_keyboard(&event, WM_KEYDOWN));
        assert_eq!(watch.pop(), Some(crate::rapid_fire::ComboEdge::Down));
        event.flags = LLKHF_UP;
        hook.handle_keyboard(&event, WM_KEYUP);
        assert_eq!(watch.pop(), Some(crate::rapid_fire::ComboEdge::Up));
    }

    fn isolated_hook() -> (
        crate::input::tests::HiddenWindow,
        HookState,
        mpsc::Receiver<HookAction>,
    ) {
        let window = crate::input::tests::HiddenWindow::create(HWND::default());
        let (actions, incoming) = mpsc::channel();
        let hook = HookState {
            bound_window: Arc::new(window::WindowBinding::default()),
            actions,
            input: KeyboardState::default(),
            registered_chords: 0,
            right_drag: None,
        };
        (window, hook, incoming)
    }

    #[test]
    fn mouse_moves_alone_do_not_toggle_bind_or_create_alt() {
        let (_window, mut hook, incoming) = isolated_hook();
        for x in [-1920, -1, 0, 1920, 3840, 7680] {
            hook.handle_mouse(WM_MOUSEMOVE, POINT { x, y: 400 });
        }
        assert!(hook.input.alt.is_none());
        assert!(hook.right_drag.is_none());
        assert!(incoming.try_recv().is_err());
    }

    #[test]
    fn old_alt_down_survives_mouse_moves_and_pairs_with_late_up() {
        struct RestoreInput;
        impl Drop for RestoreInput {
            fn drop(&mut self) {
                DIAGNOSTIC_INPUT.with(|input| *input.borrow_mut() = None);
            }
        }
        let _restore = RestoreInput;
        for injected in [false, true] {
            let (window, mut hook, incoming) = isolated_hook();
            let (other_window, _, _) = isolated_hook();
            let set_focus = |hwnd: HWND| {
                DIAGNOSTIC_INPUT.with(|input| *input.borrow_mut() = Some((hwnd.0 as isize, None)));
            };
            set_focus(window.0);
            let mut alt = keyboard_event(0x12, 0x38, false);
            alt.flags = if injected {
                LLKHF_INJECTED
            } else {
                KBDLLHOOKSTRUCT_FLAGS(0)
            };
            alt.time = 1_000;
            assert!(!hook.handle_keyboard(&alt, WM_SYSKEYDOWN));
            assert!(incoming.try_recv().is_err());

            // A former release is missing. Moving away and back produces no
            // keyboard events; the handler has no gesture expiry or focus history.
            set_focus(other_window.0);
            hook.handle_mouse(WM_MOUSEMOVE, POINT { x: 3840, y: 400 });
            set_focus(window.0);
            hook.handle_mouse(WM_MOUSEMOVE, POINT { x: 100, y: 400 });
            assert!(hook.input.alt.is_some());
            assert!(
                incoming.try_recv().is_err(),
                "movement itself must not toggle"
            );

            alt.time = 121_000;
            alt.flags |= LLKHF_UP | LLKHF_ALTDOWN;
            assert!(!hook.handle_keyboard(&alt, WM_SYSKEYUP));
            assert!(matches!(incoming.try_recv(), Ok(HookAction::Toggle)));
            assert!(incoming.try_recv().is_err());
        }
    }

    #[test]
    fn late_right_release_can_complete_an_old_binding_drag_but_move_cannot() {
        let mut start = None;
        let origin = POINT { x: 100, y: 100 };
        let destination = POINT { x: 3840, y: 400 };
        assert_eq!(right_drag_release(&mut start, WM_RBUTTONDOWN, origin), None);
        assert_eq!(
            right_drag_release(&mut start, WM_MOUSEMOVE, destination),
            None
        );
        assert_eq!(start, Some(origin));
        assert_eq!(
            right_drag_release(&mut start, WM_RBUTTONUP, destination),
            Some(destination)
        );
    }

    #[test]
    #[ignore = "isolated causal probe; no global hooks or desktop input"]
    fn tiny_mouse_macro_alt_stops_the_real_engine_without_sending_escape() {
        exercise_alt_stop(false);
    }

    #[test]
    #[ignore = "isolated stale-release probe; no global hooks or desktop input"]
    fn old_alt_down_and_late_up_after_mouse_moves_stop_the_real_engine() {
        exercise_alt_stop(true);
    }

    fn exercise_alt_stop(stale_release: bool) {
        use crate::config::{AppPreferences, Config, KeyConfig};
        use crate::input::tests::HiddenWindow;
        use parking_lot::{Mutex, RwLock};
        use std::time::{Duration, Instant};

        struct RestoreInput;
        impl Drop for RestoreInput {
            fn drop(&mut self) {
                DIAGNOSTIC_INPUT.with(|input| *input.borrow_mut() = None);
            }
        }
        let _restore = RestoreInput;
        let root = HiddenWindow::create(HWND::default());
        let child = HiddenWindow::create(root.0);
        let foreground_before = unsafe { GetForegroundWindow() };
        let mut cursor_before = POINT::default();
        unsafe { GetCursorPos(&mut cursor_before) }.unwrap();
        DIAGNOSTIC_INPUT.with(|input| *input.borrow_mut() = Some((root.0 .0 as isize, None)));

        let bound = Arc::new(window::WindowBinding::for_hidden_window(root.0, child.0));
        let (actions, incoming) = mpsc::channel();
        let mut hook = HookState {
            bound_window: bound.clone(),
            actions,
            input: KeyboardState::default(),
            registered_chords: 0,
            right_drag: None,
        };
        let (commands, queue) = mpsc::channel();
        let running = Arc::new(AtomicBool::new(false));
        let status = Arc::new(RwLock::new(String::new()));
        let mut config = Config {
            global_random_delay: 0,
            timing_variation_level: 0,
            ..Config::default()
        };
        config.keys.fill(KeyConfig::default());
        config.keys[0] = KeyConfig {
            enabled: true,
            vk_code: b'S'.into(),
            key_name: "S".into(),
            base_delay: 1000,
            random_range: 0,
            ..KeyConfig::default()
        };
        let mut engine = crate::engine::AutomationEngine::spawn(
            queue,
            commands.clone(),
            Arc::new(RwLock::new(config.workflow.clone())),
            Arc::new(RwLock::new(config)),
            running.clone(),
            Arc::new(RwLock::new(vec![false; crate::config::KEY_SLOT_COUNT])),
            bound,
            status.clone(),
            Arc::new(RwLock::new(AppPreferences::default())),
            Arc::new(Mutex::new(())),
            Arc::new(crate::output_gate::OutputGate::default()),
        )
        .unwrap();
        let wait = |expected| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while running.load(Ordering::Acquire) != expected {
                assert!(
                    Instant::now() < deadline,
                    "engine status: {}",
                    status.read()
                );
                thread::sleep(Duration::from_millis(1));
            }
        };
        commands.send(AppCommand::Start).unwrap();
        wait(true);
        let deadline = Instant::now() + Duration::from_secs(3);
        let first = loop {
            if let Some(message) = child.key_message() {
                break message;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(first.wParam.0, usize::from(b'S'));

        let mut alt = keyboard_event(0x12, 0x38, false);
        alt.flags = LLKHF_INJECTED;
        alt.dwExtraInfo = 0x544D4D31; // TinyMouseMacro's actual MacroInputTag.
        alt.time = 1000;
        assert!(!hook.handle_keyboard(&alt, WM_SYSKEYDOWN));
        assert!(incoming.try_recv().is_err(), "down alone must not toggle");
        assert!(running.load(Ordering::Acquire));
        if stale_release {
            for x in [3840, 100] {
                hook.handle_mouse(WM_MOUSEMOVE, POINT { x, y: 400 });
            }
            assert!(incoming.try_recv().is_err());
            assert!(running.load(Ordering::Acquire), "moves alone must not stop");
            // Advance the native event timestamp, without waiting or injecting.
            alt.time = 121_000;
        }
        alt.flags = LLKHF_INJECTED | LLKHF_UP | LLKHF_ALTDOWN;
        assert!(!hook.handle_keyboard(&alt, WM_SYSKEYUP));
        let action = incoming.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(matches!(action, HookAction::Toggle));
        action.dispatch(&commands, || unreachable!(), |_| unreachable!());
        wait(false);
        println!("stale_release={stale_release}: Alt -> real hook -> ToggleRunning -> real engine stopped");

        // A release without a down and Alt used with another key must not toggle.
        assert!(!hook.handle_keyboard(&alt, WM_SYSKEYUP));
        assert!(incoming.try_recv().is_err());
        alt.flags = LLKHF_INJECTED;
        assert!(!hook.handle_keyboard(&alt, WM_SYSKEYDOWN));
        let mut other = keyboard_event(b'A'.into(), 0x1E, false);
        other.flags = LLKHF_INJECTED;
        assert!(!hook.handle_keyboard(&other, WM_KEYDOWN));
        other.flags = LLKHF_INJECTED | LLKHF_UP;
        assert!(!hook.handle_keyboard(&other, WM_KEYUP));
        alt.flags = LLKHF_INJECTED | LLKHF_UP | LLKHF_ALTDOWN;
        assert!(!hook.handle_keyboard(&alt, WM_SYSKEYUP));
        assert!(incoming.try_recv().is_err());

        // A physical Alt remains a working positive control.
        commands.send(AppCommand::Start).unwrap();
        wait(true);
        alt.flags = KBDLLHOOKSTRUCT_FLAGS(0);
        alt.dwExtraInfo = 0;
        assert!(!hook.handle_keyboard(&alt, WM_SYSKEYDOWN));
        alt.flags = LLKHF_UP | LLKHF_ALTDOWN;
        assert!(!hook.handle_keyboard(&alt, WM_SYSKEYUP));
        incoming
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .dispatch(&commands, || unreachable!(), |_| unreachable!());
        wait(false);
        engine.join();
        while let Some(message) = child.key_message() {
            assert_eq!(message.wParam.0, usize::from(b'S'), "unexpected output key");
        }
        let mut cursor_after = POINT::default();
        unsafe { GetCursorPos(&mut cursor_after) }.unwrap();
        assert_eq!(unsafe { GetForegroundWindow() }, foreground_before);
        assert_eq!(
            (cursor_after.x, cursor_after.y),
            (cursor_before.x, cursor_before.y)
        );
        println!("controls passed; output only S; foreground and pointer unchanged");
    }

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
        input.alt_down(false, false, main);
        assert_eq!(input.alt_up(false, popup), Ok(()));
        assert_eq!(input.alt_up(false, popup), Err(AltSkip::MissingDown));
        input.alt_down(false, false, main);
        assert_eq!(input.alt_up(false, other), Err(AltSkip::ForegroundChanged));
        input.alt_down(false, false, main);
        assert_eq!(input.alt_up(false, focus(0, 0)), Err(AltSkip::NoForeground));
        input.alt_down(false, false, focus(0, 0));
        assert_eq!(input.alt_up(false, main), Err(AltSkip::NoForeground));
        input.alt_down(false, false, focus(101, 0));
        assert_eq!(
            input.alt_up(false, focus(202, 0)),
            Err(AltSkip::ForegroundChanged)
        );
        input.alt_down(false, false, focus(101, 0));
        assert_eq!(input.alt_up(false, main), Ok(()));
    }

    #[test]
    fn a_new_physical_press_replaces_state_from_a_missing_release() {
        let mut input = KeyboardState::default();
        let main = focus(101, 12);
        let other = focus(303, 13);
        input.alt_down(false, true, main);
        input.alt_down(false, false, other);
        assert_eq!(input.alt_up(false, other), Ok(()));
        input.alt_down(false, false, other);
        input.alt_down(false, true, other);
        assert_eq!(input.alt_up(false, other), Err(AltSkip::Chord));
    }

    #[test]
    fn both_input_sources_support_solo_alt_but_chords_and_unpaired_releases_do_not() {
        let mut input = KeyboardState::default();
        let main = focus(101, 12);
        for injected in [false, true] {
            assert_eq!(input.alt_up(injected, main), Err(AltSkip::MissingDown));
            input.alt_down(injected, false, main);
            assert_eq!(input.alt_up(injected, main), Ok(()));
            input.alt_down(injected, false, main);
            input.cancel_alt();
            assert_eq!(input.alt_up(injected, main), Err(AltSkip::Chord));
            input.alt_down(injected, true, main);
            assert_eq!(input.alt_up(injected, main), Err(AltSkip::Chord));
            input.alt_down(injected, false, main);
            assert_eq!(input.alt_up(!injected, main), Err(AltSkip::SourceChanged));
        }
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
                action.dispatch(
                    &engine,
                    || unreachable!(),
                    |candidate| {
                        assert_eq!(candidate, Some(42));
                        started.send(()).unwrap();
                        wait_proceed.recv_timeout(Duration::from_secs(3)).unwrap();
                        true
                    },
                );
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
    fn fixed_shortcuts_dispatch_to_independent_engines() {
        let (tx, rx) = mpsc::channel();
        HookAction::Toggle.dispatch(&tx, || unreachable!(), |_| unreachable!());
        HookAction::StartTask(42, 7).dispatch(&tx, || unreachable!(), |_| unreachable!());
        HookAction::StopTask(42).dispatch(&tx, || unreachable!(), |_| unreachable!());
        assert_eq!(rx.try_recv().unwrap(), AppCommand::ToggleRunning);
        assert_eq!(rx.try_recv().unwrap(), AppCommand::StartTaskShortcut(42, 7));
        assert_eq!(rx.try_recv().unwrap(), AppCommand::StopTask(42));
        assert_eq!(
            matching_chord(0x58, HOT_KEY_MODIFIERS(MOD_CONTROL.0 | MOD_SHIFT.0)),
            None
        );
    }

    #[test]
    fn stale_keys_do_not_cancel_alt_and_live_modifiers_still_do() {
        let mut input = KeyboardState {
            pressed: vec![0x09, VK_LEFT_CTRL],
            ..KeyboardState::default()
        };
        assert!(!input.other_input_down(VK_LEFT_ALT, |_| false));
        assert!(input.pressed.is_empty());
        assert!(input.other_input_down(VK_LEFT_ALT, |key| key == VK_RIGHT_CTRL));
        assert!(input.other_input_down(VK_LEFT_ALT, |key| key == 0x02));
    }

    #[test]
    fn suppressed_shortcuts_end_on_release_or_a_gap_after_a_missing_release() {
        let mut input = KeyboardState::default();
        input.suppressed.push(SuppressedKey {
            key: VK_Z,
            injected: true,
            timestamp: u32::MAX - 10,
        });
        assert!(input.repeat_is_suppressed(VK_Z, true, 10));
        assert!(!input.repeat_is_suppressed(VK_SPACE, true, 20));
        assert!(!input.release(VK_Z, false));
        assert!(input.repeat_is_suppressed(VK_Z, true, 21));
        assert!(input.release(VK_Z, true));
        assert!(!input.repeat_is_suppressed(VK_Z, true, 22));
        input.suppressed.push(SuppressedKey {
            key: VK_Z,
            injected: false,
            timestamp: 30,
        });
        assert!(!input.repeat_is_suppressed(VK_Z, false, 30 + MAX_REPEAT_GAP_MS));
        assert!(!input.release(0x58, false));
    }

    #[test]
    fn chord_fallback_matches_the_native_registration_and_excludes_other_modifiers() {
        for chord in &CHORDS {
            assert_eq!(
                matching_chord(chord.key, chord.modifiers),
                Some(chord.action)
            );
            assert_eq!(matching_chord(chord.key, chord.modifiers | MOD_WIN), None);
        }
        assert_eq!(matching_chord(VK_Z, MOD_CONTROL | MOD_ALT), None);
        assert_eq!(
            matching_chord(VK_SPACE, MOD_CONTROL | MOD_SHIFT | MOD_ALT),
            None
        );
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
