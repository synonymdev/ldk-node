// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Tracks whether the node has a channel to route over, so that network work which only serves
//! routing can wait for the first channel.
//!
//! Two conditions are told apart:
//! - Routing work, i.e. Rapid Gossip Sync and the external pathfinding scores sync, is deferred
//!   while the node has no channel, see [`is_routing_idle`]. Closed channels' monitors and outputs
//!   left to sweep do not count: claiming and sweeping happen on chain and need no route.
//! - Chain syncing of the channel manager, the chain monitor and the output sweeper is never
//!   deferred. Only the moment its Electrum connection is opened depends on whether there is
//!   anything to watch, see [`has_nothing_to_watch`].

use tokio::sync::watch;

/// Returns whether a node with this many channels, in any state and pending ones included, has
/// nothing to route over, so that the syncs which only serve routing can wait.
pub(crate) fn is_routing_idle(num_channels: usize) -> bool {
	num_channels == 0
}

/// Returns whether a node holding this state has nothing on chain to watch for Lightning: no
/// channel in any state (pending ones included), no channel monitor (a closed channel keeps its
/// monitor until it is fully resolved and archived) and no output the sweeper still tracks.
///
/// Any one of them being present makes the node connect its Lightning chain sync in `start`.
pub(crate) fn has_nothing_to_watch(
	num_channels: usize, num_channel_monitors: usize, num_tracked_sweeper_outputs: usize,
) -> bool {
	num_channels == 0 && num_channel_monitors == 0 && num_tracked_sweeper_outputs == 0
}

/// Whether the node has had a channel since it was started.
///
/// Starts out active, so nothing is deferred unless [`Self::reset`] says the node has none.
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
	fn nothing_to_watch_only_without_channels_monitors_and_tracked_outputs() {
		assert!(has_nothing_to_watch(0, 0, 0));
		// An open or pending channel.
		assert!(!has_nothing_to_watch(1, 0, 0));
		// A closed channel whose monitor is not archived yet.
		assert!(!has_nothing_to_watch(0, 1, 0));
		// A closed channel's output still awaiting its sweep.
		assert!(!has_nothing_to_watch(0, 0, 1));
		assert!(!has_nothing_to_watch(2, 2, 3));
	}

	#[test]
	fn routing_is_idle_exactly_without_channels() {
		// Monitors and tracked outputs of closed channels are no input: they need no route.
		assert!(is_routing_idle(0));
		assert!(!is_routing_idle(1));
		assert!(!is_routing_idle(5));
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
