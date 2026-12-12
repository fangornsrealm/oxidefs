//! DIAGNOSTIC 2: find the EXACT removal that first corrupts the tree (after all
//! inserts are valid). Run with:
//!     cargo test -p oxidefs-arena -- avl_diagnostic2 --nocapture
#[cfg(test)]
mod avl_diagnostic2 {
    use crate::avl::{u64_compare, AvlTree};
    use std::collections::BTreeMap;

    const SEQ: &[u64] = &[
        50, 30, 70, 20, 40, 60, 80, 10, 25, 35, 45, 55, 65, 75, 85, 95, 1, 15, 27, 33, 37, 43, 47,
        53, 57, 63, 67, 73, 77, 83, 87, 93, 99, 3, 7, 11, 13, 17, 19, 21, 23, 29, 31,
    ];

    #[ignore = "debug pin-point (temp)"]
    #[test]
    fn find_first_corrupting_remove() {
        let mut t = AvlTree::<u64, usize>::with_capacity(u64_compare, 64);
        let mut oracle: BTreeMap<u64, usize> = BTreeMap::new();
        for &k in SEQ {
            t.insert(k, (k * 7) as usize).unwrap();
            oracle.insert(k, (k * 7) as usize);
        }
        assert!(t.check_avl().is_none(), "precondition: inserts are valid");
        for &k in &[50u64, 30, 70, 20, 40, 1, 99, 5] {
            let expected = oracle.remove(&k);
            let got = t.remove(k);
            if got != expected {
                eprintln!("REMOVE VALUE MISMATCH for {k}: got {got:?} expected {expected:?}");
            }
            if let Some(why) = t.check_avl() {
                eprintln!(
                    "FIRST CORRUPTION after remove key={k}: {why}\n\
                     (remaining in-order: {:?})",
                    t.iter().map(|(k, _)| k).collect::<Vec<_>>()
                );
                panic!("corruption pinpointed (see output above)");
            }
        }
        eprintln!("removes keep the tree valid for the whole removal sequence (good)");
    }
}
