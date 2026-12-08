use std::io::Cursor;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use lightning::routing::scoring::ChannelLiquidities;
use lightning::util::ser::Readable;
use lightning::{log_error, log_info, log_trace};

use crate::config::{
	EXTERNAL_PATHFINDING_SCORES_SYNC_INTERVAL, EXTERNAL_PATHFINDING_SCORES_SYNC_RETRY_BACKOFFS,
	EXTERNAL_PATHFINDING_SCORES_SYNC_TIMEOUT_SECS,
};
use crate::lightning_activity::LightningActivityReceiver;
use crate::logger::LdkLogger;
use crate::runtime::RuntimeControl;
use crate::{write_node_metrics, DynStore, Logger, NodeMetrics, Scorer};

/// Start a background task that periodically downloads scores via an external url and merges them into the local
/// pathfinding scores.
///
/// The scores only serve routing, so the first download waits until `lightning_active` reports
/// that the node has a channel. The downloaded scores are merged in memory and stored nowhere:
/// each start downloads them again. `kv_store` only receives the node metrics.
///
/// With nothing cached, a node whose download fails routes on its own scores alone, so a failed
/// sync is retried after [`EXTERNAL_PATHFINDING_SCORES_SYNC_RETRY_BACKOFFS`] rather than after the
/// full interval.
pub fn setup_background_pathfinding_scores_sync(
	url: String, scorer: Arc<Mutex<crate::types::Scorer>>, node_metrics: Arc<RwLock<NodeMetrics>>,
	kv_store: Arc<DynStore>, logger: Arc<Logger>, runtime: Arc<RuntimeControl>,
	mut stop_receiver: tokio::sync::watch::Receiver<()>,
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
		let mut failed_syncs = 0;
		let mut next_sync = Duration::ZERO;
		loop {
			tokio::select! {
				_ = stop_receiver.changed() => {
					log_trace!(
						logger,
						"Stopping background syncing external scores.",
					);
					return;
				}
				_ = tokio::time::sleep(next_sync) => {
					log_trace!(
						logger,
						"Background sync of external scores started.",
					);

					let synced = sync_external_scores(
						logger.as_ref(),
						scorer.as_ref(),
						node_metrics.as_ref(),
						Arc::clone(&kv_store),
						&url,
						Duration::from_secs(EXTERNAL_PATHFINDING_SCORES_SYNC_TIMEOUT_SECS),
					)
					.await;
					failed_syncs = if synced { 0 } else { failed_syncs + 1 };
					next_sync = next_scores_sync_delay(failed_syncs);
					if !synced {
						log_info!(
							logger,
							"Retrying the external scores sync in {}s.",
							next_sync.as_secs()
						);
					}
				}
			}
		}
	});
}

/// The wait before the next sync: the regular interval after a success, and after `failed_syncs`
/// failures in a row the backoff for that many, the last one from then on.
fn next_scores_sync_delay(failed_syncs: usize) -> Duration {
	let backoffs = EXTERNAL_PATHFINDING_SCORES_SYNC_RETRY_BACKOFFS;
	match failed_syncs.checked_sub(1) {
		None => EXTERNAL_PATHFINDING_SCORES_SYNC_INTERVAL,
		Some(retry) => backoffs[retry.min(backoffs.len() - 1)],
	}
}

/// Downloads the scores at `url`, headers and body within `timeout` in total.
async fn fetch_external_scores(url: &str, timeout: Duration) -> Result<Vec<u8>, String> {
	let fetch = async {
		let response = reqwest::get(url).await.map_err(|e| e.to_string())?;
		let body = response.bytes().await.map_err(|e| e.to_string())?;
		Ok::<_, String>(body.to_vec())
	};
	match tokio::time::timeout(timeout, fetch).await {
		Ok(res) => res,
		Err(_) => Err(format!("timed out after {}s", timeout.as_secs())),
	}
}

/// Downloads the scores and merges them into `scorer`. Returns whether it did.
async fn sync_external_scores(
	logger: &Logger, scorer: &Mutex<Scorer>, node_metrics: &RwLock<NodeMetrics>,
	kv_store: Arc<DynStore>, url: &str, timeout: Duration,
) -> bool {
	let body = match fetch_external_scores(url, timeout).await {
		Ok(body) => body,
		Err(e) => {
			log_error!(logger, "Failed to retrieve external scores update: {}", e);
			return false;
		},
	};
	let mut reader = Cursor::new(body);
	match ChannelLiquidities::read(&mut reader) {
		Ok(liquidities) => {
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
			true
		},
		Err(e) => {
			log_error!(logger, "Failed to parse external scores update: {}", e);
			false
		},
	}
}

#[cfg(test)]
mod tests {
	use std::io::{Read, Write};
	use std::net::TcpListener;
	use std::thread;
	use std::time::Instant;

	use super::*;

	#[test]
	fn failed_scores_syncs_are_retried_on_a_capped_backoff() {
		assert_eq!(next_scores_sync_delay(0), EXTERNAL_PATHFINDING_SCORES_SYNC_INTERVAL);
		assert_eq!(next_scores_sync_delay(1), Duration::from_secs(30));
		assert_eq!(next_scores_sync_delay(2), Duration::from_secs(60));
		assert_eq!(next_scores_sync_delay(3), Duration::from_secs(5 * 60));
		// Capped, and never past the regular interval.
		assert_eq!(next_scores_sync_delay(4), Duration::from_secs(5 * 60));
		assert_eq!(next_scores_sync_delay(usize::MAX), Duration::from_secs(5 * 60));
		assert!(EXTERNAL_PATHFINDING_SCORES_SYNC_RETRY_BACKOFFS
			.iter()
			.all(|backoff| *backoff < EXTERNAL_PATHFINDING_SCORES_SYNC_INTERVAL));
	}

	// Serves one HTTP response announcing `body`, sending all of it or, with `stall`, only its
	// first half.
	fn serve_scores(body: Vec<u8>, stall: bool) -> String {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let url = format!("http://{}/scores", listener.local_addr().unwrap());
		thread::spawn(move || {
			let (mut stream, _) = listener.accept().unwrap();
			let mut request = [0u8; 1024];
			let _ = stream.read(&mut request);
			let header = format!(
				"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
				body.len()
			);
			stream.write_all(header.as_bytes()).unwrap();
			let sent = if stall { body.len() / 2 } else { body.len() };
			stream.write_all(&body[..sent]).unwrap();
			stream.flush().unwrap();
			if stall {
				// Keep the connection open without the rest of the body.
				thread::sleep(Duration::from_secs(10));
			}
		});
		url
	}

	#[tokio::test]
	async fn scores_fetch_returns_the_whole_body() {
		let body = vec![7u8; 64 * 1024];
		let url = serve_scores(body.clone(), false);
		let fetched = fetch_external_scores(&url, Duration::from_secs(10)).await;
		assert_eq!(fetched.unwrap(), body);
	}

	#[tokio::test]
	async fn scores_fetch_deadline_covers_the_body() {
		// The headers arrive at once; the body never completes.
		let url = serve_scores(vec![7u8; 64 * 1024], true);
		let started = Instant::now();
		let fetched = fetch_external_scores(&url, Duration::from_millis(500)).await;
		assert!(fetched.unwrap_err().contains("timed out"));
		assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
	}
}
