// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, RwLock, TryLockError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bdk_chain::bdk_core::spk_client::{
	FullScanRequest as BdkFullScanRequest, FullScanResponse as BdkFullScanResponse,
	SyncProgress as BdkSyncProgress, SyncRequest as BdkSyncRequest,
	SyncResponse as BdkSyncResponse,
};
use bdk_electrum::BdkElectrumClient;
use bdk_wallet::{KeychainKind as BdkKeyChainKind, Update as BdkUpdate};
use bitcoin::{FeeRate, Network, Script, ScriptBuf, Transaction, Txid};
use electrum_client::{
	Batch, Client as ElectrumClient, Config as ElectrumConfig,
	ConfigBuilder as ElectrumConfigBuilder, ElectrumApi, Error as ElectrumError,
};
use lightning::chain::{Confirm, Filter, WatchedOutput};
use lightning::log_warn;
use lightning::util::ser::Writeable;
use lightning_transaction_sync::ElectrumSyncClient;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use super::{
	non_final_rejection, periodically_archive_fully_resolved_monitors, BroadcastResponse,
	OnchainSyncScope, WalletSyncStatus,
};
use crate::config::{
	AddressTypeRuntimeConfig, Config, ElectrumSyncConfig, BDK_CLIENT_STOP_GAP,
	BDK_ELECTRUM_CLIENT_BATCH_SIZE, BDK_WALLET_SYNC_TIMEOUT_SECS,
	DEFAULT_ELECTRUM_CONNECTION_TIMEOUT_SECS, FEE_RATE_CACHE_UPDATE_TIMEOUT_SECS,
	LDK_WALLET_SYNC_TIMEOUT_SECS, TX_BROADCAST_TIMEOUT_SECS,
};
use crate::error::Error;
use crate::fee_estimator::{
	apply_post_estimation_adjustments, get_all_conf_targets, get_num_block_defaults_for_target,
	ConfirmationTarget, OnchainFeeEstimator,
};
use crate::io::utils::write_node_metrics;
use crate::logger::{log_bytes, log_error, log_info, log_trace, LdkLogger, Logger};
use crate::quiescence::{ShutdownError, WorkTracker};
use crate::types::{ChainMonitor, ChannelManager, DynStore, Sweeper, Wallet};
use crate::NodeMetrics;

const ELECTRUM_CLIENT_NUM_RETRIES: u8 = 3;

// How often `start` tries to open a connection before it fails. The attempts share one deadline,
// the configured connection timeout plus the margin below, so a start waits about that long for
// each connection it opens, as it did with a single attempt.
const ELECTRUM_START_CONNECT_ATTEMPTS: u32 = 3;

// Added to the configured connection timeout for the attempts' shared deadline. The timeout bounds
// the TCP connect alone, so a slow name lookup followed by a slow connect, which a single attempt
// survived, still fits.
const ELECTRUM_START_CONNECT_DNS_MARGIN: Duration = Duration::from_secs(3);

// The wait before the next attempt after one failed; each later one waits twice as long.
const ELECTRUM_START_CONNECT_BACKOFF: Duration = Duration::from_millis(500);

// Whether another attempt may fix a failed connect: the network or the server failed, rather than
// the URL or the TLS setup being wrong.
fn electrum_connect_retryable(error: &ElectrumError) -> bool {
	match error {
		ElectrumError::IOError(_) | ElectrumError::SharedIOError(_) => true,
		ElectrumError::AllAttemptsErrored(errors) => errors.iter().any(electrum_connect_retryable),
		_ => false,
	}
}

/// Why [`connect_with_retries`] gave up.
#[derive(Debug)]
enum ConnectFailure<E> {
	/// The last attempt's error.
	Failed(E),
	/// The attempts' shared deadline passed while one was still under way.
	DeadlineExceeded,
	/// An attempt panicked instead of returning.
	Panicked,
	/// Too many earlier attempts are still under way, or no thread could be started.
	TooManyPending,
}

impl<E: Display> Display for ConnectFailure<E> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Failed(e) => write!(f, "{}", e),
			Self::DeadlineExceeded => write!(f, "connection timed out"),
			Self::Panicked => write!(f, "the connection attempt panicked"),
			Self::TooManyPending => {
				write!(f, "too many earlier connection attempts are still under way")
			},
		}
	}
}

/// Counts the connect threads that have not ended, attempts left behind at a deadline included,
/// and refuses new ones past `cap`: a server that never answers must not pile up threads over
/// repeated starts.
struct ConnectThreads {
	running: AtomicUsize,
	cap: usize,
}

impl ConnectThreads {
	fn new(cap: usize) -> Self {
		Self { running: AtomicUsize::new(0), cap }
	}

	fn try_begin(self: &Arc<Self>) -> Option<ConnectThreadGuard> {
		self.running
			.fetch_update(Ordering::AcqRel, Ordering::Acquire, |running| {
				(running < self.cap).then_some(running + 1)
			})
			.ok()
			.map(|_| ConnectThreadGuard(Arc::clone(self)))
	}
}

struct ConnectThreadGuard(Arc<ConnectThreads>);

impl Drop for ConnectThreadGuard {
	fn drop(&mut self) {
		self.0.running.fetch_sub(1, Ordering::AcqRel);
	}
}

// How many connect threads may be under way for one server. An attempt ends when its name lookup
// and its TCP connect do. Only the connect is bounded by the socket timeout, the lookup by the
// system resolver, so a thread can outlive its call by more than that timeout: the cap bounds
// their number whatever they wait on.
const ELECTRUM_CONNECT_THREADS_PER_SERVER: usize = 16;

// One count per server URL, so that attempts stalled on one server never refuse another.
static ELECTRUM_CONNECT_THREADS: LazyLock<Mutex<HashMap<String, Arc<ConnectThreads>>>> =
	LazyLock::new(|| Mutex::new(HashMap::new()));

fn connect_threads_for(server_url: &str) -> Arc<ConnectThreads> {
	let mut servers = ELECTRUM_CONNECT_THREADS.lock().unwrap_or_else(PoisonError::into_inner);
	// Forget the servers that nothing connects to anymore.
	servers.retain(|url, threads| url == server_url || Arc::strong_count(threads) > 1);
	let threads = servers
		.entry(server_url.to_owned())
		.or_insert_with(|| Arc::new(ConnectThreads::new(ELECTRUM_CONNECT_THREADS_PER_SERVER)));
	Arc::clone(threads)
}

/// How [`connect_with_retries`] makes its attempts.
#[derive(Clone)]
struct ConnectPolicy {
	/// The most attempts to make, the one made alongside a stalled attempt included.
	attempts: u32,
	/// The wait before the next attempt after one failed, doubled each time.
	backoff: Duration,
	/// The time all attempts have between them.
	total_timeout: Duration,
	/// Bounds the attempts under way, those of earlier calls included.
	threads: Arc<ConnectThreads>,
	// Per node, even when two nodes share the per-server thread cap.
	native_work: Arc<WorkTracker>,
}

impl ConnectPolicy {
	/// The policy for a connection `start` opens to `server_url`, whose socket timeout is
	/// `connection_timeout`.
	fn for_start(server_url: &str, connection_timeout: Duration) -> Self {
		Self {
			attempts: ELECTRUM_START_CONNECT_ATTEMPTS,
			backoff: ELECTRUM_START_CONNECT_BACKOFF,
			total_timeout: connection_timeout + ELECTRUM_START_CONNECT_DNS_MARGIN,
			threads: connect_threads_for(server_url),
			native_work: Arc::new(WorkTracker::default()),
		}
	}
}

enum ConnectAttempt<T, E> {
	Done(Result<T, E>),
	Panicked,
}

/// Waits until `wake` for the next attempt to report. At or past `wake` it still takes a report
/// that is already there, so that a connection made just in time is kept.
fn next_connect_report<T, E>(
	receiver: &Receiver<ConnectAttempt<T, E>>, wake: Instant,
) -> Result<ConnectAttempt<T, E>, RecvTimeoutError> {
	receiver.recv_timeout(wake.saturating_duration_since(Instant::now()))
}

/// Runs `connect` until it succeeds, `policy.attempts` of it have been made, it fails with an
/// error that is not `retryable`, or `policy.total_timeout` has passed since the call.
///
/// - An attempt that fails is followed by the next after `backoff`, twice as long each time.
/// - An attempt that has neither connected nor failed after a third of `total_timeout` gets a
///   second one alongside it, on a connection of its own, and whichever connects first is used.
///   This is done once per call.
///
/// All attempts share the one deadline, so the caller waits about `total_timeout` at most. An
/// attempt still under way when the call returns ends on its own thread, by its socket timeout
/// in most cases, and its connection is dropped; `policy.threads` bounds how many of those may
/// exist.
/// Blocks the calling thread.
fn connect_with_retries<T: Send + 'static, E: Display + Send + 'static>(
	what: &str, policy: &ConnectPolicy, logger: &Logger, retryable: impl Fn(&E) -> bool,
	connect: Arc<dyn Fn() -> Result<T, E> + Send + Sync>,
) -> Result<T, ConnectFailure<E>> {
	let ConnectPolicy { attempts, backoff, total_timeout, threads, native_work } = policy;
	let (attempts, backoff, total_timeout) = (*attempts, *backoff, *total_timeout);
	let deadline = Instant::now() + total_timeout;
	let hedge_after = total_timeout / 3;
	let (sender, receiver) = channel();
	let start_attempt = || {
		let Some(guard) = threads.try_begin() else { return false };
		let Ok(permit) = native_work.admit() else { return false };
		let (connect, sender) = (Arc::clone(&connect), sender.clone());
		let attempt = move || {
			let _guard = guard;
			let outcome = match catch_unwind(AssertUnwindSafe(|| connect())) {
				Ok(res) => ConnectAttempt::Done(res),
				Err(_) => ConnectAttempt::Panicked,
			};
			// Nobody listens anymore if the call has returned.
			let failed = matches!(outcome, ConnectAttempt::Panicked);
			drop(sender.send(outcome));
			permit.complete(failed.then_some(ShutdownError::TaskFailed));
		};
		std::thread::Builder::new().name("electrum-connect".to_owned()).spawn(attempt).is_ok()
	};

	if !start_attempt() {
		return Err(ConnectFailure::TooManyPending);
	}
	let (mut started, mut under_way, mut hedged) = (1, 1, false);
	let mut last_started = Instant::now();
	let mut wait = backoff;
	loop {
		let may_hedge = !hedged && under_way == 1 && started < attempts;
		let wake = if may_hedge { deadline.min(last_started + hedge_after) } else { deadline };
		match next_connect_report(&receiver, wake) {
			Ok(ConnectAttempt::Done(Ok(connection))) => {
				if started > 1 {
					log_info!(logger, "Connected to {} after {} attempts.", what, started);
				}
				return Ok(connection);
			},
			Ok(ConnectAttempt::Done(Err(e))) => {
				under_way -= 1;
				if under_way > 0 {
					log_warn!(
						logger,
						"An attempt to connect to {} failed: {}. Another is still under way.",
						what,
						e
					);
					continue;
				}
				if started >= attempts || !retryable(&e) || Instant::now() + wait >= deadline {
					return Err(ConnectFailure::Failed(e));
				}
				log_warn!(
					logger,
					"Attempt {} of {} to connect to {} failed: {}. Retrying in {}ms.",
					started,
					attempts,
					what,
					e,
					wait.as_millis()
				);
				std::thread::sleep(wait);
				wait = wait.saturating_mul(2);
				if !start_attempt() {
					return Err(ConnectFailure::Failed(e));
				}
				started += 1;
				under_way = 1;
				last_started = Instant::now();
			},
			Ok(ConnectAttempt::Panicked) => {
				under_way -= 1;
				log_error!(logger, "An attempt to connect to {} panicked.", what);
				if under_way == 0 {
					return Err(ConnectFailure::Panicked);
				}
			},
			Err(RecvTimeoutError::Timeout) => {
				if Instant::now() >= deadline {
					return Err(ConnectFailure::DeadlineExceeded);
				}
				// Neither connected nor failed yet: try a second connection alongside.
				hedged = true;
				if start_attempt() {
					started += 1;
					under_way += 1;
					log_info!(
						logger,
						"No connection to {} after {}ms, trying a second one alongside.",
						what,
						hedge_after.as_millis()
					);
				}
			},
			// Unreachable while `sender` is alive; an attempt that ended without reporting.
			Err(RecvTimeoutError::Disconnected) => return Err(ConnectFailure::Panicked),
		}
	}
}

fn classify_electrum_broadcast(
	expected: Txid, result: Result<Txid, electrum_client::Error>,
) -> BroadcastResponse {
	match result {
		Ok(actual) if actual == expected => BroadcastResponse::Accepted,
		Err(electrum_client::Error::Protocol(response)) => {
			if let Some(message) = response.as_str() {
				// Blockstream electrs serializes daemon errors as a string rather than
				// an Electrum error object. Parse only its sendrawtransaction wrapper.
				let rpc = message
					.strip_prefix("sendrawtransaction RPC error: ")
					.and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok());
				return match rpc {
					Some(rpc)
						if rpc.get("code").and_then(|c| c.as_i64()) == Some(-26)
							&& rpc
								.get("message")
								.and_then(|m| m.as_str())
								.is_some_and(|m| non_final_rejection(-26, m)) =>
					{
						BroadcastResponse::Rejected(message.to_owned())
					},
					_ => BroadcastResponse::Unknown,
				};
			}
			let code = response.get("code").and_then(|c| c.as_i64());
			let message = response.get("message").and_then(|m| m.as_str());
			match (code, message) {
				(Some(code), Some(message))
					if non_final_rejection(code, message)
						// electrs wraps Bitcoin Core's -26 refusal as Electrum code 2,
						// retaining the daemon's exact message.
						|| (code == 2 && message.trim() == "non-final") =>
				{
					BroadcastResponse::Rejected(message.to_owned())
				},
				_ => BroadcastResponse::Unknown,
			}
		},
		_ => BroadcastResponse::Unknown,
	}
}

enum BroadcastAttempt {
	/// The server answered, or the answer is already classified.
	Answered(BroadcastResponse),
	/// The connection broke before an answer.
	ConnectionBroken,
	/// No answer within the broadcast timeout while the call may still be in flight.
	TimedOut,
}

// The connection is gone: the request could not be written, or the server closed or reset it.
// Timeouts are left alone, since a slow but healthy connection only gets slower when rebuilt.
fn electrum_connection_broken(error: &ElectrumError) -> bool {
	let lost = |kind: std::io::ErrorKind| {
		!matches!(kind, std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
	};
	match error {
		ElectrumError::IOError(e) => lost(e.kind()),
		ElectrumError::SharedIOError(e) => lost(e.kind()),
		ElectrumError::JSON(e) => e.is_eof(),
		ElectrumError::AllAttemptsErrored(errors) => errors.iter().any(electrum_connection_broken),
		_ => false,
	}
}

fn effective_connection_timeout_secs(configured_timeout_secs: u64, logger: &Logger) -> u8 {
	let requested_timeout = if configured_timeout_secs == 0 {
		log_warn!(
			logger,
			"Electrum connection_timeout_secs is 0; using the safe default of {} seconds.",
			DEFAULT_ELECTRUM_CONNECTION_TIMEOUT_SECS,
		);
		DEFAULT_ELECTRUM_CONNECTION_TIMEOUT_SECS
	} else {
		configured_timeout_secs
	};
	let capped_timeout = requested_timeout.min(u8::MAX as u64) as u8;
	if capped_timeout as u64 != requested_timeout {
		log_warn!(
			logger,
			"Electrum connection_timeout_secs ({}) exceeds maximum of {}; capping to {}.",
			requested_timeout,
			u8::MAX,
			capped_timeout,
		);
	}
	capped_timeout
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FullScanSettings {
	stop_gap: usize,
	batch_size: usize,
}

const PRIMARY_WALLET_FULL_SCAN_SETTINGS: FullScanSettings =
	FullScanSettings { stop_gap: BDK_CLIENT_STOP_GAP, batch_size: BDK_ELECTRUM_CLIENT_BATCH_SIZE };

fn additional_wallet_full_scan_settings(config: &ElectrumSyncConfig) -> FullScanSettings {
	FullScanSettings {
		stop_gap: config.additional_wallet_full_scan_stop_gap.max(1) as usize,
		batch_size: config.additional_wallet_full_scan_batch_size.max(1) as usize,
	}
}

fn additional_wallet_full_scan_timeout(
	settings: FullScanSettings, keychain_count: usize,
) -> Duration {
	let request_count =
		settings.stop_gap.div_ceil(settings.batch_size).saturating_mul(keychain_count);
	let request_count = u64::try_from(request_count).unwrap_or(u64::MAX);
	Duration::from_secs(BDK_WALLET_SYNC_TIMEOUT_SECS.saturating_add(request_count))
}

fn additional_wallet_incremental_batch_size(
	account_index: u32, full_scan_settings: FullScanSettings,
) -> usize {
	if account_index == 0 {
		BDK_ELECTRUM_CLIENT_BATCH_SIZE
	} else {
		full_scan_settings.batch_size
	}
}

fn derived_wallet_incremental_sync_timeout(
	progress: BdkSyncProgress, batch_size: usize,
) -> Duration {
	let request_count = progress
		.spks_remaining
		.div_ceil(batch_size)
		.saturating_add(progress.txids_remaining)
		.saturating_add(progress.outpoints_remaining);
	let request_count = u64::try_from(request_count).unwrap_or(u64::MAX);
	Duration::from_secs(BDK_WALLET_SYNC_TIMEOUT_SECS.saturating_add(request_count))
}

/// The deadline one additional wallet's sync would get on its own.
fn additional_wallet_sync_timeout(
	wallet_account: crate::config::OnchainWalletAccount, request: &super::WalletSyncRequest,
	full_scan_settings: FullScanSettings,
) -> Duration {
	match request {
		super::WalletSyncRequest::Incremental(_) if wallet_account.account_index == 0 => {
			Duration::from_secs(BDK_WALLET_SYNC_TIMEOUT_SECS)
		},
		super::WalletSyncRequest::Incremental(req) => derived_wallet_incremental_sync_timeout(
			req.progress(),
			additional_wallet_incremental_batch_size(
				wallet_account.account_index,
				full_scan_settings,
			),
		),
		super::WalletSyncRequest::FullScan(req) => {
			additional_wallet_full_scan_timeout(full_scan_settings, req.keychains().len())
		},
	}
}

/// Syncs the additional wallets one after another on their connection. electrum-client can lose
/// the wakeup of a call that overlaps another on the same connection, leaving it to wait until a
/// later call reads its response, and nothing else uses this connection. The server answers a
/// connection's requests in order anyway, so each wallet keeps its own deadline.
///
/// After a wallet times out, its abandoned call still runs on the client it used, so the
/// connection is replaced before the next wallet, or the next pass, uses it. If it cannot be
/// replaced, the remaining wallets fail with [`Error::ConnectionFailed`] without being synced.
async fn sync_additional_wallets_in_turn<A, Q, U, C, S, SF, R, RF>(
	requests: impl IntoIterator<Item = (A, Q)>, current_client: impl Fn() -> Arc<C>,
	mut sync_one: S, mut replace: R,
) -> Vec<(A, Result<U, Error>)>
where
	S: FnMut(A, Q, Arc<C>) -> SF,
	SF: std::future::Future<Output = Result<U, Error>>,
	R: FnMut(Arc<C>) -> RF,
	RF: std::future::Future<Output = bool>,
	A: Copy,
{
	let mut results = Vec::new();
	let mut requests = requests.into_iter();
	while let Some((wallet_account, sync_req)) = requests.next() {
		// One snapshot per wallet: the client that runs the call is the one replaced on timeout.
		let client_used = current_client();
		let result = sync_one(wallet_account, sync_req, Arc::clone(&client_used)).await;
		let timed_out = matches!(result, Err(Error::WalletOperationTimeout));
		results.push((wallet_account, result));
		if timed_out && !replace(client_used).await {
			for (wallet_account, _) in requests.by_ref() {
				results.push((wallet_account, Err(Error::ConnectionFailed)));
			}
			break;
		}
	}
	results
}

pub(super) struct ElectrumChainSource {
	server_url: String,
	pub(super) sync_config: ElectrumSyncConfig,
	electrum_runtime_status: RwLock<ElectrumRuntimeStatus>,
	onchain_wallet_sync_status: Mutex<WalletSyncStatus>,
	additional_wallet_sync_status: Mutex<WalletSyncStatus>,
	sync_apply_lock: Mutex<()>,
	lightning_wallet_sync_status: Mutex<WalletSyncStatus>,
	fee_estimator: Arc<OnchainFeeEstimator>,
	pub(super) kv_store: Arc<DynStore>,
	pub(super) config: Arc<Config>,
	pub(super) address_type_runtime_config: Arc<RwLock<AddressTypeRuntimeConfig>>,
	logger: Arc<Logger>,
	pub(super) node_metrics: Arc<RwLock<NodeMetrics>>,
	native_work: Arc<WorkTracker>,
}

impl ElectrumChainSource {
	pub(super) fn new(
		server_url: String, sync_config: ElectrumSyncConfig,
		fee_estimator: Arc<OnchainFeeEstimator>, kv_store: Arc<DynStore>, config: Arc<Config>,
		address_type_runtime_config: Arc<RwLock<AddressTypeRuntimeConfig>>, logger: Arc<Logger>,
		node_metrics: Arc<RwLock<NodeMetrics>>,
	) -> Self {
		let electrum_runtime_status = RwLock::new(ElectrumRuntimeStatus::new());
		let onchain_wallet_sync_status = Mutex::new(WalletSyncStatus::Completed);
		let lightning_wallet_sync_status = Mutex::new(WalletSyncStatus::Completed);
		Self {
			native_work: Arc::new(WorkTracker::default()),
			server_url,
			sync_config,
			electrum_runtime_status,
			onchain_wallet_sync_status,
			additional_wallet_sync_status: Mutex::new(WalletSyncStatus::Completed),
			sync_apply_lock: Mutex::new(()),
			lightning_wallet_sync_status,
			fee_estimator,
			kv_store,
			config,
			address_type_runtime_config,
			logger: Arc::clone(&logger),
			node_metrics,
		}
	}

	/// Connects to the server. With `nothing_to_watch`, which says the node has no channel, channel
	/// monitor or tracked sweeper output, the connection of the Lightning sync is left to that
	/// sync's first run instead of being opened here.
	pub(super) fn start(
		&self, runtime_handle: Handle, nothing_to_watch: bool,
	) -> Result<(), Error> {
		if self.electrum_runtime_status.read().unwrap().client().is_some() {
			debug_assert!(false, "We shouldn't call start if we're already started");
			return Ok(());
		}
		// Connect without holding the status lock, so that `Filter` registrations and
		// `begin_shutdown` never wait behind connection attempts.
		let client = ElectrumRuntimeClient::new_tracked(
			self.server_url.clone(),
			runtime_handle,
			Arc::clone(&self.config),
			Arc::clone(&self.logger),
			self.sync_config.connection_timeout_secs,
			!nothing_to_watch,
			Arc::clone(&self.native_work),
		)?;
		self.electrum_runtime_status.write().unwrap().install(Arc::new(client));
		Ok(())
	}

	#[cfg(test)]
	pub(super) fn tx_sync_connected(&self) -> Option<bool> {
		let client = self.electrum_runtime_status.read().unwrap().client()?;
		Some(client.tx_sync.connected().is_some())
	}

	pub(super) fn close_and_drain(&self, timeout: Duration) -> Result<(), ShutdownError> {
		self.native_work.close();
		tokio::task::block_in_place(|| self.native_work.wait(timeout))
	}

	pub(super) fn stop(&self) {
		let client = self.electrum_runtime_status.write().unwrap().stop();
		if let Some(client) = client {
			client.begin_shutdown();
		}
	}

	pub(super) fn begin_shutdown(&self) {
		let client = self.electrum_runtime_status.read().unwrap().client();
		if let Some(client) = client {
			client.begin_shutdown();
		}
	}

	fn wallet_sync_status(&self, scope: OnchainSyncScope) -> &Mutex<WalletSyncStatus> {
		match scope {
			OnchainSyncScope::Primary => &self.onchain_wallet_sync_status,
			OnchainSyncScope::Additional => &self.additional_wallet_sync_status,
		}
	}

	pub(crate) async fn sync_onchain_wallet(
		&self, onchain_wallet: Arc<Wallet>, scope: OnchainSyncScope,
	) -> (super::WalletSyncOutcome, Option<super::WalletSyncGuard<'_>>) {
		let receiver_res = {
			let mut status_lock = self.wallet_sync_status(scope).lock().unwrap();
			status_lock.register_or_subscribe_pending_sync()
		};
		if let Some(mut sync_receiver) = receiver_res {
			log_info!(self.logger, "Sync in progress, skipping.");
			match sync_receiver.recv().await {
				Ok(Ok(())) => return (super::WalletSyncOutcome::waited(), None),
				Ok(Err(e)) => return (super::WalletSyncOutcome::failed(e), None),
				Err(e) => {
					debug_assert!(false, "Failed to receive wallet sync result: {:?}", e);
					log_error!(self.logger, "Failed to receive wallet sync result: {:?}", e);
					return (super::WalletSyncOutcome::failed(Error::WalletOperationFailed), None);
				},
			}
		}

		let sync_guard = super::WalletSyncGuard::new(self.wallet_sync_status(scope));
		let outcome = self
			.sync_onchain_wallet_inner(onchain_wallet, scope)
			.await
			.unwrap_or_else(super::WalletSyncOutcome::failed);
		// The caller finishes the pass once it has reported the pass's events.
		(outcome, Some(sync_guard))
	}

	async fn sync_onchain_wallet_inner(
		&self, onchain_wallet: Arc<Wallet>, scope: OnchainSyncScope,
	) -> Result<super::WalletSyncOutcome, Error> {
		let electrum_client: Arc<ElectrumRuntimeClient> =
			if let Some(client) = self.electrum_runtime_status.read().unwrap().client().as_ref() {
				Arc::clone(client)
			} else {
				debug_assert!(
					false,
					"We should have started the chain source before syncing the onchain wallet"
				);
				return Err(Error::FeerateEstimationUpdateFailed);
			};

		let primary_incremental =
			self.node_metrics.read().unwrap().latest_onchain_wallet_sync_timestamp.is_some();

		let additional_accounts = match scope {
			OnchainSyncScope::Primary => Vec::new(),
			OnchainSyncScope::Additional => {
				self.address_type_runtime_config.read().unwrap().additional_wallet_accounts()
			},
		};
		if scope == OnchainSyncScope::Additional && additional_accounts.is_empty() {
			return Ok(super::WalletSyncOutcome::skipped());
		}
		// Additional wallets use their own connection: an Electrum server answers a connection's
		// requests in order, so on a shared one the primary's would wait behind theirs.
		let connection = match scope {
			OnchainSyncScope::Primary => electrum_client.main_connection(),
			OnchainSyncScope::Additional => electrum_client.additional_connection().await?,
		};
		let additional_sync_requests = super::collect_additional_sync_requests(
			&additional_accounts,
			&onchain_wallet,
			&self.node_metrics,
			&self.logger,
		)?;
		let additional_full_scan_settings = additional_wallet_full_scan_settings(&self.sync_config);

		let primary_request = match scope {
			OnchainSyncScope::Additional => None,
			OnchainSyncScope::Primary if primary_incremental => {
				Some(super::WalletSyncRequest::Incremental(
					onchain_wallet.get_incremental_sync_request(),
				))
			},
			OnchainSyncScope::Primary => {
				Some(super::WalletSyncRequest::FullScan(onchain_wallet.get_full_scan_request()))
			},
		};

		// Collect cached transactions once and share via Arc to avoid cloning
		// the entire Vec for each spawned task.
		let cached_txs = Arc::new(onchain_wallet.get_cached_txs());

		let now = Instant::now();
		let mut join_set: tokio::task::JoinSet<Result<BdkUpdate, Error>> =
			tokio::task::JoinSet::new();

		{
			let client = Arc::clone(&electrum_client);
			let connection = Arc::clone(&connection);
			let main_client = Arc::clone(&connection.read().unwrap());
			let txs = Arc::clone(&cached_txs);
			match primary_request {
				None => {},
				Some(super::WalletSyncRequest::Incremental(req)) => {
					join_set.spawn(async move {
						client
							.get_incremental_sync_wallet_update(
								&connection,
								main_client,
								req,
								txs.iter().cloned(),
								BDK_ELECTRUM_CLIENT_BATCH_SIZE,
								Duration::from_secs(BDK_WALLET_SYNC_TIMEOUT_SECS),
							)
							.await
							.map(|u| u.into())
					});
				},
				Some(super::WalletSyncRequest::FullScan(req)) => {
					join_set.spawn(async move {
						client
							.get_full_scan_wallet_update(
								&connection,
								main_client,
								req,
								txs.iter().cloned(),
								PRIMARY_WALLET_FULL_SCAN_SETTINGS,
								Duration::from_secs(BDK_WALLET_SYNC_TIMEOUT_SECS),
							)
							.await
							.map(|u| u.into())
					});
				},
			}
		}

		let mut primary_update: Option<BdkUpdate> = None;
		let mut primary_error: Option<Error> = None;
		let mut task_error = None;

		let additional_results = sync_additional_wallets_in_turn(
			additional_sync_requests,
			|| Arc::clone(&connection.read().unwrap()),
			|wallet_account, sync_req, client_used| {
				let timeout = additional_wallet_sync_timeout(
					wallet_account,
					&sync_req,
					additional_full_scan_settings,
				);
				let incremental_batch_size = additional_wallet_incremental_batch_size(
					wallet_account.account_index,
					additional_full_scan_settings,
				);
				let (electrum_client, connection, cached_txs) = (
					Arc::clone(&electrum_client),
					Arc::clone(&connection),
					Arc::clone(&cached_txs),
				);
				let logger = Arc::clone(&self.logger);
				async move {
					let result: Result<BdkUpdate, Error> = match sync_req {
						super::WalletSyncRequest::Incremental(req) => electrum_client
							.get_incremental_sync_wallet_update(
								&connection,
								client_used,
								req,
								cached_txs.iter().cloned(),
								incremental_batch_size,
								timeout,
							)
							.await
							.map(|u| u.into()),
						super::WalletSyncRequest::FullScan(req) => electrum_client
							.get_full_scan_wallet_update(
								&connection,
								client_used,
								req,
								cached_txs.iter().cloned(),
								additional_full_scan_settings,
								timeout,
							)
							.await
							.map(|u| u.into()),
					};
					if let Err(e) = &result {
						log_warn!(logger, "Failed to sync wallet {:?}: {}", wallet_account, e);
					}
					result
				}
			},
			|client_used| {
				let (electrum_client, connection) =
					(Arc::clone(&electrum_client), Arc::clone(&connection));
				async move { electrum_client.replace_connection(&connection, &client_used).await }
			},
		)
		.await;

		while let Some(join_result) = join_set.join_next().await {
			match join_result {
				Ok(Ok(update)) => primary_update = Some(update),
				Ok(Err(e)) => primary_error = Some(e),
				Err(e) => {
					log_warn!(self.logger, "Wallet sync task panicked: {}", e);
					task_error = Some(Error::WalletOperationFailed);
				},
			};
		}

		if scope == OnchainSyncScope::Primary && primary_update.is_none() && primary_error.is_none()
		{
			log_error!(self.logger, "Primary wallet sync task failed unexpectedly");
			primary_error = Some(Error::WalletOperationFailed);
		}
		let mut outcome = super::apply_wallet_sync_results(
			primary_update,
			primary_error,
			task_error,
			additional_results,
			&onchain_wallet,
			&self.node_metrics,
			&self.logger,
			&self.sync_apply_lock,
		);
		if outcome.primary_applied {
			log_info!(
				self.logger,
				"{} of primary on-chain wallet finished in {}ms.",
				if primary_incremental { "Incremental sync" } else { "Full sync" },
				now.elapsed().as_millis()
			);
		}
		if scope == OnchainSyncScope::Additional {
			log_info!(
				self.logger,
				"Sync of {} additional on-chain wallets finished in {}ms.",
				additional_accounts.len(),
				now.elapsed().as_millis()
			);
		}

		if outcome.any_applied {
			if let Err(e) = onchain_wallet.update_payment_store_for_all_transactions() {
				log_error!(self.logger, "Failed to update payment store after wallet syncs: {}", e);
				outcome.error.get_or_insert(e);
			}

			let locked_node_metrics = self.node_metrics.read().unwrap();
			if let Err(e) = write_node_metrics(
				&*locked_node_metrics,
				Arc::clone(&self.kv_store),
				Arc::clone(&self.logger),
			) {
				log_error!(self.logger, "Failed to persist node metrics: {}", e);
			}
		}

		Ok(super::WalletSyncOutcome {
			events: outcome.events,
			evicted_txids: outcome.evicted_txids,
			error: outcome.error,
			synced_accounts: outcome.synced_accounts,
			skipped: false,
			waited: false,
		})
	}

	pub(crate) async fn sync_lightning_wallet(
		&self, channel_manager: Arc<ChannelManager>, chain_monitor: Arc<ChainMonitor>,
		output_sweeper: Arc<Sweeper>,
	) -> Result<(), Error> {
		let receiver_res = {
			let mut status_lock = self.lightning_wallet_sync_status.lock().unwrap();
			status_lock.register_or_subscribe_pending_sync()
		};
		if let Some(mut sync_receiver) = receiver_res {
			log_info!(self.logger, "Sync in progress, skipping.");
			return sync_receiver.recv().await.map_err(|e| {
				debug_assert!(false, "Failed to receive wallet sync result: {:?}", e);
				log_error!(self.logger, "Failed to receive wallet sync result: {:?}", e);
				Error::TxSyncFailed
			})?;
		}

		let res =
			self.sync_lightning_wallet_inner(channel_manager, chain_monitor, output_sweeper).await;

		self.lightning_wallet_sync_status.lock().unwrap().propagate_result_to_subscribers(res);

		res
	}

	async fn sync_lightning_wallet_inner(
		&self, channel_manager: Arc<ChannelManager>, chain_monitor: Arc<ChainMonitor>,
		output_sweeper: Arc<Sweeper>,
	) -> Result<(), Error> {
		let sync_cman = Arc::clone(&channel_manager);
		let sync_cmon = Arc::clone(&chain_monitor);
		let sync_sweeper = Arc::clone(&output_sweeper);
		let confirmables: Vec<Arc<dyn Confirm + Sync + Send>> = vec![
			sync_cman as Arc<dyn Confirm + Sync + Send>,
			sync_cmon as Arc<dyn Confirm + Sync + Send>,
			sync_sweeper as Arc<dyn Confirm + Sync + Send>,
		];

		let electrum_client: Arc<ElectrumRuntimeClient> =
			if let Some(client) = self.electrum_runtime_status.read().unwrap().client().as_ref() {
				Arc::clone(client)
			} else {
				debug_assert!(
					false,
					"We should have started the chain source before syncing the lightning wallet"
				);
				return Err(Error::TxSyncFailed);
			};

		let confirmable = electrum_client.wrap_confirmables(&confirmables);
		let res = electrum_client.sync_confirmables(vec![confirmable]).await;

		if let Ok(_) = res {
			let unix_time_secs_opt =
				SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
			{
				let mut locked_node_metrics = self.node_metrics.write().unwrap();
				locked_node_metrics.latest_lightning_wallet_sync_timestamp = unix_time_secs_opt;
				write_node_metrics(
					&*locked_node_metrics,
					Arc::clone(&self.kv_store),
					Arc::clone(&self.logger),
				)?;
			}

			periodically_archive_fully_resolved_monitors(
				Arc::clone(&channel_manager),
				Arc::clone(&chain_monitor),
				Arc::clone(&self.kv_store),
				Arc::clone(&self.logger),
				Arc::clone(&self.node_metrics),
			)?;
		}

		res
	}

	pub(crate) async fn update_fee_rate_estimates(&self) -> Result<(), Error> {
		let electrum_client: Arc<ElectrumRuntimeClient> = if let Some(client) =
			self.electrum_runtime_status.read().unwrap().client().as_ref()
		{
			Arc::clone(client)
		} else {
			debug_assert!(false, "We should have started the chain source before updating fees");
			return Err(Error::FeerateEstimationUpdateFailed);
		};

		let now = Instant::now();

		let new_fee_rate_cache = electrum_client.get_fee_rate_cache_update().await?;
		self.fee_estimator.set_fee_rate_cache(new_fee_rate_cache);

		log_info!(
			self.logger,
			"Fee rate cache update finished in {}ms.",
			now.elapsed().as_millis()
		);

		let unix_time_secs_opt =
			SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
		{
			let mut locked_node_metrics = self.node_metrics.write().unwrap();
			locked_node_metrics.latest_fee_rate_cache_update_timestamp = unix_time_secs_opt;
			// Not written here, to keep the store round trip off `start` and `sync_wallets`: only
			// `status` reads this, and the next metrics write, usually the next sync's, stores it.
		}

		Ok(())
	}

	pub(crate) async fn process_broadcast_package(&self, package: Vec<Transaction>) {
		let electrum_client: Arc<ElectrumRuntimeClient> =
			if let Some(client) = self.electrum_runtime_status.read().unwrap().client().as_ref() {
				Arc::clone(client)
			} else {
				debug_assert!(false, "We should have started the chain source before broadcasting");
				return;
			};

		for tx in package {
			let _ = electrum_client.broadcast(tx).await;
		}
	}

	pub(crate) async fn broadcast_transaction_with_result(
		&self, tx: &Transaction,
	) -> Result<BroadcastResponse, Error> {
		let client =
			self.electrum_runtime_status.read().unwrap().client().ok_or(Error::NotRunning)?;
		Ok(client.broadcast(tx.clone()).await)
	}

	pub(super) async fn get_address_balance(&self, address: &bitcoin::Address) -> Option<u64> {
		let electrum_client: Arc<ElectrumRuntimeClient> =
			if let Some(client) = self.electrum_runtime_status.read().unwrap().client().as_ref() {
				Arc::clone(client)
			} else {
				return None;
			};
		electrum_client.get_address_balance(address).await
	}
}

impl Filter for ElectrumChainSource {
	fn register_tx(&self, txid: &Txid, script_pubkey: &Script) {
		self.electrum_runtime_status.write().unwrap().register_tx(txid, script_pubkey)
	}
	fn register_output(&self, output: lightning::chain::WatchedOutput) {
		self.electrum_runtime_status.write().unwrap().register_output(output)
	}
}

struct ElectrumRuntimeStatus {
	client: Option<Arc<ElectrumRuntimeClient>>,
	// Everything LDK registered through `Filter` since the node was built. LDK registers what a
	// channel needs watched once, so every start hands all of it to that start's tx-sync client:
	// a client that only knew what was registered since its own start would stop watching the
	// channels of a node that is stopped and started again, or whose first start failed.
	registered_txs: HashSet<(Txid, ScriptBuf)>,
	registered_outputs: HashSet<WatchedOutput>,
}

impl ElectrumRuntimeStatus {
	fn new() -> Self {
		Self { client: None, registered_txs: HashSet::new(), registered_outputs: HashSet::new() }
	}

	/// Makes `client` the running client after handing it every `Filter` entry registered so far.
	/// Registrations take the lock this is called under, so none is lost in between.
	fn install(&mut self, client: Arc<ElectrumRuntimeClient>) {
		if self.client.is_some() {
			debug_assert!(false, "We shouldn't call start if we're already started");
			return;
		}

		for (txid, script_pubkey) in &self.registered_txs {
			client.register_tx(txid, script_pubkey);
		}

		for output in &self.registered_outputs {
			client.register_output(output.clone())
		}

		self.client = Some(client);
	}

	pub(super) fn stop(&mut self) -> Option<Arc<ElectrumRuntimeClient>> {
		self.client.take()
	}

	fn client(&self) -> Option<Arc<ElectrumRuntimeClient>> {
		self.client.as_ref().map(Arc::clone)
	}

	fn register_tx(&mut self, txid: &Txid, script_pubkey: &Script) {
		if let Some(client) = &self.client {
			client.register_tx(txid, script_pubkey);
		}
		self.registered_txs.insert((*txid, script_pubkey.to_owned()));
	}

	fn register_output(&mut self, output: lightning::chain::WatchedOutput) {
		if let Some(client) = &self.client {
			client.register_output(output.clone());
		}
		self.registered_outputs.insert(output);
	}
}

type TxSyncClient = ElectrumSyncClient<Arc<Logger>>;

enum TxSyncState<C> {
	// What LDK registered so far, handed to the client once it is connected.
	Unconnected { registered_txs: Vec<(Txid, ScriptBuf)>, registered_outputs: Vec<WatchedOutput> },
	Connected(Arc<C>),
}

/// The client syncing LDK's `Confirm` implementations, which needs a connection of its own.
///
/// A node with channels, channel monitors or tracked sweeper outputs connects it in `start`, a
/// node whose channels are all closed but not yet resolved included. A node without any leaves
/// that to its first Lightning sync, so that `start` neither waits for
/// this connection nor fails with it. `Filter` registrations made in between are kept and handed
/// over, so the client never misses one.
struct LazyTxSync<C: Filter> {
	state: Mutex<TxSyncState<C>>,
	// Held while connecting, so that concurrent callers open one connection between them.
	connecting: Mutex<()>,
	connect: Box<dyn Fn() -> Result<C, Error> + Send + Sync>,
}

impl<C: Filter> LazyTxSync<C> {
	fn new(connect: Box<dyn Fn() -> Result<C, Error> + Send + Sync>) -> Self {
		let state =
			TxSyncState::Unconnected { registered_txs: Vec::new(), registered_outputs: Vec::new() };
		Self { state: Mutex::new(state), connecting: Mutex::new(()), connect }
	}

	fn connected(&self) -> Option<Arc<C>> {
		match &*self.state.lock().unwrap_or_else(PoisonError::into_inner) {
			TxSyncState::Connected(client) => Some(Arc::clone(client)),
			TxSyncState::Unconnected { .. } => None,
		}
	}

	/// Makes `client` the connected client, unless there already is one, after handing it every
	/// registration made so far. Registrations wait on the same lock, so none is lost in between.
	fn install(&self, client: C) -> Arc<C> {
		let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
		match &mut *state {
			TxSyncState::Connected(current) => Arc::clone(current),
			TxSyncState::Unconnected { registered_txs, registered_outputs } => {
				for (txid, script_pubkey) in registered_txs.drain(..) {
					client.register_tx(&txid, &script_pubkey);
				}
				for output in registered_outputs.drain(..) {
					client.register_output(output);
				}
				let client = Arc::new(client);
				*state = TxSyncState::Connected(Arc::clone(&client));
				client
			},
		}
	}

	/// Returns the connected client, connecting it first if needed. Blocks while it connects, but
	/// not behind another caller's connect: it then returns `None` at once, so that a connect
	/// which hangs is never joined by more waiting threads.
	fn get_or_connect(&self) -> Result<Option<Arc<C>>, Error> {
		let _connecting = match self.connecting.try_lock() {
			Ok(guard) => guard,
			Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
			Err(TryLockError::WouldBlock) => return Ok(self.connected()),
		};
		if let Some(client) = self.connected() {
			return Ok(Some(client));
		}
		Ok(Some(self.install((self.connect)()?)))
	}

	fn register_tx(&self, txid: &Txid, script_pubkey: &Script) {
		match &mut *self.state.lock().unwrap_or_else(PoisonError::into_inner) {
			TxSyncState::Connected(client) => client.register_tx(txid, script_pubkey),
			TxSyncState::Unconnected { registered_txs, .. } => {
				registered_txs.push((*txid, script_pubkey.to_owned()))
			},
		}
	}

	fn register_output(&self, output: WatchedOutput) {
		match &mut *self.state.lock().unwrap_or_else(PoisonError::into_inner) {
			TxSyncState::Connected(client) => client.register_output(output),
			TxSyncState::Unconnected { registered_outputs, .. } => registered_outputs.push(output),
		}
	}
}

/// One Electrum connection. The main one is shared by primary wallet sync, fee updates, balance
/// lookups and broadcasts; additional wallets sync over a second one.
struct MainElectrumClient {
	electrum_client: Arc<ElectrumClient>,
	bdk_electrum_client: Arc<BdkElectrumClient<Arc<ElectrumClient>>>,
}

impl MainElectrumClient {
	fn connect(server_url: &str, electrum_config: &ElectrumConfig) -> Result<Self, ElectrumError> {
		let electrum_client =
			Arc::new(ElectrumClient::from_config(server_url, electrum_config.clone())?);
		let bdk_electrum_client = Arc::new(BdkElectrumClient::new(Arc::clone(&electrum_client)));
		Ok(Self { electrum_client, bdk_electrum_client })
	}
}

type ConnectMainClient = Arc<dyn Fn() -> Result<MainElectrumClient, ElectrumError> + Send + Sync>;
type ConnectTxSyncClient = Arc<dyn Fn() -> Result<ElectrumClient, ElectrumError> + Send + Sync>;

/// A replaceable Electrum connection: a call that finds it broken swaps in a new one.
type ElectrumConnection = Arc<RwLock<Arc<MainElectrumClient>>>;

struct ElectrumRuntimeClient {
	// electrum-client only reconnects a `Client` once no other call holds it, and a call left
	// waiting on a dropped connection can hold it forever. A call that finds the connection
	// broken therefore replaces the whole client instead of relying on that internal reconnect.
	main_client: ElectrumConnection,
	// Opened on the first sync of additional wallets, so nodes without them keep two connections.
	additional_client: tokio::sync::OnceCell<ElectrumConnection>,
	connect_main: ConnectMainClient,
	tx_sync: Arc<LazyTxSync<TxSyncClient>>,
	runtime_handle: Handle,
	config: Arc<Config>,
	logger: Arc<Logger>,
	confirm_gate: Arc<ConfirmGate>,
	native_work: Arc<WorkTracker>,
}

impl ElectrumRuntimeClient {
	#[cfg(test)]
	fn new(
		server_url: String, runtime_handle: Handle, config: Arc<Config>, logger: Arc<Logger>,
		connection_timeout_secs: u64, connect_tx_sync_now: bool,
	) -> Result<Self, Error> {
		Self::new_tracked(
			server_url,
			runtime_handle,
			config,
			logger,
			connection_timeout_secs,
			connect_tx_sync_now,
			Arc::new(WorkTracker::default()),
		)
	}

	fn new_tracked(
		server_url: String, runtime_handle: Handle, config: Arc<Config>, logger: Arc<Logger>,
		connection_timeout_secs: u64, connect_tx_sync_now: bool, native_work: Arc<WorkTracker>,
	) -> Result<Self, Error> {
		// Every socket operation needs a finite bound so a cancelled blocking job eventually
		// completes and cannot hold owned-runtime shutdown open indefinitely.
		let timeout = effective_connection_timeout_secs(connection_timeout_secs, logger.as_ref());

		let electrum_config = ElectrumConfigBuilder::new()
			.retry(ELECTRUM_CLIENT_NUM_RETRIES)
			.timeout(Some(timeout))
			.build();

		let connect_policy = ConnectPolicy {
			native_work,
			..ConnectPolicy::for_start(&server_url, Duration::from_secs(timeout as u64))
		};
		let connect_main: ConnectMainClient = {
			let (server_url, electrum_config) = (server_url.clone(), electrum_config.clone());
			Arc::new(move || MainElectrumClient::connect(&server_url, &electrum_config))
		};
		// The LDK tx-sync client needs its own TCP connection, configured with the same
		// timeout so that its blocking reads are bounded and Tokio's blocking thread pool
		// is not exhausted by threads stuck on dead sockets.
		let connect_tx_sync_client: ConnectTxSyncClient =
			Arc::new(move || ElectrumClient::from_config(&server_url, electrum_config.clone()));
		Self::with_connectors(
			connect_main,
			connect_tx_sync_client,
			connect_policy,
			runtime_handle,
			config,
			logger,
			connect_tx_sync_now,
		)
	}

	/// Opens the connections of [`Self::new`] through the given connectors, making the attempts
	/// for each connection as `connect_policy` says.
	fn with_connectors(
		connect_main: ConnectMainClient, connect_tx_sync_client: ConnectTxSyncClient,
		connect_policy: ConnectPolicy, runtime_handle: Handle, config: Arc<Config>,
		logger: Arc<Logger>, connect_tx_sync_now: bool,
	) -> Result<Self, Error> {
		// An attempt that fails or stalls, e.g. on a network that is busy while the app starts,
		// must not fail the start: retry within the time a single attempt may take.
		let main_client = connect_with_retries(
			"Electrum server",
			&connect_policy,
			logger.as_ref(),
			electrum_connect_retryable,
			Arc::clone(&connect_main),
		)
		.map_err(|e| {
			log_error!(logger, "Failed to connect to Electrum server: {}", e);
			Error::ConnectionFailed
		})?;

		let new_tx_sync = {
			let logger = Arc::clone(&logger);
			move |client: ElectrumClient| {
				ElectrumSyncClient::from_client(Arc::new(client), Arc::clone(&logger)).map_err(
					|e| {
						log_error!(logger, "Failed to initialize Electrum tx sync client: {}", e);
						Error::ConnectionFailed
					},
				)
			}
		};
		let connect_tx_sync_later = {
			let (connect, new_tx_sync, logger) =
				(Arc::clone(&connect_tx_sync_client), new_tx_sync.clone(), Arc::clone(&logger));
			move || {
				let client = connect().map_err(|e| {
					log_error!(logger, "Failed to connect to Electrum server for tx sync: {}", e);
					Error::ConnectionFailed
				})?;
				new_tx_sync(client)
			}
		};
		let tx_sync = Arc::new(LazyTxSync::new(Box::new(connect_tx_sync_later)));
		if connect_tx_sync_now {
			let client = connect_with_retries(
				"Electrum server for tx sync",
				&connect_policy,
				logger.as_ref(),
				electrum_connect_retryable,
				connect_tx_sync_client,
			)
			.map_err(|e| {
				log_error!(logger, "Failed to connect to Electrum server for tx sync: {}", e);
				Error::ConnectionFailed
			})?;
			tx_sync.install(new_tx_sync(client)?);
		}
		Ok(Self {
			native_work: connect_policy.native_work,
			main_client: Arc::new(RwLock::new(Arc::new(main_client))),
			additional_client: tokio::sync::OnceCell::new(),
			connect_main,
			tx_sync,
			runtime_handle,
			config,
			logger,
			confirm_gate: Arc::new(ConfirmGate::new()),
		})
	}

	fn spawn_blocking<F, T>(&self, operation: F) -> JoinHandle<T>
	where
		F: FnOnce() -> T + Send + 'static,
		T: Send + 'static,
	{
		// Strict shutdown closes this tracker only after its original callers have drained.
		let permit =
			self.native_work.admit().expect("original Electrum callers must precede closure");
		self.runtime_handle.spawn_blocking(move || {
			let result = operation();
			permit.complete(None);
			result
		})
	}

	fn begin_shutdown(&self) {
		self.confirm_gate.deactivate();
	}

	fn main_client(&self) -> Arc<MainElectrumClient> {
		Arc::clone(&self.main_client.read().unwrap())
	}

	fn main_connection(&self) -> ElectrumConnection {
		Arc::clone(&self.main_client)
	}

	async fn additional_connection(&self) -> Result<ElectrumConnection, Error> {
		let connection = self
			.additional_client
			.get_or_try_init(|| async {
				let connect = Arc::clone(&self.connect_main);
				let client = self
					.spawn_blocking(move || connect())
					.await
					.map_err(|_| Error::ConnectionFailed)?
					.map_err(|e| {
						log_error!(
							self.logger,
							"Failed to connect to Electrum server for additional wallets: {}",
							e
						);
						Error::ConnectionFailed
					})?;
				Ok::<_, Error>(Arc::new(RwLock::new(Arc::new(client))))
			})
			.await?;

		// Only additional syncs use this connection, so it idles between passes, and a server or
		// NAT may have dropped it meanwhile. Find out before the pass, and reconnect if so.
		let client = Arc::clone(&connection.read().unwrap());
		let electrum_client = Arc::clone(&client.electrum_client);
		// Bounded like a sync request: electrum-client retries a hung ping at its socket timeout.
		let deadline = Duration::from_secs(BDK_WALLET_SYNC_TIMEOUT_SECS);
		let ping =
			tokio::time::timeout(deadline, self.spawn_blocking(move || electrum_client.ping()))
				.await;
		// Any failure counts: a ping that timed out on an idle connection means a hung one.
		let failure = match ping {
			Ok(Ok(Ok(_))) => None,
			Ok(Ok(Err(e))) => Some(e.to_string()),
			Ok(Err(e)) => Some(e.to_string()),
			Err(_) => Some("timed out".to_owned()),
		};
		if let Some(e) = failure {
			log_info!(self.logger, "Additional wallets' Electrum connection failed a ping: {}", e);
			if !self.replace_connection(connection, &client).await {
				return Err(Error::ConnectionFailed);
			}
		}
		Ok(Arc::clone(connection))
	}

	/// Replaces `used` in `connection`, unless another caller already did, within a sync request's
	/// deadline. Returns whether `connection` now holds another client.
	async fn replace_connection(
		&self, connection: &ElectrumConnection, used: &Arc<MainElectrumClient>,
	) -> bool {
		let deadline = Duration::from_secs(BDK_WALLET_SYNC_TIMEOUT_SECS);
		let reconnect = tokio::time::timeout(deadline, self.reconnect_client(connection, used));
		matches!(reconnect.await, Ok(Ok(true)))
	}

	fn reconnect_main_client(&self, failed: &Arc<MainElectrumClient>) -> JoinHandle<bool> {
		self.reconnect_client(&self.main_client, failed)
	}

	/// Starts replacing `failed` in `connection` with a client on a new connection, unless another
	/// caller already did. The task reports whether the current client differs from `failed`.
	/// Callers never wait past their own deadline for it: a dropped handle keeps reconnecting in
	/// the background.
	fn reconnect_client(
		&self, connection: &ElectrumConnection, failed: &Arc<MainElectrumClient>,
	) -> JoinHandle<bool> {
		let (main_client, connect_main, logger, failed) = (
			Arc::clone(connection),
			Arc::clone(&self.connect_main),
			Arc::clone(&self.logger),
			Arc::clone(failed),
		);
		self.spawn_blocking(move || {
			let is_current = || Arc::ptr_eq(&main_client.read().unwrap(), &failed);
			if !is_current() {
				return true;
			}
			match connect_main() {
				Ok(fresh) => {
					let mut current = main_client.write().unwrap();
					if Arc::ptr_eq(&current, &failed) {
						*current = Arc::new(fresh);
						log_info!(logger, "Reconnected to Electrum server after a failed call.");
					}
					true
				},
				Err(e) => {
					log_error!(logger, "Failed to reconnect to Electrum server: {}", e);
					// A concurrent caller may have installed a working client meanwhile.
					!is_current()
				},
			}
		})
	}

	fn wrap_confirmables(
		&self, confirmables: &[Arc<dyn Confirm + Sync + Send>],
	) -> Arc<dyn Confirm + Sync + Send> {
		Arc::new(ShutdownAwareConfirm::new(
			Arc::downgrade(&self.confirm_gate),
			confirmables.iter().map(Arc::downgrade).collect(),
		))
	}

	pub(crate) async fn get_address_balance(&self, address: &bitcoin::Address) -> Option<u64> {
		use electrum_client::ElectrumApi;

		let script = address.script_pubkey();
		let main_client = self.main_client();
		let electrum_client = Arc::clone(&main_client.electrum_client);
		let balance_result =
			self.spawn_blocking(move || electrum_client.script_get_balance(&script)).await;

		match balance_result {
			Ok(Ok(balance)) => {
				let confirmed = balance.confirmed.max(0) as u64;
				let unconfirmed = balance.unconfirmed.max(0) as u64;
				Some(confirmed + unconfirmed)
			},
			Ok(Err(e)) => {
				if electrum_connection_broken(&e) {
					drop(self.reconnect_main_client(&main_client));
				}
				None
			},
			Err(_) => None,
		}
	}

	/// Opens the tx-sync connection that `start` left to the first Lightning sync, within a
	/// Lightning sync's deadline. A connect still under way at the deadline carries on in the
	/// background, for the next sync to use.
	async fn connect_tx_sync(&self) -> Result<Arc<TxSyncClient>, Error> {
		let tx_sync = Arc::clone(&self.tx_sync);
		let connect = self.spawn_blocking(move || tx_sync.get_or_connect());
		let deadline = Duration::from_secs(LDK_WALLET_SYNC_TIMEOUT_SECS);
		match tokio::time::timeout(deadline, connect).await {
			Ok(Ok(Ok(Some(tx_sync)))) => Ok(tx_sync),
			Ok(Ok(Ok(None))) => {
				log_info!(
					self.logger,
					"The Lightning wallet sync is still connecting, skipping this sync."
				);
				Err(Error::TxSyncFailed)
			},
			// Logged where it failed.
			Ok(Ok(Err(_))) => Err(Error::TxSyncFailed),
			Ok(Err(e)) => {
				log_error!(self.logger, "Connecting the Lightning wallet sync failed: {}", e);
				Err(Error::TxSyncFailed)
			},
			Err(e) => {
				log_error!(self.logger, "Connecting the Lightning wallet sync timed out: {}", e);
				Err(Error::TxSyncTimeout)
			},
		}
	}

	async fn sync_confirmables(
		&self, confirmables: Vec<Arc<dyn Confirm + Sync + Send>>,
	) -> Result<(), Error> {
		let now = Instant::now();

		let tx_sync = match self.tx_sync.connected() {
			Some(tx_sync) => tx_sync,
			None => self.connect_tx_sync().await?,
		};
		let spawn_fut = self.spawn_blocking(move || tx_sync.sync(confirmables));
		let timeout_fut =
			tokio::time::timeout(Duration::from_secs(LDK_WALLET_SYNC_TIMEOUT_SECS), spawn_fut);

		let res = timeout_fut
			.await
			.map_err(|e| {
				log_error!(self.logger, "Sync of Lightning wallet timed out: {}", e);
				Error::TxSyncTimeout
			})?
			.map_err(|e| {
				log_error!(self.logger, "Sync of Lightning wallet failed: {}", e);
				Error::TxSyncFailed
			})?
			.map_err(|e| {
				log_error!(self.logger, "Sync of Lightning wallet failed: {}", e);
				Error::TxSyncFailed
			})?;

		if !self.confirm_gate.is_active() {
			return Err(Error::TxSyncFailed);
		}

		log_info!(
			self.logger,
			"Sync of Lightning wallet finished in {}ms.",
			now.elapsed().as_millis()
		);

		Ok(res)
	}

	async fn get_full_scan_wallet_update(
		&self, connection: &ElectrumConnection, main_client: Arc<MainElectrumClient>,
		request: BdkFullScanRequest<BdkKeyChainKind>,
		cached_txs: impl IntoIterator<Item = impl Into<Arc<Transaction>>>,
		settings: FullScanSettings, timeout: Duration,
	) -> Result<BdkFullScanResponse<BdkKeyChainKind>, Error> {
		let bdk_electrum_client = Arc::clone(&main_client.bdk_electrum_client);
		bdk_electrum_client.populate_tx_cache(cached_txs);

		let spawn_fut = self.spawn_blocking(move || {
			bdk_electrum_client.full_scan(request, settings.stop_gap, settings.batch_size, true)
		});
		let wallet_sync_timeout_fut = tokio::time::timeout(timeout, spawn_fut);

		let result = match wallet_sync_timeout_fut.await {
			Err(e) => {
				log_error!(self.logger, "Sync of on-chain wallet timed out: {}", e);
				return Err(Error::WalletOperationTimeout);
			},
			Ok(result) => result.map_err(|e| {
				log_error!(self.logger, "Sync of on-chain wallet failed: {}", e);
				Error::WalletOperationFailed
			})?,
		};
		match result {
			Ok(update) => Ok(update),
			Err(e) => {
				log_error!(self.logger, "Sync of on-chain wallet failed: {}", e);
				if electrum_connection_broken(&e) {
					drop(self.reconnect_client(connection, &main_client));
				}
				Err(Error::WalletOperationFailed)
			},
		}
	}

	async fn get_incremental_sync_wallet_update(
		&self, connection: &ElectrumConnection, main_client: Arc<MainElectrumClient>,
		request: BdkSyncRequest<(BdkKeyChainKind, u32)>,
		cached_txs: impl IntoIterator<Item = impl Into<Arc<Transaction>>>, batch_size: usize,
		timeout: Duration,
	) -> Result<BdkSyncResponse, Error> {
		let bdk_electrum_client = Arc::clone(&main_client.bdk_electrum_client);
		bdk_electrum_client.populate_tx_cache(cached_txs);

		let spawn_fut =
			self.spawn_blocking(move || bdk_electrum_client.sync(request, batch_size, true));
		let wallet_sync_timeout_fut = tokio::time::timeout(timeout, spawn_fut);

		let result = match wallet_sync_timeout_fut.await {
			Err(e) => {
				log_error!(self.logger, "Incremental sync of on-chain wallet timed out: {}", e);
				return Err(Error::WalletOperationTimeout);
			},
			Ok(result) => result.map_err(|e| {
				log_error!(self.logger, "Incremental sync of on-chain wallet failed: {}", e);
				Error::WalletOperationFailed
			})?,
		};
		match result {
			Ok(update) => Ok(update),
			Err(e) => {
				log_error!(self.logger, "Incremental sync of on-chain wallet failed: {}", e);
				if electrum_connection_broken(&e) {
					drop(self.reconnect_client(connection, &main_client));
				}
				Err(Error::WalletOperationFailed)
			},
		}
	}

	async fn broadcast(&self, tx: Transaction) -> BroadcastResponse {
		self.broadcast_with_timeout(tx, Duration::from_secs(TX_BROADCAST_TIMEOUT_SECS)).await
	}

	async fn broadcast_with_timeout(
		&self, tx: Transaction, timeout: Duration,
	) -> BroadcastResponse {
		// The reconnect and the retry share the original deadline.
		let deadline = tokio::time::Instant::now() + timeout;
		let main_client = self.main_client();
		match self.broadcast_on(&main_client, &tx, timeout).await {
			BroadcastAttempt::Answered(response) => return response,
			// The request may still be delivered by the blocking call.
			BroadcastAttempt::TimedOut => return BroadcastResponse::Unknown,
			BroadcastAttempt::ConnectionBroken => {},
		}
		let reconnect = self.reconnect_main_client(&main_client);
		if !matches!(tokio::time::timeout_at(deadline, reconnect).await, Ok(Ok(true))) {
			return BroadcastResponse::Unknown;
		}
		let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
		if remaining.is_zero() {
			return BroadcastResponse::Unknown;
		}
		// Resubmitting the same transaction is idempotent, so one more attempt on a fresh
		// connection is safe whatever happened to the first one.
		log_info!(self.logger, "Retrying broadcast of {} on a new connection", tx.compute_txid());
		match self.broadcast_on(&self.main_client(), &tx, remaining).await {
			BroadcastAttempt::Answered(response) => response,
			BroadcastAttempt::ConnectionBroken | BroadcastAttempt::TimedOut => {
				BroadcastResponse::Unknown
			},
		}
	}

	async fn broadcast_on(
		&self, main_client: &MainElectrumClient, tx: &Transaction, timeout: Duration,
	) -> BroadcastAttempt {
		let client = Arc::clone(&main_client.electrum_client);
		let expected = tx.compute_txid();
		let tx_bytes = tx.encode();
		let blocking_tx = tx.clone();
		// A timed-out spawn_blocking task may continue on its thread. Its result is unknown.
		let task = self.spawn_blocking(move || client.transaction_broadcast(&blocking_tx));
		match tokio::time::timeout(timeout, task).await {
			Ok(Ok(Ok(actual))) if actual == expected => {
				log_trace!(self.logger, "Successfully broadcast transaction {}", expected);
				BroadcastAttempt::Answered(BroadcastResponse::Accepted)
			},
			Ok(Ok(Ok(actual))) => {
				log_error!(
					self.logger,
					"Broadcast transaction {} returned mismatched txid {}",
					expected,
					actual
				);
				log_trace!(
					self.logger,
					"Failed broadcast transaction bytes: {}",
					log_bytes!(tx_bytes)
				);
				BroadcastAttempt::Answered(BroadcastResponse::Unknown)
			},
			Ok(Ok(Err(error))) => {
				log_error!(self.logger, "Failed to broadcast transaction {}: {}", expected, error);
				log_trace!(
					self.logger,
					"Failed broadcast transaction bytes: {}",
					log_bytes!(tx_bytes)
				);
				if electrum_connection_broken(&error) {
					BroadcastAttempt::ConnectionBroken
				} else {
					BroadcastAttempt::Answered(classify_electrum_broadcast(expected, Err(error)))
				}
			},
			Ok(Err(error)) => {
				log_error!(
					self.logger,
					"Failed to broadcast transaction {} due to task failure: {}",
					expected,
					error
				);
				log_trace!(
					self.logger,
					"Failed broadcast transaction bytes: {}",
					log_bytes!(tx_bytes)
				);
				BroadcastAttempt::Answered(BroadcastResponse::Unknown)
			},
			Err(error) => {
				log_error!(
					self.logger,
					"Failed to broadcast transaction due to timeout {}: {}",
					expected,
					error
				);
				log_trace!(
					self.logger,
					"Failed broadcast transaction bytes: {}",
					log_bytes!(tx_bytes)
				);
				BroadcastAttempt::TimedOut
			},
		}
	}

	async fn get_fee_rate_cache_update(
		&self,
	) -> Result<HashMap<ConfirmationTarget, FeeRate>, Error> {
		let main_client = self.main_client();
		let electrum_client = Arc::clone(&main_client.electrum_client);

		let mut batch = Batch::default();
		let confirmation_targets = get_all_conf_targets();
		for target in confirmation_targets {
			let num_blocks = get_num_block_defaults_for_target(target);
			batch.estimate_fee(num_blocks);
		}

		let spawn_fut = self.spawn_blocking(move || electrum_client.batch_call(&batch));

		let timeout_fut = tokio::time::timeout(
			Duration::from_secs(FEE_RATE_CACHE_UPDATE_TIMEOUT_SECS),
			spawn_fut,
		);

		let raw_estimates_btc_kvb = match timeout_fut.await {
			Err(e) => {
				log_error!(self.logger, "Updating fee rate estimates timed out: {}", e);
				return Err(Error::FeerateEstimationUpdateTimeout);
			},
			Ok(Err(e)) => {
				log_error!(self.logger, "Failed to retrieve fee rate estimates: {}", e);
				return Err(Error::FeerateEstimationUpdateFailed);
			},
			Ok(Ok(Err(e))) => {
				log_error!(self.logger, "Failed to retrieve fee rate estimates: {}", e);
				if electrum_connection_broken(&e) {
					drop(self.reconnect_main_client(&main_client));
				}
				return Err(Error::FeerateEstimationUpdateFailed);
			},
			Ok(Ok(Ok(estimates))) => estimates,
		};

		if raw_estimates_btc_kvb.len() != confirmation_targets.len()
			&& self.config.network == Network::Bitcoin
		{
			// Ensure we fail if we didn't receive all estimates.
			debug_assert!(false,
				"Electrum server didn't return all expected results. This is disallowed on Mainnet."
			);
			log_error!(self.logger,
				"Failed to retrieve fee rate estimates: Electrum server didn't return all expected results. This is disallowed on Mainnet."
			);
			return Err(Error::FeerateEstimationUpdateFailed);
		}

		let mut new_fee_rate_cache = HashMap::with_capacity(10);
		for (target, raw_fee_rate_btc_per_kvb) in
			confirmation_targets.into_iter().zip(raw_estimates_btc_kvb.into_iter())
		{
			// Parse the retrieved serde_json::Value and fall back to 1 sat/vb (10^3 / 10^8 = 10^-5
			// = 0.00001 btc/kvb) if we fail or it yields less than that. This is mostly necessary
			// to continue on `signet`/`regtest` where we might not get estimates (or bogus
			// values).
			let fee_rate_btc_per_kvb = raw_fee_rate_btc_per_kvb
				.as_f64()
				.map_or(0.00001, |converted| converted.max(0.00001));

			// Electrum, just like Bitcoin Core, gives us a feerate in BTC/KvB.
			// Thus, we multiply by 25_000_000 (10^8 / 4) to get satoshis/kwu.
			let fee_rate = {
				let fee_rate_sat_per_kwu = (fee_rate_btc_per_kvb * 25_000_000.0).round() as u64;
				FeeRate::from_sat_per_kwu(fee_rate_sat_per_kwu)
			};

			// LDK 0.0.118 introduced changes to the `ConfirmationTarget` semantics that
			// require some post-estimation adjustments to the fee rates, which we do here.
			let adjusted_fee_rate = apply_post_estimation_adjustments(target, fee_rate);

			new_fee_rate_cache.insert(target, adjusted_fee_rate);

			log_trace!(
				self.logger,
				"Fee rate estimation updated for {:?}: {} sats/kwu",
				target,
				adjusted_fee_rate.to_sat_per_kwu(),
			);
		}

		Ok(new_fee_rate_cache)
	}
}

struct ConfirmGate {
	active: AtomicBool,
}

impl ConfirmGate {
	fn new() -> Self {
		Self { active: AtomicBool::new(true) }
	}

	fn deactivate(&self) {
		self.active.store(false, Ordering::Release);
	}

	fn is_active(&self) -> bool {
		self.active.load(Ordering::Acquire)
	}
}

struct ShutdownAwareConfirm {
	gate: Weak<ConfirmGate>,
	confirmables: Vec<Weak<dyn Confirm + Sync + Send>>,
}

impl ShutdownAwareConfirm {
	fn new(gate: Weak<ConfirmGate>, confirmables: Vec<Weak<dyn Confirm + Sync + Send>>) -> Self {
		Self { gate, confirmables }
	}

	fn with_confirmables<T>(
		&self, inactive_result: T, f: impl FnOnce(&[Arc<dyn Confirm + Sync + Send>]) -> T,
	) -> T {
		let Some(gate) = self.gate.upgrade() else {
			return inactive_result;
		};
		if !gate.is_active() {
			return inactive_result;
		}

		let Some(confirmables): Option<Vec<Arc<dyn Confirm + Sync + Send>>> =
			self.confirmables.iter().map(Weak::upgrade).collect()
		else {
			return inactive_result;
		};
		if !gate.is_active() {
			return inactive_result;
		}
		f(&confirmables)
	}
}

impl Confirm for ShutdownAwareConfirm {
	fn transactions_confirmed(
		&self, header: &bitcoin::block::Header,
		txdata: &lightning::chain::transaction::TransactionData<'_>, height: u32,
	) {
		self.with_confirmables((), |confirmables| {
			for confirmable in confirmables {
				confirmable.transactions_confirmed(header, txdata, height);
			}
		})
	}

	fn transaction_unconfirmed(&self, txid: &Txid) {
		self.with_confirmables((), |confirmables| {
			for confirmable in confirmables {
				confirmable.transaction_unconfirmed(txid);
			}
		})
	}

	fn best_block_updated(&self, header: &bitcoin::block::Header, height: u32) {
		self.with_confirmables((), |confirmables| {
			for confirmable in confirmables {
				confirmable.best_block_updated(header, height);
			}
		})
	}

	fn get_relevant_txids(&self) -> Vec<(Txid, u32, Option<bitcoin::BlockHash>)> {
		self.with_confirmables(Vec::new(), |confirmables| {
			confirmables.iter().flat_map(|confirmable| confirmable.get_relevant_txids()).collect()
		})
	}
}

impl Filter for ElectrumRuntimeClient {
	fn register_tx(&self, txid: &Txid, script_pubkey: &Script) {
		self.tx_sync.register_tx(txid, script_pubkey)
	}
	fn register_output(&self, output: WatchedOutput) {
		self.tx_sync.register_output(output)
	}
}

#[cfg(test)]
mod tests {
	use std::io::{BufRead, BufReader, Write};
	use std::net::TcpListener;
	use std::panic::{catch_unwind, AssertUnwindSafe};
	use std::process::Command;
	use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
	use std::sync::mpsc::{self, sync_channel};
	use std::thread;
	use std::time::Instant;

	use bitcoin::blockdata::constants::genesis_block;
	use bitcoin::hashes::Hash;

	use super::*;
	use crate::logger::Logger;
	use crate::runtime::Runtime;

	#[test]
	fn electrum_broadcast_unwraps_rpc_result_and_keeps_ambiguous_attempts_unknown() {
		let txid = Txid::from_byte_array([1; 32]);
		let other = Txid::from_byte_array([2; 32]);
		assert_eq!(classify_electrum_broadcast(txid, Ok(txid)), BroadcastResponse::Accepted);
		assert_eq!(classify_electrum_broadcast(txid, Ok(other)), BroadcastResponse::Unknown);
		let refusal = electrum_client::Error::Protocol(
			serde_json::json!({"code": -26, "message": "non-final"}),
		);
		assert_eq!(
			classify_electrum_broadcast(txid, Err(refusal)),
			BroadcastResponse::Rejected("non-final".to_owned())
		);
		let electrs_refusal = electrum_client::Error::Protocol(
			serde_json::json!({"code": 2, "message": "non-final"}),
		);
		assert_eq!(
			classify_electrum_broadcast(txid, Err(electrs_refusal)),
			BroadcastResponse::Rejected("non-final".to_owned())
		);
		let blockstream_refusal =
			"sendrawtransaction RPC error: {\"code\":-26,\"message\":\"non-final\"}";
		assert_eq!(
			classify_electrum_broadcast(
				txid,
				Err(electrum_client::Error::Protocol(serde_json::json!(blockstream_refusal)))
			),
			BroadcastResponse::Rejected(blockstream_refusal.to_owned())
		);
		for response in [
			serde_json::json!({"code": 2, "message": "missing inputs"}),
			serde_json::json!({"code": 2, "message": "Transaction already in block chain"}),
			serde_json::json!(
				"sendrawtransaction RPC error: {\"code\":-25,\"message\":\"non-final\"}"
			),
			serde_json::json!(
				"sendrawtransaction RPC error: {\"code\":-26,\"message\":\"missing inputs\"}"
			),
			serde_json::json!({"code": -25, "message": "non-final"}),
			serde_json::json!({"code": -26, "message": "missing inputs"}),
			serde_json::json!({"code": -26, "message": "already known"}),
		] {
			assert_eq!(
				classify_electrum_broadcast(txid, Err(electrum_client::Error::Protocol(response))),
				BroadcastResponse::Unknown
			);
		}
		assert_eq!(
			classify_electrum_broadcast(
				txid,
				Err(electrum_client::Error::IOError(std::io::Error::other("lost response")))
			),
			BroadcastResponse::Unknown
		);
	}

	fn assert_electrum_protocol_refusal(error: serde_json::Value, expected_reason: String) {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let url = format!("tcp://{}", listener.local_addr().unwrap());
		let server = thread::spawn(move || {
			let (broadcast_stream, _) = listener.accept().unwrap();
			let (_sync_stream, _) = listener.accept().unwrap();
			let mut line = String::new();
			BufReader::new(broadcast_stream.try_clone().unwrap()).read_line(&mut line).unwrap();
			let request: serde_json::Value = serde_json::from_str(&line).unwrap();
			assert_eq!(request["method"], "blockchain.transaction.broadcast");
			let response = serde_json::json!({
				"jsonrpc": "2.0",
				"id": request["id"],
				"error": error
			});
			writeln!(&broadcast_stream, "{}", response).unwrap();
		});

		let logger = Arc::new(Logger::new_log_facade());
		let runtime = Runtime::new(Arc::clone(&logger)).unwrap();
		let client = ElectrumRuntimeClient::new(
			url,
			runtime.handle().clone(),
			Arc::new(Config::default()),
			logger,
			1,
			true,
		)
		.unwrap();
		let tx = Transaction {
			version: bitcoin::transaction::Version::TWO,
			lock_time: bitcoin::absolute::LockTime::ZERO,
			input: vec![],
			output: vec![],
		};
		assert_eq!(
			runtime.block_on(client.broadcast(tx)),
			BroadcastResponse::Rejected(expected_reason)
		);
		server.join().unwrap();
	}

	#[test]
	fn electrum_protocol_refusal_does_not_become_acceptance_after_join() {
		assert_electrum_protocol_refusal(
			serde_json::json!({"code": 2, "message": "non-final"}),
			"non-final".to_owned(),
		);
		let blockstream_refusal =
			"sendrawtransaction RPC error: {\"code\":-26,\"message\":\"non-final\"}";
		assert_electrum_protocol_refusal(
			serde_json::json!(blockstream_refusal),
			blockstream_refusal.to_owned(),
		);
	}

	#[test]
	fn electrum_timeout_returns_unknown_while_blocking_rpc_remains_in_flight() {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let url = format!("tcp://{}", listener.local_addr().unwrap());
		let (release_sender, release_receiver) = sync_channel::<()>(0);
		let (finished_sender, finished_receiver) = sync_channel::<()>(0);
		let server = thread::spawn(move || {
			let (mut broadcast_stream, _) = listener.accept().unwrap();
			let (_sync_stream, _) = listener.accept().unwrap();
			let mut line = String::new();
			BufReader::new(broadcast_stream.try_clone().unwrap()).read_line(&mut line).unwrap();
			let request: serde_json::Value = serde_json::from_str(&line).unwrap();
			assert_eq!(request["method"], "blockchain.transaction.broadcast");
			release_receiver.recv().unwrap();
			let response = serde_json::json!({
				"jsonrpc": "2.0", "id": request["id"],
				"result": bitcoin::hashes::sha256d::Hash::hash(&[]).to_string()
			});
			writeln!(broadcast_stream, "{}", response).unwrap();
			finished_sender.send(()).unwrap();
		});

		let logger = Arc::new(Logger::new_log_facade());
		let runtime = Runtime::new(Arc::clone(&logger)).unwrap();
		let client = ElectrumRuntimeClient::new(
			url,
			runtime.handle().clone(),
			Arc::new(Config::default()),
			logger,
			1,
			true,
		)
		.unwrap();
		let tx = Transaction {
			version: bitcoin::transaction::Version::TWO,
			lock_time: bitcoin::absolute::LockTime::ZERO,
			input: vec![],
			output: vec![],
		};
		assert_eq!(
			runtime.block_on(client.broadcast_with_timeout(tx, Duration::from_millis(100))),
			BroadcastResponse::Unknown
		);
		assert!(finished_receiver.try_recv().is_err());
		release_sender.send(()).unwrap();
		finished_receiver.recv_timeout(Duration::from_secs(2)).unwrap();
		server.join().unwrap();
	}

	/// Answers broadcasts with the transaction's txid and every other call with an empty result.
	/// While `hang_up` is set, it reports each request's method on `received` and answers none,
	/// sends stray replies so another caller can queue a request between the waiting reader's
	/// reads, and closes the connection once a balance request arrives.
	struct FakeElectrumServer {
		url: String,
		hang_up: Arc<AtomicBool>,
		received: mpsc::Receiver<String>,
		broadcasts: Arc<AtomicUsize>,
		connections: Arc<AtomicUsize>,
	}

	impl FakeElectrumServer {
		fn start() -> Self {
			Self::start_on(TcpListener::bind("127.0.0.1:0").unwrap())
		}

		fn start_on(listener: TcpListener) -> Self {
			let url = format!("tcp://{}", listener.local_addr().unwrap());
			let hang_up = Arc::new(AtomicBool::new(false));
			let broadcasts = Arc::new(AtomicUsize::new(0));
			let connections = Arc::new(AtomicUsize::new(0));
			let (sender, received) = mpsc::channel();
			let (server_hang_up, server_broadcasts, server_connections) =
				(Arc::clone(&hang_up), Arc::clone(&broadcasts), Arc::clone(&connections));
			thread::spawn(move || {
				for stream in listener.incoming() {
					let Ok(stream) = stream else { return };
					server_connections.fetch_add(1, Ordering::SeqCst);
					let (hang_up, broadcasts, sender) = (
						Arc::clone(&server_hang_up),
						Arc::clone(&server_broadcasts),
						sender.clone(),
					);
					thread::spawn(move || Self::serve(stream, hang_up, sender, broadcasts));
				}
			});
			Self { url, hang_up, received, broadcasts, connections }
		}

		fn serve(
			stream: std::net::TcpStream, hang_up: Arc<AtomicBool>, received: mpsc::Sender<String>,
			broadcasts: Arc<AtomicUsize>,
		) {
			let mut writer = stream.try_clone().unwrap();
			let mut reader = BufReader::new(stream.try_clone().unwrap());
			let ticking = Arc::new(AtomicBool::new(false));
			loop {
				let mut line = String::new();
				if reader.read_line(&mut line).unwrap_or(0) == 0 {
					return;
				}
				let request: serde_json::Value = serde_json::from_str(&line).unwrap();
				if hang_up.load(Ordering::SeqCst) {
					let method = request["method"].as_str().unwrap_or_default().to_owned();
					let _ = received.send(method.clone());
					if method == "blockchain.scripthash.get_balance" {
						ticking.store(false, Ordering::SeqCst);
						thread::sleep(Duration::from_millis(50));
						// End of stream first, then a reset for the requests left unread.
						let _ = stream.shutdown(std::net::Shutdown::Write);
						thread::sleep(Duration::from_millis(200));
						let _ = received.send("closed".to_owned());
						return;
					}
					if !ticking.swap(true, Ordering::SeqCst) {
						// Replies nobody waits for wake the reader again and again, so another
						// caller gets a turn to write its request onto the shared stream.
						let (mut writer, ticking) =
							(stream.try_clone().unwrap(), Arc::clone(&ticking));
						thread::spawn(move || {
							let stray = serde_json::json!({ "jsonrpc": "2.0", "id": 999_999, "result": null });
							while ticking.load(Ordering::SeqCst)
								&& writeln!(writer, "{}", stray).is_ok()
							{
								thread::sleep(Duration::from_millis(10));
							}
						});
					}
					continue;
				}
				let result = match request["method"].as_str() {
					Some("blockchain.transaction.broadcast") => {
						let bytes = <Vec<u8> as bitcoin::hex::FromHex>::from_hex(
							request["params"][0].as_str().unwrap(),
						)
						.unwrap();
						let tx: Transaction = bitcoin::consensus::deserialize(&bytes).unwrap();
						broadcasts.fetch_add(1, Ordering::SeqCst);
						serde_json::json!(tx.compute_txid().to_string())
					},
					Some("blockchain.estimatefee") => serde_json::json!(0.00001),
					Some("blockchain.scripthash.get_balance") => {
						serde_json::json!({ "confirmed": 0, "unconfirmed": 0 })
					},
					_ => serde_json::Value::Null,
				};
				let response =
					serde_json::json!({ "jsonrpc": "2.0", "id": request["id"], "result": result });
				if writeln!(writer, "{}", response).is_err() {
					return;
				}
			}
		}
	}

	fn spendable_test_tx() -> Transaction {
		Transaction {
			version: bitcoin::transaction::Version::TWO,
			lock_time: bitcoin::absolute::LockTime::ZERO,
			input: vec![bitcoin::TxIn {
				previous_output: bitcoin::OutPoint::new(Txid::from_byte_array([7; 32]), 0),
				..Default::default()
			}],
			output: vec![bitcoin::TxOut {
				value: bitcoin::Amount::from_sat(2_000),
				script_pubkey: ScriptBuf::new(),
			}],
		}
	}

	fn test_runtime_client(
		server: &FakeElectrumServer, runtime: &Runtime, logger: Arc<Logger>,
	) -> ElectrumRuntimeClient {
		ElectrumRuntimeClient::new(
			server.url.clone(),
			runtime.handle().clone(),
			Arc::new(Config::default()),
			logger,
			2,
			true,
		)
		.unwrap()
	}

	/// Two calls share the connection when the server drops it, as wallet sync and fee updates do
	/// when the app returns from the background. One reads the end of stream; the other, still
	/// waiting for its response, is never woken and never returns. Both go straight to
	/// electrum-client, so nothing rebuilds the stale connection before the next call.
	fn drop_connection_with_queued_call(server: &FakeElectrumServer, stale: &MainElectrumClient) {
		let next_event = || server.received.recv_timeout(Duration::from_secs(10)).unwrap();
		server.hang_up.store(true, Ordering::SeqCst);
		let stale_electrum = Arc::clone(&stale.electrum_client);
		let fee_update = thread::spawn(move || stale_electrum.batch_estimate_fee(1..=10));
		assert_eq!(next_event(), "blockchain.estimatefee");
		let stale_electrum = Arc::clone(&stale.electrum_client);
		let balance = thread::spawn(move || stale_electrum.script_get_balance(&ScriptBuf::new()));
		while next_event() != "closed" {}
		thread::sleep(Duration::from_millis(100));
		// Whichever call became the waiter is stuck for good, and holds the stale client.
		assert!(
			!(fee_update.is_finished() && balance.is_finished()),
			"one queued call must still be waiting"
		);
		server.hang_up.store(false, Ordering::SeqCst);
	}

	#[test]
	fn electrum_broadcast_succeeds_after_the_server_dropped_a_connection_with_queued_calls() {
		let server = FakeElectrumServer::start();
		let logger = Arc::new(Logger::new_log_facade());
		let runtime = Runtime::new(Arc::clone(&logger)).unwrap();
		let client = test_runtime_client(&server, &runtime, logger);
		let tx = spendable_test_tx();
		assert_eq!(runtime.block_on(client.broadcast(tx.clone())), BroadcastResponse::Accepted);
		let stale = client.main_client();
		drop_connection_with_queued_call(&server, &stale);

		// The broadcast fails on the stale connection, reconnects and succeeds on the retry.
		let before = server.broadcasts.load(Ordering::SeqCst);
		assert!(Arc::ptr_eq(&client.main_client(), &stale));
		assert_eq!(runtime.block_on(client.broadcast(tx)), BroadcastResponse::Accepted);
		assert!(!Arc::ptr_eq(&client.main_client(), &stale));
		assert_eq!(server.broadcasts.load(Ordering::SeqCst), before + 1);
	}

	#[test]
	fn electrum_calls_keep_their_deadline_while_a_reconnect_stalls() {
		let server = FakeElectrumServer::start();
		let logger = Arc::new(Logger::new_log_facade());
		let runtime = Runtime::new(Arc::clone(&logger)).unwrap();
		// A socket timeout well above the test's waits: the call left waiting on the dropped
		// connection must not time out and return while the test runs under load.
		let mut client = ElectrumRuntimeClient::new(
			server.url.clone(),
			runtime.handle().clone(),
			Arc::new(Config::default()),
			logger,
			5,
			true,
		)
		.unwrap();
		client.connect_main = Arc::new(|| {
			thread::sleep(Duration::from_secs(5));
			Err(ElectrumError::Message("stalled".to_owned()))
		});
		let stale = client.main_client();
		drop_connection_with_queued_call(&server, &stale);

		// A fee update returns its failure without waiting for the reconnect it starts.
		let started = Instant::now();
		assert!(runtime.block_on(client.get_fee_rate_cache_update()).is_err());
		assert!(started.elapsed() < Duration::from_secs(4), "took {:?}", started.elapsed());

		// The broadcast does not wait out the stalled reconnect.
		let started = Instant::now();
		let response = runtime
			.block_on(client.broadcast_with_timeout(spendable_test_tx(), Duration::from_secs(1)));
		assert_eq!(response, BroadcastResponse::Unknown);
		assert!(started.elapsed() < Duration::from_secs(4), "took {:?}", started.elapsed());
		assert!(Arc::ptr_eq(&client.main_client(), &stale));
	}

	fn io_error(kind: std::io::ErrorKind) -> ElectrumError {
		ElectrumError::IOError(std::io::Error::new(kind, "test"))
	}

	// Runs `connect_with_retries` over `outcomes`, one per attempt. Returns the result, the number
	// of attempts made and the time taken.
	fn retry_connect(
		attempts: u32, backoff: Duration, total_timeout: Duration,
		outcomes: Vec<Result<u8, ElectrumError>>,
	) -> (Result<u8, ConnectFailure<ElectrumError>>, usize, Duration) {
		let logger = Logger::new_log_facade();
		let outcomes = Mutex::new(outcomes.into_iter());
		let made = Arc::new(AtomicUsize::new(0));
		let counted = Arc::clone(&made);
		let started = Instant::now();
		let res = connect_with_retries(
			"test server",
			&ConnectPolicy {
				attempts,
				backoff,
				total_timeout,
				threads: test_connect_threads(),
				native_work: Arc::default(),
			},
			&logger,
			electrum_connect_retryable,
			Arc::new(move || {
				counted.fetch_add(1, Ordering::SeqCst);
				outcomes.lock().unwrap().next().expect("no attempt past the scripted outcomes")
			}),
		);
		(res, made.load(Ordering::SeqCst), started.elapsed())
	}

	const AMPLE: Duration = Duration::from_secs(30);

	// A count of its own for each test, so that attempts a test leaves under way never count
	// against another's.
	fn test_connect_threads() -> Arc<ConnectThreads> {
		Arc::new(ConnectThreads::new(ELECTRUM_CONNECT_THREADS_PER_SERVER))
	}

	#[test]
	fn initial_connect_is_retried_after_a_failed_attempt() {
		let backoff = Duration::from_millis(20);
		let refused = || Err(io_error(std::io::ErrorKind::ConnectionRefused));

		// The first attempt needs no retry and no wait.
		let (res, made, _) = retry_connect(3, backoff, AMPLE, vec![Ok(1)]);
		assert_eq!((res.unwrap(), made), (1, 1));

		// Two failures, then a connection: waits the backoff, then twice the backoff.
		let (res, made, elapsed) =
			retry_connect(3, backoff, AMPLE, vec![refused(), refused(), Ok(7)]);
		assert_eq!((res.unwrap(), made), (7, 3));
		assert!(elapsed >= backoff * 3, "waited only {:?}", elapsed);
	}

	#[test]
	fn initial_connect_gives_up_after_its_attempts() {
		let refused = || Err(io_error(std::io::ErrorKind::ConnectionRefused));
		let outcomes = vec![refused(), refused(), refused(), Ok(1)];
		let (res, made, _) = retry_connect(3, Duration::from_millis(1), AMPLE, outcomes);
		assert!(matches!(res, Err(ConnectFailure::Failed(ElectrumError::IOError(_)))));
		assert_eq!(made, 3);

		// A single attempt means no retry at all.
		let (res, made, _) =
			retry_connect(1, Duration::from_millis(1), AMPLE, vec![refused(), Ok(1)]);
		assert!(res.is_err());
		assert_eq!(made, 1);
	}

	#[test]
	fn initial_connect_is_not_retried_for_a_setup_error() {
		let outcomes = vec![Err(ElectrumError::MissingDomain), Ok(1)];
		let (res, made, _) = retry_connect(3, Duration::from_millis(1), AMPLE, outcomes);
		assert!(matches!(res, Err(ConnectFailure::Failed(ElectrumError::MissingDomain))));
		assert_eq!(made, 1);

		assert!(electrum_connect_retryable(&io_error(std::io::ErrorKind::TimedOut)));
		assert!(electrum_connect_retryable(&ElectrumError::AllAttemptsErrored(vec![
			ElectrumError::MissingDomain,
			io_error(std::io::ErrorKind::ConnectionRefused),
		])));
		assert!(!electrum_connect_retryable(&ElectrumError::AllAttemptsErrored(vec![
			ElectrumError::MissingDomain
		])));
	}

	// Runs `connect_with_retries` with three attempts over `connect`, which gets the number of the
	// attempt it runs as. Returns the result, the attempts made and the time taken.
	fn connect_numbered(
		total_timeout: Duration, threads: Arc<ConnectThreads>,
		connect: impl Fn(usize) -> Result<u8, ElectrumError> + Send + Sync + 'static,
	) -> (Result<u8, ConnectFailure<ElectrumError>>, usize, Duration) {
		let logger = Logger::new_log_facade();
		let made = Arc::new(AtomicUsize::new(0));
		let counted = Arc::clone(&made);
		let started = Instant::now();
		let policy = ConnectPolicy {
			attempts: 3,
			backoff: Duration::from_millis(10),
			total_timeout,
			native_work: Arc::default(),
			threads,
		};
		let res = connect_with_retries(
			"test server",
			&policy,
			&logger,
			electrum_connect_retryable,
			Arc::new(move || connect(counted.fetch_add(1, Ordering::SeqCst) + 1)),
		);
		(res, made.load(Ordering::SeqCst), started.elapsed())
	}

	#[test]
	fn shutdown_waits_for_a_connect_attempt_past_its_deadline() {
		let policy = ConnectPolicy {
			attempts: 1,
			backoff: Duration::ZERO,
			total_timeout: Duration::from_millis(20),
			native_work: Arc::default(),
			threads: test_connect_threads(),
		};
		let (release, held) = mpsc::channel();
		let held = Mutex::new(held);
		let result = connect_with_retries(
			"test server",
			&policy,
			&Logger::new_log_facade(),
			electrum_connect_retryable,
			Arc::new(move || {
				held.lock().unwrap().recv_timeout(AMPLE).unwrap();
				Ok(())
			}),
		);
		assert!(matches!(result, Err(ConnectFailure::DeadlineExceeded)));
		policy.native_work.close();
		assert_eq!(policy.native_work.wait(Duration::ZERO), Err(ShutdownError::TimedOut));
		release.send(()).unwrap();
		assert_eq!(policy.native_work.wait(AMPLE), Ok(()));
	}

	#[test]
	fn initial_connect_attempts_share_one_deadline() {
		let total_timeout = Duration::from_millis(300);

		// Attempts that outlast the deadline are not waited for: after the first stalls, one more
		// is made alongside it, and no third.
		let (res, made, elapsed) = connect_numbered(total_timeout, test_connect_threads(), |_| {
			thread::sleep(Duration::from_secs(3));
			Err(io_error(std::io::ErrorKind::TimedOut))
		});
		assert!(matches!(res, Err(ConnectFailure::DeadlineExceeded)));
		assert!(elapsed >= total_timeout);
		assert!(elapsed < Duration::from_secs(2), "took {:?}", elapsed);
		assert_eq!(made, 2);

		// A retry whose backoff would end past the deadline is not made: the error is returned.
		let refused = || Err(io_error(std::io::ErrorKind::ConnectionRefused));
		let started = Instant::now();
		let (res, made, _) =
			retry_connect(3, Duration::from_secs(5), total_timeout, vec![refused(), Ok(1)]);
		assert!(matches!(res, Err(ConnectFailure::Failed(ElectrumError::IOError(_)))));
		assert_eq!(made, 1);
		assert!(started.elapsed() < Duration::from_secs(2));
	}

	#[test]
	fn stalled_initial_connect_is_hedged_with_a_second_attempt() {
		// The first attempt neither connects nor fails; the one started alongside it connects.
		let total_timeout = Duration::from_secs(3);
		let (res, made, elapsed) =
			connect_numbered(total_timeout, test_connect_threads(), |attempt| {
				if attempt == 1 {
					thread::sleep(Duration::from_secs(4));
					return Err(io_error(std::io::ErrorKind::TimedOut));
				}
				Ok(9)
			});
		assert_eq!((res.unwrap(), made), (9, 2));
		// Started a third of the way to the deadline, and done well before it.
		assert!(elapsed >= total_timeout / 3, "took {:?}", elapsed);
		assert!(elapsed < total_timeout - Duration::from_millis(500), "took {:?}", elapsed);

		// A first attempt that connects late still wins over a hedge that fails.
		let (res, made, _) =
			connect_numbered(Duration::from_secs(3), test_connect_threads(), |attempt| {
				if attempt == 1 {
					thread::sleep(Duration::from_millis(1500));
					return Ok(4);
				}
				Err(io_error(std::io::ErrorKind::ConnectionRefused))
			});
		assert_eq!((res.unwrap(), made), (4, 2));
	}

	#[test]
	fn panicked_initial_connect_is_reported_as_such() {
		let started = Instant::now();
		let (res, made, _) = connect_numbered(AMPLE, test_connect_threads(), |_| {
			panic!("connect panicked");
		});
		assert!(matches!(res, Err(ConnectFailure::Panicked)));
		assert_eq!(made, 1);
		assert!(started.elapsed() < Duration::from_secs(5));
	}

	#[test]
	fn connect_threads_are_counted_per_server() {
		let (stalled_url, healthy_url) = ("ssl://stalled.test:50002", "ssl://healthy.test:50002");
		let stalled = connect_threads_for(stalled_url);
		assert!(Arc::ptr_eq(&stalled, &connect_threads_for(stalled_url)));
		let healthy = connect_threads_for(healthy_url);
		assert!(!Arc::ptr_eq(&stalled, &healthy));

		// One server at its cap refuses further attempts to itself, and none to the other.
		let stalled_guards: Vec<_> = (0..ELECTRUM_CONNECT_THREADS_PER_SERVER)
			.map(|_| stalled.try_begin().expect("below the cap"))
			.collect();
		assert!(stalled.try_begin().is_none());
		assert!(connect_threads_for(stalled_url).try_begin().is_none());
		assert!(connect_threads_for(healthy_url).try_begin().is_some());

		let policy = ConnectPolicy::for_start(healthy_url, Duration::from_secs(10));
		assert!(Arc::ptr_eq(&policy.threads, &healthy));
		assert_eq!(policy.total_timeout, Duration::from_secs(13));

		drop(stalled_guards);
		assert!(stalled.try_begin().is_some());
	}

	#[test]
	fn connection_reported_by_the_deadline_is_kept() {
		let (sender, receiver) = channel::<ConnectAttempt<u8, ElectrumError>>();
		let past = Instant::now() - Duration::from_secs(1);

		// Nothing reported: the deadline has passed.
		assert!(matches!(next_connect_report(&receiver, past), Err(RecvTimeoutError::Timeout)));

		// An attempt that connected just in time is taken, also when looked at after the deadline.
		sender.send(ConnectAttempt::Done(Ok(5))).unwrap();
		let report = next_connect_report(&receiver, past);
		assert!(matches!(report, Ok(ConnectAttempt::Done(Ok(5)))));
	}

	#[test]
	fn connect_threads_left_under_way_are_capped() {
		let threads = Arc::new(ConnectThreads::new(2));
		let (release, released) = mpsc::channel::<()>();
		let released = Arc::new(Mutex::new(released));
		let stall = move |_| {
			let _ = released.lock().unwrap().recv_timeout(Duration::from_secs(20));
			Err(io_error(std::io::ErrorKind::TimedOut))
		};

		// A server that never answers leaves both of a call's attempts under way.
		let (res, made, _) =
			connect_numbered(Duration::from_millis(300), Arc::clone(&threads), stall);
		assert!(matches!(res, Err(ConnectFailure::DeadlineExceeded)));
		assert_eq!((made, threads.running.load(Ordering::SeqCst)), (2, 2));

		// At the cap, the next call fails at once instead of adding threads.
		let started = Instant::now();
		let (res, made, _) = connect_numbered(AMPLE, Arc::clone(&threads), |_| Ok(1));
		assert!(matches!(res, Err(ConnectFailure::TooManyPending)));
		assert_eq!(made, 0);
		assert!(started.elapsed() < Duration::from_secs(1));

		// Once the stalled attempts end, connecting works again.
		drop(release);
		let deadline = Instant::now() + Duration::from_secs(10);
		while threads.running.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
			thread::sleep(Duration::from_millis(10));
		}
		let (res, _, _) = connect_numbered(AMPLE, Arc::clone(&threads), |_| Ok(1));
		assert_eq!(res.unwrap(), 1);
	}

	// A client whose connections are refused `refusals` times each before they reach `server`.
	fn client_after_refusals(
		server: &FakeElectrumServer, runtime: &Runtime, refusals: usize, connect_tx_sync_now: bool,
	) -> Result<ElectrumRuntimeClient, Error> {
		let electrum_config = ElectrumConfigBuilder::new().retry(0).timeout(Some(2)).build();
		let refuse_first = move || {
			let left = AtomicUsize::new(refusals);
			move || {
				let refuse =
					left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
				match refuse {
					Ok(_) => Err(io_error(std::io::ErrorKind::ConnectionRefused)),
					Err(_) => Ok(()),
				}
			}
		};
		let (main_gate, tx_sync_gate) = (refuse_first(), refuse_first());
		let (main_url, main_config) = (server.url.clone(), electrum_config.clone());
		let (tx_sync_url, tx_sync_config) = (server.url.clone(), electrum_config);
		ElectrumRuntimeClient::with_connectors(
			Arc::new(move || {
				main_gate()?;
				MainElectrumClient::connect(&main_url, &main_config)
			}),
			Arc::new(move || {
				tx_sync_gate()?;
				ElectrumClient::from_config(&tx_sync_url, tx_sync_config.clone())
			}),
			ConnectPolicy {
				attempts: ELECTRUM_START_CONNECT_ATTEMPTS,
				backoff: ELECTRUM_START_CONNECT_BACKOFF,
				total_timeout: Duration::from_secs(10),
				threads: test_connect_threads(),
				native_work: Arc::default(),
			},
			runtime.handle().clone(),
			Arc::new(Config::default()),
			Arc::new(Logger::new_log_facade()),
			connect_tx_sync_now,
		)
	}

	#[test]
	fn start_connects_to_a_server_that_only_answers_a_later_attempt() {
		let server = FakeElectrumServer::start();
		let runtime = Runtime::new(Arc::new(Logger::new_log_facade())).unwrap();

		// Both connections are refused once, then made.
		let started = Instant::now();
		let client = client_after_refusals(&server, &runtime, 1, true).unwrap();
		assert!(started.elapsed() >= ELECTRUM_START_CONNECT_BACKOFF * 2);
		assert!(client.tx_sync.connected().is_some());
		wait_for_connections(&server, 2);
	}

	#[test]
	fn start_fails_once_every_attempt_was_refused() {
		let server = FakeElectrumServer::start();
		let runtime = Runtime::new(Arc::new(Logger::new_log_facade())).unwrap();
		let attempts = ELECTRUM_START_CONNECT_ATTEMPTS as usize;

		let started = Instant::now();
		let client = client_after_refusals(&server, &runtime, attempts, true);
		assert!(matches!(client, Err(Error::ConnectionFailed)));
		// Both backoffs were waited: one before the second attempt, twice that before the third.
		assert!(started.elapsed() >= ELECTRUM_START_CONNECT_BACKOFF * 3);
		wait_for_connections(&server, 0);
	}

	fn lazy_runtime_client(
		server: &FakeElectrumServer, runtime: &Runtime,
	) -> ElectrumRuntimeClient {
		ElectrumRuntimeClient::new(
			server.url.clone(),
			runtime.handle().clone(),
			Arc::new(Config::default()),
			Arc::new(Logger::new_log_facade()),
			2,
			false,
		)
		.unwrap()
	}

	// The server counts a connection when it accepts it, shortly after the client's connect returns.
	fn wait_for_connections(server: &FakeElectrumServer, expected: usize) {
		let deadline = Instant::now() + Duration::from_secs(5);
		while server.connections.load(Ordering::SeqCst) < expected && Instant::now() < deadline {
			thread::sleep(Duration::from_millis(10));
		}
		thread::sleep(Duration::from_millis(50));
		assert_eq!(server.connections.load(Ordering::SeqCst), expected);
	}

	#[test]
	fn idle_start_leaves_the_tx_sync_connection_to_the_first_lightning_sync() {
		let server = FakeElectrumServer::start();
		let logger = Arc::new(Logger::new_log_facade());
		let runtime = Runtime::new(Arc::clone(&logger)).unwrap();

		// A node with something to watch connects both in `start`, as before.
		let eager = test_runtime_client(&server, &runtime, logger);
		assert!(eager.tx_sync.connected().is_some());
		wait_for_connections(&server, 2);
		drop(eager);

		let client = lazy_runtime_client(&server, &runtime);
		assert!(client.tx_sync.connected().is_none());
		wait_for_connections(&server, 3);

		// The first Lightning sync connects, later ones reuse the connection.
		let first = runtime.block_on(client.connect_tx_sync()).unwrap();
		wait_for_connections(&server, 4);
		let second = runtime.block_on(client.connect_tx_sync()).unwrap();
		assert!(Arc::ptr_eq(&first, &second));
		assert!(Arc::ptr_eq(&first, &client.tx_sync.connected().unwrap()));
		wait_for_connections(&server, 4);
	}

	#[test]
	fn failed_lazy_tx_sync_connect_fails_the_sync_and_is_retried_by_the_next() {
		let server = FakeElectrumServer::start();
		let logger = Arc::new(Logger::new_log_facade());
		let runtime = Runtime::new(Arc::clone(&logger)).unwrap();
		let mut client = lazy_runtime_client(&server, &runtime);

		// The server is unreachable when the first Lightning sync runs.
		let refused: Box<dyn Fn() -> Result<TxSyncClient, Error> + Send + Sync> =
			Box::new(|| Err(Error::ConnectionFailed));
		let reachable =
			std::mem::replace(&mut Arc::get_mut(&mut client.tx_sync).unwrap().connect, refused);
		let sync = runtime.block_on(client.sync_confirmables(Vec::new()));
		assert!(matches!(sync, Err(Error::TxSyncFailed)));
		assert!(client.tx_sync.connected().is_none());

		// Reachable again: the next sync connects.
		Arc::get_mut(&mut client.tx_sync).unwrap().connect = reachable;
		assert!(runtime.block_on(client.connect_tx_sync()).is_ok());
		assert!(client.tx_sync.connected().is_some());
	}

	#[derive(Default)]
	struct RecordingFilter {
		txs: Mutex<Vec<(Txid, ScriptBuf)>>,
		outputs: Mutex<Vec<WatchedOutput>>,
	}

	impl Filter for RecordingFilter {
		fn register_tx(&self, txid: &Txid, script_pubkey: &Script) {
			self.txs.lock().unwrap().push((*txid, script_pubkey.to_owned()));
		}

		fn register_output(&self, output: WatchedOutput) {
			self.outputs.lock().unwrap().push(output);
		}
	}

	fn watched_output(byte: u8) -> WatchedOutput {
		WatchedOutput {
			block_hash: None,
			outpoint: lightning::chain::transaction::OutPoint {
				txid: Txid::from_byte_array([byte; 32]),
				index: 0,
			},
			script_pubkey: ScriptBuf::from_bytes(vec![byte]),
		}
	}

	#[test]
	fn lazy_tx_sync_hands_earlier_registrations_to_the_connected_client() {
		let connects = Arc::new(AtomicUsize::new(0));
		let counted = Arc::clone(&connects);
		let tx_sync = LazyTxSync::new(Box::new(move || {
			counted.fetch_add(1, Ordering::SeqCst);
			Ok(RecordingFilter::default())
		}));
		let (txid_a, txid_b) = (Txid::from_byte_array([1; 32]), Txid::from_byte_array([2; 32]));
		let script = ScriptBuf::from_bytes(vec![0x51]);

		// Registered before the connection exists: nothing connects, nothing is lost.
		tx_sync.register_tx(&txid_a, &script);
		tx_sync.register_output(watched_output(3));
		assert!(tx_sync.connected().is_none());
		assert_eq!(connects.load(Ordering::SeqCst), 0);

		let client = tx_sync.get_or_connect().unwrap().unwrap();
		assert_eq!(*client.txs.lock().unwrap(), vec![(txid_a, script.clone())]);
		assert!(*client.outputs.lock().unwrap() == vec![watched_output(3)]);

		// Registered afterwards: goes straight to the client, which is connected only once.
		tx_sync.register_tx(&txid_b, &script);
		tx_sync.register_output(watched_output(4));
		let again = tx_sync.get_or_connect().unwrap().unwrap();
		assert!(Arc::ptr_eq(&client, &again));
		assert_eq!(connects.load(Ordering::SeqCst), 1);
		assert_eq!(client.txs.lock().unwrap().len(), 2);
		assert!(*client.outputs.lock().unwrap() == vec![watched_output(3), watched_output(4)]);
	}

	#[test]
	fn lazy_tx_sync_keeps_registrations_when_a_connect_fails() {
		let fail = Arc::new(AtomicBool::new(true));
		let failing = Arc::clone(&fail);
		let tx_sync = LazyTxSync::new(Box::new(move || {
			if failing.load(Ordering::SeqCst) {
				Err(Error::ConnectionFailed)
			} else {
				Ok(RecordingFilter::default())
			}
		}));
		tx_sync.register_output(watched_output(5));

		assert!(matches!(tx_sync.get_or_connect(), Err(Error::ConnectionFailed)));
		assert!(tx_sync.connected().is_none());
		tx_sync.register_output(watched_output(6));

		fail.store(false, Ordering::SeqCst);
		let client = tx_sync.get_or_connect().unwrap().unwrap();
		assert!(*client.outputs.lock().unwrap() == vec![watched_output(5), watched_output(6)]);
	}

	#[test]
	fn lazy_tx_sync_callers_do_not_wait_behind_a_connect_under_way() {
		let connects = Arc::new(AtomicUsize::new(0));
		let counted = Arc::clone(&connects);
		let (connecting_sender, connecting) = mpsc::channel();
		let (release, released) = mpsc::channel::<()>();
		let released = Mutex::new(released);
		let tx_sync = Arc::new(LazyTxSync::new(Box::new(move || {
			counted.fetch_add(1, Ordering::SeqCst);
			connecting_sender.send(()).unwrap();
			released.lock().unwrap().recv().unwrap();
			Ok(RecordingFilter::default())
		})));

		// The first caller connects, and hangs in it.
		let first = {
			let tx_sync = Arc::clone(&tx_sync);
			thread::spawn(move || tx_sync.get_or_connect().unwrap())
		};
		connecting.recv_timeout(Duration::from_secs(5)).unwrap();

		// Callers meanwhile return at once with nothing, and start no connect of their own.
		for _ in 0..3 {
			let started = Instant::now();
			assert!(tx_sync.get_or_connect().unwrap().is_none());
			assert!(started.elapsed() < Duration::from_secs(1));
		}
		assert_eq!(connects.load(Ordering::SeqCst), 1);

		release.send(()).unwrap();
		let client = first.join().unwrap().unwrap();
		let again = tx_sync.get_or_connect().unwrap().unwrap();
		assert!(Arc::ptr_eq(&client, &again));
		assert_eq!(connects.load(Ordering::SeqCst), 1);
	}

	fn unconnected_registrations(
		client: &ElectrumRuntimeClient,
	) -> (HashSet<(Txid, ScriptBuf)>, HashSet<WatchedOutput>) {
		match &*client.tx_sync.state.lock().unwrap() {
			TxSyncState::Unconnected { registered_txs, registered_outputs } => (
				registered_txs.iter().cloned().collect(),
				registered_outputs.iter().cloned().collect(),
			),
			TxSyncState::Connected(_) => panic!("expected an unconnected tx-sync client"),
		}
	}

	#[test]
	fn every_start_hands_all_filter_registrations_to_its_client() {
		let server = FakeElectrumServer::start();
		let logger = Arc::new(Logger::new_log_facade());
		let runtime = Runtime::new(Arc::clone(&logger)).unwrap();
		let start = |status: &mut ElectrumRuntimeStatus| {
			status.install(Arc::new(lazy_runtime_client(&server, &runtime)))
		};
		let script = ScriptBuf::from_bytes(vec![0x51]);
		let (txid_a, txid_b) = (Txid::from_byte_array([1; 32]), Txid::from_byte_array([2; 32]));
		let mut status = ElectrumRuntimeStatus::new();

		// Registered while the node is built, before any start.
		status.register_tx(&txid_a, &script);
		status.register_output(watched_output(3));
		start(&mut status);
		let expected_txs = HashSet::from([(txid_a, script.clone())]);
		let expected_outputs = HashSet::from([watched_output(3)]);
		let first = status.client().unwrap();
		assert!(unconnected_registrations(&first) == (expected_txs, expected_outputs));

		// Registered while running, twice over: the second one changes nothing.
		status.register_tx(&txid_b, &script);
		status.register_tx(&txid_b, &script);
		status.register_output(watched_output(4));

		// A stop, or a start that failed and was rolled back, then another start: its client
		// watches everything again, not only what gets registered from then on.
		assert!(Arc::ptr_eq(&status.stop().unwrap(), &first));
		assert!(status.client().is_none());
		status.register_output(watched_output(5));
		start(&mut status);
		let second = status.client().unwrap();
		assert!(!Arc::ptr_eq(&first, &second));
		let expected_txs = HashSet::from([(txid_a, script.clone()), (txid_b, script)]);
		let expected_outputs =
			HashSet::from([watched_output(3), watched_output(4), watched_output(5)]);
		assert!(unconnected_registrations(&second) == (expected_txs, expected_outputs));
	}

	#[test]
	fn failed_start_leaves_the_chain_source_startable() {
		let server = FakeElectrumServer::start();
		let runtime = Runtime::new(Arc::new(Logger::new_log_facade())).unwrap();
		let mut status = ElectrumRuntimeStatus::new();
		status.register_output(watched_output(3));

		// A start whose connection fails installs nothing and loses no registration.
		let attempts = ELECTRUM_START_CONNECT_ATTEMPTS as usize;
		assert!(client_after_refusals(&server, &runtime, attempts, false).is_err());
		assert!(status.client().is_none());

		status.install(Arc::new(client_after_refusals(&server, &runtime, 0, false).unwrap()));
		let (_, outputs) = unconnected_registrations(&status.client().unwrap());
		assert!(outputs == HashSet::from([watched_output(3)]));
	}

	// Like the TLS handshake of an `ssl://` server, which electrum-client only makes on the first
	// call: the first connection fails on its first request, later ones are served.
	fn start_server_failing_the_first_connection() -> (String, Arc<AtomicUsize>) {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let url = format!("tcp://{}", listener.local_addr().unwrap());
		let connections = Arc::new(AtomicUsize::new(0));
		let counted = Arc::clone(&connections);
		thread::spawn(move || {
			for stream in listener.incoming() {
				let Ok(stream) = stream else { return };
				let first = counted.fetch_add(1, Ordering::SeqCst) == 0;
				thread::spawn(move || {
					let mut writer = stream.try_clone().unwrap();
					let mut reader = BufReader::new(stream);
					let mut line = String::new();
					while reader.read_line(&mut line).unwrap_or(0) > 0 {
						if first {
							return;
						}
						let request: serde_json::Value = serde_json::from_str(&line).unwrap();
						line.clear();
						let response = serde_json::json!({ "jsonrpc": "2.0", "id": request["id"], "result": 0.00001 });
						if writeln!(writer, "{}", response).is_err() {
							return;
						}
					}
				});
			}
		});
		(url, connections)
	}

	#[test]
	fn first_fee_update_survives_a_connection_that_fails_on_its_first_call() {
		let (url, connections) = start_server_failing_the_first_connection();
		let logger = Arc::new(Logger::new_log_facade());
		let runtime = Runtime::new(Arc::clone(&logger)).unwrap();
		// An idle node's start: one connection, then the fee update as its first call.
		let client = ElectrumRuntimeClient::new(
			url,
			runtime.handle().clone(),
			Arc::new(Config::default()),
			logger,
			2,
			false,
		)
		.unwrap();

		// electrum-client reconnects and repeats the call, within the fee update's deadline.
		let fee_rates = runtime.block_on(client.get_fee_rate_cache_update()).unwrap();
		assert!(!fee_rates.is_empty());
		assert_eq!(connections.load(Ordering::SeqCst), 2);
	}

	#[test]
	fn additional_wallets_get_their_own_connection_opened_once() {
		let server = FakeElectrumServer::start();
		let logger = Arc::new(Logger::new_log_facade());
		let runtime = Runtime::new(Arc::clone(&logger)).unwrap();
		let client = test_runtime_client(&server, &runtime, logger);

		let additional = runtime.block_on(client.additional_connection()).unwrap();
		assert!(!Arc::ptr_eq(&additional.read().unwrap(), &client.main_client()));
		let again = runtime.block_on(client.additional_connection()).unwrap();
		assert!(Arc::ptr_eq(&additional, &again));
	}

	const ANSWER_PINGS: u8 = 0;
	const DROP_PINGS: u8 = 1;
	const IGNORE_PINGS: u8 = 2;

	// Answers every request, but drops the connection on a ping or leaves it unanswered as
	// `ping_mode` says.
	fn start_ping_server(ping_mode: Arc<AtomicU8>) -> String {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let url = format!("tcp://{}", listener.local_addr().unwrap());
		thread::spawn(move || {
			for stream in listener.incoming() {
				let Ok(stream) = stream else { return };
				let ping_mode = Arc::clone(&ping_mode);
				thread::spawn(move || {
					let mut writer = stream.try_clone().unwrap();
					let mut reader = BufReader::new(stream);
					let mut line = String::new();
					while reader.read_line(&mut line).unwrap_or(0) > 0 {
						let request: serde_json::Value = serde_json::from_str(&line).unwrap();
						line.clear();
						if request["method"] == "server.ping" {
							match ping_mode.load(Ordering::SeqCst) {
								DROP_PINGS => return,
								IGNORE_PINGS => continue,
								_ => {},
							}
						}
						let response = serde_json::json!({ "jsonrpc": "2.0", "id": request["id"], "result": null });
						if writeln!(writer, "{}", response).is_err() {
							return;
						}
					}
				});
			}
		});
		url
	}

	fn ping_server_client(url: String, runtime: &Runtime) -> ElectrumRuntimeClient {
		let logger = Arc::new(Logger::new_log_facade());
		ElectrumRuntimeClient::new(
			url,
			runtime.handle().clone(),
			Arc::new(Config::default()),
			logger,
			2,
			true,
		)
		.unwrap()
	}

	#[test]
	fn additional_connection_reconnects_after_a_failed_ping() {
		let ping_mode = Arc::new(AtomicU8::new(ANSWER_PINGS));
		let runtime = Runtime::new(Arc::new(Logger::new_log_facade())).unwrap();
		let client = ping_server_client(start_ping_server(Arc::clone(&ping_mode)), &runtime);
		let connection = runtime.block_on(client.additional_connection()).unwrap();

		// A dropped connection, then a hung one whose ping times out: both get replaced,
		// electrum-client's own retries failing too.
		for failure in [DROP_PINGS, IGNORE_PINGS] {
			let before = Arc::clone(&connection.read().unwrap());
			ping_mode.store(failure, Ordering::SeqCst);
			let again = runtime.block_on(client.additional_connection()).unwrap();
			ping_mode.store(ANSWER_PINGS, Ordering::SeqCst);

			assert!(Arc::ptr_eq(&connection, &again));
			let replaced = Arc::clone(&again.read().unwrap());
			assert!(!Arc::ptr_eq(&before, &replaced));
			assert!(replaced.electrum_client.ping().is_ok());
		}
	}

	#[test]
	fn timed_out_connection_is_replaced_before_the_next_wallet() {
		let ping_mode = Arc::new(AtomicU8::new(ANSWER_PINGS));
		let runtime = Runtime::new(Arc::new(Logger::new_log_facade())).unwrap();
		let mut client = ping_server_client(start_ping_server(Arc::clone(&ping_mode)), &runtime);
		let connection = runtime.block_on(client.additional_connection()).unwrap();

		let used = Arc::clone(&connection.read().unwrap());
		assert!(runtime.block_on(client.replace_connection(&connection, &used)));
		let replaced = Arc::clone(&connection.read().unwrap());
		assert!(!Arc::ptr_eq(&used, &replaced));
		// Already replaced by another caller: nothing more to do.
		assert!(runtime.block_on(client.replace_connection(&connection, &used)));
		assert!(Arc::ptr_eq(&replaced, &connection.read().unwrap()));

		client.connect_main =
			Arc::new(|| Err(ElectrumError::IOError(std::io::ErrorKind::ConnectionRefused.into())));
		assert!(!runtime.block_on(client.replace_connection(&connection, &replaced)));
	}

	// Drives the additional wallets' loop with fake syncs: `outcomes` gives each wallet's result,
	// `replaced` what replacing the connection returns. A timed-out sync also moves the connection
	// to another client, as a background reconnect would. Returns the results and the calls in
	// order.
	fn run_additional_wallets(
		outcomes: Vec<(u32, Result<(), Error>)>, replaced: bool,
	) -> (Vec<(u32, Result<(), Error>)>, Vec<String>) {
		let calls = Arc::new(Mutex::new(Vec::new()));
		let client = Arc::new(Mutex::new(1u32));
		let (sync_calls, replace_calls, current, swapped) =
			(Arc::clone(&calls), Arc::clone(&calls), Arc::clone(&client), Arc::clone(&client));
		let outcomes: HashMap<u32, Result<(), Error>> = outcomes.into_iter().collect();
		let mut wallets: Vec<u32> = outcomes.keys().copied().collect();
		wallets.sort();
		let results = tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(
			sync_additional_wallets_in_turn(
				wallets.into_iter().map(|w| (w, ())),
				move || Arc::new(*current.lock().unwrap()),
				move |wallet, (), client_used: Arc<u32>| {
					sync_calls.lock().unwrap().push(format!("sync {} on {}", wallet, client_used));
					let result = outcomes[&wallet];
					if result == Err(Error::WalletOperationTimeout) {
						*swapped.lock().unwrap() += 1;
					}
					async move { result }
				},
				move |client_used: Arc<u32>| {
					replace_calls.lock().unwrap().push(format!("replace {}", client_used));
					if replaced {
						*client.lock().unwrap() += 1;
					}
					async move { replaced }
				},
			),
		);
		let calls = calls.lock().unwrap().clone();
		(results, calls)
	}

	#[test]
	fn timed_out_wallet_gets_its_connection_replaced_before_the_next_wallet() {
		let (results, calls) = run_additional_wallets(
			vec![(1, Err(Error::WalletOperationTimeout)), (2, Ok(()))],
			true,
		);
		// The client the timed-out call used is replaced, not the one the connection moved to.
		assert_eq!(calls, ["sync 1 on 1", "replace 1", "sync 2 on 3"]);
		assert_eq!(results, [(1, Err(Error::WalletOperationTimeout)), (2, Ok(()))]);
	}

	#[test]
	fn remaining_wallets_fail_unsynced_when_the_connection_cannot_be_replaced() {
		let (results, calls) = run_additional_wallets(
			vec![(1, Err(Error::WalletOperationTimeout)), (2, Ok(())), (3, Ok(()))],
			false,
		);
		assert_eq!(calls, ["sync 1 on 1", "replace 1"]);
		assert_eq!(
			results,
			[
				(1, Err(Error::WalletOperationTimeout)),
				(2, Err(Error::ConnectionFailed)),
				(3, Err(Error::ConnectionFailed)),
			]
		);
	}

	#[test]
	fn only_a_timeout_replaces_the_additional_connection() {
		let (results, calls) =
			run_additional_wallets(vec![(1, Err(Error::WalletOperationFailed)), (2, Ok(()))], true);
		assert_eq!(calls, ["sync 1 on 1", "sync 2 on 1"]);
		assert_eq!(results, [(1, Err(Error::WalletOperationFailed)), (2, Ok(()))]);
	}

	#[test]
	fn additional_pass_fails_when_its_connection_cannot_be_replaced() {
		let ping_mode = Arc::new(AtomicU8::new(ANSWER_PINGS));
		let runtime = Runtime::new(Arc::new(Logger::new_log_facade())).unwrap();
		let mut client = ping_server_client(start_ping_server(Arc::clone(&ping_mode)), &runtime);
		runtime.block_on(client.additional_connection()).unwrap();

		ping_mode.store(DROP_PINGS, Ordering::SeqCst);
		client.connect_main =
			Arc::new(|| Err(ElectrumError::IOError(std::io::ErrorKind::ConnectionRefused.into())));
		assert_eq!(
			runtime.block_on(client.additional_connection()).err(),
			Some(Error::ConnectionFailed)
		);
	}

	#[test]
	fn electrum_connection_counts_as_broken_only_after_it_was_closed_or_reset() {
		let pipe = || ElectrumError::IOError(std::io::ErrorKind::BrokenPipe.into());
		let reset =
			|| ElectrumError::SharedIOError(Arc::new(std::io::ErrorKind::ConnectionReset.into()));
		let eof =
			|| ElectrumError::JSON(serde_json::from_str::<serde_json::Value>("").unwrap_err());
		let timed_out =
			|| ElectrumError::SharedIOError(Arc::new(std::io::ErrorKind::WouldBlock.into()));
		assert!(electrum_connection_broken(&pipe()));
		assert!(electrum_connection_broken(&reset()));
		assert!(electrum_connection_broken(&eof()));
		assert!(electrum_connection_broken(&ElectrumError::AllAttemptsErrored(vec![
			timed_out(),
			pipe(),
		])));
		assert!(!electrum_connection_broken(&timed_out()));
		assert!(!electrum_connection_broken(&ElectrumError::AllAttemptsErrored(vec![timed_out()])));
		assert!(!electrum_connection_broken(&ElectrumError::Protocol(serde_json::json!("x"))));
	}

	const RUNTIME_SELF_DROP_CHILD_ENV: &str = "LDK_NODE_ELECTRUM_RUNTIME_SELF_DROP_CHILD";

	struct RecordingConfirm {
		calls: AtomicUsize,
		relevant_txid: Txid,
	}

	impl RecordingConfirm {
		fn new(relevant_txid: Txid) -> Self {
			Self { calls: AtomicUsize::new(0), relevant_txid }
		}
	}

	impl Confirm for RecordingConfirm {
		fn transactions_confirmed(
			&self, _header: &bitcoin::block::Header,
			_txdata: &lightning::chain::transaction::TransactionData<'_>, _height: u32,
		) {
			self.calls.fetch_add(1, Ordering::AcqRel);
		}

		fn transaction_unconfirmed(&self, _txid: &Txid) {
			self.calls.fetch_add(1, Ordering::AcqRel);
		}

		fn best_block_updated(&self, _header: &bitcoin::block::Header, _height: u32) {
			self.calls.fetch_add(1, Ordering::AcqRel);
		}

		fn get_relevant_txids(&self) -> Vec<(Txid, u32, Option<bitcoin::BlockHash>)> {
			vec![(self.relevant_txid, 0, None)]
		}
	}

	struct BlockingConfirm {
		calls: AtomicUsize,
		started: Mutex<Option<mpsc::SyncSender<()>>>,
		release: Mutex<mpsc::Receiver<()>>,
	}

	impl Confirm for BlockingConfirm {
		fn transactions_confirmed(
			&self, _header: &bitcoin::block::Header,
			_txdata: &lightning::chain::transaction::TransactionData<'_>, _height: u32,
		) {
		}

		fn transaction_unconfirmed(&self, _txid: &Txid) {}

		fn best_block_updated(&self, _header: &bitcoin::block::Header, _height: u32) {
			self.calls.fetch_add(1, Ordering::AcqRel);
			if let Some(started) = self.started.lock().unwrap().take() {
				started.send(()).unwrap();
			}
			self.release.lock().unwrap().recv().unwrap();
		}

		fn get_relevant_txids(&self) -> Vec<(Txid, u32, Option<bitcoin::BlockHash>)> {
			Vec::new()
		}
	}

	struct PanickingConfirm;

	impl Confirm for PanickingConfirm {
		fn transactions_confirmed(
			&self, _header: &bitcoin::block::Header,
			_txdata: &lightning::chain::transaction::TransactionData<'_>, _height: u32,
		) {
		}

		fn transaction_unconfirmed(&self, _txid: &Txid) {}

		fn best_block_updated(&self, _header: &bitcoin::block::Header, _height: u32) {
			panic!("confirm callback");
		}

		fn get_relevant_txids(&self) -> Vec<(Txid, u32, Option<bitcoin::BlockHash>)> {
			Vec::new()
		}
	}

	#[test]
	fn inflight_electrum_worker_does_not_own_runtime_lifecycle() {
		if std::env::var_os(RUNTIME_SELF_DROP_CHILD_ENV).is_some() {
			run_inflight_electrum_worker_drop();
			return;
		}

		let status = Command::new(std::env::current_exe().unwrap())
			.args([
				"--exact",
				"chain::electrum::tests::inflight_electrum_worker_does_not_own_runtime_lifecycle",
				"--nocapture",
			])
			.env(RUNTIME_SELF_DROP_CHILD_ENV, "1")
			.status()
			.unwrap();

		assert!(status.success(), "in-flight Electrum worker aborted during runtime teardown");
	}

	fn run_inflight_electrum_worker_drop() {
		std::panic::set_hook(Box::new(|panic_info| {
			eprintln!("{panic_info}");
			std::process::exit(101);
		}));

		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let server_url = format!("tcp://{}", listener.local_addr().unwrap());
		let (release_server_tx, release_server_rx) = sync_channel(0);
		let server_thread = thread::spawn(move || {
			let connections = [listener.accept().unwrap().0, listener.accept().unwrap().0];
			let _ = release_server_rx.recv();
			drop(connections);
		});

		let logger = Arc::new(Logger::new_log_facade());
		let runtime = Runtime::new(Arc::clone(&logger)).unwrap();
		let client = Arc::new(
			ElectrumRuntimeClient::new(
				server_url,
				runtime.handle().clone(),
				Arc::new(Config::default()),
				logger,
				1,
				true,
			)
			.unwrap(),
		);
		let (worker_started_tx, worker_started_rx) = sync_channel(0);
		let (release_worker_tx, release_worker_rx) = tokio::sync::oneshot::channel();

		runtime.spawn_background_task(async move {
			worker_started_tx.send(()).unwrap();
			let _ = release_worker_rx.await;
			drop(client);
		});
		worker_started_rx.recv_timeout(Duration::from_secs(1)).unwrap();

		let release_thread = thread::spawn(move || {
			thread::sleep(Duration::from_millis(100));
			let _ = release_worker_tx.send(());
		});

		// A runtime handle lets this drop cancel the in-flight worker from the caller thread. An
		// Arc<Runtime> stored by the Electrum client would instead defer the last runtime drop to
		// the worker itself and abort the subprocess.
		drop(runtime);
		release_thread.join().unwrap();
		let _ = release_server_tx.send(());
		server_thread.join().unwrap();
		thread::sleep(Duration::from_millis(500));
	}

	#[test]
	fn strict_drain_retains_blocking_callback_after_outer_waiter_is_cancelled() {
		let server = FakeElectrumServer::start();
		let logger = Arc::new(Logger::new_log_facade());
		let runtime = Runtime::new(logger.clone()).unwrap();
		let client = test_runtime_client(&server, &runtime, logger);
		let (started, observed) = sync_channel(1);
		let (release, held) = sync_channel(1);
		let blocking = Arc::new(BlockingConfirm {
			calls: AtomicUsize::new(0),
			started: Mutex::new(Some(started)),
			release: Mutex::new(held),
		});
		let delegate: Arc<dyn Confirm + Sync + Send> = blocking.clone();
		let confirm = ShutdownAwareConfirm::new(
			Arc::downgrade(&client.confirm_gate),
			vec![Arc::downgrade(&delegate)],
		);
		let task = client.spawn_blocking(move || {
			confirm.best_block_updated(&genesis_block(Network::Regtest).header, 0);
		});
		observed.recv_timeout(Duration::from_secs(2)).unwrap();
		// Dropping/aborting the async waiter cannot stop this already-running blocking callback.
		let outer = runtime.handle().spawn(async move {
			task.await.unwrap();
		});
		outer.abort();
		assert!(runtime.block_on(outer).unwrap_err().is_cancelled());
		client.begin_shutdown();
		client.native_work.close();
		assert_eq!(
			client.native_work.wait(Duration::from_millis(20)),
			Err(crate::ShutdownError::TimedOut)
		);
		release.send(()).unwrap();
		assert_eq!(client.native_work.wait(Duration::from_secs(2)), Ok(()));
		assert_eq!(blocking.calls.load(Ordering::Acquire), 1);
		assert!(client.native_work.admit().is_err());
	}

	#[test]
	fn confirm_callbacks_are_ignored_after_shutdown() {
		let block = genesis_block(Network::Regtest);
		let txid = block.txdata[0].compute_txid();
		let delegate = Arc::new(RecordingConfirm::new(txid));
		let delegate_dyn: Arc<dyn Confirm + Sync + Send> = delegate.clone();
		let gate = Arc::new(ConfirmGate::new());
		let confirm =
			ShutdownAwareConfirm::new(Arc::downgrade(&gate), vec![Arc::downgrade(&delegate_dyn)]);

		confirm.best_block_updated(&block.header, 0);
		assert_eq!(delegate.calls.load(Ordering::Acquire), 1);
		assert_eq!(confirm.get_relevant_txids(), vec![(txid, 0, None)]);

		gate.deactivate();
		confirm.transactions_confirmed(&block.header, &[], 0);
		confirm.transaction_unconfirmed(&txid);
		confirm.best_block_updated(&block.header, 0);
		assert_eq!(delegate.calls.load(Ordering::Acquire), 1);
		assert!(confirm.get_relevant_txids().is_empty());
	}

	#[test]
	fn deactivate_does_not_wait_for_in_flight_confirm() {
		let block = genesis_block(Network::Regtest);
		let txid = block.txdata[0].compute_txid();
		let (started_sender, started_receiver) = mpsc::sync_channel(1);
		let (release_sender, release_receiver) = mpsc::sync_channel(1);
		let blocking = Arc::new(BlockingConfirm {
			calls: AtomicUsize::new(0),
			started: Mutex::new(Some(started_sender)),
			release: Mutex::new(release_receiver),
		});
		let trailing = Arc::new(RecordingConfirm::new(txid));
		let blocking_dyn: Arc<dyn Confirm + Sync + Send> = blocking.clone();
		let trailing_dyn: Arc<dyn Confirm + Sync + Send> = trailing.clone();
		let gate = Arc::new(ConfirmGate::new());
		let confirm = Arc::new(ShutdownAwareConfirm::new(
			Arc::downgrade(&gate),
			vec![Arc::downgrade(&blocking_dyn), Arc::downgrade(&trailing_dyn)],
		));

		let callback = {
			let confirm = Arc::clone(&confirm);
			thread::spawn(move || confirm.best_block_updated(&block.header, 0))
		};
		started_receiver.recv().unwrap();

		let start = Instant::now();
		gate.deactivate();
		assert!(start.elapsed() < Duration::from_millis(50));

		release_sender.send(()).unwrap();
		callback.join().unwrap();

		assert_eq!(blocking.calls.load(Ordering::Acquire), 1);
		assert_eq!(trailing.calls.load(Ordering::Acquire), 1);
		confirm.best_block_updated(&block.header, 0);
		assert_eq!(blocking.calls.load(Ordering::Acquire), 1);
		assert_eq!(trailing.calls.load(Ordering::Acquire), 1);
	}

	#[test]
	fn confirm_callback_panic_does_not_poison_shutdown() {
		let block = genesis_block(Network::Regtest);
		let panicking: Arc<dyn Confirm + Sync + Send> = Arc::new(PanickingConfirm);
		let gate = Arc::new(ConfirmGate::new());
		let confirm =
			ShutdownAwareConfirm::new(Arc::downgrade(&gate), vec![Arc::downgrade(&panicking)]);

		let panicked = catch_unwind(AssertUnwindSafe(|| {
			confirm.best_block_updated(&block.header, 0);
		}));
		assert!(panicked.is_err());

		gate.deactivate();
		assert!(!gate.is_active());
		confirm.best_block_updated(&block.header, 0);
	}

	#[test]
	fn additional_full_scan_settings_do_not_change_primary_defaults() {
		let default_config = ElectrumSyncConfig::default();
		let config = ElectrumSyncConfig {
			additional_wallet_full_scan_batch_size: 100,
			additional_wallet_full_scan_stop_gap: 1_000,
			..Default::default()
		};

		assert_eq!(
			PRIMARY_WALLET_FULL_SCAN_SETTINGS,
			FullScanSettings { stop_gap: 20, batch_size: 5 }
		);
		assert_eq!(
			additional_wallet_full_scan_settings(&default_config),
			PRIMARY_WALLET_FULL_SCAN_SETTINGS
		);
		assert_eq!(
			additional_wallet_full_scan_settings(&config),
			FullScanSettings { stop_gap: 1_000, batch_size: 100 }
		);
	}

	#[test]
	fn electrum_connection_timeout_is_always_finite_and_bounded() {
		let logger = Logger::new_log_facade();

		assert_eq!(
			effective_connection_timeout_secs(0, &logger),
			DEFAULT_ELECTRUM_CONNECTION_TIMEOUT_SECS as u8
		);
		assert_eq!(effective_connection_timeout_secs(1, &logger), 1);
		assert_eq!(effective_connection_timeout_secs(300, &logger), u8::MAX);
	}

	#[test]
	fn additional_full_scan_settings_are_never_zero() {
		let config = ElectrumSyncConfig {
			additional_wallet_full_scan_batch_size: 0,
			additional_wallet_full_scan_stop_gap: 0,
			..Default::default()
		};

		assert_eq!(
			additional_wallet_full_scan_settings(&config),
			FullScanSettings { stop_gap: 1, batch_size: 1 }
		);
	}

	#[test]
	fn additional_full_scan_timeout_scales_with_request_batches() {
		assert_eq!(
			additional_wallet_full_scan_timeout(
				FullScanSettings { stop_gap: 20, batch_size: 5 },
				2,
			),
			Duration::from_secs(28)
		);
		assert_eq!(
			additional_wallet_full_scan_timeout(
				FullScanSettings { stop_gap: 1_000, batch_size: 100 },
				2,
			),
			Duration::from_secs(40)
		);
	}

	#[test]
	fn derived_incremental_sync_uses_the_configured_batch_size() {
		let settings = FullScanSettings { stop_gap: 1_000, batch_size: 100 };

		assert_eq!(additional_wallet_incremental_batch_size(0, settings), 5);
		assert_eq!(additional_wallet_incremental_batch_size(1, settings), 100);
	}

	#[test]
	fn additional_wallets_get_their_own_deadline() {
		let settings = FullScanSettings { stop_gap: 20, batch_size: 5 };
		let account = |account_index| crate::config::OnchainWalletAccount {
			address_type: crate::config::AddressType::NativeSegwit,
			account_index,
		};
		let incremental =
			|| super::super::WalletSyncRequest::Incremental(BdkSyncRequest::builder().build());
		let full_scan = super::super::WalletSyncRequest::FullScan(
			BdkFullScanRequest::builder()
				.spks_for_keychain(BdkKeyChainKind::External, Vec::new())
				.spks_for_keychain(BdkKeyChainKind::Internal, Vec::new())
				.build(),
		);
		let base = Duration::from_secs(BDK_WALLET_SYNC_TIMEOUT_SECS);

		assert_eq!(additional_wallet_sync_timeout(account(0), &incremental(), settings), base);
		assert_eq!(additional_wallet_sync_timeout(account(1), &incremental(), settings), base);
		assert_eq!(
			additional_wallet_sync_timeout(account(1), &full_scan, settings),
			Duration::from_secs(28)
		);
	}

	#[test]
	fn derived_incremental_timeout_scales_with_request_batches() {
		let settings = FullScanSettings { stop_gap: 1_000, batch_size: 100 };
		let progress = BdkSyncProgress {
			spks_consumed: 0,
			spks_remaining: 2_000,
			txids_consumed: 0,
			txids_remaining: 0,
			outpoints_consumed: 0,
			outpoints_remaining: 0,
		};

		assert_eq!(
			derived_wallet_incremental_sync_timeout(progress, settings.batch_size),
			Duration::from_secs(40)
		);
	}
}
