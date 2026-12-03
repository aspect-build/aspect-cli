//! The fuzzer's deterministic random numbers: SplitMix64 (the generator tier 2
//! samples with), seeded from a session seed, a step and a repository id, so a
//! step's mutations depend on nothing else and replay exactly.

use crate::tier2::cases::splitmix;

pub struct Rng(u64);

impl Rng {
    /// The stream of `step` of the session seeded `seed`, for repository `repo`.
    /// The seed is mixed before the step is folded in, so two seeds share no
    /// steps' streams.
    pub fn for_step(seed: u64, step: u64, repo: &str) -> Rng {
        let mut state = splitmix(&mut (seed ^ 0x6f72_696f_6e33_0000));
        for b in step
            .to_le_bytes()
            .into_iter()
            .chain([0])
            .chain(repo.bytes())
        {
            state = splitmix(&mut (state ^ u64::from(b)));
        }
        Rng(state)
    }

    /// The stream that picks which repository step `step` mutates.
    pub fn for_pick(seed: u64, step: u64) -> Rng {
        Rng::for_step(seed, step, "")
    }

    pub fn draw(&mut self) -> u64 {
        splitmix(&mut self.0)
    }

    /// A number in `0..n`; 0 when `n` is 0.
    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.draw() % n as u64) as usize
        }
    }

    /// True with probability `percent` / 100.
    pub fn chance(&mut self, percent: u64) -> bool {
        self.draw() % 100 < percent
    }

    /// A uniformly chosen element, or `None` from an empty slice.
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        if items.is_empty() {
            None
        } else {
            Some(&items[self.below(items.len())])
        }
    }

    /// An index chosen with the given weights; `None` when they sum to 0.
    pub fn weighted(&mut self, weights: &[u32]) -> Option<usize> {
        let total: u64 = weights.iter().map(|w| u64::from(*w)).sum();
        if total == 0 {
            return None;
        }
        let mut at = self.draw() % total;
        for (i, w) in weights.iter().enumerate() {
            if at < u64::from(*w) {
                return Some(i);
            }
            at -= u64::from(*w);
        }
        unreachable!("at < total")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_depend_only_on_seed_step_and_repo() {
        let draw = |seed, step, repo| {
            let mut r = Rng::for_step(seed, step, repo);
            (0..4).map(|_| r.draw()).collect::<Vec<_>>()
        };
        assert_eq!(draw(1, 2, "a"), draw(1, 2, "a"));
        assert_ne!(draw(1, 2, "a"), draw(1, 3, "a"));
        assert_ne!(draw(1, 2, "a"), draw(2, 2, "a"));
        assert_ne!(draw(1, 2, "a"), draw(1, 2, "b"));
        // Seeds and steps that differ in the same bits do not meet.
        assert_ne!(draw(101, 0, "a"), draw(102, 3, "a"));
        assert_ne!(draw(1, 0, "a"), draw(1 ^ 256, 256, "a"));
        let mut r = Rng::for_pick(1, 1);
        assert!((0..100).all(|_| r.below(3) < 3));
        assert_eq!(r.weighted(&[0, 0]), None);
        assert!((0..100).all(|_| r.weighted(&[0, 5, 0]) == Some(1)));
    }
}
