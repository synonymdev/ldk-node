use std::io::Cursor;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use lightning::routing::scoring::ChannelLiquidities;
use lightning::util::ser::Readable;
use lightning::{log_error, log_info, log_trace};

use crate::config::{
	EXTERNAL_PATHFINDING_SCORES_MAX_BODY_BYTES, EXTERNAL_PATHFINDING_SCORES_SYNC_INTERVAL,
	EXTERNAL_PATHFINDING_SCORES_SYNC_RETRY_BACKOFFS, EXTERNAL_PATHFINDING_SCORES_SYNC_TIMEOUT_SECS,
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
/// With nothing cached, a node whose download fails routes on its own scores alone, so a download
/// that did not come through is retried after [`EXTERNAL_PATHFINDING_SCORES_SYNC_RETRY_BACKOFFS`]
/// rather than after the full interval. An answer that is not usable scores waits the interval.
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
						EXTERNAL_PATHFINDING_SCORES_MAX_BODY_BYTES,
					)
					.await;
					// Only a download that did not come through is worth repeating soon. Scores
					// the server did send but that cannot be used will not differ a minute later.
					let unreachable = matches!(synced, ScoresSync::Unreachable);
					failed_syncs = if unreachable { failed_syncs + 1 } else { 0 };
					next_sync = next_scores_sync_delay(failed_syncs);
					if unreachable {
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

/// The wait before the next sync: the regular interval after a download that came through, and
/// after `failed_syncs` in a row that did not, the backoff for that many, the last one from then
/// on.
fn next_scores_sync_delay(failed_syncs: usize) -> Duration {
	let backoffs = EXTERNAL_PATHFINDING_SCORES_SYNC_RETRY_BACKOFFS;
	match failed_syncs.checked_sub(1) {
		None => EXTERNAL_PATHFINDING_SCORES_SYNC_INTERVAL,
		Some(retry) => backoffs[retry.min(backoffs.len() - 1)],
	}
}

/// How a scores sync ended.
#[derive(Debug, PartialEq, Eq)]
enum ScoresSync {
	/// The scores were downloaded and merged.
	Synced,
	/// The download did not come through: no connection, a timeout, or a server that is failing
	/// or asks to be tried later.
	Unreachable,
	/// The server answered with something that is not usable scores.
	Unusable,
}

#[derive(Debug)]
enum ScoresFetchError {
	/// The download did not come through; another try soon may.
	Unreachable(String),
	/// The server answered, with a response another try would get again.
	Unusable(String),
}

/// Downloads the scores at `url`, headers and body within `timeout` in total, giving up on a body
/// of more than `max_body_bytes`.
async fn fetch_external_scores(
	url: &str, timeout: Duration, max_body_bytes: usize,
) -> Result<Vec<u8>, ScoresFetchError> {
	let fetch = async {
		let mut response =
			reqwest::get(url).await.map_err(|e| ScoresFetchError::Unreachable(e.to_string()))?;
		let status = response.status();
		// The server is failing or timed the request out: 5xx, request timeout. A rate limit (429)
		// is not retried early; it waits the regular interval like any other refusal.
		let try_later = status.is_server_error() || status == reqwest::StatusCode::REQUEST_TIMEOUT;
		if try_later {
			return Err(ScoresFetchError::Unreachable(format!("server answered {}", status)));
		}
		if !status.is_success() {
			return Err(ScoresFetchError::Unusable(format!("server answered {}", status)));
		}
		let too_large =
			|| ScoresFetchError::Unusable(format!("response exceeds {} bytes", max_body_bytes));
		if response.content_length().is_some_and(|len| len > max_body_bytes as u64) {
			return Err(too_large());
		}
		let mut body = Vec::new();
		while let Some(chunk) =
			response.chunk().await.map_err(|e| ScoresFetchError::Unreachable(e.to_string()))?
		{
			if body.len() + chunk.len() > max_body_bytes {
				return Err(too_large());
			}
			body.extend_from_slice(&chunk);
		}
		Ok(body)
	};
	match tokio::time::timeout(timeout, fetch).await {
		Ok(res) => res,
		Err(_) => {
			Err(ScoresFetchError::Unreachable(format!("timed out after {}s", timeout.as_secs())))
		},
	}
}

/// Downloads the scores and merges them into `scorer`.
async fn sync_external_scores(
	logger: &Logger, scorer: &Mutex<Scorer>, node_metrics: &RwLock<NodeMetrics>,
	kv_store: Arc<DynStore>, url: &str, timeout: Duration, max_body_bytes: usize,
) -> ScoresSync {
	let body = match fetch_external_scores(url, timeout, max_body_bytes).await {
		Ok(body) => body,
		Err(ScoresFetchError::Unreachable(e)) => {
			log_error!(logger, "Failed to retrieve external scores update: {}", e);
			return ScoresSync::Unreachable;
		},
		Err(ScoresFetchError::Unusable(e)) => {
			log_error!(logger, "Failed to retrieve external scores update: {}", e);
			return ScoresSync::Unusable;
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
			ScoresSync::Synced
		},
		Err(e) => {
			log_error!(logger, "Failed to parse external scores update: {}", e);
			ScoresSync::Unusable
		},
	}
}

#[cfg(test)]
mod tests {
	use std::io::{Read, Write};
	use std::net::TcpListener;
	use std::thread;
	use std::time::Instant;

	use lightning::routing::scoring::{
		CombinedScorer, ProbabilisticScorer, ProbabilisticScoringDecayParameters,
	};

	use super::*;
	use crate::io::test_utils::InMemoryStore;
	use crate::types::Graph;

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

	// Serves one HTTP response with `status`, announcing `body` and sending all of it or, with
	// `stall`, only its first half.
	fn serve_scores(status: &'static str, body: Vec<u8>, stall: bool) -> String {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let url = format!("http://{}/scores", listener.local_addr().unwrap());
		thread::spawn(move || {
			let (mut stream, _) = listener.accept().unwrap();
			let mut request = [0u8; 1024];
			let _ = stream.read(&mut request);
			let header = format!(
				"HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
				status,
				body.len()
			);
			let sent = if stall { body.len() / 2 } else { body.len() };
			// The client may hang up early, e.g. on a body it finds too large.
			let _ = stream.write_all(header.as_bytes());
			let _ = stream.write_all(&body[..sent]);
			let _ = stream.flush();
			if stall {
				// Keep the connection open without the rest of the body.
				thread::sleep(Duration::from_secs(10));
			}
		});
		url
	}

	const MAX_BODY: usize = 1024 * 1024;

	#[tokio::test]
	async fn scores_fetch_returns_the_whole_body() {
		let body = vec![7u8; 64 * 1024];
		let url = serve_scores("200 OK", body.clone(), false);
		let fetched = fetch_external_scores(&url, Duration::from_secs(10), MAX_BODY).await;
		assert_eq!(fetched.unwrap(), body);
	}

	#[tokio::test]
	async fn scores_fetch_deadline_covers_the_body() {
		// The headers arrive at once; the body never completes.
		let url = serve_scores("200 OK", vec![7u8; 64 * 1024], true);
		let started = Instant::now();
		let fetched = fetch_external_scores(&url, Duration::from_millis(500), MAX_BODY).await;
		assert!(
			matches!(fetched, Err(ScoresFetchError::Unreachable(e)) if e.contains("timed out"))
		);
		assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
	}

	#[tokio::test]
	async fn scores_fetch_gives_up_on_a_body_past_the_cap() {
		// Announced as too large: refused before any of the body is read.
		let url = serve_scores("200 OK", vec![7u8; 64 * 1024], false);
		let fetched = fetch_external_scores(&url, Duration::from_secs(10), 1024).await;
		assert!(matches!(fetched, Err(ScoresFetchError::Unusable(e)) if e.contains("exceeds")));

		// At the cap exactly, it is taken.
		let url = serve_scores("200 OK", vec![7u8; 1024], false);
		let fetched = fetch_external_scores(&url, Duration::from_secs(10), 1024).await;
		assert_eq!(fetched.unwrap().len(), 1024);
	}

	#[tokio::test]
	async fn scores_fetch_tells_failed_downloads_from_unusable_answers() {
		let timeout = Duration::from_secs(10);
		// Nothing listens: worth another try soon.
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let url = format!("http://{}/scores", listener.local_addr().unwrap());
		drop(listener);
		let fetched = fetch_external_scores(&url, timeout, MAX_BODY).await;
		assert!(matches!(fetched, Err(ScoresFetchError::Unreachable(_))));

		// So are a server error and a request timeout.
		for status in ["503 Service Unavailable", "408 Request Timeout"] {
			let url = serve_scores(status, b"busy".to_vec(), false);
			let fetched = fetch_external_scores(&url, timeout, MAX_BODY).await;
			assert!(matches!(fetched, Err(ScoresFetchError::Unreachable(_))), "{}", status);
		}

		// A missing file would be missing again a minute later, and a rate limit is not hammered.
		for status in ["404 Not Found", "429 Too Many Requests"] {
			let url = serve_scores(status, b"no".to_vec(), false);
			let fetched = fetch_external_scores(&url, timeout, MAX_BODY).await;
			assert!(matches!(fetched, Err(ScoresFetchError::Unusable(_))), "{}", status);
		}
	}

	async fn sync_from(url: &str) -> ScoresSync {
		let logger = Logger::new_log_facade();
		let network_graph =
			Arc::new(Graph::new(bitcoin::Network::Regtest, Arc::new(Logger::new_log_facade())));
		let local_scorer = ProbabilisticScorer::new(
			ProbabilisticScoringDecayParameters::default(),
			network_graph,
			Arc::new(Logger::new_log_facade()),
		);
		let scorer = Mutex::new(CombinedScorer::new(local_scorer));
		let node_metrics = RwLock::new(NodeMetrics::default());
		let store: Arc<DynStore> = Arc::new(InMemoryStore::new());
		let synced = sync_external_scores(
			&logger,
			&scorer,
			&node_metrics,
			store,
			url,
			Duration::from_secs(10),
			MAX_BODY,
		)
		.await;
		let merged = node_metrics.read().unwrap().latest_pathfinding_scores_sync_timestamp;
		assert_eq!(merged.is_some(), synced == ScoresSync::Synced);
		synced
	}

	#[tokio::test]
	async fn only_failed_downloads_are_retried_on_the_backoff() {
		// A length-prefixed TLV stream whose record 0 is an empty map of channel liquidities.
		let url = serve_scores("200 OK", vec![4u8, 0, 2, 0, 0], false);
		assert_eq!(sync_from(&url).await, ScoresSync::Synced);

		// An error page served with 200, or scores in a format this version cannot read: the
		// next try waits the regular interval.
		let url = serve_scores("200 OK", b"<html>maintenance</html>".to_vec(), false);
		assert_eq!(sync_from(&url).await, ScoresSync::Unusable);

		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let url = format!("http://{}/scores", listener.local_addr().unwrap());
		drop(listener);
		assert_eq!(sync_from(&url).await, ScoresSync::Unreachable);
	}
}
