//! Background semantic activation, scoped to one bound window (never desktop hit-testing).
use crate::window::{BindingSnapshot, BoundWindow, WindowBinding};
use anyhow::{bail, ensure, Context, Result};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    System::{
        Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        },
        StationsAndDesktops::{GetThreadDesktop, SetThreadDesktop, HDESK},
        Threading::GetCurrentThreadId,
    },
    UI::{
        Accessibility::*,
        WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId, IsChild, IsWindowVisible,
        },
    },
};

static BUSY: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
thread_local! {
    static FORCE_PROVIDER_BUSY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(in crate::workflow) fn with_busy_provider<T>(run: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            FORCE_PROVIDER_BUSY.set(self.0);
        }
    }
    let _reset = Reset(FORCE_PROVIDER_BUSY.replace(true));
    run()
}
const PREPARING: u8 = 0;
const COMMITTED: u8 = 1;
const STARTED: u8 = 2;
const CANCELLED: u8 = 3;

pub(super) enum Attempt {
    Unsupported,
    Invoked(&'static str),
}
enum Reply {
    Prepared,
    Done(Result<Attempt>),
}

struct Busy;
impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}
struct Cancel(Arc<AtomicU8>);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(CANCELLED, Ordering::Release);
    }
}
struct Com;
impl Drop for Com {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

/// One native worker maximum, including a timed-out provider. Selection and authorization
/// are separate: cancellation during discovery can never initiate a later action.
#[allow(clippy::too_many_arguments)]
pub(super) fn activate(
    target: &BoundWindow,
    screen: POINT,
    root_only: bool,
    bound: Option<(Arc<WindowBinding>, BindingSnapshot)>,
    require_foreground: bool,
    geometry: super::ClickGeometry,
    mut check: impl FnMut() -> Result<()>,
) -> Result<Attempt> {
    // Fault injection occurs before discovery so a hidden-window fixture can
    // verify that Auto never touches a failing provider, without foreground input.
    #[cfg(test)]
    if FORCE_PROVIDER_BUSY.get() {
        return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
            0x800700AAu32 as i32,
        ))
        .into());
    }
    check()?;
    ensure!(target.validate(), "无障碍点击前绑定窗口已失效");
    // Some providers activate their own window when invoked. Automatic background
    // operation must stay on messages if this target is not already foreground.
    if require_foreground && !foreground_matches(target) {
        return Ok(Attempt::Unsupported);
    }
    // A hidden window has no actionable visible element; also keeps native tests isolated.
    if !unsafe { IsWindowVisible(HWND(target.hwnd() as *mut _)).as_bool() } {
        return Ok(Attempt::Unsupported);
    }
    let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) }?.0 as isize;
    ensure!(
        !BUSY.swap(true, Ordering::AcqRel),
        "上次无障碍调用仍在结束，请稍后重试"
    );
    let gate = Arc::new(AtomicU8::new(PREPARING));
    let cancel = Cancel(gate.clone());
    let worker_gate = gate.clone();
    let target = target.clone();
    let (tx, rx) = mpsc::sync_channel(2);
    let (commit_tx, commit_rx) = mpsc::sync_channel(1);
    if let Err(error) = std::thread::Builder::new()
        .name("workflow-accessibility".into())
        .spawn(move || {
            let _busy = Busy;
            let _dpi = super::Dpi::enter();
            let result = (|| -> Result<Attempt> {
                // Associate this windowless worker with the caller's desktop; never switch
                // the user's active desktop. Also supports noninteractive native fixtures.
                unsafe {
                    SetThreadDesktop(HDESK(desktop as *mut _))?;
                }
                unsafe {
                    CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
                }
                let _com = Com;
                let prepared = match unsafe { locate(&target, screen, root_only, &worker_gate) } {
                    Ok(prepared) => prepared,
                    // No action has been authorized or attempted at this stage. Only
                    // definite provider absence/unavailability permits message fallback.
                    Err(error) if provider_unavailable(&error) => return Ok(Attempt::Unsupported),
                    Err(error) => return Err(error),
                };
                let Some(prepared) = prepared else {
                    return Ok(Attempt::Unsupported);
                };
                tx.send(Reply::Prepared).context("无障碍调用已取消")?;
                commit_rx
                    .recv_timeout(Duration::from_secs(2))
                    .context("无障碍调用未获执行授权")?;
                ensure!(target.validate(), "无障碍调用前绑定窗口已失效");
                unsafe {
                    prepared.validate(&target, screen)?;
                }
                if require_foreground && !foreground_matches(&target) {
                    return Ok(Attempt::Unsupported);
                }
                geometry.validate(&target)?;
                // Linearize action start under the same generation lock as rebind.
                // Release it before calling the provider, which may hang indefinitely.
                // A later rebind cannot undo this already-started external operation.
                commit_start(&worker_gate, bound.as_ref())?;
                // Once the provider call starts, its outcome can be uncertain on timeout.
                // Never retry another method after reaching this point.
                unsafe {
                    prepared.invoke()?;
                }
                Ok(Attempt::Invoked(prepared.name()))
            })();
            let _ = tx.send(Reply::Done(result));
        })
    {
        BUSY.store(false, Ordering::Release);
        return Err(error.into());
    }
    let started = Instant::now();
    loop {
        check()?;
        ensure!(
            started.elapsed() < Duration::from_secs(3),
            "无障碍调用超时：结果可能未确定，未重试其他点击方式"
        );
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(Reply::Prepared) => {
                check()?;
                ensure!(
                    gate.compare_exchange(
                        PREPARING,
                        COMMITTED,
                        Ordering::AcqRel,
                        Ordering::Acquire
                    )
                    .is_ok(),
                    "无障碍调用已取消"
                );
                commit_tx.send(()).context("无障碍调用线程已停止")?;
            }
            Ok(Reply::Done(result)) => {
                drop(cancel);
                // Do not convert a cancellation after invocation into unsupported/fallback.
                check()?;
                return result;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("无障碍调用线程已停止"),
        }
    }
}

fn foreground_matches(target: &BoundWindow) -> bool {
    unsafe { GetForegroundWindow().0 as isize == target.hwnd() }
}

pub(super) fn commit_start(
    gate: &AtomicU8,
    bound: Option<&(Arc<WindowBinding>, BindingSnapshot)>,
) -> Result<()> {
    let start = || {
        ensure!(
            gate.compare_exchange(COMMITTED, STARTED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok(),
            "无障碍调用已取消"
        );
        Ok(())
    };
    if let Some((binding, snapshot)) = bound {
        binding.with_current_target(snapshot, |_| start())
    } else {
        start()
    }
}

enum Pattern {
    Invoke(IUIAutomationInvokePattern),
    Toggle(IUIAutomationTogglePattern),
    Select(IUIAutomationSelectionItemPattern),
}
struct Prepared {
    element: IUIAutomationElement,
    pattern: Pattern,
}
impl Prepared {
    fn name(&self) -> &'static str {
        match self.pattern {
            Pattern::Invoke(_) => "invoke",
            Pattern::Toggle(_) => "toggle",
            Pattern::Select(_) => "select",
        }
    }
    unsafe fn invoke(&self) -> Result<()> {
        match &self.pattern {
            Pattern::Invoke(p) => p.Invoke(),
            Pattern::Toggle(p) => p.Toggle(),
            Pattern::Select(p) => p.Select(),
        }
        .context("无障碍控件调用失败，未重试其他点击方式")
    }
    unsafe fn validate(&self, target: &BoundWindow, point: POINT) -> Result<()> {
        let root = HWND(target.hwnd() as *mut _);
        let mut pid = 0;
        GetWindowThreadProcessId(root, Some(&mut pid));
        ensure!(
            self.element.CurrentProcessId()? as u32 == pid,
            "无障碍控件进程已变化"
        );
        let native = self.element.CurrentNativeWindowHandle()?;
        ensure!(
            native.is_invalid() || native == root || IsChild(root, native).as_bool(),
            "无障碍控件不属于绑定窗口"
        );
        ensure!(
            self.element.CurrentIsEnabled()?.as_bool()
                && !self.element.CurrentIsOffscreen()?.as_bool(),
            "无障碍控件不可用"
        );
        ensure!(
            contains(self.element.CurrentBoundingRectangle()?, point),
            "无障碍控件位置已变化"
        );
        let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let bound = uia.ElementFromHandle(root)?;
        let walker = uia.ControlViewWalker()?;
        ensure!(
            descends_from(&uia, &walker, &self.element, &bound)?,
            "无障碍控件已移出绑定窗口"
        );
        Ok(())
    }
}

// windows-core 0.58 Type::from_abi uses Error::empty (HRESULT 0) for a successful
// null element (end of tree). Also accept E_POINTER from native providers.
// All other provider failures must stop discovery, rather than enabling auto fallback.
fn optional_element(
    result: windows::core::Result<IUIAutomationElement>,
) -> Result<Option<IUIAutomationElement>> {
    match result {
        Ok(element) => Ok(Some(element)),
        Err(error) if [0, 0x80004003].contains(&(error.code().0 as u32)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

unsafe fn descends_from(
    uia: &IUIAutomation,
    walker: &IUIAutomationTreeWalker,
    element: &IUIAutomationElement,
    ancestor: &IUIAutomationElement,
) -> Result<bool> {
    let mut current = Some(element.clone());
    for _ in 0..65 {
        let Some(element) = current else {
            return Ok(false);
        };
        if uia.CompareElements(&element, ancestor)?.as_bool() {
            return Ok(true);
        }
        current = optional_element(walker.GetParentElement(&element))?;
    }
    bail!("无障碍控件父级链过长")
}

fn contains(rect: RECT, p: POINT) -> bool {
    rect.right > rect.left
        && rect.bottom > rect.top
        && p.x >= rect.left
        && p.x < rect.right
        && p.y >= rect.top
        && p.y < rect.bottom
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Semantic {
    Invoke,
    Toggle,
    Select,
}
fn semantic(kind: UIA_CONTROLTYPE_ID) -> Option<Semantic> {
    if [
        UIA_ButtonControlTypeId,
        UIA_HyperlinkControlTypeId,
        UIA_MenuItemControlTypeId,
        UIA_SplitButtonControlTypeId,
    ]
    .contains(&kind)
    {
        Some(Semantic::Invoke)
    } else if kind == UIA_CheckBoxControlTypeId {
        Some(Semantic::Toggle)
    } else if [
        UIA_RadioButtonControlTypeId,
        UIA_ListItemControlTypeId,
        UIA_TabItemControlTypeId,
        UIA_TreeItemControlTypeId,
    ]
    .contains(&kind)
    {
        Some(Semantic::Select)
    } else {
        None
    }
}

unsafe fn pattern(element: &IUIAutomationElement) -> Result<Option<Pattern>> {
    let result = match semantic(element.CurrentControlType()?) {
        Some(Semantic::Invoke) => element
            .GetCurrentPatternAs(UIA_InvokePatternId)
            .map(Pattern::Invoke),
        Some(Semantic::Toggle) => element
            .GetCurrentPatternAs(UIA_TogglePatternId)
            .map(Pattern::Toggle),
        Some(Semantic::Select) => element
            .GetCurrentPatternAs(UIA_SelectionItemPatternId)
            .map(Pattern::Select),
        None => return Ok(None),
    };
    match result {
        Ok(p) => Ok(Some(p)),
        Err(e)
            if [0, UIA_E_NOTSUPPORTED, 0x80004002, 0x80004003].contains(&(e.code().0 as u32)) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

fn provider_unavailable(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<windows::core::Error>()
        .is_some_and(|error| {
            [
                UIA_E_NOTSUPPORTED,
                UIA_E_ELEMENTNOTAVAILABLE,
                UIA_E_PROXYASSEMBLYNOTLOADED,
                0x80004002, // E_NOINTERFACE
                0x80040154, // REGDB_E_CLASSNOTREG
                0x800401FD, // CO_E_OBJNOTCONNECTED
                0x80010108, // RPC_E_DISCONNECTED
            ]
            .contains(&(error.code().0 as u32))
        })
}

unsafe fn locate(
    target: &BoundWindow,
    point: POINT,
    root_only: bool,
    gate: &AtomicU8,
) -> Result<Option<Prepared>> {
    let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
    let root = HWND(target.hwnd() as *mut _);
    let mut pid = 0;
    GetWindowThreadProcessId(root, Some(&mut pid));
    let element = uia.ElementFromHandle(root)?;
    ensure!(
        element.CurrentProcessId()? as u32 == pid,
        "无障碍根控件进程不匹配"
    );
    let walker = uia.ControlViewWalker()?;
    let mut stack = vec![(element, 0usize)];
    let mut visited = 0;
    let mut chosen: Option<(Prepared, usize)> = None;
    let mut candidates = Vec::new();
    let mut ambiguous = false;
    while let Some((element, depth)) = stack.pop() {
        ensure!(
            gate.load(Ordering::Acquire) == PREPARING,
            "无障碍查找已取消"
        );
        visited += 1;
        ensure!(
            visited <= 512 && depth <= 64,
            "无障碍控件树过大，请改用窗口消息点击"
        );
        if element.CurrentProcessId()? as u32 != pid {
            continue;
        }
        let native = element.CurrentNativeWindowHandle()?;
        if !native.is_invalid() && native != root && !IsChild(root, native).as_bool() {
            continue;
        }
        if !contains(element.CurrentBoundingRectangle()?, point) {
            continue;
        }
        if element.CurrentIsEnabled()?.as_bool() && !element.CurrentIsOffscreen()?.as_bool() {
            if let Some(pattern) = pattern(&element)? {
                candidates.push(element.clone());
                match &chosen {
                    Some((_, best_depth)) if *best_depth > depth => {}
                    Some((_, best_depth)) if *best_depth == depth => {
                        ambiguous = true;
                    }
                    _ => {
                        chosen = Some((
                            Prepared {
                                element: element.clone(),
                                pattern,
                            },
                            depth,
                        ));
                        ambiguous = false;
                    }
                }
            }
        }
        if !root_only {
            let mut child = optional_element(walker.GetFirstChildElement(&element))?;
            let mut siblings = 0;
            while let Some(current) = child {
                ensure!(
                    gate.load(Ordering::Acquire) == PREPARING,
                    "无障碍查找已取消"
                );
                siblings += 1;
                ensure!(siblings <= 512 && stack.len() < 512, "无障碍控件树过大");
                child = optional_element(walker.GetNextSiblingElement(&current))?;
                stack.push((current, depth + 1));
            }
        }
    }
    ensure!(
        !ambiguous,
        "点击位置存在重叠的无障碍控件，请改用窗口消息点击"
    );
    if let Some((selected, _)) = &chosen {
        for candidate in &candidates {
            ensure!(
                descends_from(&uia, &walker, &selected.element, candidate)?,
                "点击位置存在重叠的无障碍操作，请改用窗口消息点击"
            );
        }
    }
    Ok(chosen.map(|(prepared, _)| prepared))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn semantic_activation_preserves_control_meaning() {
        assert_eq!(semantic(UIA_ButtonControlTypeId), Some(Semantic::Invoke));
        assert_eq!(semantic(UIA_CheckBoxControlTypeId), Some(Semantic::Toggle));
        assert_eq!(
            semantic(UIA_RadioButtonControlTypeId),
            Some(Semantic::Select)
        );
        assert_eq!(semantic(UIA_EditControlTypeId), None);
        assert_eq!(semantic(UIA_WindowControlTypeId), None);
    }
    #[test]
    fn cancellation_prevents_late_commit() {
        let gate = Arc::new(AtomicU8::new(PREPARING));
        let cancel = Cancel(gate.clone());
        drop(cancel);
        assert!(gate
            .compare_exchange(PREPARING, COMMITTED, Ordering::AcqRel, Ordering::Acquire)
            .is_err());
        gate.store(COMMITTED, Ordering::Release);
        drop(Cancel(gate.clone()));
        assert!(gate
            .compare_exchange(COMMITTED, STARTED, Ordering::AcqRel, Ordering::Acquire)
            .is_err());
    }
    #[test]
    fn bounds_are_exclusive_at_bottom_and_right() {
        let r = RECT {
            left: 2,
            top: 3,
            right: 8,
            bottom: 9,
        };
        assert!(contains(r, POINT { x: 2, y: 3 }));
        assert!(!contains(r, POINT { x: 8, y: 3 }));
        assert!(!contains(r, POINT { x: 3, y: 9 }));
    }
    #[test]
    fn only_definite_provider_absence_allows_discovery_fallback() {
        let unavailable: anyhow::Error =
            windows::core::Error::from_hresult(windows::core::HRESULT(0x80040154u32 as i32)).into();
        assert!(provider_unavailable(&unavailable));
        let timeout: anyhow::Error =
            windows::core::Error::from_hresult(windows::core::HRESULT(UIA_E_TIMEOUT as i32)).into();
        assert!(!provider_unavailable(&timeout));
        let ambiguous = anyhow::anyhow!("ambiguous scope");
        assert!(!provider_unavailable(&ambiguous));
    }

    #[test]
    fn native_uia_toggle_on_noninteractive_desktop() {
        use windows::{
            core::{w, PCWSTR},
            Win32::{Foundation::*, System::StationsAndDesktops::*, UI::WindowsAndMessaging::*},
        };
        // No SwitchDesktop and no input APIs: this desktop is never displayed.
        let name: Vec<u16> = format!(
            "AutoKeyUiaTest-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        )
        .encode_utf16()
        .chain(Some(0))
        .collect();
        let desktop = unsafe {
            CreateDesktopW(
                PCWSTR(name.as_ptr()),
                PCWSTR::null(),
                None,
                DESKTOP_CONTROL_FLAGS(0),
                DESKTOP_CREATEWINDOW.0
                    | DESKTOP_READOBJECTS.0
                    | DESKTOP_WRITEOBJECTS.0
                    | DESKTOP_ENUMERATE.0,
                None,
            )
        }
        .unwrap();
        let desktop_id = desktop.0 as isize;
        let worker = std::thread::spawn(move || {
            unsafe {
                SetThreadDesktop(HDESK(desktop_id as *mut _)).unwrap();
            }
            let (ready_tx, ready_rx) = mpsc::channel();
            let (stop_tx, stop_rx) = mpsc::channel();
            let fixture = std::thread::spawn(move || unsafe {
                SetThreadDesktop(HDESK(desktop_id as *mut _)).unwrap();
                let root = CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    w!(""),
                    WS_POPUP | WS_VISIBLE,
                    0,
                    0,
                    200,
                    160,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                let child = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("BUTTON"),
                    w!(""),
                    WS_CHILD | WS_VISIBLE | WINDOW_STYLE(3),
                    20,
                    20,
                    100,
                    60,
                    root,
                    None,
                    None,
                    None,
                )
                .unwrap();
                ready_tx.send((root.0 as isize, child.0 as isize)).unwrap();
                let mut msg = MSG::default();
                while stop_rx.try_recv().is_err() {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                DestroyWindow(root).unwrap();
            });
            let (root, child) = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let result = std::panic::catch_unwind(|| {
                let target = BoundWindow::capture_for_test(HWND(root as *mut _)).unwrap();
                // Exercise the shared production prelude as well as actual UIA Toggle:
                // before its 100ms movement wait completes, no checkbox action may occur.
                let mut delayed = false;
                let options = crate::workflow::ClickOptions {
                    method: crate::workflow::ClickMethod::Accessibility,
                    ..Default::default()
                };
                super::super::mouse_with_options(
                    &target,
                    40,
                    40,
                    crate::workflow::MouseKind::LeftClick,
                    &options,
                    |ms| {
                        if ms == 100 {
                            let mut checked = 0;
                            assert_ne!(
                                unsafe {
                                    SendMessageTimeoutW(
                                        HWND(child as *mut _),
                                        0x00F0,
                                        WPARAM(0),
                                        LPARAM(0),
                                        SMTO_ABORTIFHUNG | SMTO_BLOCK,
                                        200,
                                        Some(&mut checked),
                                    )
                                }
                                .0,
                                0
                            );
                            assert_eq!(checked, 0);
                            delayed = true;
                        }
                        std::thread::sleep(Duration::from_millis(u64::from(ms)));
                        Ok(())
                    },
                )
                .unwrap();
                assert!(
                    delayed,
                    "UIA semantic action must pass through movement delay"
                );
                let deadline = Instant::now() + Duration::from_millis(750);
                loop {
                    let mut checked = 0;
                    assert_ne!(
                        unsafe {
                            SendMessageTimeoutW(
                                HWND(child as *mut _),
                                0x00F0,
                                WPARAM(0),
                                LPARAM(0),
                                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                                200,
                                Some(&mut checked),
                            )
                        }
                        .0,
                        0
                    );
                    if checked == 1 {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "UIA toggle acknowledged but native checked state remained {checked}"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
            let _ = stop_tx.send(());
            fixture.join().unwrap();
            result.unwrap();
        });
        let result = worker.join();
        unsafe {
            CloseDesktop(desktop).unwrap();
        }
        result.unwrap();
    }
}
