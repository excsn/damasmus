//! Reclaims disk from Rust build output.
//!
//! [`measure::measure`] finds every Cargo target dir under a set of roots, splits their bytes
//! by layout category and hashes the shareable files that could be duplicates.
//! [`report::Summary`] turns that into totals, duplicate groups and reclaimable bytes per crate.
//! [`dedup::dedup`] replaces duplicates with copy-on-write clones of one kept copy and
//! [`prune::prune`] removes stale incremental compilation state.

pub mod cache;
pub mod clone;
pub mod config;
pub mod dedup;
mod flock;
pub mod install;
pub mod journal;
pub mod measure;
pub mod memo;
mod pool;
pub mod prune;
pub mod report;
pub mod server;
pub mod service;
pub mod space;
mod walk;
