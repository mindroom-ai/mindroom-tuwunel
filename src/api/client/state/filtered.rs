use futures::{StreamExt, stream};
use ruma::{RoomId, UserId, events::AnyStateEvent, serde::Raw};
use tuwunel_core::{Result, err, utils::stream::BroadbandExt};
use tuwunel_matrix::Event;
use tuwunel_service::{Services, rooms::state_accessor::StateTypeFilter};

use crate::with_membership;

pub(super) fn parse_state_type_filter(
	raw_query: Option<&str>,
) -> Result<Option<StateTypeFilter>> {
	let invalid =
		|| err!(Request(InvalidParam("cc.koja.types must be a single JSON array of strings.")));
	let mut filter = None;
	for param in raw_query
		.unwrap_or_default()
		.split('&')
		.filter(|p| !p.is_empty())
	{
		let (name, value) = param
			.split_once('=')
			.map_or((param, None), |(name, value)| (name, Some(value)));
		let name = decode(name).ok_or_else(invalid)?;
		if name != "cc.koja.types" {
			continue;
		}
		if filter.is_some() {
			return Err(invalid());
		}
		let value = value.and_then(decode).ok_or_else(invalid)?;
		let types = serde_json::from_str::<Vec<String>>(&value).map_err(|_| invalid())?;
		filter = Some(StateTypeFilter::from_patterns(types));
	}

	Ok(filter)
}

fn decode(value: &str) -> Option<String> {
	let mut decoded = Vec::with_capacity(value.len());
	let mut bytes = value.bytes();
	while let Some(byte) = bytes.next() {
		decoded.push(match byte {
			| b'%' => (hex(bytes.next()?)? << 4) | hex(bytes.next()?)?,
			| b'+' => b' ',
			| byte => byte,
		});
	}
	String::from_utf8(decoded).ok()
}

fn hex(byte: u8) -> Option<u8> { u8::try_from(char::from(byte).to_digit(16)?).ok() }

pub(super) async fn room_state(
	services: &Services,
	sender_user: &UserId,
	room_id: &RoomId,
	filter: &StateTypeFilter,
) -> Result<Vec<Raw<AnyStateEvent>>> {
	// The selector checks access too, and can report a damaged visibility snapshot
	// instead of converting an unreadable history-visibility decision to a denial.
	let shortstatehash = services
		.state_accessor
		.user_visible_shortstatehash(sender_user, room_id, None)
		.await?
		.ok_or_else(|| {
			err!(Request(Forbidden("You don't have permission to view the room state.")))
		})?;

	let pdus = services
		.state_accessor
		.state_filtered_pdus_strict(room_id, shortstatehash, filter)
		.await?;
	if pdus.is_empty() {
		return Ok(Vec::new());
	}

	let encrypted = services
		.state_accessor
		.is_encrypted_room_checked(room_id)
		.await;
	Ok(stream::iter(pdus)
		.map(|pdu| pdu.served_unfolded_to(Some(sender_user)))
		.broad_then(async |pdu| with_membership(services, pdu, sender_user, encrypted).await)
		.map(Event::into_format)
		.collect()
		.await)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn decodes_form_components_strictly() {
		assert_eq!(decode("a+%2B%C3%a9=%26").as_deref(), Some("a +é=&"));
		for malformed in ["%", "%1", "%GG", "%+1", "%FF", "%C3%20"] {
			assert_eq!(decode(malformed), None, "{malformed}");
		}
	}

	#[test]
	fn recognizes_only_the_decoded_parameter_name() {
		assert!(parse_state_type_filter(None).unwrap().is_none());
		assert!(
			parse_state_type_filter(Some("&other=%FF&"))
				.unwrap()
				.is_none()
		);
		let filter = parse_state_type_filter(Some("cc%2Ekoja.types=%5B%22a+b=c%22%5D"))
			.unwrap()
			.unwrap();
		assert!(filter.matches("a b=c"));
		assert!(parse_state_type_filter(Some("cc.koja.types=[]&cc.koja%2Etypes=[]")).is_err());
	}
}
