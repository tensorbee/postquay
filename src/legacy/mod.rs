//! Legacy share inspection and the single-writer adapter (F-053, F-054).
//!
//! The module implements the assumed v1 Desktop/comms layout documented in
//! `docs/legacy-protocol.md` (S10-O1). F-053 is the read-only inventory; F-054
//! adds the attachment, ingest and publish adapter. The adapter writes only
//! inside its own role directory and never opens a peer role directory for
//! writing (S10-R3).

pub mod adapter;
pub mod cutover;
pub mod import;
pub mod inventory;
pub mod protocol;
pub mod share;
pub mod writer;

pub use adapter::{LegacyRuntime, feature_value};
pub use inventory::inventory;
