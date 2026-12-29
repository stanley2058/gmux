//! Seeded random input for property and stress tests.

/// SplitMix64. Deterministic across platforms, so a reported seed reproduces a failure.
pub(crate) struct TestRng(u64);

impl TestRng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(crate) fn below(&mut self, bound: usize) -> usize {
        (self.next_u64() % bound.max(1) as u64) as usize
    }

    pub(crate) fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    pub(crate) fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }

    pub(crate) fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next_u64() as u8).collect()
    }
}

/// Runs `case` once per seed. `GMUX_FUZZ_CASES` raises the count and `GMUX_FUZZ_SEED`
/// moves the starting seed, which also reruns a single reported failure. Set
/// `GMUX_FUZZ_VERBOSE` to print each seed first, to find one that aborts the process.
pub(crate) fn for_each_seed(default_cases: u64, mut case: impl FnMut(u64, &mut TestRng)) {
    let env = |name: &str| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
    };
    let first = env("GMUX_FUZZ_SEED").unwrap_or(0);
    let cases = env("GMUX_FUZZ_CASES").unwrap_or(default_cases);
    let verbose = std::env::var_os("GMUX_FUZZ_VERBOSE").is_some();
    for seed in first..first.saturating_add(cases) {
        if verbose {
            eprintln!("seed {seed}");
        }
        case(seed, &mut TestRng::new(seed));
    }
}
