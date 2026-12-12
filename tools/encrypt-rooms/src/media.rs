use std::{
	collections::{BTreeMap, BTreeSet},
	fs::File,
	pin::pin,
	sync::LazyLock,
};

use anyhow::{Context, Result, ensure};
use futures::TryStreamExt;
use regex::Regex;
use ruma::{Mxc, OwnedMxcUri, UserId};
use serde_json::Value;
use tuwunel_core::{
	config::StorageProvider,
	utils::{random_string, result::NotFound},
};
use tuwunel_database::Interfix;
use tuwunel_service::{Services, media::MXC_LENGTH, storage::GetResultPayload};
use zeroize::Zeroizing;

use crate::crypto::{EncryptedAttachment, encrypt_media_bytes};

const LONG_TEXT: &str = "io.mindroom.long_text";
const MAX_DEPTH: usize = 32;
static MXC: LazyLock<Regex> = LazyLock::new(|| {
	Regex::new(r"mxc://[A-Za-z0-9.\-:\[\]]+/[A-Za-z0-9_\-]+").expect("valid MXC pattern")
});

#[derive(Default)]
pub struct MediaMigrationState {
	replaced: BTreeMap<(String, bool), EncryptedAttachment>,
	pending: Vec<(OwnedMxcUri, ruma::OwnedUserId, Vec<u8>)>,
	pub skipped_external_mxcs: BTreeSet<String>,
	pub inline_mxc_warnings: BTreeSet<String>,
}

impl MediaMigrationState {
	pub fn replaced_mxcs(&self) -> BTreeSet<String> {
		self.replaced
			.keys()
			.map(|(url, _)| url.clone())
			.collect()
	}

	pub async fn store(&mut self, services: &Services) -> Result<()> {
		if self.pending.is_empty() {
			return Ok(());
		}
		// Use the same provider selection as media.create, including replicas.
		let providers: Vec<_> = services
			.storage
			.providers()
			.filter(|p| services.server.config.media.writes_to(&p.name))
			.collect();
		ensure!(!providers.is_empty(), "no media storage providers for writes");
		let mut directories = BTreeSet::new();
		for (url, uploader, bytes) in self.pending.drain(..) {
			let mxc = url.parts()?;
			services
				.media
				.create(&mxc, Some(&uploader), None, Some("application/octet-stream"), &bytes)
				.await?;
			// Resolve the actual object name from the metadata written by Tuwunel.
			let mut keys = pin!(services.db["mediaid_file"].keys_prefix_raw(&(&mxc, Interfix)));
			let key = keys
				.try_next()
				.await?
				.context("missing ciphertext media metadata")?;
			let name = services.media.get_media_name_sha256(key);
			ensure!(keys.try_next().await?.is_none(), "ambiguous ciphertext media metadata");
			for provider in &providers {
				let GetResultPayload::File(file, path) = provider.load(&name).await?.payload
				else {
					anyhow::bail!("ciphertext media is not a filesystem object");
				};
				file.sync_all()
					.context("syncing ciphertext media file")?;
				directories.insert(
					path.parent()
						.context("missing ciphertext media parent")?
						.to_owned(),
				);
			}
		}
		for dir in directories {
			File::open(dir)
				.and_then(|dir| dir.sync_all())
				.context("syncing ciphertext media directory")?;
		}
		Ok(())
	}
}

pub(crate) fn local_mxc(services: &Services, url: &str) -> bool {
	OwnedMxcUri::from(url)
		.parts()
		.is_ok_and(|mxc| mxc.server_name == services.globals.server_name())
}

async fn has_media_file(services: &Services, mxc: &Mxc<'_>) -> Result<bool> {
	Ok(pin!(services.db["mediaid_file"].keys_prefix_raw(&(mxc, Interfix)))
		.try_next()
		.await?
		.is_some())
}

/// Reads only the stored original; the service's get_stored can promote lazy media.
pub(crate) async fn read_local(services: &Services, url: &str) -> Result<Vec<u8>> {
	ensure!(local_mxc(services, url), "not a local MXC: {url}");
	let uri = OwnedMxcUri::from(url);
	let mxc = uri.parts()?;
	let dimensions: &[u32] = &[0, 0];
	let prefix = (&mxc, dimensions, Interfix);
	let mut keys = pin!(services.db["mediaid_file"].keys_prefix_raw(&prefix));
	while let Some(key) = keys.try_next().await? {
		let path = services.media.get_media_name_sha256(key);
		for provider in services
			.storage
			.providers()
			.filter(|p| services.server.config.media.reads_from(&p.name))
		{
			ensure!(
				matches!(provider.config, StorageProvider::local(_)),
				"non-local media storage"
			);
			if let Ok(bytes) = provider.get(&path).await {
				return Ok(bytes.to_vec());
			}
		}
	}
	anyhow::bail!("no stored local original for {url}")
}

pub(crate) fn is_sidecar(content: &Value) -> bool {
	content[LONG_TEXT]["version"] == 2
		&& content[LONG_TEXT]["encoding"] == "matrix_event_content_json"
}

/// Finds plaintext MXCs (including in HTML) without logging surrounding text.
/// A Matrix v2 encrypted file is not a candidate for plaintext cleanup.
pub(crate) fn referenced_mxcs(value: &Value, out: &mut BTreeSet<String>) {
	fn scan(s: &str, out: &mut BTreeSet<String>) {
		out.extend(MXC.find_iter(s).map(|m| m.as_str().to_owned()));
	}
	match value {
		| Value::String(s) => scan(s, out),
		| Value::Array(items) => items.iter().for_each(|v| referenced_mxcs(v, out)),
		| Value::Object(map) if value["v"] == "v2" && map.contains_key("key") => {},
		| Value::Object(map) => map.iter().for_each(|(k, v)| {
			scan(k, out);
			referenced_mxcs(v, out);
		}),
		| _ => {},
	}
}

pub async fn rewrite_content_media(
	services: &Services,
	content: &mut Value,
	uploader: &UserId,
	dry_run: bool,
	state: &mut MediaMigrationState,
) -> Result<()> {
	let mut planner = Planner { services, uploader, dry_run, state };
	planner.rewrite(content, false, 0).await
}

struct Planner<'a> {
	services: &'a Services,
	uploader: &'a UserId,
	dry_run: bool,
	state: &'a mut MediaMigrationState,
}

impl Planner<'_> {
	async fn rewrite(&mut self, value: &mut Value, recursive: bool, depth: usize) -> Result<()> {
		ensure!(depth <= MAX_DEPTH, "media sidecar nesting limit exceeded (possibly cyclic)");
		let sidecar = is_sidecar(value);
		match value {
			| Value::Object(fields) => {
				for (url, file) in [("url", "file"), ("thumbnail_url", "thumbnail_file")] {
					if let Some(old) = fields
						.get(url)
						.and_then(Value::as_str)
						.filter(|s| s.starts_with("mxc://"))
					{
						if local_mxc(self.services, old) {
							ensure!(
								!fields.contains_key(file),
								"ambiguous plaintext and encrypted media fields"
							);
							let attachment = self
								.encrypt(old, url == "url" && sidecar, depth)
								.await?;
							fields.remove(url);
							fields.insert(file.to_owned(), serde_json::to_value(attachment)?);
						} else {
							self.state
								.skipped_external_mxcs
								.insert(old.to_owned());
						}
					}
				}
				for (name, child) in fields {
					if matches!(name.as_str(), "file" | "thumbnail_file")
						&& child.get("v").is_some()
					{
						continue;
					}
					if recursive || matches!(name.as_str(), "m.new_content" | "info") {
						Box::pin(self.rewrite(child, recursive, depth + 1)).await?;
					} else {
						referenced_mxcs(child, &mut self.state.inline_mxc_warnings);
					}
				}
			},
			| Value::Array(items) if recursive =>
				for child in items {
					Box::pin(self.rewrite(child, true, depth + 1)).await?;
				},
			| _ => referenced_mxcs(value, &mut self.state.inline_mxc_warnings),
		}
		Ok(())
	}

	async fn encrypt(
		&mut self,
		old: &str,
		sidecar: bool,
		depth: usize,
	) -> Result<EncryptedAttachment> {
		let key = (old.to_owned(), sidecar);
		if let Some(file) = self.state.replaced.get(&key) {
			return Ok(file.clone());
		}
		let mut bytes = Zeroizing::new(read_local(self.services, old).await?);
		if sidecar {
			let mut content: Value = serde_json::from_slice(&bytes)
				.map_err(|_| anyhow::anyhow!("invalid long-text sidecar JSON: {old}"))?;
			ensure!(content.is_object(), "expected a long-text sidecar content object: {old}");
			Box::pin(self.rewrite(&mut content, true, depth + 1)).await?;
			bytes = Zeroizing::new(serde_json::to_vec(&content)?);
		}
		let new = format!(
			"mxc://{}/{}",
			self.services.globals.server_name(),
			random_string(MXC_LENGTH)
		);
		let uri = OwnedMxcUri::from(new.as_str());
		let mxc = uri.parts()?;
		ensure!(
			!has_media_file(self.services, &mxc).await?
				&& !self
					.state
					.replaced
					.values()
					.any(|file| file.url == new),
			"generated media identifier collision"
		);
		let (ciphertext, file) = encrypt_media_bytes(&bytes, &new);
		self.state.replaced.insert(key, file.clone());
		if !self.dry_run {
			self.state
				.pending
				.push((uri, self.uploader.to_owned(), ciphertext));
		}
		Ok(file)
	}
}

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
			| Value::Object(fields)
				if self.candidates.is_none()
					&& value["v"] == "v2"
					&& fields.contains_key("key") => {},
			| Value::Object(fields) => {
				if is_sidecar(value)
					&& let Some(url) = value["url"].as_str()
					&& local_mxc(self.services, url)
					&& self.sidecars.insert(url.to_owned())
				{
					let bytes = Zeroizing::new(read_local(self.services, url).await?);
					let content = crate::preflight::json_row("long-text sidecar", &bytes)?;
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
	removed: impl IntoIterator<Item = &'a Value>,
	old_mxcs: &mut BTreeSet<String>,
) -> Result<()> {
	let mut scan = ReferenceScan {
		services,
		candidates: None,
		found: old_mxcs,
		sidecars: BTreeSet::new(),
	};
	for value in removed {
		scan.inspect(value, 0).await?;
	}
	Ok(())
}

pub(crate) async fn plan_deletions(
	services: &Services,
	old_mxcs: &BTreeSet<String>,
	overlay: Overlay<'_>,
	mut protected: BTreeSet<String>,
) -> Result<MediaDeleteReport> {
	use crate::preflight::{
		FINALISED_DELAYS, ORIGINALS, OUTLIERS, PENDING_DELAYS, TIMELINE, json_row,
	};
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

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;

	#[test]
	fn finds_inline_and_nested_references_without_logging_surrounding_text() {
		let content = json!({"formatted_body": "<img src=\"mxc://example.com/inline\">",
			"m.new_content": {"info": {"thumbnail_url": "mxc://example.com/thumbnail"}}});
		let mut mxcs = BTreeSet::new();
		referenced_mxcs(&content, &mut mxcs);
		assert_eq!(
			mxcs,
			["mxc://example.com/inline".into(), "mxc://example.com/thumbnail".into()].into()
		);
	}
}
