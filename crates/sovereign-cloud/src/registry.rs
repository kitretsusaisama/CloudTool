//! The provider registry. The CLI holds one of these and uses
//! `for_shorthand` to look up the right adapter for a
//! `sovereign cloud <shorthand>:...` command.

use std::collections::HashMap;
use std::sync::Arc;

use secrecy::SecretString;
use sovereign_core::ports::cloud::CloudProvider;

pub type CredentialResolver = Arc<dyn Fn(&str) -> Option<SecretString> + Send + Sync>;

use crate::bare::BareProvider;

#[cfg(feature = "aws")]
use crate::aws::AwsProvider;
#[cfg(feature = "azure")]
use crate::azure::AzureProvider;
#[cfg(feature = "digitalocean")]
use crate::digitalocean::DoProvider;
#[cfg(feature = "gcp")]
use crate::gcp::GcpProvider;
#[cfg(feature = "hetzner")]
use crate::hetzner::HetznerProvider;
#[cfg(feature = "linode")]
use crate::linode::LinodeProvider;
#[cfg(feature = "oracle")]
use crate::oracle::OracleProvider;

/// The set of cloud providers the current binary supports.
/// Built at startup in `main` from the enabled features.
#[derive(Default)]
pub struct ProviderRegistry {
    providers: HashMap<&'static str, Arc<dyn CloudProvider>>,
}

impl ProviderRegistry {
    /// Build a registry with default providers and no credential resolver.
    pub fn with_defaults() -> Self {
        Self::with_resolver(None)
    }

    /// Build a registry with default providers and an optional credential resolver.
    pub fn with_resolver(resolver: Option<CredentialResolver>) -> Self {
        let mut r = Self::default();
        r.register(Arc::new(BareProvider));
        #[cfg(feature = "hetzner")]
        {
            let hetzner = if let Some(res) = resolver {
                HetznerProvider::with_resolver(res)
            } else {
                HetznerProvider::new()
            };
            r.register(Arc::new(hetzner));
        }
        #[cfg(feature = "aws")]
        r.register(Arc::new(AwsProvider::new()));
        #[cfg(feature = "azure")]
        r.register(Arc::new(AzureProvider::new()));
        #[cfg(feature = "gcp")]
        r.register(Arc::new(GcpProvider::new()));
        #[cfg(feature = "digitalocean")]
        r.register(Arc::new(DoProvider::new()));
        #[cfg(feature = "oracle")]
        r.register(Arc::new(OracleProvider::new()));
        #[cfg(feature = "linode")]
        r.register(Arc::new(LinodeProvider::new()));
        r
    }

    /// Register a custom provider. Used by tests and by future
    /// provider adapters that are composed by the application.
    pub fn register(&mut self, p: Arc<dyn CloudProvider>) {
        self.providers.insert(p.shorthand(), p);
    }

    /// Look up a provider by shorthand. Returns `None` if the
    /// binary was not built with the right feature flag.
    pub fn for_shorthand(&self, shorthand: &str) -> Option<Arc<dyn CloudProvider>> {
        self.providers.get(shorthand).cloned()
    }

    /// All registered shorthands, sorted alphabetically. Used
    /// by `sovereign cloud ls` to render the table.
    pub fn shorthands(&self) -> Vec<&'static str> {
        let mut v: Vec<&'static str> = self.providers.keys().copied().collect();
        v.sort();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_include_bare() {
        let r = ProviderRegistry::with_defaults();
        assert!(r.for_shorthand("bare").is_some());
    }

    #[test]
    fn shorthands_are_sorted() {
        let r = ProviderRegistry::with_defaults();
        let s = r.shorthands();
        let mut sorted = s.clone();
        sorted.sort();
        assert_eq!(s, sorted);
    }
}
