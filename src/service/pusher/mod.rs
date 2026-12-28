//! Users' pushers and the notifications they deliver.
//!
//! The service stores pushers, evaluates push rules for each appended event,
//! keeps notification counts, and delivers to push gateways and by email.

mod append;
mod badge;
mod email;
mod notification;
mod redact;
mod request;
pub mod ring_rules;
mod send;
mod suppressed;
#[cfg(test)]
mod tests;

use std::{
	collections::BTreeMap,
	sync::{Arc, LazyLock},
};

use async_trait::async_trait;
use futures::{Stream, StreamExt, TryFutureExt, future::join};
use ruma::{
	DeviceId, OwnedDeviceId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId,
	api::client::push::{Pusher, PusherKind, set_pusher::v3::PusherAction},
	events::{
		AnySyncTimelineEvent, GlobalAccountDataEventType, TimelineEventType,
		push_rules::PushRulesEvent, room::power_levels::RoomPowerLevels,
	},
	push::{Action, FlattenedJson, PushConditionPowerLevelsCtx, PushConditionRoomCtx, Ruleset},
	serde::Raw,
	uint,
};
use serde::Deserialize;
use serde_json::{Value as JsonValue, json, value::to_raw_value};
use tracing::Level;
use tuwunel_core::{
	Err, Result, err, implement,
	utils::{
		BoolExt, MutexMap,
		future::TryExtExt,
		result::ErrLog,
		stream::{BroadbandExt, IterStream, ReadyExt, TryIgnore, WidebandExt},
	},
};
use tuwunel_database::{Database, Deserialized, Ignore, Interfix, Map};
use tuwunel_matrix::Event;
use url::Url;

use self::badge::SentBadges;
pub use self::{
	append::Notified,
	email::Outcome as EmailOutcome,
	suppressed::{SuppressedPushes, SuppressedRooms},
};

/// The events an event relates to, keyed by relation type, for MSC3664.
type RelatedEvents = BTreeMap<String, FlattenedJson>;

/// Guards one user's counter in one room across a read-modify-write.
///
/// It holds one entry per (room, user) with an increment (append), decrement
/// (redaction) or reset (receipt, local send) in flight.
type CountMutex = MutexMap<(OwnedRoomId, OwnedUserId), ()>;

/// The inputs for evaluating one user's push rules against one event.
pub struct Evaluate<'a, 'b> {
	/// The user whose rules are evaluated, and who is notified.
	pub user: &'b UserId,
	/// The user's ruleset, which outlives the borrowed actions returned.
	pub ruleset: &'a Ruleset,
	/// The room's power levels, without which some conditions never match.
	pub power_levels: Option<&'b RoomPowerLevels>,
	/// The event being evaluated, in the format the conditions flatten.
	pub pdu: &'b Raw<AnySyncTimelineEvent>,
	/// The room the event was sent to.
	pub room_id: &'b RoomId,
	/// The events it relates to, or `None` where they are not resolved at all.
	pub related_events: Option<&'b Arc<RelatedEvents>>,
}

/// MSC3664 matches a reply as if it carried a relation of this type.
const IN_REPLY_TO: &str = "m.in_reply_to";

/// Shared by every event that resolves no relations, which is every event
/// while MSC3664 evaluation is disabled.
static NO_RELATED_EVENTS: LazyLock<Arc<RelatedEvents>> = LazyLock::new(Arc::default);

#[derive(Deserialize)]
struct ExtractRelatesTo {
	#[serde(rename = "m.relates_to")]
	relates_to: RelatesTo,
}

#[derive(Deserialize)]
struct RelatesTo {
	rel_type: Option<String>,

	event_id: Option<OwnedEventId>,

	#[serde(rename = "m.in_reply_to")]
	in_reply_to: Option<InReplyTo>,
}

#[derive(Deserialize)]
struct InReplyTo {
	event_id: OwnedEventId,
}

const MINDROOM_STREAM_STATUS_KEY: &str = "io.mindroom.stream_status";
pub(super) const MINDROOM_SUPPRESS_PUSH_KEY: &str = "io.mindroom.suppress_push";
const MINDROOM_TOOL_APPROVAL_EVENT_TYPE: &str = "io.mindroom.tool_approval";
const MINDROOM_TERMINAL_STREAM_STATUSES: [&str; 4] =
	["completed", "cancelled", "interrupted", "error"];

/// Stores pushers and delivers the notifications they ask for.
///
/// HTTP pushers are pushed through the sending queue, and email pushers are
/// mailed by this service's worker.
pub struct Service {
	services: Arc<crate::services::OnceServices>,
	notification_increment_mutex: CountMutex,
	db: Data,
	suppressed: suppressed::SuppressedQueue,
	sent_badges: SentBadges,
	email_wakes: email::Wakes,
	email_locks: email::Locks,
}

enum MindroomPushEvaluation {
	Suppress,
	Normalize(Raw<AnySyncTimelineEvent>),
	Unchanged,
}

pub(super) fn mindroom_terminal_push_content(
	event_type: &TimelineEventType,
	content: &JsonValue,
) -> Option<JsonValue> {
	if !is_terminal_mindroom_edit(content) {
		return None;
	}

	match event_type {
		| TimelineEventType::RoomMessage => content.as_object()?.get("m.new_content").cloned(),
		| TimelineEventType::RoomEncrypted => {
			let mut encrypted_content = content.clone();
			encrypted_content
				.as_object_mut()?
				.remove("m.relates_to");
			Some(encrypted_content)
		},
		| _ => None,
	}
}

fn is_replacement_relation(content: &JsonValue) -> bool {
	content
		.get("m.relates_to")
		.and_then(JsonValue::as_object)
		.and_then(|relation| relation.get("rel_type"))
		.and_then(JsonValue::as_str)
		== Some("m.replace")
}

fn is_terminal_mindroom_edit(content: &JsonValue) -> bool {
	mindroom_stream_status(content)
		.is_some_and(|status| MINDROOM_TERMINAL_STREAM_STATUSES.contains(&status))
		&& is_replacement_relation(content)
}

fn mindroom_stream_status(content: &JsonValue) -> Option<&str> {
	// This is an event-level protocol signal, not an account privilege: senders
	// may opt their own streamed events into these notification semantics.
	content
		.get(MINDROOM_STREAM_STATUS_KEY)
		.and_then(JsonValue::as_str)
}

fn has_suppress_push_flag(content: &JsonValue) -> bool {
	content
		.get(MINDROOM_SUPPRESS_PUSH_KEY)
		.and_then(JsonValue::as_bool)
		== Some(true)
}

fn is_mindroom_push_suppressed_message(event_type: &str, content: &JsonValue) -> bool {
	has_suppress_push_flag(content)
		|| (event_type == "m.room.message"
			&& content
				.get("m.new_content")
				.is_some_and(has_suppress_push_flag))
}

fn is_mindroom_control_event_type(event_type: &str) -> bool {
	event_type.starts_with("io.mindroom.") || event_type.starts_with("com.mindroom.")
}

fn mindroom_tool_approval_push_evaluation(
	mut event: JsonValue,
	user: &UserId,
) -> MindroomPushEvaluation {
	let Some(content) = event.get("content") else {
		return MindroomPushEvaluation::Suppress;
	};
	if is_replacement_relation(content)
		|| content.get("status").and_then(JsonValue::as_str) != Some("pending")
	{
		return MindroomPushEvaluation::Suppress;
	}

	let approver = content
		.get("approver_user_id")
		.and_then(JsonValue::as_str)
		.filter(|approver| !approver.is_empty());
	if let Some(approver) = approver
		&& approver != user.as_str()
	{
		return MindroomPushEvaluation::Suppress;
	}

	let mention_user = approver == Some(user.as_str());
	let relates_to = content.get("m.relates_to").cloned();
	let Some(event_object) = event.as_object_mut() else {
		return MindroomPushEvaluation::Suppress;
	};
	// Normalize only this evaluation copy so ordinary room, mention, mute, and
	// master push rules decide while the gateway still receives the real event.
	event_object.insert("type".into(), JsonValue::String("m.room.message".into()));
	let mut synthetic_content = json!({
		"msgtype": "m.text",
		"body": "",
	});
	if mention_user {
		synthetic_content["m.mentions"] = json!({
			"user_ids": [user.as_str()],
		});
	}
	if let Some(relates_to) = relates_to {
		synthetic_content["m.relates_to"] = relates_to;
	}
	event_object.insert("content".into(), synthetic_content);

	let Ok(raw_event) = to_raw_value(&event) else {
		return MindroomPushEvaluation::Suppress;
	};
	MindroomPushEvaluation::Normalize(Raw::from_json(raw_event))
}

pub(super) fn mindroom_push_suppressed(pdu: &Raw<AnySyncTimelineEvent>, user: &UserId) -> bool {
	matches!(mindroom_push_evaluation(pdu, user), MindroomPushEvaluation::Suppress)
}

#[cfg(test)]
fn mindroom_terminal_push_event(
	pdu: &Raw<AnySyncTimelineEvent>,
	user: &UserId,
) -> Option<Raw<AnySyncTimelineEvent>> {
	match mindroom_push_evaluation(pdu, user) {
		| MindroomPushEvaluation::Normalize(event) => Some(event),
		| MindroomPushEvaluation::Suppress | MindroomPushEvaluation::Unchanged => None,
	}
}

fn mindroom_push_evaluation(
	pdu: &Raw<AnySyncTimelineEvent>,
	user: &UserId,
) -> MindroomPushEvaluation {
	let Ok(mut event) = serde_json::to_value(pdu) else {
		return MindroomPushEvaluation::Unchanged;
	};
	let Some(event_type) = event.get("type").and_then(JsonValue::as_str) else {
		return MindroomPushEvaluation::Unchanged;
	};

	if event
		.get("state_key")
		.is_some_and(|value| !value.is_null())
	{
		return if matches!(event_type, "m.room.member" | "m.room.tombstone") {
			MindroomPushEvaluation::Unchanged
		} else {
			MindroomPushEvaluation::Suppress
		};
	}

	if event_type == "m.room.redaction" {
		return MindroomPushEvaluation::Suppress;
	}

	if event_type == MINDROOM_TOOL_APPROVAL_EVENT_TYPE {
		return mindroom_tool_approval_push_evaluation(event, user);
	}

	if is_mindroom_control_event_type(event_type) {
		return MindroomPushEvaluation::Suppress;
	}

	if !matches!(event_type, "m.room.message" | "m.room.encrypted") {
		return MindroomPushEvaluation::Unchanged;
	}
	let Some(content) = event.get("content") else {
		return MindroomPushEvaluation::Unchanged;
	};
	if event_type == "m.room.message"
		&& (content[MINDROOM_TOOL_APPROVAL_EVENT_TYPE] == JsonValue::Bool(true)
			|| content["m.new_content"][MINDROOM_TOOL_APPROVAL_EVENT_TYPE]
				== JsonValue::Bool(true))
	{
		return mindroom_tool_approval_push_evaluation(event, user);
	}
	if is_mindroom_push_suppressed_message(event_type, content) {
		return MindroomPushEvaluation::Suppress;
	}

	let Some(stream_status) = mindroom_stream_status(content) else {
		return MindroomPushEvaluation::Unchanged;
	};
	// Only known terminal states may notify. Future intermediate states fail
	// closed so a new producer state cannot accidentally reintroduce push spam.
	if !MINDROOM_TERMINAL_STREAM_STATUSES.contains(&stream_status) {
		return MindroomPushEvaluation::Suppress;
	}
	if !is_terminal_mindroom_edit(content) {
		return MindroomPushEvaluation::Unchanged;
	}

	let push_content =
		mindroom_terminal_push_content(&TimelineEventType::from(event_type), content);
	let Some(push_content) = push_content else {
		return MindroomPushEvaluation::Unchanged;
	};

	// Evaluate the completed replacement as the final message it represents.
	// This lets ordinary room, DM, mention, and mute rules decide the push result
	// instead of the generic edit-suppression rule swallowing the terminal update.
	let Some(event_content) = event.get_mut("content") else {
		return MindroomPushEvaluation::Unchanged;
	};
	*event_content = push_content;
	let Ok(raw_event) = to_raw_value(&event) else {
		return MindroomPushEvaluation::Unchanged;
	};
	MindroomPushEvaluation::Normalize(Raw::from_json(raw_event))
}

struct Data {
	db: Arc<Database>,
	senderkey_emailcursor: Arc<Map>,
	senderkey_pusher: Arc<Map>,
	senderkeyroom_emailthrottle: Arc<Map>,
	pushkey_deviceid: Arc<Map>,
	useridcount_notification: Arc<Map>,
	userroomid_highlightcount: Arc<Map>,
	userroomid_notificationcount: Arc<Map>,
	roomuserid_lastnotificationread: Arc<Map>,
}

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: args.services.clone(),
			notification_increment_mutex: MutexMap::new(),
			db: Data {
				db: args.db.clone(),
				senderkey_emailcursor: args.db["senderkey_emailcursor"].clone(),
				senderkey_pusher: args.db["senderkey_pusher"].clone(),
				senderkeyroom_emailthrottle: args.db["senderkeyroom_emailthrottle"].clone(),
				pushkey_deviceid: args.db["pushkey_deviceid"].clone(),
				useridcount_notification: args.db["useridcount_notification"].clone(),
				userroomid_highlightcount: args.db["userroomid_highlightcount"].clone(),
				userroomid_notificationcount: args.db["userroomid_notificationcount"].clone(),
				roomuserid_lastnotificationread: args.db["roomuserid_lastnotificationread"]
					.clone(),
			},
			suppressed: suppressed::SuppressedQueue::default(),
			sent_badges: SentBadges::default(),
			email_wakes: email::Wakes::default(),
			email_locks: MutexMap::new(),
		}))
	}

	async fn worker(self: Arc<Self>) -> Result {
		if self.db.db.is_read_only() {
			return Ok(()); // Mailed notifications could not be recorded and would be mailed again.
		}

		self.email_worker().await;

		Ok(())
	}

	async fn interrupt(&self) { self.close_email_wakes(); }

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Stores or deletes one of the user's pushers, as `/pushers/set` asks.
///
/// Storing refuses an HTTP pusher whose URL is invalid or forbidden. It
/// refuses an email pusher when the server has no SMTP, or when the address is
/// malformed or not verified on the user's account.
#[implement(Service)]
pub async fn set_pusher(
	&self,
	sender: &UserId,
	sender_device: &DeviceId,
	pusher: &PusherAction,
) -> Result {
	match pusher {
		| PusherAction::Delete(ids) =>
			self.set_pusher_delete(sender, ids.pushkey.as_str())
				.await,
		| PusherAction::Post(data) =>
			self.set_pusher_post(sender, sender_device, pusher, &data.pusher)
				.await?,
	}

	Ok(())
}

#[implement(Service)]
async fn set_pusher_delete(&self, sender: &UserId, pushkey: &str) {
	self.delete_pusher(sender, pushkey).await;
}

#[implement(Service)]
async fn set_pusher_post(
	&self,
	sender: &UserId,
	sender_device: &DeviceId,
	action: &PusherAction,
	pusher: &Pusher,
) -> Result {
	let pushkey = pusher.ids.pushkey.as_str();

	if pushkey.len() > 512 {
		return Err!(Request(InvalidParam("Push key length cannot be greater than 512 bytes.")));
	}

	if pusher.ids.app_id.as_str().len() > 64 {
		return Err!(Request(InvalidParam("App ID length cannot be greater than 64 bytes.")));
	}

	if let PusherKind::Http(http) = &pusher.kind {
		let url = &http.url;
		let url = Url::parse(&http.url).map_err(|e| {
			err!(Request(InvalidParam(warn!(%url, "HTTP pusher URL is not a valid URL: {e}"))))
		})?;

		self.check_http_pusher_url(&url)?;
	}

	if matches!(pusher.kind, PusherKind::Email(_)) {
		self.check_email_pusher(sender, pushkey).await?;
	}

	self.put_pusher(sender, pushkey, action).await;

	self.db
		.pushkey_deviceid
		.insert(pushkey, sender_device);

	self.forget_sent_badge(sender, pushkey);

	Ok(())
}

#[implement(Service)]
fn check_http_pusher_url(&self, url: &Url) -> Result {
	if ["http", "https"]
		.iter()
		.all(|&scheme| !scheme.eq_ignore_ascii_case(url.scheme()))
	{
		return Err!(Request(InvalidParam(
			warn!(%url, "HTTP pusher URL is not a valid HTTP/HTTPS URL")
		)));
	}

	if self.services.client.proxy.resolver_alias(url) {
		return Err!(Request(InvalidParam(
			warn!(%url, "HTTP pusher URL is a forbidden proxy endpoint")
		)));
	}

	if !self.services.client.valid_cidr_range_url(url) {
		return Err!(Request(InvalidParam(
			warn!(%url, "HTTP pusher URL is a forbidden remote address")
		)));
	}

	Ok(())
}

/// Refuses an email pusher this server cannot or may not deliver.
///
/// Mail needs SMTP configured and the address verified on the sender's own
/// account. Without the binding check any user could direct notification mail
/// at any address.
#[implement(Service)]
async fn check_email_pusher(&self, sender: &UserId, address: &str) -> Result {
	if !self.services.sendmail.is_enabled() {
		return Err!(Request(InvalidParam(
			"Email notifications are not available on this server."
		)));
	}

	self.services.sendmail.check_address(address)?;
	self.services
		.threepid
		.address_bound_to(sender, address)
		.await?
		.into_option()
		.ok_or_else(|| {
			err!(Request(ThreepidNotFound("Email address is not bound to your account.")))
		})
}

/// Deletes one of the user's pushers, with its email cursor and throttles.
///
/// The email lock keeps the worker from writing them back.
#[implement(Service)]
pub async fn delete_pusher(&self, sender: &UserId, pushkey: &str) {
	let _lock = self.email_lock(sender, pushkey).await;

	self.remove_pusher(sender, pushkey).await;
}

/// Deletes a pusher and everything kept for it.
///
/// Callers hold the pusher's email lock.
#[implement(Service)]
async fn remove_pusher(&self, sender: &UserId, pushkey: &str) {
	let key = (sender, pushkey);

	self.db.senderkey_pusher.del(key);
	self.db.pushkey_deviceid.remove(pushkey);
	self.clear_suppressed_pushkey(sender, pushkey);
	self.forget_sent_badge(sender, pushkey);

	// Last: a cancelled removal leaves only email rows, cleared at boot or by a new email pusher.
	self.forget_email_state(sender, pushkey).await;

	self.services
		.sending
		.cleanup_events(None, Some(sender), Some(pushkey))
		.await
		.ok();
}

#[implement(Service)]
pub async fn get_device_pushkeys(&self, sender: &UserId, device_id: &DeviceId) -> Vec<String> {
	self.get_pushkeys(sender)
		.map(ToOwned::to_owned)
		.broad_filter_map(async |pushkey| {
			self.get_pusher_device(&pushkey)
				.await
				.ok()
				.as_ref()
				.is_some_and(|pusher_device| pusher_device == device_id)
				.then_some(pushkey)
		})
		.collect()
		.await
}

#[implement(Service)]
pub async fn get_pusher_device(&self, pushkey: &str) -> Result<OwnedDeviceId> {
	self.db
		.pushkey_deviceid
		.get(pushkey)
		.await
		.deserialized()
}

#[implement(Service)]
pub async fn get_pusher(&self, sender: &UserId, pushkey: &str) -> Result<Pusher> {
	let senderkey = (sender, pushkey);
	self.db
		.senderkey_pusher
		.qry(&senderkey)
		.await
		.deserialized()
}

#[implement(Service)]
pub async fn get_pushers(&self, sender: &UserId) -> Vec<Pusher> {
	let prefix = (sender, Interfix);
	self.db
		.senderkey_pusher
		.stream_prefix(&prefix)
		.ignore_err()
		.map(|(_, pusher): (Ignore, Pusher)| pusher)
		.collect()
		.await
}

#[implement(Service)]
pub fn get_pushkeys<'a>(&'a self, sender: &'a UserId) -> impl Stream<Item = &str> + Send + 'a {
	let prefix = (sender, Interfix);
	self.db
		.senderkey_pusher
		.keys_prefix(&prefix)
		.ignore_err()
		.map(|(_, pushkey): (Ignore, &str)| pushkey)
}

/// The push ruleset a user's notifications are evaluated against.
///
/// A user without stored rules gets the server default ruleset.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn ruleset(&self, user_id: &UserId) -> Ruleset {
	self.services
		.account_data
		.get_global(user_id, GlobalAccountDataEventType::PushRules)
		.await
		.log_err(Level::TRACE)
		.map_or_else(
			|_| ring_rules::server_default(user_id),
			|ev: PushRulesEvent| ring_rules::merged(ev.content.global),
		)
}

#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub fn get_notifications<'a>(
	&'a self,
	sender: &'a UserId,
	from: Option<u64>,
) -> impl Stream<Item = (u64, Notified)> + Send + 'a {
	let from = from
		.map(|from| from.saturating_sub(1))
		.unwrap_or(u64::MAX);

	self.db
		.useridcount_notification
		.rev_stream_from(&(sender, from))
		.ignore_err()
		.map(|item: ((&UserId, u64), _)| (item.0, item.1))
		.ready_take_while(move |((user_id, _count), _)| sender == *user_id)
		.map(|((_, count), notified)| (count, notified))
}

#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn get_actions<'a>(
	&self,
	Evaluate {
		user,
		ruleset,
		power_levels,
		pdu,
		room_id,
		related_events,
	}: Evaluate<'a, '_>,
) -> &'a [Action] {
	let mindroom_push = mindroom_push_evaluation(pdu, user);
	let pdu = match &mindroom_push {
		| MindroomPushEvaluation::Suppress => return &[],
		| MindroomPushEvaluation::Normalize(event) => event,
		| MindroomPushEvaluation::Unchanged => pdu,
	};

	let user_display_name = self
		.services
		.profile
		.displayname(user)
		.unwrap_or_else(|_| user.localpart().to_owned());

	let room_joined_count = self
		.services
		.state_cache
		.room_joined_count(room_id)
		.map_ok(TryInto::try_into)
		.map_ok(|res| res.unwrap_or_else(|_| uint!(1)))
		.unwrap_or_default();

	let (room_joined_count, user_display_name) = join(room_joined_count, user_display_name).await;

	let power_levels = power_levels.map(|power_levels| PushConditionPowerLevelsCtx {
		users: power_levels.users.clone(),
		users_default: power_levels.users_default,
		notifications: power_levels.notifications.clone(),
		rules: power_levels.rules.clone(),
	});

	let ctx = PushConditionRoomCtx::new(
		room_id.to_owned(),
		room_joined_count,
		user.to_owned(),
		user_display_name,
	);

	let ctx = match related_events {
		| Some(related_events) => ctx.with_related_events(related_events.clone()),
		| None => ctx,
	};

	let ctx = match power_levels {
		| Some(pl) => ctx.with_power_levels(pl),
		| None => ctx,
	};

	let flattened = FlattenedJson::from_raw(pdu);
	if flattened
		.get_str("sender")
		.is_some_and(|sender| sender == ctx.user_id)
	{
		return &[];
	}

	// `Ruleset::get_actions`, except that a ring rule wins only if the ring is
	// allowed (see `ring_rules`).
	for rule in ruleset {
		if rule.applies(&flattened, &ctx).await
			&& (!ring_rules::is_ring_rule(rule)
				|| self.ring_allowed(rule, ruleset, room_id).await)
		{
			return rule.actions();
		}
	}

	&[]
}

/// Resolve the events an event relates to, for the MSC3664 push condition.
///
/// `None` while `push.msc3664_related_event_match` is disabled, which leaves every
/// MSC3664 condition unable to match. The relations do not vary by recipient,
/// so the append path resolves them once for the whole room; the push-notice
/// path resolves them per notice, since it holds one event at a time.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn related_events<E: Event>(&self, event: &E) -> Option<Arc<RelatedEvents>> {
	let config = &self.services.server.config;

	config
		.push
		.msc3664_related_event_match
		.then_async(async || {
			let Ok(content) = event.get_content::<JsonValue>() else {
				return Some(NO_RELATED_EVENTS.clone());
			};

			// Resolve the same content that push rules evaluate, including a terminal
			// replacement's nested reply or thread relation.
			let content =
				mindroom_terminal_push_content(event.kind(), &content).unwrap_or(content);
			let Ok(ExtractRelatesTo { relates_to }) = serde_json::from_value(content) else {
				return Some(NO_RELATED_EVENTS.clone());
			};

			let reply = relates_to
				.in_reply_to
				.map(|reply| (IN_REPLY_TO.to_owned(), reply.event_id));

			let related = relates_to
				.rel_type
				.zip(relates_to.event_id)
				.into_iter()
				.chain(reply)
				.stream()
				.wide_filter_map(async |(rel_type, event_id)| {
					let related = self
						.services
						.timeline
						.get_pdu(&event_id)
						.await
						.ok()
						// A relation crossing rooms is not one the sender could have made, and
						// following it would expose an event the recipient may not be in a room for.
						.filter(|related| related.room_id() == event.room_id())?;

					let related: Raw<AnySyncTimelineEvent> = related.to_format();

					Some((rel_type, FlattenedJson::from_raw(&related)))
				})
				.collect()
				.await;

			Some(Arc::new(related))
		})
		.await
		.flatten()
}
