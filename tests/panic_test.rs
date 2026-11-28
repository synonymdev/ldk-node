#![cfg(feature = "uniffi")]

mod common;

use std::time::{Duration, Instant};

use common::{random_config, setup_node, TestChainSource, TestStoreType};
use electrsd::corepc_node::{self, Node as BitcoinD};
use ldk_node::NodeError;

fn setup_bitcoind() -> BitcoinD {
	let bitcoind_exe = std::env::var("BITCOIND_EXE")
		.ok()
		.or_else(|| corepc_node::downloaded_exe_path().ok())
		.expect("set BITCOIND_EXE or specify a bitcoind version feature");
	let mut bitcoind_conf = corepc_node::Conf::default();
	bitcoind_conf.network = "regtest";
	BitcoinD::with_conf(bitcoind_exe, &bitcoind_conf).unwrap()
}

// A test binary of its own: the panic it raises stops every node in the process.
#[test]
fn panic_stops_the_node_until_it_is_rebuilt() {
	let bitcoind = setup_bitcoind();
	let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);
	let mut config = random_config(true);
	config.store_type = TestStoreType::Sqlite;
	let node = setup_node(&chain_source, config.clone(), None);
	let peer = setup_node(&chain_source, random_config(true), None);
	let peer_address = peer.listening_addresses().unwrap().first().unwrap().clone();
	node.connect(peer.node_id(), peer_address, false).unwrap();
	let connected = || node.list_peers().iter().any(|p| p.is_connected);
	assert!(connected());

	assert!(std::thread::spawn(|| panic!("panic outside the node's own tasks")).join().is_err());

	let deadline = Instant::now() + Duration::from_secs(10);
	while node.status().is_running || peer.status().is_running || connected() {
		assert!(Instant::now() < deadline, "a node kept running or connected after a panic");
		std::thread::sleep(Duration::from_millis(10));
	}
	assert!(matches!(node.start(), Err(NodeError::PersistenceFailed)));
	assert!(matches!(node.stop(), Err(NodeError::PersistenceFailed)));
	assert!(matches!(node.start(), Err(NodeError::PersistenceFailed)));
	drop(node);

	// `setup_node` starts the node and asserts that it runs.
	setup_node(&chain_source, config, None).stop().unwrap();
}
