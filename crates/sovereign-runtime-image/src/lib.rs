//! OCI image identity, metadata validation and a durable content-addressed store.
//!
//! This crate deliberately separates immutable content from mutable names:
//! manifests, configs and layers are stored by verified digest, while tags are
//! references in a small atomically replaced index. Runtime admission should
//! use an [`ImageRecord`] resolved from a digest-pinned [`ImageReference`].

#![forbid(unsafe_op_in_unsafe_fn)]
#![deny(missing_docs)]

mod digest;
mod oci;
mod reference;
mod store;

pub use digest::{Digest, DigestError};
pub use oci::{ImageConfig, ImageManifest, ImagePlatform, ImageRuntimeConfig, OciDescriptor, OciIndex, RootfsConfig};
pub use reference::{ImageReference, ReferenceError};
pub use store::{BlobIngestReport, ImageRecord, ImageStore, ImageStoreError, ImageStoreStatus, StoreOptions};

/// Metadata schema version persisted by this crate.
pub const IMAGE_INDEX_SCHEMA_VERSION: u32 = 1;
