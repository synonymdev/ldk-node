// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

// A send from an additional wallet whose change goes to the primary, seen by a node that syncs
// the primary before the additional wallet.

mod common;

use std::str::FromStr;

use bitcoin::hashes::Hash;
use bitcoin::{Amount, Txid};
use common::{
	api_seed_bytes, generate_blocks_and_wait, premine_and_distribute_funds, random_config,
	setup_bitcoind_and_electrsd, setup_builder, setup_node, wait_for_tx, TestChainSource,
};
use electrsd::ElectrsD;
use ldk_node::config::{AddressType, ElectrumSyncConfig};
use ldk_node::payment::PaymentDirection;
use ldk_node::{Builder, Event, Node, SyncType};
use lightning::ln::channelmanager::PaymentId;

#[cfg(feature = "uniffi")]
type TestNode = std::sync::Arc<Node>;
#[cfg(not(feature = "uniffi"))]
type TestNode = Node;

const FUND_SATS: u64 = 100_000;
const SEND_SATS: u64 = 30_000;

fn read_seed(node: &Node) -> [u8; 64] {
	let path = format!("{}/keys_seed", node.config().storage_dir_path);
	let seed = std::fs::read(&path).unwrap();
	let mut bytes = [0u8; 64];
	bytes.copy_from_slice(&seed);
	bytes
}

fn electrum_node(
	electrsd: &ElectrsD, seed: [u8; 64], monitored: Vec<AddressType>, stop_gap: u32,
	batch_size: u32,
) -> TestNode {
	let mut config = random_config(true);
	config.node_config.address_type = AddressType::NativeSegwit;
	config.node_config.address_types_to_monitor = monitored;
	setup_builder!(builder, config.node_config);
	let sync_config = ElectrumSyncConfig {
		background_sync_config: None,
		additional_wallet_full_scan_stop_gap: stop_gap,
		additional_wallet_full_scan_batch_size: batch_size,
		..Default::default()
	};
	builder
		.set_chain_source_electrum(format!("tcp://{}", electrsd.electrum_url), Some(sync_config));
	builder.set_filesystem_logger(None, None);
	#[cfg(feature = "uniffi")]
	builder.set_entropy_seed_bytes(api_seed_bytes(seed)).unwrap();
	#[cfg(not(feature = "uniffi"))]
	builder.set_entropy_seed_bytes(api_seed_bytes(seed));
	let node = builder.build().unwrap();
	node.start().unwrap();
	node
}

fn drain_onchain_events(node: &Node) -> Vec<(Txid, i64)> {
	drain_events(node).0
}

// Returns the on-chain transaction events and the order of the passes that completed.
fn drain_events(node: &Node) -> (Vec<(Txid, i64)>, Vec<SyncType>) {
	let mut tx_events = Vec::new();
	let mut passes = Vec::new();
	while let Some(event) = node.next_event() {
		match &event {
			Event::OnchainTransactionReceived { txid, details }
			| Event::OnchainTransactionConfirmed { txid, details, .. } => {
				tx_events.push((*txid, details.amount_sats))
			},
			Event::SyncCompleted { sync_type, .. } => passes.push(*sync_type),
			_ => {},
		}
		node.event_handled().unwrap();
	}
	(tx_events, passes)
}

fn amounts_for(events: &[(Txid, i64)], txid: Txid) -> Vec<i64> {
	events.iter().filter(|(t, _)| *t == txid).map(|(_, amount)| *amount).collect()
}

fn store_entry(node: &Node, txid: Txid) -> Option<(PaymentDirection, Option<u64>)> {
	node.payment(&PaymentId(txid.to_byte_array())).map(|p| (p.direction, p.amount_msat))
}

// Funds a Taproot address of a node with a Native Segwit primary, then sends from it with the
// change going to the primary. Returns the seed, the send's txid and the amount reported for it.
async fn build_history(
	bitcoind: &electrsd::corepc_node::Node, electrsd: &ElectrsD,
) -> ([u8; 64], Txid, i64) {
	let chain_source = TestChainSource::Electrum(electrsd);
	let mut config = random_config(true);
	config.node_config.address_type = AddressType::NativeSegwit;
	config.node_config.address_types_to_monitor = vec![AddressType::Taproot];
	let node = setup_node(&chain_source, config, None);

	let taproot_addr = node.onchain_payment().new_address_for_type(AddressType::Taproot).unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![taproot_addr],
		Amount::from_sat(FUND_SATS),
	)
	.await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node.sync_wallets().unwrap();

	let recipient = bitcoin::Address::from_str("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080")
		.unwrap()
		.require_network(bitcoin::Network::Regtest)
		.unwrap();
	let send_txid =
		node.onchain_payment().send_to_address(&recipient, SEND_SATS, None, None).unwrap();
	wait_for_tx(&electrsd.client, send_txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
	node.sync_wallets().unwrap();
	assert!(node.get_balance_for_address_type(AddressType::NativeSegwit).unwrap().total_sats > 0);
	assert_eq!(node.get_balance_for_address_type(AddressType::Taproot).unwrap().total_sats, 0);

	let send_amount = amounts_for(&drain_onchain_events(&node), send_txid)[0];
	assert!(send_amount < 0);
	let seed = read_seed(&node);
	node.stop().unwrap();
	(seed, send_txid, send_amount)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn restore_reports_a_send_from_a_slower_additional_wallet_as_sent() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let (seed, send_txid, send_amount) = build_history(&bitcoind, &electrsd).await;

	// A large stop gap with batches of one makes the Taproot wallet's scan finish after the
	// primary's.
	let node = electrum_node(&electrsd, seed, vec![AddressType::Taproot], 1500, 1);
	node.sync_wallets().unwrap();

	let (tx_events, passes) = drain_events(&node);
	let pass_position = |sync_type| passes.iter().position(|pass| *pass == sync_type).unwrap();
	assert!(
		pass_position(SyncType::OnchainWallet) < pass_position(SyncType::AdditionalOnchainWallets)
	);
	assert_eq!(amounts_for(&tx_events, send_txid), vec![send_amount]);
	assert_eq!(
		store_entry(&node, send_txid),
		Some((PaymentDirection::Outbound, Some(SEND_SATS * 1000)))
	);
	node.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn adding_the_funding_type_later_reports_the_send_again_as_sent() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let (seed, send_txid, send_amount) = build_history(&bitcoind, &electrsd).await;

	// No loaded wallet owns the spent coin yet, so the first pass can only see the change.
	let node = electrum_node(&electrsd, seed, vec![], 20, 5);
	node.sync_wallets().unwrap();
	let first_amounts = amounts_for(&drain_onchain_events(&node), send_txid);
	assert!(!first_amounts.is_empty() && first_amounts.iter().all(|amount| *amount > 0));
	node.add_address_type_to_monitor(AddressType::Taproot, api_seed_bytes(seed)).unwrap();
	node.sync_wallets().unwrap();

	assert_eq!(amounts_for(&drain_onchain_events(&node), send_txid), vec![send_amount]);
	assert_eq!(
		store_entry(&node, send_txid),
		Some((PaymentDirection::Outbound, Some(SEND_SATS * 1000)))
	);
	node.stop().unwrap();
}
