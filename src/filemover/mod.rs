//! Moving, copying and organizing media files on disk.
//!
//! Every move or copy is a journaled event of the hashing service
//! ([`crate::hashing::HashService::move_file`]), which goes through
//! [`safe_fs`]: copies are verified before a source is removed (by hash
//! unless a backup move explicitly requests a size check),
//! destinations are never overwritten, and name collisions are resolved by
//! [`naming`]. Nothing here hashes a file to identify it: duplicates are
//! nominated and proven by the hashing service.
//!
//! The submodules are grouped by workflow; their public items are re-exported
//! here so callers use `crate::filemover::...` regardless of where an item
//! lives.

pub mod backups;
mod consolidate;
mod dates;
mod dedupe;
mod duplicates;
mod error;
mod journal;
mod library;
mod naming;
mod organize;
mod outcome;
mod purgatory;
mod rehome;
pub(crate) mod safe_fs;
mod similar;
pub(crate) mod similar_review;
#[cfg(test)]
mod test_support;
mod transfer;

pub(crate) use consolidate::consolidate_named;
pub use consolidate::{
    consolidate_events, default_event_purgatory, preview_consolidate_events, ConsolidationEntry,
    ConsolidationOutcome, ConsolidationPlan,
};
pub use dates::{destination_for, render_date_folder};
pub use dedupe::{find_duplicates, merge_dirs, relocate_tree};
pub use error::FileMoverError;
pub use library::{
    default_purgatory, merge_libraries, preview_merge, DuplicateGroup, MergeOutcome, MergePlan,
    MovePlan,
};
pub use organize::{organize_by_date, organize_into_destination, OrganizeOutcome};
pub use outcome::{BatchOutcome, PurgatoryOutcome, RehomeOutcome, TransferOutcome};
pub use purgatory::{move_to_purgatory, purge_proven_duplicates, SIMILAR_CANDIDATE};
pub use rehome::{plan_rehome, rehome_verified, RehomePlan};
pub use safe_fs::TransferError;
pub use similar::{
    apply_similar_decisions, swap_better_copies, DecisionOutcome, SimilarDecision, SwapOutcome,
};
pub use transfer::{transfer_dated, transfer_files, transfer_originals, CopyOutcome};

/// Whether a transfer keeps the source (`Copy`) or removes it once the
/// destination is verified (`Move`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Move,
    Copy,
}

/// How [`find_duplicates`] decides two files are the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicateStrategy {
    /// Identical bytes.
    ExactHash,
    /// Identical encoded image data (metadata ignored), falling back to the
    /// whole file when the format is not recognized.
    ImageData,
}

pub use crate::Progress;
