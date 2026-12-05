use anyhow::{bail, Context, Result};
use parking_lot::{Mutex, RwLock};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::Instant;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, InvalidateRect, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
}

#[derive(Debug)]
struct ProcessHandle(isize);

impl ProcessHandle {
    fn open(process_id: u32) -> Result<Self> {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) }
            .context("无法打开目标进程进行身份验证")?;
        Ok(Self(handle.0 as isize))
    }

    fn is_alive(&self) -> bool {
        let mut exit_code = 0u32;
        unsafe {
            GetExitCodeProcess(HANDLE(self.0 as *mut _), &mut exit_code).is_ok()
                && exit_code == STILL_ACTIVE.0 as u32
        }
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(HANDLE(self.0 as *mut _));
        }
    }
}

#[derive(Clone, Debug)]
pub struct BoundWindow {
    hwnd: isize,
    process_id: u32,
    thread_id: u32,
    class_name: String,
    title_at_bind: String,
    process: Arc<ProcessHandle>,
    key_presses: Arc<KeyPressHistory>,
    #[cfg(test)]
    test_focus: Option<isize>,
}

#[derive(Debug)]
struct KeyPressHistory {
    started: Instant,
    keys: [KeyPress; 255],
}

#[derive(Debug, Default)]
struct KeyPress {
    physical: AtomicU64,
    sent: Mutex<u64>,
}

impl KeyPressHistory {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            keys: std::array::from_fn(|_| KeyPress::default()),
        }
    }

    fn timestamp(&self) -> u64 {
        // A zero timestamp means the key has never been observed.
        (self.started.elapsed().as_nanos() as u64).saturating_add(1)
    }

    fn physical_down(&self, vk: u16) {
        if let Some(key) = self.keys.get(usize::from(vk)).filter(|_| vk != 0) {
            key.physical.fetch_max(self.timestamp(), Ordering::Release);
        }
    }

    fn try_key_down(
        &self,
        vk: u16,
        interval_ms: u32,
        send: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        let key = self
            .keys
            .get(usize::from(vk))
            .filter(|_| vk != 0)
            .context("无效的按键时间记录键码")?;
        key.try_send(interval_ms, || self.timestamp(), send)
    }
}

impl KeyPress {
    fn try_send(
        &self,
        interval_ms: u32,
        timestamp: impl Fn() -> u64,
        send: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        // Serialize generated output per key without blocking physical input.
        let mut sent = self.sent.lock();
        let now = timestamp();
        let last = (*sent).max(self.physical.load(Ordering::Acquire));
        if last != 0 && now.saturating_sub(last) < u64::from(interval_ms) * 1_000_000 {
            return Ok(false);
        }
        send()?;
        *sent = timestamp();
        Ok(true)
    }
}

pub(crate) struct KeyboardFocus {
    pub(crate) foreground: HWND,
    pub(crate) active: HWND,
    pub(crate) focused: HWND,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyboardTarget {
    pub(crate) hwnd: HWND,
    pub(crate) thread_id: u32,
}

impl BoundWindow {
    pub(crate) fn automatic_keyboard_target(&self) -> KeyboardTarget {
        let root = HWND(self.hwnd as *mut _);
        // GUI thread focus may still identify the bound control when another
        // application is in the foreground. Never follow focus outside this root.
        if let Some(focus) = self.foreground_keyboard_focus() {
            if let Some(child) = self.keyboard_target(KeyboardFocus {
                foreground: root,
                active: root,
                focused: focus.focused,
            }) {
                return child;
            }
        }
        KeyboardTarget {
            hwnd: root,
            thread_id: self.thread_id,
        }
    }
    pub(crate) fn send_repeat(&self, vk: u16, send: impl FnOnce() -> Result<()>) -> Result<bool> {
        self.key_presses.try_key_down(vk, 0, send)
    }

    pub fn hwnd(&self) -> isize {
        self.hwnd
    }

    pub fn title(&self) -> String {
        let current = get_window_title(self.hwnd);
        if current.is_empty() {
            self.title_at_bind.clone()
        } else {
            current
        }
    }

    pub fn validate(&self) -> bool {
        if !self.process.is_alive() || !is_window_valid(self.hwnd) {
            return false;
        }
        let Some((thread_id, process_id)) = window_owner(self.hwnd) else {
            return false;
        };
        process_id == self.process_id
            && thread_id == self.thread_id
            && get_window_class(self.hwnd).is_some_and(|name| name == self.class_name)
    }

    pub(crate) fn foreground_keyboard_focus(&self) -> Option<KeyboardFocus> {
        #[cfg(test)]
        if let Some(focused) = self.test_focus {
            let root = HWND(self.hwnd as *mut _);
            return Some(KeyboardFocus {
                foreground: root,
                active: root,
                focused: HWND(focused as *mut _),
            });
        }
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            GetGUIThreadInfo(self.thread_id, &mut info).ok()?;
            Some(KeyboardFocus {
                foreground: GetForegroundWindow(),
                active: info.hwndActive,
                focused: info.hwndFocus,
            })
        }
    }

    pub(crate) fn keyboard_target(&self, focus: KeyboardFocus) -> Option<KeyboardTarget> {
        let root = HWND(self.hwnd as *mut _);
        if focus.foreground != root || focus.active != root {
            return None;
        }
        if focus.focused == root || focus.focused.0.is_null() {
            return Some(KeyboardTarget {
                hwnd: root,
                thread_id: self.thread_id,
            });
        }
        let (thread_id, process_id) = window_owner(focus.focused.0 as isize)?;
        if process_id != self.process_id || !unsafe { IsChild(root, focus.focused) }.as_bool() {
            return None;
        }
        Some(KeyboardTarget {
            hwnd: focus.focused,
            thread_id,
        })
    }

    pub(crate) fn owns_keyboard_target(&self, recipient: KeyboardTarget) -> bool {
        let root = HWND(self.hwnd as *mut _);
        self.validate()
            && (recipient.hwnd == root || unsafe { IsChild(root, recipient.hwnd) }.as_bool())
            && window_owner(recipient.hwnd.0 as isize)
                == Some((recipient.thread_id, self.process_id))
    }

    #[cfg(test)]
    pub(crate) fn capture_for_test(hwnd: HWND) -> Result<Self> {
        Self::capture_identity(hwnd.0 as isize)
    }

    fn capture_identity(hwnd: isize) -> Result<Self> {
        let (thread_id, process_id) = window_owner(hwnd).context("无法读取目标窗口身份")?;
        let class_name = get_window_class(hwnd).context("无法读取目标窗口类")?;
        if class_name.is_empty() {
            bail!("目标窗口类为空");
        }
        let target = Self {
            hwnd,
            process_id,
            thread_id,
            class_name,
            title_at_bind: get_window_title(hwnd),
            process: Arc::new(ProcessHandle::open(process_id)?),
            key_presses: Arc::new(KeyPressHistory::new()),
            #[cfg(test)]
            test_focus: None,
        };
        if !target.validate() {
            bail!("目标窗口在绑定过程中已变化，请重试");
        }
        Ok(target)
    }
}

#[derive(Clone, Debug)]
pub struct BindingSnapshot {
    generation: u64,
    target: BoundWindow,
}

impl BindingSnapshot {
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn target(&self) -> &BoundWindow {
        &self.target
    }

    pub(crate) fn try_key_down(
        &self,
        vk: u16,
        interval_ms: u32,
        send: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        self.target.key_presses.try_key_down(vk, interval_ms, send)
    }
}

#[derive(Default)]
struct BindingState {
    generation: u64,
    target: Option<BoundWindow>,
}

#[derive(Default)]
pub struct WindowBinding {
    state: RwLock<BindingState>,
}

impl WindowBinding {
    #[cfg(test)]
    pub(crate) fn for_hidden_window(hwnd: HWND, focus: HWND) -> Self {
        let mut target = BoundWindow::capture_for_test(hwnd).unwrap();
        target.test_focus = Some(focus.0 as isize);
        Self {
            state: RwLock::new(BindingState {
                generation: 1,
                target: Some(target),
            }),
        }
    }

    pub fn bind_candidate(&self, hwnd: isize) -> Result<BindingSnapshot> {
        let target = capture_bound_window(hwnd)?;
        let mut state = self.state.write();
        state.generation = state.generation.wrapping_add(1);
        state.target = Some(target.clone());
        crate::resident::settings_changed();
        Ok(BindingSnapshot {
            generation: state.generation,
            target,
        })
    }

    pub fn clear(&self) {
        let mut state = self.state.write();
        state.generation = state.generation.wrapping_add(1);
        state.target = None;
        crate::resident::settings_changed();
    }

    pub fn snapshot(&self) -> Option<BindingSnapshot> {
        let state = self.state.read();
        state.target.clone().map(|target| BindingSnapshot {
            generation: state.generation,
            target,
        })
    }

    pub(crate) fn observe_physical_down(&self, vk: u16, foreground: impl FnOnce() -> isize) {
        // A binding write replaces the entire history. The keyboard hook must
        // never wait for the writer or validate a window while holding this lock.
        if let Some(state) = self.state.try_read() {
            if let Some(target) = &state.target {
                if foreground() == target.hwnd {
                    target.key_presses.physical_down(vk);
                }
            }
        }
    }

    pub fn is_current(&self, snapshot: &BindingSnapshot) -> bool {
        let state = self.state.read();
        state.generation == snapshot.generation
            && state.target.as_ref().is_some_and(BoundWindow::validate)
    }

    pub fn clear_if_current(&self, snapshot: &BindingSnapshot) -> bool {
        let mut state = self.state.write();
        if state.generation != snapshot.generation {
            return false;
        }
        state.generation = state.generation.wrapping_add(1);
        state.target = None;
        crate::resident::settings_changed();
        true
    }

    pub fn with_current_target<T>(
        &self,
        snapshot: &BindingSnapshot,
        action: impl FnOnce(&BoundWindow) -> Result<T>,
    ) -> Result<T> {
        let state = self.state.read();
        if state.generation != snapshot.generation {
            bail!("绑定窗口已更改");
        }
        let target = state.target.as_ref().context("绑定窗口已解除")?;
        if !target.validate() {
            bail!("绑定窗口身份已变化或窗口已失效");
        }
        action(target)
    }
}

pub fn is_window_valid(hwnd: isize) -> bool {
    // SAFETY: IsWindow only inspects this opaque handle value.
    hwnd != 0 && unsafe { IsWindow(HWND(hwnd as *mut _)).as_bool() }
}

fn window_owner(hwnd: isize) -> Option<(u32, u32)> {
    if !is_window_valid(hwnd) {
        return None;
    }
    let mut process_id = 0u32;
    let thread_id =
        unsafe { GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut process_id)) };
    (thread_id != 0 && process_id != 0).then_some((thread_id, process_id))
}

fn get_window_class(hwnd: isize) -> Option<String> {
    let mut buffer = [0u16; 256];
    let copied = unsafe { GetClassNameW(HWND(hwnd as *mut _), &mut buffer) };
    (copied > 0).then(|| {
        OsString::from_wide(&buffer[..copied as usize])
            .to_string_lossy()
            .into_owned()
    })
}

fn capture_bound_window(hwnd: isize) -> Result<BoundWindow> {
    let hwnd = bindable_root_hwnd(hwnd).context("未找到可绑定的目标窗口")?;
    BoundWindow::capture_identity(hwnd)
}

pub fn is_own_process_window(hwnd: isize) -> bool {
    if !is_window_valid(hwnd) {
        return false;
    }
    // SAFETY: The process-id pointer is valid and hwnd is treated as an opaque handle.
    unsafe {
        let mut process_id = 0u32;
        GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut process_id));
        process_id == GetCurrentProcessId()
    }
}

pub fn is_bindable_window(hwnd: isize) -> bool {
    if !is_window_valid(hwnd) || is_own_process_window(hwnd) {
        return false;
    }

    unsafe {
        let hwnd = HWND(hwnd as *mut _);
        if is_shell_or_desktop(hwnd) || !IsWindowVisible(hwnd).as_bool() {
            return false;
        }

        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        ex_style & WS_EX_TOOLWINDOW.0 == 0
    }
}

fn bindable_root_hwnd(hwnd: isize) -> Option<isize> {
    if !is_window_valid(hwnd) {
        return None;
    }

    unsafe {
        let hwnd = HWND(hwnd as *mut _);
        for candidate in [
            GetAncestor(hwnd, GA_ROOT),
            GetAncestor(hwnd, GA_ROOTOWNER),
            hwnd,
        ] {
            let candidate_hwnd = candidate.0 as isize;
            if is_bindable_window(candidate_hwnd) {
                return Some(candidate_hwnd);
            }
        }
    }

    None
}

pub fn find_own_hwnd() -> Option<isize> {
    let mut found = 0isize;
    unsafe {
        let _ = EnumWindows(
            Some(find_own_main_window),
            LPARAM((&mut found as *mut isize) as isize),
        );
    }
    if found == 0 {
        None
    } else {
        Some(found)
    }
}

pub fn restore_own_main_window() -> bool {
    let Some(hwnd) = find_own_hwnd() else {
        return false;
    };
    unsafe {
        let hwnd = HWND(hwnd as *mut _);
        let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        keep_title_bar_on_screen(hwnd);
        let _ = ShowWindowAsync(hwnd, SW_SHOW);
        let _ = InvalidateRect(hwnd, None, true);
        let _ = SetForegroundWindow(hwnd);
    }
    true
}

pub fn check_own_window_placement() -> bool {
    let Some(hwnd) = find_own_hwnd() else {
        return false;
    };
    // SAFETY: hwnd is a top-level window belonging to the current process.
    unsafe { keep_title_bar_on_screen(HWND(hwnd as *mut _)) };
    true
}

unsafe fn keep_title_bar_on_screen(hwnd: HWND) {
    if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
        return;
    }
    let mut rect = RECT::default();
    if GetWindowRect(hwnd, &mut rect).is_err() {
        return;
    }
    let title = RECT {
        bottom: rect.bottom.min(rect.top.saturating_add(32)),
        ..rect
    };
    let monitor = MonitorFromRect(&title, MONITOR_DEFAULTTONEAREST);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !GetMonitorInfoW(monitor, &mut info).as_bool() {
        return;
    }
    let work = info.rcWork;
    let visible_title_width = title
        .right
        .min(work.right)
        .saturating_sub(title.left.max(work.left));
    if visible_title_width >= 100 && title.top >= work.top && title.bottom <= work.bottom {
        return;
    }
    let max_x = work
        .right
        .saturating_sub(rect.right.saturating_sub(rect.left))
        .max(work.left);
    let max_y = work
        .bottom
        .saturating_sub(rect.bottom.saturating_sub(rect.top))
        .max(work.top);
    let _ = SetWindowPos(
        hwnd,
        HWND::default(),
        rect.left.clamp(work.left, max_x),
        rect.top.clamp(work.top, max_y),
        0,
        0,
        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
    );
}

pub fn wake_own_main_window() {
    if let Some(hwnd) = find_own_hwnd() {
        unsafe {
            let _ = PostMessageW(HWND(hwnd as *mut _), WM_PAINT, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn hide_own_main_window() -> bool {
    let Some(hwnd) = find_own_hwnd() else {
        return false;
    };
    unsafe { ShowWindowAsync(HWND(hwnd as *mut _), SW_HIDE).as_bool() }
}

pub fn request_own_main_window_close() -> bool {
    let Some(hwnd) = find_own_hwnd() else {
        return false;
    };
    // Post, never send synchronously: shutdown joins the tray/activation workers.
    // A hidden window does not receive implicit WM_PAINT, so explicitly enqueue
    // one after WM_CLOSE to let eframe process and persist the close request.
    unsafe {
        let hwnd = HWND(hwnd as *mut _);
        PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok()
            && PostMessageW(hwnd, WM_PAINT, WPARAM(0), LPARAM(0)).is_ok()
    }
}

fn is_shell_or_desktop(hwnd: HWND) -> bool {
    unsafe {
        hwnd.0.is_null()
            || hwnd == GetDesktopWindow()
            || hwnd == GetShellWindow()
            || hwnd == GetAncestor(GetShellWindow(), GA_ROOT)
    }
}

pub fn get_window_title(hwnd: isize) -> String {
    // SAFETY: The UTF-16 buffer is writable and sized from GetWindowTextLengthW.
    unsafe {
        let hwnd = HWND(hwnd as *mut _);
        let length = GetWindowTextLengthW(hwnd);
        if length <= 0 {
            return String::new();
        }

        let mut buffer = vec![0u16; length as usize + 1];
        let copied = GetWindowTextW(hwnd, &mut buffer);
        if copied <= 0 {
            return String::new();
        }

        OsString::from_wide(&buffer[..copied as usize])
            .to_string_lossy()
            .trim()
            .to_owned()
    }
}

pub fn enumerate_windows() -> Vec<WindowInfo> {
    let mut windows: Vec<WindowInfo> = Vec::new();
    // SAFETY: EnumWindows is synchronous, so the vector pointer remains valid.
    unsafe {
        let _ = EnumWindows(
            Some(enum_window_callback),
            LPARAM((&mut windows as *mut Vec<WindowInfo>) as isize),
        );
    }
    windows.sort_by_key(|window| window.title.to_lowercase());
    windows.dedup_by_key(|window| window.hwnd);
    windows
}

unsafe extern "system" fn enum_window_callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if lparam.0 == 0 || !is_bindable_window(hwnd.0 as isize) {
        return TRUE;
    }

    let title = get_window_title(hwnd.0 as isize);
    if !title.is_empty() {
        let windows = &mut *(lparam.0 as *mut Vec<WindowInfo>);
        windows.push(WindowInfo {
            hwnd: hwnd.0 as isize,
            title,
        });
    }

    TRUE
}

unsafe extern "system" fn find_own_main_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if lparam.0 == 0 {
        return FALSE;
    }

    let mut process_id = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut process_id));
    if process_id != GetCurrentProcessId() {
        return TRUE;
    }

    let title = get_window_title(hwnd.0 as isize);
    // Cache the marker to avoid repeated obfstr! decoding in the EnumWindows callback
    use once_cell::sync::Lazy;
    static MARKER: Lazy<String> = Lazy::new(|| crate::obfstr!("调度器"));
    if !title.starts_with(MARKER.as_str()) {
        return TRUE;
    }

    *(lparam.0 as *mut isize) = hwnd.0 as isize;
    FALSE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimum_interval_uses_last_physical_or_successful_generated_down() {
        const MS: u64 = 1_000_000;
        let key = KeyPress::default();
        let now = |ms| move || ms * MS;
        assert!(key.try_send(20, now(3), || bail!("send failed")).is_err());
        assert!(key.try_send(20, now(4), || Ok(())).unwrap());
        assert!(!key.try_send(20, now(23), || unreachable!()).unwrap());
        assert!(key.try_send(0, now(23), || Ok(())).unwrap());
        assert!(!key.try_send(20, now(42), || unreachable!()).unwrap());
        key.physical.store(40 * MS, Ordering::Release);
        assert!(!key.try_send(20, now(59), || unreachable!()).unwrap());
        assert!(key.try_send(20, now(60), || Ok(())).unwrap());
    }

    #[test]
    fn physical_down_marks_only_the_matching_binding_and_resets_on_rebind() {
        const G: u16 = 71;
        const A: u16 = 65;
        const D: u16 = 68;
        let binding = WindowBinding::default();
        {
            let mut state = binding.state.write();
            state.generation = 1;
            state.target = Some(dummy_target(1));
        }
        let first = binding.snapshot().unwrap();
        binding.observe_physical_down(G, || 2);
        assert!(first.try_key_down(G, 60_000, || Ok(())).unwrap());
        assert!(first.try_key_down(A, 60_000, || Ok(())).unwrap());
        let other_clone = binding.snapshot().unwrap();
        binding.observe_physical_down(D, || 1);
        assert!(!other_clone
            .try_key_down(G, 60_000, || unreachable!())
            .unwrap());
        assert!(!other_clone
            .try_key_down(A, 60_000, || unreachable!())
            .unwrap());
        assert!(!other_clone
            .try_key_down(D, 60_000, || unreachable!())
            .unwrap());
        {
            let mut state = binding.state.write();
            state.generation = 2;
            state.target = Some(dummy_target(2));
        }
        binding.observe_physical_down(G, || 1);
        let second = binding.snapshot().unwrap();
        assert!(second
            .try_key_down(G, 60_000, || {
                // A physical event may arrive while a generated send owns its lock.
                binding.observe_physical_down(G, || 2);
                Ok(())
            })
            .unwrap());
        assert!(!second.try_key_down(G, 60_000, || unreachable!()).unwrap());
        assert!(second.try_key_down(D, 60_000, || Ok(())).unwrap());
    }

    #[test]
    fn concurrent_generated_downs_share_one_minimum_interval() {
        let key = KeyPress::default();
        let start = std::sync::Barrier::new(2);
        let wins = std::thread::scope(|scope| {
            let attempt = || {
                start.wait();
                key.try_send(20_000, || 1, || Ok(())).unwrap()
            };
            let other = scope.spawn(attempt);
            [attempt(), other.join().unwrap()]
        });
        assert_eq!(wins.into_iter().filter(|&won| won).count(), 1);
    }

    fn dummy_target(hwnd: isize) -> BoundWindow {
        let process_id = unsafe { GetCurrentProcessId() };
        BoundWindow {
            hwnd,
            process_id,
            thread_id: 1,
            class_name: "test".to_owned(),
            title_at_bind: "test".to_owned(),
            process: Arc::new(ProcessHandle::open(process_id).unwrap()),
            key_presses: Arc::new(KeyPressHistory::new()),
            test_focus: None,
        }
    }

    #[test]
    fn stale_snapshot_cannot_clear_new_binding() {
        let binding = WindowBinding::default();
        {
            let mut state = binding.state.write();
            state.generation = 1;
            state.target = Some(dummy_target(1));
        }
        let stale = binding.snapshot().unwrap();
        {
            let mut state = binding.state.write();
            state.generation = 2;
            state.target = Some(dummy_target(2));
        }

        assert!(!binding.clear_if_current(&stale));
        assert_eq!(binding.snapshot().unwrap().target().hwnd(), 2);
    }

    #[test]
    fn stale_snapshot_cannot_dispatch_to_old_target() {
        let binding = WindowBinding::default();
        {
            let mut state = binding.state.write();
            state.generation = 1;
            state.target = Some(dummy_target(1));
        }
        let stale = binding.snapshot().unwrap();
        {
            let mut state = binding.state.write();
            state.generation = 2;
            state.target = Some(dummy_target(2));
        }

        let called = std::sync::atomic::AtomicBool::new(false);
        let result = binding.with_current_target(&stale, |_| {
            called.store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        });
        assert!(result.is_err());
        assert!(!called.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn invalid_window_identity_is_rejected() {
        assert!(!dummy_target(0).validate());
    }
}
