//! Cloud and bare-metal provider adapters for Sovereign V1.0.
//!
//! Sovereign runs on a single V0 box. In V1, the control plane
//! orchestrates apps across many worker boxes; this crate holds
//! the adapters that talk to the various cloud APIs (and the
//! `BareProvider` for boxes the operator already has SSH access
//! to).
//!
//! Each provider implements `sovereign_core::ports::cloud::CloudProvider`.
//! The CLI holds an `Arc<dyn CloudProvider>` keyed by shorthand
//! (`aws`, `hetzner`, `bare`, ...). The default binary
//! (`default = ["bare", "hetzner"]`) is small; power users
//! compile with `--features full` to get all 7 clouds.
//!
//! The seven providers and their shorthand constants live in
//! `sovereign_core::ports::cloud`:
//!
//! | Shorthand  | Provider        | Feature flag  |
//! |------------|-----------------|---------------|
//! | `bare`     | BareProvider    | always on     |
//! | `hetzner`  | HetznerProvider | `hetzner`     |
//! | `aws`      | AwsProvider     | `aws`         |
//! | `azure`    | AzureProvider   | `azure`       |
//! | `gcp`      | GcpProvider     | `gcp`         |
//! | `do`       | DoProvider      | `digitalocean`|
//! | `oracle`   | OracleProvider  | `oracle`      |
//! | `linode`   | LinodeProvider  | `linode`      |

pub mod bare;
pub mod hetzner;

#[cfg(feature = "aws")]
pub mod aws;
#[cfg(feature = "azure")]
pub mod azure;
#[cfg(feature = "digitalocean")]
pub mod digitalocean;
#[cfg(feature = "gcp")]
pub mod gcp;
#[cfg(feature = "linode")]
pub mod linode;
#[cfg(feature = "oracle")]
pub mod oracle;

pub mod registry;

pub use bare::BareProvider;
pub use registry::{CredentialResolver, ProviderRegistry};
