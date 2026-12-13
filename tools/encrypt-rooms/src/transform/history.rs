use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, ensure};
use ruma::{EventId, OwnedEventId, OwnedUserId, RoomId, events::TimelineEventType};
use serde_json::{Value, json};
use tuwunel_core::utils::result::NotFound;
use tuwunel_service::Services;

use super::{
	ENCRYPTED, RELATION, RoomMigrationResult,
	pdu::{bundled_event_ids, rewrite_bundles},
	plaintext,
};
use crate::{
	MigrationOptions,
	preflight::{History, ORIGINALS, OUTLIERS, Row, TIMELINE, event_id, load_row},
};

pub(super) struct TimelineMeta {
	pub(super) sender: OwnedUserId,
	pub(super) is_state: bool,
	pub(super) is_encrypted: bool,
	pub(super) kind: TimelineEventType,
}

#[derive(Default)]
pub(super) struct HistoryIndex {
	pub(super) timeline: BTreeMap<OwnedEventId, TimelineMeta>,
	pub(super) auth: BTreeSet<OwnedEventId>,
	pub(super) needed_encrypted: BTreeSet<OwnedEventId>,
	outlier_dependencies: BTreeSet<OwnedEventId>,
}

impl HistoryIndex {
	pub(super) async fn read(
		services: &Services,
		room: &RoomId,
		history: &History,
	) -> Result<Self> {
		let server = services.globals.server_name();
		let mut index = Self::default();
		let mut plaintext_outliers = BTreeSet::new();
		for key in &history.outlier_keys {
			let row = load_row(services, OUTLIERS, key).await?;
			row.check_local(room, server)?;
			index.record_references(&row);
			if plaintext(&row.value) {
				plaintext_outliers.insert(row.pdu.event_id);
			}
		}
		for key in &history.timeline_keys {
			let row = load_row(services, TIMELINE, key).await?;
			row.check_local(room, server)?;
			index.record_references(&row);
			index.record_outlier_dependencies(&row, &plaintext_outliers);
			let pdu = row.pdu;
			let meta = TimelineMeta {
				sender: pdu.sender,
				is_state: pdu.state_key.is_some(),
				is_encrypted: row.value["type"] == ENCRYPTED,
				kind: pdu.kind,
			};
			ensure!(
				!index.timeline.contains_key(&pdu.event_id),
				"duplicate timeline event {}",
				pdu.event_id
			);
			index.timeline.insert(pdu.event_id, meta);
		}
		if !plaintext_outliers.is_empty() {
			// Match only actual plaintext outliers, not every prev/relates-to ID.
			for key in &history.outlier_keys {
				let row = load_row(services, OUTLIERS, key).await?;
				index.record_outlier_dependencies(&row, &plaintext_outliers);
			}
			index.needed_encrypted.extend(
				plaintext_outliers
					.into_iter()
					.filter(|id| index.timeline.contains_key(id)),
			);
		}
		for key in &history.original_keys {
			load_row(services, ORIGINALS, key)
				.await?
				.check_local(room, server)?;
		}
		Ok(index)
	}

	fn record_references(&mut self, row: &Row) {
		for id in &row.pdu.auth_events {
			if !self.auth.contains(id) {
				self.auth.insert(id.clone());
			}
		}
		for id in bundled_event_ids(&row.value) {
			if !self.needed_encrypted.contains(id) {
				self.needed_encrypted.insert(id.to_owned());
			}
		}
	}

	fn record_outlier_dependencies(&mut self, row: &Row, targets: &BTreeSet<OwnedEventId>) {
		if targets.is_empty() {
			return;
		}
		let content = &row.value["content"];
		let refs = row
			.pdu
			.prev_events
			.iter()
			.map(AsRef::<EventId>::as_ref)
			.chain(row.pdu.redacts.as_deref())
			.chain(event_id(&content["redacts"]).ok())
			.chain(event_id(&content[RELATION]["event_id"]).ok());
		self.outlier_dependencies.extend(
			refs.filter(|id| targets.contains(*id))
				.map(EventId::to_owned),
		);
	}
}

pub(super) async fn rewrite_outliers(
	services: &Services,
	history: &History,
	index: &HistoryIndex,
	encrypted: &BTreeMap<OwnedEventId, Value>,
	result: &mut RoomMigrationResult,
	opts: &MigrationOptions<'_>,
) -> Result<()> {
	for key in &history.outlier_keys {
		let Row { mut value, pdu } = load_row(services, OUTLIERS, key).await?;
		let id = &pdu.event_id;
		let scrubbed = plaintext(&value);
		if scrubbed {
			ensure!(
				!index.auth.contains(id),
				"non-state outlier {id} is an authorization dependency"
			);
			let replacement = if let Some(original) = index.timeline.get(id) {
				ensure!(
					original.sender == pdu.sender && !original.is_state,
					"ambiguous outlier/timeline pair {id}"
				);
				encrypted.get(id)
			} else {
				ensure!(
					!index.outlier_dependencies.contains(id)
						&& services.db["eventid_pduid"]
							.get(id)
							.await
							.present()?
							.is_none(),
					"ambiguous dependency on non-timeline outlier {id}"
				);
				None
			};
			if let Some(replacement) = replacement {
				value["type"] = json!(ENCRYPTED);
				value["content"] = replacement["content"].clone();
			} else {
				if opts.delete_unreferenced_media {
					result.removed_outlier_keys.push(key.clone());
				}
				value["content"] = json!({});
			}
			result.events.outliers_scrubbed += 1;
		}
		if rewrite_bundles(&mut value, encrypted, &mut result.events) || scrubbed {
			result.stage(OUTLIERS, key, value, opts.apply || opts.delete_unreferenced_media)?;
		}
	}
	Ok(())
}
