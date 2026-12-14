use ruma::{RoomId, UserId, events::AnyStateEvent, serde::Raw};
use tuwunel_core::{Result, err};
use tuwunel_matrix::Event;
use tuwunel_service::{Services, rooms::state_accessor::StateTypeFilter};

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
		let Some(name) = decode(name) else { continue };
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
	let pdus = services
		.state_accessor
		.state_filtered_pdus_strict(room_id, sender_user, filter)
		.await?;
	Ok(pdus.into_iter().map(Event::into_format).collect())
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
		let filter = parse_state_type_filter(Some("cc%2Ekoja.types=%5B%22a+b=c%22%5D"))
			.unwrap()
			.unwrap();
		assert!(filter.matches("a b=c"));
		assert!(parse_state_type_filter(Some("cc.koja.types=[]&cc.koja%2Etypes=[]")).is_err());
	}
}
