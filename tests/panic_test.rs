#![cfg(feature = "uniffi")]

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use bitcoin::hashes::sha256::Hash as Sha256;
use bitcoin::hashes::Hash;
use common::logging::TestLogWriter;
use common::{random_config, setup_node, TestChainSource, TestStoreType};
use electrsd::corepc_node::{self, Node as BitcoinD};
use ldk_node::config::ChannelConfig;
use ldk_node::logger::{LogRecord, LogWriter};
use ldk_node::{NodeError, UserChannelId};
use lightning_types::payment::{PaymentHash, PaymentPreimage};

fn setup_bitcoind() -> BitcoinD {
	let bitcoind_exe = std::env::var("BITCOIND_EXE")
		.ok()
		.or_else(|| corepc_node::downloaded_exe_path().ok())
		.expect("set BITCOIND_EXE or specify a bitcoind version feature");
	let mut bitcoind_conf = corepc_node::Conf::default();
	bitcoind_conf.network = "regtest";
	BitcoinD::with_conf(bitcoind_exe, &bitcoind_conf).unwrap()
}

/// Panics on another thread once `stop` has signalled the background processor and waits for it.
struct PanicDuringStop;

impl LogWriter for PanicDuringStop {
	fn log(&self, record: LogRecord) {
		if record.args.contains("Sent shutdown signal to background processor") {
			assert!(std::thread::spawn(|| panic!("panic during stop")).join().is_err());
		}
	}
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

	// Calls that change channel state are refused before they look at their arguments.
	let channel = UserChannelId(0);
	let refused = |result| matches!(result, Err(NodeError::PersistenceFailed));
	assert!(refused(node.close_channel(&channel, peer.node_id())));
	assert!(refused(node.force_close_channel(&channel, peer.node_id(), None)));
	assert!(refused(node.update_channel_config(
		&channel,
		peer.node_id(),
		ChannelConfig::default()
	)));
	assert!(refused(node.event_handled()));
	assert!(refused(node.splice_in(&channel, peer.node_id(), 1_000)));
	let address = peer.onchain_payment().new_address().unwrap();
	assert!(refused(node.splice_out(&channel, peer.node_id(), &address, 1_000)));
	let preimage = PaymentPreimage([1; 32]);
	let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
	assert!(refused(node.bolt11_payment().claim_for_hash(hash, 1_000, preimage)));
	assert!(refused(node.bolt11_payment().fail_for_hash(hash)));

	assert!(matches!(node.start(), Err(NodeError::PersistenceFailed)));
	assert!(matches!(node.stop(), Err(NodeError::PersistenceFailed)));
	assert!(matches!(node.start(), Err(NodeError::PersistenceFailed)));
	drop(node);

	// `setup_node` starts the node and asserts that it runs.
	setup_node(&chain_source, config, None).stop().unwrap();

	let mut config = random_config(true);
	config.log_writer = TestLogWriter::Custom(Arc::new(PanicDuringStop));
	let node = setup_node(&chain_source, config, None);
	assert!(matches!(node.stop(), Err(NodeError::PersistenceFailed)));
}
