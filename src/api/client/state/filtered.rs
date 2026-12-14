use ruma::{RoomId, UserId, api::client::state::get_state_events};
use tuwunel_core::{Result, err};
use tuwunel_matrix::Event;
use tuwunel_service::{Services, rooms::state_accessor::StateTypeFilter};

const PARAM: &str = "io.mindroom.types";

pub(super) fn parse_state_type_filter(
	raw_query: Option<&str>,
) -> Result<Option<StateTypeFilter>> {
	let invalid =
		|| err!(Request(InvalidParam("{PARAM} must be a single JSON array of strings.")));
	let mut filter = None;
	for param in raw_query
		.unwrap_or_default()
		.split('&')
		.filter(|p| !p.is_empty())
	{
		let (name, value) = param.split_once('=').unwrap_or((param, ""));
		let Some(name) = decode(name) else { continue };
		if name != PARAM {
			continue;
		}
		if filter.is_some() {
			return Err(invalid());
		}
		let value = decode(value).ok_or_else(invalid)?;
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
) -> Result<get_state_events::v3::Response> {
	let pdus = services
		.state_accessor
		.state_filtered_pdus_strict(room_id, sender_user, filter)
		.await?;
	let room_state = pdus.into_iter().map(Event::into_format).collect();
	Ok(get_state_events::v3::Response { room_state })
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
			parse_state_type_filter(Some("&other=%FF&foo%=1&"))
				.unwrap()
				.is_none()
		);
		let filter = parse_state_type_filter(Some("io%2Emindroom.types=%5B%22a+b=c%22%5D"))
			.unwrap()
			.unwrap();
		assert!(filter.matches("a b=c"));
		let repeated = "io.mindroom.types=[]&io.mindroom%2Etypes=[]";
		assert!(parse_state_type_filter(Some(repeated)).is_err());
	}
}
