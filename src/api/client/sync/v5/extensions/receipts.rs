use ruma::{RoomId, api::client::sync::sync_events::v5::response::Receipts};

use super::{Connection, Window, selector};
use crate::sync::v5::range::Results;

pub(super) fn collect_ranges(
	conn: &Connection,
	window: &Window,
	ranges: &mut Results,
) -> Receipts {
	let rooms = selected_receipt_rooms(conn, window)
		.filter_map(|room_id| {
			ranges
				.take_receipts(room_id)
				.map(|event| (room_id.to_owned(), event))
		})
		.collect();

	Receipts { rooms }
}

pub(in crate::sync::v5) fn selected_receipt_rooms<'a>(
	conn: &'a Connection,
	window: &'a Window,
) -> impl Iterator<Item = &'a RoomId> + 'a {
	let implicit = conn
		.extensions
		.receipts
		.lists
		.as_deref()
		.map(<[_]>::iter);

	let explicit = conn
		.extensions
		.receipts
		.rooms
		.as_deref()
		.map(<[_]>::iter);

	selector(conn, window, implicit, explicit)
}
