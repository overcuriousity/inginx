//! Holds requests for backends with a concurrency limit and decides which
//! goes next: as many in a row as possible for the model already in VRAM,
//! fair between keys by the compute time they used.

mod ledger;
mod pick;

pub use ledger::Ledger;
pub use pick::{pick, Snapshot, Waiting};
