//! The hashing service: the only code that reads file content to identify
//! it (WP1, issue 2 in `issues.md`).
//!
//! A file is identified by [`identity::FileRef`] — a stable volume id plus
//! its NFC path relative to the volume root — and checked for change by its
//! [`identity::FileStat`] (size + mtime). Results are computed in stages and
//! stored in [`store::Store`], so no file is ever hashed twice while it is
//! unchanged:
//!
//! | Stage | Reads | Produces |
//! |---|---|---|
//! | stat | metadata only | size, mtime, file id |
//! | shallow | headers + first 64 KB of image data | [`extract::ShallowRecord`] |
//! | full | every byte, once | [`extract::FullRecord`] (whole-file + image-data digests) |
//! | decoded | full decode (on demand) | perceptual data for the Similar tab |
//!
//! Proving two files identical compares stored full digests; nothing is
//! re-read.

pub(crate) mod diagnostics;
pub mod digest;
// Private: only the service reads file content to identify it. Outside
// `hashing` the compiler rejects any call to the extractors.
mod extract;
pub mod identity;
pub mod legacy;
pub mod moves;
pub mod service;
pub mod share;
pub mod store;

pub use digest::Digest;
pub use extract::{FullRecord, ShallowRecord, SHALLOW_PREFIX};
pub use service::{HashService, Proof, ServiceError};
pub(crate) mod volumes;
