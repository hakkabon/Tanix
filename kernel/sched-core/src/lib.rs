//! Pure, host-testable scheduling policy for the Tanix kernel.
//!
//! The kernel's scheduler owns the task table, task states, register
//! contexts and the global `SCHED_LOCK`; this crate owns only *selection*:
//! highest priority first, round-robin among equal priorities, per-CPU
//! affinity, and the per-CPU idle fallback.  Keeping the policy here lets
//! `cargo test -p tanix-sched-core` exercise it on the host — including a
//! randomized state-machine simulation that asserts the scheduler
//! invariants on every transition — while the kernel calls the exact same
//! functions in `pick_next` / `pick_next_rr`.
//!
//! The functions take a `view` closure instead of a task type so the
//! kernel's `Task` table is inspected in place (no copy, no allocation).
#![cfg_attr(not(test), no_std)]

/// A task as the selection policy sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// Only `Ready` tasks are runnable.  `Running` is owned by a core;
    /// `Blocked` and `Zombie` tasks must never be selected.
    pub ready: bool,
    /// Lower numeric value = higher priority.
    pub priority: u8,
    /// `Some(cpu)` restricts the task to that core.  The per-CPU idle
    /// tasks always carry their own CPU here.
    pub affinity: Option<usize>,
}

/// Scheduler slot that serves as `cpu`'s idle fallback.
///
/// CPU 0 uses slot 0 (the kernel boot context); CPU `n > 0` uses
/// `idle_base + n - 1` (a dedicated idle task slot).  Both are excluded
/// from the normal task range by the kernel's spawn paths, and slot 0 is
/// never scanned by the pick functions (they start at slot 1).
#[inline]
pub const fn idle_slot(idle_base: usize, cpu: usize) -> usize {
    if cpu == 0 {
        0
    } else {
        idle_base + cpu - 1
    }
}

/// Forward distance from `cur` to `idx`, in `0..n`.
///
/// The current slot has distance `n - 1`, i.e. it sorts *last* among
/// equal-priority candidates, so a ready current task does not pin the
/// CPU: the next equal-priority task in slot order wins instead.  This is
/// what makes tick rotation fair.
#[inline]
fn forward(n: usize, cur: usize, idx: usize) -> usize {
    (idx + n - cur - 1) % n
}

/// Pick the best **Ready** task for `cpu`, excluding nothing.
///
/// * highest priority (lowest `priority` value) wins;
/// * equal priorities rotate: the smallest forward distance from `cur`
///   wins, so `cur` itself is picked last;
/// * tasks affine to another CPU are skipped;
/// * when no task is runnable, `idle` (this CPU's idle slot) is returned.
///
/// `n` must be greater than `idle`; `cur` is reduced modulo `n`.
pub fn pick_next<F>(n: usize, cpu: usize, cur: usize, idle: usize, view: F) -> usize
where
    F: Fn(usize) -> Option<Candidate>,
{
    if n == 0 {
        return idle;
    }
    debug_assert!(idle < n, "idle slot {idle} outside {n} slots");
    let cur = cur % n;
    let mut best: Option<(u8, usize, usize)> = None; // (priority, forward, slot)

    for idx in 1..n {
        let Some(c) = view(idx) else { continue };
        if let Some(aff) = c.affinity {
            if aff != cpu {
                continue;
            }
        }
        if !c.ready {
            continue;
        }
        let fwd = forward(n, cur, idx);
        match best {
            None => best = Some((c.priority, fwd, idx)),
            Some((bp, bf, _)) => {
                if c.priority < bp || (c.priority == bp && fwd < bf) {
                    best = Some((c.priority, fwd, idx));
                }
            }
        }
    }

    best.map(|(_, _, idx)| idx).unwrap_or(idle)
}

/// Round-robin pick for `cpu`: the Ready slot with the smallest forward
/// distance from `cur`, ignoring priorities and skipping `exclude` (the
/// task whose quantum just expired).  Falls back to `idle`.
///
/// This is what the timer tick uses, so every ready task — including
/// lower-priority ones — gets a time slice while a busy high-priority
/// task stays ready.
pub fn pick_next_rr<F>(
    n: usize,
    cpu: usize,
    cur: usize,
    exclude: usize,
    idle: usize,
    view: F,
) -> usize
where
    F: Fn(usize) -> Option<Candidate>,
{
    if n == 0 {
        return idle;
    }
    debug_assert!(idle < n, "idle slot {idle} outside {n} slots");
    let cur = cur % n;
    let mut best: Option<(usize, usize)> = None; // (forward, slot)

    for idx in 1..n {
        if idx == exclude {
            continue;
        }
        let Some(c) = view(idx) else { continue };
        if let Some(aff) = c.affinity {
            if aff != cpu {
                continue;
            }
        }
        if !c.ready {
            continue;
        }
        let fwd = forward(n, cur, idx);
        match best {
            None => best = Some((fwd, idx)),
            Some((bf, _)) => {
                if fwd < bf {
                    best = Some((fwd, idx));
                }
            }
        }
    }

    best.map(|(_, idx)| idx).unwrap_or(idle)
}

#[cfg(test)]
mod tests;
