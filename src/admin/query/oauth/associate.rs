use futures::StreamExt;
use ruma::OwnedUserId;
use tuwunel_core::{
	Err, Result, apply,
	config::REGISTRATION_RULE_CLAIMS,
	err,
	itertools::Itertools,
	utils::{BoolExt, stream::ReadyExt},
};
use tuwunel_service::oauth::sessions::association::{ASSOCIATION_PENDING_LIFETIME, Claims};

use crate::admin_command;

#[admin_command]
pub(super) async fn oauth_associate(
	&self,
	provider: String,
	user_id: OwnedUserId,
	claim: Vec<String>,
	force: bool,
) -> Result {
	if !self.services.globals.user_is_local(&user_id) {
		return Err!(Request(NotFound("User {user_id:?} does not belong to this server.")));
	}

	if !self.services.users.exists(&user_id).await {
		return Err!(Request(NotFound("User {user_id:?} is not registered")));
	}

	let provider = self
		.services
		.oauth
		.providers
		.get(&provider)
		.await?;

	let claim = claim
		.iter()
		.map(|kv| {
			let (key, val) = kv
				.split_once('=')
				.ok_or_else(|| err!("Missing '=' in --claim {kv}=???"))?;

			if key.is_empty() || val.is_empty() {
				return Err!("Missing key or value in --claim=key=value argument");
			}

			if !REGISTRATION_RULE_CLAIMS.contains(&key) {
				return Err!(
					"Unsupported claim {key:?}; use one of: {}",
					REGISTRATION_RULE_CLAIMS.join(", ")
				);
			}

			Ok((key, val))
		})
		.map_ok(apply!(2, ToOwned::to_owned))
		.collect::<Result<Claims>>()?;

	let guidance = if claim.contains_key("email") {
		"\nNote: `email` matches only if the provider verifies it, or if a `trusted = true` \
		 provider omits `email_verified`. Unverified sign-ins do not consume the approval."
	} else if !claim.contains_key("sub") {
		"\nWarning: Do not rely on user-editable or non-unique claims alone. Use `sub` instead."
	} else {
		""
	};

	let committed = self
		.services
		.oauth
		.user_sessions(&user_id)
		.ready_filter_map(Result::ok)
		.count()
		.await;

	if committed > 0 && !force {
		return Err!(
			"{user_id} already has {committed} committed OAuth session(s); the pending claim \
			 would be shadowed at login. Re-run with --force to replace existing sessions, or \
			 run `query oauth delete {user_id} --force` first."
		);
	}

	let deletions = committed
		.gt(&0)
		.then_async(|| self.services.oauth.delete_user_sessions(&user_id))
		.await
		.transpose()?
		.unwrap_or_default();

	// A session the delete kept would shadow the claim at login.
	if deletions.unreadable > 0 {
		return Err!(
			"Deleted {} of {user_id}'s OAuth session(s), but {} could not be read and were \
			 kept; see the log. The pending association was not added.",
			deletions.deleted(),
			deletions.unreadable,
		);
	}

	let replaced = self
		.services
		.oauth
		.sessions
		.set_user_association_pending(provider.id(), &user_id, claim);

	let lead = match committed {
		| 0 => format!("Pending association {}", replaced.map_or("added", |_| "replaced")),
		| n => format!(
			"Replaced {n} committed session(s) across all providers and added pending \
			 association"
		),
	};

	let provider_id = provider.id();
	let expires_mins = ASSOCIATION_PENDING_LIFETIME.as_secs() / 60;
	writeln!(
		self,
		"{lead} for {user_id} on provider {provider_id} (expires in {expires_mins} \
		 minutes).{guidance}"
	)
	.await
}
