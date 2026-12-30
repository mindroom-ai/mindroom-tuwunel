use std::{
	collections::BTreeSet,
	fs,
	path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use ruma::OwnedRoomId;
use serde::Serialize;
use tuwunel_encrypt_rooms::{
	MigrationOptions, delivery::DeliveryOptions, migrate, open_offline,
	preflight::PreflightSummary, run_preflight, verify::verify_rooms,
};
use zeroize::Zeroizing;

#[derive(Parser)]
#[command(about = "Encrypt selected local-only Tuwunel room histories offline")]
struct Cli {
	#[arg(long, global = true)]
	config: Option<PathBuf>,
	#[arg(long = "room", global = true, value_name = "ROOM_ID")]
	rooms: Vec<OwnedRoomId>,
	#[arg(long, global = true)]
	rooms_file: Option<PathBuf>,
	#[arg(long, global = true)]
	json: bool,
	#[command(subcommand)]
	command: Command,
}

#[derive(Subcommand)]
enum Command {
	/// Validate eligibility and plan exact ciphertext sizes without writing.
	Preflight(PlanArgs),
	/// Plan a migration; only --apply writes.
	Migrate {
		#[command(flatten)]
		plan: PlanArgs,
		#[arg(long, conflicts_with = "dry_run")]
		apply: bool,
		#[arg(long)]
		dry_run: bool,
		#[arg(long)]
		delete_unreferenced_media: bool,
		#[arg(long, default_value_t = true, num_args = 0..=1, default_missing_value = "true", require_equals = true, action = clap::ArgAction::Set)]
		compact: bool,
	},
	/// Audit migrated storage, optionally decrypting every encrypted event.
	Verify {
		#[arg(long, requires = "passphrase_file")]
		decrypt_with_export: Option<PathBuf>,
		#[arg(long, requires = "decrypt_with_export")]
		passphrase_file: Option<PathBuf>,
	},
}

#[derive(Args)]
struct PlanArgs {
	#[arg(long)]
	allow_unfederated_history: bool,
	#[arg(long)]
	no_to_device: bool,
	#[arg(long)]
	no_key_backup: bool,
	#[arg(long, requires = "export_passphrase_file")]
	export_keys_dir: Option<PathBuf>,
	/// File containing an ASCII export passphrase (trailing line endings ignored).
	#[arg(long, requires = "export_keys_dir")]
	export_passphrase_file: Option<PathBuf>,
}

impl PlanArgs {
	fn options<'a>(&'a self, passphrase: Option<&'a str>) -> MigrationOptions<'a> {
		MigrationOptions {
			allow_unfederated_history: self.allow_unfederated_history,
			delivery: DeliveryOptions {
				to_device: !self.no_to_device,
				key_backup: !self.no_key_backup,
				export: self.export_keys_dir.as_deref().zip(passphrase),
			},
			..MigrationOptions::default()
		}
	}
}

fn passphrase(path: Option<&Path>) -> Result<Option<Zeroizing<String>>> {
	path.map(|path| {
		let mut text =
			Zeroizing::new(fs::read_to_string(path).context("could not read passphrase file")?);
		let len = text.trim_end_matches(['\r', '\n']).len();
		text.truncate(len);
		ensure!(!text.is_empty(), "empty passphrase file");
		Ok(text)
	})
	.transpose()
}

fn audit(summary: &PreflightSummary) {
	for room in &summary.rooms {
		println!(
			"{}: {} to encrypt, {} skipped, {} thread roots to rewrite, {} media replacements, \
			 {} search rows, {} retained originals",
			room.room_id,
			room.events.encrypted_events,
			room.events.skipped_events,
			room.events.thread_roots_rewritten,
			room.replaced_media,
			room.search_tokens,
			room.retained_originals
		);
		for (label, count) in [
			("orphan edits encrypted", room.events.orphan_edits),
			("oversized edit fallbacks compacted", room.events.oversized_edits_compacted),
			("oversized message sidecars created", room.events.oversized_sidecars_created),
		] {
			if count != 0 {
				println!("  {count} {label}");
			}
		}
		if room.federating {
			eprintln!("warning: {} does not explicitly forbid federation", room.room_id);
		}
		for (user, readiness) in &room.members {
			println!(
				"  {user}: {} eligible devices, compatible backup: {}",
				readiness.devices.len(),
				readiness.backup_version.is_some()
			);
			for d in &readiness.devices {
				println!(
					"    {}: {} one-time keys, fallback: {}",
					d.device_id, d.one_time_keys, d.fallback_key
				);
			}
		}
		for mxc in &room.inline_mxc_warnings {
			eprintln!("warning: unrewritten inline media {mxc}");
		}
		for mxc in &room.skipped_external_mxcs {
			eprintln!("warning: unsupported or non-local media {mxc}");
		}
	}
}

fn print_json(value: &impl Serialize) -> Result<()> {
	println!("{}", serde_json::to_string_pretty(value)?);
	Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
	let cli = Cli::parse();
	let mut rooms: BTreeSet<OwnedRoomId> = cli.rooms.into_iter().collect();
	if let Some(path) = cli.rooms_file {
		for line in fs::read_to_string(&path)?
			.lines()
			.map(str::trim)
			.filter(|line| !line.is_empty() && !line.starts_with('#'))
		{
			rooms.insert(
				line.try_into()
					.context("invalid room ID in --rooms-file")?,
			);
		}
	}
	ensure!(!rooms.is_empty(), "select rooms via --room or --rooms-file");
	let rooms: Vec<_> = rooms.into_iter().collect();
	let services = open_offline(
		cli.config
			.as_deref()
			.context("--config is required")?,
		matches!(&cli.command, Command::Migrate { apply: true, .. }),
	)
	.await?;
	match cli.command {
		| Command::Preflight(plan) => {
			let pass = passphrase(plan.export_passphrase_file.as_deref())?;
			let report = run_preflight(
				&services,
				&rooms,
				&plan.options(pass.as_ref().map(|s| s.as_str())),
			)
			.await?;
			if cli.json {
				print_json(&report)?;
			} else {
				audit(&report);
			}
		},
		| Command::Migrate {
			plan,
			apply,
			dry_run: _,
			delete_unreferenced_media,
			compact,
		} => {
			let pass = passphrase(plan.export_passphrase_file.as_deref())?;
			let options = MigrationOptions {
				apply,
				compact,
				delete_unreferenced_media,
				..plan.options(pass.as_ref().map(|s| s.as_str()))
			};
			if delete_unreferenced_media {
				eprintln!(
					"warning: opaque encrypted events and external caches may reference old \
					 MXCs; take a snapshot before deletion"
				);
			}
			let report = migrate(&services, &rooms, &options).await?;
			if cli.json {
				print_json(&report)?;
			} else {
				println!(
					"{}",
					if apply {
						"Applied migration"
					} else {
						"Dry-run: no changes written"
					}
				);
				audit(&report.preflight);
				println!(
					"Key delivery: {} to-device, {} backup keys, {} export files",
					report.delivery.to_device_events,
					report.delivery.backup_keys,
					report.delivery.export_files
				);
				if delete_unreferenced_media {
					if apply {
						println!("Deleted {} old MXCs", report.media.deleted.len());
					} else {
						println!(
							"{} old MXCs eligible for deletion",
							report.media.eligible.len()
						);
					}
				}
				for mxc in report.media.retained {
					eprintln!("kept referenced media {mxc}");
				}
			}
		},
		| Command::Verify { decrypt_with_export, passphrase_file } => {
			let pass = passphrase(passphrase_file.as_deref())?;
			let report = verify_rooms(
				&services,
				&rooms,
				decrypt_with_export
					.as_deref()
					.zip(pass.as_ref().map(|s| s.as_str())),
			)
			.await?;
			if cli.json {
				print_json(&report)?;
			} else {
				println!(
					"Verified {} rooms and {} encrypted events ({} decrypted, {} attachments \
					 verified)",
					report.rooms,
					report.encrypted_events,
					report.decrypted_events,
					report.verified_attachments
				);
			}
		},
	}
	Ok(())
}
