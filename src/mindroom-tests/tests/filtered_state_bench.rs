#![cfg(test)]

use std::time::{Duration, Instant};

use axum::{body::to_bytes, http::StatusCode};
use clap::Parser;
use serde_json::{Value, json};
use tower::ServiceExt;
use tuwunel::Args;
use tuwunel_core::{Result, ruma::RoomId};

#[path = "support/filtered_state.rs"]
mod fixture;
mod support;

use fixture::{Client, FORK_TYPES, TAGS, router, types_query};
use support::Harness;

const TAG_COUNT: usize = 6_000;
const WARMUP: usize = 5;
const SAMPLES: usize = 40;

#[test]
#[ignore = "release benchmark with 6,000 tag slots per room"]
fn filtered_state_release_benchmark() -> Result {
	// Do not feed libtest's --ignored / --show-output to the server CLI parser.
	let args = Args::try_parse_from(["tuwunel", "--test=fresh", "--test=cleanup"])?
		.with_maintenance()
		.with_database_path(&Args::test_database_path("filtered-state-bench"))
		.with_option("server_name=\"localhost\"")
		.with_option("logging.filter=\"warn\"");
	Harness::from_args(args)?.with_services(async |services| {
		let (router, _guard) = router(&services);
		let owner = Client::new(&router, &services, "benchmark").await?;
		let query = types_query(&FORK_TYPES);
		let tag_query = types_query(&[TAGS]);
		for encrypted in [false, true] {
			let room = owner.create_room(encrypted).await?;
			for tag in 0..TAG_COUNT {
				owner
					.put_state(
						&room,
						TAGS,
						&format!("$thread-root-{tag}"),
						json!({"tags": ["project", "inbox"]}),
					)
					.await;
			}

			let mut samples = [Vec::new(), Vec::new()];
			let mut counts = [0; 2];
			let mut sizes = [0; 2];
			for round in 0..WARMUP.saturating_add(SAMPLES) {
				let order = if round % 2 == 0 { [0, 1] } else { [1, 0] };
				for index in order {
					let query = if index == 0 { "" } else { &query };
					let (elapsed, events, bytes, tags) = read(&owner, &room, query).await;
					assert_eq!(tags, if index == 0 { TAG_COUNT } else { 0 });
					if index == 1 {
						assert_eq!(events, if encrypted { 4 } else { 3 });
					}
					counts[index] = events;
					sizes[index] = bytes;
					if round >= WARMUP {
						samples[index].push(elapsed);
					}
				}
			}
			let [full, filtered] = samples.map(percentiles);
			eprintln!(
				"encrypted={encrypted} samples={SAMPLES}: unfiltered p50={:?} p95={:?} ({} \
				 bytes, {} events); filtered p50={:?} p95={:?} ({} bytes, {} events); speedup \
				 p50={:.1}x p95={:.1}x",
				full[0],
				full[1],
				sizes[0],
				counts[0],
				filtered[0],
				filtered[1],
				sizes[1],
				counts[1],
				full[0].div_duration_f64(filtered[0]),
				full[1].div_duration_f64(filtered[1]),
			);
			assert!(
				filtered[1] < Duration::from_millis(200),
				"filtered state p95: {:?}",
				filtered[1]
			);
			if encrypted {
				let mut samples = Vec::new();
				let mut size = 0;
				for round in 0..WARMUP.saturating_add(SAMPLES) {
					let (elapsed, events, bytes, tags) = read(&owner, &room, &tag_query).await;
					assert_eq!((events, tags), (TAG_COUNT, TAG_COUNT));
					size = bytes;
					if round >= WARMUP {
						samples.push(elapsed);
					}
				}
				let [p50, p95] = percentiles(samples);
				eprintln!(
					"encrypted=true samples={SAMPLES}: all tags p50={p50:?} p95={p95:?} ({size} \
					 bytes, {TAG_COUNT} events)"
				);
				assert!(p95 < Duration::from_secs(1), "all encrypted tags p95: {p95:?}");
			}
		}
		Ok(())
	})
}

fn percentiles(mut samples: Vec<Duration>) -> [Duration; 2] {
	samples.sort_unstable();
	// Convert nearest ranks to zero-based indices.
	[50, 95].map(|percentile| {
		let rank = SAMPLES.saturating_mul(percentile).div_ceil(100);
		samples[rank.saturating_sub(1)]
	})
}

async fn read(owner: &Client<'_>, room: &RoomId, query: &str) -> (Duration, usize, usize, usize) {
	let request = owner.state_request(room, query);
	let start = Instant::now();
	let response = owner
		.router
		.clone()
		.oneshot(request)
		.await
		.expect("router response");
	assert_eq!(response.status(), StatusCode::OK);
	// Full state with thousands of tags exceeds the shared helper's 1 MiB cap.
	let bytes = to_bytes(response.into_body(), 16 << 20)
		.await
		.expect("benchmark response");
	let elapsed = start.elapsed();
	let events: Vec<Value> = serde_json::from_slice(&bytes).expect("state events");
	let tags = events
		.iter()
		.filter(|event| event["type"] == TAGS)
		.count();
	(elapsed, events.len(), bytes.len(), tags)
}
