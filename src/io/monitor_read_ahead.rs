// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use lightning::io;
use lightning::util::persist::{
	KVStore, KVStoreSync, UpdateName, CHANNEL_MONITOR_UPDATE_PERSISTENCE_PRIMARY_NAMESPACE,
};
use tokio::runtime::Handle;

use crate::types::DynStore;

/// How many updates of a channel are read at the same time.
const MAX_CONCURRENT_READS: u64 = 8;

type ReadResult = io::Result<Vec<u8>>;

enum UpdateRead {
	Running(Pin<Box<dyn Future<Output = ReadResult> + Send>>),
	Done(ReadResult),
}

/// The reads of one channel's updates from `next_update_id` on. Dropping them asks them to end.
#[derive(Default)]
struct UpdateReads {
	monitor_key: String,
	next_update_id: u64,
	reads: VecDeque<UpdateRead>,
}

impl UpdateReads {
	/// Waits for the first read only, while all of them make progress.
	async fn next(&mut self) -> ReadResult {
		poll_fn(|cx| {
			for read in self.reads.iter_mut() {
				if let UpdateRead::Running(future) = read {
					if let Poll::Ready(res) = future.as_mut().poll(cx) {
						*read = UpdateRead::Done(res);
					}
				}
			}
			match self.reads.pop_front() {
				Some(UpdateRead::Done(res)) => Poll::Ready(res),
				Some(running) => {
					self.reads.push_front(running);
					Poll::Pending
				},
				None => {
					let msg = "No channel monitor update is being read";
					Poll::Ready(Err(io::Error::new(io::ErrorKind::Other, msg)))
				},
			}
		})
		.await
	}
}

/// A store for a `MonitorUpdatingPersister` that only reads the channel monitors of a node being
/// built. The persister asks for a channel's updates one after the other; once the first is there,
/// this store reads the next ones ahead, several at a time.
///
/// The persister still decides which updates it applies, in which order, and where they end: each
/// gets the result of its own read, be it the update, `NotFound` or a failure, and only when it is
/// asked for. An update that was missing when it was read ahead is read again at that moment, as an
/// earlier node's write may have reached the store since. Everything read behind the end is dropped
/// unseen, so it neither fails nor delays the build. All other calls go to the wrapped store as
/// they are.
///
/// Meant for VSS, where each read is a round trip. A local store gains nothing, and the reads of
/// SQLite are blocking jobs, which can't be ended and may have to wait for the thread of this one.
pub(crate) struct MonitorReadAheadStore {
	store: Arc<DynStore>,
	runtime: Handle,
	max_pending_updates: u64,
	ahead: Mutex<UpdateReads>,
}

impl MonitorReadAheadStore {
	/// `max_pending_updates` is that of the persister which wrote the updates. Reads block on
	/// `runtime`, so they must not be made from one of its async tasks.
	pub(crate) fn new(store: Arc<DynStore>, runtime: Handle, max_pending_updates: u64) -> Self {
		Self { store, runtime, max_pending_updates, ahead: Mutex::new(UpdateReads::default()) }
	}

	/// The last update to read along with `update_id`. Every `max_pending_updates`th update is
	/// stored as a full monitor, so the updates of the stored monitor end before the next of those.
	fn last_concurrent_update_id(&self, update_id: u64) -> u64 {
		let last = update_id.saturating_add(MAX_CONCURRENT_READS - 1);
		let next_full_monitor =
			update_id.checked_next_multiple_of(self.max_pending_updates).unwrap_or(u64::MAX);
		last.min(next_full_monitor)
	}

	fn read_update(&self, monitor_key: &str, update_id: u64) -> ReadResult {
		let primary_namespace = CHANNEL_MONITOR_UPDATE_PERSISTENCE_PRIMARY_NAMESPACE;
		let mut ahead = self.ahead.lock().unwrap();
		if ahead.monitor_key != monitor_key || ahead.next_update_id != update_id {
			// Most channels have no update to read, so the first read of each is made alone.
			*ahead = UpdateReads::default();
			let name = UpdateName::from(update_id);
			let update =
				KVStoreSync::read(&*self.store, primary_namespace, monitor_key, name.as_str())?;
			ahead.monitor_key = monitor_key.to_string();
			ahead.next_update_id = update_id.saturating_add(1);
			return Ok(update);
		}

		let read_ahead = !ahead.reads.is_empty();
		if !read_ahead {
			ahead.reads = (update_id..=self.last_concurrent_update_id(update_id))
				.map(|id| {
					let name = UpdateName::from(id);
					let read =
						KVStore::read(&*self.store, primary_namespace, monitor_key, name.as_str());
					UpdateRead::Running(read)
				})
				.collect();
		}
		let mut res = self.runtime.block_on(ahead.next());
		let is_missing = matches!(&res, Err(e) if e.kind() == io::ErrorKind::NotFound);
		if is_missing && read_ahead {
			// It may have been stored since, and those behind it as well.
			ahead.reads.clear();
			let name = UpdateName::from(update_id);
			res = KVStoreSync::read(&*self.store, primary_namespace, monitor_key, name.as_str());
		}
		match res {
			Ok(_) => ahead.next_update_id = update_id.saturating_add(1),
			// The persister asks for nothing behind a missing update or a failure.
			Err(_) => *ahead = UpdateReads::default(),
		}
		res
	}
}

impl KVStoreSync for MonitorReadAheadStore {
	fn read(&self, primary_namespace: &str, secondary_namespace: &str, key: &str) -> ReadResult {
		if primary_namespace == CHANNEL_MONITOR_UPDATE_PERSISTENCE_PRIMARY_NAMESPACE {
			if let Ok(name) = UpdateName::new(key.to_string()) {
				return self.read_update(secondary_namespace, name.0);
			}
		}
		KVStoreSync::read(&*self.store, primary_namespace, secondary_namespace, key)
	}

	fn write(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
	) -> io::Result<()> {
		KVStoreSync::write(&*self.store, primary_namespace, secondary_namespace, key, buf)
	}

	fn remove(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
	) -> io::Result<()> {
		KVStoreSync::remove(&*self.store, primary_namespace, secondary_namespace, key, lazy)
	}

	fn list(&self, primary_namespace: &str, secondary_namespace: &str) -> io::Result<Vec<String>> {
		KVStoreSync::list(&*self.store, primary_namespace, secondary_namespace)
	}
}

#[cfg(test)]
mod tests {
	use std::collections::{HashMap, HashSet};
	use std::sync::atomic::{AtomicUsize, Ordering};
	use std::time::{Duration, Instant};

	use bitcoin::BlockHash;
	use lightning::chain::channelmonitor::ChannelMonitor;
	use lightning::events::ClosureReason;
	use lightning::ln::functional_test_utils::{
		create_announced_chan_between_nodes, create_chanmon_cfgs, create_network, create_node_cfgs,
		create_node_chanmgrs, send_payment, TestChanMonCfg,
	};
	use lightning::util::persist::{
		MonitorUpdatingPersister, ARCHIVED_CHANNEL_MONITOR_PERSISTENCE_PRIMARY_NAMESPACE,
		ARCHIVED_CHANNEL_MONITOR_PERSISTENCE_SECONDARY_NAMESPACE,
		CHANNEL_MONITOR_PERSISTENCE_PRIMARY_NAMESPACE,
		CHANNEL_MONITOR_PERSISTENCE_SECONDARY_NAMESPACE,
		MONITOR_UPDATING_PERSISTER_PREPEND_SENTINEL,
	};
	use lightning::util::ser::Writeable;
	use lightning::util::test_channel_signer::TestChannelSigner;
	use lightning::{check_added_monitors, check_closed_broadcast, check_closed_event};

	use super::*;
	use crate::io::test_utils::{create_chain_monitor, create_persister, InMemoryStore};

	const UPDATES: &str = CHANNEL_MONITOR_UPDATE_PERSISTENCE_PRIMARY_NAMESPACE;
	const MONITORS: &str = CHANNEL_MONITOR_PERSISTENCE_PRIMARY_NAMESPACE;
	const MAX_PENDING_UPDATES: u64 = 100;
	const SLOW: Duration = Duration::from_secs(20);

	/// Counts a read that runs, until it has ended or was dropped.
	struct RunningRead(Arc<AtomicUsize>);

	impl Drop for RunningRead {
		fn drop(&mut self) {
			self.0.fetch_sub(1, Ordering::SeqCst);
		}
	}

	/// A store whose reads of single updates can fail, take long or find the update only the second
	/// time, and which notes every call.
	struct TestStore {
		inner: InMemoryStore,
		delay: Duration,
		slow: Mutex<HashSet<String>>,
		failing: Mutex<HashSet<String>>,
		late: Mutex<HashSet<String>>,
		reads: Mutex<Vec<String>>,
		changes: Mutex<Vec<String>>,
		running: Arc<AtomicUsize>,
		most_running: Arc<AtomicUsize>,
	}

	impl TestStore {
		fn new(delay: Duration) -> Arc<Self> {
			Arc::new(Self {
				inner: InMemoryStore::new(),
				delay,
				slow: Mutex::default(),
				failing: Mutex::default(),
				late: Mutex::default(),
				reads: Mutex::default(),
				changes: Mutex::default(),
				running: Arc::default(),
				most_running: Arc::default(),
			})
		}

		/// The updates that were asked of the store, in the order of the calls.
		fn update_reads(&self) -> Vec<u64> {
			let reads = self.reads.lock().unwrap();
			reads.iter().filter_map(|read| read.strip_prefix("update ")?.parse().ok()).collect()
		}

		fn monitor_keys(&self) -> Vec<String> {
			let secondary = CHANNEL_MONITOR_PERSISTENCE_SECONDARY_NAMESPACE;
			KVStoreSync::list(&self.inner, MONITORS, secondary).unwrap()
		}

		fn remove_update(&self, monitor_key: &str, update_id: u64) {
			let key = update_id.to_string();
			KVStoreSync::remove(&self.inner, UPDATES, monitor_key, &key, false).unwrap();
		}

		/// What was asked for while the channels were made doesn't count.
		fn forget_calls(&self) {
			self.reads.lock().unwrap().clear();
			self.changes.lock().unwrap().clear();
			self.most_running.store(0, Ordering::SeqCst);
		}

		fn read(&self, primary: &str, secondary: &str, key: &str) -> (Duration, ReadResult) {
			let is_update = primary == UPDATES;
			let read = if is_update { format!("update {key}") } else { format!("{primary} {key}") };
			self.reads.lock().unwrap().push(read);
			if is_update && self.late.lock().unwrap().remove(key) {
				let err = io::Error::new(io::ErrorKind::NotFound, "not stored yet");
				return (self.delay, Err(err));
			}
			if is_update && self.failing.lock().unwrap().contains(key) {
				let err = io::Error::new(io::ErrorKind::ConnectionReset, "simulated failure");
				return (self.delay, Err(err));
			}
			let is_slow = is_update && self.slow.lock().unwrap().contains(key);
			let delay = if is_slow { SLOW } else { self.delay };
			(delay, KVStoreSync::read(&self.inner, primary, secondary, key))
		}
	}

	impl KVStoreSync for TestStore {
		fn read(&self, primary: &str, secondary: &str, key: &str) -> ReadResult {
			let (delay, res) = TestStore::read(self, primary, secondary, key);
			std::thread::sleep(delay);
			res
		}

		fn write(&self, primary: &str, secondary: &str, key: &str, buf: Vec<u8>) -> io::Result<()> {
			self.changes.lock().unwrap().push(format!("write {primary}/{secondary}/{key}"));
			KVStoreSync::write(&self.inner, primary, secondary, key, buf)
		}

		fn remove(&self, primary: &str, secondary: &str, key: &str, lazy: bool) -> io::Result<()> {
			self.changes.lock().unwrap().push(format!("remove {primary}/{secondary}/{key}"));
			KVStoreSync::remove(&self.inner, primary, secondary, key, lazy)
		}

		fn list(&self, primary: &str, secondary: &str) -> io::Result<Vec<String>> {
			KVStoreSync::list(&self.inner, primary, secondary)
		}
	}

	type StoreFuture<T> = Pin<Box<dyn Future<Output = io::Result<T>> + Send>>;

	impl KVStore for TestStore {
		fn read(&self, primary: &str, secondary: &str, key: &str) -> StoreFuture<Vec<u8>> {
			let (delay, res) = TestStore::read(self, primary, secondary, key);
			let (running, most_running) =
				(Arc::clone(&self.running), Arc::clone(&self.most_running));
			Box::pin(async move {
				most_running
					.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
				let _running = RunningRead(running);
				tokio::time::sleep(delay).await;
				res
			})
		}

		fn write(
			&self, primary: &str, secondary: &str, key: &str, buf: Vec<u8>,
		) -> StoreFuture<()> {
			let res = KVStoreSync::write(self, primary, secondary, key, buf);
			Box::pin(async move { res })
		}

		fn remove(&self, primary: &str, secondary: &str, key: &str, lazy: bool) -> StoreFuture<()> {
			let res = KVStoreSync::remove(self, primary, secondary, key, lazy);
			Box::pin(async move { res })
		}

		fn list(&self, primary: &str, secondary: &str) -> StoreFuture<Vec<String>> {
			let res = KVStoreSync::list(self, primary, secondary);
			Box::pin(async move { res })
		}
	}

	type Monitors = Vec<(BlockHash, ChannelMonitor<TestChannelSigner>)>;

	/// Makes `channels` channels in `store`, each with another peer and with five updates for each
	/// of `payments`. `close` adds one more to the first.
	fn make_channels(
		store: &TestStore, channels: usize, payments: usize, close: bool, max_pending_updates: u64,
	) -> Vec<TestChanMonCfg> {
		let node_count = channels + 1;
		let chanmon_cfgs = create_chanmon_cfgs(node_count);
		{
			let persister = create_persister(store, &chanmon_cfgs[0], max_pending_updates);
			let mut node_cfgs = create_node_cfgs(node_count, &chanmon_cfgs);
			node_cfgs[0].chain_monitor = create_chain_monitor(&chanmon_cfgs[0], &persister);
			let configs = vec![None; node_count];
			let node_chanmgrs = create_node_chanmgrs(node_count, &node_cfgs, &configs);
			let nodes = create_network(node_count, &node_cfgs, &node_chanmgrs);
			for peer in 1..node_count {
				create_announced_chan_between_nodes(&nodes, 0, peer);
			}
			for peer in 1..node_count {
				for _ in 0..payments {
					send_payment(&nodes[0], &[&nodes[peer]], 1_000_000);
				}
			}
			if close {
				let message = "Channel force-closed".to_owned();
				let node_id = nodes[1].node.get_our_node_id();
				let channel_id = nodes[0].node.list_channels()[0].channel_id;
				nodes[0]
					.node
					.force_close_broadcasting_latest_txn(&channel_id, &node_id, message.clone())
					.unwrap();
				let reason = ClosureReason::HolderForceClosed {
					broadcasted_latest_txn: Some(true),
					message,
				};
				check_closed_event!(nodes[0], 1, reason, [node_id], 100000);
				check_closed_broadcast!(nodes[0], true);
				check_added_monitors!(nodes[0], 1);
			}
		}
		store.forget_calls();
		chanmon_cfgs
	}

	fn read_with<K: KVStoreSync>(store: Arc<K>, cfg: &TestChanMonCfg) -> io::Result<Monitors> {
		let mut monitors = MonitorUpdatingPersister::new(
			store,
			&cfg.logger,
			MAX_PENDING_UPDATES,
			&cfg.keys_manager,
			&cfg.keys_manager,
			&cfg.tx_broadcaster,
			&cfg.fee_estimator,
		)
		.read_all_channel_monitors_with_updates()?;
		monitors.sort_by_key(|(_, monitor)| monitor.channel_id().0);
		Ok(monitors)
	}

	fn runtime() -> tokio::runtime::Runtime {
		tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
	}

	/// Reads the monitors through the read-ahead store and checks that no read outlives it.
	fn read_ahead(store: &Arc<TestStore>, cfg: &TestChanMonCfg) -> io::Result<Monitors> {
		let runtime = runtime();
		let inner = Arc::clone(store) as Arc<DynStore>;
		let ahead =
			MonitorReadAheadStore::new(inner, runtime.handle().clone(), MAX_PENDING_UPDATES);
		let res = read_with(Arc::new(ahead), cfg);
		assert_eq!(store.running.load(Ordering::SeqCst), 0, "a read is left running");
		res
	}

	/// Reads the monitors both ways and checks that they are the same, that is: the same updates
	/// were applied in the same order. Returns the updates that were asked for one by one, and ahead.
	fn assert_same_monitors(store: &Arc<TestStore>, cfg: &TestChanMonCfg) -> (Vec<u64>, Vec<u64>) {
		let expected = read_with(Arc::clone(store), cfg).unwrap();
		let expected_reads = store.update_reads();
		store.forget_calls();
		let monitors = read_ahead(store, cfg).unwrap();
		assert!(monitors == expected);
		assert!(store.changes.lock().unwrap().is_empty());
		(expected_reads, store.update_reads())
	}

	/// Stores the only channel's monitor as it was after `update_id` and leaves its updates where
	/// they are, as a node does that ends before it has removed them.
	fn store_full_monitor(store: &Arc<TestStore>, cfg: &TestChanMonCfg, update_id: u64) {
		let key = store.monitor_keys().remove(0);
		let next = (update_id + 1).to_string();
		let update = KVStoreSync::read(&store.inner, UPDATES, &key, &next).unwrap();
		store.remove_update(&key, update_id + 1);
		let monitors = read_with(Arc::clone(store), cfg).unwrap();
		assert_eq!(latest_update_ids(&monitors), [update_id]);
		KVStoreSync::write(&store.inner, UPDATES, &key, &next, update).unwrap();
		let bytes = [MONITOR_UPDATING_PERSISTER_PREPEND_SENTINEL, &monitors[0].1.encode()].concat();
		let secondary = CHANNEL_MONITOR_PERSISTENCE_SECONDARY_NAMESPACE;
		KVStoreSync::write(&store.inner, MONITORS, secondary, &key, bytes).unwrap();
		// A full monitor is stored in place of this update.
		store.remove_update(&key, update_id);
		store.forget_calls();
	}

	fn latest_update_ids(monitors: &Monitors) -> Vec<u64> {
		monitors.iter().map(|(_, monitor)| monitor.get_latest_update_id()).collect()
	}

	#[test]
	fn applies_the_same_updates_with_eight_reads_at_a_time() {
		let store = TestStore::new(Duration::from_millis(5));
		let cfgs = make_channels(&store, 1, 4, false, MAX_PENDING_UPDATES);
		let (one_by_one, ahead) = assert_same_monitors(&store, &cfgs[0]);
		assert_eq!(one_by_one, (1..=21).collect::<Vec<_>>());
		// The first one alone, then 2 to 9, 10 to 17 and 18 to 25, and the missing one again.
		assert_eq!(ahead, (1..=25).chain([21]).collect::<Vec<_>>());
		assert_eq!(store.most_running.load(Ordering::SeqCst), MAX_CONCURRENT_READS as usize);
		assert_eq!(latest_update_ids(&read_ahead(&store, &cfgs[0]).unwrap()), [20]);
	}

	#[test]
	fn a_channel_without_updates_costs_no_further_read() {
		let store = TestStore::new(Duration::ZERO);
		let cfgs = make_channels(&store, 1, 0, false, MAX_PENDING_UPDATES);
		let (one_by_one, ahead) = assert_same_monitors(&store, &cfgs[0]);
		assert_eq!((one_by_one, ahead), (vec![1], vec![1]));
	}

	#[test]
	fn reads_nothing_behind_the_next_full_monitor() {
		// 99 updates: as many as there can be before the monitor is stored again.
		let store = TestStore::new(Duration::ZERO);
		let cfgs = make_channels(&store, 1, 20, false, 1000);
		store.remove_update(&store.monitor_keys()[0], 100);
		let (one_by_one, ahead) = assert_same_monitors(&store, &cfgs[0]);
		assert_eq!(one_by_one, (1..=100).collect::<Vec<_>>());
		assert_eq!(ahead, (1..=100).chain([100]).collect::<Vec<_>>());
		assert_eq!(latest_update_ids(&read_ahead(&store, &cfgs[0]).unwrap()), [99]);

		// The same with the monitor stored at the 100th update, before the one at the 200th.
		let store = TestStore::new(Duration::ZERO);
		let cfgs = make_channels(&store, 1, 40, false, 1000);
		store.remove_update(&store.monitor_keys()[0], 200);
		store_full_monitor(&store, &cfgs[0], 100);
		let (one_by_one, ahead) = assert_same_monitors(&store, &cfgs[0]);
		assert_eq!(one_by_one, (101..=200).collect::<Vec<_>>());
		assert_eq!(ahead, (101..=200).chain([200]).collect::<Vec<_>>());
		assert_eq!(latest_update_ids(&read_ahead(&store, &cfgs[0]).unwrap()), [199]);
	}

	#[test]
	fn reads_no_update_left_behind_by_a_full_monitor() {
		let store = TestStore::new(Duration::ZERO);
		let cfgs = make_channels(&store, 1, 20, true, 1000);
		store_full_monitor(&store, &cfgs[0], 100);
		let key = store.monitor_keys().remove(0);
		assert_eq!(KVStoreSync::list(&store.inner, UPDATES, &key).unwrap().len(), 100);
		let (one_by_one, ahead) = assert_same_monitors(&store, &cfgs[0]);
		assert_eq!((one_by_one, ahead), (vec![101, 102], (101..=109).collect()));
		assert_eq!(latest_update_ids(&read_ahead(&store, &cfgs[0]).unwrap()), [101]);
	}

	#[test]
	fn reads_no_update_of_a_monitor_with_the_legacy_closed_id() {
		// LDK before 0.1 gave the monitor of a closed channel the highest id there is.
		let store = TestStore::new(Duration::ZERO);
		let cfgs = make_channels(&store, 1, 1, false, MAX_PENDING_UPDATES);
		let (key, secondary) =
			(store.monitor_keys().remove(0), CHANNEL_MONITOR_PERSISTENCE_SECONDARY_NAMESPACE);
		let mut bytes = KVStoreSync::read(&store.inner, MONITORS, secondary, &key).unwrap();
		// The id follows the sentinel and two bytes with the version.
		let start = MONITOR_UPDATING_PERSISTER_PREPEND_SENTINEL.len() + 2;
		let id = &mut bytes[start..start + 8];
		assert_eq!(id, 0u64.to_be_bytes());
		id.copy_from_slice(&u64::MAX.to_be_bytes());
		KVStoreSync::write(&store.inner, MONITORS, secondary, &key, bytes).unwrap();
		assert_eq!(assert_same_monitors(&store, &cfgs[0]), (vec![], vec![]));
		assert_eq!(latest_update_ids(&read_ahead(&store, &cfgs[0]).unwrap()), [u64::MAX]);
	}

	#[test]
	fn starts_from_a_monitor_stored_at_the_hundredth_update() {
		let store = TestStore::new(Duration::ZERO);
		let cfgs = make_channels(&store, 1, 20, false, MAX_PENDING_UPDATES);
		let (one_by_one, ahead) = assert_same_monitors(&store, &cfgs[0]);
		assert_eq!((one_by_one, ahead), (vec![101], vec![101]));
		assert_eq!(latest_update_ids(&read_ahead(&store, &cfgs[0]).unwrap()), [100]);

		let store = TestStore::new(Duration::ZERO);
		let cfgs = make_channels(&store, 1, 20, true, MAX_PENDING_UPDATES);
		let (one_by_one, ahead) = assert_same_monitors(&store, &cfgs[0]);
		assert_eq!((one_by_one, ahead), (vec![101, 102], (101..=109).collect()));
		assert_eq!(latest_update_ids(&read_ahead(&store, &cfgs[0]).unwrap()), [101]);
	}

	#[test]
	fn applies_updates_stored_behind_the_next_full_monitor() {
		// As a persister with a larger limit writes them.
		let store = TestStore::new(Duration::ZERO);
		let cfgs = make_channels(&store, 1, 21, false, 1000);
		assert_same_monitors(&store, &cfgs[0]);
		assert_eq!(latest_update_ids(&read_ahead(&store, &cfgs[0]).unwrap()), [105]);
	}

	#[test]
	fn ends_at_a_missing_update_in_the_middle() {
		for missing in [1, 2, 6, 9, 10] {
			let store = TestStore::new(Duration::from_millis(5));
			let cfgs = make_channels(&store, 1, 4, false, MAX_PENDING_UPDATES);
			store.remove_update(&store.monitor_keys()[0], missing);
			let (one_by_one, _) = assert_same_monitors(&store, &cfgs[0]);
			assert_eq!(one_by_one, (1..=missing).collect::<Vec<_>>());
			assert_eq!(latest_update_ids(&read_ahead(&store, &cfgs[0]).unwrap()), [missing - 1]);
		}
	}

	#[test]
	fn applies_an_update_stored_after_it_was_read_ahead() {
		for late in [vec![3], vec![6], vec![9], vec![11], vec![20], vec![6, 7, 12]] {
			let store = TestStore::new(Duration::from_millis(5));
			let cfgs = make_channels(&store, 1, 4, false, MAX_PENDING_UPDATES);
			let expected = read_with(Arc::clone(&store), &cfgs[0]).unwrap();
			store.late.lock().unwrap().extend(late.iter().map(|id: &u64| id.to_string()));
			let monitors = read_ahead(&store, &cfgs[0]).unwrap();
			assert_eq!(latest_update_ids(&monitors), [20], "{late:?}");
			assert!(monitors == expected);
		}
	}

	#[test]
	fn reads_anew_behind_an_update_stored_after_it_was_read_ahead() {
		let store = TestStore::new(Duration::from_millis(5));
		let cfgs = make_channels(&store, 1, 4, false, MAX_PENDING_UPDATES);
		store.late.lock().unwrap().insert(6.to_string());
		read_ahead(&store, &cfgs[0]).unwrap();
		// 1, 2 to 9, 6 again, 7 to 14, 15 to 22 and 21 again.
		let expected = (1..=9).chain(6..=22).chain([21]).collect::<Vec<_>>();
		assert_eq!(store.update_reads(), expected);
	}

	#[test]
	fn fails_if_a_missing_update_can_not_be_read_again() {
		let store = TestStore::new(Duration::from_millis(5));
		let cfgs = make_channels(&store, 1, 4, false, MAX_PENDING_UPDATES);
		store.late.lock().unwrap().insert(6.to_string());
		store.failing.lock().unwrap().insert(6.to_string());
		let err = read_ahead(&store, &cfgs[0]).err().unwrap();
		assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
	}

	#[test]
	fn a_failed_read_fails_the_whole_read() {
		for failing in [1, 2, 6, 9, 10, 20] {
			let store = TestStore::new(Duration::from_millis(5));
			let cfgs = make_channels(&store, 1, 4, false, MAX_PENDING_UPDATES);
			store.failing.lock().unwrap().insert(failing.to_string());
			// Those behind it are still under way then.
			store.slow.lock().unwrap().extend((failing + 1..=25).map(|id| id.to_string()));
			let started = Instant::now();
			let err = read_ahead(&store, &cfgs[0]).err().unwrap();
			assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
			assert!(started.elapsed() < SLOW / 2);
			assert!(store.changes.lock().unwrap().is_empty());
		}
	}

	#[test]
	fn a_failed_or_slow_read_behind_the_end_changes_nothing() {
		let store = TestStore::new(Duration::from_millis(5));
		let cfgs = make_channels(&store, 1, 4, false, MAX_PENDING_UPDATES);
		store.failing.lock().unwrap().extend(["22", "24"].map(String::from));
		store.slow.lock().unwrap().extend(["23", "25"].map(String::from));
		let started = Instant::now();
		assert_same_monitors(&store, &cfgs[0]);
		assert!(started.elapsed() < SLOW / 2, "waited for a read that nobody asked for");
		assert_eq!(latest_update_ids(&read_ahead(&store, &cfgs[0]).unwrap()), [20]);
	}

	#[test]
	fn reads_the_updates_of_each_channel() {
		let store = TestStore::new(Duration::from_millis(1));
		let cfgs = make_channels(&store, 3, 2, false, MAX_PENDING_UPDATES);
		let (one_by_one, ahead) = assert_same_monitors(&store, &cfgs[0]);
		assert_eq!(one_by_one, [1..=11, 1..=11, 1..=11].into_iter().flatten().collect::<Vec<_>>());
		// The missing one is read again at the end of each.
		let expected = [1..=17, 11..=11, 1..=17, 11..=11, 1..=17, 11..=11];
		assert_eq!(ahead, expected.into_iter().flatten().collect::<Vec<_>>());
	}

	#[test]
	fn removes_the_updates_of_an_archived_channel_before_the_first_read() {
		let store = TestStore::new(Duration::ZERO);
		let cfgs = make_channels(&store, 2, 1, false, MAX_PENDING_UPDATES);
		let archived = store.monitor_keys().remove(0);
		let secondary = CHANNEL_MONITOR_PERSISTENCE_SECONDARY_NAMESPACE;
		let monitor = KVStoreSync::read(&store.inner, MONITORS, secondary, &archived).unwrap();
		KVStoreSync::remove(&store.inner, MONITORS, secondary, &archived, false).unwrap();
		KVStoreSync::write(
			&store.inner,
			ARCHIVED_CHANNEL_MONITOR_PERSISTENCE_PRIMARY_NAMESPACE,
			ARCHIVED_CHANNEL_MONITOR_PERSISTENCE_SECONDARY_NAMESPACE,
			&archived,
			monitor,
		)
		.unwrap();
		assert_eq!(latest_update_ids(&read_ahead(&store, &cfgs[0]).unwrap()), [5]);
		let mut changes = store.changes.lock().unwrap().clone();
		changes.sort();
		let removed = (1..=5).map(|id| format!("remove {UPDATES}/{archived}/{id}"));
		assert_eq!(changes, removed.collect::<Vec<_>>());
		assert!(KVStoreSync::list(&store.inner, UPDATES, &archived).unwrap().is_empty());
	}

	#[test]
	fn reads_monitors_with_and_without_the_legacy_sentinel() {
		let store = TestStore::new(Duration::ZERO);
		let cfgs = make_channels(&store, 1, 2, false, MAX_PENDING_UPDATES);
		let (key, secondary) =
			(store.monitor_keys().remove(0), CHANNEL_MONITOR_PERSISTENCE_SECONDARY_NAMESPACE);
		let stored = KVStoreSync::read(&store.inner, MONITORS, secondary, &key).unwrap();
		let sentinel = MONITOR_UPDATING_PERSISTER_PREPEND_SENTINEL;
		let monitor = stored.strip_prefix(sentinel).unwrap_or(&stored).to_vec();
		for bytes in [monitor.clone(), [sentinel, &monitor].concat()] {
			KVStoreSync::write(&store.inner, MONITORS, secondary, &key, bytes).unwrap();
			assert_same_monitors(&store, &cfgs[0]);
			assert_eq!(latest_update_ids(&read_ahead(&store, &cfgs[0]).unwrap()), [10]);
		}
	}

	#[test]
	fn dropping_the_store_ends_its_reads() {
		let store = TestStore::new(Duration::ZERO);
		let update = |id: u64| (id.to_string(), vec![id as u8]);
		let updates: HashMap<_, _> = (1..=9).map(update).collect();
		for (key, value) in &updates {
			KVStoreSync::write(&store.inner, UPDATES, "monitor", key, value.clone()).unwrap();
		}
		store.slow.lock().unwrap().extend((3..=9).map(|id| id.to_string()));
		let runtime = runtime();
		let inner = Arc::clone(&store) as Arc<DynStore>;
		let ahead =
			MonitorReadAheadStore::new(inner, runtime.handle().clone(), MAX_PENDING_UPDATES);
		for id in 1..=2u64 {
			let key = id.to_string();
			assert_eq!(ahead.read(UPDATES, "monitor", &key).unwrap(), updates[&key]);
		}
		assert_eq!(store.running.load(Ordering::SeqCst), 7);
		drop(ahead);
		assert_eq!(store.running.load(Ordering::SeqCst), 0);
		assert!(store.changes.lock().unwrap().is_empty());
	}
}
