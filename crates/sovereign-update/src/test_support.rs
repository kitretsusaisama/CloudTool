//! Test-only `BlobVerifier` implementations.
//!
//! **V11** (`docs/plans/features/06-version-maintenance.md` §06.1.4).
//!
//! `MockUpdate` used to write artifact bytes to disk without consulting
//! any verifier, while `HttpUpdate` refused unsigned artifacts and
//! honoured the cosign verdict. A test double that skips the security
//! check is a test suite asserting a property the production path does
//! not have: the mock's tests would have gone green while the real
//! updater failed closed. Both implementations now take the same
//! `Arc<dyn BlobVerifier>` and enforce the same verdict, so this type
//! is what tests hand either one.
//!
//! It lives in the crate rather than in a single test file because two
//! integration test binaries need it, and `tests/` targets cannot see
//! `#[cfg(test)]` items of the library they link.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::verify::{BlobVerifier, SignatureMaterial};
use crate::UpdateError;

/// A verifier whose verdict a test scripts, plus a record of every
/// call so a test can assert *that* verification ran and *what* it was
/// handed — not just that the outcome was right.
#[derive(Debug, Default)]
pub struct ScriptedVerifier {
    result: Mutex<Option<Result<(), String>>>,
    calls: Mutex<Vec<(PathBuf, SignatureMaterial)>>,
}

impl ScriptedVerifier {
    /// Accept every artifact. Use only when the test is about
    /// something other than trust.
    pub fn accepting() -> Arc<Self> {
        let v = Self::default();
        *v.result.lock().unwrap() = Some(Ok(()));
        Arc::new(v)
    }

    /// Reject every artifact with a human-readable reason.
    pub fn rejecting(reason: &str) -> Arc<Self> {
        let v = Self::default();
        *v.result.lock().unwrap() = Some(Err(reason.to_string()));
        Arc::new(v)
    }

    /// A snapshot of every `(blob, material)` this verifier was asked
    /// about, in order.
    pub fn calls(&self) -> Vec<(PathBuf, SignatureMaterial)> {
        self.calls.lock().unwrap().clone()
    }

    /// How many times verification was attempted.
    pub fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl BlobVerifier for ScriptedVerifier {
    fn verify(
        &self,
        blob: &Path,
        material: &SignatureMaterial,
    ) -> Result<(), UpdateError> {
        self.calls
            .lock()
            .unwrap()
            .push((blob.to_path_buf(), material.clone()));
        match self.result.lock().unwrap().clone() {
            Some(Ok(())) => Ok(()),
            Some(Err(reason)) => Err(UpdateError::SignatureInvalid(reason)),
            None => Err(UpdateError::VerifierUnavailable("no result scripted".into())),
        }
    }
}
