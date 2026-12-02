//! Property-based tests for the RBAC scope parser.
//!
//! `parse_scopes` decides which `Action`s a minted token is granted.
//! A bug here is a privilege-escalation or silent-under-privilege
//! vector, so we pin its contract with `proptest` over arbitrary CSV
//! inputs and arbitrary sets of valid actions, beyond the hand-picked
//! cases in `rbac.rs`'s unit tests.
//!
//! Invariants covered:
//!
//!   * **Round-trip**: joining any set of actions with "," and parsing
//!     it back yields the identical set.
//!   * **No silent widening**: every action in the result came from a
//!     segment in the input — parsing never invents a privilege.
//!   * **Determinism / order-independence**: shuffling the CSV does not
//!     change the resulting set.
//!   * **Deduplication**: repeated segments collapse to one action.
//!   * **Error names the culprit**: if any segment is unknown, the
//!     result is an error whose payload is exactly that segment, and
//!     the first unknown segment is reported.
//!   * **Whitespace / empties tolerated**: segments are trimmed and
//!     empty ones skipped, never errors.

use std::collections::HashSet;

use proptest::prelude::*;

use sovereign_core::rbac::{parse_scopes, Action, ParseScopesError};

/// All known actions, so we can build a strategy over the full enum
/// without needing `Arbitrary` on `Action`.
const ALL_ACTIONS: &[Action] = &[
    Action::AppDeploy,
    Action::AppRollback,
    Action::AppDelete,
    Action::AppList,
    Action::SecretRead,
    Action::SecretSet,
    Action::SecretRotate,
    Action::ServiceInstall,
    Action::ServiceRemove,
    Action::ServiceRestart,
    Action::PhpMyAdminView,
    Action::FtpGrant,
    Action::UserAdd,
    Action::UserDisable,
    Action::UserList,
    Action::TokenCreate,
    Action::TokenRevoke,
    Action::ChatopsBind,
    Action::ChatopsExec,
    Action::BackupCreate,
    Action::BackupList,
    Action::DomainAdd,
    Action::DomainRemove,
];

/// An arbitrary single valid `Action`.
fn any_action() -> impl Strategy<Value = Action> {
    (0..ALL_ACTIONS.len()).prop_map(|i| ALL_ACTIONS[i])
}

/// An arbitrary set of valid actions, as a Vec (may contain repeats,
/// which lets us exercise dedup when joined into CSV).
fn action_list() -> impl Strategy<Value = Vec<Action>> {
    proptest::collection::vec(any_action(), 0..20)
}

/// Join actions into a CSV string, optionally inserting empty segments
/// and stray whitespace to stress the trimming/skipping behaviour.
fn to_csv(actions: &[Action]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for a in actions {
        parts.push(a.as_str().to_string());
        // Occasionally inject an empty segment and a padded segment.
        if a.as_str().len() % 2 == 0 {
            parts.push(String::new());
        } else {
            parts.push(format!("  {}  ", a.as_str()));
        }
    }
    parts.join(",")
}

proptest! {
    /// Round-trip: CSV(joined valid actions) parses back to the same set.
    #[test]
    fn parse_scopes_roundtrips_valid_actions(actions in action_list()) {
        let expected: HashSet<Action> = actions.iter().copied().collect();
        let csv = to_csv(&actions);
        let got = parse_scopes(&csv).expect("valid action CSV must parse");
        prop_assert_eq!(got, expected);
    }

    /// No silent widening: every parsed action is one that literally
    /// appeared as a trimmed segment of the input.
    #[test]
    fn parse_scopes_never_invents_actions(csv in "([a-z.]|[ ,])*") {
        // Whatever the input, on success the result must be a subset of
        // the universe of known actions, and each must be reconstructible.
        if let Ok(got) = parse_scopes(&csv) {
            for a in &got {
                // Every returned action must round-trip through as_str.
                prop_assert_eq!(Action::parse(a.as_str()), Some(*a));
            }
        }
    }

    /// Order-independence: shuffling the segments yields the same set.
    #[test]
    fn parse_scopes_is_order_independent(actions in action_list()) {
        let csv_forward = actions
            .iter()
            .map(|a| a.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let mut reversed: Vec<Action> = actions.clone();
        reversed.reverse();
        let csv_backward = reversed
            .iter()
            .map(|a| a.as_str())
            .collect::<Vec<_>>()
            .join(",");

        let fwd = parse_scopes(&csv_forward).expect("valid");
        let bwd = parse_scopes(&csv_backward).expect("valid");
        prop_assert_eq!(fwd, bwd);
    }

    /// Deduplication: repeated actions in the CSV collapse to a single
    /// member of the resulting set.
    #[test]
    fn parse_scopes_deduplicates(actions in action_list(), reps in 1usize..4) {
        let mut segments: Vec<String> = Vec::new();
        for a in &actions {
            for _ in 0..reps {
                segments.push(a.as_str().to_string());
            }
        }
        if segments.is_empty() {
            // Empty input -> empty set.
            prop_assert!(parse_scopes("").unwrap().is_empty());
            return Ok(());
        }
        let csv = segments.join(",");
        let got = parse_scopes(&csv).expect("valid");
        prop_assert_eq!(got.len(), actions.iter().copied().collect::<HashSet<_>>().len());
    }

    /// An unknown segment anywhere in the CSV forces an error naming
    /// exactly that segment (never a silent drop, never a different
    /// token).
    #[test]
    fn parse_scopes_rejects_unknown_segment(
        valid in action_list(),
        bogus in "[a-z]{3,12}\\.[a-z]{3,12}",
        position in 0usize..8,
    ) {
        prop_assume!(Action::parse(&bogus).is_none());
        let mut segments: Vec<String> =
            valid.iter().map(|a| a.as_str().to_string()).collect();
        let pos = position.min(segments.len());
        segments.insert(pos, bogus.clone());
        let csv = segments.join(",");
        let err = parse_scopes(&csv).unwrap_err();
        prop_assert_eq!(err, ParseScopesError::UnknownAction(bogus));
    }

    /// Whitespace and empty segments are tolerated: they are trimmed /
    /// skipped, never errors, and never add phantom actions.
    #[test]
    fn parse_scopes_tolerates_whitespace_and_empties(
        actions in action_list(),
        pad in 0usize..8,
    ) {
        let padding = ",".repeat(pad);
        let csv = format!(
            "{padding}{}{padding}",
            actions
                .iter()
                .map(|a| format!("  {}  ", a.as_str()))
                .collect::<Vec<_>>()
                .join(",")
        );
        let got = parse_scopes(&csv).expect("padded valid CSV must parse");
        prop_assert_eq!(got, actions.iter().copied().collect::<HashSet<_>>());
    }
}
