use super::*;

struct MainKey {
    row: usize,
    vk: u16,
    visited: bool,
    down: bool,
    due: Instant,
}

pub(super) struct SustainedKeys<'a, T>
where
    T: PressTarget,
{
    target: &'a T,
    keys: Vec<MainKey>,
    gate: Option<Arc<OutputGate>>,
    epoch: Option<u64>,
}

impl<'a, T: PressTarget> SustainedKeys<'a, T> {
    pub(super) fn new(target: &'a T, rows: &[RunKey]) -> Self {
        let mut use_count = [0usize; 256];
        for row in rows {
            for &vk in row
                .config
                .combo_prefix
                .iter()
                .chain(std::iter::once(&row.config.vk_code))
            {
                use_count[usize::from(vk)] += 1;
            }
        }
        let keys = rows
            .iter()
            .enumerate()
            .filter_map(|(row, key)| {
                let k = &key.config;
                // A shared key still needs distinct down/up pairs for its other rows.
                (k.rapid_fire
                    && use_count[usize::from(k.vk_code)] == 1
                    && k.combo_min_interval_ms
                        .get(&k.vk_code)
                        .copied()
                        .unwrap_or(0)
                        == 0)
                    .then(|| MainKey {
                        row,
                        vk: k.vk_code,
                        visited: false,
                        down: false,
                        due: Instant::now(),
                    })
            })
            .collect();
        Self {
            target,
            keys,
            gate: target.combo_gate(),
            epoch: None,
        }
    }

    pub(super) fn eligible(&self, row: usize) -> bool {
        self.keys.iter().any(|k| k.row == row)
    }

    pub(super) fn is_down(&self, row: usize) -> bool {
        self.keys.iter().any(|k| k.row == row && k.down)
    }

    pub(super) fn tick(
        &mut self,
        now: Instant,
        (enabled, epoch): (bool, u64),
        interval: Duration,
        slots: &[Slot],
        independent: bool,
        max_loops: i32,
    ) -> std::result::Result<Option<Instant>, RunFailure> {
        let changed = self.epoch.replace(epoch).is_some_and(|old| old != epoch);
        let mut next: Option<Instant> = None;
        for k in &mut self.keys {
            let slot = &slots[k.row];
            k.visited |= !matches!(slot.phase, Phase::Done);
            let active =
                enabled && k.visited && !(independent && reached_limit(max_loops, slot.completed));
            let error = |error| RunFailure::Key {
                index: k.row,
                error,
            };
            let manual = self
                .gate
                .as_ref()
                .is_some_and(|g| g.has_manual_input(&[k.vk]));
            if k.down && (!active || changed || manual) {
                self.target.up(k.vk).map_err(error)?;
                k.down = false;
                k.due = now;
            }
            if !active {
                continue;
            }
            if now >= k.due {
                if !manual {
                    if k.down {
                        self.target.repeat_down(k.vk).map_err(error)?;
                    } else {
                        k.down = self.target.auto_down(k.vk).map_err(error)?;
                    }
                }
                k.due = now
                    + if k.down {
                        interval
                    } else {
                        MANUAL_RETRY_INTERVAL
                    };
            }
            let at = k.due.min(now + COMBO_SWITCH_CHECK_INTERVAL);
            next = Some(next.map_or(at, |old| old.min(at)));
        }
        Ok(next)
    }
}

impl<T: PressTarget> Drop for SustainedKeys<'_, T> {
    fn drop(&mut self) {
        for k in &self.keys {
            if k.down {
                if let Err(error) = self.target.up(k.vk) {
                    crate::logging::log_error("auto_repeat_release", &error);
                }
            }
        }
    }
}
