//! Shared fixtures for filtered room-state tests and the release benchmark.

#![allow(dead_code)]

use std::sync::Arc;

use axum::{
	Router,
	body::Body,
	http::{Request, StatusCode, header},
};
use serde_json::{Value, json};
use tuwunel_api::router::state::{self, Guard};
use tuwunel_core::{
	Result,
	ruma::{OwnedRoomId, OwnedUserId, RoomId, UserId, device_id},
};
use tuwunel_service::Services;
use url::form_urlencoded;

use crate::support::{api_router, openid::send};

pub(crate) const BASE: &str = "/_matrix/client/v3";
pub(crate) const CREATE: &str = "m.room.create";
pub(crate) const ENCRYPTION: &str = "m.room.encryption";
pub(crate) const HISTORY: &str = "m.room.history_visibility";
pub(crate) const MEMBER: &str = "m.room.member";
pub(crate) const TOMBSTONE: &str = "m.room.tombstone";
pub(crate) const TAGS: &str = "com.mindroom.thread.tags";
pub(crate) const FORK_TYPES: [&str; 5] = [CREATE, ENCRYPTION, HISTORY, TOMBSTONE, MEMBER];

pub(crate) struct Client<'a> {
	pub(crate) user: OwnedUserId,
	pub(crate) router: &'a Router,
	token: String,
}

pub(crate) fn router(services: &Arc<Services>) -> (Router, Guard) {
	let (state, guard) = state::create(services.clone());
	(api_router(&services.server).with_state(state), guard)
}

impl<'a> Client<'a> {
	pub(crate) async fn new(router: &'a Router, services: &Services, name: &str) -> Result<Self> {
		let user = UserId::parse(format!("@{name}:localhost"))?;
		let (token, expiry) = services.users.generate_access_token(false);
		services.users.create(&user, None, None).await?;
		services
			.users
			.create_device(
				&user,
				Some(device_id!("STATE")),
				(Some(&token), expiry),
				None,
				None,
				None,
			)
			.await?;
		Ok(Self { user, router, token })
	}

	pub(crate) async fn create_room(&self, encrypted: bool) -> Result<OwnedRoomId> {
		let initial_state = if encrypted {
			json!([{"type": ENCRYPTION, "content": {"algorithm": "m.megolm.v1.aes-sha2"}}])
		} else {
			json!([])
		};
		let body = self
			.ok(
				"POST",
				&format!("{BASE}/createRoom"),
				Some(json!({"initial_state": initial_state})),
			)
			.await;
		Ok(RoomId::parse(body["room_id"].as_str().expect("room ID"))?)
	}

	pub(crate) async fn put_state(
		&self,
		room: &RoomId,
		kind: &str,
		key: &str,
		content: Value,
	) -> Value {
		let path =
			format!("{BASE}/rooms/{}/state/{}/{}", enc(room.as_str()), enc(kind), enc(key));
		self.ok("PUT", &path, Some(content)).await
	}

	pub(crate) async fn action(&self, room: &RoomId, action: &str, body: Value) {
		self.ok("POST", &format!("{BASE}/rooms/{}/{action}", enc(room.as_str())), Some(body))
			.await;
	}

	pub(crate) fn state_request(&self, room: &RoomId, query: &str) -> Request<Body> {
		request("GET", &state_uri(room, query), Some(&self.token), None)
	}

	pub(crate) async fn get_state(&self, room: &RoomId, query: &str) -> (StatusCode, Value) {
		send(self.router, self.state_request(room, query)).await
	}

	pub(crate) async fn get_state_ok(&self, room: &RoomId, query: &str) -> Value {
		self.ok("GET", &state_uri(room, query), None)
			.await
	}

	pub(crate) async fn ok(&self, method: &str, uri: &str, body: Option<Value>) -> Value {
		let (status, body) =
			send(self.router, request(method, uri, Some(&self.token), body)).await;
		assert_eq!(status, StatusCode::OK, "{method} {uri}: {body}");
		body
	}
}

pub(crate) fn state_uri(room: &RoomId, query: &str) -> String {
	let room = enc(room.as_str());
	if query.is_empty() {
		format!("{BASE}/rooms/{room}/state")
	} else {
		format!("{BASE}/rooms/{room}/state?{query}")
	}
}

pub(crate) fn types_query(types: &[&str]) -> String {
	form_urlencoded::Serializer::new(String::new())
		.append_pair("io.mindroom.types", &json!(types).to_string())
		.finish()
}

pub(crate) fn request(
	method: &str,
	uri: &str,
	token: Option<&str>,
	body: Option<Value>,
) -> Request<Body> {
	let mut request = Request::builder()
		.method(method)
		.uri(uri)
		.header("X-Forwarded-For", "127.0.0.1");
	if let Some(token) = token {
		request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
	}
	request
		.header(header::CONTENT_TYPE, "application/json")
		.body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
		.expect("valid fixture request")
}

pub(crate) fn enc(value: &str) -> String {
	form_urlencoded::byte_serialize(value.as_bytes()).collect()
}
