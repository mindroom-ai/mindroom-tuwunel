//! Reconstructs state from stored layers without consulting the live cache.

use std::collections::BTreeSet;

use tuwunel_core::{Result, implement};

use super::Service;
use crate::{
	integrity::short_ids::state::{Diff, layer},
	rooms::short::ShortStateHash,
};

/// Reads the chain newest first, stopping before a previously validated layer.
/// Missing, malformed, overlapping, or cyclic layers return `None`.
#[implement(Service)]
pub(in crate::rooms) async fn checked_diff_chain(
	&self,
	shortstatehash: ShortStateHash,
	validated: impl Fn(ShortStateHash) -> bool,
) -> Result<Option<Vec<(ShortStateHash, Diff)>>> {
	let mut chain = Vec::new();
	let mut visited = BTreeSet::new();
	let mut next = Some(shortstatehash);
	while let Some(hash) = next.filter(|&hash| !validated(hash)) {
		if !visited.insert(hash) {
			return Ok(None);
		}
		let Some(diff) = layer(&self.services.db, hash).await? else {
			return Ok(None);
		};
		if !diff.added.is_disjoint(&diff.removed) {
			return Ok(None);
		}
		next = diff.parent;
		chain.push((hash, diff));
	}
	Ok(Some(chain))
}
