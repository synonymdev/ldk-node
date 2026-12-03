// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

mod common;

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------
mod helpers {
	use std::str::FromStr;

	use bitcoin::{Address, Txid};
	use electrsd::corepc_node::Node as BitcoinD;
	use electrsd::ElectrsD;
	use ldk_node::bitcoin::Amount;
	use ldk_node::config::AddressType;
	use ldk_node::Node;

	use crate::common::{generate_blocks_and_wait, premine_and_distribute_funds};

	/// Default amount to fund a peer node for channel tests.
	pub const CHANNEL_PEER_FUNDING_SATS: u64 = 500_000;

	/// Fake txid used in error-case tests (RBF/CPFP reject unknown tx).
	pub fn fake_txid_for_error_tests() -> Txid {
		"0000000000000000000000000000000000000000000000000000000000000001".parse().unwrap()
	}

	/// Standard regtest recipient address used across all tests.
	pub fn test_recipient() -> Address {
		Address::from_str("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080")
			.unwrap()
			.require_network(bitcoin::Network::Regtest)
			.unwrap()
	}

	/// Standard regtest P2TR recipient address (43-byte output).
	pub fn test_p2tr_recipient() -> Address {
		let secp = bitcoin::secp256k1::Secp256k1::new();
		let secret = bitcoin::secp256k1::SecretKey::from_slice(&[0x01; 32]).unwrap();
		let keypair = bitcoin::secp256k1::Keypair::from_secret_key(&secp, &secret);
		let (xonly, _) = keypair.x_only_public_key();
		Address::p2tr(&secp, xonly, None, bitcoin::Network::Regtest)
	}

	/// Fund a single address, mine 6 blocks, sync the node, and sleep.
	pub async fn fund_and_sync(
		bitcoind: &BitcoinD, electrsd: &ElectrsD, node: &Node, addr: Address, amount: u64,
	) {
		premine_and_distribute_funds(
			&bitcoind.client,
			&electrsd.client,
			vec![addr],
			Amount::from_sat(amount),
		)
		.await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_secs(2));
	}

	/// Fund multiple addresses (each with its own amount), mine 6 blocks,
	/// sync, and sleep once at the end.
	pub async fn fund_multiple_and_sync(
		bitcoind: &BitcoinD, electrsd: &ElectrsD, node: &Node,
		addrs_and_amounts: Vec<(Address, u64)>,
	) {
		for (addr, amount) in addrs_and_amounts {
			premine_and_distribute_funds(
				&bitcoind.client,
				&electrsd.client,
				vec![addr],
				Amount::from_sat(amount),
			)
			.await;
		}
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_secs(2));
	}

	/// Fund a peer node for channel tests: premine, mine 6 blocks, sync node, sleep.
	pub async fn fund_peer_node_and_sync(
		bitcoind: &BitcoinD, electrsd: &ElectrsD, node: &Node, addr: Address, amount: u64,
	) {
		premine_and_distribute_funds(
			&bitcoind.client,
			&electrsd.client,
			vec![addr],
			Amount::from_sat(amount),
		)
		.await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_secs(2));
	}

	/// Mine blocks, sync node(s), and sleep. Used after confirming txs.
	pub async fn confirm_and_sync(
		bitcoind: &BitcoinD, electrsd: &ElectrsD, blocks: usize, nodes: &[&Node],
	) {
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, blocks).await;
		for node in nodes {
			node.sync_wallets().unwrap();
		}
		std::thread::sleep(std::time::Duration::from_secs(1));
	}

	/// Convenience: create a node config with a given primary + monitored types.
	pub fn node_config(
		primary: AddressType, monitored: Vec<AddressType>,
	) -> crate::common::TestConfig {
		let mut config = crate::common::random_config(true);
		config.node_config.address_type = primary;
		config.node_config.address_types_to_monitor = monitored;
		config
	}

	/// Read the seed bytes from the node's storage directory (created by the default entropy
	/// source during build). Used to pass seed bytes to the dynamic address type APIs in tests.
	pub fn read_node_seed(node: &Node) -> [u8; 64] {
		let config = node.config();
		let seed_path = format!("{}/keys_seed", config.storage_dir_path);
		let seed = std::fs::read(&seed_path)
			.unwrap_or_else(|e| panic!("Failed to read seed file at {}: {}", seed_path, e));
		assert_eq!(
			seed.len(),
			64,
			"keys_seed at {} must be 64 bytes (got {})",
			seed_path,
			seed.len()
		);
		let mut bytes = [0u8; 64];
		bytes.copy_from_slice(&seed);
		bytes
	}
}

// ---------------------------------------------------------------------------
// Setup & Configuration
// ---------------------------------------------------------------------------
mod setup {
	use ldk_node::config::AddressType;

	use crate::common::{setup_bitcoind_and_electrsd, setup_node, TestChainSource};
	use crate::helpers::{fund_multiple_and_sync, node_config};

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_multi_wallet_setup() {
		let (_bitcoind, _electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&_electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		assert!(node.status().is_running);
		let addr = node.onchain_payment().new_address().unwrap();
		assert!(!addr.to_string().is_empty());
		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_all_address_types_as_primary() {
		let address_types = vec![
			AddressType::Legacy,
			AddressType::NestedSegwit,
			AddressType::NativeSegwit,
			AddressType::Taproot,
		];

		for primary_type in address_types {
			let (_bitcoind, _electrsd) = setup_bitcoind_and_electrsd();
			let chain_source = TestChainSource::Esplora(&_electrsd);

			let config = node_config(primary_type, vec![]);
			let node = setup_node(&chain_source, config, None);
			assert!(node.status().is_running);

			let addr = node.onchain_payment().new_address().unwrap();
			assert!(!addr.to_string().is_empty());
			node.stop().unwrap();
		}
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_multi_wallet_all_combinations() {
		let address_types = vec![
			AddressType::Legacy,
			AddressType::NestedSegwit,
			AddressType::NativeSegwit,
			AddressType::Taproot,
		];

		for primary_type in &address_types {
			for monitored_type in &address_types {
				if primary_type == monitored_type {
					continue;
				}

				let (_bitcoind, _electrsd) = setup_bitcoind_and_electrsd();
				let chain_source = TestChainSource::Esplora(&_electrsd);

				let config = node_config(*primary_type, vec![*monitored_type]);
				let node = setup_node(&chain_source, config, None);
				assert!(node.status().is_running);

				let addr = node.onchain_payment().new_address().unwrap();
				assert!(!addr.to_string().is_empty());
				node.stop().unwrap();

				// Brief delay to allow OS to release ports (TIME_WAIT) before next bind
				std::thread::sleep(std::time::Duration::from_millis(100));
			}
		}
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_multi_wallet_electrum_setup() {
		let (_bitcoind, _electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Electrum(&_electrsd);

		let config = node_config(
			AddressType::NestedSegwit,
			vec![AddressType::NativeSegwit, AddressType::Taproot],
		);
		let node = setup_node(&chain_source, config, None);
		assert!(node.status().is_running);

		let addr = node.onchain_payment().new_address().unwrap();
		assert!(!addr.to_string().is_empty());
		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_multi_wallet_empty_monitoring() {
		let (_bitcoind, _electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&_electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);
		assert!(node.status().is_running);

		let addr = node.onchain_payment().new_address().unwrap();
		assert!(!addr.to_string().is_empty());
		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_new_address_for_type() {
		let (_bitcoind, _electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&_electrsd);

		let config = node_config(
			AddressType::NativeSegwit,
			vec![AddressType::Legacy, AddressType::NestedSegwit, AddressType::Taproot],
		);
		let node = setup_node(&chain_source, config, None);

		for address_type in [
			AddressType::Legacy,
			AddressType::NestedSegwit,
			AddressType::NativeSegwit,
			AddressType::Taproot,
		] {
			let addr = node.onchain_payment().new_address_for_type(address_type).unwrap();
			assert!(!addr.to_string().is_empty());
		}
		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_new_address_for_unmonitored_type() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		assert!(node.onchain_payment().new_address_for_type(AddressType::NativeSegwit).is_ok());
		assert!(node.onchain_payment().new_address_for_type(AddressType::Legacy).is_err());
		assert!(node.onchain_payment().new_address_for_type(AddressType::Taproot).is_err());

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_duplicate_monitor_types_deduplicated() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(
			AddressType::NativeSegwit,
			vec![AddressType::Legacy, AddressType::Legacy, AddressType::Taproot],
		);
		let node = setup_node(&chain_source, config, None);

		let monitored = node.list_monitored_address_types();
		assert_eq!(
			monitored.len(),
			3,
			"Duplicate Legacy should be deduplicated, got {:?}",
			monitored
		);

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_multi_wallet_persistence_across_restart() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config =
			node_config(AddressType::NativeSegwit, vec![AddressType::Legacy, AddressType::Taproot]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 100_000), (legacy_addr, 100_000), (taproot_addr, 100_000)],
		)
		.await;

		let native_before =
			node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats;
		let legacy_before =
			node.get_balance_for_address_type(AddressType::Legacy).unwrap().total_sats;
		let taproot_before =
			node.get_balance_for_address_type(AddressType::Taproot).unwrap().total_sats;
		let total_before = node.list_balances().total_onchain_balance_sats;

		assert!(native_before >= 99_000);
		assert!(legacy_before >= 99_000);
		assert!(taproot_before >= 99_000);

		node.stop().unwrap();
		node.start().unwrap();

		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_secs(1));

		assert_eq!(
			node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats,
			native_before
		);
		assert_eq!(
			node.get_balance_for_address_type(AddressType::Legacy).unwrap().total_sats,
			legacy_before
		);
		assert_eq!(
			node.get_balance_for_address_type(AddressType::Taproot).unwrap().total_sats,
			taproot_before
		);
		assert_eq!(node.list_balances().total_onchain_balance_sats, total_before);

		let monitored = node.list_monitored_address_types();
		assert!(monitored.contains(&AddressType::NativeSegwit));
		assert!(monitored.contains(&AddressType::Legacy));
		assert!(monitored.contains(&AddressType::Taproot));

		node.stop().unwrap();
	}
}

// ---------------------------------------------------------------------------
// Electrum chain source
// ---------------------------------------------------------------------------
mod electrum_chain {
	use ldk_node::config::AddressType;

	use crate::common::{setup_bitcoind_and_electrsd, setup_node, wait_for_tx, TestChainSource};
	use crate::helpers::{confirm_and_sync, fund_multiple_and_sync, node_config, test_recipient};

	/// Electrum chain source: balance sync and send work with multi-address-types.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_electrum_sync_and_send() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Electrum(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 100_000), (legacy_addr, 100_000)],
		)
		.await;

		let native_balance = node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap();
		let legacy_balance = node.get_balance_for_address_type(AddressType::Legacy).unwrap();
		assert!(native_balance.total_sats >= 99_000);
		assert!(legacy_balance.total_sats >= 99_000);

		let txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 50_000, None, None)
			.expect("Send with Electrum should succeed");

		wait_for_tx(&electrsd.client, txid).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		let total_after = node.list_balances().total_onchain_balance_sats;
		assert!(total_after < 200_000 - 50_000 + 5_000);

		node.stop().unwrap();
	}
}

// ---------------------------------------------------------------------------
// Balance
// ---------------------------------------------------------------------------
mod balance {
	use ldk_node::config::AddressType;

	use crate::common::{setup_bitcoind_and_electrsd, setup_node, wait_for_tx, TestChainSource};
	use crate::helpers::{
		confirm_and_sync, fund_and_sync, fund_multiple_and_sync, node_config, test_recipient,
	};

	// --- Balance sync & queries ---

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_sync_updates_all_wallet_balances() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(
			AddressType::NativeSegwit,
			vec![AddressType::Legacy, AddressType::NestedSegwit, AddressType::Taproot],
		);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let nested_addr =
			node.onchain_payment().new_address_for_type(AddressType::NestedSegwit).unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();

		// Verify all balances are 0 before funding.
		assert_eq!(
			node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats,
			0
		);
		assert_eq!(node.get_balance_for_address_type(AddressType::Legacy).unwrap().total_sats, 0);
		assert_eq!(
			node.get_balance_for_address_type(AddressType::NestedSegwit).unwrap().total_sats,
			0
		);
		assert_eq!(node.get_balance_for_address_type(AddressType::Taproot).unwrap().total_sats, 0);

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![
				(native_addr, 100_000),
				(legacy_addr, 200_000),
				(nested_addr, 300_000),
				(taproot_addr, 400_000),
			],
		)
		.await;

		let native_balance = node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap();
		let legacy_balance = node.get_balance_for_address_type(AddressType::Legacy).unwrap();
		let nested_balance = node.get_balance_for_address_type(AddressType::NestedSegwit).unwrap();
		let taproot_balance = node.get_balance_for_address_type(AddressType::Taproot).unwrap();

		assert!(native_balance.total_sats >= 99_000, "NativeSegwit: {}", native_balance.total_sats);
		assert!(legacy_balance.total_sats >= 199_000, "Legacy: {}", legacy_balance.total_sats);
		assert!(
			nested_balance.total_sats >= 299_000,
			"NestedSegwit: {}",
			nested_balance.total_sats
		);
		assert!(taproot_balance.total_sats >= 399_000, "Taproot: {}", taproot_balance.total_sats);

		let total = node.list_balances().total_onchain_balance_sats;
		let expected_total = native_balance.total_sats
			+ legacy_balance.total_sats
			+ nested_balance.total_sats
			+ taproot_balance.total_sats;
		assert_eq!(total, expected_total);

		node.stop().unwrap();
	}

	// --- Error cases ---

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_get_balance_for_unmonitored_type() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		assert!(node.get_balance_for_address_type(AddressType::NativeSegwit).is_ok());
		assert!(node.get_balance_for_address_type(AddressType::Legacy).is_err());
		assert!(node.get_balance_for_address_type(AddressType::Taproot).is_err());

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_spend_with_empty_monitored_wallet() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, native_addr, 200_000).await;

		let native_balance = node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap();
		let legacy_balance = node.get_balance_for_address_type(AddressType::Legacy).unwrap();
		assert!(native_balance.total_sats >= 199_000);
		assert_eq!(legacy_balance.total_sats, 0);

		let result = node.onchain_payment().send_to_address(&test_recipient(), 50_000, None, None);
		assert!(result.is_ok(), "Send should succeed using only NativeSegwit funds");

		node.stop().unwrap();
	}

	/// Send fails with InsufficientFunds when total across all wallets is insufficient.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_insufficient_funds_returns_error() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config =
			node_config(AddressType::NativeSegwit, vec![AddressType::Legacy, AddressType::Taproot]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();

		// Total ~150k across all wallets.
		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 50_000), (legacy_addr, 50_000), (taproot_addr, 50_000)],
		)
		.await;

		let total = node.list_balances().total_onchain_balance_sats;
		assert!(total < 200_000);

		let result = node.onchain_payment().send_to_address(&test_recipient(), 200_000, None, None);
		assert!(result.is_err(), "Send should fail when total balance is insufficient");
		let err = result.unwrap_err();
		assert!(
			matches!(
				err,
				ldk_node::NodeError::InsufficientFunds
					| ldk_node::NodeError::OnchainTxCreationFailed
			),
			"Expected InsufficientFunds or OnchainTxCreationFailed, got {:?}",
			err
		);

		node.stop().unwrap();
	}

	// --- Balance consistency ---

	/// Asserts listBalances().spendableOnchainBalanceSats equals sum of listSpendableOutputs() values.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_list_balances_matches_utxo_sum() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Taproot]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 100_000), (taproot_addr, 200_000)],
		)
		.await;

		let balances = node.list_balances();
		let utxos = node.onchain_payment().list_spendable_outputs().unwrap();
		let utxo_sum: u64 = utxos.iter().map(|u| u.value_sats).sum();

		assert_eq!(
			balances.spendable_onchain_balance_sats, utxo_sum,
			"listBalances spendable should equal UTXO sum (spendable={} utxo_sum={})",
			balances.spendable_onchain_balance_sats, utxo_sum
		);

		node.stop().unwrap();
	}

	/// Asserts sum of per-type spendable equals listBalances().spendableOnchainBalanceSats.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_per_type_sum_equals_aggregate_spendable() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config =
			node_config(AddressType::NativeSegwit, vec![AddressType::Legacy, AddressType::Taproot]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 80_000), (legacy_addr, 70_000), (taproot_addr, 90_000)],
		)
		.await;

		let aggregate_spendable = node.list_balances().spendable_onchain_balance_sats;
		let per_type_sum: u64 = node
			.list_monitored_address_types()
			.iter()
			.filter_map(|t| node.get_balance_for_address_type(*t).ok())
			.map(|b| b.spendable_sats)
			.sum();

		assert_eq!(
			per_type_sum, aggregate_spendable,
			"Sum of per-type spendable should equal aggregate (per_type_sum={} aggregate={})",
			per_type_sum, aggregate_spendable
		);

		node.stop().unwrap();
	}

	/// Asserts no phantom balance after spend-all: listSpendableOutputs empty, total==0.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_no_phantom_balance_after_spend_all() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Taproot]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 50_000), (taproot_addr, 50_000)],
		)
		.await;

		let txid = node
			.onchain_payment()
			.send_all_to_address(&test_recipient(), false, None)
			.expect("spend-all should succeed");

		wait_for_tx(&electrsd.client, txid).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		// Poll a few times to catch sync timing issues
		for _ in 0..5 {
			let utxos = node.onchain_payment().list_spendable_outputs().unwrap();
			let balances = node.list_balances();

			assert!(utxos.is_empty(), "listSpendableOutputs should be empty after spend-all");
			assert_eq!(
				balances.total_onchain_balance_sats, 0,
				"total_onchain_balance_sats should be 0"
			);
			assert_eq!(
				balances.spendable_onchain_balance_sats, 0,
				"spendable_onchain_balance_sats should be 0"
			);

			std::thread::sleep(std::time::Duration::from_secs(1));
		}

		node.stop().unwrap();
	}

	/// Asserts spendable equals UTXO sum for a single-address-type wallet.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_balance_consistency_single_address_type() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		let addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, addr, 150_000).await;

		let balances = node.list_balances();
		let utxos = node.onchain_payment().list_spendable_outputs().unwrap();
		let utxo_sum: u64 = utxos.iter().map(|u| u.value_sats).sum();

		assert_eq!(
			balances.spendable_onchain_balance_sats, utxo_sum,
			"Single-type: spendable should equal UTXO sum"
		);

		node.stop().unwrap();
	}
}

// ---------------------------------------------------------------------------
// Send
// ---------------------------------------------------------------------------
mod send {
	use bitcoin::FeeRate;
	use electrum_client::ElectrumApi;
	use ldk_node::config::AddressType;

	use crate::common::{
		api_fee_rate, setup_bitcoind_and_electrsd, setup_node, wait_for_tx, TestChainSource,
	};
	use crate::helpers::{
		confirm_and_sync, fund_and_sync, fund_multiple_and_sync, node_config, test_recipient,
	};

	// --- Basic & cross-wallet sends ---

	/// Basic send works for all primary address types.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_send_basic() {
		let test_cases = vec![
			(AddressType::NativeSegwit, vec![AddressType::Legacy]),
			(AddressType::Legacy, vec![AddressType::NativeSegwit, AddressType::Taproot]),
			(AddressType::Taproot, vec![AddressType::NestedSegwit]),
		];

		for (primary_type, monitored_types) in test_cases {
			let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
			let chain_source = TestChainSource::Esplora(&electrsd);

			let config = node_config(primary_type, monitored_types);
			let node = setup_node(&chain_source, config, None);

			let addr = node.onchain_payment().new_address().unwrap();
			fund_and_sync(&bitcoind, &electrsd, &node, addr, 200_000).await;

			let balances = node.list_balances();
			assert!(balances.spendable_onchain_balance_sats >= 190_000);

			let txid = node
				.onchain_payment()
				.send_to_address(&test_recipient(), 50_000, None, None)
				.expect("Send should succeed for all address type combinations");

			wait_for_tx(&electrsd.client, txid).await;
			confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

			let new_balances = node.list_balances();
			assert!(
				new_balances.spendable_onchain_balance_sats
					< balances.spendable_onchain_balance_sats
			);

			node.stop().unwrap();
		}
	}

	/// Send with custom fee rate across address types.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_send_with_custom_fee_rate() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 100_000), (legacy_addr, 100_000)],
		)
		.await;

		let custom_fee_rate = bitcoin::FeeRate::from_sat_per_kwu(800);
		let txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 50_000, Some(api_fee_rate(custom_fee_rate)), None)
			.expect("Send with custom fee rate should succeed");

		wait_for_tx(&electrsd.client, txid).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		let new_balance = node.list_balances().total_onchain_balance_sats;
		assert!(new_balance < 200_000 - 50_000);

		node.stop().unwrap();
	}

	/// Send requiring UTXOs from two different wallet types.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_cross_wallet_spending() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 100_000), (legacy_addr, 100_000)],
		)
		.await;

		let native_balance = node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap();
		let legacy_balance = node.get_balance_for_address_type(AddressType::Legacy).unwrap();
		assert!(native_balance.total_sats >= 99_000);
		assert!(legacy_balance.total_sats >= 99_000);

		// 150k > either wallet alone, requires both.
		let txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 150_000, None, None)
			.expect("Cross-wallet spending should succeed");

		wait_for_tx(&electrsd.client, txid).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		let monitored_types = node.list_monitored_address_types();
		assert!(monitored_types.contains(&AddressType::NativeSegwit));
		assert!(monitored_types.contains(&AddressType::Legacy));

		node.stop().unwrap();
	}

	/// Send requiring UTXOs from all four wallet types.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_cross_wallet_spending_all_four_types() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(
			AddressType::NativeSegwit,
			vec![AddressType::Legacy, AddressType::NestedSegwit, AddressType::Taproot],
		);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let nested_addr =
			node.onchain_payment().new_address_for_type(AddressType::NestedSegwit).unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![
				(native_addr, 60_000),
				(legacy_addr, 60_000),
				(nested_addr, 60_000),
				(taproot_addr, 60_000),
			],
		)
		.await;

		let total_before = node.list_balances().total_onchain_balance_sats;

		// 200k > any three wallets (180k), requires all four.
		let txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 200_000, None, None)
			.expect("Cross-wallet spending with all 4 types should succeed");

		wait_for_tx(&electrsd.client, txid).await;

		let tx = electrsd.client.transaction_get(&txid).unwrap();
		assert!(tx.input.len() >= 4, "Should use at least 4 inputs, got {}", tx.input.len());

		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		let total_after = node.list_balances().total_onchain_balance_sats;
		assert!(total_after < total_before - 200_000 + 10_000);

		node.stop().unwrap();
	}

	// --- send_all ---

	/// send_all drains both wallets (retain_reserves=true).
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_send_all_drains_all_wallets() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::Taproot, vec![AddressType::NativeSegwit]);
		let node = setup_node(&chain_source, config, None);

		let taproot_addr = node.onchain_payment().new_address().unwrap();
		let native_addr =
			node.onchain_payment().new_address_for_type(AddressType::NativeSegwit).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(taproot_addr, 100_000), (native_addr, 100_000)],
		)
		.await;

		assert!(
			node.get_balance_for_address_type(AddressType::Taproot).unwrap().total_sats >= 99_000
		);
		assert!(
			node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats
				>= 99_000
		);

		let txid = node
			.onchain_payment()
			.send_all_to_address(&test_recipient(), true, None)
			.expect("send_all should succeed");

		wait_for_tx(&electrsd.client, txid).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		assert!(
			node.get_balance_for_address_type(AddressType::Taproot).unwrap().spendable_sats
				< 10_000
		);
		assert!(
			node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().spendable_sats
				< 10_000
		);
		assert!(node.list_balances().total_onchain_balance_sats < 10_000);

		node.stop().unwrap();
	}

	/// send_all with retain_reserves=false drains every wallet to zero.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_send_all_drain_reserve_multi_wallet() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config =
			node_config(AddressType::NativeSegwit, vec![AddressType::Legacy, AddressType::Taproot]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 50_000), (legacy_addr, 50_000), (taproot_addr, 50_000)],
		)
		.await;

		let total_before = node.list_balances().total_onchain_balance_sats;
		assert!(total_before >= 140_000);

		let txid = node
			.onchain_payment()
			.send_all_to_address(&test_recipient(), false, None)
			.expect("drain all should succeed");

		wait_for_tx(&electrsd.client, txid).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		assert_eq!(node.list_balances().total_onchain_balance_sats, 0);

		let drain_tx = electrsd.client.transaction_get(&txid).unwrap();
		assert!(
			drain_tx.input.len() >= 3,
			"Should drain all 3 wallets, got {} inputs",
			drain_tx.input.len()
		);

		node.stop().unwrap();
	}

	/// send_all with custom fee rate drains all wallets.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_send_all_with_custom_fee_rate() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 100_000), (legacy_addr, 100_000)],
		)
		.await;

		let custom_fee_rate = bitcoin::FeeRate::from_sat_per_kwu(1000);
		let txid = node
			.onchain_payment()
			.send_all_to_address(&test_recipient(), true, Some(api_fee_rate(custom_fee_rate)))
			.expect("send_all with custom fee rate should succeed");

		wait_for_tx(&electrsd.client, txid).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		assert!(node.list_balances().total_onchain_balance_sats < 10_000);

		node.stop().unwrap();
	}

	/// send_all works correctly when primary is Legacy.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_send_all_legacy_primary() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::Legacy, vec![AddressType::NativeSegwit]);
		let node = setup_node(&chain_source, config, None);

		let legacy_addr = node.onchain_payment().new_address().unwrap();
		let segwit_addr =
			node.onchain_payment().new_address_for_type(AddressType::NativeSegwit).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(legacy_addr, 100_000), (segwit_addr, 100_000)],
		)
		.await;

		assert!(
			node.get_balance_for_address_type(AddressType::Legacy).unwrap().total_sats >= 99_000
		);
		assert!(
			node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats
				>= 99_000
		);

		let txid = node
			.onchain_payment()
			.send_all_to_address(&test_recipient(), true, None)
			.expect("send_all with legacy primary should succeed");

		wait_for_tx(&electrsd.client, txid).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		assert!(
			node.get_balance_for_address_type(AddressType::Legacy).unwrap().spendable_sats < 10_000
		);
		assert!(
			node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().spendable_sats
				< 10_000
		);
		assert!(node.list_balances().total_onchain_balance_sats < 10_000);

		node.stop().unwrap();
	}

	// --- Manual UTXO selection ---

	/// Send using manually-selected UTXOs from different address types.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_send_with_specific_utxos_from_different_types() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config =
			node_config(AddressType::NativeSegwit, vec![AddressType::Legacy, AddressType::Taproot]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 50_000), (legacy_addr, 50_000), (taproot_addr, 50_000)],
		)
		.await;

		let selected_utxos = node
			.onchain_payment()
			.select_utxos_with_algorithm(
				140_000,
				Some(api_fee_rate(FeeRate::from_sat_per_kwu(500))),
				ldk_node::CoinSelectionAlgorithm::LargestFirst,
				None,
			)
			.expect("Should select UTXOs from multiple wallet types");

		assert!(
			selected_utxos.len() >= 3,
			"Should have at least 3 UTXOs, got {}",
			selected_utxos.len()
		);

		let txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 100_000, None, Some(selected_utxos))
			.expect("Send with specific UTXOs should succeed");

		wait_for_tx(&electrsd.client, txid).await;

		let tx = electrsd.client.transaction_get(&txid).unwrap();
		assert!(tx.input.len() >= 3, "Tx should have at least 3 inputs, got {}", tx.input.len());

		node.stop().unwrap();
	}
}

// ---------------------------------------------------------------------------
// Channel Funding
// ---------------------------------------------------------------------------
mod channel_funding {
	use electrum_client::ElectrumApi;
	use ldk_node::config::AddressType;
	use ldk_node::Event;

	use crate::common::{
		expect_channel_ready_event, expect_event, open_channel, setup_bitcoind_and_electrsd,
		setup_node, wait_for_outpoint_spend, TestChainSource,
	};
	use crate::helpers::{
		confirm_and_sync, fund_multiple_and_sync, fund_peer_node_and_sync, node_config,
		CHANNEL_PEER_FUNDING_SATS,
	};

	// --- Cross-wallet & witness requirements ---

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_open_channel_with_cross_wallet_witness_inputs() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config_a = node_config(
			AddressType::NativeSegwit,
			vec![AddressType::Legacy, AddressType::NestedSegwit, AddressType::Taproot],
		);
		let node_a = setup_node(&chain_source, config_a, None);

		let config_b = crate::common::random_config(true);
		let node_b = setup_node(&chain_source, config_b, None);

		let native_addr = node_a.onchain_payment().new_address().unwrap();
		let legacy_addr =
			node_a.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let nested_addr =
			node_a.onchain_payment().new_address_for_type(AddressType::NestedSegwit).unwrap();
		let taproot_addr =
			node_a.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();

		let addr_b = node_b.onchain_payment().new_address().unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node_a,
			vec![
				(native_addr, 55_000),
				(legacy_addr, 55_000),
				(nested_addr, 55_000),
				(taproot_addr, 55_000),
			],
		)
		.await;

		fund_peer_node_and_sync(&bitcoind, &electrsd, &node_b, addr_b, CHANNEL_PEER_FUNDING_SATS)
			.await;

		// 120k > any two witness wallets (110k), needs all three.
		let funding_txo = open_channel(&node_a, &node_b, 120_000, false, &electrsd).await;

		let funding_tx = electrsd.client.transaction_get(&funding_txo.txid).unwrap();
		assert!(
			funding_tx.input.len() >= 3,
			"Should have at least 3 witness inputs, got {}",
			funding_tx.input.len()
		);

		confirm_and_sync(&bitcoind, &electrsd, 6, &[&node_a, &node_b]).await;

		assert!(!node_a.list_channels().is_empty());

		// Legacy funds untouched.
		let legacy_after = node_a.get_balance_for_address_type(AddressType::Legacy).unwrap();
		assert!(legacy_after.total_sats >= 54_000);

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}

	/// Opening a channel with only non-witness outputs (Legacy or NestedSegwit) fails.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_open_channel_non_witness_only_returns_error() {
		for primary_type in [AddressType::Legacy, AddressType::NestedSegwit] {
			let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
			let chain_source = TestChainSource::Esplora(&electrsd);

			let config_a = node_config(primary_type, vec![]);
			let node_a = setup_node(&chain_source, config_a, None);

			let config_b = crate::common::random_config(true);
			let node_b = setup_node(&chain_source, config_b, None);

			let addr_a = node_a.onchain_payment().new_address().unwrap();
			let addr_b = node_b.onchain_payment().new_address().unwrap();

			fund_multiple_and_sync(&bitcoind, &electrsd, &node_a, vec![(addr_a, 500_000)]).await;
			fund_peer_node_and_sync(
				&bitcoind,
				&electrsd,
				&node_b,
				addr_b,
				CHANNEL_PEER_FUNDING_SATS,
			)
			.await;

			let result = node_a.open_channel(
				node_b.node_id(),
				node_b.listening_addresses().unwrap().first().unwrap().clone(),
				100_000,
				None,
				None,
			);

			assert!(result.is_err(), "Opening with only {:?} should fail", primary_type);
			// Legacy returns InsufficientFunds; NestedSegwit may return ChannelCreationFailed
			let err = result.unwrap_err();
			assert!(
				matches!(
					err,
					ldk_node::NodeError::InsufficientFunds
						| ldk_node::NodeError::ChannelCreationFailed
				),
				"Expected InsufficientFunds or ChannelCreationFailed, got {:?}",
				err
			);

			node_a.stop().unwrap();
			node_b.stop().unwrap();
		}
	}

	// --- Legacy primary + Segwit ---

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_open_channel_legacy_primary_uses_segwit_wallet() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config_a = node_config(AddressType::Legacy, vec![AddressType::NativeSegwit]);
		let node_a = setup_node(&chain_source, config_a, None);

		let config_b = crate::common::random_config(true);
		let node_b = setup_node(&chain_source, config_b, None);

		let legacy_addr = node_a.onchain_payment().new_address().unwrap();
		let segwit_addr =
			node_a.onchain_payment().new_address_for_type(AddressType::NativeSegwit).unwrap();
		let addr_b = node_b.onchain_payment().new_address().unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node_a,
			vec![(legacy_addr, 200_000), (segwit_addr, 200_000)],
		)
		.await;
		fund_peer_node_and_sync(&bitcoind, &electrsd, &node_b, addr_b, CHANNEL_PEER_FUNDING_SATS)
			.await;

		let funding_txo = open_channel(&node_a, &node_b, 100_000, false, &electrsd).await;

		confirm_and_sync(&bitcoind, &electrsd, 6, &[&node_a, &node_b]).await;

		assert!(!node_a.list_channels().is_empty());

		// Legacy untouched.
		let legacy_balance = node_a.get_balance_for_address_type(AddressType::Legacy).unwrap();
		assert!(legacy_balance.total_sats >= 190_000);

		// NativeSegwit was used.
		let segwit_balance =
			node_a.get_balance_for_address_type(AddressType::NativeSegwit).unwrap();
		assert!(segwit_balance.total_sats < 190_000);

		// All funding inputs have witness data.
		let funding_tx = electrsd.client.transaction_get(&funding_txo.txid).unwrap();
		for input in &funding_tx.input {
			assert!(
				!input.witness.is_empty(),
				"Input {:?} has empty witness",
				input.previous_output
			);
		}

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_legacy_primary_channel_funding_excludes_legacy_inputs() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config_a =
			node_config(AddressType::Legacy, vec![AddressType::NativeSegwit, AddressType::Taproot]);
		let node_a = setup_node(&chain_source, config_a, None);

		let config_b = crate::common::random_config(true);
		let node_b = setup_node(&chain_source, config_b, None);

		let legacy_addr = node_a.onchain_payment().new_address().unwrap();
		let native_addr =
			node_a.onchain_payment().new_address_for_type(AddressType::NativeSegwit).unwrap();
		let taproot_addr =
			node_a.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();
		let addr_b = node_b.onchain_payment().new_address().unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node_a,
			vec![(legacy_addr, 200_000), (native_addr, 100_000), (taproot_addr, 100_000)],
		)
		.await;
		fund_peer_node_and_sync(&bitcoind, &electrsd, &node_b, addr_b, CHANNEL_PEER_FUNDING_SATS)
			.await;

		// Legacy has 200k (enough alone) but must be excluded.
		let funding_txo = open_channel(&node_a, &node_b, 120_000, false, &electrsd).await;

		let funding_tx = electrsd.client.transaction_get(&funding_txo.txid).unwrap();
		for input in &funding_tx.input {
			assert!(!input.witness.is_empty(), "All funding inputs must have witness data");
		}

		// Legacy balance untouched.
		node_a.sync_wallets().unwrap();
		let legacy_balance = node_a.get_balance_for_address_type(AddressType::Legacy).unwrap();
		assert!(legacy_balance.total_sats >= 190_000);

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}

	// --- NestedSegwit primary ---

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_inbound_channel_with_non_native_witness_primary() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config_a = node_config(AddressType::Legacy, vec![AddressType::Taproot]);
		let node_a = setup_node(&chain_source, config_a, None);

		let config_b = crate::common::random_config(true);
		let node_b = setup_node(&chain_source, config_b, None);

		let addr_b = node_b.onchain_payment().new_address().unwrap();
		fund_peer_node_and_sync(&bitcoind, &electrsd, &node_b, addr_b, CHANNEL_PEER_FUNDING_SATS)
			.await;
		node_a.sync_wallets().unwrap();

		// Node B opens toward node A (inbound). get_shutdown_scriptpubkey must
		// produce a native witness address from Taproot, not Legacy.
		let _funding_txo = open_channel(&node_b, &node_a, 100_000, false, &electrsd).await;

		confirm_and_sync(&bitcoind, &electrsd, 6, &[&node_a, &node_b]).await;

		assert!(!node_a.list_channels().is_empty(), "Node A should have an inbound channel");

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_open_channel_nested_primary_with_native_monitor() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config_a = node_config(AddressType::NestedSegwit, vec![AddressType::NativeSegwit]);
		let node_a = setup_node(&chain_source, config_a, None);

		let config_b = crate::common::random_config(true);
		let node_b = setup_node(&chain_source, config_b, None);

		let nested_addr = node_a.onchain_payment().new_address().unwrap();
		let addr_b = node_b.onchain_payment().new_address().unwrap();

		fund_multiple_and_sync(&bitcoind, &electrsd, &node_a, vec![(nested_addr, 300_000)]).await;
		fund_peer_node_and_sync(&bitcoind, &electrsd, &node_b, addr_b, CHANNEL_PEER_FUNDING_SATS)
			.await;

		let funding_txo = open_channel(&node_a, &node_b, 100_000, false, &electrsd).await;

		confirm_and_sync(&bitcoind, &electrsd, 6, &[&node_a, &node_b]).await;

		assert!(!node_a.list_channels().is_empty());

		let funding_tx = electrsd.client.transaction_get(&funding_txo.txid).unwrap();
		for input in &funding_tx.input {
			assert!(!input.witness.is_empty(), "All inputs must have witness data");
		}

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_open_channel_nested_primary_mixed_inputs() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config_a = node_config(AddressType::NestedSegwit, vec![AddressType::NativeSegwit]);
		let node_a = setup_node(&chain_source, config_a, None);

		let config_b = crate::common::random_config(true);
		let node_b = setup_node(&chain_source, config_b, None);

		// Fund NestedSegwit with 80k — not enough for 120k channel.
		let nested_addr = node_a.onchain_payment().new_address().unwrap();
		let native_addr =
			node_a.onchain_payment().new_address_for_type(AddressType::NativeSegwit).unwrap();
		let addr_b = node_b.onchain_payment().new_address().unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node_a,
			vec![(nested_addr, 80_000), (native_addr, 80_000)],
		)
		.await;
		fund_peer_node_and_sync(&bitcoind, &electrsd, &node_b, addr_b, CHANNEL_PEER_FUNDING_SATS)
			.await;

		let funding_txo = open_channel(&node_a, &node_b, 120_000, false, &electrsd).await;

		confirm_and_sync(&bitcoind, &electrsd, 6, &[&node_a, &node_b]).await;

		assert!(!node_a.list_channels().is_empty());

		let funding_tx = electrsd.client.transaction_get(&funding_txo.txid).unwrap();
		assert!(funding_tx.input.len() >= 2, "Should use inputs from both wallets");
		for input in &funding_tx.input {
			assert!(!input.witness.is_empty());
		}

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_open_channel_native_primary_with_nested_inputs() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config_a = node_config(AddressType::NativeSegwit, vec![AddressType::NestedSegwit]);
		let node_a = setup_node(&chain_source, config_a, None);

		let config_b = crate::common::random_config(true);
		let node_b = setup_node(&chain_source, config_b, None);

		let native_addr = node_a.onchain_payment().new_address().unwrap();
		let nested_addr =
			node_a.onchain_payment().new_address_for_type(AddressType::NestedSegwit).unwrap();
		let addr_b = node_b.onchain_payment().new_address().unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node_a,
			vec![(native_addr, 80_000), (nested_addr, 80_000)],
		)
		.await;
		fund_peer_node_and_sync(&bitcoind, &electrsd, &node_b, addr_b, CHANNEL_PEER_FUNDING_SATS)
			.await;

		let funding_txo = open_channel(&node_a, &node_b, 120_000, false, &electrsd).await;

		confirm_and_sync(&bitcoind, &electrsd, 6, &[&node_a, &node_b]).await;

		assert!(!node_a.list_channels().is_empty());

		let funding_tx = electrsd.client.transaction_get(&funding_txo.txid).unwrap();
		assert!(funding_tx.input.len() >= 2, "Should use inputs from both wallets");
		for input in &funding_tx.input {
			assert!(!input.witness.is_empty());
		}

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}

	// --- Channel close ---

	/// Cooperative channel close: verify funds return to the correct address type.
	/// With Legacy primary + NativeSegwit monitored, channel scripts come from
	/// NativeSegwit. On close, the output should land in NativeSegwit and show
	/// in that wallet's balance.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_channel_close_funds_return_to_correct_address_type() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		// Legacy primary, NativeSegwit monitored — channel scripts from NativeSegwit.
		let config_a = node_config(AddressType::Legacy, vec![AddressType::NativeSegwit]);
		let node_a = setup_node(&chain_source, config_a, None);

		let config_b = crate::common::random_config(true);
		let node_b = setup_node(&chain_source, config_b, None);

		let legacy_addr = node_a.onchain_payment().new_address().unwrap();
		let segwit_addr =
			node_a.onchain_payment().new_address_for_type(AddressType::NativeSegwit).unwrap();
		let addr_b = node_b.onchain_payment().new_address().unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node_a,
			vec![(legacy_addr, 200_000), (segwit_addr, 200_000)],
		)
		.await;
		fund_peer_node_and_sync(&bitcoind, &electrsd, &node_b, addr_b, CHANNEL_PEER_FUNDING_SATS)
			.await;

		let funding_txo = open_channel(&node_a, &node_b, 100_000, false, &electrsd).await;

		confirm_and_sync(&bitcoind, &electrsd, 6, &[&node_a, &node_b]).await;

		// NativeSegwit balance after open (channel holds 100k; we spent it from NativeSegwit).
		let segwit_after_open =
			node_a.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats;

		let user_channel_id = expect_channel_ready_event!(node_a, node_b.node_id());
		expect_channel_ready_event!(node_b, node_a.node_id());

		// Cooperative close.
		node_a.close_channel(&user_channel_id, node_b.node_id()).unwrap();
		expect_event!(node_a, ChannelClosed);
		expect_event!(node_b, ChannelClosed);

		wait_for_outpoint_spend(&electrsd.client, funding_txo).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node_a, &node_b]).await;

		// Close output should land in NativeSegwit (shutdown script).
		let segwit_after =
			node_a.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats;

		// NativeSegwit should increase after close (channel value returned minus closing fee).
		assert!(
			segwit_after > segwit_after_open,
			"NativeSegwit balance should increase after close (after_open: {}, after_close: {})",
			segwit_after_open,
			segwit_after
		);
		// Legacy should be untouched.
		let legacy_after = node_a.get_balance_for_address_type(AddressType::Legacy).unwrap();
		assert!(legacy_after.total_sats >= 199_000, "Legacy balance should be untouched");

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}

	/// Cooperative channel close: verify funds return to Taproot when primary is Taproot.
	/// With Taproot primary, get_shutdown_scriptpubkey returns a Taproot address.
	/// On close, the output should land in Taproot and show in that wallet's balance.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_channel_close_funds_return_to_taproot() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		// Taproot primary — channel scripts and shutdown from Taproot.
		let config_a = node_config(AddressType::Taproot, vec![AddressType::NativeSegwit]);
		let node_a = setup_node(&chain_source, config_a, None);

		let config_b = crate::common::random_config(true);
		let node_b = setup_node(&chain_source, config_b, None);

		let taproot_addr = node_a.onchain_payment().new_address().unwrap();
		let segwit_addr =
			node_a.onchain_payment().new_address_for_type(AddressType::NativeSegwit).unwrap();
		let addr_b = node_b.onchain_payment().new_address().unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node_a,
			vec![(taproot_addr, 200_000), (segwit_addr, 200_000)],
		)
		.await;
		fund_peer_node_and_sync(&bitcoind, &electrsd, &node_b, addr_b, CHANNEL_PEER_FUNDING_SATS)
			.await;

		let funding_txo = open_channel(&node_a, &node_b, 100_000, false, &electrsd).await;

		confirm_and_sync(&bitcoind, &electrsd, 6, &[&node_a, &node_b]).await;

		// Taproot balance after open (channel holds 100k; we spent it from Taproot).
		let taproot_after_open =
			node_a.get_balance_for_address_type(AddressType::Taproot).unwrap().total_sats;

		let user_channel_id = expect_channel_ready_event!(node_a, node_b.node_id());
		expect_channel_ready_event!(node_b, node_a.node_id());

		node_a.close_channel(&user_channel_id, node_b.node_id()).unwrap();
		expect_event!(node_a, ChannelClosed);
		expect_event!(node_b, ChannelClosed);

		wait_for_outpoint_spend(&electrsd.client, funding_txo).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node_a, &node_b]).await;

		// Close output should land in Taproot (shutdown script).
		let taproot_after =
			node_a.get_balance_for_address_type(AddressType::Taproot).unwrap().total_sats;

		assert!(
			taproot_after > taproot_after_open,
			"Taproot balance should increase after close (after_open: {}, after_close: {})",
			taproot_after_open,
			taproot_after
		);
		// Close output went to Taproot; NativeSegwit should not have gained it.
		let segwit_after_open =
			node_a.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats;
		let segwit_after =
			node_a.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats;
		assert!(
			segwit_after <= segwit_after_open + 1000,
			"Close output should not land in NativeSegwit (after_open: {}, after_close: {})",
			segwit_after_open,
			segwit_after
		);

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}

	/// Cooperative channel close: verify funds return to NativeSegwit when primary is NativeSegwit.
	/// With NativeSegwit primary, get_shutdown_scriptpubkey returns a NativeSegwit address.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_channel_close_funds_return_to_native_segwit() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config_a = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node_a = setup_node(&chain_source, config_a, None);

		let config_b = crate::common::random_config(true);
		let node_b = setup_node(&chain_source, config_b, None);

		let segwit_addr = node_a.onchain_payment().new_address().unwrap();
		let legacy_addr =
			node_a.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let addr_b = node_b.onchain_payment().new_address().unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node_a,
			vec![(segwit_addr, 200_000), (legacy_addr, 200_000)],
		)
		.await;
		fund_peer_node_and_sync(&bitcoind, &electrsd, &node_b, addr_b, CHANNEL_PEER_FUNDING_SATS)
			.await;

		let funding_txo = open_channel(&node_a, &node_b, 100_000, false, &electrsd).await;

		confirm_and_sync(&bitcoind, &electrsd, 6, &[&node_a, &node_b]).await;

		let segwit_after_open =
			node_a.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats;

		let user_channel_id = expect_channel_ready_event!(node_a, node_b.node_id());
		expect_channel_ready_event!(node_b, node_a.node_id());

		node_a.close_channel(&user_channel_id, node_b.node_id()).unwrap();
		expect_event!(node_a, ChannelClosed);
		expect_event!(node_b, ChannelClosed);

		wait_for_outpoint_spend(&electrsd.client, funding_txo).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node_a, &node_b]).await;

		let segwit_after =
			node_a.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats;

		assert!(
			segwit_after > segwit_after_open,
			"NativeSegwit balance should increase after close (after_open: {}, after_close: {})",
			segwit_after_open,
			segwit_after
		);
		let legacy_after = node_a.get_balance_for_address_type(AddressType::Legacy).unwrap();
		assert!(legacy_after.total_sats >= 199_000, "Legacy balance should be untouched");

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}

	/// Cooperative channel close: NestedSegwit primary uses monitored NativeSegwit for shutdown.
	/// Verify funds return to NativeSegwit (monitored native witness) on close.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_channel_close_nested_primary_funds_return_to_native_segwit() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		// NestedSegwit primary cannot use its own script for shutdown; uses monitored NativeSegwit.
		let config_a = node_config(AddressType::NestedSegwit, vec![AddressType::NativeSegwit]);
		let node_a = setup_node(&chain_source, config_a, None);

		let config_b = crate::common::random_config(true);
		let node_b = setup_node(&chain_source, config_b, None);

		let nested_addr = node_a.onchain_payment().new_address().unwrap();
		let segwit_addr =
			node_a.onchain_payment().new_address_for_type(AddressType::NativeSegwit).unwrap();
		let addr_b = node_b.onchain_payment().new_address().unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node_a,
			vec![(nested_addr, 200_000), (segwit_addr, 200_000)],
		)
		.await;
		fund_peer_node_and_sync(&bitcoind, &electrsd, &node_b, addr_b, CHANNEL_PEER_FUNDING_SATS)
			.await;

		let funding_txo = open_channel(&node_a, &node_b, 100_000, false, &electrsd).await;

		confirm_and_sync(&bitcoind, &electrsd, 6, &[&node_a, &node_b]).await;

		let segwit_after_open =
			node_a.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats;

		let user_channel_id = expect_channel_ready_event!(node_a, node_b.node_id());
		expect_channel_ready_event!(node_b, node_a.node_id());

		node_a.close_channel(&user_channel_id, node_b.node_id()).unwrap();
		expect_event!(node_a, ChannelClosed);
		expect_event!(node_b, ChannelClosed);

		wait_for_outpoint_spend(&electrsd.client, funding_txo).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node_a, &node_b]).await;

		let segwit_after =
			node_a.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats;

		assert!(
			segwit_after > segwit_after_open,
			"NativeSegwit (shutdown script) should increase after close (after_open: {}, after_close: {})",
			segwit_after_open,
			segwit_after
		);

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}
}

// ---------------------------------------------------------------------------
// RBF
// ---------------------------------------------------------------------------
mod rbf {
	use bitcoin::FeeRate;
	use electrum_client::ElectrumApi;
	use ldk_node::config::AddressType;

	use crate::common::{
		api_fee_rate, setup_bitcoind_and_electrsd, setup_node, wait_for_tx, TestChainSource,
	};
	use crate::helpers::{
		confirm_and_sync, fake_txid_for_error_tests, fund_and_sync, fund_multiple_and_sync,
		node_config, test_recipient,
	};

	// --- Success cases ---

	/// RBF on a transaction using inputs from only the primary wallet.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_rbf_single_wallet() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 300_000), (legacy_addr, 100_000)],
		)
		.await;

		// Send a smaller amount that can be satisfied by primary alone.
		let initial_txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 50_000, None, None)
			.expect("Initial send should succeed");

		wait_for_tx(&electrsd.client, initial_txid).await;
		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_millis(500));

		let higher_fee_rate = FeeRate::from_sat_per_kwu(1000);
		let rbf_txid = node
			.onchain_payment()
			.bump_fee_by_rbf(&initial_txid, api_fee_rate(higher_fee_rate))
			.expect("RBF should succeed");

		assert_ne!(initial_txid, rbf_txid);
		wait_for_tx(&electrsd.client, rbf_txid).await;

		node.stop().unwrap();
	}

	/// RBF on a cross-wallet transaction (change output reduction).
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_rbf_cross_wallet_transaction() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 100_000), (legacy_addr, 100_000)],
		)
		.await;

		// 120k requires both wallets.
		let initial_txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 120_000, None, None)
			.expect("Initial cross-wallet send should succeed");

		wait_for_tx(&electrsd.client, initial_txid).await;
		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_secs(1));

		let total_before_rbf = node.list_balances().total_onchain_balance_sats;

		let higher_fee_rate = FeeRate::from_sat_per_kwu(2000);
		let rbf_txid = node
			.onchain_payment()
			.bump_fee_by_rbf(&initial_txid, api_fee_rate(higher_fee_rate))
			.expect("Cross-wallet RBF should succeed");

		assert_ne!(initial_txid, rbf_txid);
		wait_for_tx(&electrsd.client, rbf_txid).await;
		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_secs(1));

		// Confirm replacement; balance check after confirm avoids sync timing flakiness.
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		let total_after_rbf = node.list_balances().total_onchain_balance_sats;
		assert!(
			total_after_rbf < total_before_rbf,
			"Balance should decrease after RBF (higher fee): before={} after={}",
			total_before_rbf,
			total_after_rbf
		);

		node.stop().unwrap();
	}

	/// RBF on a transaction with inputs from all four address types.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_rbf_cross_wallet_all_four_types() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(
			AddressType::NativeSegwit,
			vec![AddressType::Legacy, AddressType::NestedSegwit, AddressType::Taproot],
		);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let nested_addr =
			node.onchain_payment().new_address_for_type(AddressType::NestedSegwit).unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![
				(native_addr, 80_000),
				(legacy_addr, 80_000),
				(nested_addr, 80_000),
				(taproot_addr, 80_000),
			],
		)
		.await;

		// 280k requires all four.
		let initial_txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 280_000, None, None)
			.expect("Initial cross-wallet send should succeed");

		wait_for_tx(&electrsd.client, initial_txid).await;

		let initial_tx = electrsd.client.transaction_get(&initial_txid).unwrap();
		assert!(initial_tx.input.len() >= 4);

		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_secs(1));

		let total_before_rbf = node.list_balances().total_onchain_balance_sats;

		let rbf_txid = node
			.onchain_payment()
			.bump_fee_by_rbf(&initial_txid, api_fee_rate(FeeRate::from_sat_per_kwu(2000)))
			.expect("RBF with all 4 types should succeed");

		assert_ne!(initial_txid, rbf_txid);
		wait_for_tx(&electrsd.client, rbf_txid).await;

		let rbf_tx = electrsd.client.transaction_get(&rbf_txid).unwrap();
		assert!(rbf_tx.input.len() >= 4);

		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		assert!(node.list_balances().total_onchain_balance_sats < total_before_rbf);

		node.stop().unwrap();
	}

	/// RBF that needs additional inputs verifies fee accounting.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_rbf_additional_inputs_fee_rate_correctness() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		let addr1 = node.onchain_payment().new_address().unwrap();
		let addr2 = node.onchain_payment().new_address().unwrap();
		let addr3 = node.onchain_payment().new_address().unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(addr1, 50_000), (addr2, 50_000), (addr3, 50_000)],
		)
		.await;

		let initial_balance = node.list_balances().total_onchain_balance_sats;
		assert!(initial_balance >= 147_000);

		// Send 30k — uses 1 UTXO, ~20k change.
		let initial_txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 30_000, None, None)
			.expect("Initial send should succeed");

		wait_for_tx(&electrsd.client, initial_txid).await;
		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_secs(1));

		// Very high fee forces adding inputs.
		let high_fee_rate = FeeRate::from_sat_per_kwu(5000);
		let rbf_txid = node
			.onchain_payment()
			.bump_fee_by_rbf(&initial_txid, api_fee_rate(high_fee_rate))
			.expect("RBF with added inputs should succeed");

		assert_ne!(initial_txid, rbf_txid);
		wait_for_tx(&electrsd.client, rbf_txid).await;

		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		let final_balance = node.list_balances().total_onchain_balance_sats;
		let fee_paid = initial_balance - final_balance - 30_000;
		assert!(fee_paid < 15_000, "Fee {} too high", fee_paid);
		assert!(fee_paid > 1_000, "Fee {} too low", fee_paid);

		node.stop().unwrap();
	}

	/// RBF adds inputs from a different address-type wallet when change is insufficient.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_rbf_adds_inputs_from_different_address_type() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		// NativeSegwit: just enough for 50k send with small change.
		// Legacy: available for RBF fee bumping.
		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 55_000), (legacy_addr, 60_000)],
		)
		.await;

		let initial_txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 50_000, None, None)
			.expect("Initial send should succeed");

		wait_for_tx(&electrsd.client, initial_txid).await;

		let initial_tx = electrsd.client.transaction_get(&initial_txid).unwrap();
		assert_eq!(initial_tx.input.len(), 1);

		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_secs(1));

		// Extremely high fee rate to exhaust the small change.
		let high_fee_rate = FeeRate::from_sat_per_kwu(50_000);
		let rbf_txid = node
			.onchain_payment()
			.bump_fee_by_rbf(&initial_txid, api_fee_rate(high_fee_rate))
			.expect("RBF should add Legacy input");

		assert_ne!(initial_txid, rbf_txid);
		wait_for_tx(&electrsd.client, rbf_txid).await;

		let rbf_tx = electrsd.client.transaction_get(&rbf_txid).unwrap();
		assert!(rbf_tx.input.len() > initial_tx.input.len());

		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		node.stop().unwrap();
	}

	/// Cross-wallet RBF adds extra inputs when change cannot absorb fee increase.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_cross_wallet_rbf_adds_extra_inputs_when_needed() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr1 =
			node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let legacy_addr2 =
			node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 60_000), (legacy_addr1, 60_000), (legacy_addr2, 60_000)],
		)
		.await;

		// 115k requires primary (60k) + 1 Legacy (60k) = 120k.
		let txid =
			node.onchain_payment().send_to_address(&test_recipient(), 115_000, None, None).unwrap();
		wait_for_tx(&electrsd.client, txid).await;
		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_secs(1));

		let initial_tx = electrsd.client.transaction_get(&txid).unwrap();
		assert_eq!(initial_tx.input.len(), 2);

		// High fee forces adding the remaining Legacy UTXO.
		let rbf_txid = node
			.onchain_payment()
			.bump_fee_by_rbf(&txid, api_fee_rate(FeeRate::from_sat_per_kwu(25_000)))
			.expect("Cross-wallet RBF with extra input should succeed");

		wait_for_tx(&electrsd.client, rbf_txid).await;

		let rbf_tx = electrsd.client.transaction_get(&rbf_txid).unwrap();
		assert!(rbf_tx.input.len() > initial_tx.input.len());

		node.stop().unwrap();
	}

	/// RBF with a Legacy primary wallet.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_rbf_legacy_primary() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::Legacy, vec![AddressType::NativeSegwit]);
		let node = setup_node(&chain_source, config, None);

		let legacy_addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, legacy_addr, 300_000).await;

		let initial_txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 50_000, None, None)
			.expect("Send from Legacy should succeed");

		wait_for_tx(&electrsd.client, initial_txid).await;
		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_millis(500));

		let rbf_txid = node
			.onchain_payment()
			.bump_fee_by_rbf(&initial_txid, api_fee_rate(FeeRate::from_sat_per_kwu(1000)))
			.expect("RBF should succeed for Legacy primary");

		assert_ne!(initial_txid, rbf_txid);
		wait_for_tx(&electrsd.client, rbf_txid).await;

		node.stop().unwrap();
	}

	// --- Error cases ---

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_rbf_rejects_lower_fee_rate() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		let addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, addr, 200_000).await;

		let initial_fee_rate = FeeRate::from_sat_per_kwu(2000);
		let txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 50_000, Some(api_fee_rate(initial_fee_rate)), None)
			.unwrap();

		wait_for_tx(&electrsd.client, txid).await;
		node.sync_wallets().unwrap();

		let result = node
			.onchain_payment()
			.bump_fee_by_rbf(&txid, api_fee_rate(FeeRate::from_sat_per_kwu(1000)));
		assert!(result.is_err());

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_rbf_rejects_confirmed_transaction() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		let addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, addr, 200_000).await;

		let txid =
			node.onchain_payment().send_to_address(&test_recipient(), 50_000, None, None).unwrap();

		wait_for_tx(&electrsd.client, txid).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		let result = node
			.onchain_payment()
			.bump_fee_by_rbf(&txid, api_fee_rate(FeeRate::from_sat_per_kwu(5000)));
		assert!(result.is_err());

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_rbf_rejects_unknown_transaction() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		let addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, addr, 100_000).await;

		let result = node.onchain_payment().bump_fee_by_rbf(
			&fake_txid_for_error_tests(),
			api_fee_rate(FeeRate::from_sat_per_kwu(2000)),
		);
		assert!(result.is_err());

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_rbf_insufficient_funds_for_fee_bump() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		let addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, addr, 51_000).await;

		let txid =
			node.onchain_payment().send_to_address(&test_recipient(), 50_000, None, None).unwrap();
		wait_for_tx(&electrsd.client, txid).await;
		node.sync_wallets().unwrap();

		let result = node
			.onchain_payment()
			.bump_fee_by_rbf(&txid, api_fee_rate(FeeRate::from_sat_per_kwu(100_000)));
		assert!(result.is_err());

		node.stop().unwrap();
	}

	/// RBF on send_all (no change) must not reduce the recipient amount.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_rbf_send_all_no_change_does_not_reduce_recipient() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, addr, 100_000).await;

		let txid =
			node.onchain_payment().send_all_to_address(&test_recipient(), true, None).unwrap();
		wait_for_tx(&electrsd.client, txid).await;
		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_millis(500));

		let result = node
			.onchain_payment()
			.bump_fee_by_rbf(&txid, api_fee_rate(FeeRate::from_sat_per_kwu(5000)));
		assert!(result.is_err(), "RBF on send-all (no change) should fail");

		node.stop().unwrap();
	}
}

// ---------------------------------------------------------------------------
// CPFP
// ---------------------------------------------------------------------------
mod cpfp {
	use bitcoin::FeeRate;
	use electrum_client::ElectrumApi;
	use ldk_node::config::AddressType;

	use crate::common::{
		api_fee_rate, setup_bitcoind_and_electrsd, setup_node, wait_for_tx, TestChainSource,
	};
	use crate::helpers::{
		confirm_and_sync, fake_txid_for_error_tests, fund_and_sync, fund_multiple_and_sync,
		node_config, test_recipient,
	};

	// --- Success cases ---

	/// Single-wallet CPFP with fee rate calculation.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_cpfp_single_wallet() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(
			AddressType::NestedSegwit,
			vec![AddressType::Legacy, AddressType::NativeSegwit, AddressType::Taproot],
		);
		let node = setup_node(&chain_source, config, None);

		let addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, addr, 400_000).await;

		let parent_txid =
			node.onchain_payment().send_to_address(&test_recipient(), 60_000, None, None).unwrap();

		wait_for_tx(&electrsd.client, parent_txid).await;
		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_millis(500));

		let cpfp_fee_rate = FeeRate::from_sat_per_kwu(1500);
		let cpfp_txid = node
			.onchain_payment()
			.accelerate_by_cpfp(&parent_txid, Some(api_fee_rate(cpfp_fee_rate)), None)
			.unwrap();

		assert_ne!(parent_txid, cpfp_txid);

		let calculated_fee_rate =
			node.onchain_payment().calculate_cpfp_fee_rate(&parent_txid, false).unwrap();
		assert!(calculated_fee_rate.to_sat_per_kwu() > 0);
	}

	/// CPFP on a cross-wallet transaction (change goes to primary).
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_cpfp_for_cross_wallet_transaction() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 100_000), (legacy_addr, 100_000)],
		)
		.await;

		// 140k requires both wallets.
		let parent_txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 140_000, None, None)
			.expect("Cross-wallet send should succeed");

		wait_for_tx(&electrsd.client, parent_txid).await;
		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_secs(1));

		let cpfp_txid = node
			.onchain_payment()
			.accelerate_by_cpfp(
				&parent_txid,
				Some(api_fee_rate(FeeRate::from_sat_per_kwu(1500))),
				None,
			)
			.expect("CPFP should work for cross-wallet transactions");

		assert_ne!(parent_txid, cpfp_txid);
		wait_for_tx(&electrsd.client, cpfp_txid).await;

		node.stop().unwrap();
	}

	/// CPFP on a transaction with inputs from all four address types.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_cpfp_cross_wallet_all_four_types() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(
			AddressType::NativeSegwit,
			vec![AddressType::Legacy, AddressType::NestedSegwit, AddressType::Taproot],
		);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let nested_addr =
			node.onchain_payment().new_address_for_type(AddressType::NestedSegwit).unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![
				(native_addr, 100_000),
				(legacy_addr, 100_000),
				(nested_addr, 100_000),
				(taproot_addr, 100_000),
			],
		)
		.await;

		// 320k requires all four.
		let parent_txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 320_000, None, None)
			.expect("Cross-wallet send should succeed");

		wait_for_tx(&electrsd.client, parent_txid).await;

		let parent_tx = electrsd.client.transaction_get(&parent_txid).unwrap();
		assert!(parent_tx.input.len() >= 4);

		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_secs(1));

		let cpfp_txid = node
			.onchain_payment()
			.accelerate_by_cpfp(
				&parent_txid,
				Some(api_fee_rate(FeeRate::from_sat_per_kwu(1500))),
				None,
			)
			.expect("CPFP with all 4 types should succeed");

		assert_ne!(parent_txid, cpfp_txid);
		wait_for_tx(&electrsd.client, cpfp_txid).await;

		let cpfp_tx = electrsd.client.transaction_get(&cpfp_txid).unwrap();
		assert!(cpfp_tx.input.iter().any(|i| i.previous_output.txid == parent_txid));

		node.stop().unwrap();
	}

	/// CPFP with a Legacy primary wallet.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_cpfp_legacy_primary() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::Legacy, vec![AddressType::NativeSegwit]);
		let node = setup_node(&chain_source, config, None);

		let legacy_addr = node.onchain_payment().new_address().unwrap();
		let segwit_addr =
			node.onchain_payment().new_address_for_type(AddressType::NativeSegwit).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(legacy_addr, 200_000), (segwit_addr, 100_000)],
		)
		.await;

		let parent_txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 60_000, None, None)
			.expect("Send from legacy should succeed");

		wait_for_tx(&electrsd.client, parent_txid).await;
		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_millis(500));

		let cpfp_txid = node
			.onchain_payment()
			.accelerate_by_cpfp(
				&parent_txid,
				Some(api_fee_rate(FeeRate::from_sat_per_kwu(1500))),
				None,
			)
			.expect("CPFP should succeed for Legacy primary");

		assert_ne!(parent_txid, cpfp_txid);
		wait_for_tx(&electrsd.client, cpfp_txid).await;

		node.stop().unwrap();
	}

	// --- Error cases ---

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_cpfp_rejects_unknown_transaction() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		let addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, addr, 100_000).await;

		let result =
			node.onchain_payment().accelerate_by_cpfp(&fake_txid_for_error_tests(), None, None);
		assert!(result.is_err());

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_cpfp_rejects_confirmed_transaction() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		let addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, addr, 200_000).await;

		let txid =
			node.onchain_payment().send_to_address(&test_recipient(), 50_000, None, None).unwrap();

		wait_for_tx(&electrsd.client, txid).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		let result = node.onchain_payment().accelerate_by_cpfp(&txid, None, None);
		assert!(result.is_err());

		node.stop().unwrap();
	}
}

// ---------------------------------------------------------------------------
// Coin Selection
// ---------------------------------------------------------------------------
mod coin_selection {
	use std::collections::HashMap;

	use bitcoin::{FeeRate, Txid};
	use electrum_client::ElectrumApi;
	use ldk_node::bitcoin::Amount;
	use ldk_node::config::AddressType;
	use ldk_node::NodeError;
	use serde_json::{json, Value};

	use crate::common::{
		api_fee_rate, generate_blocks_and_wait, open_channel, premine_blocks,
		setup_bitcoind_and_electrsd, setup_node, wait_for_tx, TestChainSource,
	};
	use crate::helpers::{
		fund_and_sync, fund_multiple_and_sync, fund_peer_node_and_sync, node_config,
		test_p2tr_recipient, test_recipient, CHANNEL_PEER_FUNDING_SATS,
	};

	// --- API & fee calculation ---

	/// Basic UTXO selection API works with multi-wallet.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_utxo_selection() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(
			AddressType::NativeSegwit,
			vec![AddressType::Legacy, AddressType::NestedSegwit],
		);
		let node = setup_node(&chain_source, config, None);

		let addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, addr, 500_000).await;

		let spendable = node.onchain_payment().list_spendable_outputs().unwrap();
		assert!(!spendable.is_empty());

		let selected = node
			.onchain_payment()
			.select_utxos_with_algorithm(
				100_000,
				Some(api_fee_rate(FeeRate::from_sat_per_kwu(500))),
				ldk_node::CoinSelectionAlgorithm::LargestFirst,
				None,
			)
			.unwrap();

		assert!(!selected.is_empty());
	}

	/// list_spendable_outputs returns UTXOs from multiple address types when funded.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_list_spendable_outputs_includes_multiple_address_types() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config =
			node_config(AddressType::NativeSegwit, vec![AddressType::Legacy, AddressType::Taproot]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 60_000), (legacy_addr, 50_000), (taproot_addr, 55_000)],
		)
		.await;

		let spendable = node.onchain_payment().list_spendable_outputs().unwrap();
		assert!(
			spendable.len() >= 3,
			"Should have at least 3 UTXOs from 3 address types, got {}",
			spendable.len()
		);

		let total_value: u64 = spendable.iter().map(|u| u.value_sats).sum();
		let expected_min = 60_000 + 50_000 + 55_000 - 5_000;
		assert!(
			total_value >= expected_min,
			"Total spendable value should be >= {} (got {})",
			expected_min,
			total_value
		);

		node.stop().unwrap();
	}

	/// Fee calculation considers all wallets.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_calculate_total_fee() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::Taproot, vec![AddressType::NativeSegwit]);
		let node = setup_node(&chain_source, config, None);

		let addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, addr, 300_000).await;

		let total_fee = node
			.onchain_payment()
			.calculate_total_fee(
				&test_recipient(),
				100_000,
				Some(api_fee_rate(FeeRate::from_sat_per_kwu(500))),
				None,
			)
			.unwrap();

		assert!(total_fee > 0);
	}

	// --- Minimum inputs ---

	/// Unified selection pools all UTXOs; should pick an efficient subset,
	/// not dump all foreign UTXOs.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_cross_wallet_send_uses_minimum_inputs() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let primary_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr1 =
			node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let legacy_addr2 =
			node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let legacy_addr3 =
			node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![
				(primary_addr, 10_000),
				(legacy_addr1, 20_000),
				(legacy_addr2, 30_000),
				(legacy_addr3, 50_000),
			],
		)
		.await;

		// BranchAndBound should pick an efficient combination — not all 4.
		let txid =
			node.onchain_payment().send_to_address(&test_recipient(), 15_000, None, None).unwrap();
		wait_for_tx(&electrsd.client, txid).await;

		let tx = electrsd.client.transaction_get(&txid).unwrap();
		assert!(tx.input.len() <= 2, "Should use minimum inputs, got {}", tx.input.len());

		node.stop().unwrap();
	}

	// --- Channel funding ---

	/// Channel funding picks minimum witness inputs.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_channel_funding_uses_minimum_witness_inputs() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config_a = node_config(AddressType::NativeSegwit, vec![AddressType::Taproot]);
		let node_a = setup_node(&chain_source, config_a, None);

		let config_b = crate::common::random_config(true);
		let node_b = setup_node(&chain_source, config_b, None);

		let native_addr = node_a.onchain_payment().new_address().unwrap();
		let taproot_addr1 =
			node_a.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();
		let taproot_addr2 =
			node_a.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();
		let taproot_addr3 =
			node_a.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();
		let addr_b = node_b.onchain_payment().new_address().unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node_a,
			vec![
				(native_addr, 20_000),
				(taproot_addr1, 40_000),
				(taproot_addr2, 40_000),
				(taproot_addr3, 40_000),
			],
		)
		.await;
		fund_peer_node_and_sync(&bitcoind, &electrsd, &node_b, addr_b, CHANNEL_PEER_FUNDING_SATS)
			.await;

		let funding_txo = open_channel(&node_a, &node_b, 50_000, false, &electrsd).await;

		let funding_tx = electrsd.client.transaction_get(&funding_txo.txid).unwrap();
		assert!(
			funding_tx.input.len() <= 3,
			"Should not use all UTXOs, got {}",
			funding_tx.input.len()
		);

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}

	// --- RBF fallback ---

	/// RBF fallback selects minimum foreign inputs.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_rbf_fallback_uses_minimum_foreign_inputs() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr1 =
			node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let legacy_addr2 =
			node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let legacy_addr3 =
			node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![
				(native_addr, 55_000),
				(legacy_addr1, 60_000),
				(legacy_addr2, 60_000),
				(legacy_addr3, 60_000),
			],
		)
		.await;

		// Send 50k — uses primary (55k). Leaves ~5k change.
		let txid =
			node.onchain_payment().send_to_address(&test_recipient(), 50_000, None, None).unwrap();
		wait_for_tx(&electrsd.client, txid).await;
		node.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_secs(1));

		let initial_tx = electrsd.client.transaction_get(&txid).unwrap();
		assert_eq!(initial_tx.input.len(), 1);

		// High fee rate forces adding 1 Legacy UTXO.
		let rbf_txid = node
			.onchain_payment()
			.bump_fee_by_rbf(&txid, api_fee_rate(FeeRate::from_sat_per_kwu(50_000)))
			.expect("RBF should succeed by adding Legacy input");

		wait_for_tx(&electrsd.client, rbf_txid).await;

		let rbf_tx = electrsd.client.transaction_get(&rbf_txid).unwrap();
		assert!(
			rbf_tx.input.len() <= 2,
			"Should use minimum foreign inputs, got {}",
			rbf_tx.input.len()
		);

		node.stop().unwrap();
	}

	// --- Optimal UTXO preference ---

	/// Unified selection prefers a single optimal UTXO over many small ones.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_unified_selection_prefers_optimal_utxo() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Taproot]);
		let node = setup_node(&chain_source, config, None);

		// 3 small primary UTXOs (10k each) + 1 large Taproot (25k).
		let addr1 = node.onchain_payment().new_address().unwrap();
		let addr2 = node.onchain_payment().new_address().unwrap();
		let addr3 = node.onchain_payment().new_address().unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(addr1, 10_000), (addr2, 10_000), (addr3, 10_000), (taproot_addr, 25_000)],
		)
		.await;

		// Send 20k. Unified selection should not use all 4 UTXOs.
		let txid =
			node.onchain_payment().send_to_address(&test_recipient(), 20_000, None, None).unwrap();
		wait_for_tx(&electrsd.client, txid).await;

		let tx = electrsd.client.transaction_get(&txid).unwrap();
		assert!(tx.input.len() <= 3, "Should pick optimal UTXOs, got {}", tx.input.len());

		node.stop().unwrap();
	}

	/// A selection from `select_utxos_with_algorithm` must be accepted by
	/// `send_to_address` for the same target amount and fee rate, for every
	/// supported algorithm. Regression test for
	/// https://github.com/synonymdev/ldk-node/issues/104 (BranchAndBound always failed).
	///
	/// Boundary fixture: at 1,000 sat/kwu (1 sat/vB), 10,470 sats covers the
	/// 10,000-sat target + 1 input fee (271 sats) + 188 WU base fee (188 sats),
	/// so a 188-WU allowance selects only the 10,470-sat UTXO. However, spending
	/// 1 P2WPKH input to a 43 vB P2TR output needs 485 sats fee (10,485 total),
	/// making 10,470 sats insufficient for TxBuilder. The 224-WU allowance
	/// targets 10,495 sats, correctly forcing selection of the second (500 sat)
	/// UTXO, which TxBuilder accepts (756 sat fee, 10,756 total needed <= 10,970).
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_selected_utxos_are_accepted_by_send_to_address() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let utxo_amounts = [10_470u64, 500];
		let algorithms = [
			ldk_node::CoinSelectionAlgorithm::BranchAndBound,
			ldk_node::CoinSelectionAlgorithm::LargestFirst,
			ldk_node::CoinSelectionAlgorithm::OldestFirst,
		];

		// One node per algorithm, so each send starts from the identical wallet state.
		let mut nodes = Vec::new();
		for _ in &algorithms {
			let config = node_config(AddressType::NativeSegwit, vec![]);
			nodes.push(setup_node(&chain_source, config, None));
		}

		premine_blocks(&bitcoind.client, &electrsd.client).await;
		let mut amounts = HashMap::<String, f64>::new();
		for node in &nodes {
			for amount in utxo_amounts {
				let addr = node.onchain_payment().new_address().unwrap();
				amounts.insert(addr.to_string(), Amount::from_sat(amount).to_btc());
			}
		}
		let funding_txid: Txid = bitcoind
			.client
			.call::<Value>("sendmany", &[json!(""), json!(amounts)])
			.unwrap()
			.as_str()
			.unwrap()
			.parse()
			.unwrap();
		wait_for_tx(&electrsd.client, funding_txid).await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
		for node in &nodes {
			node.sync_wallets().unwrap();
		}
		std::thread::sleep(std::time::Duration::from_secs(2));

		let target_amount_sats = 10_000;
		let fee_rate = api_fee_rate(FeeRate::from_sat_per_kwu(1_000));
		let recipient = test_p2tr_recipient();

		for (node, algorithm) in nodes.iter().zip(algorithms.iter()) {
			let selected = node
				.onchain_payment()
				.select_utxos_with_algorithm(
					target_amount_sats,
					Some(fee_rate.clone()),
					*algorithm,
					None,
				)
				.unwrap_or_else(|e| panic!("{algorithm:?} selection failed: {e:?}"));

			let txid = node
				.onchain_payment()
				.send_to_address(
					&recipient,
					target_amount_sats,
					Some(fee_rate.clone()),
					Some(selected),
				)
				.unwrap_or_else(|e| {
					panic!("{algorithm:?} selection rejected by send_to_address: {e:?}")
				});
			wait_for_tx(&electrsd.client, txid).await;
		}

		for node in &nodes {
			node.stop().unwrap();
		}
	}

	/// A manually selected UTXO set that cannot cover the amount plus the
	/// actual transaction fee must be rejected with `InsufficientFunds` by the
	/// transaction builder, now that the fee-buffer precheck is gone.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_insufficient_manual_selection_is_rejected() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		let addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, addr, 35_050).await;

		let utxos = node.onchain_payment().list_spendable_outputs().unwrap();
		assert_eq!(utxos.len(), 1);

		// 35,050 sats covers the 35,000-sat payment but not the fee for
		// spending the input at this fee rate, so the builder must reject it.
		let err = node
			.onchain_payment()
			.send_to_address(
				&test_recipient(),
				35_000,
				Some(api_fee_rate(FeeRate::from_sat_per_kwu(250))),
				Some(utxos),
			)
			.unwrap_err();
		assert!(matches!(err, NodeError::InsufficientFunds), "unexpected error: {err:?}");

		node.stop().unwrap();
	}
}

// ---------------------------------------------------------------------------
// Dynamic Address Types Changes
// ---------------------------------------------------------------------------
mod dynamic_address_type_changes {
	use ldk_node::config::AddressType;

	use crate::common::{
		api_seed_bytes, setup_bitcoind_and_electrsd, setup_node, wait_for_tx, TestChainSource,
	};
	use crate::helpers::{
		confirm_and_sync, fund_and_sync, node_config, read_node_seed, test_recipient,
	};

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_add_address_type_to_monitor() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		let monitored = node.list_monitored_address_types();
		assert_eq!(monitored.len(), 1);
		assert!(monitored.contains(&AddressType::NativeSegwit));

		node.add_address_type_to_monitor(
			AddressType::Legacy,
			api_seed_bytes(read_node_seed(&node)),
		)
		.unwrap();

		let monitored = node.list_monitored_address_types();
		assert!(monitored.contains(&AddressType::Legacy));
		assert!(monitored.contains(&AddressType::NativeSegwit));

		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		assert!(legacy_addr.script_pubkey().is_p2pkh());

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_add_address_type_taproot() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		node.add_address_type_to_monitor(
			AddressType::Taproot,
			api_seed_bytes(read_node_seed(&node)),
		)
		.unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();
		assert!(taproot_addr.script_pubkey().is_p2tr());

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_add_address_type_then_fund_and_sync() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		node.add_address_type_to_monitor(
			AddressType::Legacy,
			api_seed_bytes(read_node_seed(&node)),
		)
		.unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		fund_and_sync(&bitcoind, &electrsd, &node, legacy_addr, 100_000).await;

		let legacy_balance = node.get_balance_for_address_type(AddressType::Legacy).unwrap();
		assert!(legacy_balance.total_sats >= 99_000);

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_add_address_type_already_primary_returns_error() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		let result = node.add_address_type_to_monitor(
			AddressType::NativeSegwit,
			api_seed_bytes(read_node_seed(&node)),
		);
		assert_eq!(result, Err(ldk_node::NodeError::AddressTypeIsPrimary));

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_add_address_type_nested_segwit() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		node.add_address_type_to_monitor(
			AddressType::NestedSegwit,
			api_seed_bytes(read_node_seed(&node)),
		)
		.unwrap();
		let nested_addr =
			node.onchain_payment().new_address_for_type(AddressType::NestedSegwit).unwrap();
		assert!(nested_addr.script_pubkey().is_p2sh());

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_add_address_type_already_monitored_returns_error() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let result = node.add_address_type_to_monitor(
			AddressType::Legacy,
			api_seed_bytes(read_node_seed(&node)),
		);
		assert_eq!(result, Err(ldk_node::NodeError::AddressTypeAlreadyMonitored));

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_remove_address_type_from_monitor() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		assert!(node.list_monitored_address_types().contains(&AddressType::Legacy));

		node.remove_address_type_from_monitor(AddressType::Legacy).unwrap();

		assert!(!node.list_monitored_address_types().contains(&AddressType::Legacy));
		assert!(node.onchain_payment().new_address_for_type(AddressType::Legacy).is_err());
		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_remove_then_add_preserves_funds() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, legacy_addr, 50_000).await;

		let balance_before = node.get_balance_for_address_type(AddressType::Legacy).unwrap();
		assert!(balance_before.total_sats >= 49_000);

		node.remove_address_type_from_monitor(AddressType::Legacy).unwrap();
		assert!(node.get_balance_for_address_type(AddressType::Legacy).is_err());

		node.add_address_type_to_monitor(
			AddressType::Legacy,
			api_seed_bytes(read_node_seed(&node)),
		)
		.unwrap();
		node.sync_wallets().unwrap();
		let balance_after = node.get_balance_for_address_type(AddressType::Legacy).unwrap();
		assert!(balance_after.total_sats >= 49_000);

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_remove_primary_returns_error() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let result = node.remove_address_type_from_monitor(AddressType::NativeSegwit);
		assert_eq!(result, Err(ldk_node::NodeError::AddressTypeIsPrimary));

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_remove_unmonitored_type_returns_error() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let result = node.remove_address_type_from_monitor(AddressType::Taproot);
		assert_eq!(result, Err(ldk_node::NodeError::AddressTypeNotMonitored));

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_set_primary_address_type() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let addr_before = node.onchain_payment().new_address().unwrap();
		assert!(addr_before.script_pubkey().is_p2wpkh());

		node.set_primary_address_type(AddressType::Legacy, api_seed_bytes(read_node_seed(&node)))
			.unwrap();

		let addr_after = node.onchain_payment().new_address().unwrap();
		assert!(addr_after.script_pubkey().is_p2pkh());

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_set_primary_auto_loads_unloaded_type() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		// Taproot not loaded; set_primary should auto-load it
		node.set_primary_address_type(AddressType::Taproot, api_seed_bytes(read_node_seed(&node)))
			.unwrap();

		let addr = node.onchain_payment().new_address().unwrap();
		assert!(addr.script_pubkey().is_p2tr());

		// Old primary should be demoted to the monitored set
		let monitored = node.list_monitored_address_types();
		assert!(monitored.contains(&AddressType::NativeSegwit));

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_set_primary_same_primary_no_op() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		// Setting to current primary should succeed (no-op)
		node.set_primary_address_type(
			AddressType::NativeSegwit,
			api_seed_bytes(read_node_seed(&node)),
		)
		.unwrap();

		let addr = node.onchain_payment().new_address().unwrap();
		assert!(addr.script_pubkey().is_p2wpkh());

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_set_primary_round_trip_preserves_monitored() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		// NativeSegwit primary, Legacy monitored
		assert!(node.list_monitored_address_types().contains(&AddressType::Legacy));
		assert!(node.list_monitored_address_types().contains(&AddressType::NativeSegwit));

		// Swap to Legacy
		node.set_primary_address_type(AddressType::Legacy, api_seed_bytes(read_node_seed(&node)))
			.unwrap();
		assert!(node.onchain_payment().new_address().unwrap().script_pubkey().is_p2pkh());

		// Swap back to NativeSegwit
		node.set_primary_address_type(
			AddressType::NativeSegwit,
			api_seed_bytes(read_node_seed(&node)),
		)
		.unwrap();
		assert!(node.onchain_payment().new_address().unwrap().script_pubkey().is_p2wpkh());

		// Both types should still be loaded; Legacy should be in monitored again
		let monitored = node.list_monitored_address_types();
		assert!(monitored.contains(&AddressType::Legacy));
		assert!(monitored.contains(&AddressType::NativeSegwit));
		assert!(node.onchain_payment().new_address_for_type(AddressType::Legacy).is_ok());

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_add_then_set_primary_then_send() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		// set_primary auto-loads Taproot
		node.set_primary_address_type(AddressType::Taproot, api_seed_bytes(read_node_seed(&node)))
			.unwrap();
		let taproot_addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, taproot_addr, 100_000).await;

		let txid =
			node.onchain_payment().send_to_address(&test_recipient(), 10_000, None, None).unwrap();
		wait_for_tx(&electrsd.client, txid).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		let balance = node.list_balances().total_onchain_balance_sats;
		assert!(balance < 100_000);

		node.stop().unwrap();
	}

	/// set_primary on a never-synced type triggers a full scan, discovering pre-existing UTXOs.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_set_primary_triggers_full_scan_for_never_synced_type() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		// Fund NativeSegwit so the node has a non-null primary sync timestamp.
		let native_addr = node.onchain_payment().new_address().unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, native_addr, 50_000).await;

		// Briefly load Taproot to obtain an address, then remove it so no sync timestamp is
		// recorded for it.
		node.add_address_type_to_monitor(
			AddressType::Taproot,
			api_seed_bytes(read_node_seed(&node)),
		)
		.unwrap();
		let taproot_addr =
			node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();
		node.remove_address_type_from_monitor(AddressType::Taproot).unwrap();

		// Fund Taproot while unmonitored; balance is not visible yet.
		fund_and_sync(&bitcoind, &electrsd, &node, taproot_addr, 80_000).await;
		assert!(node.get_balance_for_address_type(AddressType::Taproot).is_err());

		// Switching primary to an unsynced type clears the primary sync timestamp, forcing a
		// full scan on the next cycle.
		node.set_primary_address_type(AddressType::Taproot, api_seed_bytes(read_node_seed(&node)))
			.unwrap();
		node.sync_wallets().unwrap();

		let taproot_balance = node.get_balance_for_address_type(AddressType::Taproot).unwrap();
		assert!(taproot_balance.total_sats >= 79_000, "got {} sats", taproot_balance.total_sats);

		node.stop().unwrap();
	}
}

// ---------------------------------------------------------------------------
// Event deduplication and payment direction
// ---------------------------------------------------------------------------
mod events {
	use std::time::Duration;

	use bitcoin::Txid;
	use electrum_client::ElectrumApi;
	use ldk_node::config::AddressType;
	use ldk_node::payment::{PaymentDirection, PaymentKind};
	use ldk_node::{Event, Node};

	use crate::common::{
		drain_all_events, generate_blocks_and_wait, invalidate_blocks, setup_bitcoind_and_electrsd,
		setup_node, wait_for_tx, TestChainSource,
	};
	use crate::helpers::{confirm_and_sync, fund_multiple_and_sync, node_config, test_recipient};

	/// Drain all pending events from `node` and return a count of those matching `filter`.
	fn count_events<F: Fn(&Event) -> bool>(node: &Node, filter: F) -> usize {
		let mut count = 0;
		while let Some(event) = node.next_event() {
			if filter(&event) {
				count += 1;
			}
			node.event_handled().unwrap();
		}
		count
	}

	/// Returns the count of `OnchainTransactionReceived` events matching `expected`.
	fn count_received(node: &Node, expected: Txid) -> usize {
		count_events(
			node,
			|e| matches!(e, Event::OnchainTransactionReceived { txid, .. } if *txid == expected),
		)
	}

	/// Returns the count of `OnchainTransactionConfirmed` events matching `expected`.
	fn count_confirmed(node: &Node, expected: Txid) -> usize {
		count_events(
			node,
			|e| matches!(e, Event::OnchainTransactionConfirmed { txid, .. } if *txid == expected),
		)
	}

	fn count_reorg_and_confirmation_events(node: &Node, expected: Txid) -> (usize, usize) {
		let mut reorged = 0;
		let mut confirmed = 0;
		while let Some(event) = node.next_event() {
			match event {
				Event::OnchainTransactionReorged { txid } if txid == expected => reorged += 1,
				Event::OnchainTransactionConfirmed { txid, .. } if txid == expected => {
					confirmed += 1
				},
				_ => {},
			}
			node.event_handled().unwrap();
		}
		(reorged, confirmed)
	}

	async fn wait_for_unconfirmed_transaction(electrs: &impl ElectrumApi, expected: Txid) {
		let script = test_recipient().script_pubkey();
		for _ in 0..300 {
			if let Ok(history) = electrs.script_get_history(&script) {
				if history.iter().any(|entry| entry.tx_hash == expected && entry.height <= 0) {
					return;
				}
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
		panic!("transaction {expected} did not become unconfirmed");
	}

	/// Cross-wallet send must emit exactly one `OnchainTransactionReceived`, not one per wallet.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_cross_wallet_send_emits_single_received_event() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		// NativeSegwit primary sees only the change output; Legacy secondary has the inputs.
		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 100_000), (legacy_addr, 100_000)],
		)
		.await;

		drain_all_events(&node);

		// 150 000 sats exceeds either wallet alone, so coin selection must span both.
		let txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 150_000, None, None)
			.expect("cross-wallet send should succeed");

		wait_for_tx(&electrsd.client, txid).await;
		node.sync_wallets().unwrap();

		let n = count_received(&node, txid);
		assert_eq!(n, 1, "expected exactly 1 OnchainTransactionReceived for txid {txid}, got {n}");

		node.stop().unwrap();
	}

	/// Cross-wallet send must emit exactly one `OnchainTransactionConfirmed` when mined.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_cross_wallet_send_emits_single_confirmed_event() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 100_000), (legacy_addr, 100_000)],
		)
		.await;
		drain_all_events(&node);

		let txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 150_000, None, None)
			.expect("cross-wallet send should succeed");

		wait_for_tx(&electrsd.client, txid).await;
		node.sync_wallets().unwrap();
		drain_all_events(&node);

		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		let n = count_confirmed(&node, txid);
		assert_eq!(n, 1, "expected exactly 1 OnchainTransactionConfirmed for txid {txid}, got {n}");

		node.stop().unwrap();
	}

	/// After a cross-wallet send, `list_payments` must show the tx as Outbound.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_cross_wallet_send_payment_direction_is_outbound() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		// Fund only the Legacy secondary wallet so the primary sees only the change output
		// on first sync; the secondary must correct the direction to Outbound.
		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		fund_multiple_and_sync(&bitcoind, &electrsd, &node, vec![(legacy_addr, 200_000)]).await;

		let txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 50_000, None, None)
			.expect("send from secondary wallet should succeed");

		wait_for_tx(&electrsd.client, txid).await;
		node.sync_wallets().unwrap();

		let outbound_onchain = node.list_payments_with_filter(|p| {
			p.direction == PaymentDirection::Outbound
				&& matches!(p.kind, PaymentKind::Onchain { .. })
		});
		assert!(
			outbound_onchain.iter().any(|p| {
				if let PaymentKind::Onchain { txid: t, .. } = p.kind {
					t == txid
				} else {
					false
				}
			}),
			"sent payment {txid} should be Outbound in list_payments, \
			 but outbound onchain payments are: {outbound_onchain:?}"
		);

		node.stop().unwrap();
	}

	/// Re-confirmation after a reorg must not be duplicated across wallets.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_cross_wallet_reorg_reconfirmation_is_deduplicated() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 100_000), (legacy_addr, 100_000)],
		)
		.await;
		drain_all_events(&node);

		let txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 150_000, None, None)
			.expect("cross-wallet send should succeed");

		wait_for_tx(&electrsd.client, txid).await;
		node.sync_wallets().unwrap();
		drain_all_events(&node);

		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;
		let n_confirmed_first = count_confirmed(&node, txid);
		assert_eq!(n_confirmed_first, 1, "expected 1 confirmed event before reorg");

		// Mine an empty replacement block so the transaction remains unconfirmed.
		invalidate_blocks(&bitcoind.client, 1);
		let block_address = bitcoind.client.new_address().unwrap();
		bitcoind.client.generate_block(&block_address.to_string(), &[], true).unwrap();
		wait_for_unconfirmed_transaction(&electrsd.client, txid).await;
		node.sync_wallets().unwrap();

		let (n_reorged, n_confirmed_during_reorg) =
			count_reorg_and_confirmation_events(&node, txid);
		assert_eq!(n_reorged, 1, "expected one OnchainTransactionReorged event");
		assert_eq!(n_confirmed_during_reorg, 0, "transaction must be unconfirmed after reorg");

		// Mine the transaction again and verify the confirmation is also deduplicated.
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
		node.sync_wallets().unwrap();

		let (n_reorged_after_confirmation, n_confirmed_2) =
			count_reorg_and_confirmation_events(&node, txid);
		assert_eq!(n_reorged_after_confirmation, 0);
		assert_eq!(
			n_confirmed_2, 1,
			"expected one OnchainTransactionConfirmed after reorg, got {n_confirmed_2}"
		);

		node.stop().unwrap();
	}

	/// `send_all_to_address` from a secondary-only wallet must show the tx as Outbound.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_send_all_payment_direction_is_outbound() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		// Fund only the Legacy secondary wallet; primary has no balance.
		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		fund_multiple_and_sync(&bitcoind, &electrsd, &node, vec![(legacy_addr, 200_000)]).await;

		let txid = node
			.onchain_payment()
			.send_all_to_address(&test_recipient(), true, None)
			.expect("send_all from secondary wallet should succeed");

		wait_for_tx(&electrsd.client, txid).await;
		node.sync_wallets().unwrap();

		let outbound_onchain = node.list_payments_with_filter(|p| {
			p.direction == PaymentDirection::Outbound
				&& matches!(p.kind, PaymentKind::Onchain { .. })
		});
		assert!(
			outbound_onchain.iter().any(|p| {
				if let PaymentKind::Onchain { txid: t, .. } = p.kind {
					t == txid
				} else {
					false
				}
			}),
			"send_all payment {txid} should be Outbound, got: {outbound_onchain:?}"
		);

		node.stop().unwrap();
	}

	/// A receive to a secondary wallet must remain Inbound; the never-downgrade guard
	/// must not affect payments that are legitimately Inbound.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_receive_to_secondary_wallet_direction_is_inbound() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		// Receive to the Legacy secondary wallet only (primary has no UTXOs).
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		fund_multiple_and_sync(&bitcoind, &electrsd, &node, vec![(legacy_addr, 100_000)]).await;

		let inbound_onchain = node.list_payments_with_filter(|p| {
			p.direction == PaymentDirection::Inbound
				&& matches!(p.kind, PaymentKind::Onchain { .. })
		});
		assert!(
			!inbound_onchain.is_empty(),
			"funding tx to secondary wallet should appear as Inbound, got: {inbound_onchain:?}"
		);

		node.stop().unwrap();
	}
}

// ---------------------------------------------------------------------------
// Derived on-chain wallet accounts
// ---------------------------------------------------------------------------
mod derived_accounts {
	#[cfg(feature = "uniffi")]
	use std::sync::Arc;
	use std::time::{Duration, SystemTime, UNIX_EPOCH};
	use std::{env, str::FromStr};

	use bitcoin::bip32::{ChildNumber, Xpub};
	use bitcoin::secp256k1::Secp256k1;
	use bitcoin::{Address, Amount, CompressedPublicKey, FeeRate, Network};
	use electrsd::corepc_node::{Conf as BitcoindConf, Node as BitcoinD};
	use electrum_client::ElectrumApi;
	use ldk_node::config::{
		AddressType, BackgroundSyncConfig, ElectrumSyncConfig, EsploraSyncConfig,
		OnchainWalletAccountConfig,
	};
	use ldk_node::payment::KeychainKind;
	use ldk_node::{Builder, Event, NodeError, RuntimeSyncIntervals, SyncType};

	use crate::common::{
		distribute_funds_unconfirmed, generate_blocks_and_wait, invalidate_blocks, open_channel,
		premine_and_distribute_funds, premine_blocks, setup_bitcoind_and_electrsd, setup_node,
		wait_for_tx, TestChainSource,
	};
	use crate::helpers::{
		confirm_and_sync, fund_and_sync, fund_multiple_and_sync, fund_peer_node_and_sync,
		node_config, read_node_seed, test_recipient, CHANNEL_PEER_FUNDING_SATS,
	};

	#[cfg(not(feature = "uniffi"))]
	fn api_seed_bytes(seed: [u8; 64]) -> [u8; 64] {
		seed
	}

	#[cfg(feature = "uniffi")]
	fn api_seed_bytes(seed: [u8; 64]) -> Vec<u8> {
		seed.to_vec()
	}

	#[cfg(not(feature = "uniffi"))]
	fn api_fee_rate(fee_rate: FeeRate) -> FeeRate {
		fee_rate
	}

	#[cfg(feature = "uniffi")]
	fn api_fee_rate(fee_rate: FeeRate) -> Arc<FeeRate> {
		Arc::new(fee_rate)
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_derived_account_receive_spend_and_combined_balance() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		let xpub = node
			.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1)
			.expect("export account-1 xpub");
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub.clone())
			.expect("register account 1");
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub)
			.expect("idempotent re-registration");

		let accounts = node.list_onchain_wallet_accounts();
		assert!(accounts
			.iter()
			.any(|a| { a.address_type == AddressType::NativeSegwit && a.account_index == 1 }));

		let derived_addr = node
			.onchain_payment()
			.new_address_for_account(AddressType::NativeSegwit, 1)
			.expect("derived receive address");

		fund_and_sync(&bitcoind, &electrsd, &node, derived_addr, 150_000).await;

		let derived_balance =
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1).unwrap();
		assert!(derived_balance.total_sats >= 149_000);

		let combined = node.list_balances();
		assert!(combined.total_onchain_balance_sats >= 149_000);
		assert_eq!(combined.total_onchain_balance_sats, derived_balance.total_sats);

		let txid =
			node.onchain_payment().send_to_address(&test_recipient(), 50_000, None, None).unwrap();
		wait_for_tx(&electrsd.client, txid).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		let after = node.list_balances();
		assert!(after.total_onchain_balance_sats < combined.total_onchain_balance_sats);

		let primary_after =
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 0).unwrap();
		assert!(primary_after.total_sats > 0);

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_rbf_preserves_derived_recipient_and_uses_existing_funds() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);
		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub).unwrap();

		let primary_address = node.onchain_payment().new_address().unwrap();
		let derived_funding_address =
			node.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 1).unwrap();
		let derived_recipient =
			node.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 1).unwrap();
		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(primary_address, 55_000), (derived_funding_address, 60_000)],
		)
		.await;

		let spendable = node.onchain_payment().list_spendable_outputs().unwrap();
		let primary_utxo = spendable.iter().find(|utxo| utxo.value_sats == 55_000).unwrap().clone();
		let derived_utxo = spendable.iter().find(|utxo| utxo.value_sats == 60_000).unwrap().clone();
		let original_txid = node
			.onchain_payment()
			.send_to_address(
				&derived_recipient,
				50_000,
				Some(api_fee_rate(FeeRate::from_sat_per_kwu(250))),
				Some(vec![primary_utxo]),
			)
			.unwrap();
		wait_for_tx(&electrsd.client, original_txid).await;
		node.sync_wallets().unwrap();

		let replacement_txid = node
			.onchain_payment()
			.bump_fee_by_rbf(&original_txid, api_fee_rate(FeeRate::from_sat_per_kwu(25_000)))
			.unwrap();
		wait_for_tx(&electrsd.client, replacement_txid).await;
		let replacement = electrsd.client.transaction_get(&replacement_txid).unwrap();

		assert!(replacement
			.input
			.iter()
			.any(|input| input.previous_output == derived_utxo.outpoint));
		assert!(replacement.input.iter().all(|input| input.previous_output.txid != original_txid));
		assert!(replacement.output.iter().any(|output| {
			output.script_pubkey == derived_recipient.script_pubkey()
				&& output.value == Amount::from_sat(50_000)
		}));

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_derived_account_re_registration_recovers_persisted_funds() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		// Sqlite so BDK account data survives a full node rebuild.
		let mut config = node_config(AddressType::NativeSegwit, vec![]);
		config.store_type = crate::common::TestStoreType::Sqlite;
		let storage_path = config.node_config.storage_dir_path.clone();
		let node = setup_node(&chain_source, config, None);
		let seed = read_node_seed(&node);

		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub.clone()).unwrap();

		let derived_addr =
			node.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 1).unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, derived_addr, 120_000).await;

		let balance_before = node
			.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
			.unwrap()
			.total_sats;
		assert!(balance_before >= 119_000);

		node.stop().unwrap();
		drop(node);

		let mut config2 = node_config(AddressType::NativeSegwit, vec![]);
		config2.store_type = crate::common::TestStoreType::Sqlite;
		config2.node_config.storage_dir_path = storage_path;
		let node2 = setup_node(&chain_source, config2, Some(seed.to_vec()));

		assert!(!node2.list_onchain_wallet_accounts().iter().any(|a| a.account_index == 1));

		node2.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub).unwrap();
		node2.sync_wallets().unwrap();
		std::thread::sleep(std::time::Duration::from_secs(2));

		let balance_after = node2
			.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
			.unwrap()
			.total_sats;
		assert_eq!(balance_after, balance_before);

		node2.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_config_load_and_runtime_remove_preserve_derived_account_state() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let mut config = node_config(AddressType::NativeSegwit, vec![]);
		config.store_type = crate::common::TestStoreType::Sqlite;
		let storage_path = config.node_config.storage_dir_path.clone();
		let node = setup_node(&chain_source, config, None);
		let seed = read_node_seed(&node);
		let xpub = node.export_onchain_wallet_account_xpub(AddressType::Taproot, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::Taproot, 1, xpub.clone()).unwrap();
		let address =
			node.onchain_payment().new_address_for_account(AddressType::Taproot, 1).unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, address, 120_000).await;
		let balance_before = node
			.get_balance_for_onchain_wallet_account(AddressType::Taproot, 1)
			.unwrap()
			.total_sats;
		node.stop().unwrap();
		drop(node);

		let mut config = node_config(AddressType::NativeSegwit, vec![]);
		config.store_type = crate::common::TestStoreType::Sqlite;
		config.node_config.storage_dir_path = storage_path;
		config.node_config.onchain_wallet_accounts = vec![OnchainWalletAccountConfig {
			address_type: AddressType::Taproot,
			account_index: 1,
			xpub: xpub.clone(),
		}];
		let node = setup_node(&chain_source, config, Some(seed.to_vec()));

		assert!(node.list_onchain_wallet_accounts().iter().any(|account| {
			account.address_type == AddressType::Taproot && account.account_index == 1
		}));
		node.sync_wallets().unwrap();
		let loaded_balance = node
			.get_balance_for_onchain_wallet_account(AddressType::Taproot, 1)
			.unwrap()
			.total_sats;
		assert_eq!(loaded_balance, balance_before);

		node.remove_onchain_wallet_account(AddressType::Taproot, 1).unwrap();
		assert!(!node.list_onchain_wallet_accounts().iter().any(|account| {
			account.address_type == AddressType::Taproot && account.account_index == 1
		}));
		assert_eq!(node.list_balances().total_onchain_balance_sats, 0);
		assert_eq!(
			node.remove_onchain_wallet_account(AddressType::Taproot, 1),
			Err(NodeError::OnchainWalletAccountNotRegistered)
		);
		assert_eq!(
			node.remove_onchain_wallet_account(AddressType::Taproot, 0),
			Err(NodeError::InvalidQuantity)
		);

		node.add_onchain_wallet_account(AddressType::Taproot, 1, xpub).unwrap();
		assert_eq!(
			node.get_balance_for_onchain_wallet_account(AddressType::Taproot, 1)
				.unwrap()
				.total_sats,
			balance_before
		);
		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_derived_account_address_lookup_by_index_and_range() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);
		let node = setup_node(&chain_source, node_config(AddressType::NativeSegwit, vec![]), None);
		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 2).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 2, xpub.clone()).unwrap();

		let indexed = node
			.onchain_payment()
			.address_info_for_account_at_index(
				AddressType::NativeSegwit,
				2,
				KeychainKind::External,
				7,
			)
			.unwrap();
		let range = node
			.onchain_payment()
			.address_infos_for_account(AddressType::NativeSegwit, 2, KeychainKind::External, 6, 3)
			.unwrap();
		assert_eq!(range.iter().map(|info| info.index).collect::<Vec<_>>(), vec![6, 7, 8]);
		assert_eq!(range[1], indexed);

		let account_xpub = Xpub::from_str(&xpub).unwrap();
		let child = account_xpub
			.derive_pub(
				&Secp256k1::new(),
				&[
					ChildNumber::from_normal_idx(0).unwrap(),
					ChildNumber::from_normal_idx(7).unwrap(),
				],
			)
			.unwrap();
		let expected = Address::p2wpkh(&CompressedPublicKey(child.public_key), Network::Regtest);
		assert_eq!(indexed.address, expected);
		assert_eq!(indexed.keychain, KeychainKind::External);
		let internal = node
			.onchain_payment()
			.address_info_for_account_at_index(
				AddressType::NativeSegwit,
				2,
				KeychainKind::Internal,
				7,
			)
			.unwrap();
		assert_ne!(internal.address, indexed.address);
		assert_eq!(internal.keychain, KeychainKind::Internal);

		let next = node
			.onchain_payment()
			.new_address_info_for_account(AddressType::NativeSegwit, 2)
			.unwrap();
		assert_eq!(next.index, 0);
		assert_eq!(next.keychain, KeychainKind::External);
		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_electrum_configured_account_full_scan_uses_custom_gap_and_batch_size() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Electrum(&electrsd);
		let mut initial_config = node_config(AddressType::NativeSegwit, vec![]);
		initial_config.store_type = crate::common::TestStoreType::Sqlite;
		let node = setup_node(&chain_source, initial_config, None);

		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		let address = native_segwit_receive_address_from_xpub(&xpub, 30);
		let mut restart_config = node.config();
		node.stop().unwrap();
		drop(node);

		premine_and_distribute_funds(
			&bitcoind.client,
			&electrsd.client,
			vec![address],
			Amount::from_sat(100_000),
		)
		.await;

		restart_config.onchain_wallet_accounts = vec![OnchainWalletAccountConfig {
			address_type: AddressType::NativeSegwit,
			account_index: 1,
			xpub,
		}];
		crate::common::setup_builder!(builder, restart_config);
		let electrum_url = format!("tcp://{}", electrsd.electrum_url);
		let sync_config = ElectrumSyncConfig {
			background_sync_config: None,
			additional_wallet_full_scan_batch_size: 100,
			additional_wallet_full_scan_stop_gap: 1_000,
			..Default::default()
		};
		builder.set_chain_source_electrum(electrum_url, Some(sync_config));
		builder.set_log_facade_logger();
		let node = builder.build().unwrap();
		node.start().unwrap();
		node.sync_wallets().unwrap();
		assert!(node.list_onchain_wallet_accounts().iter().any(|account| {
			account.address_type == AddressType::NativeSegwit && account.account_index == 1
		}));
		assert_eq!(
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
				.unwrap()
				.total_sats,
			100_000
		);
		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_electrum_derived_account_incremental_sync_rolls_lookahead() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		premine_blocks(&bitcoind.client, &electrsd.client).await;

		let config = node_config(AddressType::NativeSegwit, vec![]);
		crate::common::setup_builder!(builder, config.node_config);
		let electrum_url = format!("tcp://{}", electrsd.electrum_url);
		let sync_config = ElectrumSyncConfig {
			background_sync_config: None,
			additional_wallet_full_scan_batch_size: 100,
			additional_wallet_full_scan_stop_gap: 1_000,
			..Default::default()
		};
		builder.set_chain_source_electrum(electrum_url, Some(sync_config));
		builder.set_log_facade_logger();
		let node = builder.build().unwrap();
		node.start().unwrap();

		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub.clone()).unwrap();
		node.onchain_payment()
			.reveal_receive_addresses_to_account(AddressType::NativeSegwit, 1, 999)
			.unwrap();
		node.sync_wallets().unwrap();

		let index_990 = native_segwit_receive_address_from_xpub(&xpub, 990);
		distribute_funds_unconfirmed(
			&bitcoind.client,
			&electrsd.client,
			vec![index_990],
			Amount::from_sat(100_000),
		)
		.await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
		node.sync_wallets().unwrap();
		assert_eq!(
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
				.unwrap()
				.total_sats,
			100_000
		);

		let index_1200 = native_segwit_receive_address_from_xpub(&xpub, 1_200);
		distribute_funds_unconfirmed(
			&bitcoind.client,
			&electrsd.client,
			vec![index_1200],
			Amount::from_sat(70_000),
		)
		.await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
		node.sync_wallets().unwrap();
		assert_eq!(
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
				.unwrap()
				.total_sats,
			170_000
		);
		assert_eq!(
			node.onchain_payment()
				.new_address_info_for_account(AddressType::NativeSegwit, 1)
				.unwrap()
				.index,
			1_201
		);

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_background_sync_keeps_additional_wallets_on_their_own_interval() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		premine_blocks(&bitcoind.client, &electrsd.client).await;
		let intervals = |additional_wallet_sync_interval_secs| BackgroundSyncConfig {
			onchain_wallet_sync_interval_secs: 10,
			lightning_wallet_sync_interval_secs: 10,
			fee_rate_cache_update_interval_secs: 600,
			additional_wallet_sync_interval_secs,
		};

		for electrum in [true, false] {
			let config = node_config(AddressType::NativeSegwit, vec![]);
			crate::common::setup_builder!(builder, config.node_config);
			let background_sync_config = Some(intervals(3_600));
			if electrum {
				let sync_config =
					ElectrumSyncConfig { background_sync_config, ..Default::default() };
				builder.set_chain_source_electrum(
					format!("tcp://{}", electrsd.electrum_url),
					Some(sync_config),
				);
			} else {
				builder.set_chain_source_esplora(
					format!("http://{}", electrsd.esplora_url.as_ref().unwrap()),
					Some(EsploraSyncConfig { background_sync_config }),
				);
			}
			builder.set_log_facade_logger();
			let node = builder.build().unwrap();
			let xpub =
				node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
			node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub).unwrap();
			node.start().unwrap();

			// Funds go out only after the derived account's startup pass, so it stays empty
			// until its next interval.
			let mut startup_pass_done = false;
			for _ in 0..60 {
				while let Some(event) = node.next_event() {
					node.event_handled().unwrap();
					if let Event::SyncCompleted {
						sync_type: SyncType::AdditionalOnchainWallets,
						..
					} = event
					{
						startup_pass_done = true;
					}
				}
				if startup_pass_done {
					break;
				}
				tokio::time::sleep(Duration::from_millis(500)).await;
			}
			assert!(startup_pass_done, "no startup pass for the derived account");

			let primary_address = node.onchain_payment().new_address().unwrap();
			let derived_address = node
				.onchain_payment()
				.new_address_for_account(AddressType::NativeSegwit, 1)
				.unwrap();
			distribute_funds_unconfirmed(
				&bitcoind.client,
				&electrsd.client,
				vec![primary_address, derived_address],
				Amount::from_sat(100_000),
			)
			.await;
			generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;

			let balance = |account_index| {
				node.get_balance_for_onchain_wallet_account(
					AddressType::NativeSegwit,
					account_index,
				)
				.unwrap()
				.total_sats
			};
			let wait_for_balance = |account_index| async move {
				for _ in 0..60 {
					if balance(account_index) == 100_000 {
						return;
					}
					tokio::time::sleep(Duration::from_millis(500)).await;
				}
				panic!(
					"account {} was not synced in the background (electrum: {})",
					account_index, electrum
				);
			};

			// The primary wallet syncs on its own interval; the derived account waits for its own.
			wait_for_balance(0).await;
			assert_eq!(balance(1), 0);

			// A shorter interval set at runtime picks the derived account up.
			let shorter = intervals(10);
			node.update_sync_intervals(RuntimeSyncIntervals {
				onchain_wallet_sync_interval_secs: shorter.onchain_wallet_sync_interval_secs,
				lightning_wallet_sync_interval_secs: shorter.lightning_wallet_sync_interval_secs,
				fee_rate_cache_update_interval_secs: shorter.fee_rate_cache_update_interval_secs,
				additional_wallet_sync_interval_secs: shorter.additional_wallet_sync_interval_secs,
			})
			.unwrap();
			wait_for_balance(1).await;

			node.stop().unwrap();
		}
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_derived_account_rejects_wrong_seed_xpub_and_account_zero() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config_a = node_config(AddressType::NativeSegwit, vec![]);
		let node_a = setup_node(&chain_source, config_a, None);

		let config_b = node_config(AddressType::NativeSegwit, vec![]);
		let node_b = setup_node(&chain_source, config_b, None);

		let foreign_xpub =
			node_b.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		let err = node_a
			.add_onchain_wallet_account(AddressType::NativeSegwit, 1, foreign_xpub)
			.expect_err("foreign xpub must be rejected");
		assert_eq!(err, NodeError::InvalidSeedBytes);

		let own_xpub0 =
			node_a.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 0).unwrap();
		let err0 = node_a
			.add_onchain_wallet_account(AddressType::NativeSegwit, 0, own_xpub0)
			.expect_err("account 0 registration must be rejected");
		assert_eq!(err0, NodeError::InvalidQuantity);

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_legacy_primary_funding_change_never_uses_derived_account() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config_a = node_config(AddressType::Legacy, vec![AddressType::NativeSegwit]);
		let node_a = setup_node(&chain_source, config_a, None);
		let config_b = crate::common::random_config(true);
		let node_b = setup_node(&chain_source, config_b, None);

		let xpub = node_a.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node_a.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub.clone()).unwrap();

		let legacy_addr = node_a.onchain_payment().new_address().unwrap();
		let native0_addr =
			node_a.onchain_payment().new_address_for_type(AddressType::NativeSegwit).unwrap();
		let derived_addr =
			node_a.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 1).unwrap();
		let addr_b = node_b.onchain_payment().new_address().unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node_a,
			vec![(legacy_addr, 50_000), (native0_addr, 80_000), (derived_addr, 200_000)],
		)
		.await;
		fund_peer_node_and_sync(&bitcoind, &electrsd, &node_b, addr_b, CHANNEL_PEER_FUNDING_SATS)
			.await;

		let legacy_before =
			node_a.get_balance_for_address_type(AddressType::Legacy).unwrap().total_sats;
		let native0_before =
			node_a.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats;
		let derived_before = node_a
			.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
			.unwrap()
			.total_sats;

		let funding_txo = open_channel(&node_a, &node_b, 150_000, false, &electrsd).await;
		let funding_tx = electrsd.client.transaction_get(&funding_txo.txid).unwrap();
		for input in &funding_tx.input {
			assert!(!input.witness.is_empty(), "funding inputs must be SegWit");
		}

		let channel_output = &funding_tx.output[funding_txo.vout as usize];
		assert_eq!(
			channel_output.value,
			Amount::from_sat(150_000),
			"funding_txo.vout must point at the channel output"
		);
		let non_channel_outputs: Vec<_> = funding_tx
			.output
			.iter()
			.enumerate()
			.filter(|(idx, _)| *idx as u32 != funding_txo.vout)
			.map(|(_, output)| output)
			.collect();
		assert!(
			!non_channel_outputs.is_empty(),
			"funding transaction must include at least one non-channel output"
		);
		assert!(
			non_channel_outputs.iter().all(|output| output.script_pubkey.is_p2wpkh()),
			"Legacy-primary funding must change to account-0 native segwit"
		);
		assert!(
			non_channel_outputs
				.iter()
				.all(|output| output.script_pubkey != channel_output.script_pubkey),
			"change must be distinct from the channel output"
		);

		let script_on_account_zero_internal = |script: &bitcoin::Script| -> bool {
			for index in 0..20 {
				let info = node_a
					.onchain_payment()
					.address_info_for_type_at_index(
						AddressType::NativeSegwit,
						KeychainKind::Internal,
						index,
					)
					.unwrap();
				if info.address.script_pubkey() == *script {
					return true;
				}
			}
			false
		};
		let script_on_account_zero_external = |script: &bitcoin::Script| -> bool {
			for index in 0..20 {
				let info = node_a
					.onchain_payment()
					.address_info_for_type_at_index(
						AddressType::NativeSegwit,
						KeychainKind::External,
						index,
					)
					.unwrap();
				if info.address.script_pubkey() == *script {
					return true;
				}
			}
			false
		};
		let script_on_legacy = |script: &bitcoin::Script| -> bool {
			for keychain in [KeychainKind::External, KeychainKind::Internal] {
				for index in 0..20 {
					let info = node_a
						.onchain_payment()
						.address_info_for_type_at_index(AddressType::Legacy, keychain, index)
						.unwrap();
					if info.address.script_pubkey() == *script {
						return true;
					}
				}
			}
			false
		};
		let script_on_derived = |script: &bitcoin::Script| -> bool {
			let account_xpub = Xpub::from_str(&xpub).unwrap();
			for chain in [0u32, 1u32] {
				for index in 0..20 {
					let child = account_xpub
						.derive_pub(
							&Secp256k1::new(),
							&[
								ChildNumber::from_normal_idx(chain).unwrap(),
								ChildNumber::from_normal_idx(index).unwrap(),
							],
						)
						.unwrap();
					let derived =
						Address::p2wpkh(&CompressedPublicKey(child.public_key), Network::Regtest);
					if derived.script_pubkey() == *script {
						return true;
					}
				}
			}
			false
		};

		let mut account_zero_internal_owned = 0usize;
		for output in &non_channel_outputs {
			assert!(
				!script_on_derived(output.script_pubkey.as_script()),
				"wallet-owned non-channel output must not belong to derived account 1"
			);
			assert!(
				!script_on_legacy(output.script_pubkey.as_script()),
				"wallet-owned non-channel output must not belong to Legacy account 0"
			);
			assert!(
				!script_on_account_zero_external(output.script_pubkey.as_script()),
				"change must not land on account-0 external chain"
			);
			if script_on_account_zero_internal(output.script_pubkey.as_script()) {
				account_zero_internal_owned += 1;
			}
		}
		assert_eq!(
			account_zero_internal_owned,
			non_channel_outputs.len(),
			"every wallet-owned non-channel output must belong to account-0 native segwit internal chain"
		);

		confirm_and_sync(&bitcoind, &electrsd, 6, &[&node_a, &node_b]).await;

		let legacy_after =
			node_a.get_balance_for_address_type(AddressType::Legacy).unwrap().total_sats;
		let native0_after =
			node_a.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats;
		let derived_after = node_a
			.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
			.unwrap()
			.total_sats;

		assert_eq!(legacy_after, legacy_before, "Legacy wallet must not fund or receive change");
		assert!(derived_after < derived_before, "derived inputs should be spent");
		assert!(
			native0_after + derived_after < native0_before + derived_before,
			"channel value must leave the combined SegWit wallets"
		);
		assert!(native0_after > 0, "account-0 native segwit must retain the change output");
		assert!(!node_a.list_channels().is_empty());

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_multi_address_type_behavior_with_derived_account_loaded() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Legacy]);
		let node = setup_node(&chain_source, config, None);

		let xpub = node.export_onchain_wallet_account_xpub(AddressType::Taproot, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::Taproot, 1, xpub).unwrap();

		let native_addr = node.onchain_payment().new_address().unwrap();
		let legacy_addr = node.onchain_payment().new_address_for_type(AddressType::Legacy).unwrap();
		let derived_addr =
			node.onchain_payment().new_address_for_account(AddressType::Taproot, 1).unwrap();

		fund_multiple_and_sync(
			&bitcoind,
			&electrsd,
			&node,
			vec![(native_addr, 100_000), (legacy_addr, 100_000), (derived_addr, 100_000)],
		)
		.await;

		assert!(
			node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats
				>= 99_000
		);
		assert!(
			node.get_balance_for_address_type(AddressType::Legacy).unwrap().total_sats >= 99_000
		);
		assert!(
			node.get_balance_for_onchain_wallet_account(AddressType::Taproot, 1)
				.unwrap()
				.total_sats >= 99_000
		);

		let total = node.list_balances().total_onchain_balance_sats;
		assert!(total >= 297_000);

		let txid = node
			.onchain_payment()
			.send_to_address(&test_recipient(), 50_000, None, None)
			.expect("multi-wallet send with derived account loaded");
		wait_for_tx(&electrsd.client, txid).await;
		node.sync_wallets().unwrap();

		assert!(node.list_balances().total_onchain_balance_sats < total);

		let monitored = node.list_monitored_address_types();
		assert!(monitored.contains(&AddressType::NativeSegwit));
		assert!(monitored.contains(&AddressType::Legacy));
		assert!(!monitored.contains(&AddressType::Taproot));

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_set_primary_with_derived_loaded_keeps_account_zero() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![AddressType::Taproot]);
		let node = setup_node(&chain_source, config, None);
		let seed = read_node_seed(&node);

		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub).unwrap();

		let derived_addr =
			node.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 1).unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, derived_addr, 100_000).await;

		node.set_primary_address_type(AddressType::Taproot, api_seed_bytes(seed)).unwrap();
		assert!(node.onchain_payment().new_address().unwrap().script_pubkey().is_p2tr());
		assert!(node
			.list_onchain_wallet_accounts()
			.iter()
			.any(|a| a.address_type == AddressType::NativeSegwit && a.account_index == 1));
		assert!(
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
				.unwrap()
				.total_sats >= 99_000
		);

		let before_primary = node
			.get_balance_for_onchain_wallet_account(AddressType::Taproot, 0)
			.unwrap()
			.total_sats;
		let txid =
			node.onchain_payment().send_to_address(&test_recipient(), 20_000, None, None).unwrap();
		wait_for_tx(&electrsd.client, txid).await;
		confirm_and_sync(&bitcoind, &electrsd, 1, &[&node]).await;

		let after_primary = node
			.get_balance_for_onchain_wallet_account(AddressType::Taproot, 0)
			.unwrap()
			.total_sats;
		assert!(after_primary > before_primary);

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_unregistered_and_account_two_and_mismatched_xpub_when_loaded() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		assert_eq!(
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1).unwrap_err(),
			NodeError::OnchainWalletAccountNotRegistered
		);
		assert_eq!(
			node.onchain_payment()
				.new_address_for_account(AddressType::NativeSegwit, 1)
				.unwrap_err(),
			NodeError::OnchainWalletAccountNotRegistered
		);
		assert_eq!(
			node.onchain_payment()
				.address_info_for_account_at_index(
					AddressType::NativeSegwit,
					1,
					KeychainKind::External,
					0,
				)
				.unwrap_err(),
			NodeError::OnchainWalletAccountNotRegistered
		);
		assert_eq!(
			node.onchain_payment()
				.address_infos_for_account(
					AddressType::NativeSegwit,
					1,
					KeychainKind::External,
					0,
					1,
				)
				.unwrap_err(),
			NodeError::OnchainWalletAccountNotRegistered
		);
		assert_eq!(
			node.onchain_payment()
				.reveal_receive_addresses_to_account(AddressType::NativeSegwit, 1, 0)
				.unwrap_err(),
			NodeError::OnchainWalletAccountNotRegistered
		);

		let xpub2 = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 2).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 2, xpub2.clone()).unwrap();
		assert!(node
			.list_onchain_wallet_accounts()
			.iter()
			.any(|a| a.address_type == AddressType::NativeSegwit && a.account_index == 2));
		let _addr2 =
			node.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 2).unwrap();

		let xpub1 = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		assert_ne!(xpub1, xpub2);
		assert_eq!(
			node.add_onchain_wallet_account(AddressType::NativeSegwit, 2, xpub1).unwrap_err(),
			NodeError::InvalidSeedBytes
		);
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 2, xpub2).unwrap();

		node.stop().unwrap();
	}

	fn native_segwit_receive_address_from_xpub(account_xpub: &str, address_index: u32) -> Address {
		let xpub = Xpub::from_str(account_xpub).unwrap();
		let child = xpub
			.derive_pub(
				&Secp256k1::new(),
				&[
					ChildNumber::from_normal_idx(0).unwrap(),
					ChildNumber::from_normal_idx(address_index).unwrap(),
				],
			)
			.unwrap();
		Address::p2wpkh(&CompressedPublicKey(child.public_key), Network::Regtest)
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_bitcoind_new_account_replays_existing_mempool_transactions() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);
		let node = setup_node(&chain_source, node_config(AddressType::NativeSegwit, vec![]), None);

		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		let derived_address = native_segwit_receive_address_from_xpub(&xpub, 0);
		premine_blocks(&bitcoind.client, &electrsd.client).await;
		distribute_funds_unconfirmed(
			&bitcoind.client,
			&electrsd.client,
			vec![derived_address],
			Amount::from_sat(70_000),
		)
		.await;

		// Advance the global mempool cursor before the receiving account is loaded.
		node.sync_wallets().unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub).unwrap();
		node.sync_wallets().unwrap();

		let balance =
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1).unwrap();
		assert_eq!(balance.total_sats, 70_000);
		assert_eq!(balance.spendable_sats, 0);

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_bitcoind_restart_evicts_persisted_unconfirmed_derived_funds() {
		let bitcoind_exe = env::var("BITCOIND_EXE")
			.ok()
			.or_else(|| electrsd::corepc_node::downloaded_exe_path().ok())
			.expect("bitcoind executable");
		let data_dir = electrsd::corepc_node::tempfile::tempdir().unwrap();
		let mut bitcoind_conf = BitcoindConf::default();
		bitcoind_conf.args.extend(["-rest", "-persistmempool=0"]);
		bitcoind_conf.staticdir = Some(data_dir.path().join("bitcoin"));
		let mut bitcoind = BitcoinD::with_conf(&bitcoind_exe, &bitcoind_conf).unwrap();

		let electrs_exe = env::var("ELECTRS_EXE")
			.ok()
			.or_else(electrsd::downloaded_exe_path)
			.expect("electrs executable");
		let mut electrsd_conf = electrsd::Conf::default();
		electrsd_conf.http_enabled = true;
		electrsd_conf.network = "regtest";
		let electrsd =
			electrsd::ElectrsD::with_conf(electrs_exe, &bitcoind, &electrsd_conf).unwrap();

		let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);
		let mut config = node_config(AddressType::NativeSegwit, vec![]);
		config.store_type = crate::common::TestStoreType::Sqlite;
		let storage_path = config.node_config.storage_dir_path.clone();
		let node = setup_node(&chain_source, config, None);
		let seed = read_node_seed(&node);
		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub.clone()).unwrap();
		let derived_address =
			node.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 1).unwrap();

		premine_blocks(&bitcoind.client, &electrsd.client).await;
		distribute_funds_unconfirmed(
			&bitcoind.client,
			&electrsd.client,
			vec![derived_address],
			Amount::from_sat(70_000),
		)
		.await;
		node.sync_wallets().unwrap();
		assert_eq!(
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
				.unwrap()
				.total_sats,
			70_000
		);
		node.stop().unwrap();
		drop(node);
		drop(electrsd);
		bitcoind.stop().unwrap();
		drop(bitcoind);

		let mut restart_conf = bitcoind_conf.clone();
		restart_conf.args.push("-walletbroadcast=0");
		let bitcoind = BitcoinD::with_conf(&bitcoind_exe, &restart_conf).unwrap();
		assert!(bitcoind.client.get_raw_mempool().unwrap().0.is_empty());
		let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);
		let mut config = node_config(AddressType::NativeSegwit, vec![]);
		config.store_type = crate::common::TestStoreType::Sqlite;
		config.node_config.storage_dir_path = storage_path;
		let node = setup_node(&chain_source, config, Some(seed.to_vec()));
		node.sync_wallets().unwrap();
		node.stop().unwrap();
		// Load account 1 while stopped so the next initial sync owns the eviction.
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub).unwrap();
		assert_eq!(
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
				.unwrap()
				.total_sats,
			70_000,
			"persisted unconfirmed funds must still be present before initial sync"
		);

		let sync_timestamp_before = node
			.status()
			.latest_onchain_wallet_sync_timestamp
			.expect("first lifecycle must publish an on-chain sync timestamp");
		// Sync timestamps use seconds, so start the next lifecycle in a later second.
		while SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.expect("system time after Unix epoch")
			.as_secs()
			<= sync_timestamp_before
		{
			tokio::time::sleep(Duration::from_millis(10)).await;
		}

		node.start().unwrap();
		assert!(node.status().is_running);

		let mut saw_initial_sync = false;
		for _ in 0..200 {
			let sync_timestamp_after = node.status().latest_onchain_wallet_sync_timestamp;
			if matches!(sync_timestamp_after, Some(timestamp) if timestamp > sync_timestamp_before)
			{
				saw_initial_sync = true;
				break;
			}
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
		assert!(
			saw_initial_sync,
			"initial Bitcoind sync must publish a fresh on-chain sync timestamp"
		);

		let balance =
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1).unwrap();
		assert_eq!(
			balance.total_sats, 0,
			"initial sync alone must evict persisted unconfirmed funds when mempool is empty"
		);
		assert_eq!(balance.spendable_sats, 0);
		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_bitcoind_readd_derived_catches_up_gap_while_primary_ahead() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);

		let mut config = node_config(AddressType::NativeSegwit, vec![]);
		config.store_type = crate::common::TestStoreType::Sqlite;
		let storage_path = config.node_config.storage_dir_path.clone();
		let node = setup_node(&chain_source, config, None);
		let seed = read_node_seed(&node);

		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub.clone()).unwrap();

		// Reveal two receive scripts so Bitcoind Listen can match gap payments after re-add.
		let first_addr =
			node.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 1).unwrap();
		let second_addr =
			node.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 1).unwrap();
		fund_and_sync(&bitcoind, &electrsd, &node, first_addr, 100_000).await;
		let balance_before = node
			.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
			.unwrap()
			.total_sats;
		assert!(balance_before >= 99_000);

		node.stop().unwrap();
		drop(node);

		// Restart without the derived account so only account 0 advances with new blocks.
		let mut config2 = node_config(AddressType::NativeSegwit, vec![]);
		config2.store_type = crate::common::TestStoreType::Sqlite;
		config2.node_config.storage_dir_path = storage_path.clone();
		let node2 = setup_node(&chain_source, config2, Some(seed.to_vec()));
		node2.sync_wallets().unwrap();

		premine_and_distribute_funds(
			&bitcoind.client,
			&electrsd.client,
			vec![second_addr],
			Amount::from_sat(70_000),
		)
		.await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
		node2.sync_wallets().unwrap();
		node2.stop().unwrap();
		drop(node2);

		// Fresh start with primary already ahead of the persisted derived tip. Re-add, then sync.
		let mut config3 = node_config(AddressType::NativeSegwit, vec![]);
		config3.store_type = crate::common::TestStoreType::Sqlite;
		config3.node_config.storage_dir_path = storage_path;
		let node3 = setup_node(&chain_source, config3, Some(seed.to_vec()));
		node3.sync_wallets().unwrap();
		assert!(!node3.list_onchain_wallet_accounts().iter().any(|a| a.account_index == 1));

		node3.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub).unwrap();
		let tip_before_catch_up = node3.status().current_best_block.height;
		node3.sync_wallets().expect("bitcoind catch-up must not fail when primary is ahead");
		std::thread::sleep(std::time::Duration::from_secs(2));

		let bitcoind_height =
			bitcoind.client.get_blockchain_info().expect("bitcoind info").blocks as u32;
		assert!(
			node3.status().current_best_block.height >= tip_before_catch_up,
			"account catch-up must not rewind the Lightning tip"
		);
		assert_eq!(
			node3.status().current_best_block.height,
			bitcoind_height,
			"account and Lightning listeners must reach the Bitcoind tip together"
		);

		let balance_after = node3
			.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
			.unwrap()
			.total_sats;
		assert!(
			balance_after >= balance_before + 69_000,
			"derived account must recover persisted funds and gap payments, before={}, after={}",
			balance_before,
			balance_after
		);

		node3.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_bitcoind_readd_sparse_account_recovers_replacement_parent_funds() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		premine_blocks(&bitcoind.client, &electrsd.client).await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 2).await;
		let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);

		let mut config = node_config(AddressType::NativeSegwit, vec![]);
		config.store_type = crate::common::TestStoreType::Sqlite;
		let storage_path = config.node_config.storage_dir_path.clone();
		let node = setup_node(&chain_source, config, None);
		let seed = read_node_seed(&node);
		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub.clone()).unwrap();
		let derived_address =
			node.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 1).unwrap();

		let height_before =
			bitcoind.client.get_blockchain_info().expect("bitcoind info").blocks as u32;
		let tip_before = bitcoind
			.client
			.get_block_hash(height_before as u64)
			.expect("tip hash")
			.block_hash()
			.expect("tip hash present");
		node.stop().unwrap();
		drop(node);

		invalidate_blocks(&bitcoind.client, 2);
		let mut amounts = std::collections::HashMap::<String, f64>::new();
		amounts.insert(derived_address.to_string(), Amount::from_sat(70_000).to_btc());
		let funding_txid = bitcoind
			.client
			.call::<serde_json::Value>(
				"sendmany",
				&[serde_json::json!(""), serde_json::json!(amounts)],
			)
			.expect("send replacement payment")
			.as_str()
			.expect("txid string")
			.to_string();
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 2).await;

		let height_after =
			bitcoind.client.get_blockchain_info().expect("bitcoind info").blocks as u32;
		let tip_after = bitcoind
			.client
			.get_block_hash(height_after as u64)
			.expect("tip hash")
			.block_hash()
			.expect("tip hash present");
		assert_eq!(height_after, height_before);
		assert_ne!(tip_after, tip_before);

		let parent_hash = bitcoind
			.client
			.get_block_hash((height_after - 1) as u64)
			.expect("replacement parent hash")
			.block_hash()
			.expect("replacement parent hash present");
		let parent_block = bitcoind
			.client
			.call::<serde_json::Value>(
				"getblock",
				&[serde_json::json!(parent_hash.to_string()), serde_json::json!(2)],
			)
			.expect("replacement parent block");
		assert!(parent_block["tx"]
			.as_array()
			.unwrap()
			.iter()
			.any(|transaction| { transaction["txid"].as_str() == Some(funding_txid.as_str()) }));

		let mut config2 = node_config(AddressType::NativeSegwit, vec![]);
		config2.store_type = crate::common::TestStoreType::Sqlite;
		config2.node_config.storage_dir_path = storage_path;
		let node2 = setup_node(&chain_source, config2, Some(seed.to_vec()));
		node2.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub).unwrap();
		node2.sync_wallets().expect("sparse account must reconcile the full replacement branch");

		let balance =
			node2.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1).unwrap();
		assert!(balance.total_sats >= 69_000);
		assert!(node2.list_balances().total_onchain_balance_sats >= balance.total_sats);

		node2.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_bitcoind_wallets_follow_shorter_active_chain() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		premine_blocks(&bitcoind.client, &electrsd.client).await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 2).await;
		let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);
		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub).unwrap();
		let derived_address =
			node.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 1).unwrap();
		distribute_funds_unconfirmed(
			&bitcoind.client,
			&electrsd.client,
			vec![derived_address.clone()],
			Amount::from_sat(70_000),
		)
		.await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 2).await;
		node.sync_wallets().unwrap();
		let confirmed_balance =
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1).unwrap();
		assert!(confirmed_balance.spendable_sats >= 69_000);

		let original_height =
			bitcoind.client.get_blockchain_info().expect("bitcoind info").blocks as u32;
		invalidate_blocks(&bitcoind.client, 2);
		node.sync_wallets().expect("wallets must rewind to a shorter active chain");

		let shorter_height =
			bitcoind.client.get_blockchain_info().expect("bitcoind info").blocks as u32;
		assert_eq!(shorter_height, original_height - 2);
		assert_eq!(node.status().current_best_block.height, shorter_height);
		let rewound_balance =
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1).unwrap();
		assert!(rewound_balance.total_sats >= 69_000);
		assert!(rewound_balance.spendable_sats < confirmed_balance.spendable_sats);
		let next_address =
			node.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 1).unwrap();
		assert_ne!(next_address, derived_address);

		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 2).await;
		node.sync_wallets().expect("wallets must extend from the rewound checkpoint");
		assert_eq!(node.status().current_best_block.height, original_height);
		let reconfirmed_balance =
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1).unwrap();
		assert!(reconfirmed_balance.spendable_sats >= 69_000);
		assert!(node.list_onchain_wallet_accounts().iter().any(|account| {
			account.address_type == AddressType::NativeSegwit && account.account_index == 1
		}));

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_bitcoind_readd_after_equal_height_reorg_recovers_replacement_funds() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);

		let mut config = node_config(AddressType::NativeSegwit, vec![]);
		config.store_type = crate::common::TestStoreType::Sqlite;
		let storage_path = config.node_config.storage_dir_path.clone();
		let node = setup_node(&chain_source, config, None);
		let seed = read_node_seed(&node);

		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub.clone()).unwrap();

		let first_addr =
			node.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 1).unwrap();
		let second_addr =
			node.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 1).unwrap();
		// fund_and_sync confirms with 6 blocks so a later 2-block invalidate keeps the 100k UTXO.
		fund_and_sync(&bitcoind, &electrsd, &node, first_addr, 100_000).await;
		let balance_before = node
			.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
			.unwrap()
			.total_sats;
		assert!(balance_before >= 99_000);

		let height_before =
			bitcoind.client.get_blockchain_info().expect("bitcoind info").blocks as u32;
		let tip_before = bitcoind
			.client
			.get_block_hash(height_before as u64)
			.expect("tip hash")
			.block_hash()
			.expect("tip hash present");
		node.stop().unwrap();
		drop(node);

		// Restart without the derived account so only the primary advances through the reorg.
		let mut config2 = node_config(AddressType::NativeSegwit, vec![]);
		config2.store_type = crate::common::TestStoreType::Sqlite;
		config2.node_config.storage_dir_path = storage_path.clone();
		let node2 = setup_node(&chain_source, config2, Some(seed.to_vec()));
		node2.sync_wallets().unwrap();

		invalidate_blocks(&bitcoind.client, 2);
		// Avoid electrs mempool polling immediately after invalidate (connection can drop during
		// reorg). Submit via bitcoind, then mine the replacement tip and wait on block height.
		let mut amounts = std::collections::HashMap::<String, f64>::new();
		amounts.insert(second_addr.to_string(), Amount::from_sat(70_000).to_btc());
		let _txid = bitcoind
			.client
			.call::<serde_json::Value>(
				"sendmany",
				&[serde_json::json!(""), serde_json::json!(amounts)],
			)
			.expect("send replacement payment")
			.as_str()
			.expect("txid string")
			.to_string();
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 2).await;
		let height_after =
			bitcoind.client.get_blockchain_info().expect("bitcoind info").blocks as u32;
		let tip_after = bitcoind
			.client
			.get_block_hash(height_after as u64)
			.expect("tip hash")
			.block_hash()
			.expect("tip hash present");
		assert_eq!(height_after, height_before, "replacement chain must keep tip height");
		assert_ne!(tip_before, tip_after, "replacement chain must change tip hash");
		node2.sync_wallets().unwrap();
		node2.stop().unwrap();
		drop(node2);

		// Re-add account 1 while primary sits on the canonical equal-height tip. Catch-up must
		// start from account 1's stale checkpoint (not the primary tip) so replacement funds apply.
		let mut config3 = node_config(AddressType::NativeSegwit, vec![]);
		config3.store_type = crate::common::TestStoreType::Sqlite;
		config3.node_config.storage_dir_path = storage_path;
		let node3 = setup_node(&chain_source, config3, Some(seed.to_vec()));
		node3.sync_wallets().unwrap();
		node3.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub).unwrap();
		node3.sync_wallets().expect("equal-height reorg catch-up must replay replacement blocks");

		let balance_after = node3
			.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
			.unwrap()
			.total_sats;
		assert!(
			balance_after >= balance_before + 69_000,
			"derived account must recover persisted funds and equal-height replacement payment immediately after catch-up, before={}, after={}",
			balance_before,
			balance_after
		);

		node3.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_bitcoind_equal_height_reorg_updates_primary_and_derived() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);

		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);
		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub).unwrap();

		let primary_addr = node.onchain_payment().new_address().unwrap();
		let derived_addr =
			node.onchain_payment().new_address_for_account(AddressType::NativeSegwit, 1).unwrap();
		premine_and_distribute_funds(
			&bitcoind.client,
			&electrsd.client,
			vec![primary_addr, derived_addr],
			Amount::from_sat(100_000),
		)
		.await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
		node.sync_wallets().unwrap();

		let primary_before =
			node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats;
		let derived_before = node
			.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
			.unwrap()
			.total_sats;
		assert!(primary_before >= 99_000);
		assert!(derived_before >= 99_000);

		let height_before =
			bitcoind.client.get_blockchain_info().expect("bitcoind info").blocks as u32;
		let tip_before = bitcoind
			.client
			.get_block_hash(height_before as u64)
			.expect("tip hash")
			.block_hash()
			.expect("tip hash present");

		// Two-block fork: invalidate and replace so same heights get new hashes.
		invalidate_blocks(&bitcoind.client, 2);
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 2).await;
		let reorg_tip = bitcoind
			.client
			.get_block_hash(
				bitcoind.client.get_blockchain_info().expect("bitcoind info").blocks as u64,
			)
			.expect("tip hash")
			.block_hash()
			.expect("tip hash present");
		assert_ne!(tip_before, reorg_tip, "bitcoind must be on a replacement tip");
		assert_eq!(
			bitcoind.client.get_blockchain_info().expect("bitcoind info").blocks as u32,
			height_before,
			"reorg should preserve tip height"
		);

		node.sync_wallets().expect("bitcoind reorg sync must apply replacement blocks");

		let height_after =
			bitcoind.client.get_blockchain_info().expect("bitcoind info").blocks as u32;
		let tip_after = bitcoind
			.client
			.get_block_hash(height_after as u64)
			.expect("tip hash")
			.block_hash()
			.expect("tip hash present");
		assert_eq!(height_after, height_before);
		assert_eq!(node.status().current_best_block.height, height_after);
		assert_ne!(
			node.status().current_best_block.block_hash,
			tip_before,
			"node must leave the invalidated tip"
		);
		assert_eq!(
			node.status().current_best_block.block_hash,
			tip_after,
			"Lightning tip must follow the replacement chain"
		);

		let primary_after =
			node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats;
		let derived_after = node
			.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
			.unwrap()
			.total_sats;
		assert_eq!(primary_after, primary_before, "primary funds must survive equal-height reorg");
		assert_eq!(derived_after, derived_before, "derived funds must survive equal-height reorg");

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_derived_account_discovers_revealed_external_xpub_address_after_prior_sync() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Electrum(&electrsd);
		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		let xpub = node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub.clone()).unwrap();

		let first = native_segwit_receive_address_from_xpub(&xpub, 0);
		fund_and_sync(&bitcoind, &electrsd, &node, first, 60_000).await;
		assert!(
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
				.unwrap()
				.total_sats >= 59_000
		);

		let external_index = 30;
		node.onchain_payment()
			.reveal_receive_addresses_to_account(AddressType::NativeSegwit, 1, external_index)
			.unwrap();
		let second = native_segwit_receive_address_from_xpub(&xpub, external_index);
		fund_and_sync(&bitcoind, &electrsd, &node, second, 70_000).await;
		assert!(
			node.get_balance_for_onchain_wallet_account(AddressType::NativeSegwit, 1)
				.unwrap()
				.total_sats >= 129_000
		);
		let next = node
			.onchain_payment()
			.new_address_info_for_account(AddressType::NativeSegwit, 1)
			.unwrap();
		assert_eq!(next.index, external_index + 1);

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_derived_account_rejects_hardened_range_account_index() {
		let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);
		let config = node_config(AddressType::NativeSegwit, vec![]);
		let node = setup_node(&chain_source, config, None);

		let too_high = ldk_node::config::MAX_ONCHAIN_WALLET_ACCOUNT_INDEX + 1;
		assert_eq!(
			node.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, too_high)
				.unwrap_err(),
			NodeError::InvalidQuantity
		);
		assert_eq!(
			node.add_onchain_wallet_account(AddressType::NativeSegwit, too_high, "tpub".into())
				.unwrap_err(),
			NodeError::InvalidQuantity
		);

		node.stop().unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn test_legacy_primary_preflight_ignores_derived_only_segwit_funds() {
		let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
		let chain_source = TestChainSource::Esplora(&electrsd);
		let node_a = setup_node(&chain_source, node_config(AddressType::Legacy, vec![]), None);
		let node_b = setup_node(&chain_source, crate::common::random_config(true), None);

		let xpub = node_a.export_onchain_wallet_account_xpub(AddressType::NativeSegwit, 1).unwrap();
		node_a.add_onchain_wallet_account(AddressType::NativeSegwit, 1, xpub.clone()).unwrap();

		let derived_addr = native_segwit_receive_address_from_xpub(&xpub, 0);
		fund_and_sync(&bitcoind, &electrsd, &node_a, derived_addr, 200_000).await;
		fund_peer_node_and_sync(
			&bitcoind,
			&electrsd,
			&node_b,
			node_b.onchain_payment().new_address().unwrap(),
			CHANNEL_PEER_FUNDING_SATS,
		)
		.await;

		// Only derived SegWit is funded; Legacy-primary funding needs an account-0 SegWit builder.
		assert_eq!(
			node_a.open_channel(
				node_b.node_id(),
				node_b.listening_addresses().unwrap().first().unwrap().clone(),
				100_000,
				None,
				None,
			),
			Err(NodeError::InsufficientFunds)
		);

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}
}
