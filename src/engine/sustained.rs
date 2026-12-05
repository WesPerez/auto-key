use super::*;

const MINIMUM_HOLD: Duration = Duration::from_secs(1);

struct RepeatRow {
    row: usize,
    vk: u16,
    until: Option<Instant>,
}

pub(super) struct SustainedKeys<'a, T: PressTarget> {
    target: &'a T,
    rows: Vec<RepeatRow>,
    down: [bool; 255],
    due: [Option<Instant>; 255],
    gate: Option<Arc<OutputGate>>,
    epoch: Option<u64>,
}

impl<'a, T: PressTarget> SustainedKeys<'a, T> {
    pub(super) fn new(target: &'a T, keys: &[RunKey]) -> Self {
        Self {
            target,
            rows: keys
                .iter()
                .enumerate()
                .filter(|(_, key)| key.config.rapid_fire)
                .map(|(row, key)| RepeatRow {
                    row,
                    vk: key.config.vk_code,
                    until: None,
                })
                .collect(),
            down: [false; 255],
            due: [None; 255],
            gate: target.combo_gate(),
            epoch: None,
        }
    }

    pub(super) fn eligible(&self, row: usize) -> bool {
        self.rows.iter().any(|key| key.row == row)
    }

    pub(super) fn trigger(
        &mut self,
        row: usize,
        minimum: u32,
        now: Instant,
        interval: Duration,
    ) -> Result<bool> {
        let key = self
            .rows
            .iter_mut()
            .find(|key| key.row == row)
            .expect("only a configured repeat row can trigger a hold");
        let i = usize::from(key.vk);
        if self
            .gate
            .as_ref()
            .is_some_and(|gate| gate.has_manual_input(&[key.vk]))
        {
            return Ok(false);
        }
        if self.down[i] {
            if minimum > 0 && !self.target.sustained_renewal(key.vk, minimum)? {
                return Ok(false);
            }
        } else if !self.target.sustained_down(key.vk, minimum)? {
            return Ok(false);
        }
        self.down[i] = true;
        self.due[i].get_or_insert(now + interval);
        key.until = Some(now.max(Instant::now()) + MINIMUM_HOLD);
        Ok(true)
    }

    pub(super) fn tick(
        &mut self,
        now: Instant,
        (enabled, epoch): (bool, u64),
        interval: Duration,
        slots: &[Slot],
    ) -> std::result::Result<Option<Instant>, RunFailure> {
        let changed = self.epoch.replace(epoch).is_some_and(|old| old != epoch);
        let mut seen = [false; 255];
        let mut next: Option<Instant> = None;
        let mut clear = [false; 255];
        for key in &self.rows {
            let i = usize::from(key.vk);
            if seen[i] {
                continue;
            }
            seen[i] = true;
            let manual = self
                .gate
                .as_ref()
                .is_some_and(|g| g.has_manual_input(&[key.vk]));
            let owners = self
                .rows
                .iter()
                .filter(|r| r.vk == key.vk && r.until.is_some());
            let until = owners.clone().filter_map(|r| r.until).max();
            // An already-due row renews before its own expiry, including
            // exactly 1000 ms intervals.
            let renewing = owners.clone().any(|r| {
                let expiry = r.until.unwrap();
                matches!(slots[r.row].phase, Phase::Ready(due) if due <= now && due <= expiry)
                    || matches!(slots[r.row].phase, Phase::Cooldown(due) if due <= now && due <= expiry && slots.len() == 1)
                    || matches!(slots[r.row].phase, Phase::ChordPress { interval_start } if interval_start <= expiry)
            });
            let active =
                enabled && !changed && !manual && until.is_some_and(|at| at > now || renewing);
            let error = |error| RunFailure::Key {
                index: key.row,
                error,
            };
            if self.down[i] && !active {
                self.target.sustained_up(key.vk).map_err(error)?;
                self.down[i] = false;
                self.due[i] = None;
                clear[i] = true;
            }
            if !active || !self.down[i] {
                continue;
            }
            if self.due[i].is_some_and(|due| due <= now) {
                self.target.repeat_down(key.vk).map_err(error)?;
                self.due[i] = Some(now + interval);
            }
            let expiry = until.unwrap();
            let due = self.due[i].unwrap().min(if expiry <= now {
                now + MANUAL_RETRY_INTERVAL
            } else {
                expiry
            });
            let at = due.min(now + COMBO_SWITCH_CHECK_INTERVAL);
            next = Some(next.map_or(at, |old| old.min(at)));
        }
        for row in &mut self.rows {
            if !enabled || changed || clear[usize::from(row.vk)] {
                row.until = None;
            }
        }
        Ok(next)
    }

    pub(super) fn has_active_hold(&self) -> bool {
        self.down.iter().any(|down| *down)
    }
}

impl<T: PressTarget> Drop for SustainedKeys<'_, T> {
    fn drop(&mut self) {
        for (vk, down) in self.down.iter().enumerate() {
            if *down {
                if let Err(error) = self.target.sustained_up(vk as u16) {
                    crate::logging::log_error("auto_repeat_release", &error);
                }
            }
        }
    }
}
