use anyhow::Result;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

static WORKFLOW_ACTIVE: AtomicBool = AtomicBool::new(false);
pub(crate) fn workflow_active() -> bool {
    WORKFLOW_ACTIVE.load(Ordering::Acquire)
}

struct State {
    workflow: bool,
    workflow_waiters: u32,
    automatic_holds: [u16; 256],
    sustained: [bool; 256],
    manual_hold: [bool; 256],
    manual_combo_intent: [u8; 256],
    chord_reserved: [bool; 256],
}

pub struct OutputGate(Mutex<State>);

impl Default for OutputGate {
    fn default() -> Self {
        Self(Mutex::new(State {
            workflow: false,
            workflow_waiters: 0,
            automatic_holds: [0; 256],
            sustained: [false; 256],
            manual_hold: [false; 256],
            manual_combo_intent: [0; 256],
            chord_reserved: [false; 256],
        }))
    }
}

impl OutputGate {
    pub(crate) fn request_workflow(self: &std::sync::Arc<Self>) -> WorkflowRequest {
        self.0.lock().workflow_waiters += 1;
        WorkflowRequest {
            gate: self.clone(),
            waiting: true,
        }
    }

    pub(crate) fn automatic_paused(&self) -> bool {
        let state = self.0.lock();
        state.workflow || state.workflow_waiters != 0
    }

    #[cfg(test)]
    pub(crate) fn begin_workflow(self: &std::sync::Arc<Self>) -> Result<WorkflowLease> {
        let mut state = self.0.lock();
        anyhow::ensure!(
            !state.workflow
                && !state.automatic_holds.iter().any(|v| *v != 0)
                && !state.manual_hold.iter().any(|v| *v)
                && !state.manual_combo_intent.iter().any(|v| *v != 0)
                && !state.chord_reserved.iter().any(|v| *v),
            "请先松开连发/组合按键，再运行任务"
        );
        state.workflow = true;
        WORKFLOW_ACTIVE.store(true, Ordering::Release);
        Ok(WorkflowLease(self.clone()))
    }

    pub(crate) fn reserve_chord(&self, members: &[u16], manual: bool) -> bool {
        let mut state = self.0.lock();
        if state.workflow || (!manual && state.workflow_waiters != 0) {
            return false;
        }
        if members.iter().copied().any(|vk| {
            let i = usize::from(vk);
            state.automatic_holds[i] != 0
                || state.manual_hold[i]
                || state.chord_reserved[i]
                || (!manual && state.manual_combo_intent[i] != 0)
        }) {
            return false;
        }
        for &vk in members {
            state.chord_reserved[usize::from(vk)] = true;
        }
        true
    }

    // A prefix can use an existing automatic down. A tapped main still needs
    // its own edge unless another row is sustaining that key.
    // Reserve the rest atomically so a blocked chord never partially acquires keys.
    pub(crate) fn reserve_automatic_chord(
        &self,
        required: &[u16],
        main: Option<u16>,
    ) -> Option<Vec<u16>> {
        let mut state = self.0.lock();
        if state.workflow || state.workflow_waiters != 0 {
            return None;
        }
        if required.iter().any(|&vk| {
            let i = usize::from(vk);
            state.manual_hold[i]
                || state.manual_combo_intent[i] != 0
                || state.chord_reserved[i]
                || (Some(vk) == main && state.automatic_holds[i] != 0 && !state.sustained[i])
        }) {
            return None;
        }
        let mut borrowed = Vec::new();
        for &vk in required {
            let i = usize::from(vk);
            if state.automatic_holds[i] != 0 {
                state.automatic_holds[i] += 1;
                borrowed.push(vk);
            } else {
                state.chord_reserved[i] = true;
            }
        }
        Some(borrowed)
    }

    pub(crate) fn has_manual_input(&self, members: &[u16]) -> bool {
        let state = self.0.lock();
        members.iter().any(|&vk| {
            let i = usize::from(vk);
            state.manual_hold[i] || state.manual_combo_intent[i] != 0
        })
    }

    #[cfg(test)]
    pub(crate) fn manual_combo_intent(&self, prefix: &[u16], main: u16, active: bool) {
        self.manual_hold_intent(prefix.iter().copied().chain([main]), active);
    }

    pub(crate) fn manual_hold_intent(&self, members: impl Iterator<Item = u16>, active: bool) {
        let mut state = self.0.lock();
        for vk in members {
            let count = &mut state.manual_combo_intent[usize::from(vk)];
            if active {
                *count += 1;
            } else {
                *count -= 1;
            }
        }
    }

    pub(crate) fn free_chord(&self, members: &[u16]) {
        let mut state = self.0.lock();
        for &vk in members {
            state.chord_reserved[usize::from(vk)] = false;
        }
    }
    pub fn manual(&self, vk: u16, active: bool) {
        self.0.lock().manual_hold[usize::from(vk)] = active;
    }

    pub fn auto_down(&self, vk: u16, send: impl FnOnce() -> Result<()>) -> Result<bool> {
        self.claim_auto(vk, false, |held| {
            if !held {
                send()?;
            }
            Ok(true)
        })
    }

    #[cfg(test)]
    pub fn sustained_down(&self, vk: u16, send: impl FnOnce() -> Result<()>) -> Result<bool> {
        self.sustained_down_if(vk, |held| {
            if !held {
                send()?;
            }
            Ok(true)
        })
    }

    pub fn sustained_down_if(
        &self,
        vk: u16,
        send: impl FnOnce(bool) -> Result<bool>,
    ) -> Result<bool> {
        self.claim_auto(vk, true, send)
    }

    fn claim_auto(
        &self,
        vk: u16,
        sustained: bool,
        send: impl FnOnce(bool) -> Result<bool>,
    ) -> Result<bool> {
        let mut state = self.0.lock();
        let i = usize::from(vk);
        if state.workflow
            || state.workflow_waiters != 0
            || state.manual_hold[i]
            || state.manual_combo_intent[i] != 0
            || state.chord_reserved[i]
            || (state.automatic_holds[i] != 0 && !state.sustained[i] && !sustained)
        {
            return Ok(false);
        }
        if !send(state.automatic_holds[i] != 0)? {
            return Ok(false);
        }
        state.automatic_holds[i] += 1;
        state.sustained[i] |= sustained;
        Ok(true)
    }

    pub fn auto_up(&self, vk: u16, send: impl FnMut() -> Result<()>) -> Result<()> {
        self.release_auto(vk, false, send)
    }

    pub fn sustained_up(&self, vk: u16, send: impl FnMut() -> Result<()>) -> Result<()> {
        self.release_auto(vk, true, send)
    }

    fn release_auto(
        &self,
        vk: u16,
        sustained: bool,
        mut send: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        let mut state = self.0.lock();
        let i = usize::from(vk);
        if state.automatic_holds[i] == 0 {
            return Ok(());
        }
        if sustained {
            state.sustained[i] = false;
        }
        state.automatic_holds[i] -= 1;
        if state.automatic_holds[i] != 0 {
            return Ok(());
        }
        state.sustained[i] = false;
        send().or_else(|_| send())
    }

    // A repeated keydown extends the user's physical hold. It never owns a key-up.
    pub fn repeat(&self, vk: u16, send: impl FnOnce() -> Result<bool>) -> Result<bool> {
        let state = self.0.lock();
        let i = usize::from(vk);
        if state.workflow
            || !state.manual_hold[i]
            || state.automatic_holds[i] != 0
            || state.chord_reserved[i]
        {
            return Ok(false);
        }
        send()
    }
}

pub(crate) struct WorkflowRequest {
    gate: std::sync::Arc<OutputGate>,
    waiting: bool,
}
impl WorkflowRequest {
    pub(crate) fn try_begin(&mut self) -> Option<WorkflowLease> {
        let mut state = self.gate.0.lock();
        if !self.waiting
            || state.workflow
            || state.automatic_holds.iter().any(|v| *v != 0)
            || state.manual_hold.iter().any(|v| *v)
            || state.manual_combo_intent.iter().any(|v| *v != 0)
            || state.chord_reserved.iter().any(|v| *v)
        {
            return None;
        }
        state.workflow_waiters -= 1;
        self.waiting = false;
        state.workflow = true;
        WORKFLOW_ACTIVE.store(true, Ordering::Release);
        Some(WorkflowLease(self.gate.clone()))
    }
}
impl Drop for WorkflowRequest {
    fn drop(&mut self) {
        if self.waiting {
            self.gate.0.lock().workflow_waiters -= 1;
        }
    }
}

pub(crate) struct WorkflowLease(std::sync::Arc<OutputGate>);
impl Drop for WorkflowLease {
    fn drop(&mut self) {
        self.0 .0.lock().workflow = false;
        WORKFLOW_ACTIVE.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_request_drains_automatic_holds_and_restores_output_on_cancel() {
        let gate = std::sync::Arc::new(OutputGate::default());
        assert!(gate.auto_down(65, || Ok(())).unwrap());
        let mut request = gate.request_workflow();
        assert!(gate.automatic_paused());
        assert!(request.try_begin().is_none());
        assert!(!gate
            .auto_down(66, || panic!("a new auto hold starves the workflow"))
            .unwrap());
        assert!(gate.reserve_automatic_chord(&[67], None).is_none());
        gate.auto_up(65, || Ok(())).unwrap();
        let lease = request.try_begin().expect("existing down has drained");
        drop(request);
        assert!(gate.automatic_paused());
        drop(lease);
        assert!(!gate.automatic_paused());
        let request = gate.request_workflow();
        drop(request);
        assert!(gate.auto_down(66, || Ok(())).unwrap());
        gate.auto_up(66, || Ok(())).unwrap();
    }

    #[test]
    fn waiting_workflow_preserves_manual_output_until_physical_release() {
        let gate = std::sync::Arc::new(OutputGate::default());
        gate.manual(65, true);
        let mut request = gate.request_workflow();
        assert!(request.try_begin().is_none());
        assert!(gate.repeat(65, || Ok(true)).unwrap());
        assert!(gate.reserve_chord(&[66], true));
        gate.free_chord(&[66]);
        gate.manual(65, false);
        assert!(request.try_begin().is_some());
    }

    #[test]
    fn a_shared_sustained_hold_releases_only_after_the_last_auto_user() {
        let gate = OutputGate::default();
        let s = u16::from(b'S');
        for owner_first in [false, true] {
            assert!(gate.sustained_down(s, || Ok(())).unwrap());
            assert!(gate.auto_down(s, || panic!("S is already down")).unwrap());
            let mut released = 0;
            let mut up = || {
                released += 1;
                Ok(())
            };
            if owner_first {
                gate.sustained_up(s, &mut up).unwrap();
                assert!(!gate.auto_down(s, || panic!("a tap is finishing")).unwrap());
                gate.auto_up(s, &mut up).unwrap();
            } else {
                gate.auto_up(s, &mut up).unwrap();
                gate.sustained_up(s, &mut up).unwrap();
            }
            assert_eq!(released, 1);
            assert!(gate.reserve_chord(&[s], true));
            gate.free_chord(&[s]);
        }
    }

    #[test]
    fn physical_hold_takes_over_after_pending_auto_release() {
        let gate = OutputGate::default();
        let s = 83;
        assert!(gate.auto_down(s, || Ok(())).unwrap());
        gate.manual(s, true);
        assert!(!gate.repeat(s, || panic!("overlap")).unwrap());
        gate.auto_up(s, || Ok(())).unwrap();
        assert!(gate.repeat(s, || Ok(true)).unwrap());
        assert!(gate.repeat(s, || Ok(true)).unwrap());
        assert!(gate.auto_down(65, || Ok(())).unwrap());
        gate.auto_up(s, || panic!("spurious release of physically held S"))
            .unwrap();
        assert!(!gate
            .auto_down(s, || panic!("auto overlaps manual hold"))
            .unwrap());
        gate.manual(s, false);
        assert!(gate.auto_down(s, || Ok(())).unwrap());
    }

    #[test]
    fn overlapping_manual_combinations_keep_shared_keys_reserved_for_manual_input() {
        let gate = OutputGate::default();
        gate.manual_combo_intent(&[65, 68], 83, true);
        gate.manual_combo_intent(&[68, 71], 88, true);

        assert!(!gate.auto_down(65, || panic!("manual A is queued")).unwrap());
        assert!(!gate.reserve_chord(&[83, 90], false));
        assert!(gate.reserve_chord(&[65, 68, 83], true));
        assert!(!gate.reserve_chord(&[68, 71, 88], true));
        gate.free_chord(&[65, 68, 83]);

        gate.manual_combo_intent(&[65, 68], 83, false);
        assert!(gate.auto_down(65, || Ok(())).unwrap());
        assert!(!gate.auto_down(68, || panic!("shared D is queued")).unwrap());
        assert!(gate.has_manual_input(&[68, 90]));
        gate.manual_combo_intent(&[68, 71], 88, false);
        assert!(!gate.has_manual_input(&[68, 90]));
        assert!(gate.reserve_chord(&[68, 90], false));
    }

    #[test]
    fn release_error_does_not_leave_a_key_reserved_on_a_new_binding() {
        let gate = OutputGate::default();
        assert!(gate.auto_down(65, || Ok(())).unwrap());
        let mut attempts = 0;
        assert!(gate
            .auto_up(65, || {
                attempts += 1;
                anyhow::bail!("old window closed")
            })
            .is_err());
        assert_eq!(attempts, 2);
        assert!(gate.auto_down(65, || Ok(())).unwrap());
    }
}
