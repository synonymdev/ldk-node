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

use std::sync::{Once, OnceLock};

use tokio::sync::watch;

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
