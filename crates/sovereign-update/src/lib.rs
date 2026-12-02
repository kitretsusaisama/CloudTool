#![allow(missing_docs)]

pub mod http_update;
pub mod mock_update;
pub mod test_support;
pub mod verify;

pub use http_update::HttpUpdate;
pub use mock_update::MockUpdate;
pub use test_support::ScriptedVerifier;
pub use verify::{BlobVerifier, CosignCli, SignatureMaterial, TrustRoot, VerifyPolicy};

pub use sovereign_core::ports::{
    update::ReleaseArtifact, Release, Sha256, UpdateChannel, UpdateError, UpdatePort, UpdateRecord,
    Version,
};
