//! Read-only legacy share inspection (F-053).
//!
//! The module implements the assumed v1 Desktop/comms layout documented in
//! `docs/legacy-protocol.md` (S10-O1). It reads a synthetic or operator-chosen
//! share, never writes to it, opens no journal, contacts no daemon and owns no
//! migration (S10-R1). Only `inventory` is exposed.

pub mod inventory;
pub mod protocol;
pub mod share;

pub use inventory::inventory;
