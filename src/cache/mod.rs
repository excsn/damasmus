//! The rustc cache: `damasmus` as Cargo's `RUSTC_WRAPPER`.
//!
//! [`wrapper::run`] works out a key for each cacheable invocation, restores the outputs from
//! the [`store::Store`] on a hit and runs rustc and stores its outputs on a miss.

pub mod args;
pub mod client;
pub mod explain;
pub mod incremental;
pub mod key;
mod log;
pub mod protocol;
pub mod shadow;
pub mod stats;
pub mod store;
pub mod telemetry;
pub mod wrapper;
