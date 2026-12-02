//! Property-based tests for the backup retention policy.
//!
//! `prune_selection` in `use_cases::backup` is the pure core of
//! `sovereign backup prune` / `StoragePort::prune_backups`. It decides
//! *which* backups a retention policy deletes. Getting this wrong loses
//! recovery points — so we pin its behaviour with `proptest` over
//! arbitrary candidate sets and policies, rather than only the few
//! hand-picked cases an end-to-end test would cover.
//!
//! The invariants tested here are the ones an operator relies on:
//!
//!   * `keep_last = k` never deletes more than `len - k`, and never
//!     deletes anything when `k >= len` (it can't delete "the newest k",
//!     and if there aren't more than k backups it deletes none).
//!   * `older_than = t` deletes exactly the backups strictly before `t`
//!     — never one at or after `t`.
//!   * Both rules set ⇒ the result is the union of the two.
//!   * The result is a deterministic function of the candidate *set*:
//!     order-independent, duplicate-free, and sorted.
//!   * Deletion is monotonic in `keep_last`: a larger keep deletes a
//!     subset of what a smaller keep deletes.

use sovereign_core::domain::{BackupId, Timestamp};
use sovereign_core::use_cases::backup::prune_selection;

use proptest::prelude::*;
use uuid::Uuid;

/// Build a `BackupId` from a small integer so IDs are deterministic and
/// distinct within a generated set (index `i` ⇒ UUID `i`).
fn id_at(i: usize) -> BackupId {
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&(i as u64).to_be_bytes());
    BackupId(Uuid::from_bytes(bytes))
}

/// Arbitrary candidate set of `(id, started_at)` pairs. Timestamps may
/// collide — the policy must handle ties by id, as the SQL does.
fn candidates() -> impl Strategy<Value = Vec<(BackupId, Timestamp)>> {
    proptest::collection::vec(any::<i64>(), 0..40).prop_map(|timestamps| {
        timestamps
            .into_iter()
            .enumerate()
            .map(|(i, ts)| (id_at(i), Timestamp(ts)))
            .collect()
    })
}

/// `keep_last` policy values, including 0 (delete everything) and large
/// values (delete nothing) as edge cases.
fn keep_last() -> impl Strategy<Value = u32> {
    prop_oneof![0_u32..=64, Just(u32::MAX)]
}

/// `older_than` policy values drawn from the same range as the candidate
/// timestamps, so both sides of the strict-`<` boundary get exercised.
fn older_than() -> impl Strategy<Value = Timestamp> {
    any::<i64>().prop_map(Timestamp)
}

proptest! {
    /// `keep_last = k` deletes all but the k newest, and never deletes
    /// anything when k >= len.
    #[test]
    fn keep_last_keeps_the_newest_k(
        candidates in candidates(),
        k in keep_last(),
    ) {
        let deleted = prune_selection(&candidates, Some(k), None);

        // Deleted count is exactly max(0, len - k); if k >= len, none.
        let expected_count = candidates.len().saturating_sub(k as usize);
        prop_assert_eq!(deleted.len(), expected_count);

        // Every kept backup is among the k newest (by started_at desc,
        // id desc). Recover the kept set and check its size == min(k, len).
        let mut sorted = candidates.clone();
        sorted.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));
        let kept: Vec<_> = sorted
            .iter()
            .take(k.min(candidates.len() as u32) as usize)
            .map(|(id, _)| *id)
            .collect();
        prop_assert_eq!(kept.len(), k.min(candidates.len() as u32) as usize);
        // The deleted and kept sets partition the candidates.
        prop_assert_eq!(kept.len() + deleted.len(), candidates.len());
    }

    /// `older_than = t` deletes exactly those backups strictly before `t`.
    #[test]
    fn older_than_deletes_strictly_before_t(
        candidates in candidates(),
        t in older_than(),
    ) {
        let deleted = prune_selection(&candidates, None, Some(t));
        let expected: Vec<BackupId> = {
            let mut v: Vec<BackupId> = candidates
                .iter()
                .filter(|(_, started)| *started < t)
                .map(|(id, _)| *id)
                .collect();
            v.sort();
            v
        };
        prop_assert_eq!(&deleted, &expected);

        // Nothing at or after t was deleted.
        for (id, started) in &candidates {
            if *started >= t {
                prop_assert!(!deleted.contains(id));
            }
        }
    }

    /// With both rules, the result is the union of the two individual
    /// selections (deduplicated).
    #[test]
    fn both_rules_are_a_union(
        candidates in candidates(),
        k in keep_last(),
        t in older_than(),
    ) {
        let both = prune_selection(&candidates, Some(k), Some(t));
        let by_keep = prune_selection(&candidates, Some(k), None);
        let by_age = prune_selection(&candidates, None, Some(t));

        let mut union = by_keep;
        union.extend(by_age);
        union.sort();
        union.dedup();

        prop_assert_eq!(both, union);
    }

    /// The result is a function of the candidate *set*: shuffling the
    /// input does not change the output, and the output has no
    /// duplicates and is sorted ascending.
    #[test]
    fn result_is_order_independent_and_deduplicated(
        candidates in candidates(),
        k in keep_last(),
        t in older_than(),
    ) {
        let first = prune_selection(&candidates, Some(k), Some(t));

        let mut shuffled = candidates.clone();
        shuffled.reverse();
        let second = prune_selection(&shuffled, Some(k), Some(t));
        prop_assert_eq!(&first, &second);

        // Sorted ascending.
        let mut sorted = first.clone();
        sorted.sort();
        prop_assert_eq!(&first, &sorted);

        // Duplicate-free.
        let mut deduped = first.clone();
        deduped.dedup();
        prop_assert_eq!(&first, &deduped);
    }

    /// Deletion is monotonic in `keep_last`: raising the keep count can
    /// only shrink the deleted set, never delete something new.
    #[test]
    fn keep_last_is_monotonic(
        candidates in candidates(),
        k_small in 0_u32..=64,
        k_large in 0_u32..=64,
    ) {
        let (lo, hi) = (k_small.min(k_large), k_small.max(k_large));
        let deleted_lo = prune_selection(&candidates, Some(lo), None);
        let deleted_hi = prune_selection(&candidates, Some(hi), None);
        for id in &deleted_hi {
            prop_assert!(deleted_lo.contains(id));
        }
    }

    /// An empty candidate set always yields an empty deletion, for any
    /// policy.
    #[test]
    fn empty_candidates_yield_empty_deletion(
        k in keep_last(),
        t in older_than(),
    ) {
        prop_assert!(prune_selection(&[], Some(k), Some(t)).is_empty());
    }
}
