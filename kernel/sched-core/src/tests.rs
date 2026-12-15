use super::*;

const SLOTS: usize = 32;
const IDLE_BASE: usize = 24;
const CPUS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum St {
    Ready,
    Running,
    Blocked,
    Zombie,
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    used: bool,
    state: St,
    priority: u8,
    affinity: Option<usize>,
}

impl Slot {
    const FREE: Slot = Slot {
        used: false,
        state: St::Blocked,
        priority: 255,
        affinity: None,
    };

    fn task(priority: u8, affinity: Option<usize>) -> Slot {
        Slot {
            used: true,
            state: St::Ready,
            priority,
            affinity,
        }
    }

    fn idle(cpu: usize) -> Slot {
        Slot {
            used: true,
            state: St::Running,
            priority: 255,
            affinity: Some(cpu),
        }
    }
}

/// Reference model of the kernel's scheduler state.  It mirrors the state
/// transitions around a pick (`Running` -> `Ready`, `Ready` -> `Running`,
/// a blocked current task stays `Blocked`, a zombie is switched away on the
/// next tick) and checks the global invariants after every operation.
struct Model {
    slots: [Slot; SLOTS],
    cur: [usize; CPUS],
}

impl Model {
    fn new() -> Self {
        let mut slots = [Slot::FREE; SLOTS];
        // Slot 0 is CPU 0's boot context; 24..26 are the secondary idle
        // tasks.  All start Running (parked), exactly like the kernel's
        // initial idle states.
        slots[0] = Slot::idle(0);
        for cpu in 1..CPUS {
            slots[idle_slot(IDLE_BASE, cpu)] = Slot::idle(cpu);
        }
        let mut cur = [0; CPUS];
        for (cpu, c) in cur.iter_mut().enumerate() {
            *c = idle_slot(IDLE_BASE, cpu);
        }
        Self { slots, cur }
    }

    fn add(&mut self, priority: u8, affinity: Option<usize>) -> usize {
        let idx = (1..IDLE_BASE)
            .find(|&i| !self.slots[i].used)
            .expect("no free normal task slot");
        self.slots[idx] = Slot::task(priority, affinity);
        idx
    }

    fn view(&self, idx: usize) -> Option<Candidate> {
        let s = self.slots[idx];
        s.used.then(|| Candidate {
            ready: s.state == St::Ready,
            priority: s.priority,
            affinity: s.affinity,
        })
    }

    fn pick(&self, cpu: usize) -> usize {
        pick_next(SLOTS, cpu, self.cur[cpu], idle_slot(IDLE_BASE, cpu), |i| {
            self.view(i)
        })
    }

    fn tick_pick(&self, cpu: usize) -> usize {
        pick_next_rr(
            SLOTS,
            cpu,
            self.cur[cpu],
            self.cur[cpu],
            idle_slot(IDLE_BASE, cpu),
            |i| self.view(i),
        )
    }

    fn switch(&mut self, cpu: usize, next: usize) {
        let from = self.cur[cpu];
        assert_ne!(from, next, "switch to the current slot");
        assert_eq!(
            self.slots[next].state,
            St::Ready,
            "picked slot {next} is not Ready"
        );
        if self.slots[from].state == St::Running {
            self.slots[from].state = St::Ready;
        }
        self.slots[next].state = St::Running;
        self.cur[cpu] = next;
    }

    fn run_pick(&mut self, cpu: usize, tick: bool) {
        let next = if tick {
            self.tick_pick(cpu)
        } else {
            self.pick(cpu)
        };
        if next != self.cur[cpu] {
            self.switch(cpu, next);
        }
    }

    /// Global invariants after an atomic scheduler operation.
    fn check(&self) {
        let mut current = [false; SLOTS];
        for cpu in 0..CPUS {
            let c = self.cur[cpu];
            assert!(c < SLOTS, "cpu {cpu} current slot {c} out of range");
            let s = self.slots[c];
            assert!(s.used, "cpu {cpu} current slot {c} is unused");
            // A killed task can be current until this CPU's next tick.
            assert!(
                matches!(s.state, St::Running | St::Zombie),
                "cpu {cpu} current slot {c} has state {:?}",
                s.state
            );
            if let Some(aff) = s.affinity {
                assert_eq!(aff, cpu, "slot {c} affinity violated on cpu {cpu}");
            }
            assert!(!current[c], "slot {c} is current on two CPUs");
            current[c] = true;
        }
        for (i, s) in self.slots.iter().enumerate() {
            if s.used && s.state == St::Running {
                assert!(current[i], "running slot {i} is not current on any CPU");
            }
        }
    }

    /// A pending zombie-current state (only legal between `kill` and the
    /// victim CPU's next scheduling entry) is cleared by a tick.
    fn reap_zombies(&mut self) {
        for cpu in 0..CPUS {
            if self.slots[self.cur[cpu]].state == St::Zombie {
                let next = self.pick(cpu);
                if next != self.cur[cpu] {
                    self.switch(cpu, next);
                }
            }
        }
    }

    fn random_slot(&self, rng: &mut u64, pred: impl Fn(&Slot) -> bool) -> Option<usize> {
        let mut candidates = [0usize; SLOTS];
        let mut n = 0;
        for (i, s) in self.slots.iter().enumerate().skip(1).take(IDLE_BASE - 1) {
            if pred(s) {
                candidates[n] = i;
                n += 1;
            }
        }
        if n == 0 {
            None
        } else {
            Some(candidates[(next_rand(rng) as usize) % n])
        }
    }

    fn random_step(&mut self, rng: &mut u64) {
        match next_rand(rng) % 10 {
            0..=2 => {
                if let Some(idx) = (1..IDLE_BASE).find(|&i| !self.slots[i].used) {
                    const PRIOS: [u8; 6] = [0, 32, 64, 128, 192, 255];
                    let prio = PRIOS[(next_rand(rng) as usize) % PRIOS.len()];
                    let affinity = match next_rand(rng) % 5 {
                        0 => None,
                        n => Some((n - 1) as usize),
                    };
                    self.slots[idx] = Slot::task(prio, affinity);
                }
            }
            3 => {
                if let Some(i) = self.random_slot(rng, |s| s.state == St::Ready) {
                    self.slots[i].state = St::Blocked;
                }
            }
            4 => {
                if let Some(i) = self.random_slot(rng, |s| s.state == St::Blocked) {
                    self.slots[i].state = St::Ready;
                }
            }
            5 => {
                if let Some(i) = self.random_slot(rng, |s| s.state != St::Zombie) {
                    self.slots[i].state = St::Zombie;
                }
            }
            6 => {
                // A running task blocks: it becomes Blocked and the CPU
                // hands over under the same lock.
                let cpu = (next_rand(rng) as usize) % CPUS;
                let cur = self.cur[cpu];
                if cur != 0 && cur < IDLE_BASE && self.slots[cur].state == St::Running {
                    self.slots[cur].state = St::Blocked;
                    self.run_pick(cpu, false);
                }
            }
            _ => {
                let cpu = (next_rand(rng) as usize) % CPUS;
                if self.slots[self.cur[cpu]].state == St::Zombie {
                    self.reap_zombies();
                } else {
                    self.run_pick(cpu, next_rand(rng) & 1 == 0);
                }
            }
        }
    }
}

fn next_rand(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

#[test]
fn idle_slot_mapping_is_per_cpu() {
    assert_eq!(idle_slot(IDLE_BASE, 0), 0);
    assert_eq!(idle_slot(IDLE_BASE, 1), 24);
    assert_eq!(idle_slot(IDLE_BASE, 2), 25);
    assert_eq!(idle_slot(IDLE_BASE, 3), 26);
}

#[test]
fn highest_priority_ready_task_wins() {
    let mut m = Model::new();
    let low = m.add(128, None);
    let high = m.add(32, None);
    let lower = m.add(200, None);

    assert_eq!(m.pick(0), high);
    m.slots[high].state = St::Blocked;
    assert_eq!(m.pick(0), low);
    m.slots[low].state = St::Zombie;
    assert_eq!(m.pick(0), lower);
    m.slots[lower].state = St::Blocked;
    assert_eq!(m.pick(0), 0);
}

#[test]
fn equal_priority_tasks_rotate_without_starvation() {
    let mut m = Model::new();
    let a = m.add(128, None);
    let b = m.add(128, None);
    let c = m.add(128, None);

    let mut seq = Vec::new();
    for _ in 0..6 {
        m.run_pick(0, true);
        seq.push(m.cur[0]);
        m.check();
    }
    assert_eq!(seq, vec![a, b, c, a, b, c]);

    // Over 30 ticks each of the five tasks gets exactly six slices.
    let mut m = Model::new();
    let mut tasks = Vec::new();
    for _ in 0..5 {
        tasks.push(m.add(128, None));
    }
    let mut counts = [0usize; 5];
    let mut last = 0;
    for _ in 0..30 {
        m.run_pick(0, true);
        assert_ne!(m.cur[0], last, "tick re-picked the preempted task");
        last = m.cur[0];
        let pos = tasks.iter().position(|&t| t == last).unwrap();
        counts[pos] += 1;
        m.check();
    }
    assert!(counts.iter().all(|&n| n == 6), "unfair slices: {counts:?}");
}

#[test]
fn affinity_restricts_candidates_per_cpu() {
    let mut m = Model::new();
    let only1 = m.add(0, Some(1));

    assert_eq!(m.pick(0), idle_slot(IDLE_BASE, 0));
    assert_eq!(m.pick(1), only1);
    assert_eq!(m.pick(2), idle_slot(IDLE_BASE, 2));
    assert_eq!(m.pick(3), idle_slot(IDLE_BASE, 3));

    // The tick's round-robin scan obeys affinity too.
    assert_eq!(m.tick_pick(0), idle_slot(IDLE_BASE, 0));
    assert_eq!(m.tick_pick(1), only1);
}

#[test]
fn priority_pick_wins_but_ticks_rotate_to_lower_priorities() {
    let mut m = Model::new();
    let high = m.add(0, None);
    let low = m.add(200, None);

    // An ordinary pick always takes the strictly higher priority.
    assert_eq!(m.pick(0), high);

    // Once the high-priority task owns the CPU, a tick excludes it and
    // hands the slice to the lower-priority task; the next tick rotates
    // back.  Priorities order *selection*, they do not starve rotation.
    m.switch(0, high);
    assert_eq!(m.tick_pick(0), low);
    m.switch(0, low);
    assert_eq!(m.tick_pick(0), high);
    m.check();
}

#[test]
fn tick_excludes_the_preempted_slot() {
    let mut m = Model::new();
    let a = m.add(128, None);
    let b = m.add(128, None);

    // From the idle slot both are equally near, so slot order alone would
    // pick `a`; excluding it must pick `b` instead.
    assert_eq!(m.tick_pick(0), a);
    assert_eq!(
        pick_next_rr(SLOTS, 0, 0, a, 0, |i| m.view(i)),
        b,
        "tick must not re-pick the task whose quantum expired"
    );

    // With only the preempted task ready, the tick falls back to idle.
    m.slots[b].state = St::Blocked;
    m.cur[0] = a;
    assert_eq!(m.tick_pick(0), idle_slot(IDLE_BASE, 0));
}

#[test]
fn only_ready_tasks_are_candidates() {
    let mut m = Model::new();
    let running = m.add(0, None);
    m.switch(1, running); // CPU 1 now owns `running`
    let blocked = m.add(64, None);
    m.slots[blocked].state = St::Blocked;
    let zombie = m.add(128, None);
    m.slots[zombie].state = St::Zombie;
    m.check();

    // CPU 0 has nothing runnable: Running/Blocked/Zombie are all invisible.
    assert_eq!(m.pick(0), 0);
    assert_eq!(m.tick_pick(0), 0);
    // CPU 1 excludes its current task on a tick and falls back to idle.
    assert_eq!(m.tick_pick(1), idle_slot(IDLE_BASE, 1));
}

#[test]
fn slot_zero_is_never_scanned_as_a_task() {
    let mut m = Model::new();
    let t = m.add(128, None);
    m.slots[0].state = St::Ready; // as if CPU 0 had switched away
    assert_eq!(m.pick(0), t);
}

#[test]
fn blocked_current_hands_over_then_falls_back_to_idle() {
    let mut m = Model::new();
    let a = m.add(128, None);
    let b = m.add(64, None);
    m.switch(0, a);
    m.slots[a].state = St::Blocked;

    let next = m.pick(0);
    assert_eq!(next, b);
    m.switch(0, next);
    m.check();

    m.slots[b].state = St::Blocked;
    let next = m.pick(0);
    assert_eq!(next, 0);
    m.switch(0, next);
    m.check();
}

#[test]
fn zombie_current_is_switched_away_on_the_next_pick() {
    let mut m = Model::new();
    let a = m.add(128, None);
    m.switch(0, a);
    m.slots[a].state = St::Zombie;

    // A killed running task may remain current until this CPU schedules.
    m.check();
    let next = m.pick(0);
    assert_eq!(next, 0);
    m.switch(0, next);
    m.check();
    assert_ne!(m.pick(0), a, "a zombie became runnable again");
}

#[test]
fn randomized_transitions_preserve_scheduler_invariants() {
    for seed in 1..=32u64 {
        let mut m = Model::new();
        let mut rng = seed
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(0xD1B5_4A32_D192_ED03);
        if rng == 0 {
            rng = 1;
        }
        for _ in 0..500 {
            m.random_step(&mut rng);
            m.check();
        }
        m.reap_zombies();
        m.check();
    }
}
