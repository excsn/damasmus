use super::key::{Digests, Direct};
use super::wrapper::Context;
use crate::measure::Digest;

/// File digests for one invocation.
pub fn digests(_ctx: &Context) -> Box<dyn Digests> {
  Box::new(Direct)
}

/// Tells the server about a lookup's outcome.
pub fn notify(_ctx: &Context, _key: &Digest, _hit: bool) {}
