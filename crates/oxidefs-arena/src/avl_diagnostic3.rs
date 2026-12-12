//! DIAGNOSTIC 3: find the EXACT step in the 2000-step random sequence that
//! first corrupts the tree (the stress test). Run with:
//!     cargo test -p oxidefs-arena -- avl_diagnostic3 --nocapture
#[cfg(test)]
mod avl_diagnostic3 {
    use crate::avl::{u64_compare, AvlTree};
    use std::collections::BTreeMap;

    #[ignore = "debug pin-point (temp)"]
    #[test]
    fn find_first_corrupting_stress_step() {
        let mut t = AvlTree::<u64, usize>::with_capacity(u64_compare, 1024);
        let mut oracle: BTreeMap<u64, usize> = BTreeMap::new();
        let mut seed: u64 = 0x1234_5678_9abc_def0;
        let mut lcg = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            seed >> 33
        };
        for i in 0..2000u64 {
            let k = lcg() % 512;
            if i % 3 == 0 {
                let expected = oracle.remove(&k);
                let got = t.remove(k);
                if got != expected {
                    eprintln!("step {i}: REMOVE VALUE MISMATCH key={k} got {got:?} expected {expected:?}");
                }
            } else {
                let v = lcg() as usize;
                t.insert(k, v).unwrap();
                oracle.insert(k, v);
            }
            if let Some(why) = t.check_avl() {
                eprintln!("step {i}: op={:?} key={k} → {why}", if i % 3 == 0 { "remove" } else { "insert" });
                eprintln!("  remaining in-order: {:?}", t.iter().map(|(k, _)| k).collect::<Vec<_>>().len());
                panic!("corruption pinpointed at step {i} (see output above)");
            }
        }
        eprintln!("all 2000 steps keep the tree valid (the stress test should pass now)");
    }
}
