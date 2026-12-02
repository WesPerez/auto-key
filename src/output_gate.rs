use anyhow::Result;
use parking_lot::Mutex;

struct State {
    automatic_down: [bool; 256],
    manual_hold: [bool; 256],
    manual_combo_intent: [u8; 256],
    chord_reserved: [bool; 256],
}

pub struct OutputGate(Mutex<State>);

impl Default for OutputGate {
    fn default() -> Self {
        Self(Mutex::new(State {
            automatic_down: [false; 256],
            manual_hold: [false; 256],
            manual_combo_intent: [0; 256],
            chord_reserved: [false; 256],
        }))
    }
}

impl OutputGate {
    pub(crate) fn reserve_chord(&self, members: &[u16], manual: bool) -> bool {
        let mut state = self.0.lock();
        if members.iter().copied().any(|vk| {
            let i = usize::from(vk);
            state.automatic_down[i]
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
        let mut state = self.0.lock();
        let i = usize::from(vk);
        if state.automatic_down[i]
            || state.manual_hold[i]
            || state.manual_combo_intent[i] != 0
            || state.chord_reserved[i]
        {
            return Ok(false);
        }
        send()?;
        state.automatic_down[i] = true;
        Ok(true)
    }

    pub fn auto_up(&self, vk: u16, mut send: impl FnMut() -> Result<()>) -> Result<()> {
        let mut state = self.0.lock();
        if !std::mem::take(&mut state.automatic_down[usize::from(vk)]) {
            return Ok(());
        }
        send().or_else(|_| send())
    }

    // A repeated keydown extends the user's physical hold. It never owns a key-up.
    pub fn repeat(&self, vk: u16, send: impl FnOnce() -> Result<bool>) -> Result<bool> {
        let state = self.0.lock();
        let i = usize::from(vk);
        if !state.manual_hold[i] || state.automatic_down[i] || state.chord_reserved[i] {
            return Ok(false);
        }
        send()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
