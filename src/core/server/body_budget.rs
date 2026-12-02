//! Byte pools and request-scoped ownership of reservations.
//!
//! Admission is lock-free. A short lock coordinates handoff to the request.

use std::{
	mem::replace,
	sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};

use crate::utils::mutex::MutexExt;

/// Maximum body size for a request without authentication: one 64 KiB Matrix JSON object.
pub const MAX_ANONYMOUS_BODY_BYTES: usize = 64 * 1024;

/// Small anonymous bodies can use reserved headroom, e.g. login and token requests.
pub const SMALL_ANONYMOUS_BODY_BYTES: usize = 4 * 1024;

/// Divisor of the configured receive timeout for the total anonymous read time.
const ANONYMOUS_BODY_TIMEOUT_DIVISOR: u32 = 5;

/// Caps the anonymous body size at the configured per-request limit.
#[must_use]
pub fn anonymous_body_limit(max_request_size: usize) -> usize {
	MAX_ANONYMOUS_BODY_BYTES.min(max_request_size)
}

/// Derives the anonymous body deadline from the configured idle timeout.
///
/// A zero receive timeout is a zero-duration timer, not an unlimited timeout.
#[must_use]
pub fn anonymous_body_timeout(receive_timeout_secs: u64) -> Duration {
	Duration::from_secs(receive_timeout_secs)
		.checked_div(ANONYMOUS_BODY_TIMEOUT_DIVISOR)
		.expect("the anonymous timeout divisor is nonzero")
}

/// Upper bounds on in-flight bytes in one pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolLimits {
	/// Largest request eligible to use the pool's small-request headroom.
	pub small_request_bytes: usize,
	/// Pool ceiling for requests above `small_request_bytes`.
	pub large: usize,
	/// Total pool ceiling, including headroom reserved for small requests.
	pub total: usize,
}

/// Upper bounds on bytes reserved in each pool, derived from current configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyBudgetLimits {
	/// Unauthenticated client requests.
	pub anonymous: PoolLimits,
	/// Server-signed requests.
	pub federation: PoolLimits,
	/// Authenticated local, appservice or MAS requests.
	pub authenticated: PoolLimits,
}

impl BodyBudgetLimits {
	/// Computes pool limits without scaling the anonymous ceiling with large uploads.
	#[must_use]
	pub fn from_max_request_size(max_request_size: usize) -> Self {
		const MIB: usize = 1024 * 1024;

		let trusted_large = max_request_size.saturating_mul(4);
		let trusted = PoolLimits {
			small_request_bytes: MAX_ANONYMOUS_BODY_BYTES,
			large: trusted_large,
			total: trusted_large.saturating_add(4 * MIB),
		};

		Self {
			anonymous: PoolLimits {
				small_request_bytes: SMALL_ANONYMOUS_BODY_BYTES,
				large: 4 * MIB,
				total: 5 * MIB,
			},
			federation: trusted,
			authenticated: trusted,
		}
	}

	/// Returns the limits that apply to the given request class.
	#[must_use]
	pub fn pool(&self, class: BodyBudgetClass) -> PoolLimits {
		match class {
			| BodyBudgetClass::Authenticated => self.authenticated,
			| BodyBudgetClass::Anonymous => self.anonymous,
			| BodyBudgetClass::Federation => self.federation,
		}
	}
}

/// Selects the pool a request must reserve in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BodyBudgetClass {
	/// Authenticated local, appservice or MAS request.
	Authenticated,
	/// Unauthenticated client request.
	Anonymous,
	/// Server-signed request.
	Federation,
}

/// Server-wide in-flight body byte counts in disjoint pools.
#[derive(Debug, Default)]
pub struct BodyBudget {
	authenticated: AtomicUsize,
	anonymous: AtomicUsize,
	federation: AtomicUsize,
}

impl BodyBudget {
	/// Reports bytes reserved in the authenticated pool.
	#[must_use]
	pub fn in_flight_authenticated(&self) -> usize { self.authenticated.load(Ordering::Acquire) }

	/// Reports bytes reserved in the anonymous pool.
	#[must_use]
	pub fn in_flight_anonymous(&self) -> usize { self.anonymous.load(Ordering::Acquire) }

	/// Reports bytes reserved in the federation pool.
	#[must_use]
	pub fn in_flight_federation(&self) -> usize { self.federation.load(Ordering::Acquire) }

	/// Reports the sum of independently sampled pool counts, saturating on overflow.
	#[must_use]
	pub fn in_flight_total(&self) -> usize {
		self.in_flight_authenticated()
			.saturating_add(self.in_flight_anonymous())
			.saturating_add(self.in_flight_federation())
	}

	fn pool(&self, class: BodyBudgetClass) -> &AtomicUsize {
		match class {
			| BodyBudgetClass::Authenticated => &self.authenticated,
			| BodyBudgetClass::Anonymous => &self.anonymous,
			| BodyBudgetClass::Federation => &self.federation,
		}
	}
}

/// Holds reservations during collection and returns them unless handed to the request.
#[derive(Debug)]
#[clippy::has_significant_drop]
pub struct BodyBudgetGuard {
	budget: Arc<BodyBudget>,
	class: BodyBudgetClass,
	limits: PoolLimits,
	known_large: bool,
	reserved: usize,
}

impl BodyBudgetGuard {
	/// Starts an empty reservation without a known size.
	#[must_use]
	pub fn new(
		budget: &Arc<BodyBudget>,
		class: BodyBudgetClass,
		limits: BodyBudgetLimits,
	) -> Self {
		Self::new_with_large_hint(budget, class, limits, false)
	}

	/// Starts an empty reservation. A known-large body cannot use small-request
	/// headroom, even for its first frame.
	#[must_use]
	pub fn new_with_large_hint(
		budget: &Arc<BodyBudget>,
		class: BodyBudgetClass,
		limits: BodyBudgetLimits,
		known_large: bool,
	) -> Self {
		Self {
			budget: budget.clone(),
			class,
			limits: limits.pool(class),
			known_large,
			reserved: 0,
		}
	}

	/// Attempts to add bytes to the reservation without waiting for capacity.
	///
	/// A failed addition leaves previous reservations held. A known-large body
	/// must fit under the large ceiling from the first frame; other bodies do so
	/// once they grow beyond the small threshold.
	#[must_use]
	pub fn try_reserve(&mut self, bytes: usize) -> bool {
		if bytes == 0 {
			return true;
		}

		let Some(next_reserved) = self.reserved.checked_add(bytes) else {
			return false;
		};
		let limit = if self.known_large || next_reserved > self.limits.small_request_bytes {
			self.limits.large
		} else {
			self.limits.total
		};

		if !try_add(self.budget.pool(self.class), bytes, limit) {
			return false;
		}

		self.reserved = next_reserved;
		true
	}

	/// Hands a nonempty reservation to the request, replacing any previous one.
	/// If the request ended, releases the incoming reservation instead.
	pub fn transfer_to(self, lease: &RequestBodyLease) {
		if self.reserved == 0 {
			return;
		}

		let release = {
			let mut slot = lease.0.lock_adopting();
			match &mut *slot {
				| RequestBodySlot::Open(guard) => guard.replace(self),
				| RequestBodySlot::Closed => Some(self),
			}
		};
		drop(release);
	}
}

impl Drop for BodyBudgetGuard {
	fn drop(&mut self) {
		if self.reserved != 0 {
			self.budget
				.pool(self.class)
				.fetch_sub(self.reserved, Ordering::AcqRel);
		}
	}
}

fn try_add(pool: &AtomicUsize, bytes: usize, limit: usize) -> bool {
	pool.try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
		current
			.checked_add(bytes)
			.filter(|&next| next <= limit)
	})
	.is_ok()
}

/// Owns a request's reservation after collection, independent of lease clones.
#[clippy::has_significant_drop]
pub struct RequestBodyGuard(Arc<Mutex<RequestBodySlot>>);

/// Lets an extractor hand its reservation to the guard for the whole request.
#[derive(Clone, Debug)]
pub struct RequestBodyLease(Arc<Mutex<RequestBodySlot>>);

// The lock only coordinates ownership handoff; release reservations outside it.
#[derive(Debug)]
enum RequestBodySlot {
	Open(Option<BodyBudgetGuard>),
	Closed,
}

impl RequestBodyGuard {
	/// Starts request-scoped accounting with no reservations yet.
	#[must_use]
	pub fn new() -> Self { Self(Arc::new(Mutex::new(RequestBodySlot::Open(None)))) }

	/// Creates a lease to insert into HTTP request extensions.
	#[must_use]
	pub fn lease(&self) -> RequestBodyLease { RequestBodyLease(self.0.clone()) }
}

impl Default for RequestBodyGuard {
	fn default() -> Self { Self::new() }
}

impl Drop for RequestBodyGuard {
	fn drop(&mut self) {
		let slot = replace(&mut *self.0.lock_adopting(), RequestBodySlot::Closed);
		drop(slot);
	}
}

#[cfg(test)]
mod tests {
	use std::{
		sync::{Arc, Barrier},
		thread,
		time::Duration,
	};

	use super::{
		BodyBudget,
		BodyBudgetClass::{Anonymous, Authenticated, Federation},
		BodyBudgetGuard, BodyBudgetLimits, PoolLimits, RequestBodyGuard, anonymous_body_timeout,
	};

	const LIMITS: BodyBudgetLimits = BodyBudgetLimits {
		anonymous: PoolLimits {
			small_request_bytes: 2,
			large: 4,
			total: 6,
		},
		federation: PoolLimits {
			small_request_bytes: 2,
			large: 8,
			total: 10,
		},
		authenticated: PoolLimits {
			small_request_bytes: 2,
			large: 16,
			total: 18,
		},
	};

	#[test]
	fn pool_limits_keep_anonymous_capacity_fixed_and_scale_trusted_capacity() {
		const MIB: usize = 1024 * 1024;
		let limits = BodyBudgetLimits::from_max_request_size(24 * MIB);

		assert_eq!(limits.anonymous, PoolLimits {
			small_request_bytes: 4 * 1024,
			large: 4 * MIB,
			total: 5 * MIB,
		});
		assert_eq!(limits.authenticated, PoolLimits {
			small_request_bytes: 64 * 1024,
			large: 96 * MIB,
			total: 100 * MIB,
		});
		assert_eq!(limits.federation, limits.authenticated);

		let small = BodyBudgetLimits::from_max_request_size(1);
		assert_eq!(small.anonymous, limits.anonymous);
		assert_eq!(small.authenticated.total, 4 * MIB + 4);
	}

	#[test]
	fn deadline_uses_the_idle_timeout_fraction_including_zero() {
		assert_eq!(anonymous_body_timeout(75), Duration::from_secs(15));
		assert_eq!(anonymous_body_timeout(1), Duration::from_millis(200));
		assert_eq!(anonymous_body_timeout(0), Duration::ZERO);
	}

	#[test]
	fn filling_one_pool_does_not_reduce_the_others() {
		let budget = Arc::new(BodyBudget::default());
		let guards = [Anonymous, Federation, Authenticated].map(|class| {
			let mut guard = BodyBudgetGuard::new(&budget, class, LIMITS);
			assert!(guard.try_reserve(LIMITS.pool(class).large));
			assert!(!guard.try_reserve(1));
			guard
		});
		assert_eq!(budget.in_flight_anonymous(), 4);
		assert_eq!(budget.in_flight_federation(), 8);
		assert_eq!(budget.in_flight_authenticated(), 16);
		assert_eq!(budget.in_flight_total(), 28);

		drop(guards);
		assert_eq!(budget.in_flight_total(), 0);
	}

	#[test]
	fn small_requests_can_use_headroom_but_cannot_grow_past_the_threshold() {
		let budget = Arc::new(BodyBudget::default());
		for class in [Anonymous, Federation, Authenticated] {
			let pool = LIMITS.pool(class);
			let open = || BodyBudgetGuard::new(&budget, class, LIMITS);
			let mut upload = open();
			assert!(upload.try_reserve(pool.large));

			let mut declared_large =
				BodyBudgetGuard::new_with_large_hint(&budget, class, LIMITS, true);
			assert!(!declared_large.try_reserve(1));

			let mut small = open();
			assert!(!small.try_reserve(3));
			assert!(small.try_reserve(2));
			assert!(!small.try_reserve(1));
			assert!(!open().try_reserve(1));
			assert_eq!(budget.in_flight_total(), pool.total);

			drop(upload);
			assert!(small.try_reserve(1));
		}
		assert_eq!(budget.in_flight_total(), 0);
	}

	#[test]
	fn zero_bytes_succeed_and_overflow_does_not_wrap() {
		let budget = Arc::new(BodyBudget::default());
		let limits = BodyBudgetLimits::from_max_request_size(usize::MAX);
		let mut guard = BodyBudgetGuard::new(&budget, Authenticated, limits);

		assert_eq!(limits.authenticated.total, usize::MAX);
		assert!(guard.try_reserve(usize::MAX));
		assert!(!guard.try_reserve(1));
		assert!(!BodyBudgetGuard::new(&budget, Authenticated, limits).try_reserve(1));
		assert!(guard.try_reserve(0));
		assert_eq!(budget.in_flight_authenticated(), usize::MAX);

		let mut anonymous = BodyBudgetGuard::new(&budget, Anonymous, limits);
		assert!(anonymous.try_reserve(1));
		assert_eq!(budget.in_flight_total(), usize::MAX);
		drop((guard, anonymous));
		assert_eq!(budget.in_flight_total(), 0);
	}

	#[test]
	fn lease_holds_only_the_latest_nonempty_reservation_until_request_ends() {
		let budget = Arc::new(BodyBudget::default());
		let request = RequestBodyGuard::new();
		let lease = request.lease();
		let clone = lease.clone();
		let reserve = |class| {
			let mut guard = BodyBudgetGuard::new(&budget, class, LIMITS);
			assert!(guard.try_reserve(1));
			guard
		};

		reserve(Anonymous).transfer_to(&lease);
		assert_eq!(budget.in_flight_anonymous(), 1);
		reserve(Federation).transfer_to(&lease);
		assert_eq!(budget.in_flight_anonymous(), 0);
		BodyBudgetGuard::new(&budget, Federation, LIMITS).transfer_to(&lease);
		drop(lease);
		assert_eq!(budget.in_flight_federation(), 1);

		drop(request);
		assert_eq!(budget.in_flight_total(), 0);
		reserve(Authenticated).transfer_to(&clone);
		assert_eq!(budget.in_flight_total(), 0);
	}

	#[test]
	fn concurrent_reservations_do_not_exceed_the_pool() {
		const CONTENDERS: usize = 4;

		let budget = Arc::new(BodyBudget::default());
		let start = Barrier::new(CONTENDERS);
		thread::scope(|scope| {
			let contenders = [(); CONTENDERS].map(|()| {
				scope.spawn(|| {
					let mut guard = BodyBudgetGuard::new(&budget, Anonymous, LIMITS);
					_ = start.wait();
					guard
						.try_reserve(LIMITS.anonymous.large)
						.then_some(guard)
				})
			});
			let winners = contenders.map(|thread| thread.join().unwrap());
			assert_eq!(winners.iter().flatten().count(), 1);
			assert_eq!(budget.in_flight_anonymous(), 4);
		});
		assert_eq!(budget.in_flight_total(), 0);
	}

	#[test]
	fn transfers_racing_with_request_drop_do_not_leak() {
		let budget = Arc::new(BodyBudget::default());
		for _ in 0..32 {
			let request = RequestBodyGuard::new();
			let lease = request.lease();
			let mut guard = BodyBudgetGuard::new(&budget, Anonymous, LIMITS);
			assert!(guard.try_reserve(1));

			let start = Barrier::new(2);
			thread::scope(|scope| {
				let start_transfer = &start;
				scope.spawn(move || {
					_ = start_transfer.wait();
					guard.transfer_to(&lease);
				});
				_ = start.wait();
				drop(request);
			});

			assert_eq!(budget.in_flight_total(), 0);
		}
	}
}
