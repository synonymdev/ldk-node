// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Stops nodes after a panic in bindings builds.
//!
//! The mobile bindings unwind, so a panic no longer aborts the process: UniFFI turns one inside an
//! export into an error and Tokio contains one inside a task. Whatever the panicking code was
//! changing may be half updated, so no node built before it may keep running or persisting.

use std::future::Future;
use std::sync::{Once, OnceLock};

use lightning::io::Error as LdkIoError;
use tokio::sync::watch;

use crate::Error;

#[derive(Default)]
pub(crate) struct Panics {
	pub count: u64,
	pub last: String,
}

fn sender() -> &'static watch::Sender<Panics> {
	static SENDER: OnceLock<watch::Sender<Panics>> = OnceLock::new();
	SENDER.get_or_init(|| watch::channel(Panics::default()).0)
}

/// Records every panic from now on, on any thread, and then runs the previous hook.
///
/// The hook only records: it runs on the panicking thread with that thread's locks still held.
pub(crate) fn install_hook() {
	static INSTALL: Once = Once::new();
	INSTALL.call_once(|| {
		let previous = std::panic::take_hook();
		std::panic::set_hook(Box::new(move |info| {
			sender().send_modify(|panics| {
				panics.count += 1;
				panics.last = info.to_string();
			});
			previous(info);
		}));
	});
}

pub(crate) fn count() -> u64 {
	sender().borrow().count
}

pub(crate) fn subscribe() -> watch::Receiver<Panics> {
	sender().subscribe()
}

/// Refuses a call that changes channel state once a panic occurred since the node was built.
pub(crate) fn check(panics_at_build: u64) -> Result<(), Error> {
	if count() != panics_at_build {
		return Err(Error::PersistenceFailed);
	}
	Ok(())
}

/// Runs `processor` until a panic is recorded on top of `panics_at_build`, then drops it, which
/// skips everything it would still have persisted. The check sits inside the task so that it holds
/// until the processor has ended, also while [`Node::stop`] is waiting for it.
///
/// Ending this way is not reported as a failure: the failure handler cancels the tracked tasks, the
/// panic guard among them, before that has disconnected the peers.
///
/// [`Node::stop`]: crate::Node::stop
pub(crate) async fn end_on_panic<F>(panics_at_build: u64, processor: F) -> Result<(), LdkIoError>
where
	F: Future<Output = Result<(), LdkIoError>>,
{
	let mut panics = subscribe();
	tokio::select! {
		biased;
		_ = panics.wait_for(|p| p.count != panics_at_build) => Ok(()),
		result = processor => result,
	}
}

#[cfg(test)]
mod tests {
	use lightning::io::ErrorKind;

	use super::*;

	#[tokio::test]
	async fn the_processor_runs_only_until_a_panic() {
		let failing = async { Err(LdkIoError::new(ErrorKind::Other, "own result")) };
		assert!(end_on_panic(count(), failing).await.is_err());

		// A count that differs from the current one stands for a panic since the build.
		let endless = std::future::pending();
		assert!(end_on_panic(count().wrapping_add(1), endless).await.is_ok());
	}
}
