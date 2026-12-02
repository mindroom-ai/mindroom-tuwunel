//! Byte pools, per-source limits and request-scoped ownership of reservations.
//!
//! Pool counters use lock-free admission; a request with a source cap also
//! takes a short lock to account for its source.

use std::{
	collections::{HashMap, hash_map::Entry},
	net::IpAddr,
	sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};

use crate::{config::ip_source::address_key, utils::mutex::MutexExt};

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
	/// Optional per-source ceiling (IPv4 address or IPv6 /64, or shared unknown bucket).
	pub per_source: Option<usize>,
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
		let anonymous_max = anonymous_body_limit(max_request_size);
		let anonymous_small = SMALL_ANONYMOUS_BODY_BYTES.min(max_request_size);
		let anonymous_large = (64 * MAX_ANONYMOUS_BODY_BYTES).min(max_request_size);
		let anonymous_headroom = (anonymous_large / 4)
			.max(anonymous_small)
			.min(max_request_size);
		let trusted_large = max_request_size.saturating_mul(4);
		let authenticated = PoolLimits {
			small_request_bytes: anonymous_max,
			large: trusted_large,
			total: trusted_large.saturating_add(anonymous_large),
			per_source: None,
		};

		Self {
			anonymous: PoolLimits {
				small_request_bytes: anonymous_small,
				large: anonymous_large,
				total: anonymous_large.saturating_add(anonymous_headroom),
				per_source: Some((anonymous_large / 8).max(anonymous_max)),
			},
			federation: PoolLimits {
				per_source: Some(max_request_size),
				..authenticated
			},
			authenticated,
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

/// Attribution for pools that limit in-flight bytes per source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BodyBudgetSource {
	/// A client IP address, normalized to an IPv4 address or IPv6 /64.
	Address(IpAddr),
	/// The configured forwarding header did not identify a client.
	Unknown,
}

/// Server-wide in-flight body byte counts in disjoint pools.
#[derive(Debug, Default)]
pub struct BodyBudget {
	authenticated: AtomicUsize,
	anonymous: AtomicUsize,
	federation: AtomicUsize,
	sources: Mutex<HashMap<SourceKey, usize>>,
}

type SourceKey = (BodyBudgetClass, BodyBudgetSource);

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

	fn source_key(class: BodyBudgetClass, source: BodyBudgetSource) -> SourceKey {
		let source = match source {
			| BodyBudgetSource::Address(ip) => BodyBudgetSource::Address(address_key(ip)),
			| BodyBudgetSource::Unknown => BodyBudgetSource::Unknown,
		};

		(class, source)
	}

	fn try_add_source(&self, key: SourceKey, bytes: usize, limit: usize) -> bool {
		let mut sources = self.sources.lock_adopting();
		let current = sources.get(&key).copied().unwrap_or_default();
		let Some(next) = current
			.checked_add(bytes)
			.filter(|&next| next <= limit)
		else {
			return false;
		};
		sources.insert(key, next);

		true
	}

	fn release_source(&self, key: SourceKey, bytes: usize) {
		let mut sources = self.sources.lock_adopting();
		if let Entry::Occupied(mut entry) = sources.entry(key) {
			let remaining = entry.get().saturating_sub(bytes);
			if remaining == 0 {
				entry.remove();
			} else {
				*entry.get_mut() = remaining;
			}
		}
	}
}

/// Holds reservations during collection and returns them unless handed to the request.
#[derive(Debug)]
#[clippy::has_significant_drop]
pub struct BodyBudgetGuard {
	budget: Arc<BodyBudget>,
	class: BodyBudgetClass,
	source: Option<(SourceKey, usize)>,
	limits: PoolLimits,
	known_large: bool,
	reserved: usize,
}

impl BodyBudgetGuard {
	/// Starts an empty reservation without a known size or client source.
	#[must_use]
	pub fn new(
		budget: &Arc<BodyBudget>,
		class: BodyBudgetClass,
		limits: BodyBudgetLimits,
	) -> Self {
		Self::new_with_source(budget, class, limits, None, false)
	}

	/// Starts a reservation with an optional source. A known-large body cannot
	/// use small-request headroom, even for its first frame.
	#[must_use]
	pub fn new_with_source(
		budget: &Arc<BodyBudget>,
		class: BodyBudgetClass,
		limits: BodyBudgetLimits,
		source: Option<BodyBudgetSource>,
		known_large: bool,
	) -> Self {
		let limits = limits.pool(class);
		let source = source
			.zip(limits.per_source)
			.map(|(source, cap)| (BodyBudget::source_key(class, source), cap));

		Self {
			budget: budget.clone(),
			class,
			source,
			limits,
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

		if self
			.source
			.is_some_and(|(key, cap)| !self.budget.try_add_source(key, bytes, cap))
		{
			return false;
		}

		if !try_add(self.budget.pool(self.class), bytes, limit) {
			if let Some((key, _)) = self.source {
				self.budget.release_source(key, bytes);
			}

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

		let mut slot = lease.0.lock_adopting();
		if let Some(guards) = slot.as_mut() {
			guards.push(self);
		}
	}
}

impl Drop for BodyBudgetGuard {
	fn drop(&mut self) {
		if self.reserved != 0 {
			self.budget
				.pool(self.class)
				.fetch_sub(self.reserved, Ordering::AcqRel);
			if let Some((key, _)) = self.source {
				self.budget.release_source(key, self.reserved);
			}
		}
	}
}

#[allow(
	deprecated,
	clippy::allow_attributes,
	reason = "AtomicUsize::try_update is unavailable on the Rust 1.95 MSRV"
)]
fn try_add(pool: &AtomicUsize, bytes: usize, limit: usize) -> bool {
	pool.fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
		current
			.checked_add(bytes)
			.filter(|&next| next <= limit)
	})
	.is_ok()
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
		let guards = self.0.lock_adopting().take();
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
		BodyBudgetGuard, BodyBudgetLimits, BodyBudgetSource, PoolLimits, RequestBodyGuard,
		anonymous_body_timeout,
	};

	const LIMITS: BodyBudgetLimits = BodyBudgetLimits {
		anonymous: PoolLimits {
			small_request_bytes: 2,
			large: 4,
			total: 8,
			per_source: Some(2),
		},
		federation: PoolLimits {
			small_request_bytes: 2,
			large: 8,
			total: 12,
			per_source: Some(2),
		},
		authenticated: PoolLimits {
			small_request_bytes: 2,
			large: 16,
			total: 20,
			per_source: None,
		},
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

		assert_eq!(limits.anonymous, PoolLimits {
			small_request_bytes: 4 * 1024,
			large: 4 * MIB,
			total: 5 * MIB,
			per_source: Some(512 * 1024),
		});
		assert_eq!(limits.authenticated, PoolLimits {
			small_request_bytes: 64 * 1024,
			large: 96 * MIB,
			total: 100 * MIB,
			per_source: None,
		});
		assert_eq!(limits.federation, PoolLimits {
			per_source: Some(24 * MIB),
			..limits.authenticated
		});

		for size in [0, 3] {
			let limits = BodyBudgetLimits::from_max_request_size(size);
			assert_eq!(limits.anonymous, PoolLimits {
				small_request_bytes: size,
				large: size,
				total: 2 * size,
				per_source: Some(size),
			});
			assert_eq!(limits.authenticated, PoolLimits {
				small_request_bytes: size,
				large: 4 * size,
				total: 5 * size,
				per_source: None,
			});
			assert_eq!(limits.federation, PoolLimits {
				per_source: Some(size),
				..limits.authenticated
			});
		}

		let saturated = BodyBudgetLimits::from_max_request_size(usize::MAX);
		assert_eq!(saturated.authenticated.large, usize::MAX);
		assert_eq!(saturated.authenticated.total, usize::MAX);
		assert_eq!(saturated.federation.large, usize::MAX);
		assert_eq!(saturated.federation.total, usize::MAX);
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
		let mut anonymous = BodyBudgetGuard::new(&budget, Anonymous, LIMITS);
		let mut federation = BodyBudgetGuard::new(&budget, Federation, LIMITS);
		let mut local = BodyBudgetGuard::new(&budget, Authenticated, LIMITS);

		assert!(anonymous.try_reserve(LIMITS.anonymous.large));
		assert!(!anonymous.try_reserve(1));
		assert!(federation.try_reserve(LIMITS.federation.large));
		assert!(!federation.try_reserve(1));
		assert!(local.try_reserve(LIMITS.authenticated.large));
		assert!(!local.try_reserve(1));
		assert_eq!(counts(&budget), (16, 4, 8));
		assert_eq!(budget.in_flight_total(), 28);

		drop((local, anonymous, federation));
		assert_eq!(counts(&budget), (0, 0, 0));
	}

	#[test]
	fn small_requests_can_use_headroom_but_cannot_grow_past_the_threshold() {
		let budget = Arc::new(BodyBudget::default());
		for class in [Anonymous, Federation, Authenticated] {
			let pool = LIMITS.pool(class);
			let mut upload = BodyBudgetGuard::new(&budget, class, LIMITS);
			assert!(upload.try_reserve(pool.large));

			let mut declared_large =
				BodyBudgetGuard::new_with_source(&budget, class, LIMITS, None, true);
			assert!(!declared_large.try_reserve(1), "{class:?}: declared-large first frame");

			let mut next = BodyBudgetGuard::new(&budget, class, LIMITS);
			assert!(!next.try_reserve(3), "{class:?}: a large first frame");
			assert!(next.try_reserve(2), "{class:?}: a small request may use the headroom");
			assert!(
				!next.try_reserve(1),
				"{class:?}: a growing request must fit the large ceiling"
			);

			let mut small = BodyBudgetGuard::new(&budget, class, LIMITS);
			assert!(small.try_reserve(2));
			assert_eq!(budget.in_flight_total(), pool.total);
			assert!(!BodyBudgetGuard::new(&budget, class, LIMITS).try_reserve(1));

			drop((upload, small));
			assert!(next.try_reserve(1), "{class:?}: the large ceiling has room again");
			assert_eq!(budget.in_flight_total(), 3);
			drop(next);
			assert_eq!(budget.in_flight_total(), 0);
		}
	}

	#[test]
	fn unknown_source_has_its_own_cap_and_is_removed_on_drop() {
		let budget = Arc::new(BodyBudget::default());
		for class in [Anonymous, Federation] {
			let cap = LIMITS.pool(class).per_source.unwrap();
			let unknown = || {
				BodyBudgetGuard::new_with_source(
					&budget,
					class,
					LIMITS,
					Some(BodyBudgetSource::Unknown),
					false,
				)
			};
			let mut full = unknown();
			let mut next = unknown();
			let mut other = BodyBudgetGuard::new_with_source(
				&budget,
				class,
				LIMITS,
				Some(BodyBudgetSource::Address("192.0.2.1".parse().unwrap())),
				false,
			);
			assert!(full.try_reserve(cap));
			assert!(!next.try_reserve(1));
			assert!(other.try_reserve(cap));

			drop(full);
			assert_eq!(
				budget
					.sources
					.lock()
					.unwrap()
					.get(&(class, BodyBudgetSource::Unknown)),
				None
			);
			assert!(next.try_reserve(cap));
			drop((next, other));
			assert!(budget.sources.lock().unwrap().is_empty());
			assert_eq!(budget.in_flight_total(), 0);
		}
	}

	#[test]
	fn each_class_caps_one_ipv4_address_or_ipv6_prefix_without_blocking_others() {
		let budget = Arc::new(BodyBudget::default());
		let limits = BodyBudgetLimits::from_max_request_size(24 * 1024 * 1024);

		for addresses in [["192.0.2.1", "192.0.2.1", "192.0.2.2"], [
			"2001:db8:1:2::1",
			"2001:db8:1:2::2",
			"2001:db8:1:3::1",
		]] {
			let [first, same, other] = addresses.map(|address| address.parse().unwrap());
			for class in [Anonymous, Federation] {
				let cap = limits.pool(class).per_source.unwrap();
				let guard = |ip| {
					BodyBudgetGuard::new_with_source(
						&budget,
						class,
						limits,
						Some(BodyBudgetSource::Address(ip)),
						false,
					)
				};
				let mut full = guard(first);
				let mut same = guard(same);
				let mut other = guard(other);
				assert!(full.try_reserve(cap));
				assert!(!same.try_reserve(1));
				assert!(other.try_reserve(cap));
				assert_eq!(budget.sources.lock().unwrap().len(), 2);

				drop(full);
				assert!(same.try_reserve(cap));
				drop((same, other));
				assert!(budget.sources.lock().unwrap().is_empty());
				assert_eq!(budget.in_flight_total(), 0);
			}
		}
	}

	#[test]
	fn full_class_pool_rolls_back_new_source_reservations() {
		let budget = Arc::new(BodyBudget::default());
		let ip = "192.0.2.1".parse().unwrap();

		for (class, cap) in
			[(Anonymous, LIMITS.anonymous.large), (Federation, LIMITS.federation.large)]
		{
			let mut fill = BodyBudgetGuard::new(&budget, class, LIMITS);
			assert!(fill.try_reserve(cap));

			let mut source = BodyBudgetGuard::new_with_source(
				&budget,
				class,
				LIMITS,
				Some(BodyBudgetSource::Address(ip)),
				true,
			);
			assert!(!source.try_reserve(1));
			assert!(budget.sources.lock().unwrap().is_empty());

			drop(fill);
			assert!(source.try_reserve(1));
			let request = RequestBodyGuard::new();
			source.transfer_to(&request.lease());
			assert_eq!(budget.sources.lock().unwrap().len(), 1);
			drop(request);
			assert!(budget.sources.lock().unwrap().is_empty());
		}
	}

	#[test]
	fn zero_bytes_succeed_and_overflow_does_not_wrap() {
		let budget = Arc::new(BodyBudget::default());
		let limits = BodyBudgetLimits::from_max_request_size(usize::MAX);
		let mut guard = BodyBudgetGuard::new(&budget, Authenticated, limits);

		assert!(guard.try_reserve(usize::MAX));
		assert!(!guard.try_reserve(1));
		assert!(!BodyBudgetGuard::new(&budget, Authenticated, limits).try_reserve(1));
		assert!(guard.try_reserve(0), "zero bytes pass even when the pool is full");
		assert_eq!(counts(&budget), (usize::MAX, 0, 0));

		let mut anonymous = BodyBudgetGuard::new(&budget, Anonymous, limits);
		assert!(anonymous.try_reserve(1));
		assert_eq!(budget.in_flight_total(), usize::MAX);

		drop((guard, anonymous));
		assert_eq!(counts(&budget), (0, 0, 0));

		let zero = BodyBudgetLimits::from_max_request_size(0);
		for class in [Anonymous, Federation, Authenticated] {
			let mut empty = BodyBudgetGuard::new(&budget, class, zero);
			assert!(empty.try_reserve(0));
			assert!(!empty.try_reserve(1));
		}
	}

	#[test]
	fn lease_holds_all_classes_until_request_ends() {
		let budget = Arc::new(BodyBudget::default());
		let request = RequestBodyGuard::new();
		let lease = request.lease();
		let clone = lease.clone();

		BodyBudgetGuard::new(&budget, Anonymous, LIMITS).transfer_to(&lease);
		for (class, bytes) in [(Anonymous, 4), (Federation, 8), (Authenticated, 4)] {
			let mut guard = BodyBudgetGuard::new(&budget, class, LIMITS);
			assert!(guard.try_reserve(bytes));
			guard.transfer_to(&lease);
		}

		drop(lease);
		assert_eq!(counts(&budget), (4, 4, 8));
		drop(request);
		assert_eq!(counts(&budget), (0, 0, 0));

		let mut late = BodyBudgetGuard::new(&budget, Federation, LIMITS);
		assert!(late.try_reserve(1));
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
				let mut guard = BodyBudgetGuard::new(&budget, class, LIMITS);
				guard
					.try_reserve(LIMITS.anonymous.large)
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

			assert_eq!(counts(&budget), (0, 0, 0));
		}
	}
}
