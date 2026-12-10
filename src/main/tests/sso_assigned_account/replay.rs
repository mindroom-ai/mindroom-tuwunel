use std::{
	env::var, fs::remove_dir_all, net::TcpListener, path::PathBuf, pin::pin, time::Duration,
};

use futures::{FutureExt, future::select};
use serde_json::json;
use tuwunel::Args;
use tuwunel_core::{
	Err, Result,
	ruma::{
		RoomAliasId, RoomId, UserId,
		events::{
			GlobalAccountDataEventType,
			direct::{DirectEvent, DirectUserIdentifier},
			invite_permission_config::InvitePermission,
		},
	},
};
use tuwunel_service::Services;

use super::{
	APPSERVICE, DATABASE_ENV, IDP, PHASE_ENV, boot_at, client, provider_options, register_ahead,
	register_appservice, run_phase, serve_provider, sign_in, signed_in, test_client,
};

const INVITER_TOKEN: &str = "invite-replay-test-inviter-access-token";
const IGNORED_TOKEN: &str = "invite-replay-ignored-inviter-access-token";
const DEADLINE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Replay {
	DirectOnly,
	All,
	Linked,
}

#[test]
fn replays_direct_invites_on_assignment() -> Result { replay("alice", Replay::DirectOnly) }

#[test]
fn replays_direct_invites_on_claim() -> Result { replay("made-replay", Replay::DirectOnly) }

#[test]
fn replays_plain_invites_but_not_ignored_or_withdrawn_ones() -> Result {
	replay("made-plain", Replay::All)
}

#[test]
fn does_not_replay_pending_invites_on_linked_sign_in() -> Result {
	replay("carol", Replay::Linked)
}

fn replay(localpart: &str, mode: Replay) -> Result {
	let prepare = format!("replay-{localpart}-prepare");
	let complete = format!("replay-{localpart}-complete");
	if let Ok(phase_args) = var(PHASE_ENV) {
		let Some((phase, issuer)) = phase_args.split_once(' ') else {
			return Ok(());
		};
		if phase != prepare && phase != complete {
			return Ok(());
		}

		let preparing = phase == prepare;
		let database = PathBuf::from(var(DATABASE_ENV).expect("the phase names its database"));
		let mut options = provider_options(issuer);
		let enabled = !preparing || mode != Replay::Linked;
		let direct_only = mode != Replay::All;
		options.extend([
			format!("identity_provider.{IDP}.claim_accounts_of_appservice=\"{APPSERVICE}\""),
			format!("rooms.invites.auto_accept={enabled}"),
			format!("rooms.invites.auto_accept_direct_only={direct_only}"),
			"rooms.invites.auto_accept_local_only=true".to_owned(),
		]);

		return boot_at(&database, preparing, options, async move |services, base| {
			if preparing {
				prepare_invites(services, base, localpart, mode)
					.boxed_local()
					.await
			} else {
				check_replay(services, base, localpart, mode)
					.boxed_local()
					.await
			}
		});
	}

	// Keep the issuer URL (and thus linked identities) stable across boots.
	let provider = TcpListener::bind(("127.0.0.1", 0))?;
	let issuer = format!("http://{}", provider.local_addr()?);
	provider.set_nonblocking(true)?;
	// Stop the arrival worker before converting the account. After reopening
	// the database the only way to join is to replay the stored invite.
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()?
		.block_on(async {
			let serve = serve_provider(provider, issuer.clone());
			let phases = async {
				tokio::task::spawn_blocking(move || {
					let database = Args::test_database_path(&prepare);
					let outcome = run_phase(&database, &format!("{prepare} {issuer}"))
						.and_then(|()| run_phase(&database, &format!("{complete} {issuer}")));
					remove_dir_all(database).ok();
					outcome
				})
				.await?
			};
			select(pin!(serve), pin!(phases))
				.await
				.factor_first()
				.0
		})
}

fn rooms(mode: Replay) -> &'static [&'static str] {
	match mode {
		| Replay::DirectOnly => &["direct", "plain"],
		| Replay::All => &["plain", "withdrawn", "ignored"],
		| Replay::Linked => &["direct"],
	}
}

async fn prepare_invites(
	services: &Services,
	base: &str,
	localpart: &str,
	mode: Replay,
) -> Result {
	register_appservice(services).await?;
	let invitee = register_ahead(services, base, localpart).await?;
	assert!(services.users.exists(&invitee).await);
	assert!(!services.users.is_active_local(&invitee).await);
	if mode == Replay::Linked {
		sign_in_as(services, base, &invitee).await?;
		assert!(services.oauth.sessions.is_linked(&invitee).await);
	}

	client::register(services, "inviter", INVITER_TOKEN).await?;
	let cache = &services.state_cache;
	for &alias in rooms(mode) {
		let token = if alias == "ignored" {
			let ignored = client::register(services, "ignored", IGNORED_TOKEN).await?;
			services
				.account_data
				.update(
					None,
					&invitee,
					"m.ignored_user_list".into(),
					&json!({
						"type": "m.ignored_user_list", "content": {"ignored_users": {ignored.as_str(): {}}},
					}),
				)
				.await?;
			assert_ne!(
				services
					.users
					.invite_permission(&ignored, &invitee)
					.await,
				InvitePermission::Allow
			);
			IGNORED_TOKEN
		} else {
			INVITER_TOKEN
		};
		let inviter = client::Client { services, base, token };
		let room = inviter
			.create_room(&json!({
				"room_alias_name": alias, "preset": "private_chat",
				"invite": [invitee], "is_direct": alias == "direct",
			}))
			.await?;
		assert!(cache.is_invited(&invitee, &room).await);
		assert!(!cache.is_joined(&invitee, &room).await);
		if alias == "withdrawn" {
			inviter
				.post(&format!("rooms/{room}/kick"), &json!({"user_id": invitee}))
				.await?;
			assert!(!cache.is_invited(&invitee, &room).await);
		}
	}

	assert_eq!(services.users.is_active_local(&invitee).await, mode == Replay::Linked);
	Ok(())
}

async fn check_replay(services: &Services, base: &str, localpart: &str, mode: Replay) -> Result {
	let server = services.globals.server_name();
	let invitee = UserId::parse_with_server_name(localpart, server)?;
	assert_eq!(services.users.is_active_local(&invitee).await, mode == Replay::Linked);
	sign_in_as(services, base, &invitee).await?;

	let cache = &services.state_cache;
	for &alias in rooms(mode) {
		let room_alias = RoomAliasId::parse(format!("#{alias}:{server}"))?;
		let room = services
			.alias
			.resolve_local_alias(&room_alias)
			.await?;
		let accepts =
			matches!((mode, alias), (Replay::DirectOnly, "direct") | (Replay::All, "plain"));
		let deadline = if accepts { DEADLINE } else { Duration::from_secs(1) };
		let joined =
			client::poll_until(deadline, async || cache.is_joined(&invitee, &room).await).await;
		if joined != accepts {
			return Err!(
				"{localpart}: pending {alias} invite: expected joined={accepts}, got {joined} \
				 after SSO sign-in"
			);
		}

		assert_eq!(cache.is_invited(&invitee, &room).await, !accepts && alias != "withdrawn");
		if accepts && alias == "direct" {
			assert_direct(services, &invitee, &room).await?;
		}
	}
	Ok(())
}

async fn sign_in_as(services: &Services, base: &str, invitee: &UserId) -> Result {
	let name = invitee.localpart();
	let response = sign_in(&test_client()?, base, &format!("verified-{name}"), name).await?;
	assert_eq!(signed_in(services, &response).await?, invitee);
	assert!(services.users.is_active_local(invitee).await);
	Ok(())
}

async fn assert_direct(services: &Services, invitee: &UserId, room: &RoomId) -> Result {
	let inviter = UserId::parse_with_server_name("inviter", services.globals.server_name())?;
	let counterparty: &DirectUserIdentifier = (&*inviter).into();
	assert!(
		client::poll_until(DEADLINE, async || {
			let event: Result<DirectEvent> = services
				.account_data
				.get_global(invitee, GlobalAccountDataEventType::Direct)
				.await;
			event.is_ok_and(|event| {
				event
					.content
					.get(counterparty)
					.is_some_and(|rooms| rooms.iter().filter(|id| *id == room).count() == 1)
			})
		})
		.await,
		"m.direct must name the room exactly once under the inviter"
	);
	Ok(())
}
