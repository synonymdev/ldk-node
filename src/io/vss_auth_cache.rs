// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Process-wide cache of the LNURL-auth header providers used for VSS.
//!
//! Each provider caches its JWT, but every build used to create a new provider, so every build
//! and app resume repeated the LNURL-auth round trips (~1 s on mobile, #152). Building again with
//! the same auth key, server, key domain and headers now reuses the provider and its token.
//!
//! An entry is keyed on a hash of all of those, the auth key included, so a wallet never gets
//! another wallet's token, also when a wallet is replaced without the process restarting. An entry
//! is used for at most [`MAX_AGE`] of wall-clock time, device sleep included, far below the auth
//! server's token lifetime. It is dropped when a build with it fails, and the provider itself
//! fetches a new token after VSS rejects one (`crate::io::lnurl_auth_jwt::note_vss_auth_rejection`).
//!
//! An entry, with the auth key it holds, stays in memory until a later build finds it expired or
//! the process exits; replacing the wallet does not remove the old wallet's entry.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bitcoin::bip32::Xpriv;
use bitcoin::hashes::{sha256, Hash, HashEngine};
use vss_client::headers::VssHeaderProvider;

/// How long one provider, and so one token, is reused across builds.
pub(crate) const MAX_AGE: Duration = Duration::from_secs(60 * 60);

const KEY_TAG: &[u8] = b"ldk-node/vss-auth-cache/v1";

/// Identifies the auth key and settings a provider was created for.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CacheKey([u8; 32]);

impl CacheKey {
	pub(crate) fn new(
		auth_xprv: &Xpriv, auth_server_url: &str, key_domain: &str,
		fixed_headers: &HashMap<String, String>,
	) -> Self {
		fn write_field(engine: &mut sha256::HashEngine, field: &[u8]) {
			engine.input(&(field.len() as u64).to_be_bytes());
			engine.input(field);
		}
		let mut engine = sha256::Hash::engine();
		write_field(&mut engine, KEY_TAG);
		write_field(&mut engine, &auth_xprv.encode());
		write_field(&mut engine, auth_server_url.as_bytes());
		write_field(&mut engine, key_domain.as_bytes());
		let mut headers: Vec<_> = fixed_headers.iter().collect();
		headers.sort();
		engine.input(&(headers.len() as u64).to_be_bytes());
		for (name, value) in headers {
			write_field(&mut engine, name.as_bytes());
			write_field(&mut engine, value.as_bytes());
		}
		Self(sha256::Hash::from_engine(engine).to_byte_array())
	}
}

struct Entry {
	provider: Arc<dyn VssHeaderProvider>,
	created_at: SystemTime,
}

/// The providers of one process; see the module documentation.
pub(crate) struct VssAuthCache {
	entries: Mutex<HashMap<CacheKey, Entry>>,
	max_age: Duration,
}

impl VssAuthCache {
	pub(crate) fn new(max_age: Duration) -> Self {
		Self { entries: Mutex::new(HashMap::new()), max_age }
	}

	/// Returns the provider cached for `key`, or the one `create` makes, which is then cached.
	///
	/// Entries older than the maximum age are dropped first. An entry is never refreshed by use:
	/// its age counts from when it was created. A clock set back makes an entry count as expired.
	pub(crate) fn get_or_create<E>(
		&self, key: CacheKey, create: impl FnOnce() -> Result<Arc<dyn VssHeaderProvider>, E>,
	) -> Result<Arc<dyn VssHeaderProvider>, E> {
		let mut entries = self.entries.lock().unwrap();
		let max_age = self.max_age;
		entries.retain(|_, entry| entry.created_at.elapsed().is_ok_and(|age| age < max_age));
		if let Some(entry) = entries.get(&key) {
			return Ok(Arc::clone(&entry.provider));
		}
		let provider = create()?;
		let created_at = SystemTime::now();
		entries.insert(key, Entry { provider: Arc::clone(&provider), created_at });
		Ok(provider)
	}

	/// Drops the entry for `key` if it still holds `provider`, after a build with it failed.
	///
	/// An entry another build has replaced in the meantime is kept.
	pub(crate) fn evict(&self, key: CacheKey, provider: &Arc<dyn VssHeaderProvider>) {
		let mut entries = self.entries.lock().unwrap();
		if entries.get(&key).is_some_and(|entry| {
			std::ptr::addr_eq(Arc::as_ptr(&entry.provider), Arc::as_ptr(provider))
		}) {
			entries.remove(&key);
		}
	}
}

#[cfg(test)]
mod tests {
	use async_trait::async_trait;
	use vss_client::headers::VssHeaderProviderError;

	use super::*;

	struct TestProvider;

	#[async_trait]
	impl VssHeaderProvider for TestProvider {
		async fn get_headers(
			&self, _request: &[u8],
		) -> Result<HashMap<String, String>, VssHeaderProviderError> {
			Ok(HashMap::new())
		}
	}

	fn xprv(seed: u8) -> Xpriv {
		Xpriv::new_master(bitcoin::Network::Bitcoin, &[seed; 32]).unwrap()
	}

	fn key(seed: u8) -> CacheKey {
		CacheKey::new(&xprv(seed), "https://auth.example.com/auth", "example.com", &HashMap::new())
	}

	fn new_provider() -> Result<Arc<dyn VssHeaderProvider>, ()> {
		Ok(Arc::new(TestProvider))
	}

	fn same(a: &Arc<dyn VssHeaderProvider>, b: &Arc<dyn VssHeaderProvider>) -> bool {
		std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
	}

	#[test]
	fn reuses_the_provider_for_the_same_key() {
		let cache = VssAuthCache::new(MAX_AGE);
		let first = cache.get_or_create(key(1), new_provider).unwrap();
		let second = cache.get_or_create(key(1), || -> Result<_, ()> { panic!("not reused") });
		assert!(same(&first, &second.unwrap()));
	}

	#[test]
	fn every_input_is_part_of_the_key() {
		let url = "https://auth.example.com/auth";
		let headers = HashMap::from([("a".to_string(), "1".to_string())]);
		let base = CacheKey::new(&xprv(1), url, "example.com", &headers);
		assert!(base == CacheKey::new(&xprv(1), url, "example.com", &headers.clone()));
		assert!(base != CacheKey::new(&xprv(2), url, "example.com", &headers));
		assert!(
			base != CacheKey::new(
				&xprv(1),
				"https://other.example.com/auth",
				"example.com",
				&headers
			)
		);
		assert!(base != CacheKey::new(&xprv(1), url, "other.com", &headers));
		let other_headers = HashMap::from([("a".to_string(), "2".to_string())]);
		assert!(base != CacheKey::new(&xprv(1), url, "example.com", &other_headers));
		assert!(base != CacheKey::new(&xprv(1), url, "example.com", &HashMap::new()));
		// Field boundaries are part of the hash.
		let split_a = HashMap::from([("ab".to_string(), "c".to_string())]);
		let split_b = HashMap::from([("a".to_string(), "bc".to_string())]);
		assert!(
			CacheKey::new(&xprv(1), url, "example.com", &split_a)
				!= CacheKey::new(&xprv(1), url, "example.com", &split_b)
		);
		// Mainnet and testnet keys from the same seed differ (testnet, signet and regtest share
		// version bytes, and with them a key).
		let testnet = Xpriv::new_master(bitcoin::Network::Testnet, &[1; 32]).unwrap();
		assert!(base != CacheKey::new(&testnet, url, "example.com", &headers));
	}

	#[test]
	fn another_wallet_gets_its_own_provider() {
		let cache = VssAuthCache::new(MAX_AGE);
		let first = cache.get_or_create(key(1), new_provider).unwrap();
		let second = cache.get_or_create(key(2), new_provider).unwrap();
		assert!(!same(&first, &second));
	}

	#[test]
	fn an_entry_expires_by_creation_time() {
		let cache = VssAuthCache::new(Duration::from_secs(60));
		let first = cache.get_or_create(key(1), new_provider).unwrap();
		let age = |cache: &VssAuthCache, secs| {
			let mut entries = cache.entries.lock().unwrap();
			entries.get_mut(&key(1)).unwrap().created_at =
				SystemTime::now() - Duration::from_secs(secs);
		};

		// Use does not refresh an entry.
		age(&cache, 59);
		assert!(same(&first, &cache.get_or_create(key(1), new_provider).unwrap()));
		age(&cache, 61);
		let second = cache.get_or_create(key(1), new_provider).unwrap();
		assert!(!same(&first, &second));
		assert_eq!(cache.entries.lock().unwrap().len(), 1);

		// An entry from the future, after the clock was set back, counts as expired.
		cache.entries.lock().unwrap().get_mut(&key(1)).unwrap().created_at =
			SystemTime::now() + Duration::from_secs(60);
		assert!(!same(&second, &cache.get_or_create(key(1), new_provider).unwrap()));

		// Expired entries of other keys are dropped too.
		let _ = cache.get_or_create(key(2), new_provider).unwrap();
		age(&cache, 61);
		let _ = cache.get_or_create(key(2), new_provider).unwrap();
		assert!(!cache.entries.lock().unwrap().contains_key(&key(1)));
	}

	#[test]
	fn evict_drops_only_the_failed_provider() {
		let cache = VssAuthCache::new(MAX_AGE);
		let failed = cache.get_or_create(key(1), new_provider).unwrap();
		cache.evict(key(1), &failed);
		let replacement = cache.get_or_create(key(1), new_provider).unwrap();
		assert!(!same(&failed, &replacement));

		// A late eviction for the old provider keeps the replacement.
		cache.evict(key(1), &failed);
		let again = cache.get_or_create(key(1), new_provider).unwrap();
		assert!(same(&replacement, &again));
	}

	#[test]
	fn a_failed_creation_caches_nothing() {
		let cache = VssAuthCache::new(MAX_AGE);
		let res =
			cache.get_or_create(key(1), || -> Result<Arc<dyn VssHeaderProvider>, ()> { Err(()) });
		assert!(res.is_err());
		assert!(cache.entries.lock().unwrap().is_empty());
	}
}
