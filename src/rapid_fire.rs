use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

// Only the checked rapid-fire keys of the currently bound profile are observed. The hook
// supplies physical edges; our window messages and injected input cannot arm it.
const WATCH: u32 = 1;
const DOWN: u32 = 2;
const CONFIRMED: u32 = 4;
const BLOCKED: u32 = 8;
const GENERATION: u32 = 16;
const MISSING_RELEASE_GRACE: Duration = Duration::from_millis(64);
static KEYS: [AtomicU32; 256] = [const { AtomicU32::new(0) }; 256];

// All edges for one key alternate. Store the direction at the head and a
// count instead of blocking the input hook on a lock or an allocation.
const COMBO_COUNT: u64 = 0xff;
const COMBO_HEAD_DOWN: u64 = 1 << 8;
const COMBO_HELD: u64 = 1 << 9;
const COMBO_ARMED: u64 = 1 << 10;
const COMBO_BLOCKED: u64 = 1 << 11;
const COMBO_EPOCH: u64 = 1 << 32;
const COMBO_EPOCH_MASK: u64 = !(COMBO_EPOCH - 1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComboEdge {
    Down,
    Up,
}

struct ComboMailbox {
    hwnd: AtomicIsize,
    revision: AtomicU64,
    master_epoch: AtomicU64,
    state: AtomicU64,
    last_down_time: AtomicU32,
}

impl ComboMailbox {
    const fn new() -> Self {
        Self {
            hwnd: AtomicIsize::new(0),
            revision: AtomicU64::new(0),
            master_epoch: AtomicU64::new(0),
            state: AtomicU64::new(0),
            last_down_time: AtomicU32::new(0),
        }
    }

    // The resident worker is the only publisher and consumer of a watch for
    // a particular key. An epoch distinguishes old releases from new ones.
    fn arm(&self, hwnd: isize, revision: u64, master_epoch: u64) -> u64 {
        let previous = self
            .state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                let epoch = (state & COMBO_EPOCH_MASK).wrapping_add(COMBO_EPOCH);
                let blocked = state & (COMBO_HELD | COMBO_BLOCKED) != 0;
                Some(epoch | if blocked { COMBO_BLOCKED } else { 0 })
            })
            .unwrap();
        let epoch = (previous & COMBO_EPOCH_MASK).wrapping_add(COMBO_EPOCH);
        self.hwnd.store(hwnd, Ordering::Relaxed);
        self.revision.store(revision, Ordering::Relaxed);
        self.master_epoch.store(master_epoch, Ordering::Relaxed);
        // Preserve a release observed while the new watch was being published.
        self.state.fetch_or(COMBO_ARMED, Ordering::Release);
        epoch
    }

    fn disarm(&self, epoch: u64) {
        let _ = self
            .state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state & COMBO_EPOCH_MASK == epoch).then_some(
                    epoch
                        | if state & (COMBO_HELD | COMBO_BLOCKED) != 0 {
                            COMBO_BLOCKED
                        } else {
                            0
                        },
                )
            });
    }

    fn observe_release(&self) {
        self.state.fetch_and(!COMBO_BLOCKED, Ordering::AcqRel);
    }

    fn capture_down(
        &self,
        foreground: impl FnOnce() -> isize,
        unmodified: impl FnOnce() -> bool,
        authority: impl Fn() -> Option<(u64, u64)>,
    ) -> Option<u64> {
        let is_current = || {
            authority().is_some_and(|(revision, master_epoch)| {
                revision == self.revision.load(Ordering::Acquire)
                    && master_epoch == self.master_epoch.load(Ordering::Relaxed)
            })
        };
        let state = self.state.load(Ordering::Acquire);
        if state & (COMBO_ARMED | COMBO_HELD | COMBO_BLOCKED) != COMBO_ARMED || !is_current() {
            return None;
        }
        let epoch = state & COMBO_EPOCH_MASK;
        let hwnd = self.hwnd.load(Ordering::Relaxed);
        if hwnd == 0 || foreground() != hwnd || !unmodified() {
            return None;
        }
        self.state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                if state & COMBO_EPOCH_MASK != epoch
                    || state & (COMBO_ARMED | COMBO_HELD | COMBO_BLOCKED) != COMBO_ARMED
                    || state & COMBO_COUNT >= COMBO_COUNT - 1
                    || !is_current()
                {
                    return None;
                }
                // Leave a slot for the matching Up. If full, let this entire
                // physical cycle pass through normally instead of losing a tap.
                let mut next = (state + 1) | COMBO_HELD;
                if state & COMBO_COUNT == 0 {
                    next |= COMBO_HEAD_DOWN;
                }
                Some(next)
            })
            .ok()?;
        Some(epoch)
    }

    fn capture_up(&self, epoch: u64) -> bool {
        self.state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                if state & (COMBO_EPOCH_MASK | COMBO_ARMED | COMBO_HELD)
                    != epoch | COMBO_ARMED | COMBO_HELD
                {
                    return None;
                }
                let mut next = (state + 1) & !COMBO_HELD;
                if state & COMBO_COUNT == 0 {
                    next &= !COMBO_HEAD_DOWN;
                }
                Some(next)
            })
            .is_ok()
    }

    fn pop(&self, epoch: u64) -> Option<ComboEdge> {
        let state = self
            .state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state & COMBO_EPOCH_MASK == epoch && state & COMBO_COUNT != 0)
                    .then(|| (state - 1) ^ COMBO_HEAD_DOWN)
            })
            .ok()?;
        Some(if state & COMBO_HEAD_DOWN != 0 {
            ComboEdge::Down
        } else {
            ComboEdge::Up
        })
    }
}

static COMBOS: [ComboMailbox; 256] = [const { ComboMailbox::new() }; 256];

pub struct ComboWatch {
    mailbox: &'static ComboMailbox,
    epoch: u64,
}

impl ComboWatch {
    pub fn start(vk: u16, hwnd: isize, revision: u64, master_epoch: u64) -> Self {
        let mailbox = &COMBOS[usize::from(vk)];
        Self {
            mailbox,
            epoch: mailbox.arm(hwnd, revision, master_epoch),
        }
    }

    pub fn refresh_revision(&self, revision: u64) {
        self.mailbox.revision.store(revision, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn press_in_test_window(&self, hwnd: isize) {
        let revision = self.mailbox.revision.load(Ordering::Acquire);
        let master = self.mailbox.master_epoch.load(Ordering::Acquire);
        assert_eq!(
            self.mailbox
                .capture_down(|| hwnd, || true, || Some((revision, master))),
            Some(self.epoch)
        );
    }

    #[cfg(test)]
    pub(crate) fn release_in_test_window(&self) {
        assert!(self.mailbox.capture_up(self.epoch));
    }

    pub fn pop(&self) -> Option<ComboEdge> {
        self.mailbox.pop(self.epoch)
    }

    pub fn has_edges(&self) -> bool {
        let state = self.mailbox.state.load(Ordering::Acquire);
        state & COMBO_EPOCH_MASK == self.epoch && state & COMBO_COUNT != 0
    }

    pub fn cancel_capture(&mut self) {
        self.epoch = self.mailbox.arm(
            self.mailbox.hwnd.load(Ordering::Acquire),
            self.mailbox.revision.load(Ordering::Acquire),
            self.mailbox.master_epoch.load(Ordering::Acquire),
        );
    }
}

impl Drop for ComboWatch {
    fn drop(&mut self) {
        self.mailbox.disarm(self.epoch);
    }
}

pub fn capture_combo_down(
    vk: u16,
    foreground: impl FnOnce() -> isize,
    unmodified: impl FnOnce() -> bool,
) -> Option<u64> {
    let epoch = COMBOS
        .get(usize::from(vk))?
        .capture_down(foreground, unmodified, || {
            let (enabled, epoch) = crate::resident::master_state();
            enabled.then(|| (crate::resident::settings_revision(), epoch))
        })?;
    crate::resident::wake();
    Some(epoch)
}

pub fn capture_combo_up(vk: u16, epoch: u64) {
    if COMBOS[usize::from(vk)].capture_up(epoch) {
        crate::resident::wake();
    }
}

pub fn observe_combo_release(vk: u16) {
    if let Some(mailbox) = COMBOS.get(usize::from(vk)) {
        mailbox.observe_release();
    }
}

pub fn combo_capture_current(vk: u16, epoch: u64) -> bool {
    let mailbox = &COMBOS[usize::from(vk)];
    let (enabled, master) = crate::resident::master_state();
    enabled
        && mailbox.state.load(Ordering::Acquire) & (COMBO_EPOCH_MASK | COMBO_ARMED | COMBO_HELD)
            == epoch | COMBO_ARMED | COMBO_HELD
        && mailbox.revision.load(Ordering::Acquire) == crate::resident::settings_revision()
        && mailbox.master_epoch.load(Ordering::Acquire) == master
}

pub fn stamp_combo_down(vk: u16, time: u32) {
    COMBOS[usize::from(vk)]
        .last_down_time
        .store(time, Ordering::Release);
}

// Raw Input is an independent release observation. It never starts a combo.
// Ignore an old queued release from before a later hook Down/repeat.
pub fn raw_combo_up(vk: u16, time: u32) {
    let Some(mailbox) = COMBOS.get(usize::from(vk)) else {
        return;
    };
    let state = mailbox.state.load(Ordering::Acquire);
    let epoch = state & COMBO_EPOCH_MASK;
    let elapsed = time.wrapping_sub(mailbox.last_down_time.load(Ordering::Acquire)) as i32;
    if elapsed > 0 {
        if combo_capture_current(vk, epoch) {
            capture_combo_up(vk, epoch);
        }
        observe_combo_release(vk);
    }
}

fn edge(state: &AtomicU32, down: bool, previously_down: impl FnOnce() -> bool) -> bool {
    let old = state.load(Ordering::Acquire);
    if old & BLOCKED != 0 {
        if !down {
            let _ =
                state.compare_exchange(old, old & !BLOCKED, Ordering::AcqRel, Ordering::Acquire);
            return false;
        }
        // WH_KEYBOARD_LL runs before Windows applies this event. A down after
        // the async state returned to up is a fresh press, even if we missed
        // the release that should have unblocked the key.
        if previously_down() {
            return false;
        }
    }
    if old & WATCH != 0 && (old & DOWN != 0) != down {
        // The hook is the only edge writer. Don't restore a watch that was
        // disabled by the scheduler while we were processing its event.
        let next = if down {
            (old & !(CONFIRMED | BLOCKED)).wrapping_add(GENERATION) | DOWN
        } else {
            old & !(DOWN | CONFIRMED)
        };
        return state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                let mutable_flags = CONFIRMED | BLOCKED;
                (current & !mutable_flags == old & !mutable_flags).then_some(next)
            })
            .is_ok();
    }
    false
}

pub fn observe(vk: u16, down: bool) {
    if let Some(state) = KEYS.get(usize::from(vk)) {
        if edge(state, down, || os_down(vk)) {
            crate::resident::wake();
        }
    }
}

pub fn injected_down(vk: u16) {
    if let Some(state) = KEYS.get(usize::from(vk)) {
        // The low-level hook runs before the incoming event changes the OS
        // state. Never let an injected down inherit a missed physical up.
        let old = state.load(Ordering::Acquire);
        if old & DOWN != 0
            && !os_down(vk)
            && state
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                    (current & !CONFIRMED == old & !CONFIRMED).then_some(old & !(DOWN | CONFIRMED))
                })
                .is_ok()
        {
            crate::resident::wake();
        }
    }
}

pub type Watch = KeyWatch<'static>;

pub struct KeyWatch<'a> {
    vk: u16,
    state: &'a AtomicU32,
    probe: PressProbe,
}

impl KeyWatch<'static> {
    pub fn start(vk: u16) -> Self {
        Self::start_with(vk, &KEYS[usize::from(vk)], || os_down(vk))
    }
}

impl<'a> KeyWatch<'a> {
    fn start_with(vk: u16, state: &'a AtomicU32, os_down: impl FnOnce() -> bool) -> Self {
        start_watch(state, os_down);
        Self {
            vk,
            state,
            probe: PressProbe::default(),
        }
    }

    pub fn pending(&self) -> bool {
        self.state.load(Ordering::Acquire) & DOWN != 0
    }

    pub fn press(&self) -> Option<u32> {
        self.probe
            .sample(self.state, Instant::now(), || os_down(self.vk))
    }

    #[cfg(test)]
    pub(crate) fn press_simulated(&self, now: Instant, is_down: bool) -> Option<u32> {
        self.probe.sample(self.state, now, || is_down)
    }
}

#[cfg(test)]
pub(crate) struct SimulatedKeys([AtomicU32; 256]);

#[cfg(test)]
impl Default for SimulatedKeys {
    fn default() -> Self {
        Self([const { AtomicU32::new(0) }; 256])
    }
}

#[cfg(test)]
impl SimulatedKeys {
    pub(crate) fn watch(&self, vk: u16, already_held: bool) -> KeyWatch<'_> {
        KeyWatch::start_with(vk, &self.0[usize::from(vk)], || already_held)
    }

    pub(crate) fn observe(&self, vk: u16, down: bool, previously_down: bool) {
        edge(&self.0[usize::from(vk)], down, || previously_down);
    }
}

fn start_watch(state: &AtomicU32, os_down: impl FnOnce() -> bool) {
    // Publish the watch before querying Windows, so a real press during setup
    // can arm it. A key held across rebind/profile switch stays blocked until
    // release or a subsequent down whose pre-event async state was up.
    let old = state.load(Ordering::Acquire);
    let blocked =
        (old & !(WATCH | DOWN | CONFIRMED | BLOCKED)).wrapping_add(GENERATION) | WATCH | BLOCKED;
    state.store(blocked, Ordering::Release);
    if !os_down() {
        let _ = state.compare_exchange(
            blocked,
            blocked & !BLOCKED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

impl Drop for KeyWatch<'_> {
    fn drop(&mut self) {
        // Advance the generation to invalidate an in-flight callback too.
        self.state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                Some((old & !(WATCH | DOWN | CONFIRMED | BLOCKED)).wrapping_add(GENERATION))
            })
            .ok();
    }
}

fn os_down(vk: u16) -> bool {
    unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
}

#[derive(Default)]
struct PressProbe {
    reported_up: Cell<Option<(u32, Instant)>>,
}

impl PressProbe {
    fn sample(
        &self,
        state: &AtomicU32,
        now: Instant,
        os_down: impl FnOnce() -> bool,
    ) -> Option<u32> {
        let old = state.load(Ordering::Acquire);
        if old & (WATCH | DOWN) != (WATCH | DOWN) {
            self.reported_up.set(None);
            return None;
        }
        if !os_down() {
            // An async zero is ambiguous, even after Windows confirmed down.
            // Pause output, but allow the same physical hold to recover after
            // a transient zero. A real key-up clears DOWN in the hook itself.
            let stale = match self.reported_up.get() {
                Some((observed, since)) if observed == old => {
                    now.saturating_duration_since(since) >= MISSING_RELEASE_GRACE
                }
                _ => {
                    self.reported_up.set(Some((old, now)));
                    false
                }
            };
            if stale {
                self.reported_up.set(None);
                let _ = state.compare_exchange(
                    old,
                    old & !(DOWN | CONFIRMED),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
            return None;
        }
        self.reported_up.set(None);
        let still_current = if old & CONFIRMED == 0 {
            state
                .compare_exchange(old, old | CONFIRMED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        } else {
            state.load(Ordering::Acquire) == old
        };
        still_current.then_some(old & !CONFIRMED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_taps_are_delivered_in_order_even_when_the_worker_wakes_after_release() {
        let mailbox = ComboMailbox::new();
        let epoch = mailbox.arm(42, 12, 2);
        let authority = || Some((12, 2));
        assert_eq!(mailbox.capture_down(|| 10, || true, authority), None);
        assert_eq!(mailbox.capture_down(|| 42, || false, authority), None);
        for _ in 0..2 {
            assert_eq!(mailbox.capture_down(|| 42, || true, authority), Some(epoch));
            assert_eq!(mailbox.capture_down(|| 42, || true, authority), None);
            assert!(mailbox.capture_up(epoch));
        }
        assert_eq!(mailbox.pop(epoch), Some(ComboEdge::Down));
        assert_eq!(mailbox.pop(epoch), Some(ComboEdge::Up));
        assert_eq!(mailbox.pop(epoch), Some(ComboEdge::Down));
        assert_eq!(mailbox.pop(epoch), Some(ComboEdge::Up));
        assert_eq!(mailbox.pop(epoch), None);
    }

    #[test]
    fn accepted_combo_down_always_has_room_for_up() {
        let mailbox = ComboMailbox::new();
        let epoch = mailbox.arm(42, 12, 2);
        let authority = || Some((12, 2));
        let tap_capacity = (COMBO_COUNT / 2) as usize;
        for _ in 0..tap_capacity {
            assert_eq!(mailbox.capture_down(|| 42, || true, authority), Some(epoch));
            assert!(mailbox.capture_up(epoch));
        }
        assert_eq!(mailbox.capture_down(|| 42, || true, authority), None);
        assert_eq!(mailbox.pop(epoch), Some(ComboEdge::Down));
        assert_eq!(mailbox.capture_down(|| 42, || true, authority), Some(epoch));
        assert!(mailbox.capture_up(epoch));
        assert_eq!(mailbox.pop(epoch), Some(ComboEdge::Up));
        assert_eq!(mailbox.pop(epoch), Some(ComboEdge::Down));
    }

    #[test]
    fn old_capture_release_cannot_change_a_rebound_watch() {
        let mailbox = ComboMailbox::new();
        let original = mailbox.arm(42, 12, 2);
        assert_eq!(
            mailbox.capture_down(|| 42, || true, || Some((12, 2))),
            Some(original)
        );
        mailbox.disarm(original);
        let rebound = mailbox.arm(43, 13, 2);
        let authority = || Some((13, 2));
        assert_ne!(original, rebound);
        assert_eq!(mailbox.pop(original), None);
        assert_eq!(mailbox.capture_down(|| 42, || true, authority), None);
        // Rebinding a still-held key must not capture an OS repeat.
        assert_eq!(mailbox.capture_down(|| 43, || true, authority), None);
        assert!(!mailbox.capture_up(original));
        mailbox.observe_release();
        assert_eq!(
            mailbox.capture_down(|| 43, || true, authority),
            Some(rebound)
        );
        assert!(!mailbox.capture_up(original));
        assert!(mailbox.capture_up(rebound));
        assert_eq!(mailbox.pop(rebound), Some(ComboEdge::Down));
        assert_eq!(mailbox.pop(rebound), Some(ComboEdge::Up));
        assert_eq!(mailbox.pop(rebound), None);
    }

    #[test]
    fn obsolete_combo_does_not_swallow_a_new_press() {
        let mailbox = ComboMailbox::new();
        let old = mailbox.arm(42, 12, 2);
        let current = Cell::new(Some((12, 2)));
        let capture = || mailbox.capture_down(|| 42, || true, || current.get());
        assert_eq!(capture(), Some(old));
        current.set(None);
        assert!(mailbox.capture_up(old));
        assert_eq!(capture(), None);
        current.set(Some((12, 4)));
        assert_eq!(capture(), None);
        current.set(Some((13, 2)));
        assert_eq!(capture(), None);
        mailbox.revision.store(13, Ordering::Release);
        assert_eq!(capture(), Some(old));
    }

    fn physical_edge(state: &AtomicU32, down: bool) {
        edge(state, down, || false);
    }

    #[test]
    fn only_watched_keys_arm_and_repress_gets_a_new_generation() {
        let state = AtomicU32::new(0);
        physical_edge(&state, true);
        assert_eq!(state.load(Ordering::Relaxed), 0);
        state.store(WATCH, Ordering::Relaxed);
        physical_edge(&state, true);
        let first = state.load(Ordering::Relaxed);
        assert_ne!(first & DOWN, 0);
        physical_edge(&state, true);
        assert_eq!(state.load(Ordering::Relaxed), first);
        physical_edge(&state, false);
        assert_eq!(state.load(Ordering::Relaxed) & DOWN, 0);
        physical_edge(&state, true);
        assert_ne!(state.load(Ordering::Relaxed), first);
    }

    #[test]
    fn a_missed_release_cannot_rearm_from_an_async_down_alone() {
        let state = AtomicU32::new(WATCH);
        let probe = PressProbe::default();
        let now = Instant::now();
        physical_edge(&state, true);
        assert_eq!(probe.sample(&state, now, || false), None);
        assert!(probe.sample(&state, now, || true).is_some());
        assert_eq!(probe.sample(&state, now, || false), None);
        let release_expires = now + MISSING_RELEASE_GRACE;
        assert_eq!(probe.sample(&state, release_expires, || false), None);
        assert_eq!(probe.sample(&state, release_expires, || true), None);
    }

    #[test]
    fn unconfirmed_down_expires_only_after_the_grace_period() {
        let state = AtomicU32::new(WATCH);
        let probe = PressProbe::default();
        let now = Instant::now();
        physical_edge(&state, true);
        assert_eq!(probe.sample(&state, now, || false), None);
        assert_eq!(
            probe.sample(&state, now + MISSING_RELEASE_GRACE / 2, || false),
            None
        );
        assert_ne!(state.load(Ordering::Relaxed) & DOWN, 0);
        assert_eq!(
            probe.sample(&state, now + MISSING_RELEASE_GRACE, || false),
            None
        );
        assert_eq!(state.load(Ordering::Relaxed) & DOWN, 0);
    }

    #[test]
    fn an_expiring_probe_cannot_clear_a_new_physical_press() {
        let state = AtomicU32::new(WATCH);
        let probe = PressProbe::default();
        let now = Instant::now();
        physical_edge(&state, true);
        assert_eq!(probe.sample(&state, now, || false), None);
        let later = now + MISSING_RELEASE_GRACE;
        assert_eq!(
            probe.sample(&state, later, || {
                physical_edge(&state, false);
                physical_edge(&state, true);
                false
            }),
            None
        );
        assert_eq!(probe.sample(&state, later, || false), None);
        assert_ne!(state.load(Ordering::Relaxed) & DOWN, 0);
        assert!(probe.sample(&state, later, || true).is_some());
    }

    #[test]
    fn ordinary_a_press_does_not_erase_a_held_s_through_one_async_zero() {
        const S: u16 = b'S' as u16;
        const A: u16 = b'A' as u16;
        let keys = SimulatedKeys::default();
        let watch = keys.watch(S, false);
        let start = Instant::now();
        keys.observe(S, true, false);
        let held = watch.press_simulated(start, true).unwrap();

        keys.observe(A, true, false);
        let a_pressed = start + Duration::from_millis(20);
        assert_eq!(watch.press_simulated(a_pressed, false), None);
        assert!(watch.pending());
        assert_eq!(
            watch.press_simulated(a_pressed + Duration::from_millis(16), true),
            Some(held)
        );

        keys.observe(A, false, true);
        assert_eq!(
            watch.press_simulated(start + Duration::from_millis(60), true),
            Some(held)
        );
        keys.observe(S, false, true);
        assert!(!watch.pending());
        // The physical edge stops repeat even if the async state is still down.
        assert_eq!(watch.press_simulated(start, true), None);
    }

    #[test]
    fn a_key_held_when_watching_starts_requires_a_fresh_press() {
        let state = AtomicU32::new(0);
        start_watch(&state, || true);
        assert!(!edge(&state, true, || true));
        assert_eq!(state.load(Ordering::Relaxed) & (BLOCKED | DOWN), BLOCKED);
        // No key-up was delivered; Windows was nonetheless back to up before
        // the new physical press.
        assert!(edge(&state, true, || false));
        assert_eq!(state.load(Ordering::Relaxed) & (BLOCKED | DOWN), DOWN);
    }

    #[test]
    fn initializing_watch_does_not_erase_a_press_that_arrives_during_setup() {
        let state = AtomicU32::new(0);
        start_watch(&state, || {
            assert!(edge(&state, true, || false));
            false
        });
        assert_eq!(state.load(Ordering::Relaxed) & (BLOCKED | DOWN), DOWN);
    }
}
