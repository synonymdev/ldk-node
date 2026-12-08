// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Tracks whether the node has anything Lightning to do, so that network work which only serves
//! Lightning can wait for the first channel.
//!
//! Only work that serves routing is deferred: Rapid Gossip Sync and the external pathfinding
//! scores sync. Chain syncing of the channel manager, the chain monitor and the output sweeper
//! never is.

use tokio::sync::watch;

/// Returns whether a node holding this state has nothing Lightning to route for or to watch: no
/// channel in any state (pending ones included), no channel monitor (a closed channel keeps its
/// monitor until it is fully resolved and archived) and no output the sweeper still tracks.
///
/// Any one of them being present makes the node behave exactly as if nothing were deferred.
pub(crate) fn is_lightning_idle(
	num_channels: usize, num_channel_monitors: usize, num_tracked_sweeper_outputs: usize,
) -> bool {
	num_channels == 0 && num_channel_monitors == 0 && num_tracked_sweeper_outputs == 0
}

/// Whether the node has had anything Lightning to do since it was started.
///
/// Starts out active, so nothing is deferred unless [`Self::reset`] says the node is idle.
pub(crate) struct LightningActivity {
	active: watch::Sender<bool>,
}

impl LightningActivity {
	pub(crate) fn new() -> Self {
		Self { active: watch::Sender::new(true) }
	}

	/// Sets the state a start found. Only called while no background task is running.
	pub(crate) fn reset(&self, active: bool) {
		self.active.send_replace(active);
	}

	/// Marks the node as active, which starts the deferred work. Returns whether this call was the
	/// one that did.
	pub(crate) fn activate(&self) -> bool {
		self.active.send_if_modified(|active| !std::mem::replace(active, true))
	}

	pub(crate) fn subscribe(&self) -> LightningActivityReceiver {
		LightningActivityReceiver { active: self.active.subscribe() }
	}

	#[cfg(test)]
	pub(crate) fn is_active(&self) -> bool {
		*self.active.borrow()
	}
}

/// A deferred task's view of [`LightningActivity`].
pub(crate) struct LightningActivityReceiver {
	active: watch::Receiver<bool>,
}

impl LightningActivityReceiver {
	/// Returns once the node is active. Also returns if the [`LightningActivity`] is gone, so a
	/// waiting task falls back to running rather than never running.
	pub(crate) async fn wait_until_active(&mut self) {
		let _ = self.active.wait_for(|active| *active).await;
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::*;

	#[test]
	fn idle_only_without_channels_monitors_and_tracked_outputs() {
		assert!(is_lightning_idle(0, 0, 0));
		// An open or pending channel.
		assert!(!is_lightning_idle(1, 0, 0));
		// A closed channel whose monitor is not archived yet.
		assert!(!is_lightning_idle(0, 1, 0));
		// A closed channel's output still awaiting its sweep.
		assert!(!is_lightning_idle(0, 0, 1));
		assert!(!is_lightning_idle(2, 2, 3));
	}

	#[test]
	fn new_activity_defers_nothing() {
		let activity = LightningActivity::new();
		assert!(activity.is_active());
		assert!(!activity.activate());
	}

	#[tokio::test]
	async fn active_node_does_not_wait() {
		let activity = LightningActivity::new();
		activity.reset(true);
		let mut receiver = activity.subscribe();
		tokio::time::timeout(Duration::from_secs(5), receiver.wait_until_active()).await.unwrap();
	}

	#[tokio::test]
	async fn idle_node_waits_for_the_first_channel() {
		let activity = LightningActivity::new();
		activity.reset(false);
		assert!(!activity.is_active());
		let mut receiver = activity.subscribe();
		let mut late_receiver = activity.subscribe();

		let waiting =
			tokio::time::timeout(Duration::from_millis(100), receiver.wait_until_active()).await;
		assert!(waiting.is_err(), "deferred work must not start while idle");

		let waiter = tokio::spawn(async move { receiver.wait_until_active().await });
		// Only the first activation reports that it started the deferred work.
		assert!(activity.activate());
		assert!(!activity.activate());
		tokio::time::timeout(Duration::from_secs(5), waiter).await.unwrap().unwrap();

		// A task that starts waiting after the activation sees it too.
		tokio::time::timeout(Duration::from_secs(5), late_receiver.wait_until_active())
			.await
			.unwrap();
		let mut receiver = activity.subscribe();
		tokio::time::timeout(Duration::from_secs(5), receiver.wait_until_active()).await.unwrap();
	}

	#[tokio::test]
	async fn each_start_resets_the_state() {
		let activity = LightningActivity::new();
		activity.reset(false);
		assert!(activity.activate());

		// Stopped with its last channel gone, then started again.
		activity.reset(false);
		let mut receiver = activity.subscribe();
		let waiting =
			tokio::time::timeout(Duration::from_millis(100), receiver.wait_until_active()).await;
		assert!(waiting.is_err());
		assert!(activity.activate());
	}

	#[tokio::test]
	async fn dropped_activity_releases_waiting_tasks() {
		let activity = LightningActivity::new();
		activity.reset(false);
		let mut receiver = activity.subscribe();
		drop(activity);
		tokio::time::timeout(Duration::from_secs(5), receiver.wait_until_active()).await.unwrap();
	}
}
