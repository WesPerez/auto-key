use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Default)]
struct StartEpoch {
    serial: u64,
    all: u64,
    tasks: std::collections::BTreeMap<u64, u64>,
}
impl StartEpoch {
    fn accepts(&self, id: u64, observed: u64) -> bool {
        observed >= self.all && observed >= self.tasks.get(&id).copied().unwrap_or(0)
    }
}
static START_EPOCH: once_cell::sync::Lazy<parking_lot::Mutex<StartEpoch>> =
    once_cell::sync::Lazy::new(Default::default);
pub(crate) fn start_epoch() -> u64 {
    START_EPOCH.lock().serial
}

// The command router is the final serialization point: an already queued
// shortcut must not restart a task after a stop or a change of binding.
pub(crate) fn route_command(command: crate::AppCommand) -> Option<crate::AppCommand> {
    if let crate::AppCommand::StopTask(id) = command {
        if !DESIRED.read().iter().any(|(task, _)| *task == id) {
            return Some(command);
        }
    }
    if let crate::AppCommand::StartTaskShortcut(id, _) = command {
        if !DESIRED.read().iter().any(|(task, _)| *task == id) {
            return None;
        }
    }
    route_with_epoch(command, &mut START_EPOCH.lock())
}
fn route_with_epoch(
    command: crate::AppCommand,
    epoch: &mut StartEpoch,
) -> Option<crate::AppCommand> {
    use crate::AppCommand;
    match command {
        AppCommand::StartTaskShortcut(id, observed) => epoch
            .accepts(id, observed)
            .then_some(AppCommand::StartTask(id)),
        AppCommand::StopTask(id) => {
            epoch.serial += 1;
            epoch.tasks.insert(id, epoch.serial);
            Some(command)
        }
        AppCommand::StopWorkflow
        | AppCommand::ToggleWorkflow
        | AppCommand::Stop
        | AppCommand::BindingChanged
        | AppCommand::Exit => {
            epoch.serial += 1;
            epoch.all = epoch.serial;
            epoch.tasks.clear();
            Some(command)
        }
        _ => Some(command),
    }
}

const RELEASE_SETTLE: Duration = Duration::from_millis(30);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

struct PendingRelease {
    registration: i32,
    task: u64,
    shortcut: Shortcut,
    started: Instant,
    released: Option<Instant>,
    epoch: u64,
}

#[derive(Default)]
pub(crate) struct ReleaseGate(Vec<PendingRelease>);

impl ReleaseGate {
    pub fn arm(&mut self, registration: i32, task: u64, shortcut: Shortcut, now: Instant) {
        // At most one pending gesture per registered task, including key repeat.
        if !self.0.iter().any(|p| p.task == task) {
            self.0.push(PendingRelease {
                registration,
                task,
                shortcut,
                started: now,
                released: None,
                epoch: start_epoch(),
            });
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[cfg(test)]
    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn cancel(&mut self, task: u64) {
        self.0.retain(|p| p.task != task);
    }
    pub fn retire(&mut self, registrations: &[i32]) {
        self.0.retain(|p| !registrations.contains(&p.registration));
    }

    // Only observe key state. Never release the user's physical keys or block
    // the hook thread; its message pump must keep receiving their KeyUp events.
    pub fn poll(
        &mut self,
        now: Instant,
        mut key_down: impl FnMut(u16) -> bool,
        mut current: impl FnMut(i32, u64, Shortcut) -> bool,
    ) -> Vec<(u64, Shortcut, bool, u64, u64)> {
        let mut finished = Vec::new();
        self.0.retain_mut(|p| {
            let accepted = START_EPOCH.lock().accepts(p.task, p.epoch);
            if !accepted || !current(p.registration, p.task, p.shortcut) {
                return false;
            }
            let elapsed = now.saturating_duration_since(p.started);
            let down = key_down(p.shortcut.key)
                || [0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C]
                    .into_iter()
                    .any(&mut key_down);
            if down {
                p.released = None;
            } else {
                p.released.get_or_insert(now);
            }
            let ready = p
                .released
                .is_some_and(|at| now.saturating_duration_since(at) >= RELEASE_SETTLE);
            if ready || elapsed >= RELEASE_TIMEOUT {
                finished.push((
                    p.task,
                    p.shortcut,
                    ready,
                    elapsed.as_millis() as u64,
                    p.epoch,
                ));
                false
            } else {
                true
            }
        });
        finished
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shortcut {
    pub key: u16,
    pub modifiers: u32,
}
impl Shortcut {
    pub fn validate(self) -> Result<()> {
        ensure!(
            crate::config::supported_combo_key(self.key) && self.key != 0x1B,
            "请选择字母、数字、功能键等作为快捷键"
        );
        ensure!(self.modifiers & !7 == 0, "不支持 Windows 键快捷键");
        ensure!(
            self.modifiers != 0 || (0x70..=0x87).contains(&self.key),
            "普通按键需搭配 Ctrl、Alt 或 Shift；F1–F24 可单独使用"
        );
        ensure!(
            !matches!(
                (self.key, self.modifiers),
                (0x5A, 2 | 6) | (0x20, 3) | (0x73, 1) | (0x09, 1) | (0x20, 1)
            ),
            "此快捷键已由系统或自动按键使用"
        );
        Ok(())
    }
    pub fn label(self) -> String {
        let mut parts = Vec::new();
        if self.modifiers & 2 != 0 {
            parts.push("Ctrl".to_owned());
        }
        if self.modifiers & 4 != 0 {
            parts.push("Shift".to_owned());
        }
        if self.modifiers & 1 != 0 {
            parts.push("Alt".to_owned());
        }
        parts.push(
            crate::hotkey::key_display_name(self.key)
                .trim_end_matches('键')
                .to_owned(),
        );
        parts.join("+")
    }
}
pub fn validate(book: &super::TaskBook) -> Result<()> {
    let mut used = Vec::new();
    for task in &book.tasks {
        if let Some(key) = task.shortcut {
            key.validate()?;
            ensure!(
                !used.contains(&key),
                "快捷键 {} 已被其他任务使用",
                key.label()
            );
            used.push(key);
        }
    }
    Ok(())
}

static DESIRED: once_cell::sync::Lazy<parking_lot::RwLock<Vec<(u64, Shortcut)>>> =
    once_cell::sync::Lazy::new(Default::default);
pub static ERRORS: once_cell::sync::Lazy<
    parking_lot::RwLock<std::collections::BTreeMap<u64, String>>,
> = once_cell::sync::Lazy::new(Default::default);
pub fn publish(book: &super::TaskBook) {
    let desired: Vec<_> = book
        .tasks
        .iter()
        .filter_map(|t| t.shortcut.map(|s| (t.id, s)))
        .collect();
    let mut current = DESIRED.write();
    if *current != desired {
        *current = desired;
        let task_ids: Vec<_> = current.iter().map(|(id, _)| *id).collect();
        drop(current);
        START_EPOCH
            .lock()
            .tasks
            .retain(|id, _| task_ids.contains(id));
        crate::hook::refresh_task_keys();
    }
}
#[derive(Default)]
pub struct Registry {
    entries: Vec<(i32, u64, Shortcut)>,
}
impl Registry {
    pub fn refresh(&mut self) -> Vec<i32> {
        use windows::Win32::UI::Input::KeyboardAndMouse::*;
        let desired = DESIRED.read().clone();
        let retired = self.retire_changed(&desired);
        for &id in &retired {
            let _ = unsafe { UnregisterHotKey(None, id) };
        }
        // Before recycling an ID, discard its old queued WM_HOTKEY. Keep other
        // application hotkeys, including unchanged task registrations.
        drain_retired_hotkeys(&retired);
        let mut errors = ERRORS.write();
        errors.clear();
        for &(task, shortcut) in &desired {
            if self
                .entries
                .iter()
                .any(|entry| (entry.1, entry.2) == (task, shortcut))
            {
                continue;
            }
            if let Err(e) = shortcut.validate() {
                errors.insert(task, e.to_string());
                continue;
            }
            let Some(id) = self.free_id() else {
                errors.insert(task, "快捷键注册数量已达到上限".into());
                continue;
            };
            match unsafe {
                RegisterHotKey(
                    None,
                    id,
                    HOT_KEY_MODIFIERS(shortcut.modifiers) | MOD_NOREPEAT,
                    u32::from(shortcut.key),
                )
            } {
                Ok(()) => self.entries.push((id, task, shortcut)),
                Err(e) => {
                    errors.insert(
                        task,
                        format!("{} 无法注册，可能已被占用：{e}", shortcut.label()),
                    );
                }
            }
        }
        retired
    }
    fn retire_changed(&mut self, desired: &[(u64, Shortcut)]) -> Vec<i32> {
        let mut retired = Vec::new();
        self.entries.retain(|&(id, task, key)| {
            if desired.contains(&(task, key)) {
                true
            } else {
                retired.push(id);
                false
            }
        });
        retired
    }
    fn free_id(&self) -> Option<i32> {
        (1001..=0xbfff).find(|id| !self.entries.iter().any(|entry| entry.0 == *id))
    }
    pub fn contains(&self, id: i32) -> bool {
        self.entries.iter().any(|e| e.0 == id)
    }
    pub fn resolve(&self, id: i32) -> Option<(u64, Shortcut)> {
        self.entries
            .iter()
            .find(|e| e.0 == id)
            .and_then(|&(_, task, key)| {
                DESIRED.read().contains(&(task, key)).then_some((task, key))
            })
    }
}
fn drain_retired_hotkeys(retired: &[i32]) {
    if retired.is_empty() {
        return;
    }
    use windows::Win32::{System::Threading::GetCurrentThreadId, UI::WindowsAndMessaging::*};
    let mut keep = Vec::new();
    let mut message = MSG::default();
    unsafe {
        while PeekMessageW(&mut message, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE).as_bool() {
            if !retired.contains(&(message.wParam.0 as i32)) {
                keep.push(message);
            }
        }
        for message in keep {
            let _ = PostThreadMessageW(
                GetCurrentThreadId(),
                message.message,
                message.wParam,
                message.lParam,
            );
        }
    }
}
impl Drop for Registry {
    fn drop(&mut self) {
        for (id, _, _) in self.entries.drain(..) {
            let _ =
                unsafe { windows::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey(None, id) };
        }
    }
}

pub fn matches(key: u16, modifiers: u32) -> bool {
    DESIRED
        .read()
        .iter()
        .any(|(_, s)| s.key == key && s.modifiers == modifiers)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stopping_one_task_preserves_other_pending_shortcuts() {
        use crate::AppCommand;
        let mut epoch = StartEpoch {
            serial: 7,
            ..Default::default()
        };
        route_with_epoch(AppCommand::StopTask(42), &mut epoch);
        assert_eq!(
            route_with_epoch(AppCommand::StartTaskShortcut(42, 7), &mut epoch),
            None
        );
        assert_eq!(
            route_with_epoch(AppCommand::StartTaskShortcut(43, 7), &mut epoch),
            Some(AppCommand::StartTask(43))
        );
        route_with_epoch(AppCommand::BindingChanged, &mut epoch);
        assert_eq!(
            route_with_epoch(AppCommand::StartTaskShortcut(43, 8), &mut epoch),
            None
        );
    }

    #[test]
    fn registry_reuses_retired_ids_and_keeps_unchanged_registrations() {
        let key = Shortcut {
            key: 0x74,
            modifiers: 2,
        };
        let mut registry = Registry {
            entries: vec![(1001, 1, key), (1002, 2, key)],
        };
        for task in 3..60000 {
            assert_eq!(
                registry.retire_changed(&[(1, key), (task, key)]),
                vec![1002]
            );
            assert_eq!(registry.free_id(), Some(1002));
            registry.entries.push((1002, task, key));
            assert_eq!(registry.entries[0], (1001, 1, key));
        }
        // Synthetic entries are pure data, never native hotkey registrations.
        registry.entries.clear();
    }

    #[test]
    fn changed_registration_cancels_only_its_pending_release() {
        let key = Shortcut {
            key: 0x74,
            modifiers: 2,
        };
        let mut pending = ReleaseGate::default();
        let now = Instant::now();
        pending.arm(1001, 1, key, now);
        pending.arm(1002, 2, key, now);
        pending.retire(&[1001]);
        assert!(pending.poll(now, |_| false, |_, _, _| true).is_empty());
        let ready = pending.poll(now + RELEASE_SETTLE, |_| false, |_, _, _| true);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].0, 2);
    }

    #[test]
    fn recycled_hotkey_id_discards_only_its_queued_messages() {
        use windows::Win32::{
            Foundation::{LPARAM, WPARAM},
            System::Threading::GetCurrentThreadId,
            UI::WindowsAndMessaging::*,
        };
        unsafe {
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, WM_HOTKEY, WM_HOTKEY, PM_NOREMOVE);
            PostThreadMessageW(GetCurrentThreadId(), WM_HOTKEY, WPARAM(1001), LPARAM(0)).unwrap();
            PostThreadMessageW(GetCurrentThreadId(), WM_HOTKEY, WPARAM(1002), LPARAM(0)).unwrap();
            drain_retired_hotkeys(&[1001]);
            assert!(PeekMessageW(&mut msg, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE).as_bool());
            assert_eq!(msg.wParam.0, 1002);
            assert!(!PeekMessageW(&mut msg, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE).as_bool());
        }
    }

    #[test]
    fn routed_stops_and_rebinding_cancel_even_an_already_dispatched_shortcut() {
        use crate::AppCommand;
        for cancel in [
            AppCommand::StopTask(42),
            AppCommand::StopWorkflow,
            AppCommand::Stop,
            AppCommand::ToggleWorkflow,
            AppCommand::BindingChanged,
            AppCommand::Exit,
        ] {
            let mut epoch = StartEpoch {
                serial: 7,
                ..Default::default()
            };
            assert_eq!(route_with_epoch(cancel, &mut epoch), Some(cancel));
            assert_eq!(
                route_with_epoch(AppCommand::StartTaskShortcut(42, 7), &mut epoch),
                None
            );
            assert_eq!(
                route_with_epoch(AppCommand::StartTaskShortcut(42, 8), &mut epoch),
                Some(AppCommand::StartTask(42))
            );
        }
        let mut epoch = StartEpoch {
            serial: 7,
            ..Default::default()
        };
        assert_eq!(
            route_with_epoch(AppCommand::StopAutomatic, &mut epoch),
            Some(AppCommand::StopAutomatic)
        );
        assert_eq!(
            route_with_epoch(AppCommand::StartTaskShortcut(42, 7), &mut epoch),
            Some(AppCommand::StartTask(42))
        );
    }

    #[test]
    fn starts_once_only_after_trigger_and_left_or_right_modifiers_are_released() {
        for (key, modifier, mask) in [
            (0x51, 0xA4, 1),
            (0x51, 0xA5, 1),
            (0x51, 0xA2, 2),
            (0x74, 0xA1, 4),
        ] {
            let shortcut = Shortcut {
                key,
                modifiers: mask,
            };
            let mut gate = ReleaseGate::default();
            let at = Instant::now();
            gate.arm(1001, 42, shortcut, at);
            gate.arm(1001, 42, shortcut, at); // repeated WM_HOTKEY cannot queue another run
            assert!(gate
                .poll(at, |vk| vk == key || vk == modifier, |_, _, _| true)
                .is_empty());
            assert!(gate
                .poll(
                    at + Duration::from_millis(100),
                    |vk| vk == modifier,
                    |_, _, _| true
                )
                .is_empty());
            assert!(gate
                .poll(at + Duration::from_millis(200), |_| false, |_, _, _| true)
                .is_empty());
            // A modifier pressed during the settling period restarts it.
            assert!(gate
                .poll(
                    at + Duration::from_millis(220),
                    |vk| vk == modifier,
                    |_, _, _| true
                )
                .is_empty());
            assert!(gate
                .poll(at + Duration::from_millis(250), |_| false, |_, _, _| true)
                .is_empty());
            assert_eq!(
                gate.poll(at + Duration::from_millis(280), |_| false, |_, _, _| true),
                vec![(42, shortcut, true, 280, start_epoch())]
            );
            assert!(gate.is_empty());
            assert!(gate
                .poll(at + Duration::from_secs(1), |_| false, |_, _, _| true)
                .is_empty());
        }
    }

    #[test]
    fn stale_cancelled_or_held_shortcuts_cannot_start_later() {
        let at = Instant::now();
        let shortcut = Shortcut {
            key: 0x51,
            modifiers: 1,
        };
        let mut gate = ReleaseGate::default();
        gate.arm(1001, 42, shortcut, at);
        assert!(gate.poll(at, |_| false, |_, _, _| false).is_empty());
        assert!(gate.is_empty());
        gate.arm(1001, 42, shortcut, at);
        assert_eq!(
            gate.poll(at + RELEASE_TIMEOUT, |vk| vk == 0xA4, |_, _, _| true),
            vec![(42, shortcut, false, 5000, start_epoch())]
        );
        assert!(gate
            .poll(
                at + RELEASE_TIMEOUT + RELEASE_SETTLE,
                |_| false,
                |_, _, _| true
            )
            .is_empty());
        gate.arm(1001, 42, shortcut, at);
        gate.cancel(42);
        assert!(gate.is_empty());
        gate.arm(1001, 42, shortcut, at);
        gate.clear();
        assert!(gate
            .poll(at + RELEASE_SETTLE, |_| false, |_, _, _| true)
            .is_empty());
    }

    #[test]
    fn duplicate_reserved_and_plain_keys_are_rejected_and_old_global_is_free() {
        for s in [
            Shortcut {
                key: 0x5a,
                modifiers: 2,
            },
            Shortcut {
                key: 0x5a,
                modifiers: 6,
            },
            Shortcut {
                key: 0x20,
                modifiers: 3,
            },
            Shortcut {
                key: 65,
                modifiers: 0,
            },
        ] {
            assert!(s.validate().is_err());
        }
        let shortcut = Shortcut {
            key: 0x58,
            modifiers: 6,
        };
        assert!(shortcut.validate().is_ok());
        assert_eq!(shortcut.label(), "Ctrl+Shift+X");
        let task = super::super::Task {
            shortcut: Some(shortcut),
            ..Default::default()
        };
        assert!(validate(&super::super::TaskBook {
            tasks: vec![task.clone(), task]
        })
        .is_err());
    }
}
