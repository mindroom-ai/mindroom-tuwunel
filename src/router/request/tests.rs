use std::{convert::Infallible, sync::Arc};

use axum::{
	Extension, Router,
	body::{Body, HttpBody as _, to_bytes},
	extract::State,
	routing::get,
};
use http::{Method, Request, StatusCode, Version};
use tokio::task::yield_now;
use tower::service_fn;
use tuwunel_core::server::{
	BodyBudget, BodyBudgetClass, BodyBudgetGuard, BodyBudgetLimits, RequestBodyLease,
};

use super::dispatch;

#[tokio::test]
async fn headerless_http2_get_is_accounted_until_the_handler_returns() {
	let budget = Arc::new(BodyBudget::default());
	let router = Router::new()
		.route("/", get(accounted_handler))
		.with_state(budget.clone());
	let request = Request::builder()
		.method(Method::GET)
		.uri("/")
		.version(Version::HTTP_2)
		.body(Body::from("data"))
		.unwrap();

	assert!(request.headers().is_empty());
	assert!(!request.body().is_end_stream());

	let response = dispatch(request, router).await;
	assert_eq!(response.status(), StatusCode::OK);
	assert_eq!(budget.in_flight_total(), 0);
}

async fn accounted_handler(
	State(budget): State<Arc<BodyBudget>>,
	Extension(lease): Extension<RequestBodyLease>,
	body: Body,
) -> StatusCode {
	let body = to_bytes(body, 16).await.unwrap();
	assert_eq!(body.as_ref(), b"data");
	let limits = BodyBudgetLimits::from_max_request_size(16);
	let mut guard = BodyBudgetGuard::new(&budget, BodyBudgetClass::Authenticated, limits);
	assert!(guard.try_reserve(body.len()));
	guard.transfer_to(&lease);
	drop(lease);

	yield_now().await;
	assert_eq!(budget.in_flight_authenticated(), body.len());

	StatusCode::OK
}

#[tokio::test]
async fn end_of_stream_requests_do_not_get_a_lease() {
	for method in [Method::GET, Method::POST, Method::DELETE] {
		let request = Request::builder()
			.method(method)
			.body(Body::empty())
			.unwrap();
		assert!(request.body().is_end_stream());

		let inner = service_fn(async |request: Request<Body>| {
			assert!(
				request
					.extensions()
					.get::<RequestBodyLease>()
					.is_none()
			);
			Ok::<_, Infallible>(StatusCode::OK)
		});
		assert_eq!(dispatch(request, inner).await.status(), StatusCode::OK);
	}
}
