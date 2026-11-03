//! Reclaims disk from Rust build output.
//!
//! [`measure::measure`] finds every Cargo target dir under a set of roots, splits their bytes
//! by layout category and hashes the shareable files that could be duplicates.
//! [`report::Summary`] turns that into totals, duplicate groups and reclaimable bytes per crate.

pub mod measure;
mod pool;
pub mod report;
mod walk;
