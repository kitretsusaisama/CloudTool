//! Property-based tests for the deployment lifecycle state machine.
//!
//! `DeploymentStatus::can_transition_to` is "the most important state
//! machine in the product" (`domain/deployment.rs`). The storage layer
//! is the single point of enforcement, so a wrong rule here could mark
//! an unhealthy container as serving, or let a deploy skip its
//! healthcheck. These tests pin the machine's *invariants* with
//! `proptest` and snapshot its exact transition relation, so any future
//! change is a deliberate, review-forced edit rather than an accident.
//!
//! Invariants covered:
//!
//!   * **Healthy is reachable only via `Starting`.** This is the
//!     healthcheck gate: nothing becomes `Healthy` without passing
//!     through the state whose exit is the healthcheck. (The one legal
//!     way *out* of `Healthy` is `RolledBack`.)
//!   * **`Pending` is never a transition target** — it is the initial
//!     row state only.
//!   * **Every state can reach `Failed`** — a deploy must always be able
//!     to fail gracefully from wherever it is.
//!   * **The canonical deploy / rollback-marker walk is legal.** The
//!     sequence `Pending → Building → Pushing → Starting → Healthy` (and
//!     every contiguous sub-walk) must be accepted. This directly pins
//!     the regression `rollback.rs` documents, where a direct
//!     `Pending → Healthy` jump made *every* rollback fail against
//!     sqlite after the containers had already been swapped.
//!   * **`is_terminal` semantics.** `Healthy` is terminal *for the deploy
//!     operation* yet is not absorbing (it can still go to
//!     `RolledBack`); no other state is terminal. This quirk is pinned
//!     so a change to it is intentional.
//!   * **Exact transition relation snapshot** (all 7×7 pairs).

use proptest::prelude::*;

use sovereign_core::domain::DeploymentStatus;
use sovereign_core::domain::DeploymentStatus::*;

/// Every variant, in declaration order. Indices are used to build a
/// canonical, sortable view of the transition relation.
const ALL: [DeploymentStatus; 7] = [
    Pending,    // 0
    Building,   // 1
    Pushing,    // 2
    Starting,   // 3
    Healthy,    // 4
    Failed,     // 5
    RolledBack, // 6
];

/// An arbitrary single `DeploymentStatus`.
fn any_status() -> impl Strategy<Value = DeploymentStatus> {
    proptest::sample::select(ALL.to_vec())
}

proptest! {
    /// The healthcheck gate: `Healthy` is reachable *only* from
    /// `Starting`. Nothing becomes serving without the healthcheck.
    #[test]
    fn healthy_is_reachable_only_via_starting(from in any_status()) {
        prop_assert_eq!(from.can_transition_to(Healthy), from == Starting);
    }

    /// `Pending` is an initial state only — never a transition target.
    #[test]
    fn pending_is_never_a_target(from in any_status()) {
        prop_assert!(!from.can_transition_to(Pending));
    }

    /// Every state can fail gracefully: `(_, Failed)` is always allowed.
    #[test]
    fn any_state_can_fail(from in any_status()) {
        prop_assert!(from.can_transition_to(Failed));
    }

    /// The only *non-failure* exit from `Healthy` is `RolledBack`.
    /// (`Healthy → Failed` is also legal via the `(_, Failed)` wildcard —
    /// any state may be failed at any time — so we assert the invariant
    /// that holds for every non-Failed target.)
    #[test]
    fn healthy_only_exits_to_rolled_back_or_failed(to in any_status()) {
        if to != Failed {
            prop_assert_eq!(Healthy.can_transition_to(to), to == RolledBack);
        } else {
            prop_assert!(Healthy.can_transition_to(Failed));
        }
    }

    /// Every contiguous sub-walk of the canonical deploy sequence is
    /// legal. Covers both the forward-deploy walk and the rollback
    /// marker walk (`rollback.rs` walks Building→Pushing→Starting→Healthy
    /// from a freshly-created `Pending` marker row).
    #[test]
    fn canonical_walk_subsequences_are_legal(
        start in 0_usize..5,
        length in 1_usize..5,
    ) {
        let walk = [Pending, Building, Pushing, Starting, Healthy];
        let start = start.min(walk.len() - 1);
        let end = (start + length).min(walk.len());
        let slice = &walk[start..end];
        for pair in slice.windows(2) {
            prop_assert!(
                pair[0].can_transition_to(pair[1]),
                "illegal walk step: {:?} -> {:?}",
                pair[0],
                pair[1]
            );
        }
    }
}

#[test]
fn is_terminal_is_exactly_healthy() {
    // `Healthy` is terminal for the deploy *operation*…
    assert!(Healthy.is_terminal());
    // …and no other state claims to be.
    for &s in &ALL {
        assert_eq!(s.is_terminal(), s == Healthy, "is_terminal({s:?})");
    }
}

#[test]
fn rolled_back_can_redeploy() {
    // Redeploy-after-rollback is permitted: `RolledBack → Building`
    // (then the normal walk resumes)…
    assert!(RolledBack.can_transition_to(Building));
    // …but not by teleporting straight back to `Healthy`.
    assert!(!RolledBack.can_transition_to(Healthy));
}

#[test]
fn fsm_invariants_hold_for_all_pairs_exhaustively() {
    // The proptest cases above sample; this checks all 7×7 pairs so the
    // universal quantifier is genuinely exhaustive.
    for &from in &ALL {
        assert_eq!(from.can_transition_to(Healthy), from == Starting);
        assert!(!from.can_transition_to(Pending));
        assert!(from.can_transition_to(Failed));
        for &to in &ALL {
            let _ = to; // full cross-product visited
        }
    }
}

#[test]
fn transition_relation_matches_documented_snapshot() {
    // Snapshot the *exact* allowed relation. If this fails, the state
    // machine changed — update it here (and in docs/architecture.md
    // §3.1) deliberately.
    let idx = |s: DeploymentStatus| ALL.iter().position(|&x| x == s).unwrap();

    let mut got: Vec<(usize, usize)> = Vec::new();
    for &from in &ALL {
        for &to in &ALL {
            if from.can_transition_to(to) {
                got.push((idx(from), idx(to)));
            }
        }
    }
    got.sort_unstable();

    // Documented arms of `can_transition_to`:
    //   (Pending,Building) (Building,Pushing) (Pushing,Starting)
    //   (Starting,Healthy) (Starting,Failed)  (_,Failed)[7 pairs]
    //   (Healthy,RolledBack) (Failed,RolledBack) (RolledBack,Building)
    // (Starting,Failed) is subsumed by (_,Failed); total distinct = 14.
    let mut expected: Vec<(usize, usize)> = vec![
        (0, 1), // Pending  -> Building
        (1, 2), // Building -> Pushing
        (2, 3), // Pushing  -> Starting
        (3, 4), // Starting -> Healthy
        (0, 5), // Pending  -> Failed  (via _,Failed)
        (1, 5), // Building -> Failed
        (2, 5), // Pushing  -> Failed
        (3, 5), // Starting -> Failed
        (4, 5), // Healthy  -> Failed
        (5, 5), // Failed   -> Failed
        (6, 5), // RolledBack -> Failed
        (4, 6), // Healthy    -> RolledBack
        (5, 6), // Failed     -> RolledBack
        (6, 1), // RolledBack -> Building
    ];
    expected.sort_unstable();

    assert_eq!(got, expected);
}
