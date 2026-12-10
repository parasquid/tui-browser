use deno_core::{OpDecl, OpState, op2};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const MAX_ACTIVE_TIMERS: usize = 256;
const MAX_TIMER_DELAY_MS: u64 = 60 * 60 * 1000;
const MIN_INTERVAL_MS: u64 = 10;

#[derive(Debug, Clone)]
pub(crate) struct ScheduledTimer {
    pub(crate) id: i32,
    pub(crate) due: Instant,
    pub(crate) interval: Option<Duration>,
}

/// Bounded per-page timer scheduler backing `setTimeout` and `setInterval`.
#[derive(Default)]
pub(crate) struct TimerQueue {
    next_id: i32,
    timers: BTreeMap<i32, ScheduledTimer>,
}

impl TimerQueue {
    pub(crate) fn schedule(&mut self, delay_ms: u64, repeat: bool) -> i32 {
        if self.timers.len() >= MAX_ACTIVE_TIMERS {
            return -1;
        }
        let Some(id) = self.next_id.checked_add(1) else {
            return -1;
        };
        self.next_id = id;
        let clamped_ms = delay_ms.min(MAX_TIMER_DELAY_MS);
        let delay = Duration::from_millis(if repeat {
            clamped_ms.max(MIN_INTERVAL_MS)
        } else {
            clamped_ms
        });
        let now = Instant::now();
        self.timers.insert(
            id,
            ScheduledTimer {
                id,
                due: now + delay,
                interval: repeat.then_some(delay),
            },
        );
        id
    }

    pub(crate) fn clear(&mut self, id: i32) {
        self.timers.remove(&id);
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.timers.values().map(|timer| timer.due).min()
    }

    /// Collects IDs of all timers due at or before `now`, rescheduling intervals and removing one-shots.
    pub(crate) fn take_due(&mut self, now: Instant) -> Vec<(i32, bool)> {
        let due_ids: Vec<i32> = self
            .timers
            .values()
            .filter(|timer| timer.due <= now)
            .map(|timer| timer.id)
            .collect();
        let mut fired = Vec::with_capacity(due_ids.len());
        for id in due_ids {
            if let Some(timer) = self.timers.get_mut(&id) {
                if let Some(interval) = timer.interval {
                    timer.due = now + interval;
                    fired.push((id, true));
                } else {
                    self.timers.remove(&id);
                    fired.push((id, false));
                }
            }
        }
        fired
    }
}

#[op2(fast)]
#[smi]
fn op_page_timer_schedule(state: &mut OpState, #[smi] delay_ms: i32, repeat: bool) -> i32 {
    let delay = u64::try_from(delay_ms.max(0)).unwrap_or(0);
    state.borrow_mut::<TimerQueue>().schedule(delay, repeat)
}

#[op2(fast)]
fn op_page_timer_clear(state: &mut OpState, #[smi] timer_id: i32) {
    state.borrow_mut::<TimerQueue>().clear(timer_id);
}

pub(crate) const TIMER_OPS: &[OpDecl] = &[op_page_timer_schedule(), op_page_timer_clear()];
