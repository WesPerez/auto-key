use crate::output_gate::OutputGate;
use anyhow::Result;
use std::sync::Arc;

/// Own required keys before emitting the first down. An optional member is
/// only claimed when its turn arrives. Successful downs unwind in order.
pub(crate) struct Chord {
    gate: Arc<OutputGate>,
    members: Vec<(u16, bool)>,
    position: usize,
    pressed: Vec<u16>,
    reserved: Vec<u16>,
    borrowed: Vec<u16>,
    active: bool,
}

impl Chord {
    #[cfg(test)]
    pub fn try_start(gate: Arc<OutputGate>, prefix: &[u16], main: u16) -> Option<Self> {
        Self::try_start_automatic(gate, prefix, Some(main), |_| false)
    }

    pub fn try_start_automatic(
        gate: Arc<OutputGate>,
        prefix: &[u16],
        main: Option<u16>,
        optional: impl Fn(u16) -> bool,
    ) -> Option<Self> {
        let members = prefix
            .iter()
            .map(|&vk| (vk, optional(vk)))
            .chain(main.map(|vk| (vk, false)))
            .collect();
        Self::try_reserve(gate, members, false, main)
    }

    pub fn try_start_manual(
        gate: Arc<OutputGate>,
        prefix: &[u16],
        main: u16,
        optional: impl Fn(u16) -> bool,
    ) -> Option<Self> {
        let members = prefix
            .iter()
            .copied()
            .chain([main])
            .map(|vk| (vk, optional(vk)))
            .collect();
        Self::try_reserve(gate, members, true, Some(main))
    }

    fn try_reserve(
        gate: Arc<OutputGate>,
        members: Vec<(u16, bool)>,
        manual: bool,
        main: Option<u16>,
    ) -> Option<Self> {
        let mut seen = [false; 256];
        if members.iter().any(|&(vk, _)| {
            !(1..=254).contains(&vk) || std::mem::replace(&mut seen[usize::from(vk)], true)
        }) {
            return None;
        }
        let mut reserved: Vec<_> = members
            .iter()
            .filter_map(|&(vk, optional)| (!optional).then_some(vk))
            .collect();
        let borrowed = if manual {
            if !gate.reserve_chord(&reserved, true) {
                return None;
            }
            Vec::new()
        } else {
            gate.reserve_automatic_chord(&reserved, main)?
        };
        reserved.retain(|vk| !borrowed.contains(vk));
        Some(Self {
            gate,
            members,
            position: 0,
            pressed: Vec::new(),
            reserved,
            borrowed,
            active: true,
        })
    }

    pub fn overlaps_manual_input(&self) -> bool {
        self.gate.has_manual_input(&self.reserved)
            || (!self.borrowed.is_empty() && self.gate.has_manual_input(&self.borrowed))
    }

    pub(crate) fn next_is_borrowed(&self) -> bool {
        self.members
            .get(self.position)
            .is_some_and(|(vk, _)| self.borrowed.contains(vk))
    }

    #[cfg(test)]
    pub fn advance(&mut self, send: impl FnOnce(u16) -> Result<()>) -> Result<bool> {
        self.advance_if(|vk| {
            send(vk)?;
            Ok(true)
        })
    }

    pub fn advance_if(&mut self, send: impl FnOnce(u16) -> Result<bool>) -> Result<bool> {
        if let Some(&(vk, optional)) = self.members.get(self.position) {
            anyhow::ensure!(self.active, "组合按键已释放");
            self.position += 1;
            if optional {
                self.pulse(vk, send)?;
            } else if self.borrowed.contains(&vk) || send(vk)? {
                self.pressed.push(vk);
            }
        }
        Ok(self.complete())
    }

    pub fn pulse(&mut self, vk: u16, send: impl FnOnce(u16) -> Result<bool>) -> Result<bool> {
        if !self.gate.reserve_chord(&[vk], false) {
            return Ok(false);
        }
        self.reserved.push(vk);
        match send(vk) {
            Ok(true) => {
                self.pressed.push(vk);
                Ok(true)
            }
            result => {
                self.reserved.pop();
                self.gate.free_chord(&[vk]);
                result
            }
        }
    }

    pub fn release_pulses(
        &mut self,
        is_pulse: impl Fn(u16) -> bool,
        mut send: impl FnMut(u16) -> Result<()>,
    ) -> Result<()> {
        let mut failure = None;
        for index in (0..self.pressed.len()).rev() {
            let vk = self.pressed[index];
            if is_pulse(vk) {
                if let Err(error) = send(vk).or_else(|_| send(vk)) {
                    failure.get_or_insert(error);
                }
                self.pressed.remove(index);
                self.reserved.retain(|&key| key != vk);
                self.gate.free_chord(&[vk]);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    pub fn complete(&self) -> bool {
        self.position == self.members.len()
    }

    pub fn release(&mut self, mut send: impl FnMut(u16) -> Result<()>) -> Result<()> {
        let mut failure = None;
        while let Some(vk) = self.pressed.pop() {
            let result = if let Some(index) = self.borrowed.iter().position(|&key| key == vk) {
                self.borrowed.swap_remove(index);
                self.gate.auto_up(vk, || send(vk))
            } else {
                send(vk).or_else(|_| send(vk))
            };
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        // A stop between members can leave a reserved borrow unvisited.
        while let Some(vk) = self.borrowed.pop() {
            if let Err(error) = self.gate.auto_up(vk, || send(vk)) {
                failure.get_or_insert(error);
            }
        }
        self.free();
        failure.map_or(Ok(()), Err)
    }

    fn free(&mut self) {
        if std::mem::take(&mut self.active) {
            self.gate.free_chord(&self.reserved);
        }
    }
}

impl Drop for Chord {
    fn drop(&mut self) {
        self.free();
    }
}
