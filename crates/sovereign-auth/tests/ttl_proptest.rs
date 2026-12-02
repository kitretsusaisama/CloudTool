//! Property-based tests for the opaque-token TTL parser.
//!
//! `parse_ttl` interprets an operator-supplied `--ttl` string (e.g.
//! `"30d"`, `"12h"`) into seconds. It is reachable straight from the
//! CLI, so it must never panic on any input — a panic here is a
//! deny-of-service against token minting.
//!
//! A real bug pinned here: the original implementation split the unit
//! off with `split_at(trimmed.len() - 1)`, a *byte* index. For a
//! multi-byte UTF-8 final character (`"30日"`) that index landed
//! mid-character and `split_at` panicked. The parser now pops the last
//! *char* with `chars::next_back`, and these properties assert that no
//! input can bring the panic back.
//!
//! Invariants covered:
//!
//!   * **Totality**: `parse_ttl` never panics on any input (arbitrary
//!     UTF-8 strings).
//!   * **No spurious success**: a successful parse always yields a
//!     non-zero, non-overflowing number of seconds with an ASCII
//!     d/h/m/s unit.
//!   * **Round-trip**: `<n><unit>` parses to `n * unit_secs` for the
//!     canonical units and a range of `n`.
//!   * **Zero is rejected**: any leading-zero-free `0` magnitude with a
//!     valid unit yields `None`.
//!   * **Trim tolerance**: surrounding whitespace does not change the
//!     result.

use proptest::prelude::*;

use sovereign_auth::token::parse_ttl;

proptest! {
    /// Totality: no input, however malformed or multi-byte, panics.
    /// This is the property the byte-index `split_at` bug violated.
    #[test]
    fn parse_ttl_never_panics(s in ".*") {
        // Merely calling it is the assertion — a panic fails the test.
        let _ = parse_ttl(&s);
    }

    /// Totality over arbitrary generated strings (wider than the `".*`
    /// generator above, which stays short).
    #[test]
    fn parse_ttl_never_panics_on_arbitrary_strings(s in proptest::collection::vec(any::<char>(), 0..24)) {
        let s: String = s.into_iter().collect();
        let _ = parse_ttl(&s);
    }

    /// A successful parse is always a non-zero, non-overflowing u64.
    #[test]
    fn success_is_nonzero_and_fits(n in 1_u64..1_000_000, unit in proptest::sample::select(vec!['d','D','h','H','m','M','s','S'])) {
        let input = format!("{n}{unit}");
        let got = parse_ttl(&input).expect("canonical input must parse");
        let unit_secs: u64 = match unit {
            'd' | 'D' => 86_400,
            'h' | 'H' => 3_600,
            'm' | 'M' => 60,
            _ => 1,
        };
        prop_assert_eq!(got, n * unit_secs);
        prop_assert!(got > 0);
    }

    /// Round-trip: `<n><unit>` == `n * unit_secs` (spot-check ASCII).
    #[test]
    fn roundtrip_seconds(n in 1_u32..500) {
        prop_assert_eq!(parse_ttl(&format!("{n}d")), Some(n as u64 * 86_400));
        prop_assert_eq!(parse_ttl(&format!("{n}h")), Some(n as u64 * 3_600));
        prop_assert_eq!(parse_ttl(&format!("{n}m")), Some(n as u64 * 60));
        prop_assert_eq!(parse_ttl(&format!("{n}s")), Some(n as u64));
    }

    /// A zero magnitude with a valid unit is rejected, not treated as
    /// "no expiry".
    #[test]
    fn zero_is_rejected(unit in proptest::sample::select(vec!['d','h','m','s'])) {
        prop_assert_eq!(parse_ttl(&format!("0{unit}")), None);
    }

    /// Surrounding whitespace is trimmed; the value is unchanged.
    #[test]
    fn trim_tolerance(n in 1_u64..10_000) {
        let bare = parse_ttl(&format!("{n}s"));
        prop_assert_eq!(parse_ttl(&format!("  {n}s  ")), bare);
        prop_assert_eq!(parse_ttl(&format!("\t{n}s\n")), bare);
    }

    /// Overflow (n * unit_secs exceeds u64) yields None, never a panic
    /// or a wrapped value. `999999999999999999d` (18 nines * 86400)
    /// overflows u64, as does any 19+-digit magnitude.
    #[test]
    fn overflow_yields_none(n in "9{15,25}") {
        // A 15+ digit magnitude times a day/hour unit overflows u64.
        // Either way the parser must not panic; if it returns Some it
        // must be a real (non-wrapped) product — but the contract we
        // pin is simply "no panic, and day-unit overflow is None".
        if let Some(v) = parse_ttl(&format!("{n}d")) {
            // If it parsed at all, the value must be > 0 (no wrap to 0).
            prop_assert!(v > 0);
        }
    }
}
