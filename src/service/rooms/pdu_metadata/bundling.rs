use futures::{Stream, StreamExt, TryFutureExt, pin_mut};
use ruma::{
	EventId, OwnedEventId, UserId,
	events::{
		AnySyncMessageLikeEvent, TimelineEventType,
		ignored_user_list::IgnoredUserListEventContent,
	},
	serde::Raw,
};
use serde_json::{Value, value::to_raw_value};
use tuwunel_core::{
	Result,
	arrayvec::ArrayVec,
	implement,
	result::LogErr,
	utils::{BoolExt, stream::ReadyExt, u64_from_u8},
};
use tuwunel_matrix::{Event, Pdu, PduCount, PduId, RawPduId};

use super::{
	Service, is_ignored_event,
	typed_relations::{CHILD_COUNT_OFFSET, KEY_LEN, Tag, prefix},
};
use crate::{integrity::undecodable, rooms::threads::is_thread_title, users::is_ignored};

type Seek = ArrayVec<u8, KEY_LEN>;

/// Fold read-time bundled aggregations into a served event's `unsigned`,
/// per-requester.
///
/// MSC3440: the stored `m.thread` bundle is rebuilt for a
/// `sender_user` who ignores a participant or may not see its latest reply.
/// MSC3816: the bundle's shared `current_user_participated` is recomputed for
/// `sender_user`. MSC3925:
/// when `bundle_edit_relations` is enabled, the newest `m.replace` edit is
/// folded in as the full replacement event, and the bundled thread
/// `latest_event` carries its own newest edit (MSC3856). MSC3267: when
/// `bundle_reference_relations` is enabled, the `m.reference` children are
/// folded in as a `{ chunk: [{ event_id }] }` summary. The thread presence gate
/// keeps the common no-bundle case to a substring scan; the edit and reference
/// folds are skipped unless enabled.
#[implement(Service)]
#[tracing::instrument(skip_all, level = "trace")]
pub async fn bundle_aggregations(&self, sender_user: &UserId, mut pdu: Pdu) -> Pdu {
	// MSC4025: an erased sender's event serves as the pruned clone, and a
	// pruned event carries no aggregations.
	if let Some(pruned) = self
		.services
		.state_accessor
		.erased_view(sender_user, &pdu)
		.await
	{
		return pruned;
	}

	let has_thread = pdu.has_thread_bundle().log_err().unwrap_or(true);

	self.bundle_thread_for(sender_user, &mut pdu)
		.await;

	if has_thread {
		self.bundle_thread_previews(sender_user, &mut pdu)
			.await
			.log_err()
			.ok();
	}

	let replacement = self
		.services
		.server
		.config
		.rooms
		.relations
		.bundle_edits
		.then_async(|| self.newest_replacement(sender_user, &pdu))
		.await
		.flatten();

	if let Some(replacement) = replacement {
		let replacement = replacement.served_unfolded_to(Some(sender_user));

		pdu.set_replacement_bundle(&replacement.into_format())
			.log_err()
			.ok();
	}

	let references = self
		.services
		.server
		.config
		.rooms
		.relations
		.bundle_references
		.then_async(|| self.references(&pdu))
		.await
		.unwrap_or_default();

	if !references.is_empty() {
		pdu.set_reference_bundle(&references)
			.log_err()
			.ok();
	}

	pdu
}

/// Readies an event for a requester on a path that folds no aggregations.
///
/// MSC4025: when this requester must receive an erased sender's event pruned,
/// the pruned clone is served, as in [`Service::bundle_aggregations`], or the
/// pruning error is returned rather than the event served intact. Any other
/// event loses its stored aggregations, which copy replies the requester may
/// not see, and another sender's private fields.
#[implement(Service)]
pub async fn unbundled(&self, sender_user: &UserId, pdu: Pdu) -> Result<Pdu> {
	self.services
		.state_accessor
		.try_erased_view(sender_user, &pdu)
		.await
		.map(|pruned| pruned.unwrap_or_else(|| pdu.served_unfolded_to(Some(sender_user))))
}

#[implement(Service)]
#[tracing::instrument(skip_all, level = "trace")]
async fn bundle_thread_for(&self, sender_user: &UserId, pdu: &mut Pdu) {
	if pdu
		.has_thread_bundle()
		.log_err()
		.unwrap_or(true)
		.is_false()
	{
		return;
	}

	if pdu
		.thread_latest_event()
		.log_err()
		.ok()
		.flatten()
		.is_none()
		|| pdu
			.remove_thread_latest_transaction_id_unless_sender(sender_user)
			.log_err()
			.is_err()
	{
		drop_thread_bundle(pdu);
		return;
	}

	let view = self.thread_view(sender_user, pdu).await;

	if apply_thread_view(pdu, view).is_none() {
		return;
	}

	let own_latest = self.own_thread_latest(sender_user, pdu).await;

	if apply_own_thread_latest(pdu, own_latest).is_none() {
		return;
	}

	let participated = self
		.services
		.threads
		.user_participated(pdu.event_id(), sender_user)
		.await;

	let participation = pdu
		.set_thread_participated(participated)
		.log_err();

	if thread_result_or_drop(pdu, participation).is_none() {
		return;
	}

	self.erase_thread_latest(sender_user, pdu).await;

	let _: Option<()> = self
		.services
		.server
		.config
		.rooms
		.relations
		.bundle_edits
		.then_async(|| self.bundle_thread_latest_edit(sender_user, pdu))
		.await;
}

/// The requester's view of the stored thread summary (MSC3440, MSC2675).
///
/// The stored `latest_event` and `count` cover every reply. A requester who
/// ignores a participant, or who may not see the latest reply, gets them
/// rebuilt from a bounded walk of the newest replies: the result is how many
/// replies the walk hid, and the newest reply they may see when the stored
/// latest is hidden. `None` drops the summary: no reply they may see is in
/// reach, or the summary or its root cannot be read.
#[implement(Service)]
// Unspanned: span frames on this path overflow the debug-build worker stack.
async fn thread_view(&self, sender_user: &UserId, pdu: &Pdu) -> Option<(usize, Option<Pdu>)> {
	let (latest_id, _) = pdu
		.thread_latest_event()
		.log_err()
		.ok()
		.flatten()?;

	let ignored = self
		.services
		.users
		.ignored_users(sender_user)
		.await;

	let ignored = ignored.as_ref();

	let latest_shown = match self.services.timeline.get_pdu(&latest_id).await {
		| Err(_) => false,
		| Ok(latest) => self.shown_to(sender_user, ignored, &latest).await,
	};

	let ignores_nobody = ignored.is_none_or(|list| list.ignored_users.is_empty());

	if latest_shown && ignores_nobody {
		return Some((0, None));
	}

	let root_id = self
		.services
		.timeline
		.get_pdu_id(pdu.event_id())
		.await
		.ok()?;

	if latest_shown && !self.ignores_participant(ignored, &root_id).await {
		return Some((0, None));
	}

	let (hidden, newest_shown) = self
		.walk_replies(sender_user, ignored, root_id)
		.await;

	match latest_shown {
		| true => Some((hidden, None)),
		| false => newest_shown.map(|reply| (hidden, Some(reply))),
	}
}

/// Applies a requester's view to the served thread summary.
///
/// An unchanged view serves the stored summary as is. Otherwise the swapped-in
/// reply, without the aggregations stored on it, becomes the latest event and
/// the count loses the hidden replies. The summary is dropped, never served
/// with a count alone, for no view, a missing or used-up count, or a failed
/// rewrite; `None` then tells the caller to stop.
fn apply_thread_view(pdu: &mut Pdu, view: Option<(usize, Option<Pdu>)>) -> Option<()> {
	let Some((hidden, latest)) = view else {
		drop_thread_bundle(pdu);
		return None;
	};

	if hidden == 0 && latest.is_none() {
		return Some(());
	}

	if let Some(latest) = latest {
		replace_thread_latest(pdu, latest.without_aggregations())?;
	}

	let count = pdu.thread_count().log_err();
	let count = thread_result_or_drop(pdu, count)?
		.map(|count| count.saturating_sub(hidden))
		.filter(|&count| count > 0);

	let Some(count) = count else {
		drop_thread_bundle(pdu);
		return None;
	};

	let counted = pdu.set_thread_count(count).log_err();

	thread_result_or_drop(pdu, counted)
}

/// The requester's own latest reply, reloaded with its private fields.
///
/// The stored latest event carries none of its sender's private fields (the
/// transaction ID, MSC4140's delay ID), nor does a reply the requester's view
/// swaps in. A requester who sent the latest reply is served it unfolded: those
/// fields kept, the aggregations stored on it dropped. `None` for anyone else
/// keeps the copy in place. An unreadable summary or a reply that fails to load
/// is an error, since its sender may not be served the copy without its delay
/// ID (MSC4140).
#[implement(Service)]
// Unspanned: span frames on this path overflow the debug-build worker stack.
async fn own_thread_latest(&self, sender_user: &UserId, pdu: &Pdu) -> Result<Option<Pdu>> {
	let Some((event_id, _)) = pdu
		.thread_latest_event()
		.log_err()?
		.filter(|(_, sender)| sender.eq(sender_user))
	else {
		return Ok(None);
	};

	self.services
		.timeline
		.get_pdu(&event_id)
		.map_ok(|latest| latest.served_unfolded_to(Some(sender_user)))
		.map_ok(Some)
		.await
		.log_err()
}

/// Applies the requester's own latest reply to the served thread summary.
///
/// No reply of theirs serves the summary as is. An error or a failed rewrite
/// drops it, never serving the sender a copy without their private fields, and
/// `None` then tells the caller to stop.
fn apply_own_thread_latest(pdu: &mut Pdu, latest: Result<Option<Pdu>>) -> Option<()> {
	thread_result_or_drop(pdu, latest)?
		.map_or(Some(()), |latest| replace_thread_latest(pdu, latest))
}

/// Serves `latest` as the thread summary's latest event.
///
/// A failed rewrite drops the summary, never serving the copy it replaced, and
/// `None` then tells the caller to stop.
fn replace_thread_latest(pdu: &mut Pdu, latest: Pdu) -> Option<()> {
	let replaced = pdu
		.set_thread_latest_event(&latest.into_format())
		.log_err();

	thread_result_or_drop(pdu, replaced)
}

/// Whether one requester may be shown `pdu` inside an aggregation.
///
/// An event the requester's ignore list hides never is (MSC2675); otherwise
/// the room's history visibility decides. The ignore test runs first because
/// it reads nothing.
#[implement(Service)]
// Unspanned: span frames on this path overflow the debug-build worker stack.
async fn shown_to(
	&self,
	sender_user: &UserId,
	ignored: Option<&IgnoredUserListEventContent>,
	pdu: &Pdu,
) -> bool {
	!is_ignored_event(ignored, pdu)
		&& self
			.services
			.state_accessor
			.user_can_see_event(sender_user, pdu)
			.await
}

/// Whether the ignore list names any participant of a thread.
///
/// Unreadable participants count as ignored, so the summary is rebuilt rather
/// than served unfiltered.
#[implement(Service)]
#[tracing::instrument(skip_all, level = "trace")]
async fn ignores_participant(
	&self,
	ignored: Option<&IgnoredUserListEventContent>,
	root_id: &RawPduId,
) -> bool {
	self.services
		.threads
		.get_participants(root_id)
		.await
		.ok()
		.is_none_or(|participants| {
			participants
				.iter()
				.any(|user| is_ignored(ignored, user))
		})
}

/// Walks a thread's newest replies within the summary search limit.
///
/// Returns how many the requester may not be shown, and the newest one they
/// may. An undecodable reply is skipped, but a storage error ends the walk.
/// The walk is sequential because callers already serve events concurrently.
#[implement(Service)]
// Unspanned: span frames on this path overflow the debug-build worker stack.
// size firewall
#[cfg_attr(debug_assertions, tuwunel_core::async_noinline)]
async fn walk_replies<'a>(
	&'a self,
	sender_user: &'a UserId,
	ignored: Option<&'a IgnoredUserListEventContent>,
	root_id: RawPduId,
) -> (usize, Option<Pdu>) {
	let limit = self
		.services
		.server
		.config
		.rooms
		.relations
		.thread_summary_search_limit;

	until_read_error(
		self.services
			.threads
			.thread_replies(root_id, limit),
	)
	.fold((0, None), async |(hidden, newest): (usize, Option<Pdu>), (_, reply)| {
		let shown = self.shown_to(sender_user, ignored, &reply).await;

		match shown {
			| true => (hidden, newest.or(Some(reply))),
			| false => (hidden.saturating_add(1), newest),
		}
	})
	.await
}

/// MSC4025: the stored thread bundle carries a full `latest_event` of any
/// sender; an erased hit swaps in the pruned form for this recipient. The
/// event load and membership check run only on the erased hit.
#[implement(Service)]
#[tracing::instrument(skip_all, level = "trace")]
async fn erase_thread_latest(&self, sender_user: &UserId, pdu: &mut Pdu) {
	let identity = pdu.thread_latest_event().log_err();

	let Some((event_id, sender)) = thread_result_or_drop(pdu, identity).flatten() else {
		return;
	};

	if !self.services.users.is_erased(&sender).await {
		return;
	}

	let latest = self.services.timeline.get_pdu(&event_id).await;
	let Some(latest) = thread_result_or_drop(pdu, latest) else {
		return;
	};

	let Some(pruned) = self
		.services
		.state_accessor
		.erased_view(sender_user, &latest)
		.await
	else {
		return;
	};

	replace_thread_latest(pdu, pruned);
}

fn thread_result_or_drop<T, E>(pdu: &mut Pdu, result: Result<T, E>) -> Option<T> {
	result
		.inspect_err(|_| drop_thread_bundle(pdu))
		.ok()
}

fn drop_thread_bundle(pdu: &mut Pdu) { pdu.remove_thread_bundle().log_err().ok(); }

/// The thread module's aggregated `latest_event` (MSC3856): when the edit
/// fold is enabled, the bundled latest reply carries its own newest
/// `m.replace` edit, so thread previews track edits. Erased-sender bundles
/// stay in their pruned form.
#[implement(Service)]
#[tracing::instrument(skip_all, level = "trace")]
async fn bundle_thread_latest_edit(&self, sender_user: &UserId, pdu: &mut Pdu) {
	let identity = pdu.thread_latest_event().log_err();

	let Some((event_id, _)) = thread_result_or_drop(pdu, identity).flatten() else {
		return;
	};

	let latest_event = self
		.services
		.timeline
		.get_pdu(&event_id)
		.map_ok(|latest| latest.served_unfolded_to(Some(sender_user)))
		.await
		.log_err();

	let Some(mut latest_event) = thread_result_or_drop(pdu, latest_event) else {
		return;
	};

	if self
		.services
		.state_accessor
		.erased_for(sender_user, &latest_event)
		.await
	{
		return;
	}

	let Some(replacement_event) = self
		.newest_replacement(sender_user, &latest_event)
		.await
	else {
		return;
	};

	let replacement_event = replacement_event.served_unfolded_to(Some(sender_user));

	let replacement = latest_event
		.set_replacement_bundle(&replacement_event.into_format())
		.log_err();

	if thread_result_or_drop(pdu, replacement).is_none() {
		return;
	}

	replace_thread_latest(pdu, latest_event);
}

/// MSC3925: the newest `m.replace` edit of `parent` as a full event, or `None`
/// when `parent` is redacted, has no valid edit, or the newest valid edit is
/// hidden from this requester. An edit counts only when it shares the parent's
/// sender and type and is not itself redacted; newest is by `origin_server_ts`,
/// which the typed index sorts on.
#[implement(Service)]
#[tracing::instrument(skip_all, level = "trace")]
async fn newest_replacement(&self, sender_user: &UserId, parent: &Pdu) -> Option<Pdu> {
	if parent.is_redacted() {
		return None;
	}

	let parent_id: PduId = self
		.services
		.timeline
		.get_pdu_id(parent.event_id())
		.map_ok(Into::into)
		.await
		.ok()?;

	let replacements = self.replacement_children(parent, parent_id, usize::MAX);

	pin_mut!(replacements);
	let edit = replacements.next().await?;
	let access = &self.services.state_accessor;

	if access.erased_for(sender_user, &edit).await
		|| !access
			.user_can_see_event(sender_user, &edit)
			.await
	{
		return None;
	}

	Some(edit)
}

/// The ids of `parent`'s `m.replace` edits that the edit bundle counts, listed
/// even when `parent` is redacted.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn replacement_ids(&self, parent: &EventId) -> Vec<OwnedEventId> {
	let Ok(parent_id) = self.services.timeline.get_pdu_id(parent).await else {
		return Vec::new();
	};

	let Ok(parent) = self
		.services
		.timeline
		.get_pdu_from_id(&parent_id)
		.await
	else {
		return Vec::new();
	};

	self.replacement_children(&parent, parent_id.into(), usize::MAX)
		.map(|child| child.event_id().to_owned())
		.collect()
		.await
}

/// Stream `parent`'s valid `m.replace` children, newest `origin_server_ts`
/// first, from the typed index. A child counts only when it shares the parent's
/// sender and type and is not itself redacted.
#[implement(Service)]
fn replacement_children<'a>(
	&'a self,
	parent: &'a Pdu,
	parent_id: PduId,
	limit: usize,
) -> impl Stream<Item = Pdu> + Send + 'a {
	let shortroomid = parent_id.shortroomid;
	let prefix = prefix(shortroomid, parent_id.count, Tag::Replace);

	let mut seek = Seek::new();

	seek.extend(prefix.iter().copied());
	seek.extend([u8::MAX; size_of::<u64>() * 2]);

	until_read_error(
		self.db
			.relatesto_typed
			.rev_raw_keys_from(seek.as_slice()),
	)
	.ready_take_while(move |key| key.starts_with(&prefix))
	.take(limit)
	.map(|key| u64_from_u8(&key[CHILD_COUNT_OFFSET..KEY_LEN]))
	.map(PduCount::from_unsigned)
	.map(move |count| (shortroomid, count))
	.filter_map(async |(shortroomid, count)| {
		let child_id: RawPduId = PduId { shortroomid, count }.into();
		self.services
			.timeline
			.get_pdu_from_id(&child_id)
			.await
			.ok()
			.filter(|child| !child.is_redacted())
			.filter(|child| child.sender() == parent.sender())
			.filter(|child| child.kind() == parent.kind())
	})
}

/// The spec'd redacted form of a thread root whose sender the requester ignores.
///
/// Content side only (MSC3856). `None` when the ignore list does not hide the
/// root, or on a redaction failure, since serving it unredacted then matches the
/// reference implementation.
#[implement(Service)]
#[tracing::instrument(skip_all, level = "trace")]
pub async fn redacted_root(
	&self,
	ignored: Option<&IgnoredUserListEventContent>,
	root: &Pdu,
) -> Option<Pdu> {
	is_ignored_event(ignored, root)
		.then_async(async || {
			self.services
				.state
				.get_room_version_rules(root.room_id())
				.await
				.log_err()
				.ok()
				.and_then(|rules| root.redacted(&rules.redaction).log_err().ok())
		})
		.await
		.flatten()
}

const TITLE: &str = "io.mindroom.title";
const REPLY: &str = "io.mindroom.latest_reply";

// A bad child row is skippable. A RocksDB cursor can keep yielding the same
// storage error without advancing, so stop at that error.
fn until_read_error<'a, T: Send + 'a>(
	stream: impl Stream<Item = Result<T>> + Send + 'a,
) -> impl Stream<Item = T> + Send + 'a {
	stream
		.ready_take_while(|result| match result.as_ref().log_err() {
			| Ok(_) => true,
			| Err(error) => undecodable(error),
		})
		.ready_filter_map(Result::ok)
}

/// Row budget per relation, title, or edit walk for the previews.
const PREVIEW_ROWS: usize = 50;

/// MindRoom previews beside the standard thread summary: the newest title (an
/// `m.notice` thread event with a truthy `io.mindroom.thread_summary`) and
/// the newest other thread event, each with its newest valid edit the
/// requester may see. Unencrypted rooms only; the title index covers titles
/// older than the bounded conversational reply walk.
#[implement(Service)]
// Size firewall: both selected previews otherwise ride in callers' debug futures.
#[cfg_attr(debug_assertions, tuwunel_core::async_noinline)]
async fn bundle_thread_previews<'a>(&'a self, user: &'a UserId, root: &'a mut Pdu) -> Result {
	let services = &self.services;
	let access = &services.state_accessor;
	let mut unsigned = root.get_unsigned_as_value();
	let Some(thread) = unsigned
		.pointer_mut("/m.relations/m.thread")
		.and_then(Value::as_object_mut)
	else {
		return Ok(());
	};
	thread.remove(TITLE);
	thread.remove(REPLY);
	if !access.is_encrypted_room(root.room_id()).await
		&& let Ok(root_id) = services
			.timeline
			.get_pdu_id(root.event_id())
			.await
	{
		let ignored = services
			.users
			.ignored_users(user)
			.await
			.unwrap_or_default();
		let mut found_title = None;
		let mut found_reply = None;
		{
			// Drop this stream before opening the title index walk.
			let mut replies = Box::pin(
				until_read_error(
					services
						.threads
						.thread_replies(root_id, PREVIEW_ROWS),
				)
				.ready_filter(|(_, pdu)| {
					pdu.room_id() == root.room_id()
						&& pdu.state_key().is_none()
						&& *pdu.kind() != TimelineEventType::RoomEncrypted
				}),
			);
			while let Some((count, child)) = replies.next().await {
				let title = is_thread_title(&child);
				if (title && found_title.is_some())
					|| (!title && found_reply.is_some())
					|| !self
						.preview_shown_to(user, &ignored, &child)
						.await
				{
					continue;
				}
				if title {
					found_title = Some((count, child));
				} else {
					found_reply = Some((count, child));
				}
				if found_reply.is_some() && found_title.is_some() {
					break;
				}
			}
		}
		if found_title.is_none() {
			let mut titles = Box::pin(until_read_error(
				services
					.threads
					.thread_titles(root_id, PREVIEW_ROWS),
			));
			while let Some((count, child)) = titles.next().await {
				if child.room_id() == root.room_id()
					&& is_thread_title(&child)
					&& self
						.preview_shown_to(user, &ignored, &child)
						.await
				{
					found_title = Some((count, child));
					break;
				}
			}
		}
		let shortroomid = PduId::from(root_id).shortroomid;
		for (field, preview) in [(TITLE, found_title), (REPLY, found_reply)] {
			if let Some((count, child)) = preview {
				let bundled = self
					.bundle_preview_event(user, PduId { shortroomid, count }, child)
					.await?;
				thread.insert(field.to_owned(), bundled);
			}
		}
	}
	root.unsigned = Some(to_raw_value(&unsigned)?.into());
	Ok(())
}

#[implement(Service)]
async fn bundle_preview_event(
	&self,
	user: &UserId,
	child_id: PduId,
	mut child: Pdu,
) -> Result<Value> {
	child.remove_aggregations();
	if self
		.services
		.server
		.config
		.rooms
		.relations
		.bundle_edits
	{
		let edit = {
			let edits = self
				.replacement_children(&child, child_id, PREVIEW_ROWS)
				.filter_map(async |edit| {
					self.preview_visible(user, &edit)
						.await
						.then_some(edit)
				});
			pin_mut!(edits);
			edits.next().await
		};
		if let Some(edit) = edit {
			let edit = edit.served_unfolded_to(Some(user));
			child.set_replacement_bundle(&edit.into_format())?;
		}
	}
	let event: Raw<AnySyncMessageLikeEvent> = child.into_format();
	Ok(serde_json::to_value(event)?)
}

#[implement(Service)]
async fn preview_shown_to(
	&self,
	user: &UserId,
	ignored: &IgnoredUserListEventContent,
	child: &Pdu,
) -> bool {
	!is_ignored_event(Some(ignored), child)
		&& !self
			.services
			.server
			.config
			.is_forbidden_remote_server_name(child.sender().server_name())
		&& self.preview_visible(user, child).await
}

/// A preview child or edit is shown only when the requester may see it and
/// its sender is not erased for them.
#[implement(Service)]
async fn preview_visible(&self, user: &UserId, event: &Pdu) -> bool {
	let access = &self.services.state_accessor;
	access.user_can_see_event(user, event).await && !access.erased_for(user, event).await
}

#[cfg(test)]
mod tests {
	use std::{io, sync::Arc, task::Poll};

	use futures::stream;
	use ruma::{event_id, events::StateEventType, room_id, user_id};
	use serde_json::{from_str, from_value, json};
	use tuwunel_core::{Error, config::Figment};
	use tuwunel_database::Json;

	use super::*;
	use crate::{
		Services,
		test_utils::{compress_state, fixture, pdu_json, save_room_state, with_state_key},
	};

	const TITLES: &str = "threadrootid_titlecounts";

	#[tokio::test]
	async fn title_in_relation_window_beats_stale_index() -> Result {
		let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
		let services = &fixture.services;
		let mut root = seed_preview_thread(services).await?;
		let root_id = services
			.timeline
			.get_pdu_id(root.event_id())
			.await?;
		let (_, indexed) = services
			.threads
			.thread_titles(root_id, PREVIEW_ROWS)
			.boxed()
			.next()
			.await
			.expect("old title is indexed")?;
		assert_eq!(indexed.event_id(), event_id!("$old-title:localhost"));

		assert_previews(services, &mut root).await
	}

	#[tokio::test]
	async fn title_previews_on_read_only_pre_upgrade_database() -> Result {
		let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
		let mut root = seed_preview_thread(&fixture.services).await?;
		let pre_upgrade = fixture.read_only_without_column(TITLES).await?;
		let services = &pre_upgrade.services;
		assert!(services.db.is_read_only());
		assert!(!services.db.engine.has_cf(TITLES));
		let root_id = services
			.timeline
			.get_pdu_id(root.event_id())
			.await?;
		assert!(
			services
				.threads
				.thread_titles(root_id, PREVIEW_ROWS)
				.boxed()
				.next()
				.await
				.is_none()
		);
		crate::integrity::short_ids::rooms::inspect(services).await?;

		assert_previews(services, &mut root).await
	}

	#[tokio::test]
	async fn thread_bundles_skip_undecodable_children() -> Result {
		let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
		let services = &fixture.services;
		let rows = u64::try_from(PREVIEW_ROWS).expect("preview row limit fits in u64");
		let (root_id, mut root) = seed_preview_root(services, rows + 3).await?;
		let writer = user_id!("@writer:localhost");
		let reader = user_id!("@reader:localhost");
		let old_title = event_id!("$old-title:localhost");
		let reply = event_id!("$reply:localhost");
		let damaged = event_id!("$damaged:localhost");

		store_preview_child(services, root_id, 3, old_title, writer, Child::Title);
		// Put the valid title outside the native relation window so the preview
		// must also skip the damaged row in the title index.
		for count in 4..4 + rows {
			let event = EventId::parse(format!("$reply-{count}:localhost"))?;
			store_preview_child(services, root_id, count, &event, writer, Child::Reply);
		}
		store_preview_child(services, root_id, rows + 4, reply, writer, Child::Reply);
		let newest = rows + 5;
		store_preview_child(services, root_id, newest, damaged, writer, Child::Title);
		let id = crate::rooms::threads::activity_key(root_id, PduCount::Normal(newest));
		services.db["pduid_pdu"].insert(&id, b"{not JSON}");
		root.unsigned = Some(
			to_raw_value(&json!({"m.relations": {"m.thread": {
				"count": rows + 3, "latest_event": { "event_id": damaged, "sender": writer },
			}}}))?
			.into(),
		);

		services
			.pdu_metadata
			.bundle_thread_for(reader, &mut root)
			.await;
		services
			.pdu_metadata
			.bundle_thread_previews(reader, &mut root)
			.await?;
		let unsigned = unsigned_of(&root);
		let thread = &unsigned["m.relations"]["m.thread"];
		assert_eq!(thread["latest_event"]["event_id"], reply.as_str());
		assert_eq!(thread[REPLY]["event_id"], reply.as_str());
		assert_eq!(thread[TITLE]["event_id"], old_title.as_str());
		Ok(())
	}

	#[tokio::test]
	async fn thread_bundle_walk_stops_on_first_storage_error() {
		let mut polls = 0;
		let failed_cursor = stream::poll_fn(|_| {
			polls += 1;
			assert_eq!(polls, 1, "a failed cursor must not be polled again");
			let error = Error::from(io::Error::new(io::ErrorKind::InvalidData, "bad block"));
			Poll::Ready(Some(Err::<(), _>(error)))
		});
		assert!(
			until_read_error(failed_cursor)
				.boxed()
				.next()
				.await
				.is_none()
		);
	}

	#[tokio::test]
	async fn selective_purge_rejects_a_damaged_retained_root_mapping() -> Result {
		let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
		let services = &fixture.services;
		let (root_id, root) = seed_preview_root(services, 1).await?;
		let title = event_id!("$title:remote.example");
		store_preview_child(
			services,
			root_id,
			3,
			title,
			user_id!("@writer:remote.example"),
			Child::Title,
		);
		services.db["eventid_pduid"].insert(root.event_id().as_bytes(), b"bad mapping");

		// Leave the local root in the timeline while attempting to purge its remote title.
		let error = services
			.timeline
			.purge_history(root.room_id(), PduCount::Normal(4), false)
			.await
			.expect_err("a malformed root mapping must abort the purge");
		assert!(error.to_string().contains("timeline position"), "{error}");
		let id = services.timeline.get_pdu_id(title).await?;
		assert_eq!(
			services
				.timeline
				.get_pdu_from_id(&id)
				.await?
				.event_id(),
			title
		);
		let key = [root_id.as_bytes(), &3_u64.to_be_bytes()].concat();
		services.db[TITLES].exists(&key).await?;
		Ok(())
	}

	#[tokio::test]
	async fn selective_purge_preserves_local_previews_and_purging_root_clears_titles() -> Result {
		let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
		let services = &fixture.services;
		let rows = u64::try_from(PREVIEW_ROWS).expect("preview row limit fits in u64");
		let (root_id, mut root) = seed_preview_root(services, rows + 2).await?;
		let writer = user_id!("@writer:localhost");
		let remote = user_id!("@writer:remote.example");
		let store = |count, child: &EventId, sender, kind| {
			store_preview_child(services, root_id, count, child, sender, kind);
		};
		let old_title = event_id!("$old-title:localhost");
		store(3, old_title, writer, Child::Title);
		for pos in 0..rows {
			let remote_title = EventId::parse(format!("$remote-title-{pos}:remote.example"))?;
			store(4 + pos, &remote_title, remote, Child::Title);
		}
		let reply = event_id!("$reply:localhost");
		store(4 + rows, reply, writer, Child::Reply);

		// Purging a relation child leaves native rows dangling under the surviving root,
		// so the old local title still needs the separate title index.
		let purged = services
			.timeline
			.purge_history(root.room_id(), PduCount::Normal(4 + rows), false)
			.await?;
		assert_eq!(purged, PREVIEW_ROWS);
		services
			.pdu_metadata
			.bundle_thread_previews(user_id!("@reader:localhost"), &mut root)
			.await?;
		let unsigned = unsigned_of(&root);
		let thread = &unsigned["m.relations"]["m.thread"];
		assert_eq!(thread[TITLE]["event_id"], old_title.as_str());
		assert_eq!(thread[REPLY]["event_id"], reply.as_str());

		// Only the root is removed; the title PDU survives but its index key must go.
		assert_eq!(
			services
				.timeline
				.purge_history(root.room_id(), PduCount::Normal(3), true)
				.await?,
			1
		);
		services.timeline.get_pdu_id(old_title).await?;
		assert!(
			services.db[TITLES]
				.raw_keys()
				.boxed()
				.next()
				.await
				.is_none()
		);
		Ok(())
	}

	async fn seed_preview_thread(services: &Services) -> Result<Pdu> {
		let (root_id, root) = seed_preview_root(services, 3).await?;
		// A downgraded writer added the newer title without indexing it.
		for (count, child, kind) in [
			(3, event_id!("$old-title:localhost"), Child::Title),
			(4, event_id!("$new-title:localhost"), Child::UnindexedTitle),
			(5, event_id!("$reply:localhost"), Child::Reply),
		] {
			store_preview_child(
				services,
				root_id,
				count,
				child,
				user_id!("@writer:localhost"),
				kind,
			);
		}
		Ok(root)
	}

	async fn seed_preview_root(services: &Services, replies: u64) -> Result<(RawPduId, Pdu)> {
		let root = event_id!("$root:localhost");
		let room = room_id!("!thread:localhost");
		let writer = user_id!("@writer:localhost");
		let history = event_id!("$history:localhost");
		let shortroomid = services
			.short
			.get_or_create_shortroomid(room)
			.await;
		let id = |count| {
			RawPduId::from(PduId {
				shortroomid,
				count: PduCount::Normal(count),
			})
		};
		store_preview_pdu(
			services,
			id(1),
			history,
			with_state_key(
				pdu_json(
					history,
					room,
					writer,
					"m.room.history_visibility",
					&json!({ "history_visibility": "world_readable" }),
				),
				"",
			),
		);
		let state =
			compress_state(services, &StateEventType::RoomHistoryVisibility, "", history).await;
		save_room_state(services, room, Arc::new([state].into())).await?;

		let mut event = pdu_json(root, room, writer, "m.room.message", &json!({}));
		event["unsigned"] = json!({"m.relations": {"m.thread": {"count": replies}}});
		let root_id = id(2);
		store_preview_pdu(services, root_id, root, event.clone());
		Ok((root_id, from_value(event)?))
	}

	#[derive(Clone, Copy)]
	enum Child {
		Reply,
		Title,
		UnindexedTitle,
	}

	fn store_preview_child(
		services: &Services,
		root: RawPduId,
		count: u64,
		child: &EventId,
		sender: &UserId,
		kind: Child,
	) {
		let count = PduCount::Normal(count);
		let id = crate::rooms::threads::activity_key(root, count);
		let mut content = json!({ "msgtype": "m.text", "body": child.as_str(),
			"m.relates_to": { "rel_type": "m.thread", "event_id": "$root:localhost" } });
		if !matches!(kind, Child::Reply) {
			content["msgtype"] = json!("m.notice");
			content["io.mindroom.thread_summary"] = json!(true);
		}
		store_preview_pdu(
			services,
			id,
			child,
			pdu_json(child, room_id!("!thread:localhost"), sender, "m.room.message", &content),
		);
		services
			.pdu_metadata
			.add_relation(count, root.pdu_count());
		if matches!(kind, Child::Title) {
			let key = [root.as_bytes(), &count.to_be_bytes()].concat();
			services.db[TITLES].insert(&key, []);
		}
	}

	fn store_preview_pdu(services: &Services, id: RawPduId, event: &EventId, pdu: Value) {
		services.db["eventid_pduid"].insert(event.as_bytes(), id.as_bytes());
		services.db["pduid_pdu"].raw_put(id, Json(pdu));
	}

	async fn assert_previews(services: &Services, root: &mut Pdu) -> Result {
		services
			.pdu_metadata
			.bundle_thread_previews(user_id!("@reader:localhost"), root)
			.await?;
		let unsigned = unsigned_of(root);
		let thread = &unsigned["m.relations"]["m.thread"];
		assert_eq!(thread[TITLE]["event_id"], "$new-title:localhost");
		assert_eq!(thread[REPLY]["event_id"], "$reply:localhost");
		Ok(())
	}

	#[test]
	fn thread_latest_load_error_drops_bundle() {
		let mut pdu = member_event(&json!({
			"age": 4612,
			"m.relations": {
				"m.replace": { "event_id": "$edit:example.com" },
				"m.thread": { "count": 3 },
			},
		}));

		let latest: Option<()> = thread_result_or_drop(&mut pdu, Err("missing latest event"));

		assert!(latest.is_none(), "load failure returned a latest event");

		let unsigned = unsigned_of(&pdu);

		assert!(
			unsigned["m.relations"].get("m.thread").is_none(),
			"failed load retained the thread bundle",
		);

		assert_eq!(
			unsigned["m.relations"]["m.replace"],
			json!({ "event_id": "$edit:example.com" }),
			"failed load removed a sibling relation",
		);
		assert_eq!(unsigned["age"], 4612, "failed load removed outer unsigned data");
	}

	#[test]
	fn swapped_latest_carries_no_stored_aggregations() {
		let hidden = json!({ "event_id": "$hidden:example.com" });
		let mut root = member_event(&json!({
			"m.relations": { "m.thread": { "count": 2, "latest_event": hidden } },
		}));

		// A reply rooting a thread of its own, as an older release allowed.
		let latest = member_event(&json!({ "m.relations": { "m.thread": { "count": 1 } } }));

		assert!(apply_thread_view(&mut root, Some((1, Some(latest)))).is_some());

		let thread = &unsigned_of(&root)["m.relations"]["m.thread"];

		assert_eq!(thread["count"], 1);
		assert_eq!(thread["latest_event"]["event_id"], "$member:example.com");
		assert!(
			thread["latest_event"].get("unsigned").is_none(),
			"the swapped-in reply kept its stored aggregations",
		);
	}

	fn member_event(unsigned: &Value) -> Pdu {
		from_value(json!({
			"type": "m.room.member",
			"content": { "membership": "join" },
			"event_id": "$member:example.com",
			"room_id": "!room:example.com",
			"sender": "@alice:example.com",
			"state_key": "@alice:example.com",
			"prev_events": ["$prev:example.com"],
			"auth_events": ["$auth:example.com"],
			"origin_server_ts": 1_838_188_000,
			"depth": 12,
			"hashes": { "sha256": "thishashcoversallfieldsincasethisisredacted" },
			"unsigned": unsigned,
		}))
		.expect("test fixture should deserialize as a valid PDU")
	}

	fn unsigned_of(pdu: &Pdu) -> Value {
		let unsigned = pdu
			.unsigned
			.as_ref()
			.expect("unsigned data should remain");

		from_str(unsigned.json().get()).expect("unsigned data should be valid JSON")
	}
}
