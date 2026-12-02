use bollard::network::CreateNetworkOptions;
use bollard::Docker;
use sovereign_core::domain::{AppId, NetworkPolicy};
use sovereign_core::error::AppError;
use std::collections::HashMap;
use tracing::{debug, info};

/// Derive a collision-resistant per-app Docker network name. The previous
/// eight-hex-character prefix had only 32 bits of identity and could cause two
/// apps to share a bridge network; new networks use the complete AppId.
pub fn app_network_name(app_id: AppId) -> String {
    format!("sov-{app_id}")
}

const NETWORK_MANAGED_LABEL: &str = "io.sovereign.managed";
const NETWORK_APP_LABEL: &str = "io.sovereign.app-id";

/// Validate the daemon's observed network ownership and isolation against the
/// requested policy. Missing label/Internal evidence is never treated as a
/// successful match.
fn validate_network_observation(
    internal: Option<bool>,
    labels: Option<&HashMap<String, String>>,
    app_id: AppId,
    policy: &NetworkPolicy,
) -> Result<(), AppError> {
    match policy {
        NetworkPolicy::Isolated if internal == Some(true) => {}
        NetworkPolicy::Isolated => return Err(AppError::unsupported(
            "existing per-app Docker network is not authoritatively verified as internal; refusing to attach workload",
        )),
        NetworkPolicy::Egress { .. } => return Err(AppError::unsupported(
            "Docker egress allowlists require host firewall enforcement and readback; refusing broad network access",
        )),
    }
    let labels = labels.ok_or_else(|| AppError::unsupported(
        "existing per-app Docker network has no verifiable Sovereign ownership labels",
    ))?;
    let expected_app_id = app_id.to_string();
    if labels.get(NETWORK_MANAGED_LABEL).map(String::as_str) != Some("true")
        || labels.get(NETWORK_APP_LABEL).map(String::as_str) != Some(expected_app_id.as_str())
    {
        return Err(AppError::unsupported(
            "existing per-app Docker network ownership labels do not match this app; refusing network reuse",
        ));
    }
    Ok(())
}

/// Create or ensure the per-app bridge network exists.
///
/// This path is intentionally fail-closed. Docker bridge networks cannot
/// express a CIDR/port egress allowlist; until nftables enforcement/readback
/// exists, only an `internal` isolated network is supported. A daemon error,
/// missing `Internal` evidence, or incompatible existing network is returned
/// to the caller; the adapter never falls back to Docker's unrestricted bridge.
pub async fn ensure_app_network(
    docker: &Docker,
    app_id: AppId,
    policy: &NetworkPolicy,
) -> Result<String, AppError> {
    let name = app_network_name(app_id);
    if matches!(policy, NetworkPolicy::Egress { .. }) {
        return Err(AppError::unsupported(
            "Docker egress allowlists require host firewall enforcement and readback; refusing broad network access",
        ));
    }

    match docker.inspect_network::<String>(&name, None).await {
        Ok(network) => {
            validate_network_observation(network.internal, network.labels.as_ref(), app_id, policy)?;
            debug!(app_id = %app_id, network = %name, "reusing policy-verified app network");
            return Ok(name);
        }
        Err(inspect_error) => {
            // An inspect failure can mean the network does not yet exist, but
            // can also mean the daemon is unhealthy. Try create once; if that
            // also fails, surface both errors rather than weakening isolation.
            let opts = CreateNetworkOptions {
                name: name.clone(),
                driver: "bridge".to_string(),
                internal: true,
                attachable: true,
                check_duplicate: true,
                labels: HashMap::from([
                    (NETWORK_MANAGED_LABEL.to_string(), "true".to_string()),
                    (NETWORK_APP_LABEL.to_string(), app_id.to_string()),
                ]),
                ..Default::default()
            };
            match docker.create_network(opts).await {
                Ok(_) => {
                    // Verify the committed daemon state instead of trusting
                    // the create acknowledgement alone.
                    let observed = docker.inspect_network::<String>(&name, None).await
                        .map_err(|readback_error| AppError::upstream(format!(
                            "Docker created app network '{name}' but authoritative readback failed: {readback_error}"
                        )))?;
                    validate_network_observation(observed.internal, observed.labels.as_ref(), app_id, policy)?;
                    info!(app_id = %app_id, network = %name, internal = true, "created and verified isolated app network");
                    Ok(name)
                }
                Err(create_error) => {
                    // A concurrent creator may have won the race. Reuse only
                    // if its network satisfies the exact isolation policy.
                    match docker.inspect_network::<String>(&name, None).await {
                        Ok(observed) => {
                            validate_network_observation(observed.internal, observed.labels.as_ref(), app_id, policy)?;
                            debug!(app_id = %app_id, network = %name, "reused concurrently created policy-verified app network");
                            Ok(name)
                        }
                        Err(readback_error) => Err(AppError::upstream(format!(
                            "Docker app-network inspect failed ({inspect_error}); create failed ({create_error}); final readback failed ({readback_error})"
                        ))),
                    }
                }
            }
        }
    }
}

/// Remove the per-app network on app teardown.
pub async fn remove_app_network(docker: &Docker, app_id: AppId) -> Result<(), AppError> {
    let name = app_network_name(app_id);
    if let Err(e) = docker.remove_network(&name).await {
        debug!(network = %name, error = %e, "network remove skipped or already removed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned_labels(app_id: AppId) -> HashMap<String, String> {
        HashMap::from([
            (NETWORK_MANAGED_LABEL.to_string(), "true".to_string()),
            (NETWORK_APP_LABEL.to_string(), app_id.to_string()),
        ])
    }

    #[test]
    fn isolated_network_requires_internal_readback_and_exact_ownership() {
        let app_id = AppId::generate();
        let labels = owned_labels(app_id);
        assert!(validate_network_observation(Some(true), Some(&labels), app_id, &NetworkPolicy::Isolated).is_ok());
        assert!(validate_network_observation(Some(false), Some(&labels), app_id, &NetworkPolicy::Isolated).is_err());
        assert!(validate_network_observation(None, Some(&labels), app_id, &NetworkPolicy::Isolated).is_err());
        assert!(validate_network_observation(Some(true), None, app_id, &NetworkPolicy::Isolated).is_err());
        let other_app = AppId::generate();
        let other_labels = owned_labels(other_app);
        assert!(validate_network_observation(Some(true), Some(&other_labels), app_id, &NetworkPolicy::Isolated).is_err());
    }

    #[test]
    fn egress_policy_is_rejected_without_host_firewall_enforcement() {
        let app_id = AppId::generate();
        let labels = owned_labels(app_id);
        let policy = NetworkPolicy::Egress { allow: Vec::new() };
        assert!(validate_network_observation(Some(false), Some(&labels), app_id, &policy).is_err());
    }

    #[test]
    fn network_name_contains_the_full_app_identity() {
        let app_id = AppId::generate();
        assert_eq!(app_network_name(app_id), format!("sov-{app_id}"));
    }
}
