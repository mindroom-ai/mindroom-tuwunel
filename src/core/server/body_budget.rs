//! Lock-free accounting for request bodies while they are collected and handled.

use std::{
	mem,
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicUsize, Ordering},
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
	/// Total across all requests.
	pub global: usize,
	/// Subset reserved by anonymous requests.
	pub anonymous: usize,
	/// Subset reserved by federation requests.
	pub federation: usize,
}

impl BodyBudgetLimits {
	/// Computes pool limits without scaling the anonymous ceiling with large uploads.
	#[must_use]
	pub fn from_max_request_size(max_request_size: usize) -> Self {
		let global = max_request_size.saturating_mul(4);

		Self {
			global,
			anonymous: (64 * MAX_ANONYMOUS_BODY_BYTES).min(global / 4),
			federation: global / 2,
		}
	}
}

/// Selects which pools a request must reserve in.
#[derive(Clone, Copy, Debug)]
pub enum BodyBudgetClass {
	/// Authenticated local, appservice or MAS request; uses only the global pool.
	Authenticated,
	/// Unauthenticated client request; uses both the anonymous and global pools.
	Anonymous,
	/// Server-signed request; uses both the federation and global pools.
	Federation,
}

/// Server-wide in-flight body byte counts.
#[derive(Debug, Default)]
pub struct BodyBudget {
	global: AtomicUsize,
	anonymous: AtomicUsize,
	federation: AtomicUsize,
}

impl BodyBudget {
	/// Reports bytes reserved in the global pool.
	#[must_use]
	pub fn in_flight_global(&self) -> usize { self.global.load(Ordering::Acquire) }

	/// Reports bytes reserved in the anonymous pool.
	#[must_use]
	pub fn in_flight_anonymous(&self) -> usize { self.anonymous.load(Ordering::Acquire) }

	/// Reports bytes reserved in the federation pool.
	#[must_use]
	pub fn in_flight_federation(&self) -> usize { self.federation.load(Ordering::Acquire) }

	fn class_pool(&self, class: BodyBudgetClass) -> Option<&AtomicUsize> {
		match class {
			| BodyBudgetClass::Authenticated => None,
			| BodyBudgetClass::Anonymous => Some(&self.anonymous),
			| BodyBudgetClass::Federation => Some(&self.federation),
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
		Self { budget: budget.clone(), class, reserved: 0 }
	}

	/// Attempts to add bytes to the reservation without waiting for capacity.
	///
	/// A failed addition rolls back the new bytes and leaves previous ones held.
	#[must_use]
	pub fn try_reserve(&mut self, bytes: usize, limits: BodyBudgetLimits) -> bool {
		if bytes == 0 {
			return true;
		}

		let pool = self.budget.class_pool(self.class);
		let limit = match self.class {
			| BodyBudgetClass::Authenticated => limits.global,
			| BodyBudgetClass::Anonymous => limits.anonymous,
			| BodyBudgetClass::Federation => limits.federation,
		};

		if pool.is_some_and(|pool| !try_add(pool, bytes, limit)) {
			return false;
		}

		if !try_add(&self.budget.global, bytes, limits.global) {
			if let Some(pool) = pool {
				pool.fetch_sub(bytes, Ordering::AcqRel);
			}

			return false;
		}

		// The global counter already holds all of these bytes without overflow.
		self.reserved = self.reserved.saturating_add(bytes);
		true
	}

	/// Hands the current reservation to the request, leaving the budget unchanged.
	///
	/// If the request has already ended, the reservation is released instead.
	///
	/// # Panics
	///
	/// The lease must belong to the same server budget as this reservation.
	pub fn transfer_to(&mut self, lease: &RequestBodyLease) {
		if self.reserved == 0 {
			return;
		}

		let slot = &lease.0;
		assert!(Arc::ptr_eq(&self.budget, &slot.budget), "mismatched request body budgets");

		let bytes = mem::take(&mut self.reserved);
		slot.held.global.fetch_add(bytes, Ordering::SeqCst);
		if let Some(pool) = slot.held.class_pool(self.class) {
			pool.fetch_add(bytes, Ordering::SeqCst);
		}

		// In the SeqCst order, if this load sees an open slot, the adds
		// precede the closer's swaps. Otherwise, drain the slot here;
		// each swap takes its bytes exactly once.
		if slot.closed.load(Ordering::SeqCst) {
			slot.release_all();
		}
	}
}

impl Drop for BodyBudgetGuard {
	fn drop(&mut self) {
		release(&self.budget.global, self.reserved);
		if let Some(pool) = self.budget.class_pool(self.class) {
			release(pool, self.reserved);
		}
	}
}

/// Owns a request's reservations after collection, independent of lease clones.
#[clippy::has_significant_drop]
pub struct RequestBodyGuard(Arc<RequestBodySlot>);

/// Lets an extractor hand its reservation to the guard for the whole request.
#[derive(Clone, Debug)]
pub struct RequestBodyLease(Arc<RequestBodySlot>);

#[derive(Debug)]
struct RequestBodySlot {
	held: BodyBudget,
	budget: Arc<BodyBudget>,
	closed: AtomicBool,
}

impl RequestBodyGuard {
	/// Starts request-scoped accounting with no bytes reserved yet.
	#[must_use]
	pub fn new(budget: &Arc<BodyBudget>) -> Self {
		Self(Arc::new(RequestBodySlot {
			held: BodyBudget::default(),
			budget: budget.clone(),
			closed: AtomicBool::new(false),
		}))
	}

	/// Creates a lease to insert into HTTP request extensions.
	#[must_use]
	pub fn lease(&self) -> RequestBodyLease { RequestBodyLease(self.0.clone()) }
}

impl Drop for RequestBodyGuard {
	fn drop(&mut self) {
		self.0.closed.store(true, Ordering::SeqCst);
		self.0.release_all();
	}
}

impl RequestBodySlot {
	fn release_all(&self) {
		release(&self.budget.global, self.held.global.swap(0, Ordering::SeqCst));
		release(&self.budget.anonymous, self.held.anonymous.swap(0, Ordering::SeqCst));
		release(&self.budget.federation, self.held.federation.swap(0, Ordering::SeqCst));
	}
}

fn try_add(counter: &AtomicUsize, bytes: usize, limit: usize) -> bool {
	counter
		.try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
			current.checked_add(bytes).filter(|&next| next <= limit)
		})
		.is_ok()
}

fn release(counter: &AtomicUsize, bytes: usize) {
	if bytes != 0 {
		counter.fetch_sub(bytes, Ordering::AcqRel);
	}
}

#[cfg(test)]
mod tests {
	use std::{sync::Arc, thread, time::Duration};

	use super::{
		BodyBudget,
		BodyBudgetClass::{Anonymous, Authenticated, Federation},
		BodyBudgetGuard, BodyBudgetLimits, RequestBodyGuard, anonymous_body_timeout,
	};

	const LIMITS: BodyBudgetLimits = BodyBudgetLimits { global: 16, anonymous: 4, federation: 8 };

	fn counts(budget: &BodyBudget) -> (usize, usize, usize) {
		(
			budget.in_flight_global(),
			budget.in_flight_anonymous(),
			budget.in_flight_federation(),
		)
	}

	#[test]
	fn pool_limits_follow_the_request_limit_except_for_the_anonymous_ceiling() {
		const MIB: usize = 1024 * 1024;
		let limits = BodyBudgetLimits::from_max_request_size(24 * MIB);

		assert_eq!(
			limits,
			BodyBudgetLimits { global: 96 * MIB, anonymous: 4 * MIB, federation: 48 * MIB }
		);
		assert_eq!(
			BodyBudgetLimits::from_max_request_size(3),
			BodyBudgetLimits { global: 12, anonymous: 3, federation: 6 }
		);

		let saturated = BodyBudgetLimits::from_max_request_size(usize::MAX);
		assert_eq!(saturated.global, usize::MAX);
		assert_eq!(saturated.federation, usize::MAX / 2);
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
	fn classes_are_isolated_and_global_failure_rolls_back() {
		let budget = Arc::new(BodyBudget::default());
		let mut anonymous = BodyBudgetGuard::new(&budget, Anonymous);
		let mut federation = BodyBudgetGuard::new(&budget, Federation);
		let mut local = BodyBudgetGuard::new(&budget, Authenticated);

		assert!(anonymous.try_reserve(3, LIMITS));
		assert!(federation.try_reserve(7, LIMITS));
		assert!(!anonymous.try_reserve(2, LIMITS), "the anonymous pool is capped");
		assert!(!federation.try_reserve(2, LIMITS), "the federation pool is capped");
		assert!(local.try_reserve(6, LIMITS), "local traffic can use the remaining bytes");
		assert!(!anonymous.try_reserve(1, LIMITS));
		assert!(!federation.try_reserve(1, LIMITS));
		assert_eq!(counts(&budget), (16, 3, 7), "failed reservations do not leak");

		drop(local);
		assert!(anonymous.try_reserve(1, LIMITS));
		assert!(federation.try_reserve(1, LIMITS));
		assert_eq!(counts(&budget), (12, 4, 8));

		drop((anonymous, federation));
		assert_eq!(counts(&budget), (0, 0, 0));
	}

	#[test]
	fn zero_bytes_succeed_and_overflow_does_not_wrap() {
		let budget = Arc::new(BodyBudget::default());
		let mut guard = BodyBudgetGuard::new(&budget, Authenticated);
		let limits = BodyBudgetLimits::from_max_request_size(usize::MAX);

		assert!(guard.try_reserve(usize::MAX, limits));
		assert!(!guard.try_reserve(1, limits));
		assert!(guard.try_reserve(0, LIMITS), "zero bytes pass even after a limit shrinks");
		assert_eq!(counts(&budget), (usize::MAX, 0, 0));

		drop(guard);
		assert_eq!(counts(&budget), (0, 0, 0));
	}

	#[test]
	fn lease_holds_all_classes_until_request_ends() {
		let budget = Arc::new(BodyBudget::default());
		let request = RequestBodyGuard::new(&budget);
		let lease = request.lease();
		let clone = lease.clone();

		for (class, bytes) in [(Anonymous, 4), (Federation, 8), (Authenticated, 4)] {
			let mut guard = BodyBudgetGuard::new(&budget, class);
			assert!(guard.try_reserve(bytes, LIMITS));
			guard.transfer_to(&lease);
			guard.transfer_to(&lease);
		}

		drop(lease);
		assert_eq!(counts(&budget), (16, 4, 8));
		drop(request);
		assert_eq!(counts(&budget), (0, 0, 0));

		let mut late = BodyBudgetGuard::new(&budget, Federation);
		assert!(late.try_reserve(1, LIMITS));
		late.transfer_to(&clone);
		assert_eq!(counts(&budget), (0, 0, 0), "a late transfer releases immediately");
		drop((late, clone));
		assert_eq!(counts(&budget), (0, 0, 0));
	}

	#[test]
	fn concurrent_reservations_do_not_exceed_the_pool() {
		let budget = Arc::new(BodyBudget::default());
		let contenders = [Anonymous; 4].map(|class| {
			let budget = budget.clone();
			thread::spawn(move || {
				let mut guard = BodyBudgetGuard::new(&budget, class);
				guard.try_reserve(LIMITS.anonymous, LIMITS).then_some(guard)
			})
		});
		// A winning reservation stays held even after its thread returns.
		let winners = contenders.map(|thread| thread.join().unwrap());

		assert_eq!(winners.iter().flatten().count(), 1);
		assert_eq!(counts(&budget), (4, 4, 0));
		drop(winners);
		assert_eq!(counts(&budget), (0, 0, 0));
	}

	#[test]
	fn transfers_racing_with_request_drop_do_not_leak() {
		let budget = Arc::new(BodyBudget::default());
		for _ in 0..32 {
			let request = RequestBodyGuard::new(&budget);
			let lease = request.lease();
			let mut guard = BodyBudgetGuard::new(&budget, Anonymous);
			assert!(guard.try_reserve(1, LIMITS));

			thread::scope(|scope| {
				scope.spawn(move || guard.transfer_to(&lease));
				drop(request);
			});

			assert_eq!(counts(&budget), (0, 0, 0));
		}
	}
}
