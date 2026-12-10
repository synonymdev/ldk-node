// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::fs;
use std::io::Write;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bdk_chain::indexer::keychain_txout::ChangeSet as BdkIndexerChangeSet;
use bdk_chain::local_chain::ChangeSet as BdkLocalChainChangeSet;
use bdk_chain::miniscript::{Descriptor, DescriptorPublicKey};
use bdk_chain::tx_graph::ChangeSet as BdkTxGraphChangeSet;
use bdk_chain::ConfirmationBlockTime;
use bdk_wallet::ChangeSet as BdkWalletChangeSet;
use bip39::Mnemonic;
use bitcoin::bip32::{ChildNumber, Xpriv};
use bitcoin::secp256k1::{PublicKey, Secp256k1};
use bitcoin::Network;
use lightning::io::Cursor;
use lightning::ln::msgs::DecodeError;
use lightning::routing::gossip::NetworkGraph;
use lightning::util::persist::{
	KVStore, KVStoreSync, KVSTORE_NAMESPACE_KEY_ALPHABET, KVSTORE_NAMESPACE_KEY_MAX_LEN,
	NETWORK_GRAPH_PERSISTENCE_KEY, NETWORK_GRAPH_PERSISTENCE_PRIMARY_NAMESPACE,
	NETWORK_GRAPH_PERSISTENCE_SECONDARY_NAMESPACE, SCORER_PERSISTENCE_PRIMARY_NAMESPACE,
	SCORER_PERSISTENCE_SECONDARY_NAMESPACE,
};
use lightning::util::ser::{Readable, ReadableArgs, Writeable};
use lightning_types::string::PrintableString;
use rand::rngs::OsRng;
use rand::TryRngCore;
use tokio::task::JoinSet;

use super::*;
use crate::config::WALLET_KEYS_SEED_LEN;
use crate::io::{
	NODE_METRICS_KEY, NODE_METRICS_PRIMARY_NAMESPACE, NODE_METRICS_SECONDARY_NAMESPACE,
};
use crate::logger::{log_error, log_info, log_trace, LdkLogger, Logger};
use crate::types::{DynStore, WordCount};
use crate::wallet::ser::{ChangeSetDeserWrapper, ChangeSetSerWrapper};
use crate::{Error, NodeMetrics, PaymentDetails};

/// The key under which earlier versions cached the external pathfinding scores in the `KVStore`,
/// in the scorer's namespace. The scores are no longer cached, so nothing reads or writes it.
pub(crate) const LEGACY_EXTERNAL_PATHFINDING_SCORES_CACHE_KEY: &str =
	"external_pathfinding_scores_cache";

/// The name, up to the node id that follows it, of an empty file in the storage directory that is
/// written once the key above is gone from that node's store.
pub(crate) const LEGACY_EXTERNAL_PATHFINDING_SCORES_CACHE_REMOVED_MARKER_PREFIX: &str =
	"external_pathfinding_scores_cache_removed_";

fn legacy_external_pathfinding_scores_cache_removed_marker(
	storage_dir_path: &str, node_id: &PublicKey,
) -> PathBuf {
	Path::new(storage_dir_path).join(format!(
		"{}{}",
		LEGACY_EXTERNAL_PATHFINDING_SCORES_CACHE_REMOVED_MARKER_PREFIX, node_id
	))
}

/// Generates a random [BIP 39] mnemonic with the specified word count.
///
/// If no word count is specified, defaults to 24 words (256-bit entropy).
///
/// The result may be used to initialize the [`Node`] entropy, i.e., can be given to
/// [`Builder::set_entropy_bip39_mnemonic`].
///
/// [BIP 39]: https://github.com/bitcoin/bips/blob/master/bip-0039.mediawiki
/// [`Node`]: crate::Node
/// [`Builder::set_entropy_bip39_mnemonic`]: crate::Builder::set_entropy_bip39_mnemonic
pub fn generate_entropy_mnemonic(word_count: Option<WordCount>) -> Mnemonic {
	let word_count = word_count.unwrap_or(WordCount::Words24).word_count();
	Mnemonic::generate(word_count).expect("Failed to generate mnemonic")
}

/// Derives the node secret key from a BIP39 mnemonic.
///
/// This is the same key that would be used by a [`Node`] built with this mnemonic via
/// [`Builder::set_entropy_bip39_mnemonic`].
///
/// The derivation follows LDK's KeysManager behavior:
/// 1. BIP39 seed (64 bytes) → BIP32 master key (32 bytes)
/// 2. Those 32 bytes as new seed → BIP32 master → derive m/0' → node_secret
///
/// [`Node`]: crate::Node
/// [`Builder::set_entropy_bip39_mnemonic`]: crate::Builder::set_entropy_bip39_mnemonic
pub fn derive_node_secret_from_mnemonic(
	mnemonic: String, passphrase: Option<String>,
) -> Result<Vec<u8>, Error> {
	let parsed_mnemonic = Mnemonic::parse(&mnemonic).map_err(|_| Error::InvalidMnemonic)?;
	let seed = parsed_mnemonic.to_seed(passphrase.as_deref().unwrap_or(""));

	let master_xpriv =
		Xpriv::new_master(Network::Bitcoin, &seed).map_err(|_| Error::InvalidMnemonic)?;

	let ldk_seed_bytes: [u8; 32] = master_xpriv.private_key.secret_bytes();

	let keys_manager_master =
		Xpriv::new_master(Network::Bitcoin, &ldk_seed_bytes).map_err(|_| Error::InvalidMnemonic)?;

	let node_secret_xpriv = keys_manager_master
		.derive_priv(&Secp256k1::new(), &[ChildNumber::from_hardened_idx(0).unwrap()])
		.map_err(|_| Error::InvalidMnemonic)?;

	Ok(node_secret_xpriv.private_key.secret_bytes().to_vec())
}

pub(crate) fn read_or_generate_seed_file<L: Deref>(
	keys_seed_path: &str, logger: L,
) -> std::io::Result<[u8; WALLET_KEYS_SEED_LEN]>
where
	L::Target: LdkLogger,
{
	if Path::new(&keys_seed_path).exists() {
		let seed = fs::read(keys_seed_path).map_err(|e| {
			log_error!(logger, "Failed to read keys seed file: {}", keys_seed_path);
			e
		})?;

		if seed.len() != WALLET_KEYS_SEED_LEN {
			log_error!(
				logger,
				"Failed to read keys seed file due to invalid length: {}",
				keys_seed_path
			);
			return Err(std::io::Error::new(
				std::io::ErrorKind::InvalidData,
				"Failed to read keys seed file due to invalid length",
			));
		}

		let mut key = [0; WALLET_KEYS_SEED_LEN];
		key.copy_from_slice(&seed);
		Ok(key)
	} else {
		let mut key = [0; WALLET_KEYS_SEED_LEN];
		OsRng.try_fill_bytes(&mut key).map_err(|e| {
			log_error!(logger, "Failed to generate entropy: {}", e);
			std::io::Error::new(std::io::ErrorKind::Other, "Failed to generate seed bytes")
		})?;

		if let Some(parent_dir) = Path::new(&keys_seed_path).parent() {
			fs::create_dir_all(parent_dir).map_err(|e| {
				log_error!(
					logger,
					"Failed to create parent directory for key seed file: {}.",
					keys_seed_path
				);
				e
			})?;
		}

		let mut f = fs::File::create(keys_seed_path).map_err(|e| {
			log_error!(logger, "Failed to create keys seed file: {}", keys_seed_path);
			e
		})?;

		f.write_all(&key).map_err(|e| {
			log_error!(logger, "Failed to write node keys seed to disk: {}", keys_seed_path);
			e
		})?;

		f.sync_all().map_err(|e| {
			log_error!(logger, "Failed to sync node keys seed to disk: {}", keys_seed_path);
			e
		})?;

		Ok(key)
	}
}

/// Read a previously persisted [`NetworkGraph`] from the store.
pub(crate) fn read_network_graph<L: Deref + Clone>(
	kv_store: Arc<DynStore>, logger: L,
) -> Result<NetworkGraph<L>, std::io::Error>
where
	L::Target: LdkLogger,
{
	let mut reader = Cursor::new(KVStoreSync::read(
		&*kv_store,
		NETWORK_GRAPH_PERSISTENCE_PRIMARY_NAMESPACE,
		NETWORK_GRAPH_PERSISTENCE_SECONDARY_NAMESPACE,
		NETWORK_GRAPH_PERSISTENCE_KEY,
	)?);
	NetworkGraph::read(&mut reader, logger.clone()).map_err(|e| {
		log_error!(logger, "Failed to deserialize NetworkGraph: {}", e);
		std::io::Error::new(std::io::ErrorKind::InvalidData, "Failed to deserialize NetworkGraph")
	})
}

/// Removes the external pathfinding scores an earlier version cached in the store, several MB that
/// nothing reads anymore. Best effort: a failure is only logged, and the next start tries again.
///
/// Once the key is gone, a marker file in `storage_dir_path` keeps later starts from asking a
/// remote store again. It is named after `node_id`, since a store belongs to a node: another
/// wallet using the same directory still gets its own removal. The marker holds no data: without
/// it the removal is simply repeated.
pub(crate) async fn remove_legacy_external_pathfinding_scores_cache<L: Deref>(
	kv_store: Arc<DynStore>, storage_dir_path: &str, node_id: &PublicKey, logger: L,
) where
	L::Target: LdkLogger,
{
	let marker_path =
		legacy_external_pathfinding_scores_cache_removed_marker(storage_dir_path, node_id);
	if marker_path.exists() {
		return;
	}
	// Not lazy: the removal is made, and its outcome known, within the task that awaits this.
	let removal = KVStore::remove(
		&*kv_store,
		SCORER_PERSISTENCE_PRIMARY_NAMESPACE,
		SCORER_PERSISTENCE_SECONDARY_NAMESPACE,
		LEGACY_EXTERNAL_PATHFINDING_SCORES_CACHE_KEY,
		false,
	);
	match removal.await {
		Ok(()) => {},
		Err(e) if e.kind() == lightning::io::ErrorKind::NotFound => {},
		Err(e) => {
			log_info!(logger, "Failed to remove the former external scores cache: {}", e);
			return;
		},
	}
	let marked = fs::create_dir_all(storage_dir_path).and_then(|_| fs::write(&marker_path, []));
	if let Err(e) = marked {
		log_trace!(logger, "Failed to note the former external scores cache as removed: {}", e);
	}
}

/// Read previously persisted payments information from the store (async version).
///
/// Uses parallel async reads to improve performance with remote stores like VSS.
pub(crate) async fn read_payments_async<L: Deref + Clone + Send + Sync + 'static>(
	kv_store: Arc<DynStore>, logger: L,
) -> Result<Vec<PaymentDetails>, std::io::Error>
where
	L::Target: LdkLogger,
{
	// First, list all payment keys (single round trip) - spawn_blocking for sync operation
	let kv_store_list = Arc::clone(&kv_store);
	let keys = tokio::task::spawn_blocking(move || {
		KVStoreSync::list(
			&*kv_store_list,
			PAYMENT_INFO_PERSISTENCE_PRIMARY_NAMESPACE,
			PAYMENT_INFO_PERSISTENCE_SECONDARY_NAMESPACE,
		)
	})
	.await
	.map_err(|e| {
		std::io::Error::new(std::io::ErrorKind::Other, format!("Task join error: {}", e))
	})??;

	if keys.is_empty() {
		return Ok(Vec::new());
	}

	// Execute all reads in parallel using JoinSet
	let mut join_set: JoinSet<Result<PaymentDetails, std::io::Error>> = JoinSet::new();

	for key in keys {
		let store = Arc::clone(&kv_store);
		let log = logger.clone();
		join_set.spawn(async move {
			let data = KVStore::read(
				&*store,
				PAYMENT_INFO_PERSISTENCE_PRIMARY_NAMESPACE,
				PAYMENT_INFO_PERSISTENCE_SECONDARY_NAMESPACE,
				&key,
			)
			.await?;
			let mut reader = Cursor::new(data);
			PaymentDetails::read(&mut reader).map_err(|e| {
				log_error!(log, "Failed to deserialize PaymentDetails for key {}: {}", key, e);
				std::io::Error::new(
					std::io::ErrorKind::InvalidData,
					"Failed to deserialize PaymentDetails",
				)
			})
		});
	}

	let mut payments = Vec::with_capacity(join_set.len());
	while let Some(result) = join_set.join_next().await {
		match result {
			Ok(Ok(payment)) => payments.push(payment),
			Ok(Err(e)) => return Err(e),
			Err(e) => {
				return Err(std::io::Error::new(
					std::io::ErrorKind::Other,
					format!("Task join error: {}", e),
				))
			},
		}
	}
	Ok(payments)
}

pub(crate) fn read_node_metrics<L: Deref>(
	kv_store: Arc<DynStore>, logger: L,
) -> Result<NodeMetrics, std::io::Error>
where
	L::Target: LdkLogger,
{
	let mut reader = Cursor::new(KVStoreSync::read(
		&*kv_store,
		NODE_METRICS_PRIMARY_NAMESPACE,
		NODE_METRICS_SECONDARY_NAMESPACE,
		NODE_METRICS_KEY,
	)?);
	NodeMetrics::read(&mut reader).map_err(|e| {
		log_error!(logger, "Failed to deserialize NodeMetrics: {}", e);
		std::io::Error::new(std::io::ErrorKind::InvalidData, "Failed to deserialize NodeMetrics")
	})
}

pub(crate) fn write_node_metrics<L: Deref>(
	node_metrics: &NodeMetrics, kv_store: Arc<DynStore>, logger: L,
) -> Result<(), Error>
where
	L::Target: LdkLogger,
{
	let data = node_metrics.encode();
	KVStoreSync::write(
		&*kv_store,
		NODE_METRICS_PRIMARY_NAMESPACE,
		NODE_METRICS_SECONDARY_NAMESPACE,
		NODE_METRICS_KEY,
		data,
	)
	.map_err(|e| {
		log_error!(
			logger,
			"Writing data to key {}/{}/{} failed due to: {}",
			NODE_METRICS_PRIMARY_NAMESPACE,
			NODE_METRICS_SECONDARY_NAMESPACE,
			NODE_METRICS_KEY,
			e
		);
		Error::PersistenceFailed
	})
}

pub(crate) fn is_valid_kvstore_str(key: &str) -> bool {
	key.len() <= KVSTORE_NAMESPACE_KEY_MAX_LEN
		&& key.chars().all(|c| KVSTORE_NAMESPACE_KEY_ALPHABET.contains(c))
}

pub(crate) fn check_namespace_key_validity(
	primary_namespace: &str, secondary_namespace: &str, key: Option<&str>, operation: &str,
) -> Result<(), std::io::Error> {
	if let Some(key) = key {
		if key.is_empty() {
			debug_assert!(
				false,
				"Failed to {} {}/{}/{}: key may not be empty.",
				operation,
				PrintableString(primary_namespace),
				PrintableString(secondary_namespace),
				PrintableString(key)
			);
			let msg = format!(
				"Failed to {} {}/{}/{}: key may not be empty.",
				operation,
				PrintableString(primary_namespace),
				PrintableString(secondary_namespace),
				PrintableString(key)
			);
			return Err(std::io::Error::new(std::io::ErrorKind::Other, msg));
		}

		if primary_namespace.is_empty() && !secondary_namespace.is_empty() {
			debug_assert!(false,
				"Failed to {} {}/{}/{}: primary namespace may not be empty if a non-empty secondary namespace is given.",
				operation,
				PrintableString(primary_namespace), PrintableString(secondary_namespace), PrintableString(key));
			let msg = format!(
				"Failed to {} {}/{}/{}: primary namespace may not be empty if a non-empty secondary namespace is given.", operation,
				PrintableString(primary_namespace), PrintableString(secondary_namespace), PrintableString(key));
			return Err(std::io::Error::new(std::io::ErrorKind::Other, msg));
		}

		if !is_valid_kvstore_str(primary_namespace)
			|| !is_valid_kvstore_str(secondary_namespace)
			|| !is_valid_kvstore_str(key)
		{
			debug_assert!(
				false,
				"Failed to {} {}/{}/{}: primary namespace, secondary namespace, and key must be valid.",
				operation,
				PrintableString(primary_namespace),
				PrintableString(secondary_namespace),
				PrintableString(key)
			);
			let msg = format!(
				"Failed to {} {}/{}/{}: primary namespace, secondary namespace, and key must be valid.",
				operation,
				PrintableString(primary_namespace),
				PrintableString(secondary_namespace),
				PrintableString(key)
			);
			return Err(std::io::Error::new(std::io::ErrorKind::Other, msg));
		}
	} else {
		if primary_namespace.is_empty() && !secondary_namespace.is_empty() {
			debug_assert!(false,
				"Failed to {} {}/{}: primary namespace may not be empty if a non-empty secondary namespace is given.",
				operation, PrintableString(primary_namespace), PrintableString(secondary_namespace));
			let msg = format!(
				"Failed to {} {}/{}: primary namespace may not be empty if a non-empty secondary namespace is given.",
				operation, PrintableString(primary_namespace), PrintableString(secondary_namespace));
			return Err(std::io::Error::new(std::io::ErrorKind::Other, msg));
		}
		if !is_valid_kvstore_str(primary_namespace) || !is_valid_kvstore_str(secondary_namespace) {
			debug_assert!(
				false,
				"Failed to {} {}/{}: primary namespace and secondary namespace must be valid.",
				operation,
				PrintableString(primary_namespace),
				PrintableString(secondary_namespace)
			);
			let msg = format!(
				"Failed to {} {}/{}: primary namespace and secondary namespace must be valid.",
				operation,
				PrintableString(primary_namespace),
				PrintableString(secondary_namespace)
			);
			return Err(std::io::Error::new(std::io::ErrorKind::Other, msg));
		}
	}

	Ok(())
}

macro_rules! impl_read_write_change_set_type {
	(
		$read_name:ident,
		$write_name:ident,
		$change_set_type:ty,
		$primary_namespace:expr,
		$secondary_namespace:expr,
		$key:expr
	) => {
		pub(crate) fn $read_name<L: Deref>(
			kv_store: Arc<DynStore>, logger: L, wallet_account: crate::config::OnchainWalletAccount,
		) -> Result<Option<$change_set_type>, std::io::Error>
		where
			L::Target: LdkLogger,
		{
			let suffix = wallet_account.storage_suffix();
			let secondary_namespace = if $secondary_namespace.is_empty() {
				suffix
			} else {
				format!("{}/{}", $secondary_namespace, suffix)
			};
			let bytes =
				match KVStoreSync::read(&*kv_store, $primary_namespace, &secondary_namespace, $key)
				{
					Ok(bytes) => bytes,
					Err(e) => {
						if e.kind() == lightning::io::ErrorKind::NotFound {
							// Fallback: try the un-namespaced key for pre-multi-wallet data.
							if wallet_account.address_type
								== crate::config::AddressType::NativeSegwit
								&& wallet_account.account_index == 0
							{
								match KVStoreSync::read(
									&*kv_store,
									$primary_namespace,
									$secondary_namespace,
									$key,
								) {
									Ok(bytes) => bytes,
									Err(e2) => {
										if e2.kind() == lightning::io::ErrorKind::NotFound {
											return Ok(None);
										} else {
											log_error!(
												logger,
												"Reading legacy data from key {}/{}/{} failed due to: {}",
												$primary_namespace,
												$secondary_namespace,
												$key,
												e2
											);
											return Err(e2.into());
										}
									},
								}
							} else {
								return Ok(None);
							}
						} else {
							log_error!(
								logger,
								"Reading data from key {}/{}/{} failed due to: {}",
								$primary_namespace,
								secondary_namespace,
								$key,
								e
							);
							return Err(e.into());
						}
					},
				};

			let mut reader = Cursor::new(bytes);
			let res: Result<ChangeSetDeserWrapper<$change_set_type>, DecodeError> =
				Readable::read(&mut reader);
			match res {
				Ok(res) => Ok(Some(res.0)),
				Err(e) => {
					log_error!(logger, "Failed to deserialize BDK wallet field: {}", e);
					Err(std::io::Error::new(
						std::io::ErrorKind::InvalidData,
						"Failed to deserialize BDK wallet field",
					))
				},
			}
		}

		pub(crate) fn $write_name<L: Deref>(
			value: &$change_set_type, kv_store: Arc<DynStore>, logger: L,
			wallet_account: crate::config::OnchainWalletAccount,
		) -> Result<(), std::io::Error>
		where
			L::Target: LdkLogger,
		{
			let suffix = wallet_account.storage_suffix();
			let secondary_namespace = if $secondary_namespace.is_empty() {
				suffix
			} else {
				format!("{}/{}", $secondary_namespace, suffix)
			};
			let data = ChangeSetSerWrapper(value).encode();
			KVStoreSync::write(&*kv_store, $primary_namespace, &secondary_namespace, $key, data)
				.map_err(|e| {
					log_error!(
						logger,
						"Writing data to key {}/{}/{} failed due to: {}",
						$primary_namespace,
						secondary_namespace,
						$key,
						e
					);
					e.into()
				})
		}
	};
}

impl_read_write_change_set_type!(
	read_bdk_wallet_descriptor,
	write_bdk_wallet_descriptor,
	Descriptor<DescriptorPublicKey>,
	BDK_WALLET_DESCRIPTOR_PRIMARY_NAMESPACE,
	BDK_WALLET_DESCRIPTOR_SECONDARY_NAMESPACE,
	BDK_WALLET_DESCRIPTOR_KEY
);

impl_read_write_change_set_type!(
	read_bdk_wallet_change_descriptor,
	write_bdk_wallet_change_descriptor,
	Descriptor<DescriptorPublicKey>,
	BDK_WALLET_CHANGE_DESCRIPTOR_PRIMARY_NAMESPACE,
	BDK_WALLET_CHANGE_DESCRIPTOR_SECONDARY_NAMESPACE,
	BDK_WALLET_CHANGE_DESCRIPTOR_KEY
);

impl_read_write_change_set_type!(
	read_bdk_wallet_network,
	write_bdk_wallet_network,
	Network,
	BDK_WALLET_NETWORK_PRIMARY_NAMESPACE,
	BDK_WALLET_NETWORK_SECONDARY_NAMESPACE,
	BDK_WALLET_NETWORK_KEY
);

impl_read_write_change_set_type!(
	read_bdk_wallet_local_chain,
	write_bdk_wallet_local_chain,
	BdkLocalChainChangeSet,
	BDK_WALLET_LOCAL_CHAIN_PRIMARY_NAMESPACE,
	BDK_WALLET_LOCAL_CHAIN_SECONDARY_NAMESPACE,
	BDK_WALLET_LOCAL_CHAIN_KEY
);

impl_read_write_change_set_type!(
	read_bdk_wallet_tx_graph,
	write_bdk_wallet_tx_graph,
	BdkTxGraphChangeSet<ConfirmationBlockTime>,
	BDK_WALLET_TX_GRAPH_PRIMARY_NAMESPACE,
	BDK_WALLET_TX_GRAPH_SECONDARY_NAMESPACE,
	BDK_WALLET_TX_GRAPH_KEY
);

impl_read_write_change_set_type!(
	read_bdk_wallet_indexer,
	write_bdk_wallet_indexer,
	BdkIndexerChangeSet,
	BDK_WALLET_INDEXER_PRIMARY_NAMESPACE,
	BDK_WALLET_INDEXER_SECONDARY_NAMESPACE,
	BDK_WALLET_INDEXER_KEY
);

// Reads the full BdkWalletChangeSet or returns default fields.
//
// The six keys are independent, so they are read concurrently: on a remote store each read is a
// round trip (~285 ms on mobile, #152), and six of them in sequence made up most of a wallet's
// load time. Each key keeps its own
// legacy fallback. The results are evaluated in the order the sequential version read them, so a
// missing descriptor still yields `None` before any later key's error is considered, and any
// error other than a missing key fails the load: treating it as missing would create a new
// wallet over the stored one.
pub(crate) fn read_bdk_wallet_change_set(
	kv_store: Arc<DynStore>, logger: Arc<Logger>,
	wallet_account: crate::config::OnchainWalletAccount,
) -> Result<Option<BdkWalletChangeSet>, std::io::Error> {
	let (descriptor, change_descriptor, network, local_chain, tx_graph, indexer) =
		std::thread::scope(|scope| {
			let descriptor = spawn_read(scope, || {
				read_bdk_wallet_descriptor(
					Arc::clone(&kv_store),
					Arc::clone(&logger),
					wallet_account,
				)
			});
			let change_descriptor = spawn_read(scope, || {
				read_bdk_wallet_change_descriptor(
					Arc::clone(&kv_store),
					Arc::clone(&logger),
					wallet_account,
				)
			});
			let network = spawn_read(scope, || {
				read_bdk_wallet_network(Arc::clone(&kv_store), Arc::clone(&logger), wallet_account)
			});
			let local_chain = spawn_read(scope, || {
				read_bdk_wallet_local_chain(
					Arc::clone(&kv_store),
					Arc::clone(&logger),
					wallet_account,
				)
			});
			let tx_graph = spawn_read(scope, || {
				read_bdk_wallet_tx_graph(Arc::clone(&kv_store), Arc::clone(&logger), wallet_account)
			});
			let indexer = spawn_read(scope, || {
				read_bdk_wallet_indexer(Arc::clone(&kv_store), Arc::clone(&logger), wallet_account)
			});
			(
				join_read(descriptor),
				join_read(change_descriptor),
				join_read(network),
				join_read(local_chain),
				join_read(tx_graph),
				join_read(indexer),
			)
		});

	let mut change_set = BdkWalletChangeSet::default();

	// We require a descriptor, change_descriptor and network, and return `None` to signal
	// creation of a new wallet otherwise.
	match descriptor? {
		Some(descriptor) => change_set.descriptor = Some(descriptor),
		None => return Ok(None),
	}
	match change_descriptor? {
		Some(change_descriptor) => change_set.change_descriptor = Some(change_descriptor),
		None => return Ok(None),
	}
	match network? {
		Some(network) => change_set.network = Some(network),
		None => return Ok(None),
	}

	if let Some(local_chain) = local_chain? {
		change_set.local_chain = local_chain;
	}
	if let Some(tx_graph) = tx_graph? {
		change_set.tx_graph = tx_graph;
	}
	if let Some(indexer) = indexer? {
		change_set.indexer = indexer;
	}
	Ok(Some(change_set))
}

// Spawns one key's read. Failing to start the thread is an error, not a panic, like a read error.
fn spawn_read<'scope, T: Send + 'scope>(
	scope: &'scope std::thread::Scope<'scope, '_>,
	read: impl FnOnce() -> Result<Option<T>, std::io::Error> + Send + 'scope,
) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, Result<Option<T>, std::io::Error>>> {
	std::thread::Builder::new().name("ldk-wallet-read".to_string()).spawn_scoped(scope, read)
}

fn join_read<T>(
	handle: std::io::Result<std::thread::ScopedJoinHandle<'_, Result<Option<T>, std::io::Error>>>,
) -> Result<Option<T>, std::io::Error> {
	handle?.join().unwrap_or_else(|_| {
		Err(std::io::Error::new(std::io::ErrorKind::Other, "BDK wallet read thread panicked"))
	})
}

#[cfg(test)]
mod tests {
	use std::future::Future;
	use std::pin::Pin;
	use std::sync::atomic::{AtomicUsize, Ordering};

	use bdk_chain::DescriptorExt;
	use lightning::sign::KeysManager as LdkKeysManager;

	use super::*;
	use crate::io::test_utils::{random_storage_path, InMemoryStore};

	#[tokio::test]
	async fn legacy_external_scores_cache_is_removed_once_and_nothing_else() {
		let store: Arc<DynStore> = Arc::new(InMemoryStore::new());
		let logger = Arc::new(Logger::new_log_facade());
		let dir = random_storage_path();
		let dir = dir.to_str().unwrap();
		let node_id = test_node_id(2);
		let marker = legacy_external_pathfinding_scores_cache_removed_marker(dir, &node_id);
		let (primary, secondary) =
			(SCORER_PERSISTENCE_PRIMARY_NAMESPACE, SCORER_PERSISTENCE_SECONDARY_NAMESPACE);
		let scorer_key = lightning::util::persist::SCORER_PERSISTENCE_KEY;
		let legacy_key = LEGACY_EXTERNAL_PATHFINDING_SCORES_CACHE_KEY;
		KVStore::write(&*store, primary, secondary, legacy_key, vec![1; 8]).await.unwrap();
		KVStore::write(&*store, primary, secondary, scorer_key, vec![2; 8]).await.unwrap();

		let remove = || {
			remove_legacy_external_pathfinding_scores_cache(
				Arc::clone(&store),
				dir,
				&node_id,
				Arc::clone(&logger),
			)
		};
		assert!(!marker.exists());
		remove().await;
		let read = KVStore::read(&*store, primary, secondary, legacy_key).await;
		assert_eq!(read.unwrap_err().kind(), lightning::io::ErrorKind::NotFound);
		assert!(marker.exists());
		// The node's own scorer stays.
		let scorer = KVStore::read(&*store, primary, secondary, scorer_key).await;
		assert_eq!(scorer.unwrap(), vec![2; 8]);

		// Later starts leave the store alone, whatever it holds by then.
		KVStore::write(&*store, primary, secondary, legacy_key, vec![3; 8]).await.unwrap();
		remove().await;
		let read = KVStore::read(&*store, primary, secondary, legacy_key).await;
		assert_eq!(read.unwrap(), vec![3; 8]);

		// Without the marker, e.g. after a restore, the removal is made again; a key that is
		// already gone, e.g. after the app's own reset, is fine.
		fs::remove_file(&marker).unwrap();
		remove().await;
		fs::remove_file(&marker).unwrap();
		remove().await;
		let read = KVStore::read(&*store, primary, secondary, legacy_key).await;
		assert_eq!(read.unwrap_err().kind(), lightning::io::ErrorKind::NotFound);
		assert!(marker.exists());

		// Another wallet in the same directory has a store of its own, and gets its own removal.
		let other_store: Arc<DynStore> = Arc::new(InMemoryStore::new());
		let other_node_id = test_node_id(3);
		KVStore::write(&*other_store, primary, secondary, legacy_key, vec![4; 8]).await.unwrap();
		remove_legacy_external_pathfinding_scores_cache(
			Arc::clone(&other_store),
			dir,
			&other_node_id,
			Arc::clone(&logger),
		)
		.await;
		let read = KVStore::read(&*other_store, primary, secondary, legacy_key).await;
		assert_eq!(read.unwrap_err().kind(), lightning::io::ErrorKind::NotFound);
		assert!(
			legacy_external_pathfinding_scores_cache_removed_marker(dir, &other_node_id).exists()
		);
		fs::remove_dir_all(dir).unwrap();
	}

	fn test_node_id(byte: u8) -> PublicKey {
		let secret_key = bitcoin::secp256k1::SecretKey::from_slice(&[byte; 32]).unwrap();
		PublicKey::from_secret_key(&Secp256k1::new(), &secret_key)
	}

	#[tokio::test]
	async fn failed_legacy_external_scores_cache_removal_is_tried_again() {
		let store: Arc<DynStore> = Arc::new(FailingRemoveStore(InMemoryStore::new()));
		let logger = Arc::new(Logger::new_log_facade());
		let dir = random_storage_path();
		let dir = dir.to_str().unwrap();
		let node_id = test_node_id(2);
		let marker = legacy_external_pathfinding_scores_cache_removed_marker(dir, &node_id);

		remove_legacy_external_pathfinding_scores_cache(store, dir, &node_id, logger).await;
		assert!(!marker.exists());
	}

	struct FailingRemoveStore(InMemoryStore);

	impl KVStore for FailingRemoveStore {
		fn read(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
		) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, lightning::io::Error>> + 'static + Send>>
		{
			KVStore::read(&self.0, primary_namespace, secondary_namespace, key)
		}

		fn write(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
		) -> Pin<Box<dyn Future<Output = Result<(), lightning::io::Error>> + 'static + Send>> {
			KVStore::write(&self.0, primary_namespace, secondary_namespace, key, buf)
		}

		fn remove(
			&self, _primary_namespace: &str, _secondary_namespace: &str, _key: &str, _lazy: bool,
		) -> Pin<Box<dyn Future<Output = Result<(), lightning::io::Error>> + 'static + Send>> {
			Box::pin(async {
				Err(lightning::io::Error::new(lightning::io::ErrorKind::Other, "store unreachable"))
			})
		}

		fn list(
			&self, primary_namespace: &str, secondary_namespace: &str,
		) -> Pin<Box<dyn Future<Output = Result<Vec<String>, lightning::io::Error>> + 'static + Send>>
		{
			KVStore::list(&self.0, primary_namespace, secondary_namespace)
		}
	}

	impl KVStoreSync for FailingRemoveStore {
		fn read(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
		) -> Result<Vec<u8>, lightning::io::Error> {
			KVStoreSync::read(&self.0, primary_namespace, secondary_namespace, key)
		}

		fn write(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
		) -> Result<(), lightning::io::Error> {
			KVStoreSync::write(&self.0, primary_namespace, secondary_namespace, key, buf)
		}

		fn remove(
			&self, _primary_namespace: &str, _secondary_namespace: &str, _key: &str, _lazy: bool,
		) -> Result<(), lightning::io::Error> {
			Err(lightning::io::Error::new(lightning::io::ErrorKind::Other, "store unreachable"))
		}

		fn list(
			&self, primary_namespace: &str, secondary_namespace: &str,
		) -> Result<Vec<String>, lightning::io::Error> {
			KVStoreSync::list(&self.0, primary_namespace, secondary_namespace)
		}
	}

	#[test]
	fn mnemonic_to_entropy_to_mnemonic() {
		// Test default (24 words)
		let mnemonic = generate_entropy_mnemonic(None);
		let entropy = mnemonic.to_entropy();
		assert_eq!(mnemonic, Mnemonic::from_entropy(&entropy).unwrap());
		assert_eq!(mnemonic.word_count(), 24);

		// Test with different word counts
		let word_counts = [
			WordCount::Words12,
			WordCount::Words15,
			WordCount::Words18,
			WordCount::Words21,
			WordCount::Words24,
		];

		for word_count in word_counts {
			let mnemonic = generate_entropy_mnemonic(Some(word_count));
			let entropy = mnemonic.to_entropy();
			assert_eq!(mnemonic, Mnemonic::from_entropy(&entropy).unwrap());

			// Verify expected word count
			let expected_words = match word_count {
				WordCount::Words12 => 12,
				WordCount::Words15 => 15,
				WordCount::Words18 => 18,
				WordCount::Words21 => 21,
				WordCount::Words24 => 24,
			};
			assert_eq!(mnemonic.word_count(), expected_words);
		}
	}

	#[test]
	fn derive_node_secret_matches_keys_manager() {
		// Standard test mnemonic (BIP39 test vector)
		let mnemonic =
			"abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

		// Derive using our function
		let derived_secret = derive_node_secret_from_mnemonic(mnemonic.to_string(), None).unwrap();

		// Derive using LDK's KeysManager (same flow as Builder)
		let parsed = Mnemonic::parse(mnemonic).unwrap();
		let seed = parsed.to_seed("");
		let xpriv = Xpriv::new_master(Network::Bitcoin, &seed).unwrap();
		let ldk_seed: [u8; 32] = xpriv.private_key.secret_bytes();

		let keys_manager = LdkKeysManager::new(&ldk_seed, 0, 0, false);
		let expected_secret = keys_manager.get_node_secret_key();

		assert_eq!(derived_secret, expected_secret.secret_bytes().to_vec());
	}

	#[test]
	fn derive_node_secret_with_passphrase() {
		let mnemonic =
			"abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
		let passphrase = Some("test_passphrase".to_string());

		let derived_secret =
			derive_node_secret_from_mnemonic(mnemonic.to_string(), passphrase).unwrap();

		let parsed = Mnemonic::parse(mnemonic).unwrap();
		let seed = parsed.to_seed("test_passphrase");
		let xpriv = Xpriv::new_master(Network::Bitcoin, &seed).unwrap();
		let ldk_seed: [u8; 32] = xpriv.private_key.secret_bytes();

		let keys_manager = LdkKeysManager::new(&ldk_seed, 0, 0, false);
		let expected_secret = keys_manager.get_node_secret_key();

		assert_eq!(derived_secret, expected_secret.secret_bytes().to_vec());
	}

	const TEST_DESCRIPTOR: &str = "wpkh(tpubD6NzVbkrYhZ4XgiXtGrdW5XDAPFCL9h7we1vwNCpn8tGbBcgfVYjXyhWo4E1xkh56hjod1RhGjxbaTLV3X4FyWuejifB9jusQ46QzG87VKp/0/*)";
	const TEST_CHANGE_DESCRIPTOR: &str = "wpkh(tpubD6NzVbkrYhZ4XgiXtGrdW5XDAPFCL9h7we1vwNCpn8tGbBcgfVYjXyhWo4E1xkh56hjod1RhGjxbaTLV3X4FyWuejifB9jusQ46QzG87VKp/1/*)";

	fn test_descriptor(s: &str) -> Descriptor<DescriptorPublicKey> {
		s.parse().unwrap()
	}

	fn write_required_wallet_keys(
		store: &Arc<DynStore>, logger: &Arc<Logger>, account: crate::config::OnchainWalletAccount,
	) {
		write_bdk_wallet_descriptor(
			&test_descriptor(TEST_DESCRIPTOR),
			Arc::clone(store),
			Arc::clone(logger),
			account,
		)
		.unwrap();
		write_bdk_wallet_change_descriptor(
			&test_descriptor(TEST_CHANGE_DESCRIPTOR),
			Arc::clone(store),
			Arc::clone(logger),
			account,
		)
		.unwrap();
		write_bdk_wallet_network(&Network::Regtest, Arc::clone(store), Arc::clone(logger), account)
			.unwrap();
	}

	#[test]
	fn wallet_change_set_reads_every_key() {
		let store: Arc<DynStore> = Arc::new(InMemoryStore::new());
		let logger = Arc::new(Logger::new_log_facade());
		let account = crate::config::OnchainWalletAccount {
			address_type: crate::config::AddressType::Taproot,
			account_index: 2,
		};
		write_required_wallet_keys(&store, &logger, account);
		let mut indexer = BdkIndexerChangeSet::default();
		indexer.last_revealed.insert(test_descriptor(TEST_DESCRIPTOR).descriptor_id(), 7);
		write_bdk_wallet_indexer(&indexer, Arc::clone(&store), Arc::clone(&logger), account)
			.unwrap();

		let change_set = read_bdk_wallet_change_set(Arc::clone(&store), logger, account)
			.unwrap()
			.expect("stored wallet is loaded");
		assert_eq!(change_set.descriptor, Some(test_descriptor(TEST_DESCRIPTOR)));
		assert_eq!(change_set.change_descriptor, Some(test_descriptor(TEST_CHANGE_DESCRIPTOR)));
		assert_eq!(change_set.network, Some(Network::Regtest));
		assert_eq!(change_set.indexer, indexer);
		assert_eq!(change_set.tx_graph, BdkTxGraphChangeSet::default());
		assert_eq!(change_set.local_chain, BdkLocalChainChangeSet::default());
	}

	#[test]
	fn wallet_change_set_reads_legacy_keys_for_the_primary_wallet() {
		let store: Arc<DynStore> = Arc::new(InMemoryStore::new());
		let logger = Arc::new(Logger::new_log_facade());
		let primary = crate::config::OnchainWalletAccount::account_zero(
			crate::config::AddressType::NativeSegwit,
		);
		let (ns, key) = (BDK_WALLET_DESCRIPTOR_PRIMARY_NAMESPACE, BDK_WALLET_DESCRIPTOR_KEY);
		let encode = |d: &str| ChangeSetSerWrapper(&test_descriptor(d)).encode();
		KVStoreSync::write(&*store, ns, "", key, encode(TEST_DESCRIPTOR)).unwrap();
		KVStoreSync::write(
			&*store,
			ns,
			"",
			BDK_WALLET_CHANGE_DESCRIPTOR_KEY,
			encode(TEST_CHANGE_DESCRIPTOR),
		)
		.unwrap();
		KVStoreSync::write(
			&*store,
			ns,
			"",
			BDK_WALLET_NETWORK_KEY,
			ChangeSetSerWrapper(&Network::Regtest).encode(),
		)
		.unwrap();

		let change_set =
			read_bdk_wallet_change_set(Arc::clone(&store), Arc::clone(&logger), primary)
				.unwrap()
				.expect("legacy wallet is loaded");
		assert_eq!(change_set.descriptor, Some(test_descriptor(TEST_DESCRIPTOR)));
		assert_eq!(change_set.change_descriptor, Some(test_descriptor(TEST_CHANGE_DESCRIPTOR)));
		assert_eq!(change_set.network, Some(Network::Regtest));

		// Other accounts never read the un-namespaced keys.
		let other =
			crate::config::OnchainWalletAccount::account_zero(crate::config::AddressType::Taproot);
		assert!(read_bdk_wallet_change_set(store, logger, other).unwrap().is_none());
	}

	#[test]
	fn missing_descriptor_means_new_wallet_even_if_a_later_read_fails() {
		let store: Arc<DynStore> = Arc::new(FailingReadStore {
			inner: InMemoryStore::new(),
			key: BDK_WALLET_INDEXER_KEY,
			panic: false,
		});
		let logger = Arc::new(Logger::new_log_facade());
		let account =
			crate::config::OnchainWalletAccount::account_zero(crate::config::AddressType::Taproot);
		assert!(read_bdk_wallet_change_set(store, logger, account).unwrap().is_none());
	}

	#[test]
	fn failed_read_of_any_key_fails_the_load() {
		// A read error must never be taken for a missing key: the wallet would be recreated
		// with an empty indexer and reuse addresses.
		for failing_key in [
			BDK_WALLET_DESCRIPTOR_KEY,
			BDK_WALLET_CHANGE_DESCRIPTOR_KEY,
			BDK_WALLET_LOCAL_CHAIN_KEY,
			BDK_WALLET_TX_GRAPH_KEY,
			BDK_WALLET_INDEXER_KEY,
			BDK_WALLET_NETWORK_KEY,
		] {
			let store: Arc<DynStore> = Arc::new(FailingReadStore {
				inner: InMemoryStore::new(),
				key: failing_key,
				panic: false,
			});
			let logger = Arc::new(Logger::new_log_facade());
			let account = crate::config::OnchainWalletAccount::account_zero(
				crate::config::AddressType::Taproot,
			);
			write_required_wallet_keys(&store, &logger, account);
			let err = read_bdk_wallet_change_set(store, logger, account).unwrap_err();
			assert_eq!(err.kind(), std::io::ErrorKind::Other, "{}", failing_key);
		}
	}

	#[test]
	fn panicking_read_fails_the_load() {
		let store: Arc<DynStore> = Arc::new(FailingReadStore {
			inner: InMemoryStore::new(),
			key: BDK_WALLET_INDEXER_KEY,
			panic: true,
		});
		let logger = Arc::new(Logger::new_log_facade());
		let account =
			crate::config::OnchainWalletAccount::account_zero(crate::config::AddressType::Taproot);
		write_required_wallet_keys(&store, &logger, account);
		let err = read_bdk_wallet_change_set(store, logger, account).unwrap_err();
		assert_eq!(err.kind(), std::io::ErrorKind::Other);
	}

	#[test]
	fn wallet_change_set_reads_overlap_on_a_store_like_vss() {
		let store = Arc::new(RuntimeStore::new());
		let logger = Arc::new(Logger::new_log_facade());
		let account =
			crate::config::OnchainWalletAccount::account_zero(crate::config::AddressType::Taproot);
		let dyn_store: Arc<DynStore> = Arc::clone(&store) as Arc<DynStore>;
		write_required_wallet_keys(&dyn_store, &logger, account);

		let change_set = read_bdk_wallet_change_set(dyn_store, logger, account).unwrap();
		assert!(change_set.is_some());
		assert_eq!(store.reads.load(Ordering::SeqCst), 6);
		assert!(store.max_in_flight.load(Ordering::SeqCst) > 1, "reads did not overlap");
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn wallet_change_set_reads_from_a_blocking_task_like_the_builder() {
		let store = Arc::new(RuntimeStore::new());
		let logger = Arc::new(Logger::new_log_facade());
		let account = crate::config::OnchainWalletAccount::account_zero(
			crate::config::AddressType::NativeSegwit,
		);
		let dyn_store: Arc<DynStore> = Arc::clone(&store) as Arc<DynStore>;
		write_required_wallet_keys(&dyn_store, &logger, account);
		let change_set = tokio::task::spawn_blocking(move || {
			read_bdk_wallet_change_set(dyn_store, logger, account)
		})
		.await
		.unwrap()
		.unwrap();
		assert!(change_set.is_some());
		// The store lives on into this async context; drop its runtime off it.
		tokio::task::spawn_blocking(move || drop(store)).await.unwrap();
	}

	/// Reads like `VssStore`: `block_in_place`, then a task on the store's own runtime that takes
	/// a while. Counts reads and how many were in flight at once.
	struct RuntimeStore {
		inner: InMemoryStore,
		runtime: tokio::runtime::Runtime,
		reads: AtomicUsize,
		in_flight: Arc<AtomicUsize>,
		max_in_flight: Arc<AtomicUsize>,
	}

	impl RuntimeStore {
		fn new() -> Self {
			let runtime = tokio::runtime::Builder::new_multi_thread()
				.worker_threads(2)
				.enable_time()
				.build()
				.unwrap();
			Self {
				inner: InMemoryStore::new(),
				runtime,
				reads: AtomicUsize::new(0),
				in_flight: Arc::new(AtomicUsize::new(0)),
				max_in_flight: Arc::new(AtomicUsize::new(0)),
			}
		}
	}

	impl KVStore for RuntimeStore {
		fn read(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
		) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, lightning::io::Error>> + 'static + Send>>
		{
			KVStore::read(&self.inner, primary_namespace, secondary_namespace, key)
		}

		fn write(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
		) -> Pin<Box<dyn Future<Output = Result<(), lightning::io::Error>> + 'static + Send>> {
			KVStore::write(&self.inner, primary_namespace, secondary_namespace, key, buf)
		}

		fn remove(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
		) -> Pin<Box<dyn Future<Output = Result<(), lightning::io::Error>> + 'static + Send>> {
			KVStore::remove(&self.inner, primary_namespace, secondary_namespace, key, lazy)
		}

		fn list(
			&self, primary_namespace: &str, secondary_namespace: &str,
		) -> Pin<Box<dyn Future<Output = Result<Vec<String>, lightning::io::Error>> + 'static + Send>>
		{
			KVStore::list(&self.inner, primary_namespace, secondary_namespace)
		}
	}

	impl KVStoreSync for RuntimeStore {
		fn read(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
		) -> Result<Vec<u8>, lightning::io::Error> {
			self.reads.fetch_add(1, Ordering::SeqCst);
			let result =
				KVStoreSync::read(&self.inner, primary_namespace, secondary_namespace, key);
			let (in_flight, max_in_flight) =
				(Arc::clone(&self.in_flight), Arc::clone(&self.max_in_flight));
			tokio::task::block_in_place(|| {
				let (tx, rx) = std::sync::mpsc::sync_channel(1);
				self.runtime.spawn(async move {
					let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
					max_in_flight.fetch_max(now, Ordering::SeqCst);
					tokio::time::sleep(std::time::Duration::from_millis(200)).await;
					in_flight.fetch_sub(1, Ordering::SeqCst);
					let _ = tx.send(result);
				});
				rx.recv().unwrap()
			})
		}

		fn write(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
		) -> Result<(), lightning::io::Error> {
			KVStoreSync::write(&self.inner, primary_namespace, secondary_namespace, key, buf)
		}

		fn remove(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
		) -> Result<(), lightning::io::Error> {
			KVStoreSync::remove(&self.inner, primary_namespace, secondary_namespace, key, lazy)
		}

		fn list(
			&self, primary_namespace: &str, secondary_namespace: &str,
		) -> Result<Vec<String>, lightning::io::Error> {
			KVStoreSync::list(&self.inner, primary_namespace, secondary_namespace)
		}
	}

	/// Fails every read of one key, in any namespace, with an error other than `NotFound`.
	struct FailingReadStore {
		inner: InMemoryStore,
		key: &'static str,
		// Panics in the sync read instead of returning an error.
		panic: bool,
	}

	impl FailingReadStore {
		fn fail(&self, key: &str) -> Option<lightning::io::Error> {
			(key == self.key).then(|| {
				lightning::io::Error::new(lightning::io::ErrorKind::Other, "store unreachable")
			})
		}
	}

	impl KVStore for FailingReadStore {
		fn read(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
		) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, lightning::io::Error>> + 'static + Send>>
		{
			match self.fail(key) {
				Some(e) => Box::pin(async move { Err(e) }),
				None => KVStore::read(&self.inner, primary_namespace, secondary_namespace, key),
			}
		}

		fn write(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
		) -> Pin<Box<dyn Future<Output = Result<(), lightning::io::Error>> + 'static + Send>> {
			KVStore::write(&self.inner, primary_namespace, secondary_namespace, key, buf)
		}

		fn remove(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
		) -> Pin<Box<dyn Future<Output = Result<(), lightning::io::Error>> + 'static + Send>> {
			KVStore::remove(&self.inner, primary_namespace, secondary_namespace, key, lazy)
		}

		fn list(
			&self, primary_namespace: &str, secondary_namespace: &str,
		) -> Pin<Box<dyn Future<Output = Result<Vec<String>, lightning::io::Error>> + 'static + Send>>
		{
			KVStore::list(&self.inner, primary_namespace, secondary_namespace)
		}
	}

	impl KVStoreSync for FailingReadStore {
		fn read(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
		) -> Result<Vec<u8>, lightning::io::Error> {
			match self.fail(key) {
				Some(_) if self.panic => panic!("store read panicked"),
				Some(e) => Err(e),
				None => KVStoreSync::read(&self.inner, primary_namespace, secondary_namespace, key),
			}
		}

		fn write(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
		) -> Result<(), lightning::io::Error> {
			KVStoreSync::write(&self.inner, primary_namespace, secondary_namespace, key, buf)
		}

		fn remove(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
		) -> Result<(), lightning::io::Error> {
			KVStoreSync::remove(&self.inner, primary_namespace, secondary_namespace, key, lazy)
		}

		fn list(
			&self, primary_namespace: &str, secondary_namespace: &str,
		) -> Result<Vec<String>, lightning::io::Error> {
			KVStoreSync::list(&self.inner, primary_namespace, secondary_namespace)
		}
	}
}
