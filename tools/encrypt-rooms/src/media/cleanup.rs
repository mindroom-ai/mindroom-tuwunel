use std::{
	collections::{BTreeMap, BTreeSet},
	pin::pin,
};

use anyhow::{Result, ensure};
use futures::TryStreamExt;
use ruma::OwnedMxcUri;
use serde_json::Value;
use tuwunel_core::utils::result::NotFound;
use tuwunel_service::Services;
use zeroize::Zeroizing;

use super::{MXC, has_media_file, is_encrypted_file_object, is_sidecar, local_mxc, read_local};
use crate::preflight::{
	FINALISED_DELAYS, ORIGINALS, OUTLIERS, PENDING_DELAYS, TIMELINE, json_row, load_row,
};

#[derive(Default, serde::Serialize)]
pub struct MediaDeleteReport {
	pub eligible: Vec<String>,
	pub deleted: Vec<String>,
	pub retained: Vec<String>,
}

/// An overlay for the reference scan: replacements and tombstones from the
/// planned PDU/scrub batch, so a failed scan cannot cause a partial migration.
pub(crate) type Overlay<'a> = BTreeMap<(&'static str, &'a [u8]), Option<&'a [u8]>>;

struct ReferenceScan<'a> {
	services: &'a Services,
	// Without a candidate filter, collect plaintext local MXCs from removed rows.
	candidates: Option<&'a BTreeSet<String>>,
	found: &'a mut BTreeSet<String>,
	sidecars: BTreeSet<String>,
}

impl ReferenceScan<'_> {
	fn record(&mut self, s: &str) {
		for mxc in MXC.find_iter(s).map(|m| m.as_str()) {
			if self
				.candidates
				.map_or_else(|| local_mxc(self.services, mxc), |set| set.contains(mxc))
			{
				self.found.insert(mxc.to_owned());
			}
		}
	}

	async fn inspect(&mut self, value: &Value, depth: usize) -> Result<()> {
		ensure!(depth <= 128, "media references are nested too deeply");
		match value {
			| Value::String(s) => self.record(s),
			| Value::Array(items) =>
				for child in items {
					Box::pin(self.inspect(child, depth + 1)).await?;
				},
			| Value::Object(_) if is_encrypted_file_object(value) => {
				if self.candidates.is_some()
					&& let Some(url) = value["url"].as_str()
				{
					self.record(url);
				}
			},
			| Value::Object(fields) => {
				if is_sidecar(value)
					&& let Some(url) = value["url"].as_str()
					&& local_mxc(self.services, url)
					&& self.sidecars.insert(url.to_owned())
				{
					let bytes = Zeroizing::new(read_local(self.services, url).await?);
					let content = json_row("long-text sidecar", &bytes)?;
					Box::pin(self.inspect(&content, depth + 1)).await?;
				}
				for (key, child) in fields {
					self.record(key);
					Box::pin(self.inspect(child, depth + 1)).await?;
				}
			},
			| _ => {},
		}
		Ok(())
	}
}

pub(crate) async fn inventory_removed_media<'a>(
	services: &Services,
	removed: impl IntoIterator<Item = (&'static str, &'a [u8])>,
	old_mxcs: &mut BTreeSet<String>,
) -> Result<()> {
	let mut scan = ReferenceScan {
		services,
		candidates: None,
		found: old_mxcs,
		sidecars: BTreeSet::new(),
	};
	for (column, key) in removed {
		let row = load_row(services, column, key).await?;
		scan.inspect(
			if column == OUTLIERS {
				&row.value["content"]
			} else {
				&row.value
			},
			0,
		)
		.await?;
	}
	Ok(())
}

pub(crate) async fn plan_deletions(
	services: &Services,
	old_mxcs: &BTreeSet<String>,
	overlay: Overlay<'_>,
	mut protected: BTreeSet<String>,
) -> Result<MediaDeleteReport> {
	let mut report = MediaDeleteReport::default();
	if old_mxcs.is_empty() {
		return Ok(report);
	}
	let mut references = ReferenceScan {
		services,
		candidates: Some(old_mxcs),
		found: &mut protected,
		sidecars: BTreeSet::new(),
	};
	for column in [TIMELINE, ORIGINALS, OUTLIERS, PENDING_DELAYS, FINALISED_DELAYS] {
		let mut scan = pin!(services.db[column].raw_stream());
		while let Some((key, bytes)) = scan.try_next().await? {
			if let Some(bytes) = overlay
				.get(&(column, key))
				.copied()
				.unwrap_or(Some(bytes))
			{
				references
					.inspect(&json_row(column, bytes)?, 0)
					.await?;
			}
		}
	}
	// Non-PDU values may be plain text or binary; neither requires valid JSON.
	// Match literal candidates even when a binary field has no text delimiter.
	// Some families (notably the legacy url_previews) may not exist.
	let candidate_lengths: BTreeSet<_> = old_mxcs.iter().map(String::len).collect();
	for column in [
		"userid_avatarurl",
		"useridprofilekey_value",
		"roomuserdataid_accountdata",
		"url_preview",
		"url_previews",
		"roomid_spacehierarchy",
		"userroomid_invitestate",
		"userroomid_knockedstate",
		"userroomid_leftstate",
	] {
		let Some(map) = services.db.open_cf(column)? else {
			continue;
		};
		let mut scan = pin!(map.raw_stream());
		while let Some((_, bytes)) = scan.try_next().await? {
			let text = String::from_utf8_lossy(bytes);
			for (start, _) in text.match_indices("mxc://") {
				let suffix = &text[start..];
				for &len in candidate_lengths.range(..=suffix.len()) {
					if let Some(url) = suffix.get(..len)
						&& old_mxcs.contains(url)
					{
						protected.insert(url.to_owned());
					}
				}
			}
		}
	}
	for url in old_mxcs {
		if protected.contains(url) {
			report.retained.push(url.clone());
			continue;
		}
		ensure!(local_mxc(services, url), "refusing to delete a non-local MXC");
		let mxc = OwnedMxcUri::from(url.as_str());
		let parts = mxc.parts()?;
		if has_media_file(services, &parts).await?
			|| services.db["mediaid_lazy"]
				.get(url)
				.await
				.present()?
				.is_some()
		{
			report.eligible.push(url.clone());
		}
	}
	Ok(report)
}

pub(crate) async fn delete_unreferenced_media(
	services: &Services,
	report: &mut MediaDeleteReport,
) -> Result<()> {
	for url in &report.eligible {
		let mxc = OwnedMxcUri::from(url.as_str());
		services.media.delete(&mxc.parts()?).await?;
		report.deleted.push(url.clone());
	}
	Ok(())
}
