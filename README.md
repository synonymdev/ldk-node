# LDK Node

[![Crate](https://img.shields.io/crates/v/ldk-node.svg?logo=rust)](https://crates.io/crates/ldk-node)
[![Documentation](https://img.shields.io/static/v1?logo=read-the-docs&label=docs.rs&message=ldk-node&color=informational)](https://docs.rs/ldk-node)
[![Maven Central Android](https://img.shields.io/maven-central/v/org.lightningdevkit/ldk-node-android)](https://central.sonatype.com/artifact/org.lightningdevkit/ldk-node-android)
[![Maven Central JVM](https://img.shields.io/maven-central/v/org.lightningdevkit/ldk-node-jvm)](https://central.sonatype.com/artifact/org.lightningdevkit/ldk-node-jvm)
[![Security Audit](https://github.com/lightningdevkit/ldk-node/actions/workflows/audit.yml/badge.svg)](https://github.com/lightningdevkit/ldk-node/actions/workflows/audit.yml)

A ready-to-go Lightning node library built using [LDK][ldk] and [BDK][bdk].

LDK Node is a self-custodial Lightning node in library form. Its central goal is to provide a small, simple, and straightforward interface that enables users to easily set up and run a Lightning node with an integrated on-chain wallet. While minimalism is at its core, LDK Node aims to be sufficiently modular and configurable to be useful for a variety of use cases.

## Getting Started
The primary abstraction of the library is the [`Node`][api_docs_node], which can be retrieved by setting up and configuring a [`Builder`][api_docs_builder] to your liking and calling one of the `build` methods. `Node` can then be controlled via commands such as `start`, `stop`, `open_channel`, `send`, etc.

```rust
use ldk_node::Builder;
use ldk_node::lightning_invoice::Bolt11Invoice;
use ldk_node::lightning::ln::msgs::SocketAddress;
use ldk_node::bitcoin::secp256k1::PublicKey;
use ldk_node::bitcoin::Network;
use std::str::FromStr;

fn main() {
	let mut builder = Builder::new();
	builder.set_network(Network::Testnet);
	builder.set_chain_source_esplora("https://blockstream.info/testnet/api".to_string(), None);
	builder.set_gossip_source_rgs("https://rapidsync.lightningdevkit.org/testnet/snapshot".to_string());

	let node = builder.build().unwrap();

	node.start().unwrap();

	let funding_address = node.onchain_payment().new_address();

	// .. fund address ..

	let node_id = PublicKey::from_str("NODE_ID").unwrap();
	let node_addr = SocketAddress::from_str("IP_ADDR:PORT").unwrap();
	node.open_channel(node_id, node_addr, 10000, None, None).unwrap();

	let event = node.wait_next_event();
	println!("EVENT: {:?}", event);
	node.event_handled();

	let invoice = Bolt11Invoice::from_str("INVOICE_STR").unwrap();
	node.bolt11_payment().send(&invoice, None).unwrap();

	node.stop().unwrap();
}
```

## Modularity

LDK Node currently comes with a decidedly opinionated set of design choices:

- On-chain data is handled by the integrated [BDK][bdk] wallet.
- Chain data may currently be sourced from the Bitcoin Core RPC interface, or from an [Electrum][electrum] or [Esplora][esplora] server.
- Wallet and channel state may be persisted to an [SQLite][sqlite] database, to file system, or to a custom back-end to be implemented by the user.
- Gossip data may be sourced via Lightning's peer-to-peer network or the [Rapid Gossip Sync](https://docs.rs/lightning-rapid-gossip-sync/*/lightning_rapid_gossip_sync/) protocol.
- Entropy for the Lightning and on-chain wallets may be sourced from raw bytes or a [BIP39](https://github.com/bitcoin/bips/blob/master/bip-0039.mediawiki) mnemonic. In addition, LDK Node offers the means to generate and persist the entropy bytes to disk.

### On-chain send results

`OnchainPayment::send_to_address_with_broadcast_result` and
`send_all_to_address_with_broadcast_result` submit a signed transaction directly to the
configured chain source. They return `Accepted { txid }` only when that backend acknowledges
the submitted transaction. `Rejected { txid, reason }` records a recognized refusal response;
`Unknown { txid }` covers a lost or ambiguous result. Both retain the locally computed txid.
Neither a refusal nor an unknown result proves the transaction was never delivered, so callers
must not create a replacement payment from either result. Backend acknowledgement is not
confirmation or guaranteed network propagation. An `Err` from these methods means this call did
not initiate broadcast.

The existing `send_to_address` and `send_all_to_address` methods still return a local txid after
attempting queue admission, even if admission fails. Their returned txid gives no backend
acceptance assurance. The on-chain variant of
`UnifiedQrPayment::send` has the same queueing semantics.

## Language Support
LDK Node itself is written in [Rust][rust] and may therefore be natively added as a library dependency to any `std` Rust program. However, beyond its Rust API it also offers language bindings for [Swift][swift], [Kotlin][kotlin], and [Python][python] based on the [UniFFI](https://github.com/mozilla/uniffi-rs/). Moreover, [Flutter bindings][flutter_bindings] are also available.

## MSRV
The Minimum Supported Rust Version (MSRV) is currently 1.85.0.

[api_docs]: https://docs.rs/ldk-node/*/ldk_node/
[api_docs_node]: https://docs.rs/ldk-node/*/ldk_node/struct.Node.html
[api_docs_builder]: https://docs.rs/ldk-node/*/ldk_node/struct.Builder.html
[rust_crate]: https://crates.io/
[ldk]: https://lightningdevkit.org/
[bdk]: https://bitcoindevkit.org/
[electrum]: https://github.com/spesmilo/electrum-protocol
[esplora]: https://github.com/Blockstream/esplora
[sqlite]: https://sqlite.org/
[rust]: https://www.rust-lang.org/
[swift]: https://www.swift.org/
[kotlin]: https://kotlinlang.org/
[python]: https://www.python.org/
[flutter_bindings]: https://github.com/LtbLightning/ldk-node-flutter

### Retaining an original node during VSS shutdown

Rust callers using the built-in VSS store and a node-owned runtime can consume an exclusively
owned node with `Node::try_into_shutdown`. Drop its payment, liquidity and prepared-send handles
first. Unsupported stores, borrowed runtimes or retained children return the original node
without beginning shutdown. Ordinary `Node::stop` remains restartable. If it cancels admitted work, a later consuming shutdown on the same node retains that failure; ordinary stop is not a persistence or drainage receipt.

Keep the returned `NodeShutdown` across `ShutdownError::TimedOut` and wait again on that same
owner. This closes admission, waits for admitted native callbacks and peer workers, finishes the
background processor and then closes and drains the original store. A persistence error or an
interrupted task remains a failure; a later successful write cannot erase it. Dropping the owner
or cancelling a waiter is not evidence that shutdown succeeded.

Reference-counted Rust and generated-language callers can instead use `Node::prepare_shutdown`.
It returns a retained `NodeShutdownHandle` without stopping the node. Repeated preparations
share the same native owner. Close application admission, finish admitted operations and event
listeners, then release every Node alias and payment handle. Preserve genuine pending sends
until they finish. Clearing one variable, cancelling a listener task, or destroying a foreign
wrapper does not prove that its native calls have ended.

Call the handle's `wait(timeout_millis)` off the UI thread. `PendingHandles` leaves the original
node unchanged while aliases or children remain; `Busy` means another waiter owns the transition.
After exclusive ownership is obtained, timeouts and failures stay attached to that same original
shutdown. Retain the handle and application lifecycle fence until successful completion. An idle
event waiter must actually finish or release its native future; language-level cancellation alone
may not do so.

If you abandon the last shutdown handle while it alone owns a running node before shutdown
starts, including after `PendingHandles` for a child, the VSS store stays locked in this
process. A local stop cannot rule out a remote write arriving late. Release the child and retry
on the same handle. Dropping a preparation while a separate node alias remains leaves that
alias in control.

The result concerns this node's work, not independent nodes, processes or storage writers. It
supplies neither a complete-wallet backup nor a server migration receipt. Applications still
need ownership fencing across every original domain and compatible server enforcement before
changing storage ownership.
