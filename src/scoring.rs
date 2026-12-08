use std::io::Cursor;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use lightning::routing::scoring::ChannelLiquidities;
use lightning::util::ser::{Readable, Writeable};
use lightning::{log_error, log_info, log_trace};

use crate::config::{
	EXTERNAL_PATHFINDING_SCORES_SYNC_INTERVAL, EXTERNAL_PATHFINDING_SCORES_SYNC_TIMEOUT_SECS,
};
use crate::io::utils::write_external_pathfinding_scores_to_local_cache;
use crate::lightning_activity::LightningActivityReceiver;
use crate::logger::LdkLogger;
use crate::runtime::RuntimeControl;
use crate::{write_node_metrics, DynStore, Logger, NodeMetrics, Scorer};

/// Start a background task that periodically downloads scores via an external url and merges them into the local
/// pathfinding scores.
///
/// The scores only serve routing, so the first download waits until `lightning_active` reports
/// that the node has a channel. The downloaded scores are cached in `storage_dir_path`, never in
/// `kv_store`.
pub fn setup_background_pathfinding_scores_sync(
	url: String, scorer: Arc<Mutex<crate::types::Scorer>>, node_metrics: Arc<RwLock<NodeMetrics>>,
	kv_store: Arc<DynStore>, storage_dir_path: String, logger: Arc<Logger>,
	runtime: Arc<RuntimeControl>, mut stop_receiver: tokio::sync::watch::Receiver<()>,
	mut lightning_active: LightningActivityReceiver,
) {
	log_info!(logger, "External scores background syncing enabled from {}", url);

	let logger = Arc::clone(&logger);

	runtime.spawn_cancellable_background_task(async move {
		tokio::select! {
			_ = stop_receiver.changed() => {
				log_trace!(logger, "Stopping background syncing external scores.");
				return;
			}
			_ = lightning_active.wait_until_active() => {}
		}
		let mut interval = tokio::time::interval(EXTERNAL_PATHFINDING_SCORES_SYNC_INTERVAL);
		loop {
			tokio::select! {
				_ = stop_receiver.changed() => {
					log_trace!(
						logger,
						"Stopping background syncing external scores.",
					);
					return;
				}
				_ = interval.tick() => {
					log_trace!(
						logger,
						"Background sync of external scores started.",
					);

					sync_external_scores(logger.as_ref(), scorer.as_ref(), node_metrics.as_ref(), Arc::clone(&kv_store), &storage_dir_path, &url).await;
				}
			}
		}
	});
}

async fn sync_external_scores(
	logger: &Logger, scorer: &Mutex<Scorer>, node_metrics: &RwLock<NodeMetrics>,
	kv_store: Arc<DynStore>, storage_dir_path: &str, url: &String,
) -> () {
	let response = tokio::time::timeout(
		Duration::from_secs(EXTERNAL_PATHFINDING_SCORES_SYNC_TIMEOUT_SECS),
		reqwest::get(url),
	)
	.await;

	let response = match response {
		Ok(resp) => resp,
		Err(e) => {
			log_error!(logger, "Retrieving external scores timed out: {}", e);
			return;
		},
	};
	let response = match response {
		Ok(resp) => resp,
		Err(e) => {
			log_error!(logger, "Failed to retrieve external scores update: {}", e);
			return;
		},
	};
	let body = match response.bytes().await {
		Ok(bytes) => bytes,
		Err(e) => {
			log_error!(logger, "Failed to read external scores update: {}", e);
			return;
		},
	};
	let mut reader = Cursor::new(body);
	match ChannelLiquidities::read(&mut reader) {
		Ok(liquidities) => {
			cache_external_scores(storage_dir_path.to_owned(), liquidities.encode(), logger).await;

			let duration_since_epoch =
				SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap();
			scorer.lock().unwrap().merge(liquidities, duration_since_epoch);
			let mut locked_node_metrics = node_metrics.write().unwrap();
			locked_node_metrics.latest_pathfinding_scores_sync_timestamp =
				Some(duration_since_epoch.as_secs());
			write_node_metrics(&*locked_node_metrics, Arc::clone(&kv_store), logger)
				.unwrap_or_else(|e| {
					log_error!(logger, "Persisting node metrics failed: {}", e);
				});
			log_trace!(logger, "External scores merged successfully");
		},
		Err(e) => {
			log_error!(logger, "Failed to parse external scores update: {}", e);
		},
	}
}

/// Writes the scores to the local cache off the async workers. A failure only costs the next
/// start its cached scores, so it is logged and otherwise ignored.
async fn cache_external_scores(storage_dir_path: String, encoded_scores: Vec<u8>, logger: &Logger) {
	let write = tokio::task::spawn_blocking(move || {
		write_external_pathfinding_scores_to_local_cache(&storage_dir_path, &encoded_scores)
	});
	match write.await {
		Ok(Ok(())) => {},
		Ok(Err(e)) => log_error!(logger, "Failed to persist external scores to cache: {}", e),
		Err(e) => log_error!(logger, "Failed to persist external scores to cache: {}", e),
	}
}
