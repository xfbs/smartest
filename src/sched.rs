//! The admission policy, shared by the real runner and by the ETA simulation.

use crate::db::{Estimate, MIN_CPU};

#[derive(Clone, Copy)]
pub struct Budget {
    pub cpu: f64,
    pub mem_kb: u64,
    pub max_concurrent: usize,
}

#[derive(Clone, Copy, Default)]
pub struct Used {
    pub cpu: f64,
    pub mem_kb: u64,
    pub count: usize,
}

impl Used {
    pub fn add(&mut self, need: &Estimate) {
        self.cpu += need.cpu;
        self.mem_kb += need.mem_kb;
        self.count += 1;
    }

    pub fn remove(&mut self, need: &Estimate) {
        self.cpu -= need.cpu;
        self.mem_kb -= need.mem_kb;
        self.count -= 1;
    }
}

/// Position in `queue` of the next test to start, if any fits right now.
///
/// The queue is in priority order. The first test that fits is taken, so
/// smaller tests further back fill the gaps that big ones at the front can't.
/// When nothing is running the head always starts, so a test that is bigger
/// than the whole budget runs alone instead of never.
pub fn pick(queue: &[usize], needs: &[Estimate], used: &Used, budget: &Budget) -> Option<usize> {
    if queue.is_empty() || used.count >= budget.max_concurrent {
        return None;
    }
    if used.count == 0 {
        return Some(0);
    }
    if used.cpu + MIN_CPU > budget.cpu + 1e-9 {
        return None;
    }
    queue.iter().position(|&test| {
        let need = &needs[test];
        used.cpu + need.cpu <= budget.cpu + 1e-9 && used.mem_kb + need.mem_kb <= budget.mem_kb
    })
}

/// Predict how many seconds it takes to finish `running` (seconds left, need)
/// and then everything in `queue`.
pub fn simulate(
    queue: &[usize],
    needs: &[Estimate],
    running: &[(f64, Estimate)],
    budget: &Budget,
) -> f64 {
    let mut queue = queue.to_vec();
    let mut running: Vec<(f64, Estimate)> = running.to_vec();
    let mut used = Used::default();
    for (_, need) in &running {
        used.add(need);
    }
    let mut now = 0.0;
    loop {
        while let Some(position) = pick(&queue, needs, &used, budget) {
            let need = needs[queue.remove(position)];
            used.add(&need);
            running.push((now + need.wall, need));
        }
        let Some(next) = (0..running.len()).min_by(|&a, &b| running[a].0.total_cmp(&running[b].0))
        else {
            return now;
        };
        let (finished_at, need) = running.swap_remove(next);
        now = now.max(finished_at);
        used.remove(&need);
    }
}
