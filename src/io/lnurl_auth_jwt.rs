// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! LNURL-auth JWT header provider that signs for a fixed key domain.
//!
//! Port of vss-client-ng 0.4.1 `src/headers/lnurl_auth_jwt.rs`. Upstream derives the LUD-05
//! linking key from the domain of the LNURL the auth server returns. This provider derives it
//! from a configured key domain instead and sends the signed callback to the host of the
//! configured auth URL, so the auth server can move hosts while wallets keep the same linking
//! key (the JWT `sub` that VSS stores data under).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use bitcoin::bip32::{ChildNumber, DerivationPath, Xpriv};
use bitcoin::hashes::hex::FromHex;
use bitcoin::hashes::{sha256, Hash, HashEngine, Hmac, HmacEngine};
use bitcoin::secp256k1::{Message, Secp256k1, SignOnly};
use bitcoin::PrivateKey;
use serde::Deserialize;
use url::Url;
use vss_client::headers::{VssHeaderProvider, VssHeaderProviderError};

// Derivation index of the hashing private key as defined by LUD-05.
const HASHING_DERIVATION_INDEX: u32 = 0;
// The JWT token will be refreshed by the given amount before its expiry.
const EXPIRY_BUFFER: Duration = Duration::from_secs(60);
const K1_QUERY_PARAM: &str = "k1";
const SIG_QUERY_PARAM: &str = "sig";
const KEY_QUERY_PARAM: &str = "key";
const AUTHORIZATION: &str = "Authorization";
// Bounds each LNURL-auth request, so a hung auth server can't hold up VSS requests indefinitely.
const AUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
// A token at least this old is fetched again after VSS rejects a request; see
// `note_vss_auth_rejection`. Younger tokens are kept, so a server that rejects every token does
// not get a new LNURL-auth round trip on every retry.
const MIN_AGE_TO_REFRESH_AFTER_REJECTION: Duration = Duration::from_secs(30);

// VSS auth rejections seen in this process.
static VSS_AUTH_REJECTIONS: AtomicU64 = AtomicU64::new(0);

/// Records that VSS rejected a request's authorization.
///
/// Providers are cached across builds (see `crate::io::vss_auth_cache`), so their token can
/// outlive what the server accepts, e.g. after it revoked the token or rotated its signing key.
/// After a rejection, each provider fetches a new token for its next request, unless its token is
/// younger than `MIN_AGE_TO_REFRESH_AFTER_REJECTION`.
pub(crate) fn note_vss_auth_rejection() {
	VSS_AUTH_REJECTIONS.fetch_add(1, Ordering::SeqCst);
}

#[cfg(test)]
pub(crate) fn vss_auth_rejections() -> u64 {
	VSS_AUTH_REJECTIONS.load(Ordering::SeqCst)
}

// Held by tests that record rejections or assert on the count, so they don't see each other's.
#[cfg(test)]
pub(crate) static VSS_AUTH_REJECTIONS_TEST_LOCK: tokio::sync::Mutex<()> =
	tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone)]
struct JwtToken {
	token_str: String,
	expiry: Option<SystemTime>,
	// Wall-clock time, so that time the device spent asleep counts.
	fetched_at: SystemTime,
	// `VSS_AUTH_REJECTIONS` as read before the token was fetched.
	rejections_at_fetch: u64,
}

impl JwtToken {
	fn is_usable(&self) -> bool {
		let rejected_since_fetch =
			VSS_AUTH_REJECTIONS.load(Ordering::SeqCst) != self.rejections_at_fetch;
		// A clock set back makes the token count as old enough.
		let may_refresh =
			self.fetched_at.elapsed().map_or(true, |age| age >= MIN_AGE_TO_REFRESH_AFTER_REJECTION);
		!(self.is_expired() || (rejected_since_fetch && may_refresh))
	}

	fn is_expired(&self) -> bool {
		self.expiry
			.and_then(|expiry| {
				SystemTime::now()
					.checked_add(EXPIRY_BUFFER)
					.map(|now_with_buffer| now_with_buffer > expiry)
			})
			.unwrap_or(false)
	}
}

pub(crate) struct KeyDomainLnurlAuthProvider {
	engine: Secp256k1<SignOnly>,
	parent_key: Xpriv,
	url: Url,
	key_domain: String,
	default_headers: HashMap<String, String>,
	client: reqwest::Client,
	cached_jwt_token: RwLock<Option<JwtToken>>,
	// Held while fetching a token, so concurrent requests share one LNURL-auth round trip. Holds
	// the error of the last fetch if it left no token to use.
	fetch_lock: tokio::sync::Mutex<Option<String>>,
	// Counts finished fetches, so a request that waited for the lock takes the outcome of the
	// fetch that finished meanwhile instead of fetching again.
	fetch_generation: AtomicU64,
}

impl KeyDomainLnurlAuthProvider {
	/// Creates a provider that signs for `key_domain` and calls back on `url`'s host.
	///
	/// `default_headers` are sent with the LNURL requests and returned with the JWT
	/// authorization header for VSS requests. Rejects an auth URL whose host is neither
	/// `key_domain` nor one of its subdomains, so the linking key never signs a challenge for
	/// a host outside its domain.
	pub(crate) fn new(
		parent_key: Xpriv, url: String, key_domain: String,
		default_headers: HashMap<String, String>,
	) -> Result<Self, VssHeaderProviderError> {
		Self::new_with_host_check(parent_key, url, key_domain, default_headers, true)
	}

	fn new_with_host_check(
		parent_key: Xpriv, url: String, key_domain: String,
		default_headers: HashMap<String, String>, check_host: bool,
	) -> Result<Self, VssHeaderProviderError> {
		let url = Url::parse(&url).map_err(|e| VssHeaderProviderError::InvalidData {
			error: format!("invalid LNURL-auth server URL: {}", e),
		})?;
		// Canonicalize as `Url::domain()` does for the upstream key domain.
		let key_domain = match url::Host::parse(&key_domain) {
			Ok(url::Host::Domain(domain)) => domain,
			_ => {
				return Err(VssHeaderProviderError::InvalidData {
					error: format!("invalid LNURL-auth key domain: {}", key_domain.escape_debug()),
				})
			},
		};
		let host = url.host_str().unwrap_or_default();
		if check_host && host != key_domain && !host.ends_with(&format!(".{key_domain}")) {
			return Err(VssHeaderProviderError::InvalidData {
				error: format!(
					"LNURL-auth host {} is outside key domain {}",
					host.escape_debug(),
					key_domain
				),
			});
		}
		let mut default_headermap = reqwest::header::HeaderMap::new();
		for (name, value) in &default_headers {
			let invalid = || VssHeaderProviderError::InvalidData {
				error: format!("invalid header: {}", name.escape_debug()),
			};
			default_headermap.insert(
				reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?,
				reqwest::header::HeaderValue::from_str(value).map_err(|_| invalid())?,
			);
		}
		let client = reqwest::Client::builder()
			.default_headers(default_headermap)
			.timeout(AUTH_REQUEST_TIMEOUT)
			.build()
			.map_err(|e| VssHeaderProviderError::RequestError { error: e.to_string() })?;
		Ok(Self {
			engine: Secp256k1::signing_only(),
			parent_key,
			url,
			key_domain,
			default_headers,
			client,
			cached_jwt_token: RwLock::new(None),
			fetch_lock: tokio::sync::Mutex::new(None),
			fetch_generation: AtomicU64::new(0),
		})
	}

	async fn fetch_jwt_token(&self) -> Result<JwtToken, VssHeaderProviderError> {
		let rejections_at_fetch = VSS_AUTH_REJECTIONS.load(Ordering::SeqCst);
		let request_error =
			|e: reqwest::Error| VssHeaderProviderError::RequestError { error: e.to_string() };
		let lnurl_str = self
			.client
			.get(self.url.clone())
			.send()
			.await
			.map_err(request_error)?
			.text()
			.await
			.map_err(request_error)?;

		let signed_lnurl =
			sign_lnurl(&self.engine, &self.parent_key, &lnurl_str, &self.key_domain, &self.url)?;
		let lnurl_auth_body = self
			.client
			.get(&signed_lnurl)
			.send()
			.await
			.map_err(request_error)?
			.bytes()
			.await
			.map_err(request_error)?;
		let lnurl_auth_response: LnurlAuthResponse = serde_json::from_slice(&lnurl_auth_body)
			.map_err(|e| VssHeaderProviderError::InvalidData {
				error: format!("invalid LNURL Auth response: {}", e),
			})?;

		let untrusted_token = match lnurl_auth_response {
			LnurlAuthResponse { token: Some(token), .. } => token,
			LnurlAuthResponse { reason: Some(reason), .. } => {
				return Err(VssHeaderProviderError::AuthorizationError {
					error: format!("LNURL Auth failed, reason is: {}", reason.escape_debug()),
				});
			},
			_ => {
				return Err(VssHeaderProviderError::InvalidData {
					error: "LNURL Auth response did not contain a token nor an error".to_string(),
				});
			},
		};
		parse_jwt_token(untrusted_token, rejections_at_fetch)
	}

	fn usable_cached_token(&self) -> Option<String> {
		let jwt_token = self.cached_jwt_token.read().unwrap();
		jwt_token.as_ref().filter(|t| t.is_usable()).map(|t| t.token_str.clone())
	}

	async fn get_jwt_token(&self) -> Result<String, VssHeaderProviderError> {
		if let Some(token_str) = self.usable_cached_token() {
			return Ok(token_str);
		}
		let generation = self.fetch_generation.load(Ordering::SeqCst);
		let mut last_fetch_error = self.fetch_lock.lock().await;
		if self.fetch_generation.load(Ordering::SeqCst) != generation {
			// A fetch finished while this request waited: share its outcome, also a failure or a
			// token the local clock already counts as expired, rather than fetching again in turn.
			if let Some(error) = last_fetch_error.as_ref() {
				return Err(VssHeaderProviderError::RequestError { error: error.clone() });
			}
			if let Some(jwt_token) = self.cached_jwt_token.read().unwrap().as_ref() {
				return Ok(jwt_token.token_str.clone());
			}
		}
		// A fetch may also have finished between the check above and reading the generation.
		if let Some(token_str) = self.usable_cached_token() {
			return Ok(token_str);
		}
		let result = self.fetch_or_keep_jwt_token().await;
		*last_fetch_error = result.as_ref().err().map(|e| e.to_string());
		self.fetch_generation.fetch_add(1, Ordering::SeqCst);
		result
	}

	async fn fetch_or_keep_jwt_token(&self) -> Result<String, VssHeaderProviderError> {
		match self.fetch_jwt_token().await {
			Ok(jwt_token) => {
				*self.cached_jwt_token.write().unwrap() = Some(jwt_token.clone());
				Ok(jwt_token.token_str)
			},
			Err(e) => {
				// A token that is only suspected after a rejection, possibly another wallet's
				// or a failed fetch, stays in use until it expires: VSS may still accept it.
				// Try again after `MIN_AGE_TO_REFRESH_AFTER_REJECTION` or the next rejection.
				let mut jwt_token = self.cached_jwt_token.write().unwrap();
				match jwt_token.as_mut().filter(|t| !t.is_expired()) {
					Some(t) => {
						t.fetched_at = SystemTime::now();
						t.rejections_at_fetch = VSS_AUTH_REJECTIONS.load(Ordering::SeqCst);
						Ok(t.token_str.clone())
					},
					None => Err(e),
				}
			},
		}
	}
}

#[async_trait]
impl VssHeaderProvider for KeyDomainLnurlAuthProvider {
	async fn get_headers(
		&self, _request: &[u8],
	) -> Result<HashMap<String, String>, VssHeaderProviderError> {
		let jwt_token = self.get_jwt_token().await?;
		let mut headers = self.default_headers.clone();
		headers.insert(AUTHORIZATION.to_string(), format!("Bearer {}", jwt_token));
		Ok(headers)
	}
}

fn hashing_key(
	engine: &Secp256k1<SignOnly>, parent_key: &Xpriv,
) -> Result<PrivateKey, VssHeaderProviderError> {
	let hashing_child_number =
		ChildNumber::from_normal_idx(HASHING_DERIVATION_INDEX).map_err(internal_error)?;
	parent_key
		.derive_priv(engine, &[hashing_child_number])
		.map(|xpriv| xpriv.to_priv())
		.map_err(internal_error)
}

fn linking_key_path(hashing_key: &PrivateKey, domain_name: &str) -> DerivationPath {
	let mut engine = HmacEngine::<sha256::Hash>::new(&hashing_key.inner[..]);
	engine.input(domain_name.as_bytes());
	let result = Hmac::<sha256::Hash>::from_engine(engine).to_byte_array();
	// unwrap safety: We take 4-byte chunks, so TryInto for [u8; 4] never fails.
	let children = result
		.chunks_exact(4)
		.take(4)
		.map(|i| u32::from_be_bytes(i.try_into().unwrap()))
		.map(ChildNumber::from);
	DerivationPath::from_iter(children)
}

/// Signs `lnurl_str` with the linking key for `key_domain` and points the callback at
/// `auth_url`'s scheme, host and port, keeping its path and query.
fn sign_lnurl(
	engine: &Secp256k1<SignOnly>, parent_key: &Xpriv, lnurl_str: &str, key_domain: &str,
	auth_url: &Url,
) -> Result<String, VssHeaderProviderError> {
	let invalid_lnurl = || VssHeaderProviderError::InvalidData {
		error: format!("invalid lnurl: {}", lnurl_str.escape_debug()),
	};
	let mut lnurl = Url::parse(lnurl_str).map_err(|_| invalid_lnurl())?;
	let k1_str = lnurl
		.query_pairs()
		.find(|(k, _)| k == K1_QUERY_PARAM)
		.ok_or_else(invalid_lnurl)?
		.1
		.to_string();
	let k1: [u8; 32] = FromHex::from_hex(&k1_str).map_err(|_| invalid_lnurl())?;

	let hashing_private_key = hashing_key(engine, parent_key)?;
	let linking_key_path = linking_key_path(&hashing_private_key, key_domain);
	let linking_private_key =
		parent_key.derive_priv(engine, &linking_key_path).map_err(internal_error)?.to_priv();
	let linking_public_key = linking_private_key.public_key(engine);
	let message = Message::from_digest(k1);
	let sig = engine.sign_ecdsa(&message, &linking_private_key.inner);

	lnurl.set_scheme(auth_url.scheme()).map_err(|_| invalid_lnurl())?;
	lnurl.set_host(auth_url.host_str()).map_err(|_| invalid_lnurl())?;
	lnurl.set_port(auth_url.port()).map_err(|_| invalid_lnurl())?;
	lnurl
		.query_pairs_mut()
		.append_pair(SIG_QUERY_PARAM, &sig.serialize_der().to_string())
		.append_pair(KEY_QUERY_PARAM, &linking_public_key.to_string());
	Ok(lnurl.to_string())
}

fn internal_error(e: bitcoin::bip32::Error) -> VssHeaderProviderError {
	VssHeaderProviderError::InternalError { error: e.to_string() }
}

#[derive(Deserialize, Debug, Clone)]
struct LnurlAuthResponse {
	reason: Option<String>,
	token: Option<String>,
}

#[derive(Deserialize, Debug, Clone)]
struct ExpiryClaim {
	#[serde(rename = "exp")]
	expiry_secs: Option<u64>,
}

fn parse_jwt_token(
	jwt_token: String, rejections_at_fetch: u64,
) -> Result<JwtToken, VssHeaderProviderError> {
	let parts: Vec<&str> = jwt_token.split('.').collect();
	let invalid = || VssHeaderProviderError::InvalidData {
		error: format!("invalid JWT token: {}", jwt_token.escape_debug()),
	};
	if parts.len() != 3 {
		return Err(invalid());
	}
	let _ = URL_SAFE_NO_PAD.decode(parts[0]).map_err(|_| invalid())?;
	let bytes = URL_SAFE_NO_PAD.decode(parts[1]).map_err(|_| invalid())?;
	let _ = URL_SAFE_NO_PAD.decode(parts[2]).map_err(|_| invalid())?;
	let claim: ExpiryClaim = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
	let expiry =
		claim.expiry_secs.and_then(|e| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(e)));
	Ok(JwtToken {
		token_str: jwt_token,
		expiry,
		fetched_at: SystemTime::now(),
		rejections_at_fetch,
	})
}

#[cfg(test)]
mod tests {
	use std::io::{BufRead, BufReader, Write};
	use std::net::{SocketAddr, TcpListener};
	use std::sync::{Arc, Mutex};

	use bitcoin::Network;

	use super::*;

	const K1: &str = "e2af6254a8df433264fa23f67eb8188635d15ce883e8fc020989d5f82ae6f11e";

	fn upstream_test_parent_key() -> Xpriv {
		let bytes: [u8; 32] =
			FromHex::from_hex("abababababababababababababababababababababababababababababababab")
				.unwrap();
		Xpriv::new_master(Network::Testnet, &bytes).unwrap()
	}

	fn sign(lnurl: &str, key_domain: &str, auth_url: &str) -> String {
		sign_lnurl(
			&Secp256k1::signing_only(),
			&upstream_test_parent_key(),
			lnurl,
			key_domain,
			&Url::parse(auth_url).unwrap(),
		)
		.unwrap()
	}

	// vss-client-ng 0.4.1's `sign_lnurl` with the same parent key, for the `bitkit.to`
	// LNURL the mainnet auth server returns.
	#[test]
	fn signs_for_bitkit_to_on_api_bitkit_to() {
		let signed = sign(
			&format!("https://bitkit.to/lnurl_auth/auth?tag=login&k1={K1}&action=login"),
			"bitkit.to",
			"https://api.bitkit.to/lnurl_auth/auth",
		);
		assert_eq!(
			signed,
			format!("https://api.bitkit.to/lnurl_auth/auth?tag=login&k1={K1}&action=login&sig=3045022100b8924431a127bbad6ebe3ce7f9f1894907c1087395306ef1f6a2b7cdcb63fc9f022067c20224274f743c70b8465619369d06742ccc7a88f3d2def14d79dd4c1ed346&key=03a758e690253eb7dace3ee0f351da6fb54f15873cc767dfc85d616e2d9f498986"),
		);
	}

	// The key domain decides the key, whatever host the returned LNURL names.
	#[test]
	fn signs_for_key_domain_when_lnurl_host_differs() {
		let signed = sign(
			&format!("https://api.bitkit.to/lnurl_auth/auth?tag=login&k1={K1}&action=login"),
			"bitkit.to",
			"https://api.bitkit.to/lnurl_auth/auth",
		);
		assert!(signed
			.ends_with("&key=03a758e690253eb7dace3ee0f351da6fb54f15873cc767dfc85d616e2d9f498986"));
	}

	#[test]
	fn canonicalizes_key_domain() {
		let new = |key_domain: &str| {
			KeyDomainLnurlAuthProvider::new(
				upstream_test_parent_key(),
				"https://api.bitkit.to/lnurl_auth/auth".to_string(),
				key_domain.to_string(),
				HashMap::new(),
			)
		};
		assert_eq!(new("BITKIT.TO").unwrap().key_domain, "bitkit.to");
		assert!(new("").is_err());
		assert!(new("127.0.0.1").is_err());
		assert!(new("https://bitkit.to").is_err());
	}

	#[test]
	fn rejects_auth_host_outside_key_domain() {
		let new = |url: &str| {
			KeyDomainLnurlAuthProvider::new(
				upstream_test_parent_key(),
				url.to_string(),
				"bitkit.to".to_string(),
				HashMap::new(),
			)
		};
		assert!(new("https://bitkit.to/lnurl_auth/auth").is_ok());
		assert!(new("https://api.bitkit.to/lnurl_auth/auth").is_ok());
		for url in [
			"https://evil.example/lnurl_auth/auth",
			"https://notbitkit.to/lnurl_auth/auth",
			"https://bitkit.to.evil.example/lnurl_auth/auth",
			"http://127.0.0.1:8080/lnurl_auth/auth",
		] {
			assert!(matches!(new(url), Err(VssHeaderProviderError::InvalidData { .. })), "{url}");
		}
	}

	// vss-client-ng 0.4.1's published `test_sign_lnurl` vector, signed for `example.com`
	// while the callback moves to another host.
	#[test]
	fn matches_upstream_vector_on_another_host() {
		let signed = sign(
			&format!("https://example.com/path?tag=login&k1={K1}"),
			"example.com",
			"http://127.0.0.1:8080/lnurl",
		);
		assert_eq!(
			signed,
			format!("http://127.0.0.1:8080/path?tag=login&k1={K1}&sig=3045022100a75df468de452e618edb8030016eb0894204655c7d93ece1be007fcf36843522022048bc2f00a0a5a30601d274b49cfaf9ef4c76176e5401d0dfb195f5d6ab8ab4c4&key=02d9eb1b467517d685e3b5439082c14bb1a2c9ae672df4d9046d208c193a5846e0"),
		);
	}

	struct AuthServer {
		addr: SocketAddr,
		requests: Arc<Mutex<Vec<String>>>,
	}

	impl AuthServer {
		fn paths(&self) -> Vec<String> {
			self.requests.lock().unwrap().iter().filter(|r| r.starts_with('/')).cloned().collect()
		}
	}

	// Serves the mainnet challenge shape on loopback and answers the n-th signed callback with
	// `callback_body(n)`. Records each request path and each header line, lowercased.
	fn serve_auth(callback_body: impl Fn(usize) -> String + Send + 'static) -> AuthServer {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let addr = listener.local_addr().unwrap();
		let requests = Arc::new(Mutex::new(Vec::new()));
		let server_requests = Arc::clone(&requests);
		std::thread::spawn(move || {
			let mut callbacks = 0;
			for stream in listener.incoming() {
				let mut stream = stream.unwrap();
				let mut reader = BufReader::new(stream.try_clone().unwrap());
				let mut request_line = String::new();
				reader.read_line(&mut request_line).unwrap();
				loop {
					let mut line = String::new();
					reader.read_line(&mut line).unwrap();
					if line == "\r\n" || line.is_empty() {
						break;
					}
					server_requests.lock().unwrap().push(line.trim_end().to_ascii_lowercase());
				}
				let path = request_line.split(' ').nth(1).unwrap().to_string();
				server_requests.lock().unwrap().push(path.clone());
				let body = if path.contains("sig=") {
					callbacks += 1;
					callback_body(callbacks - 1)
				} else {
					format!("https://bitkit.to/lnurl_auth/auth?tag=login&k1={K1}&action=login")
				};
				write!(
					stream,
					"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
					body.len(),
					body
				)
				.unwrap();
			}
		});
		AuthServer { addr, requests }
	}

	fn jwt(exp: u64) -> String {
		let payload = URL_SAFE_NO_PAD.encode(format!(r#"{{"sub":"x","exp":{exp}}}"#));
		format!("e30.{payload}.c2ln")
	}

	fn token_body(token: String) -> String {
		format!(r#"{{"token":"{token}"}}"#)
	}

	// Loopback is outside `bitkit.to`, so these tests skip the host check.
	fn provider(server: &AuthServer) -> KeyDomainLnurlAuthProvider {
		KeyDomainLnurlAuthProvider::new_with_host_check(
			upstream_test_parent_key(),
			format!("http://{}/lnurl_auth/auth", server.addr),
			"bitkit.to".to_string(),
			HashMap::from([("X-Test".to_string(), "1".to_string())]),
			false,
		)
		.unwrap()
	}

	// The callback reaches the auth host with the bitkit.to key, and the JWT is reused while
	// unexpired.
	#[tokio::test]
	async fn fetches_and_caches_jwt_via_auth_host() {
		let server = serve_auth(|_| token_body(jwt(4102444800)));
		let provider = provider(&server);
		for _ in 0..2 {
			let headers = provider.get_headers(&[]).await.unwrap();
			assert_eq!(headers.get("Authorization"), Some(&format!("Bearer {}", jwt(4102444800))));
			assert_eq!(headers.get("X-Test").map(String::as_str), Some("1"));
		}

		let paths = server.paths();
		assert_eq!(paths.len(), 2, "the second call reuses the cached JWT");
		assert_eq!(paths[0], "/lnurl_auth/auth");
		assert!(
			paths[1].starts_with(&format!("/lnurl_auth/auth?tag=login&k1={K1}&action=login&sig="))
		);
		assert!(paths[1]
			.ends_with("&key=03a758e690253eb7dace3ee0f351da6fb54f15873cc767dfc85d616e2d9f498986"));
		assert!(server.requests.lock().unwrap().contains(&format!("host: {}", server.addr)));
	}

	#[tokio::test]
	async fn refetches_expired_jwt() {
		let server = serve_auth(|n| token_body(jwt(1 + n as u64)));
		let provider = provider(&server);
		let first = provider.get_headers(&[]).await.unwrap();
		let second = provider.get_headers(&[]).await.unwrap();
		assert_eq!(server.paths().len(), 4, "an expired JWT is fetched again");
		assert_ne!(first.get("Authorization"), second.get("Authorization"));
	}

	// A token VSS rejected is fetched again, unless it was fetched in the last 30 s.
	#[tokio::test]
	async fn refetches_jwt_after_vss_rejection() {
		let _rejections = VSS_AUTH_REJECTIONS_TEST_LOCK.lock().await;
		let server = serve_auth(|n| token_body(jwt(4102444800 + n as u64)));
		let provider = provider(&server);
		let first = provider.get_headers(&[]).await.unwrap();

		// A young token is kept.
		note_vss_auth_rejection();
		assert_eq!(provider.get_headers(&[]).await.unwrap(), first);
		assert_eq!(server.paths().len(), 2);

		// A token old enough, e.g. one cached by an earlier build, is fetched again.
		provider.cached_jwt_token.write().unwrap().as_mut().unwrap().fetched_at =
			SystemTime::now() - MIN_AGE_TO_REFRESH_AFTER_REJECTION;
		let second = provider.get_headers(&[]).await.unwrap();
		assert_eq!(server.paths().len(), 4, "a rejected JWT is fetched again");
		assert_ne!(first.get("Authorization"), second.get("Authorization"));
	}

	// When the new token can't be fetched, the unexpired old one stays in use, and the next fetch
	// waits for another rejection or `MIN_AGE_TO_REFRESH_AFTER_REJECTION`.
	#[tokio::test]
	async fn keeps_unexpired_jwt_when_refetch_after_rejection_fails() {
		let _rejections = VSS_AUTH_REJECTIONS_TEST_LOCK.lock().await;
		let server = serve_auth(|n| match n {
			0 => token_body(jwt(4102444800)),
			_ => r#"{"status":"ERROR","reason":"down"}"#.to_string(),
		});
		let provider = provider(&server);
		let first = provider.get_headers(&[]).await.unwrap();

		let age_token = |provider: &KeyDomainLnurlAuthProvider| {
			provider.cached_jwt_token.write().unwrap().as_mut().unwrap().fetched_at =
				SystemTime::now() - MIN_AGE_TO_REFRESH_AFTER_REJECTION;
		};
		age_token(&provider);
		note_vss_auth_rejection();
		assert_eq!(provider.get_headers(&[]).await.unwrap(), first);
		assert_eq!(server.paths().len(), 4, "the refetch was tried");

		// No new fetch until the back-off passed.
		assert_eq!(provider.get_headers(&[]).await.unwrap(), first);
		assert_eq!(server.paths().len(), 4);

		// An expired token is not kept.
		provider.cached_jwt_token.write().unwrap().as_mut().unwrap().expiry =
			Some(SystemTime::now());
		assert!(provider.get_headers(&[]).await.is_err());
	}

	// Concurrent requests without a usable token share one fetch.
	#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
	async fn concurrent_requests_share_one_jwt_fetch() {
		let server = serve_auth(|n| token_body(jwt(4102444800 + n as u64)));
		let provider = Arc::new(provider(&server));
		let requests: Vec<_> = (0..8)
			.map(|_| {
				let provider = Arc::clone(&provider);
				tokio::spawn(async move { provider.get_headers(&[]).await.unwrap() })
			})
			.collect();
		let mut headers = Vec::new();
		for request in requests {
			headers.push(request.await.unwrap());
		}
		assert!(headers.windows(2).all(|pair| pair[0] == pair[1]));
		assert_eq!(server.paths().len(), 2, "one challenge and one callback");
	}

	// Requests that waited for a failed fetch share its error instead of fetching in turn.
	#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
	async fn concurrent_requests_share_a_failed_jwt_fetch() {
		let server =
			serve_auth(|_| r#"{"status":"ERROR","reason":"Invalid signature"}"#.to_string());
		let provider = Arc::new(provider(&server));
		let requests: Vec<_> = (0..8)
			.map(|_| {
				let provider = Arc::clone(&provider);
				tokio::spawn(async move { provider.get_headers(&[]).await })
			})
			.collect();
		for request in requests {
			assert!(request.await.unwrap().is_err());
		}
		let fetches = server.paths().len() / 2;
		assert!(fetches < 8, "{fetches} fetches for 8 requests");

		// A later request fetches again.
		assert!(provider.get_headers(&[]).await.is_err());
		assert_eq!(server.paths().len() / 2, fetches + 1);
	}

	#[tokio::test]
	async fn reports_auth_server_reason() {
		let server =
			serve_auth(|_| r#"{"status":"ERROR","reason":"Invalid signature"}"#.to_string());
		let err = provider(&server).get_headers(&[]).await.unwrap_err();
		assert!(
			matches!(&err, VssHeaderProviderError::AuthorizationError { error } if error.contains("Invalid signature")),
			"{err:?}"
		);
	}

	#[tokio::test]
	async fn rejects_response_without_token_or_reason() {
		let server = serve_auth(|_| "{}".to_string());
		let err = provider(&server).get_headers(&[]).await.unwrap_err();
		assert!(matches!(err, VssHeaderProviderError::InvalidData { .. }), "{err:?}");
	}

	#[tokio::test]
	async fn rejects_malformed_jwt() {
		let server = serve_auth(|_| token_body("not-a-jwt".to_string()));
		let err = provider(&server).get_headers(&[]).await.unwrap_err();
		assert!(matches!(err, VssHeaderProviderError::InvalidData { .. }), "{err:?}");
	}
}
