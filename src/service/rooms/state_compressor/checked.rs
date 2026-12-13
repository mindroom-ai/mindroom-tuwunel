//! Reconstructs state from stored layers without consulting the live cache.

use std::{collections::BTreeSet, sync::Arc};

use tuwunel_core::{Err, Result, implement};

use super::{Service, ShortStateInfoVec, StateDiff, materialize_frame};
use crate::{
	integrity::short_ids::state::{Diff, layer},
	rooms::short::ShortStateHash,
};

/// Reads the chain newest first; missing, malformed, or cyclic layers return `None`.
#[implement(Service)]
pub(in crate::rooms) async fn checked_diff_chain(
	&self,
	shortstatehash: ShortStateHash,
) -> Result<Option<Vec<(ShortStateHash, Diff)>>> {
	let mut chain = Vec::new();
	let mut visited = BTreeSet::new();
	let mut next = Some(shortstatehash);
	while let Some(hash) = next {
		if !visited.insert(hash) {
			return Ok(None);
		}
		let Some(diff) = layer(&self.services.db, hash).await? else {
			return Ok(None);
		};
		next = diff.parent;
		chain.push((hash, diff));
	}
	Ok(Some(chain))
}

/// Rebuilds checked parent frames for deriving a departure snapshot.
#[implement(Service)]
pub(in crate::rooms) async fn load_shortstatehash_info_checked(
	&self,
	shortstatehash: ShortStateHash,
) -> Result<ShortStateInfoVec> {
	let Some(chain) = self.checked_diff_chain(shortstatehash).await? else {
		return Err!(Database("Damaged state snapshot {shortstatehash}"));
	};
	let mut frames = Vec::with_capacity(chain.len());
	for (hash, Diff { parent, added, removed }) in chain.into_iter().rev() {
		let diff = StateDiff {
			parent,
			added: Arc::new(added),
			removed: Arc::new(removed),
		};
		frames.push(materialize_frame(hash, diff, frames.last()));
	}
	Ok(frames)
}
