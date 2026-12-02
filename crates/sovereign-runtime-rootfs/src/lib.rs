//! Secure extraction and durable storage of OCI filesystem layers.
//!
//! Image blobs are verified by `sovereign-runtime-image` before extraction.
//! This crate applies additional bounds to decompression and archive parsing,
//! implements OCI whiteouts, publishes a layer only after the extracted tree is
//! synchronized, and assembles per-workload OverlayFS mounts. This crate is
//! Linux-only because its extraction and mount implementation relies on Linux
//! descriptor and filesystem interfaces (O_PATH, syncfs and OverlayFS).

#![cfg(target_os = "linux")]
#![deny(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]

mod layer;
mod mount;
mod overlay;
mod ownership;
mod rootfs_store;
mod path;
mod store;

pub use layer::{LayerLimits, LayerMediaType, LayerUnpackReport, LayerWhiteout, unpack_verified_layer};
pub use mount::{prepare_mount_namespace, MountNamespaceError, MountNamespacePlan, MountNamespaceProbeReport, PreparedMountNamespacePlan, VolumeMountSpec};
pub use ownership::{OwnershipMap, OwnershipMapError};
pub use rootfs_store::{RootfsLimits, RootfsMarker, RootfsStore, RootfsStoreError};
pub use overlay::{OverlayLayout, OverlayLayoutError, OverlayMount, build_overlay_layout, escape_overlay_mount_path};
pub use store::{LayerMarker, LayerStore, LayerStoreError, LayerStoreStatus};

/// Version of the on-disk layer marker and extraction semantics.
pub const LAYER_FORMAT_VERSION: u32 = 2;
