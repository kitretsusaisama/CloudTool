pub mod basic;
pub mod binary;
pub mod network;
pub mod proxy;
pub mod runtime;
pub mod secrets;
pub mod storage;
pub mod system;

use crate::check::Check;

/// Returns the 21 V0 basic-level checks: 3 per category for the
/// 7 categories the basic level covers (System, Binary, Storage,
/// Runtime, Proxy, Secrets, Network).
pub fn basic_level_checks() -> Vec<Box<dyn Check>> {
    let mut checks: Vec<Box<dyn Check>> = Vec::with_capacity(21);
    checks.extend(system::basic_checks());
    checks.extend(binary::basic_checks());
    checks.extend(storage::basic_checks());
    checks.extend(runtime::basic_checks());
    checks.extend(proxy::basic_checks());
    checks.extend(secrets::basic_checks());
    checks.extend(network::basic_checks());
    checks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::CheckCategory;
    use std::collections::HashSet;

    /// The basic level runs exactly the documented number of checks.
    ///
    /// The count is a contract: the README and the runbook both say
    /// how many checks the on-call's first command runs. A check that
    /// is added without the count being updated makes the
    /// documentation wrong — so the count is asserted here.
    #[test]
    fn the_basic_level_runs_the_documented_number_of_checks() {
        let checks = basic_level_checks();
        assert_eq!(
            checks.len(),
            crate::BASIC_CHECK_COUNT,
            "the basic level must run {} checks",
            crate::BASIC_CHECK_COUNT
        );
    }

    /// Every category the basic level covers has exactly three
    /// checks.
    ///
    /// That is the shape the runbook's summary table shows, and it is
    /// what makes "3 per category" a real invariant rather than a
    /// coincidence.
    #[test]
    fn every_covered_category_has_three_checks() {
        let checks = basic_level_checks();
        let mut counts: std::collections::HashMap<CheckCategory, usize> =
            std::collections::HashMap::new();
        for check in &checks {
            *counts.entry(check.category()).or_insert(0) += 1;
        }
        assert_eq!(
            counts.len(),
            crate::BASIC_CHECK_CATEGORIES,
            "the basic level must cover {} categories, found {:?}",
            crate::BASIC_CHECK_CATEGORIES,
            counts.keys().collect::<HashSet<_>>()
        );
        for (category, count) in &counts {
            assert_eq!(
                *count,
                crate::BASIC_CHECKS_PER_CATEGORY,
                "the {category} category must have {} checks",
                crate::BASIC_CHECKS_PER_CATEGORY
            );
        }
    }

    /// Every check must have a distinct name.
    ///
    /// The name is the check's identity in the report, in the metrics
    /// and in the alert rules. Two checks with the same name would
    /// make one of them invisible.
    #[test]
    fn every_check_has_a_distinct_name() {
        let checks = basic_level_checks();
        let mut names: Vec<&str> = checks.iter().map(|c| c.name()).collect();
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(
            names.len(),
            before,
            "the check names must be distinct: {names:?}"
        );
    }

    /// The `network` category must actually be there.
    ///
    /// These are the checks that make the runbook's CertExpiring
    /// playbook real; if they went missing, the on-call's first
    /// command would go silent about certificates again.
    #[test]
    fn the_network_category_checks_the_certificates() {
        let checks = basic_level_checks();
        let names: Vec<&str> = checks
            .iter()
            .filter(|c| c.category() == CheckCategory::Network)
            .map(|c| c.name())
            .collect();
        assert_eq!(
            names,
            vec![
                "le_renewal_timer",
                "le_certificates_valid",
                "le_dns_credentials"
            ]
        );
    }
}
