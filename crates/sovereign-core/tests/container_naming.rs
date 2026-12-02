//! Pins the container-naming contract.
//!
//! `ports::container_name` is the single source of the format
//! `sovereign-<app_id>-<deployment_id>`. Deploy creates a container
//! under that name; rollback, the auto-rollback prober and
//! `sovereign logs` look it up again afterwards. These tests assert the
//! *exact* string with literals, so the call sites can share the
//! function (and therefore cannot drift apart from each other) while a
//! change to the function itself still fails loudly here.

use sovereign_core::domain::{AppId, DeploymentId};
use sovereign_core::ports::container_name;

fn app(id: u8) -> AppId {
    AppId::from_bytes([id; 16])
}

fn dep(id: u8) -> DeploymentId {
    DeploymentId::from_bytes([id; 16])
}

#[test]
fn container_name_matches_the_documented_format_exactly() {
    // A `Uuid` rendered in hyphenated form, so the whole expected
    // string is knowable ahead of time. Changing the separator, the
    // field order or the prefix fails here.
    assert_eq!(
        container_name(app(1), dep(2)),
        "sovereign-01010101-0101-0101-0101-010101010101-\
         02020202-0202-0202-0202-020202020202"
    );
}

#[test]
fn name_starts_with_the_sovereign_prefix() {
    assert!(container_name(app(1), dep(2)).starts_with("sovereign-"));
}

#[test]
fn app_and_deployment_both_appear_in_order() {
    let name = container_name(app(3), dep(4));
    let app_pos = name.find("03030303").expect("app id must appear");
    let dep_pos = name.find("04040404").expect("deployment id must appear");
    assert!(app_pos < dep_pos, "app id must come before deployment id");
}

#[test]
fn deployment_id_disambiguates_concurrent_deploys() {
    // The stated reason the name is per-deployment: two deploys of the
    // same app must not collide on the daemon.
    let a = container_name(app(1), dep(5));
    let b = container_name(app(1), dep(6));
    assert_ne!(a, b, "same app, different deployments must differ");
}

#[test]
fn same_ids_always_produce_the_same_name() {
    // Rollback and log streaming build the name long after deploy did;
    // it has to be a pure function of the two ids.
    assert_eq!(
        container_name(app(9), dep(8)),
        container_name(app(9), dep(8))
    );
}

#[test]
fn name_is_a_valid_docker_container_name() {
    // Docker rejects names outside `[a-zA-Z0-9][a-zA-Z0-9_.-]+`. If the
    // format ever gained a space, a slash or an uppercase-only prefix
    // problem, this would only surface at `docker create` time.
    let name = container_name(app(0xab), dep(0xcd));
    let first = name.chars().next().expect("non-empty");
    assert!(
        first.is_ascii_alphanumeric(),
        "name must start alphanumeric, got {first:?}"
    );
    assert!(
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "name contains a character Docker will reject: {name:?}"
    );
}
