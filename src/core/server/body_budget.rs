//! Lock-free byte pools and request-scoped ownership of body reservations.

use std::{
	sync::{
		Arc, Mutex, PoisonError,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};

/// Maximum body size for a request without authentication: one 64 KiB Matrix JSON object.
pub const MAX_ANONYMOUS_BODY_BYTES: usize = 64 * 1024;

/// Divisor of the configured receive timeout for the total anonymous read time.
pub const ANONYMOUS_BODY_TIMEOUT_DIVISOR: u32 = 5;

/// Derives the anonymous body deadline from the configured idle timeout.
///
/// A zero receive timeout is a zero-duration timer, not an unlimited timeout.
#[must_use]
pub fn anonymous_body_timeout(receive_timeout_secs: u64) -> Duration {
	Duration::from_secs(receive_timeout_secs)
		.checked_div(ANONYMOUS_BODY_TIMEOUT_DIVISOR)
		.expect("the anonymous timeout divisor is nonzero")
}

/// Upper bounds on bytes reserved in each pool, derived from current configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyBudgetLimits {
	/// Largest authenticated request eligible to use the small-request headroom.
	pub small_request_bytes: usize,
	/// Total for unauthenticated client requests.
	pub anonymous: usize,
	/// Total for server-signed requests.
	pub federation: usize,
	/// Authenticated pool ceiling when admitting a request above the small threshold.
	pub authenticated_large: usize,
	/// Authenticated pool ceiling when admitting a request within the small threshold.
	pub authenticated: usize,
}

impl BodyBudgetLimits {
	/// Computes pool limits without scaling the anonymous ceiling with large uploads.
	#[must_use]
	pub fn from_max_request_size(max_request_size: usize) -> Self {
		let anonymous = (64 * MAX_ANONYMOUS_BODY_BYTES).min(max_request_size);
		let authenticated_large = max_request_size.saturating_mul(4);

		Self {
			small_request_bytes: MAX_ANONYMOUS_BODY_BYTES.min(max_request_size),
			anonymous,
			federation: max_request_size.saturating_mul(2),
			authenticated_large,
			authenticated: authenticated_large.saturating_add(anonymous),
		}
	}
}

/// Selects the pool a request must reserve in.
#[derive(Clone, Copy, Debug)]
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
	reserved: usize,
}

impl BodyBudgetGuard {
	/// Starts an empty reservation for one caller class.
	#[must_use]
	pub fn new(budget: &Arc<BodyBudget>, class: BodyBudgetClass) -> Self {
		Self {
			budget: budget.clone(),
			class,
			reserved: 0,
		}
	}

	/// Attempts to add bytes to the reservation without waiting for capacity.
	///
	/// A failed addition leaves previous reservations held. An authenticated
	/// body that grows beyond the small threshold must fit under the large ceiling.
	#[must_use]
	pub fn try_reserve(&mut self, bytes: usize, limits: BodyBudgetLimits) -> bool {
		if bytes == 0 {
			return true;
		}

		let Some(next_reserved) = self.reserved.checked_add(bytes) else {
			return false;
		};
		let limit = match self.class {
			| BodyBudgetClass::Authenticated if next_reserved > limits.small_request_bytes =>
				limits.authenticated_large,
			| BodyBudgetClass::Authenticated => limits.authenticated,
			| BodyBudgetClass::Anonymous => limits.anonymous,
			| BodyBudgetClass::Federation => limits.federation,
		};

		if self
			.budget
			.pool(self.class)
			.try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
				current
					.checked_add(bytes)
					.filter(|&next| next <= limit)
			})
			.is_err()
		{
			return false;
		}

		self.reserved = next_reserved;
		true
	}

	/// Hands the reservation to the request, or releases it if the request ended.
	pub fn transfer_to(self, lease: &RequestBodyLease) {
		if self.reserved == 0 {
			return;
		}

		let mut slot = lease
			.0
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		if let Some(guards) = slot.as_mut() {
			guards.push(self);
		} else {
			drop(slot);
			drop(self);
		}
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

/// Owns a request's reservations after collection, independent of lease clones.
#[clippy::has_significant_drop]
pub struct RequestBodyGuard(Arc<RequestBodySlot>);

/// Lets an extractor hand its reservation to the guard for the whole request.
#[derive(Clone, Debug)]
pub struct RequestBodyLease(Arc<RequestBodySlot>);

// Some while the request is open. The lock only coordinates ownership handoff;
// collecting or releasing bytes never holds it.
type RequestBodySlot = Mutex<Option<Vec<BodyBudgetGuard>>>;

impl RequestBodyGuard {
	/// Starts request-scoped accounting with no reservations yet.
	#[must_use]
	pub fn new() -> Self { Self(Arc::new(Mutex::new(Some(Vec::new())))) }

	/// Creates a lease to insert into HTTP request extensions.
	#[must_use]
	pub fn lease(&self) -> RequestBodyLease { RequestBodyLease(self.0.clone()) }
}

impl Default for RequestBodyGuard {
	fn default() -> Self { Self::new() }
}

impl Drop for RequestBodyGuard {
	fn drop(&mut self) {
		let guards = self
			.0
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.take();
		drop(guards);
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
		BodyBudgetGuard, BodyBudgetLimits, RequestBodyGuard, anonymous_body_timeout,
	};

	const LIMITS: BodyBudgetLimits = BodyBudgetLimits {
		small_request_bytes: 2,
		anonymous: 4,
		federation: 8,
		authenticated_large: 16,
		authenticated: 20,
	};

	fn counts(budget: &BodyBudget) -> (usize, usize, usize) {
		(
			budget.in_flight_authenticated(),
			budget.in_flight_anonymous(),
			budget.in_flight_federation(),
		)
	}

	#[test]
	fn pool_limits_follow_the_request_limit_except_for_the_anonymous_ceiling() {
		const MIB: usize = 1024 * 1024;
		let limits = BodyBudgetLimits::from_max_request_size(24 * MIB);

		assert_eq!(limits, BodyBudgetLimits {
			small_request_bytes: 64 * 1024,
			anonymous: 4 * MIB,
			federation: 48 * MIB,
			authenticated_large: 96 * MIB,
			authenticated: 100 * MIB,
		});
		assert_eq!(BodyBudgetLimits::from_max_request_size(3), BodyBudgetLimits {
			small_request_bytes: 3,
			anonymous: 3,
			federation: 6,
			authenticated_large: 12,
			authenticated: 15,
		});

		let saturated = BodyBudgetLimits::from_max_request_size(usize::MAX);
		assert_eq!(saturated.authenticated_large, usize::MAX);
		assert_eq!(saturated.authenticated, usize::MAX);
		assert_eq!(saturated.federation, usize::MAX);
		assert_eq!(saturated.anonymous, limits.anonymous);
	}

	#[test]
	fn deadline_uses_the_idle_timeout_fraction_including_zero() {
		assert_eq!(anonymous_body_timeout(75), Duration::from_secs(15));
		assert_eq!(anonymous_body_timeout(5), Duration::from_secs(1));
		assert_eq!(anonymous_body_timeout(1), Duration::from_millis(200));
		assert_eq!(anonymous_body_timeout(0), Duration::ZERO);
	}

	#[test]
	fn filling_one_pool_does_not_reduce_the_others() {
		let budget = Arc::new(BodyBudget::default());
		let mut anonymous = BodyBudgetGuard::new(&budget, Anonymous);
		let mut federation = BodyBudgetGuard::new(&budget, Federation);
		let mut local = BodyBudgetGuard::new(&budget, Authenticated);

		assert!(anonymous.try_reserve(LIMITS.anonymous, LIMITS));
		assert!(!anonymous.try_reserve(1, LIMITS));
		assert!(federation.try_reserve(LIMITS.federation, LIMITS));
		assert!(!federation.try_reserve(1, LIMITS));
		assert!(local.try_reserve(LIMITS.authenticated_large, LIMITS));
		assert!(!local.try_reserve(1, LIMITS));
		assert_eq!(counts(&budget), (16, 4, 8));
		assert_eq!(budget.in_flight_total(), 28);

		drop((local, anonymous, federation));
		assert_eq!(counts(&budget), (0, 0, 0));
	}

	#[test]
	fn small_requests_can_use_headroom_but_cannot_grow_past_the_threshold() {
		let budget = Arc::new(BodyBudget::default());
		let uploads = [(); 4].map(|()| {
			let mut guard = BodyBudgetGuard::new(&budget, Authenticated);
			assert!(guard.try_reserve(4, LIMITS));
			guard
		});
		assert_eq!(budget.in_flight_authenticated(), LIMITS.authenticated_large);

		let mut next = BodyBudgetGuard::new(&budget, Authenticated);
		assert!(!next.try_reserve(3, LIMITS), "a large frame cannot use the headroom");
		assert!(next.try_reserve(2, LIMITS), "a small request may use the headroom");
		assert!(!next.try_reserve(1, LIMITS), "a growing request must fit the large ceiling");

		let mut small = BodyBudgetGuard::new(&budget, Authenticated);
		assert!(small.try_reserve(2, LIMITS));
		assert_eq!(budget.in_flight_authenticated(), LIMITS.authenticated);
		assert!(!BodyBudgetGuard::new(&budget, Authenticated).try_reserve(1, LIMITS));

		drop(uploads);
		assert!(next.try_reserve(1, LIMITS), "the large ceiling has room again");
		assert_eq!(budget.in_flight_authenticated(), 5);
		drop((next, small));
		assert_eq!(budget.in_flight_total(), 0);
	}

	#[test]
	fn zero_bytes_succeed_and_overflow_does_not_wrap() {
		let budget = Arc::new(BodyBudget::default());
		let mut guard = BodyBudgetGuard::new(&budget, Authenticated);
		let limits = BodyBudgetLimits::from_max_request_size(usize::MAX);

		assert!(guard.try_reserve(usize::MAX, limits));
		assert!(!guard.try_reserve(1, limits));
		assert!(!BodyBudgetGuard::new(&budget, Authenticated).try_reserve(1, limits));
		assert!(guard.try_reserve(0, LIMITS), "zero bytes pass even after a limit shrinks");
		assert_eq!(counts(&budget), (usize::MAX, 0, 0));

		let mut anonymous = BodyBudgetGuard::new(&budget, Anonymous);
		assert!(anonymous.try_reserve(1, limits));
		assert_eq!(budget.in_flight_total(), usize::MAX);

		drop((guard, anonymous));
		assert_eq!(counts(&budget), (0, 0, 0));
	}

	#[test]
	fn lease_holds_all_classes_until_request_ends() {
		let budget = Arc::new(BodyBudget::default());
		let request = RequestBodyGuard::new();
		let lease = request.lease();
		let clone = lease.clone();

		BodyBudgetGuard::new(&budget, Anonymous).transfer_to(&lease);
		for (class, bytes) in [(Anonymous, 4), (Federation, 8), (Authenticated, 4)] {
			let mut guard = BodyBudgetGuard::new(&budget, class);
			assert!(guard.try_reserve(bytes, LIMITS));
			guard.transfer_to(&lease);
		}

		drop(lease);
		assert_eq!(counts(&budget), (4, 4, 8));
		drop(request);
		assert_eq!(counts(&budget), (0, 0, 0));

		let mut late = BodyBudgetGuard::new(&budget, Federation);
		assert!(late.try_reserve(1, LIMITS));
		late.transfer_to(&clone);
		assert_eq!(counts(&budget), (0, 0, 0), "a late transfer releases immediately");
		drop(clone);
		assert_eq!(counts(&budget), (0, 0, 0));
	}

	#[test]
	fn concurrent_reservations_do_not_exceed_the_pool() {
		let budget = Arc::new(BodyBudget::default());
		let contenders = [Anonymous; 4].map(|class| {
			let budget = budget.clone();
			thread::spawn(move || {
				let mut guard = BodyBudgetGuard::new(&budget, class);
				guard
					.try_reserve(LIMITS.anonymous, LIMITS)
					.then_some(guard)
			})
		});
		// A winning reservation stays held even after its thread returns.
		let winners = contenders.map(|thread| thread.join().unwrap());

		assert_eq!(winners.iter().flatten().count(), 1);
		assert_eq!(counts(&budget), (0, 4, 0));
		drop(winners);
		assert_eq!(counts(&budget), (0, 0, 0));
	}

	#[test]
	fn transfers_racing_with_request_drop_do_not_leak() {
		let budget = Arc::new(BodyBudget::default());
		for _ in 0..32 {
			let request = RequestBodyGuard::new();
			let lease = request.lease();
			let mut guard = BodyBudgetGuard::new(&budget, Anonymous);
			assert!(guard.try_reserve(1, LIMITS));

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

			assert_eq!(counts(&budget), (0, 0, 0));
		}
	}
}
