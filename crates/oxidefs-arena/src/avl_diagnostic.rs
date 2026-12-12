//! DIAGNOSTIC: find the EXACT insert (out of the failing SEQ) that first
//! corrupts the tree, using the `check_avl()` validator. Run with:
//!     cargo test -p oxidefs-arena -- avl_diagnostic --nocapture
#[cfg(test)]
mod avl_diagnostic {
    use crate::avl::{u64_compare, AvlTree};

    const SEQ: &[u64] = &[
        50, 30, 70, 20, 40, 60, 80, 10, 25, 35, 45, 55, 65, 75, 85, 95, 1, 15, 27, 33, 37, 43, 47,
        53, 57, 63, 67, 73, 77, 83, 87, 93, 99, 3, 7, 11, 13, 17, 19, 21, 23, 29, 31,
    ];

    #[ignore = "debug pin-point (temp)"]
    #[test]
    fn find_first_corrupting_insert() {
        let mut t = AvlTree::<u64, usize>::with_capacity(u64_compare, 64);
        for (i, &k) in SEQ.iter().enumerate() {
            t.insert(k, (k * 7) as usize).unwrap();
            if let Some(why) = t.check_avl() {
                eprintln!(
                    "FIRST CORRUPTION after insert #{i} key={k}: {why}\n\
                     (inserted so far: {:?})",
                    &SEQ[..=i]
                );
                // Print the tree in-order + the structure to see the damage.
                eprintln!("  in-order: {:?}", t.iter().map(|(k, _)| k).collect::<Vec<_>>());
                eprintln!("  root = {:?}", t.first().map(|(k, _)| k));
                panic!("corruption pinpointed (see output above)");
            }
        }
        // If we get here, the tree is valid after all inserts — the bug is in
        // REMOVE (or the combination), not insert.
        eprintln!("inserts alone keep the tree valid for the whole SEQ (bug is in remove/rotation-on-remove)");
    }
}
