// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

mod bitcoind;
mod electrum;
mod esplora;

use std::collections::{HashMap, VecDeque};
use std::ops::Deref;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bdk_chain::spk_client::{FullScanRequest, SyncRequest};
use bdk_wallet::event::WalletEvent as BdkWalletEvent;
use bdk_wallet::{KeychainKind, Update as BdkUpdate};
use bitcoin::{Script, Transaction, Txid};
use lightning::chain::{BestBlock, Filter};
use lightning::log_warn;
use lightning_block_sync::gossip::UtxoSource;

use crate::chain::bitcoind::BitcoindChainSource;
use crate::chain::electrum::ElectrumChainSource;
use crate::chain::esplora::EsploraChainSource;
use crate::config::{
	AddressTypeRuntimeConfig, BackgroundSyncConfig, BitcoindRestClientConfig, Config,
	ElectrumSyncConfig, EsploraSyncConfig, OnchainWalletAccount,
	RESOLVED_CHANNEL_MONITOR_ARCHIVAL_INTERVAL, WALLET_SYNC_INTERVAL_MINIMUM_SECS,
};
use crate::event::{Event, EventQueue, SyncType, TransactionDetails};
use crate::fee_estimator::OnchainFeeEstimator;
use crate::io::utils::write_node_metrics;
use crate::logger::{log_debug, log_error, log_info, log_trace, LdkLogger, Logger};
use crate::types::{Broadcaster, ChainMonitor, ChannelManager, DynStore, Sweeper, Wallet};
use crate::{check_and_emit_balance_update, Error, NodeMetrics};

pub(super) enum WalletSyncRequest {
	FullScan(FullScanRequest<KeychainKind>),
	Incremental(SyncRequest<(KeychainKind, u32)>),
}

/// Which on-chain wallets a sync pass covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnchainSyncScope {
	/// The primary account-`0` wallet.
	Primary,
	/// Monitored account-`0` address types and derived accounts. They sync apart from the primary
	/// wallet, on their own interval, so their sync never delays or times out the primary's.
	Additional,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum OnchainTxEventKind {
	Received,
	// Per block, so a confirmation in another block after a reorg is reported again.
	Confirmed(bitcoin::BlockHash),
	Reorged,
	Replaced,
}

const MAX_EMITTED_TX_EVENTS: usize = 1000;

// A transaction paying both the primary and an additional wallet shows up in both passes, so
// wallet events are deduplicated across passes, not per pass. An event is emitted again when its
// amount changed, e.g. once the wallet that funded a send syncs the coin it spent. Bounded: the
// oldest go first.
#[derive(Default)]
struct EmittedTxEvents {
	seen: HashMap<(Txid, OnchainTxEventKind), i64>,
	order: VecDeque<(Txid, OnchainTxEventKind)>,
}

impl EmittedTxEvents {
	// Returns `false` if the event was already emitted with this amount.
	fn insert(&mut self, txid: Txid, kind: OnchainTxEventKind, amount_sats: i64) -> bool {
		if let Some(emitted_amount) = self.seen.insert((txid, kind), amount_sats) {
			return emitted_amount != amount_sats;
		}
		self.order.push_back((txid, kind));
		if self.order.len() > MAX_EMITTED_TX_EVENTS {
			if let Some(oldest) = self.order.pop_front() {
				self.seen.remove(&oldest);
			}
		}
		true
	}

	// Lets the transaction's events matching `kind` be emitted again, e.g. a confirmation after
	// a reorg.
	fn remove(&mut self, txid: Txid, kind: impl Fn(&OnchainTxEventKind) -> bool) {
		self.seen.retain(|(t, k), _| *t != txid || !kind(k));
		self.order.retain(|(t, k)| *t != txid || !kind(k));
	}
}

// Event emission state shared by the primary and additional passes.
#[derive(Default)]
struct SyncEventsState {
	emitted_tx_events: EmittedTxEvents,
	// The additional wallets the last additional pass synced.
	additional_pass_synced: Vec<OnchainWalletAccount>,
}

// Fails a pass's waiters when the pass is dropped before it finishes (e.g. cancelled while the
// node stops), so the next pass starts instead of waiting on a result that never comes.
pub(super) struct WalletSyncGuard<'a> {
	status: &'a Mutex<WalletSyncStatus>,
	finished: bool,
}

impl<'a> WalletSyncGuard<'a> {
	pub(super) fn new(status: &'a Mutex<WalletSyncStatus>) -> Self {
		Self { status, finished: false }
	}

	pub(super) fn finish(mut self, result: Result<(), Error>) {
		self.finished = true;
		self.status.lock().unwrap().propagate_result_to_subscribers(result);
	}
}

impl Drop for WalletSyncGuard<'_> {
	fn drop(&mut self) {
		if !self.finished {
			self.status
				.lock()
				.unwrap()
				.propagate_result_to_subscribers(Err(Error::WalletOperationFailed));
		}
	}
}

pub(crate) enum WalletSyncStatus {
	Completed,
	InProgress { subscribers: tokio::sync::broadcast::Sender<Result<(), Error>> },
}

impl WalletSyncStatus {
	fn register_or_subscribe_pending_sync(
		&mut self,
	) -> Option<tokio::sync::broadcast::Receiver<Result<(), Error>>> {
		match self {
			WalletSyncStatus::Completed => {
				// We're first to register for a sync.
				let (tx, _) = tokio::sync::broadcast::channel(1);
				*self = WalletSyncStatus::InProgress { subscribers: tx };
				None
			},
			WalletSyncStatus::InProgress { subscribers } => {
				// A sync is in-progress, we subscribe.
				let rx = subscribers.subscribe();
				Some(rx)
			},
		}
	}

	fn propagate_result_to_subscribers(&mut self, res: Result<(), Error>) {
		// Send the notification to any other tasks that might be waiting on it by now.
		{
			match self {
				WalletSyncStatus::Completed => {
					// No sync in-progress, do nothing.
					return;
				},
				WalletSyncStatus::InProgress { subscribers } => {
					// A sync is in-progress, we notify subscribers.
					if subscribers.receiver_count() > 0 {
						match subscribers.send(res) {
							Ok(_) => (),
							Err(e) => {
								debug_assert!(
									false,
									"Failed to send wallet sync result to subscribers: {:?}",
									e
								);
							},
						}
					}
					*self = WalletSyncStatus::Completed;
				},
			}
		}
	}
}

pub(crate) struct ChainSource {
	kind: ChainSourceKind,
	tx_broadcaster: Arc<Broadcaster>,
	logger: Arc<Logger>,
	onchain_wallet: Arc<Mutex<Option<Arc<Wallet>>>>,
	event_queue: Arc<Mutex<Option<Arc<EventQueue<Arc<Logger>>>>>>,
	sync_config_sender: Option<tokio::sync::watch::Sender<BackgroundSyncConfig>>,
	// Serializes the primary and additional passes' event emission, so `BalanceChanged` compares
	// against the balance the other pass last reported.
	sync_events: tokio::sync::Mutex<SyncEventsState>,
}

enum ChainSourceKind {
	Esplora(EsploraChainSource),
	Electrum(ElectrumChainSource),
	Bitcoind(BitcoindChainSource),
}

/// A single backend response. The caller attaches the locally computed txid.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BroadcastResponse {
	Accepted,
	Rejected(String),
	Unknown,
}

// Only Bitcoin Core's documented transaction refusal code with the observed non-final
// message is classified as a rejection. Other RPC/HTTP errors may hide prior delivery.
fn non_final_rejection(code: i64, message: &str) -> bool {
	code == -26 && message.trim() == "non-final"
}

// Check for evicted transactions by comparing unconfirmed txids before and after sync.
// Returns a list of txids that were unconfirmed before but are no longer unconfirmed
// and are not confirmed in the wallet.
fn check_evicted_transactions(
	prev_unconfirmed_txids: Vec<Txid>, wallet: &crate::wallet::Wallet, logger: &Logger,
) -> Vec<Txid> {
	let current_unconfirmed_txids: std::collections::HashSet<Txid> =
		wallet.get_unconfirmed_txids().into_iter().collect();
	let transaction_confirmations = wallet.transaction_confirmations();

	let mut evicted_txids = Vec::new();
	for txid in prev_unconfirmed_txids {
		// If transaction is still unconfirmed, skip it
		if current_unconfirmed_txids.contains(&txid) {
			continue;
		}

		// Check if transaction is confirmed in wallet
		// If it's confirmed, it wasn't evicted - it was included in a block
		if transaction_confirmations.contains_key(&txid) {
			continue;
		}

		// Transaction is not unconfirmed and not confirmed in wallet
		// This means it was evicted from the mempool
		// (We don't need to check via chain source since the wallet state after sync
		//  should be up-to-date - if it were confirmed, it would be in the wallet)
		log_info!(logger, "Transaction {} was evicted from the mempool", txid);
		evicted_txids.push(txid);
	}

	evicted_txids
}

// Emit events for transactions a sync found evicted from the mempool.
async fn emit_evicted_transactions<L2: Deref>(
	evicted_txids: Vec<Txid>, event_queue: &EventQueue<L2>, logger: &Logger,
	emitted_tx_events: &mut EmittedTxEvents,
) where
	L2::Target: LdkLogger,
{
	for txid in evicted_txids {
		// A rebroadcast of an evicted transaction is reported as received again.
		emitted_tx_events.remove(txid, |kind| *kind == OnchainTxEventKind::Received);
		if let Err(e) = event_queue.add_event(Event::OnchainTransactionEvicted { txid }).await {
			log_error!(logger, "Failed to push evicted transaction event to queue: {}", e);
		}
	}
}

// Get transaction details including inputs and outputs.
fn get_transaction_details(
	txid: &bitcoin::Txid, wallet: &crate::wallet::Wallet,
	_channel_manager: Option<&Arc<ChannelManager>>,
) -> Option<TransactionDetails> {
	// Get transaction details from wallet
	let (amount_sats, inputs, outputs) = wallet.get_tx_details(txid)?;

	Some(TransactionDetails { amount_sats, inputs, outputs })
}

pub(super) fn collect_additional_sync_requests(
	additional_accounts: &[OnchainWalletAccount], onchain_wallet: &Wallet,
	node_metrics: &Arc<RwLock<NodeMetrics>>, logger: &Arc<Logger>,
) -> Result<Vec<(OnchainWalletAccount, WalletSyncRequest)>, Error> {
	additional_accounts
		.iter()
		.copied()
		.filter_map(|wallet_account| {
			let do_incremental =
				should_use_incremental_sync(wallet_account, onchain_wallet, node_metrics);
			let request = if do_incremental {
				onchain_wallet
					.get_wallet_incremental_sync_request(wallet_account)
					.map(WalletSyncRequest::Incremental)
			} else {
				onchain_wallet
					.get_wallet_full_scan_request(wallet_account)
					.map(WalletSyncRequest::FullScan)
			};
			match request {
				Ok(request) => Some(Ok((wallet_account, request))),
				// Removed since the pass read its accounts: nothing to sync.
				Err(bdk_wallet_aggregate::Error::WalletNotFound) => None,
				Err(e) => {
					log_warn!(
						logger,
						"Failed to build sync request for {:?}: {}",
						wallet_account,
						e
					);
					Some(Err(Error::WalletOperationFailed))
				},
			}
		})
		.collect()
}

fn should_use_incremental_sync(
	wallet_account: OnchainWalletAccount, onchain_wallet: &Wallet,
	node_metrics: &Arc<RwLock<NodeMetrics>>,
) -> bool {
	if wallet_account.account_index == 0 {
		node_metrics.read().unwrap().get_wallet_sync_timestamp(wallet_account).is_some()
	} else {
		onchain_wallet.has_synced_derived_account(wallet_account)
	}
}

pub(super) struct AdditionalSyncOutcome {
	pub(super) events: Vec<BdkWalletEvent>,
	pub(super) any_applied: bool,
	pub(super) synced_accounts: Vec<OnchainWalletAccount>,
	pub(super) error: Option<Error>,
}

pub(super) struct WalletSyncOutcome {
	pub(super) events: Vec<BdkWalletEvent>,
	pub(super) evicted_txids: Vec<Txid>,
	pub(super) error: Option<Error>,
	// The additional wallets this pass synced.
	pub(super) synced_accounts: Vec<OnchainWalletAccount>,
	// An additional pass with no additional wallets to sync.
	pub(super) skipped: bool,
	// A call that waited on a pass already in flight: that pass reports the events.
	pub(super) waited: bool,
}

impl WalletSyncOutcome {
	pub(super) fn new(events: Vec<BdkWalletEvent>, error: Option<Error>) -> Self {
		Self {
			events,
			evicted_txids: Vec::new(),
			error,
			synced_accounts: Vec::new(),
			skipped: false,
			waited: false,
		}
	}

	pub(super) fn failed(error: Error) -> Self {
		Self::new(Vec::new(), Some(error))
	}

	pub(super) fn skipped() -> Self {
		Self { skipped: true, ..Self::new(Vec::new(), None) }
	}

	pub(super) fn waited() -> Self {
		Self { waited: true, ..Self::new(Vec::new(), None) }
	}

	pub(super) fn result(&self) -> Result<(), Error> {
		self.error.map_or(Ok(()), Err)
	}
}

pub(super) struct AppliedWalletSyncOutcome {
	pub(super) events: Vec<BdkWalletEvent>,
	pub(super) evicted_txids: Vec<Txid>,
	pub(super) any_applied: bool,
	pub(super) primary_applied: bool,
	pub(super) synced_accounts: Vec<OnchainWalletAccount>,
	pub(super) error: Option<Error>,
}

pub(super) fn apply_additional_sync_results(
	results: Vec<(OnchainWalletAccount, Result<BdkUpdate, Error>)>, onchain_wallet: &Wallet,
	node_metrics: &Arc<RwLock<NodeMetrics>>, logger: &Arc<Logger>,
) -> AdditionalSyncOutcome {
	let mut events = Vec::new();
	let mut any_applied = false;
	let mut synced_accounts = Vec::new();
	let mut error = None;
	for (wallet_account, result) in results {
		let update = match result {
			Ok(update) => update,
			Err(e) => {
				log_warn!(logger, "Failed to sync wallet {:?}: {}", wallet_account, e);
				error.get_or_insert(e);
				continue;
			},
		};

		match onchain_wallet.apply_update_for_wallet_account(wallet_account, update) {
			Ok(Some(wallet_events)) => {
				any_applied = true;
				synced_accounts.push(wallet_account);
				if let Some(ts) =
					SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
				{
					node_metrics.write().unwrap().set_wallet_sync_timestamp(wallet_account, ts);
				}
				if wallet_account.account_index != 0 {
					onchain_wallet.mark_derived_account_synced(wallet_account);
				}
				events.extend(wallet_events);
			},
			Ok(None) => {
				log_debug!(logger, "Ignoring sync result for unloaded wallet {:?}", wallet_account);
			},
			Err(e) => {
				log_warn!(logger, "Failed to apply update to wallet {:?}: {}", wallet_account, e);
				error.get_or_insert(e);
			},
		}
	}

	AdditionalSyncOutcome { events, any_applied, synced_accounts, error }
}

/// Applies a pass's results. `apply_lock` serializes passes that overlap (primary and additional),
/// so each reports only the evictions its own updates caused.
pub(super) fn apply_wallet_sync_results(
	primary_update: Option<BdkUpdate>, primary_error: Option<Error>, task_error: Option<Error>,
	additional_results: Vec<(OnchainWalletAccount, Result<BdkUpdate, Error>)>,
	onchain_wallet: &Wallet, node_metrics: &Arc<RwLock<NodeMetrics>>, logger: &Arc<Logger>,
	apply_lock: &Mutex<()>,
) -> AppliedWalletSyncOutcome {
	let _apply_guard = apply_lock.lock().unwrap();
	let prev_unconfirmed_txids = onchain_wallet.get_unconfirmed_txids();
	let mut events = Vec::new();
	let mut primary_applied = false;
	let mut error = primary_error;

	if let Some(update) = primary_update {
		match onchain_wallet.apply_update(update) {
			Ok(wallet_events) => {
				primary_applied = true;
				node_metrics.write().unwrap().latest_onchain_wallet_sync_timestamp =
					SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
				events.extend(wallet_events);
			},
			Err(e) => {
				log_warn!(logger, "Failed to apply primary wallet update: {}", e);
				error.get_or_insert(e);
			},
		}
	}

	error = error.or(task_error);
	let additional_outcome =
		apply_additional_sync_results(additional_results, onchain_wallet, node_metrics, logger);
	events.extend(additional_outcome.events);
	error = error.or(additional_outcome.error);
	let evicted_txids = check_evicted_transactions(prev_unconfirmed_txids, onchain_wallet, logger);

	AppliedWalletSyncOutcome {
		events,
		evicted_txids,
		any_applied: primary_applied || additional_outcome.any_applied,
		synced_accounts: additional_outcome.synced_accounts,
		primary_applied,
		error,
	}
}

#[cfg(test)]
mod sync_tests {
	use std::sync::Arc;

	use bdk_chain::{BlockId, CheckPoint};
	use bitcoin::blockdata::constants::genesis_block;
	use bitcoin::{hashes::Hash as _, Network};

	use super::*;
	use crate::builder::NodeBuilder;
	use crate::config::{AddressType, Config};
	use crate::io::test_utils::InMemoryStore;
	use crate::types::DynStore;

	#[test]
	fn successful_primary_update_is_applied_when_a_secondary_fetch_fails() {
		let mut config = Config::default();
		config.network = Network::Regtest;
		let mut builder = NodeBuilder::from_config(config);
		builder.set_chain_source_esplora("http://127.0.0.1:1".to_string(), None);
		builder.set_entropy_seed_bytes([42u8; 64]);
		builder.set_log_facade_logger();
		let store: Arc<DynStore> = Arc::new(InMemoryStore::new());
		let node = builder.build_with_store(store).unwrap();
		let secondary =
			OnchainWalletAccount { address_type: AddressType::NativeSegwit, account_index: 1 };
		let genesis = genesis_block(Network::Regtest);
		let next_block = BlockId { height: 1, hash: bitcoin::BlockHash::from_byte_array([1; 32]) };
		let checkpoint = CheckPoint::new(BlockId { height: 0, hash: genesis.block_hash() })
			.push(next_block)
			.unwrap();
		let primary_update = BdkUpdate { chain: Some(checkpoint), ..Default::default() };

		let outcome = apply_wallet_sync_results(
			Some(primary_update),
			None,
			None,
			vec![(secondary, Err(Error::WalletOperationTimeout))],
			&node.wallet,
			&node.node_metrics,
			&node.logger,
			&Mutex::new(()),
		);

		assert!(outcome.primary_applied);
		assert!(outcome.any_applied);
		assert!(matches!(outcome.events.as_slice(), [BdkWalletEvent::ChainTipChanged { .. }]));
		assert_eq!(outcome.error, Some(Error::WalletOperationTimeout));
		assert_eq!(node.wallet.current_best_block().height, 1);
		assert!(node.node_metrics.read().unwrap().latest_onchain_wallet_sync_timestamp.is_some());
	}

	#[test]
	fn dropped_sync_pass_fails_its_waiters() {
		let status = Mutex::new(WalletSyncStatus::Completed);
		assert!(status.lock().unwrap().register_or_subscribe_pending_sync().is_none());
		let guard = WalletSyncGuard::new(&status);
		let mut waiter = status.lock().unwrap().register_or_subscribe_pending_sync().unwrap();
		drop(guard);
		assert_eq!(waiter.try_recv().unwrap(), Err(Error::WalletOperationFailed));
		// The next pass starts instead of waiting.
		assert!(status.lock().unwrap().register_or_subscribe_pending_sync().is_none());
	}

	#[test]
	fn sync_completed_reports_the_synced_scope_tip() {
		let mut config = Config::default();
		config.network = Network::Regtest;
		let mut builder = NodeBuilder::from_config(config);
		builder.set_chain_source_esplora("http://127.0.0.1:1".to_string(), None);
		builder.set_entropy_seed_bytes([42u8; 64]);
		builder.set_log_facade_logger();
		let store: Arc<DynStore> = Arc::new(InMemoryStore::new());
		let node = builder.build_with_store(store).unwrap();
		let primary = node.wallet.primary_account();
		let derived =
			OnchainWalletAccount { address_type: AddressType::NativeSegwit, account_index: 1 };
		assert_eq!(node.wallet.tip_height_of(&[derived]), None);
		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub).unwrap();

		let genesis = node.wallet.current_best_block();
		let tip = CheckPoint::new(BlockId { height: genesis.height, hash: genesis.block_hash })
			.push(BlockId { height: 10, hash: bitcoin::BlockHash::from_byte_array([10; 32]) })
			.unwrap();
		node.wallet.apply_update(BdkUpdate { chain: Some(tip), ..Default::default() }).unwrap();

		// A wallet the pass did not sync, such as one registered mid-pass, does not lower it.
		assert_eq!(node.wallet.tip_height_of(&[primary]), Some(10));
		assert_eq!(node.wallet.tip_height_of(&[derived]), Some(genesis.height));
		assert_eq!(node.wallet.tip_height_of(&[primary, derived]), Some(genesis.height));
	}

	fn test_node() -> crate::Node {
		let mut config = Config::default();
		config.network = Network::Regtest;
		let mut builder = NodeBuilder::from_config(config);
		builder.set_chain_source_esplora("http://127.0.0.1:1".to_string(), None);
		builder.set_entropy_seed_bytes([42u8; 64]);
		builder.set_log_facade_logger();
		let store: Arc<DynStore> = Arc::new(InMemoryStore::new());
		builder.build_with_store(store).unwrap()
	}

	#[test]
	fn sync_requests_skip_wallets_removed_mid_pass() {
		let node = test_node();
		let account =
			OnchainWalletAccount { address_type: AddressType::NativeSegwit, account_index: 1 };
		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub).unwrap();
		node.remove_onchain_wallet_account(AddressType::NativeSegwit, 1).unwrap();

		let requests = collect_additional_sync_requests(
			&[account],
			&node.wallet,
			&node.node_metrics,
			&node.logger,
		)
		.unwrap();

		assert!(requests.is_empty());
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn pass_waiters_return_once_its_events_are_queued() {
		let node = test_node();
		let account =
			OnchainWalletAccount { address_type: AddressType::NativeSegwit, account_index: 1 };
		let report = |synced_accounts: Vec<OnchainWalletAccount>| {
			let status = Mutex::new(WalletSyncStatus::Completed);
			assert!(status.lock().unwrap().register_or_subscribe_pending_sync().is_none());
			let mut waiter = status.lock().unwrap().register_or_subscribe_pending_sync().unwrap();
			let outcome =
				WalletSyncOutcome { synced_accounts, ..WalletSyncOutcome::new(Vec::new(), None) };
			let (node, event_queue) = (&node, Arc::clone(&node.event_queue));
			async move {
				let pass = WalletSyncGuard::new(&status);
				let result = node
					.chain_source
					.report_pass(
						outcome,
						Some(pass),
						&node.wallet,
						Some(&event_queue),
						None,
						None,
						None,
						OnchainSyncScope::Additional,
					)
					.await;
				assert_eq!(result, Ok(()));
				assert_eq!(waiter.try_recv().unwrap(), Ok(()));
			}
		};

		// The waiter is told only after the pass queued its `SyncCompleted`.
		report(vec![account]).await;
		assert!(matches!(
			node.event_queue.next_event(),
			Some(Event::SyncCompleted { sync_type: SyncType::AdditionalOnchainWallets, .. })
		));
		node.event_queue.event_handled().await.unwrap();

		// A pass whose wallets were all removed reports no sync.
		report(Vec::new()).await;
		assert!(node.event_queue.next_event().is_none());

		// A call that joined that pass runs another for a wallet the pass did not sync.
		let other =
			OnchainWalletAccount { address_type: AddressType::NativeSegwit, account_index: 2 };
		report(vec![account]).await;
		assert!(node.chain_source.last_pass_synced(&[account]).await);
		assert!(!node.chain_source.last_pass_synced(&[account, other]).await);

		// A call that only joined a pass leaves the record of the pass that ran.
		let joined = node
			.chain_source
			.report_pass(
				WalletSyncOutcome::failed(Error::WalletOperationFailed),
				None,
				&node.wallet,
				Some(&node.event_queue),
				None,
				None,
				None,
				OnchainSyncScope::Additional,
			)
			.await;
		assert_eq!(joined, Err(Error::WalletOperationFailed));
		assert!(node.chain_source.last_pass_synced(&[account]).await);
	}

	#[test]
	fn tx_events_dedupe_across_passes_until_reorg() {
		let txid = Txid::all_zeros();
		let mut emitted = EmittedTxEvents::default();
		assert!(emitted.insert(txid, OnchainTxEventKind::Received, 5));
		assert!(!emitted.insert(txid, OnchainTxEventKind::Received, 5));
		let block = bitcoin::BlockHash::all_zeros();
		let confirmed = OnchainTxEventKind::Confirmed(block);
		assert!(emitted.insert(txid, confirmed, 5));
		assert!(!emitted.insert(txid, confirmed, 5));
		emitted.remove(txid, |kind| matches!(kind, OnchainTxEventKind::Confirmed(_)));
		assert!(emitted.insert(txid, confirmed, 5));
		// A confirmation in another block is reported without an unconfirmed event in between.
		let other_block = bitcoin::BlockHash::from_byte_array([1; 32]);
		assert!(emitted.insert(txid, OnchainTxEventKind::Confirmed(other_block), 5));
	}

	#[test]
	fn tx_event_is_emitted_again_when_its_amount_changes() {
		let txid = Txid::all_zeros();
		let confirmed = OnchainTxEventKind::Confirmed(bitcoin::BlockHash::all_zeros());
		let mut emitted = EmittedTxEvents::default();
		// Only the change was known when the primary pass emitted the send.
		assert!(emitted.insert(txid, confirmed, 69_867));
		// The funding wallet synced the spent coin, so the send is reported with its amount.
		assert!(emitted.insert(txid, confirmed, -30_133));
		assert!(!emitted.insert(txid, confirmed, -30_133));
	}

	#[test]
	fn wallet_sync_outcome_preserves_events_on_failure() {
		let block = bitcoin::BlockHash::all_zeros();
		let event = BdkWalletEvent::ChainTipChanged {
			old_tip: bdk_chain::BlockId { height: 0, hash: block },
			new_tip: bdk_chain::BlockId { height: 1, hash: block },
		};
		let outcome = WalletSyncOutcome::new(vec![event], Some(Error::WalletOperationTimeout));

		assert_eq!(outcome.events.len(), 1);
		assert_eq!(outcome.result(), Err(Error::WalletOperationTimeout));
	}

	#[test]
	fn late_sync_result_for_removed_account_is_ignored() {
		let mut config = Config::default();
		config.network = Network::Regtest;
		let mut builder = NodeBuilder::from_config(config);
		builder.set_chain_source_esplora("http://127.0.0.1:1".to_string(), None);
		builder.set_entropy_seed_bytes([42u8; 64]);
		builder.set_log_facade_logger();
		let store: Arc<DynStore> = Arc::new(InMemoryStore::new());
		let node = builder.build_with_store(store).unwrap();
		let account =
			OnchainWalletAccount { address_type: AddressType::NativeSegwit, account_index: 1 };
		let xpub = node
			.export_onchain_wallet_account_xpub(account.address_type, account.account_index)
			.unwrap();
		node.add_onchain_wallet_account(account.address_type, account.account_index, xpub).unwrap();
		node.remove_onchain_wallet_account(account.address_type, account.account_index).unwrap();

		let outcome = apply_additional_sync_results(
			vec![(account, Ok(BdkUpdate::default()))],
			&node.wallet,
			&node.node_metrics,
			&node.logger,
		);

		assert!(!outcome.any_applied);
		// So the pass reports no `AdditionalOnchainWallets` sync for it.
		assert!(outcome.synced_accounts.is_empty());
		assert!(outcome.events.is_empty());
		assert_eq!(outcome.error, None);
		assert_eq!(
			node.remove_onchain_wallet_account(account.address_type, account.account_index),
			Err(Error::OnchainWalletAccountNotRegistered)
		);
	}
}

async fn emit_onchain_sync_completed<L2: Deref>(
	wallet: &Wallet, event_queue: &EventQueue<L2>, sync_type: SyncType,
	synced_accounts: &[OnchainWalletAccount],
) -> Result<(), Error>
where
	L2::Target: LdkLogger,
{
	// The height of the wallets this pass synced, not of the others, which sync apart.
	let synced_block_height =
		wallet.tip_height_of(synced_accounts).unwrap_or_else(|| wallet.current_best_block().height);
	event_queue.add_event(Event::SyncCompleted { sync_type, synced_block_height }).await
}

// Process BDK wallet events and emit corresponding ldk-node events via the event queue.
// When a transaction touches multiple wallet accounts, each wallet emits its own
// BdkWalletEvent, so we deduplicate by txid and event type before forwarding to the event queue.
// Per event type, so that two wallets with different prior state can each contribute their event
// type for the same txid without suppressing the other.
async fn process_wallet_events<L2: Deref>(
	wallet_events: Vec<BdkWalletEvent>, wallet: &crate::wallet::Wallet,
	event_queue: &EventQueue<L2>, logger: &Arc<Logger>,
	channel_manager: Option<&Arc<ChannelManager>>, _chain_monitor: Option<&Arc<ChainMonitor>>,
	emitted_tx_events: &mut EmittedTxEvents,
) -> Result<(), Error>
where
	L2::Target: LdkLogger,
{
	let transaction_confirmations = wallet.transaction_confirmations();

	for wallet_event in wallet_events {
		match wallet_event {
			BdkWalletEvent::TxConfirmed { txid, .. } => {
				let Some(block_time) = transaction_confirmations.get(&txid).copied() else {
					log_trace!(
						logger,
						"Deferring confirmation event for {} until tracked wallets agree",
						txid
					);
					continue;
				};
				let details = get_transaction_details(&txid, wallet, channel_manager)
					.unwrap_or_else(|| {
						log_error!(logger, "Transaction {} not found in wallet", txid);
						TransactionDetails {
							amount_sats: 0,
							inputs: Vec::new(),
							outputs: Vec::new(),
						}
					});
				let confirmed = OnchainTxEventKind::Confirmed(block_time.block_id.hash);
				if !emitted_tx_events.insert(txid, confirmed, details.amount_sats) {
					continue;
				}
				emitted_tx_events.remove(txid, |kind| *kind == OnchainTxEventKind::Reorged);

				log_info!(
					logger,
					"Onchain transaction {} confirmed at height {}",
					txid,
					block_time.block_id.height
				);

				let event = Event::OnchainTransactionConfirmed {
					txid,
					block_hash: block_time.block_id.hash,
					block_height: block_time.block_id.height,
					confirmation_time: block_time.confirmation_time,
					details,
				};
				event_queue.add_event(event).await.map_err(|e| {
					log_error!(logger, "Failed to push onchain event to queue: {}", e);
					e
				})?;
			},
			BdkWalletEvent::TxUnconfirmed { txid, old_block_time, .. } => {
				match old_block_time {
					Some(_) => {
						if !emitted_tx_events.insert(txid, OnchainTxEventKind::Reorged, 0) {
							continue;
						}
						emitted_tx_events
							.remove(txid, |kind| matches!(kind, OnchainTxEventKind::Confirmed(_)));
						// Transaction was previously confirmed but is now unconfirmed (reorg)
						log_info!(
							logger,
							"Onchain transaction {} became unconfirmed (reorg)",
							txid
						);
						let event = Event::OnchainTransactionReorged { txid };
						event_queue.add_event(event).await.map_err(|e| {
							log_error!(logger, "Failed to push onchain event to queue: {}", e);
							e
						})?;
					},
					None => {
						// New unconfirmed transaction detected in mempool
						let details = get_transaction_details(&txid, wallet, channel_manager)
							.unwrap_or_else(|| {
								log_error!(logger, "Transaction {} not found in wallet", txid);
								TransactionDetails {
									amount_sats: 0,
									inputs: Vec::new(),
									outputs: Vec::new(),
								}
							});
						if !emitted_tx_events.insert(
							txid,
							OnchainTxEventKind::Received,
							details.amount_sats,
						) {
							continue;
						}

						log_info!(
							logger,
							"New unconfirmed transaction {} detected in mempool (amount: {} sats)",
							txid,
							details.amount_sats
						);

						let event = Event::OnchainTransactionReceived { txid, details };
						event_queue.add_event(event).await.map_err(|e| {
							log_error!(logger, "Failed to push onchain event to queue: {}", e);
							e
						})?;
					},
				}
			},
			BdkWalletEvent::ChainTipChanged { old_tip, new_tip } => {
				log_trace!(
					logger,
					"Chain tip changed from block {} at height {} to block {} at height {}",
					old_tip.hash,
					old_tip.height,
					new_tip.hash,
					new_tip.height
				);
				// We don't emit an event for chain tip changes as this is too noisy
			},
			BdkWalletEvent::TxReplaced { txid, conflicts, .. } => {
				if !emitted_tx_events.insert(txid, OnchainTxEventKind::Replaced, 0) {
					continue;
				}
				let conflict_txids: Vec<Txid> =
					conflicts.iter().map(|(_, conflict_txid)| *conflict_txid).collect();
				log_info!(
					logger,
					"Onchain transaction {} was replaced by {} transaction(s)",
					txid,
					conflict_txids.len()
				);
				let event = Event::OnchainTransactionReplaced { txid, conflicts: conflict_txids };
				event_queue.add_event(event).await.map_err(|e| {
					log_error!(logger, "Failed to push onchain event to queue: {}", e);
					e
				})?;
			},
			_ => {
				// TxDropped is handled via check_and_emit_evicted_transactions; skip here.
			},
		}
	}
	Ok(())
}

impl ChainSource {
	pub(crate) fn new_esplora(
		server_url: String, headers: HashMap<String, String>, sync_config: EsploraSyncConfig,
		fee_estimator: Arc<OnchainFeeEstimator>, tx_broadcaster: Arc<Broadcaster>,
		kv_store: Arc<DynStore>, config: Arc<Config>,
		address_type_runtime_config: Arc<RwLock<AddressTypeRuntimeConfig>>, logger: Arc<Logger>,
		node_metrics: Arc<RwLock<NodeMetrics>>,
	) -> (Self, Option<BestBlock>) {
		// Create watch channel for runtime sync config updates if background sync is enabled
		let sync_config_sender = sync_config.background_sync_config.as_ref().map(|cfg| {
			let (tx, _) = tokio::sync::watch::channel(cfg.clone());
			tx
		});

		let esplora_chain_source = EsploraChainSource::new(
			server_url,
			headers,
			sync_config,
			fee_estimator,
			kv_store,
			config,
			address_type_runtime_config,
			Arc::clone(&logger),
			node_metrics,
		);
		let kind = ChainSourceKind::Esplora(esplora_chain_source);
		(
			Self {
				kind,
				tx_broadcaster,
				logger,
				onchain_wallet: Arc::new(Mutex::new(None)),
				event_queue: Arc::new(Mutex::new(None)),
				sync_config_sender,
				sync_events: tokio::sync::Mutex::new(SyncEventsState::default()),
			},
			None,
		)
	}

	pub(crate) fn new_electrum(
		server_url: String, sync_config: ElectrumSyncConfig,
		fee_estimator: Arc<OnchainFeeEstimator>, tx_broadcaster: Arc<Broadcaster>,
		kv_store: Arc<DynStore>, config: Arc<Config>,
		address_type_runtime_config: Arc<RwLock<AddressTypeRuntimeConfig>>, logger: Arc<Logger>,
		node_metrics: Arc<RwLock<NodeMetrics>>,
	) -> (Self, Option<BestBlock>) {
		// Create watch channel for runtime sync config updates if background sync is enabled
		let sync_config_sender = sync_config.background_sync_config.as_ref().map(|cfg| {
			let (tx, _) = tokio::sync::watch::channel(cfg.clone());
			tx
		});

		let electrum_chain_source = ElectrumChainSource::new(
			server_url,
			sync_config,
			fee_estimator,
			kv_store,
			config,
			address_type_runtime_config,
			Arc::clone(&logger),
			node_metrics,
		);
		let kind = ChainSourceKind::Electrum(electrum_chain_source);
		(
			Self {
				kind,
				tx_broadcaster,
				logger,
				onchain_wallet: Arc::new(Mutex::new(None)),
				event_queue: Arc::new(Mutex::new(None)),
				sync_config_sender,
				sync_events: tokio::sync::Mutex::new(SyncEventsState::default()),
			},
			None,
		)
	}

	pub(crate) async fn new_bitcoind_rpc(
		rpc_host: String, rpc_port: u16, rpc_user: String, rpc_password: String,
		fee_estimator: Arc<OnchainFeeEstimator>, tx_broadcaster: Arc<Broadcaster>,
		kv_store: Arc<DynStore>, config: Arc<Config>, logger: Arc<Logger>,
		node_metrics: Arc<RwLock<NodeMetrics>>,
	) -> (Self, Option<BestBlock>) {
		let bitcoind_chain_source = BitcoindChainSource::new_rpc(
			rpc_host,
			rpc_port,
			rpc_user,
			rpc_password,
			fee_estimator,
			kv_store,
			config,
			Arc::clone(&logger),
			node_metrics,
		);
		let best_block = bitcoind_chain_source.poll_best_block().await.ok();
		let kind = ChainSourceKind::Bitcoind(bitcoind_chain_source);
		(
			Self {
				kind,
				tx_broadcaster,
				logger,
				onchain_wallet: Arc::new(Mutex::new(None)),
				event_queue: Arc::new(Mutex::new(None)),
				sync_config_sender: None,
				sync_events: tokio::sync::Mutex::new(SyncEventsState::default()),
			},
			best_block,
		)
	}

	pub(crate) async fn new_bitcoind_rest(
		rpc_host: String, rpc_port: u16, rpc_user: String, rpc_password: String,
		fee_estimator: Arc<OnchainFeeEstimator>, tx_broadcaster: Arc<Broadcaster>,
		kv_store: Arc<DynStore>, config: Arc<Config>, rest_client_config: BitcoindRestClientConfig,
		logger: Arc<Logger>, node_metrics: Arc<RwLock<NodeMetrics>>,
	) -> (Self, Option<BestBlock>) {
		let bitcoind_chain_source = BitcoindChainSource::new_rest(
			rpc_host,
			rpc_port,
			rpc_user,
			rpc_password,
			fee_estimator,
			kv_store,
			config,
			rest_client_config,
			Arc::clone(&logger),
			node_metrics,
		);
		let best_block = bitcoind_chain_source.poll_best_block().await.ok();
		let kind = ChainSourceKind::Bitcoind(bitcoind_chain_source);
		(
			Self {
				kind,
				tx_broadcaster,
				logger,
				onchain_wallet: Arc::new(Mutex::new(None)),
				event_queue: Arc::new(Mutex::new(None)),
				sync_config_sender: None,
				sync_events: tokio::sync::Mutex::new(SyncEventsState::default()),
			},
			best_block,
		)
	}

	/// Starts the chain source. `nothing_to_watch` says the node has no channel, channel monitor or
	/// tracked sweeper output: Electrum then opens the connection of its Lightning sync when that
	/// sync first runs rather than here.
	pub(crate) fn start(
		&self, runtime_handle: tokio::runtime::Handle, nothing_to_watch: bool,
	) -> Result<(), Error> {
		match &self.kind {
			ChainSourceKind::Electrum(electrum_chain_source) => {
				electrum_chain_source.start(runtime_handle, nothing_to_watch)?
			},
			_ => {
				// Nothing to do for other chain sources.
			},
		}
		Ok(())
	}

	/// Whether the Electrum connection of the Lightning sync is open, `None` for other sources or
	/// before `start`.
	#[cfg(test)]
	pub(crate) fn electrum_tx_sync_connected(&self) -> Option<bool> {
		match &self.kind {
			ChainSourceKind::Electrum(electrum_chain_source) => {
				electrum_chain_source.tx_sync_connected()
			},
			_ => None,
		}
	}

	pub(crate) fn drain_native_calls(&self, timeout: Duration) -> Result<(), crate::ShutdownError> {
		match &self.kind {
			ChainSourceKind::Electrum(source) => source.close_and_drain(timeout),
			_ => Ok(()),
		}
	}

	pub(crate) fn stop(&self) {
		match &self.kind {
			ChainSourceKind::Electrum(electrum_chain_source) => electrum_chain_source.stop(),
			_ => {
				// Nothing to do for other chain sources.
			},
		}
	}

	pub(crate) fn begin_shutdown(&self) {
		match &self.kind {
			ChainSourceKind::Electrum(electrum_chain_source) => {
				electrum_chain_source.begin_shutdown()
			},
			_ => {
				// Other chain sources don't leave synchronous callbacks running after their
				// driving future is cancelled.
			},
		}
	}

	pub(crate) fn as_utxo_source(&self) -> Option<Arc<dyn UtxoSource>> {
		match &self.kind {
			ChainSourceKind::Bitcoind(bitcoind_chain_source) => {
				Some(bitcoind_chain_source.as_utxo_source())
			},
			_ => None,
		}
	}

	pub(crate) fn is_transaction_based(&self) -> bool {
		match &self.kind {
			ChainSourceKind::Esplora(_) => true,
			ChainSourceKind::Electrum(_) => true,
			ChainSourceKind::Bitcoind(_) => false,
		}
	}

	pub(crate) async fn continuously_sync_wallets(
		&self, stop_sync_receiver: tokio::sync::watch::Receiver<()>, onchain_wallet: Arc<Wallet>,
		channel_manager: Arc<ChannelManager>, chain_monitor: Arc<ChainMonitor>,
		output_sweeper: Arc<Sweeper>,
	) {
		self.set_onchain_wallet(Arc::clone(&onchain_wallet));

		match &self.kind {
			ChainSourceKind::Esplora(esplora_chain_source) => {
				if let Some(background_sync_config) =
					esplora_chain_source.sync_config.background_sync_config.as_ref()
				{
					// Get config receiver for runtime updates
					let config_receiver = self
						.sync_config_sender
						.as_ref()
						.expect(
							"sync_config_sender should be set when background_sync_config is Some",
						)
						.subscribe();

					self.start_tx_based_sync_loop(
						stop_sync_receiver,
						config_receiver,
						channel_manager,
						chain_monitor,
						output_sweeper,
						background_sync_config,
						Arc::clone(&self.logger),
					)
					.await
				} else {
					// Background syncing is disabled
					log_info!(
						self.logger,
						"Background syncing is disabled. Manual syncing required for onchain wallet, lightning wallet, and fee rate updates.",
					);
					return;
				}
			},
			ChainSourceKind::Electrum(electrum_chain_source) => {
				if let Some(background_sync_config) =
					electrum_chain_source.sync_config.background_sync_config.as_ref()
				{
					// Get config receiver for runtime updates
					let config_receiver = self
						.sync_config_sender
						.as_ref()
						.expect(
							"sync_config_sender should be set when background_sync_config is Some",
						)
						.subscribe();

					self.start_tx_based_sync_loop(
						stop_sync_receiver,
						config_receiver,
						channel_manager,
						chain_monitor,
						output_sweeper,
						background_sync_config,
						Arc::clone(&self.logger),
					)
					.await
				} else {
					// Background syncing is disabled
					log_info!(
						self.logger,
						"Background syncing is disabled. Manual syncing required for onchain wallet, lightning wallet, and fee rate updates.",
					);
					return;
				}
			},
			ChainSourceKind::Bitcoind(bitcoind_chain_source) => {
				bitcoind_chain_source
					.continuously_sync_wallets(
						stop_sync_receiver,
						onchain_wallet,
						channel_manager,
						chain_monitor,
						output_sweeper,
					)
					.await
			},
		}
	}

	// Synchronize the onchain wallet via transaction-based protocols (Esplora, Electrum).
	// If event_queue is set, emits onchain events.
	pub(crate) async fn sync_onchain_wallet(
		&self, wallet: Arc<Wallet>, channel_manager: Option<Arc<ChannelManager>>,
		chain_monitor: Option<Arc<ChainMonitor>>,
	) -> Result<(), Error> {
		// The primary and additional wallets sync concurrently, each applying its own results as
		// soon as they arrive.
		let event_queue = self.event_queue.lock().unwrap().clone();
		let sync_scope = |scope| {
			let (event_queue, wallet) = (event_queue.clone(), Arc::clone(&wallet));
			let (channel_manager, chain_monitor) = (channel_manager.clone(), chain_monitor.clone());
			async move {
				if let Some(event_queue) = event_queue {
					// Use event-emitting sync path
					self.sync_onchain_wallet_with_events(
						Some(&event_queue),
						channel_manager.as_ref(),
						chain_monitor.as_ref(),
						self.config(),
						scope,
					)
					.await
				} else {
					// Simple sync without events (event_queue not set)
					match &self.kind {
						ChainSourceKind::Esplora(esplora_chain_source) => {
							let (outcome, pass) =
								esplora_chain_source.sync_onchain_wallet(wallet, scope).await;
							let result = outcome.result();
							if let Some(pass) = pass {
								pass.finish(result.clone());
							}
							result
						},
						ChainSourceKind::Electrum(electrum_chain_source) => {
							let (outcome, pass) =
								electrum_chain_source.sync_onchain_wallet(wallet, scope).await;
							let result = outcome.result();
							if let Some(pass) = pass {
								pass.finish(result.clone());
							}
							result
						},
						ChainSourceKind::Bitcoind(_) => {
							// Bitcoind sync is handled differently
							Ok(())
						},
					}
				}
			}
		};
		let (primary, additional) = tokio::join!(
			sync_scope(OnchainSyncScope::Primary),
			sync_scope(OnchainSyncScope::Additional)
		);
		primary.and(additional)
	}

	fn config(&self) -> Option<&Arc<Config>> {
		match &self.kind {
			ChainSourceKind::Esplora(esplora_chain_source) => Some(&esplora_chain_source.config),
			ChainSourceKind::Electrum(electrum_chain_source) => Some(&electrum_chain_source.config),
			ChainSourceKind::Bitcoind(bitcoind_chain_source) => Some(&bitcoind_chain_source.config),
		}
	}

	async fn start_tx_based_sync_loop(
		&self, stop_sync_receiver: tokio::sync::watch::Receiver<()>,
		config_receiver: tokio::sync::watch::Receiver<BackgroundSyncConfig>,
		channel_manager: Arc<ChannelManager>, chain_monitor: Arc<ChainMonitor>,
		output_sweeper: Arc<Sweeper>, background_sync_config: &BackgroundSyncConfig,
		logger: Arc<Logger>,
	) {
		// Polled side by side, so neither loop waits on the other's sync.
		tokio::join!(
			self.run_additional_wallet_sync_loop(
				stop_sync_receiver.clone(),
				config_receiver.clone(),
				&channel_manager,
				&chain_monitor,
				background_sync_config,
				&logger,
			),
			self.run_tx_based_sync_loop(
				stop_sync_receiver,
				config_receiver,
				Arc::clone(&channel_manager),
				Arc::clone(&chain_monitor),
				output_sweeper,
				background_sync_config,
				Arc::clone(&logger),
			),
		);
	}

	// Syncs the additional on-chain wallets on their own interval.
	async fn run_additional_wallet_sync_loop(
		&self, mut stop_sync_receiver: tokio::sync::watch::Receiver<()>,
		mut config_receiver: tokio::sync::watch::Receiver<BackgroundSyncConfig>,
		channel_manager: &Arc<ChannelManager>, chain_monitor: &Arc<ChainMonitor>,
		background_sync_config: &BackgroundSyncConfig, logger: &Arc<Logger>,
	) {
		let new_interval = |secs: u64| {
			let mut interval = tokio::time::interval(Duration::from_secs(
				secs.max(WALLET_SYNC_INTERVAL_MINIMUM_SECS),
			));
			interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
			interval
		};
		let mut sync_interval =
			new_interval(background_sync_config.additional_wallet_sync_interval_secs);
		loop {
			tokio::select! {
				_ = stop_sync_receiver.changed() => {
					log_trace!(logger, "Stopping background syncing of additional on-chain wallets.");
					return;
				}
				Ok(()) = config_receiver.changed() => {
					let secs = config_receiver.borrow().additional_wallet_sync_interval_secs;
					sync_interval = new_interval(secs);
				}
				_ = sync_interval.tick() => {
					let event_queue = self.event_queue.lock().unwrap().clone();
					let _ = self.sync_onchain_wallet_with_events(
						event_queue.as_ref(),
						Some(channel_manager),
						Some(chain_monitor),
						self.config(),
						OnchainSyncScope::Additional,
					).await;
				}
			}
		}
	}

	async fn run_tx_based_sync_loop(
		&self, mut stop_sync_receiver: tokio::sync::watch::Receiver<()>,
		mut config_receiver: tokio::sync::watch::Receiver<BackgroundSyncConfig>,
		channel_manager: Arc<ChannelManager>, chain_monitor: Arc<ChainMonitor>,
		output_sweeper: Arc<Sweeper>, background_sync_config: &BackgroundSyncConfig,
		logger: Arc<Logger>,
	) {
		// Setup syncing intervals
		let onchain_wallet_sync_interval_secs = background_sync_config
			.onchain_wallet_sync_interval_secs
			.max(WALLET_SYNC_INTERVAL_MINIMUM_SECS);
		let mut onchain_wallet_sync_interval =
			tokio::time::interval(Duration::from_secs(onchain_wallet_sync_interval_secs));
		onchain_wallet_sync_interval
			.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

		let fee_rate_cache_update_interval_secs = background_sync_config
			.fee_rate_cache_update_interval_secs
			.max(WALLET_SYNC_INTERVAL_MINIMUM_SECS);
		let mut fee_rate_update_interval =
			tokio::time::interval(Duration::from_secs(fee_rate_cache_update_interval_secs));
		// When starting up, we just blocked on updating, so skip the first tick.
		fee_rate_update_interval.reset();
		fee_rate_update_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

		let lightning_wallet_sync_interval_secs = background_sync_config
			.lightning_wallet_sync_interval_secs
			.max(WALLET_SYNC_INTERVAL_MINIMUM_SECS);
		let mut lightning_wallet_sync_interval =
			tokio::time::interval(Duration::from_secs(lightning_wallet_sync_interval_secs));
		lightning_wallet_sync_interval
			.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

		// Start the syncing loop.
		loop {
			tokio::select! {
				_ = stop_sync_receiver.changed() => {
					log_trace!(
						logger,
						"Stopping background syncing on-chain wallet.",
						);
					return;
				}
				Ok(()) = config_receiver.changed() => {
					let new_config = config_receiver.borrow().clone();
					log_info!(
						logger,
						"Background sync intervals updated: onchain={}s, lightning={}s, fee_rate={}s, additional_wallets={}s",
						new_config.onchain_wallet_sync_interval_secs,
						new_config.lightning_wallet_sync_interval_secs,
						new_config.fee_rate_cache_update_interval_secs,
						new_config.additional_wallet_sync_interval_secs,
					);

					// Reset intervals with new durations (enforce minimum)
					let new_onchain_secs = new_config
						.onchain_wallet_sync_interval_secs
						.max(WALLET_SYNC_INTERVAL_MINIMUM_SECS);
					onchain_wallet_sync_interval =
						tokio::time::interval(Duration::from_secs(new_onchain_secs));
					onchain_wallet_sync_interval
						.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

					let new_fee_rate_secs = new_config
						.fee_rate_cache_update_interval_secs
						.max(WALLET_SYNC_INTERVAL_MINIMUM_SECS);
					fee_rate_update_interval =
						tokio::time::interval(Duration::from_secs(new_fee_rate_secs));
					fee_rate_update_interval
						.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

					let new_lightning_secs = new_config
						.lightning_wallet_sync_interval_secs
						.max(WALLET_SYNC_INTERVAL_MINIMUM_SECS);
					lightning_wallet_sync_interval =
						tokio::time::interval(Duration::from_secs(new_lightning_secs));
					lightning_wallet_sync_interval
						.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
				}
				_ = onchain_wallet_sync_interval.tick() => {
					// Access event_queue from struct for event emission
					let event_queue = self.event_queue.lock().unwrap().clone();
					let _ = self.sync_onchain_wallet_with_events(
						event_queue.as_ref(),
						Some(&channel_manager),
						Some(&chain_monitor),
						self.config(),
						OnchainSyncScope::Primary,
					).await;
				}
				_ = fee_rate_update_interval.tick() => {
					let _ = self.update_fee_rate_estimates().await;
				}
				_ = lightning_wallet_sync_interval.tick() => {
					let _ = self.sync_lightning_wallet(
						Arc::clone(&channel_manager),
						Arc::clone(&chain_monitor),
						Arc::clone(&output_sweeper),
						).await;
				}
			}
		}
	}

	pub(crate) fn set_onchain_wallet(&self, wallet: Arc<Wallet>) {
		*self.onchain_wallet.lock().unwrap() = Some(wallet);
	}

	pub(crate) fn set_event_queue(&self, event_queue: Arc<EventQueue<Arc<Logger>>>) {
		*self.event_queue.lock().unwrap() = Some(event_queue);
	}

	/// Update the background sync configuration at runtime.
	///
	/// This allows changing sync intervals while the node is running.
	/// Returns an error if background syncing was disabled at build time.
	pub(crate) fn set_background_sync_config(
		&self, config: BackgroundSyncConfig,
	) -> Result<(), Error> {
		if let Some(ref sender) = self.sync_config_sender {
			// Send will only fail if there are no receivers, which shouldn't happen
			// while the sync loop is running
			let _ = sender.send(config);
			Ok(())
		} else {
			Err(Error::BackgroundSyncNotEnabled)
		}
	}

	// Synchronize the onchain wallet via transaction-based protocols (i.e., Esplora, Electrum,
	// etc.) with event emission support.
	async fn sync_onchain_wallet_with_events(
		&self, event_queue: Option<&Arc<EventQueue<Arc<Logger>>>>,
		channel_manager: Option<&Arc<ChannelManager>>, chain_monitor: Option<&Arc<ChainMonitor>>,
		config: Option<&Arc<Config>>, scope: OnchainSyncScope,
	) -> Result<(), Error> {
		let wallet = self.onchain_wallet.lock().unwrap().clone();
		let wallet = wallet.ok_or(Error::WalletOperationFailed)?;
		// A call that joins a pass in flight may have registered additional wallets that pass did
		// not read, so it runs another pass for them.
		let wanted = match scope {
			OnchainSyncScope::Primary => Vec::new(),
			OnchainSyncScope::Additional => wallet.additional_wallet_accounts(),
		};

		for _ in 0..2 {
			let (outcome, pass) = match &self.kind {
				ChainSourceKind::Esplora(esplora_chain_source) => {
					esplora_chain_source.sync_onchain_wallet(Arc::clone(&wallet), scope).await
				},
				ChainSourceKind::Electrum(electrum_chain_source) => {
					electrum_chain_source.sync_onchain_wallet(Arc::clone(&wallet), scope).await
				},
				ChainSourceKind::Bitcoind { .. } => {
					// In BitcoindRpc mode we sync lightning and onchain wallet in one go via
					// `ChainPoller`. So nothing to do here.
					unreachable!("Onchain wallet will be synced via chain polling")
				},
			};
			let waited = outcome.waited;
			self.report_pass(
				outcome,
				pass,
				&wallet,
				event_queue,
				channel_manager,
				chain_monitor,
				config,
				scope,
			)
			.await?;
			if !waited || self.last_pass_synced(&wanted).await {
				return Ok(());
			}
		}
		Ok(())
	}

	// Whether the last additional pass synced every one of `accounts`.
	async fn last_pass_synced(&self, accounts: &[OnchainWalletAccount]) -> bool {
		let events_state = self.sync_events.lock().await;
		accounts.iter().all(|account| events_state.additional_pass_synced.contains(account))
	}

	// Reports a pass's events, then finishes the pass, so a call that waited on it returns only
	// once its events are queued.
	async fn report_pass(
		&self, outcome: WalletSyncOutcome, pass: Option<WalletSyncGuard<'_>>, wallet: &Arc<Wallet>,
		event_queue: Option<&Arc<EventQueue<Arc<Logger>>>>,
		channel_manager: Option<&Arc<ChannelManager>>, chain_monitor: Option<&Arc<ChainMonitor>>,
		config: Option<&Arc<Config>>, scope: OnchainSyncScope,
	) -> Result<(), Error> {
		let synced_accounts = outcome.synced_accounts.clone();
		let result = self
			.emit_pass_events(
				outcome,
				wallet,
				event_queue,
				channel_manager,
				chain_monitor,
				config,
				scope,
			)
			.await;
		if let Some(pass) = pass {
			// Only a pass that ran records what it synced; a call that joined one does not.
			if scope == OnchainSyncScope::Additional {
				self.sync_events.lock().await.additional_pass_synced = synced_accounts;
			}
			pass.finish(result.clone());
		}
		result
	}

	async fn emit_pass_events(
		&self, outcome: WalletSyncOutcome, wallet: &Arc<Wallet>,
		event_queue: Option<&Arc<EventQueue<Arc<Logger>>>>,
		channel_manager: Option<&Arc<ChannelManager>>, chain_monitor: Option<&Arc<ChainMonitor>>,
		config: Option<&Arc<Config>>, scope: OnchainSyncScope,
	) -> Result<(), Error> {
		let WalletSyncOutcome {
			events: wallet_events,
			evicted_txids,
			error: sync_error,
			synced_accounts,
			skipped,
			waited,
		} = outcome;
		// The pass it waited on reports the events and returned once they were queued.
		if waited {
			return Ok(());
		}
		// No additional wallets: nothing synced, and nothing to report.
		if skipped {
			return Ok(());
		}
		let mut events_state = self.sync_events.lock().await;

		// Process wallet events if event queue is provided
		if let Some(event_queue) = event_queue {
			process_wallet_events(
				wallet_events,
				&wallet,
				event_queue,
				&self.logger,
				channel_manager,
				chain_monitor,
				&mut events_state.emitted_tx_events,
			)
			.await?;
			// Applied even when another wallet in the pass failed.
			emit_evicted_transactions(
				evicted_txids,
				event_queue,
				&self.logger,
				&mut events_state.emitted_tx_events,
			)
			.await;
		}

		if let Some(error) = sync_error {
			return Err(error);
		}

		if let Some(event_queue) = event_queue {
			let sync_type = match scope {
				OnchainSyncScope::Primary => Some(SyncType::OnchainWallet),
				OnchainSyncScope::Additional => {
					(!synced_accounts.is_empty()).then_some(SyncType::AdditionalOnchainWallets)
				},
			};
			if let Some(sync_type) = sync_type {
				let primary = [wallet.primary_account()];
				let accounts = match scope {
					OnchainSyncScope::Primary => &primary[..],
					OnchainSyncScope::Additional => &synced_accounts[..],
				};
				emit_onchain_sync_completed(&wallet, event_queue, sync_type, accounts).await?;
			}
			// Check for balance changes and emit BalanceChanged event if needed
			if let (Some(cm), Some(chain_mon), Some(cfg)) = (channel_manager, chain_monitor, config)
			{
				let cur_anchor_reserve_sats = crate::total_anchor_channels_reserve_sats(cm, cfg);
				let (total_onchain_balance_sats, spendable_onchain_balance_sats) =
					wallet.get_balances(cur_anchor_reserve_sats).unwrap_or((0, 0));

				let mut total_lightning_balance_sats = 0;
				for channel_id in chain_mon.list_monitors() {
					if let Ok(monitor) = chain_mon.get_monitor(channel_id) {
						for ldk_balance in monitor.get_claimable_balances() {
							total_lightning_balance_sats += ldk_balance.claimable_amount_satoshis();
						}
					}
				}

				let balance_details = crate::BalanceDetails {
					total_onchain_balance_sats,
					spendable_onchain_balance_sats,
					total_anchor_channels_reserve_sats: std::cmp::min(
						cur_anchor_reserve_sats,
						total_onchain_balance_sats,
					),
					total_lightning_balance_sats,
					lightning_balances: Vec::new(),
					pending_balances_from_channel_closures: Vec::new(),
				};

				let node_metrics = match &self.kind {
					ChainSourceKind::Esplora(es) => Arc::clone(&es.node_metrics),
					ChainSourceKind::Electrum(el) => Arc::clone(&el.node_metrics),
					ChainSourceKind::Bitcoind(bd) => Arc::clone(&bd.node_metrics),
				};
				let kv_store = match &self.kind {
					ChainSourceKind::Esplora(es) => Arc::clone(&es.kv_store),
					ChainSourceKind::Electrum(el) => Arc::clone(&el.kv_store),
					ChainSourceKind::Bitcoind(bd) => Arc::clone(&bd.kv_store),
				};

				check_and_emit_balance_update(
					&node_metrics,
					&balance_details,
					event_queue,
					&kv_store,
					&self.logger,
				)
				.await?;
			}
		}
		Ok(())
	}

	// Synchronize the Lightning wallet via transaction-based protocols (i.e., Esplora, Electrum,
	// etc.)
	pub(crate) async fn sync_lightning_wallet(
		&self, channel_manager: Arc<ChannelManager>, chain_monitor: Arc<ChainMonitor>,
		output_sweeper: Arc<Sweeper>,
	) -> Result<(), Error> {
		match &self.kind {
			ChainSourceKind::Esplora(esplora_chain_source) => {
				esplora_chain_source
					.sync_lightning_wallet(channel_manager, chain_monitor, output_sweeper)
					.await
			},
			ChainSourceKind::Electrum(electrum_chain_source) => {
				electrum_chain_source
					.sync_lightning_wallet(channel_manager, chain_monitor, output_sweeper)
					.await
			},
			ChainSourceKind::Bitcoind { .. } => {
				// In BitcoindRpc mode we sync lightning and onchain wallet in one go via
				// `ChainPoller`. So nothing to do here.
				unreachable!("Lightning wallet will be synced via chain polling")
			},
		}
	}

	pub(crate) async fn poll_and_update_listeners(
		&self, onchain_wallet: Arc<Wallet>, channel_manager: Arc<ChannelManager>,
		chain_monitor: Arc<ChainMonitor>, output_sweeper: Arc<Sweeper>,
	) -> Result<(), Error> {
		match &self.kind {
			ChainSourceKind::Esplora { .. } => {
				// In Esplora mode we sync lightning and onchain wallets via
				// `sync_onchain_wallet` and `sync_lightning_wallet`. So nothing to do here.
				unreachable!("Listeners will be synced via transction-based syncing")
			},
			ChainSourceKind::Electrum { .. } => {
				// In Electrum mode we sync lightning and onchain wallets via
				// `sync_onchain_wallet` and `sync_lightning_wallet`. So nothing to do here.
				unreachable!("Listeners will be synced via transction-based syncing")
			},
			ChainSourceKind::Bitcoind(bitcoind_chain_source) => {
				bitcoind_chain_source
					.poll_and_update_listeners(
						onchain_wallet,
						channel_manager,
						chain_monitor,
						output_sweeper,
					)
					.await
			},
		}
	}

	pub(crate) async fn update_fee_rate_estimates(&self) -> Result<(), Error> {
		match &self.kind {
			ChainSourceKind::Esplora(esplora_chain_source) => {
				esplora_chain_source.update_fee_rate_estimates().await
			},
			ChainSourceKind::Electrum(electrum_chain_source) => {
				electrum_chain_source.update_fee_rate_estimates().await
			},
			ChainSourceKind::Bitcoind(bitcoind_chain_source) => {
				bitcoind_chain_source.update_fee_rate_estimates().await
			},
		}
	}

	pub(crate) async fn continuously_process_broadcast_queue(
		&self, mut stop_tx_bcast_receiver: tokio::sync::watch::Receiver<()>,
	) {
		let mut receiver = self.tx_broadcaster.get_broadcast_queue().await;
		loop {
			let tx_bcast_logger = Arc::clone(&self.logger);
			tokio::select! {
				_ = stop_tx_bcast_receiver.changed() => {
					log_debug!(
						tx_bcast_logger,
						"Stopping broadcasting transactions.",
					);
					return;
				}
				Some(next_package) = receiver.recv() => {
					match &self.kind {
						ChainSourceKind::Esplora(esplora_chain_source) => {
							esplora_chain_source.process_broadcast_package(next_package).await
						},
						ChainSourceKind::Electrum(electrum_chain_source) => {
							electrum_chain_source.process_broadcast_package(next_package).await
						},
						ChainSourceKind::Bitcoind(bitcoind_chain_source) => {
							bitcoind_chain_source.process_broadcast_package(next_package).await
						},
					}
				}
			}
		}
	}

	/// Submit one user-created transaction directly, without entering the LDK package queue.
	/// A missing Electrum client is a definite pre-dispatch error; all attempted submissions
	/// return a response even when the backend result is lost.
	pub(crate) async fn broadcast_user_transaction(
		&self, tx: &Transaction,
	) -> Result<BroadcastResponse, Error> {
		match &self.kind {
			ChainSourceKind::Esplora(source) => {
				Ok(source.broadcast_transaction_with_result(tx).await)
			},
			ChainSourceKind::Electrum(source) => source.broadcast_transaction_with_result(tx).await,
			ChainSourceKind::Bitcoind(source) => {
				Ok(source.broadcast_transaction_with_result(tx).await)
			},
		}
	}
}

impl Filter for ChainSource {
	fn register_tx(&self, txid: &Txid, script_pubkey: &Script) {
		match &self.kind {
			ChainSourceKind::Esplora(esplora_chain_source) => {
				esplora_chain_source.register_tx(txid, script_pubkey)
			},
			ChainSourceKind::Electrum(electrum_chain_source) => {
				electrum_chain_source.register_tx(txid, script_pubkey)
			},
			ChainSourceKind::Bitcoind { .. } => (),
		}
	}
	fn register_output(&self, output: lightning::chain::WatchedOutput) {
		match &self.kind {
			ChainSourceKind::Esplora(esplora_chain_source) => {
				esplora_chain_source.register_output(output)
			},
			ChainSourceKind::Electrum(electrum_chain_source) => {
				electrum_chain_source.register_output(output)
			},
			ChainSourceKind::Bitcoind { .. } => (),
		}
	}
}

impl ChainSource {
	pub(crate) async fn get_address_balance(&self, address: &bitcoin::Address) -> Option<u64> {
		match &self.kind {
			ChainSourceKind::Esplora(esplora_chain_source) => {
				esplora_chain_source.get_address_balance(address).await
			},
			ChainSourceKind::Electrum(electrum_chain_source) => {
				electrum_chain_source.get_address_balance(address).await
			},
			ChainSourceKind::Bitcoind(_) => {
				// BitcoindRpc doesn't have a direct address balance query API
				None
			},
		}
	}
}

fn periodically_archive_fully_resolved_monitors(
	channel_manager: Arc<ChannelManager>, chain_monitor: Arc<ChainMonitor>,
	kv_store: Arc<DynStore>, logger: Arc<Logger>, node_metrics: Arc<RwLock<NodeMetrics>>,
) -> Result<(), Error> {
	let mut locked_node_metrics = node_metrics.write().unwrap();
	let cur_height = channel_manager.current_best_block().height;
	let should_archive = locked_node_metrics
		.latest_channel_monitor_archival_height
		.as_ref()
		.map_or(true, |h| cur_height >= h + RESOLVED_CHANNEL_MONITOR_ARCHIVAL_INTERVAL);

	if should_archive {
		chain_monitor.archive_fully_resolved_channel_monitors();
		locked_node_metrics.latest_channel_monitor_archival_height = Some(cur_height);
		write_node_metrics(&*locked_node_metrics, kv_store, logger)?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use bitcoin::Network;

	use super::{collect_additional_sync_requests, WalletSyncRequest};
	use crate::builder::NodeBuilder;
	use crate::config::{AddressType, Config, ElectrumSyncConfig, OnchainWalletAccount};
	use crate::io::test_utils::InMemoryStore;
	use crate::types::DynStore;

	#[test]
	fn derived_accounts_switch_to_incremental_sync_after_initial_scan() {
		let seed = [42u8; 64];
		let mut config = Config::default();
		config.network = Network::Regtest;
		let mut builder = NodeBuilder::from_config(config);
		builder.set_chain_source_esplora("http://127.0.0.1:1".to_string(), None);
		builder.set_entropy_seed_bytes(seed);
		builder.set_log_facade_logger();
		let store: Arc<DynStore> = Arc::new(InMemoryStore::new());
		let node = builder.build_with_store(store).unwrap();
		let account =
			OnchainWalletAccount { address_type: AddressType::NativeSegwit, account_index: 1 };
		let xpub = node
			.export_onchain_wallet_account_xpub(account.address_type, account.account_index)
			.unwrap();
		node.add_onchain_wallet_account(account.address_type, account.account_index, xpub).unwrap();

		let requests = collect_additional_sync_requests(
			&[account],
			&node.wallet,
			&node.node_metrics,
			&node.logger,
		)
		.unwrap();
		assert!(matches!(requests[0].1, WalletSyncRequest::FullScan(_)));

		node.wallet.mark_derived_account_synced(account);
		let requests = collect_additional_sync_requests(
			&[account],
			&node.wallet,
			&node.node_metrics,
			&node.logger,
		)
		.unwrap();
		assert!(matches!(requests[0].1, WalletSyncRequest::Incremental(_)));
	}

	#[test]
	fn electrum_stop_gap_sets_derived_account_incremental_lookahead() {
		let mut config = Config::default();
		config.network = Network::Regtest;
		let sync_config = ElectrumSyncConfig {
			background_sync_config: None,
			additional_wallet_full_scan_stop_gap: 1_000,
			..ElectrumSyncConfig::default()
		};
		let mut builder = NodeBuilder::from_config(config);
		builder.set_chain_source_electrum("ssl://127.0.0.1:1".to_string(), Some(sync_config));
		builder.set_entropy_seed_bytes([42u8; 64]);
		builder.set_log_facade_logger();
		let store: Arc<DynStore> = Arc::new(InMemoryStore::new());
		let node = builder.build_with_store(store).unwrap();
		let account =
			OnchainWalletAccount { address_type: AddressType::NativeSegwit, account_index: 1 };
		let xpub = node
			.export_onchain_wallet_account_xpub(account.address_type, account.account_index)
			.unwrap();
		node.add_onchain_wallet_account(account.address_type, account.account_index, xpub).unwrap();
		node.wallet.mark_derived_account_synced(account);

		let mut requests = collect_additional_sync_requests(
			&[account],
			&node.wallet,
			&node.node_metrics,
			&node.logger,
		)
		.unwrap();
		match requests.pop().unwrap().1 {
			WalletSyncRequest::Incremental(request) => {
				assert_eq!(request.progress().spks_remaining, 1_000);
			},
			WalletSyncRequest::FullScan(_) => panic!("expected incremental sync request"),
		}
	}
}
