use ruma::{
	OwnedUserId, UserId,
	events::{AnyStrippedStateEvent, room::member::MembershipState},
	serde::Raw,
};
use tuwunel_core::{implement, utils::ReadyExt};

use super::Service;

/// Queue outstanding invites after SSO converts a passwordless account.
/// The worker applies the same checks and joins as it does for new invites.
#[implement(Service)]
pub async fn replay_pending_invites(&self, user_id: &UserId) {
	if !self.services.config.rooms.invites.auto_accept
		|| !self.services.globals.user_is_local(user_id)
	{
		return;
	}

	self.services
		.state_cache
		.rooms_invited_state(user_id)
		.ready_for_each(|(room_id, invite_state)| {
			if let Some((sender, is_direct)) = invite_details(user_id, &invite_state) {
				self.auto_accept(&room_id, user_id, &sender, is_direct);
			}
		})
		.await;
}

/// Only the final event was appended by the writer as the actual invite.
/// Earlier state may come from a peer and is never a fallback.
fn invite_details(
	user_id: &UserId,
	invite_state: &[Raw<AnyStrippedStateEvent>],
) -> Option<(OwnedUserId, bool)> {
	let AnyStrippedStateEvent::RoomMember(invite) = invite_state.last()?.deserialize().ok()?
	else {
		return None;
	};

	(invite.state_key == user_id && invite.content.membership == MembershipState::Invite)
		.then_some((invite.sender, invite.content.is_direct))
}

#[cfg(test)]
mod tests {
	use ruma::user_id;
	use serde_json::{Value, json};

	use super::{AnyStrippedStateEvent, Raw, UserId, invite_details};

	#[test]
	fn replay_uses_only_the_final_invites_sender_and_direct_flag() {
		let invitee = user_id!("@invitee:example.com");
		let inviter = user_id!("@inviter:example.com");
		for direct in [Some(true), Some(false), None] {
			let mut genuine = invite(inviter);
			if let Some(direct) = direct {
				genuine["content"]["is_direct"] = json!(direct);
			}
			let mut spoofed = invite(user_id!("@spoofed:example.com"));
			spoofed["content"]["is_direct"] = json!(!direct.unwrap_or(false));

			assert_eq!(
				invite_details(invitee, &[raw(&spoofed), raw(&genuine)]),
				Some((inviter.to_owned(), direct.unwrap_or(false))),
			);
		}
	}

	#[test]
	fn replay_does_not_fall_back_if_final_event_is_unusable() {
		let invitee = user_id!("@invitee:example.com");
		let invite = invite(user_id!("@inviter:example.com"));
		assert_eq!(invite_details(invitee, &[]), None);
		let earlier = raw(&invite);
		for (field, value) in [
			("/type", json!("m.room.name")),
			("/state_key", json!("@other:example.com")),
			("/content/membership", json!("join")),
			("/sender", json!("invalid")),
			("/content", json!("not a member event")),
		] {
			let mut invalid = invite.clone();
			*invalid.pointer_mut(field).expect("invite field") = value;
			assert_eq!(
				invite_details(invitee, &[earlier.clone(), raw(&invalid)]),
				None,
				"{field}"
			);
		}

		// A raw envelope can hold an invalid Unicode escape that fails typed decoding.
		let malformed =
			Raw::from_json_string(r#"{"type":"\ud800"}"#.to_owned()).expect("raw JSON");
		assert_eq!(invite_details(invitee, &[earlier, malformed]), None);
	}

	fn invite(sender: &UserId) -> Value {
		json!({"type": "m.room.member", "state_key": "@invitee:example.com", "sender": sender,
			"content": {"membership": "invite"}})
	}

	fn raw(event: &Value) -> Raw<AnyStrippedStateEvent> {
		Raw::new(event)
			.expect("valid JSON")
			.cast_unchecked()
	}
}
