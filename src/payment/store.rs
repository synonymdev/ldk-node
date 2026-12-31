// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::collections::HashSet;
use std::future::Future;
use std::ops::Deref;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bitcoin::{BlockHash, Txid};
use lightning::ln::channelmanager::{PaymentId, RecentPaymentDetails};
use lightning::ln::msgs::DecodeError;
use lightning::offers::offer::OfferId;
use lightning::util::ser::{Readable, Writeable};
use lightning::{
	_init_and_read_len_prefixed_tlv_fields, impl_writeable_tlv_based,
	impl_writeable_tlv_based_enum, write_tlv_fields,
};
use lightning_types::payment::{PaymentHash, PaymentPreimage, PaymentSecret};
use lightning_types::string::UntrustedString;

use crate::data_store::{
	DataStore, DataStoreUpdateResult, StorableObject, StorableObjectId, StorableObjectUpdate,
};
use crate::error::Error;
use crate::hex_utils;
use crate::logger::LdkLogger;

/// Represents a payment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaymentDetails {
	/// The identifier of this payment.
	pub id: PaymentId,
	/// The kind of the payment.
	pub kind: PaymentKind,
	/// The amount transferred.
	///
	/// Will be `None` for variable-amount payments until we receive them.
	pub amount_msat: Option<u64>,
	/// The fees that were paid for this payment.
	///
	/// For Lightning payments, this will only be updated for outbound payments once they
	/// succeeded.
	///
	/// Will be `None` for Lightning payments made with LDK Node v0.4.x and earlier.
	pub fee_paid_msat: Option<u64>,
	/// The direction of the payment.
	pub direction: PaymentDirection,
	/// The status of the payment.
	pub status: PaymentStatus,
	/// The timestamp, in seconds since start of the UNIX epoch, when this entry was last updated.
	pub latest_update_timestamp: u64,
}

impl PaymentDetails {
	pub(crate) fn new(
		id: PaymentId, kind: PaymentKind, amount_msat: Option<u64>, fee_paid_msat: Option<u64>,
		direction: PaymentDirection, status: PaymentStatus,
	) -> Self {
		let latest_update_timestamp = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or(Duration::from_secs(0))
			.as_secs();
		Self { id, kind, amount_msat, fee_paid_msat, direction, status, latest_update_timestamp }
	}
}

impl Writeable for PaymentDetails {
	fn write<W: lightning::util::ser::Writer>(
		&self, writer: &mut W,
	) -> Result<(), lightning::io::Error> {
		write_tlv_fields!(writer, {
			(0, self.id, required), // Used to be `hash` for v0.2.1 and prior
			// 1 briefly used to be lsp_fee_limits, could probably be reused at some point in the future.
			// 2 used to be `preimage` before it was moved to `kind` in v0.3.0
			(2, None::<Option<PaymentPreimage>>, required),
			(3, self.kind, required),
			// 4 used to be `secret` before it was moved to `kind` in v0.3.0
			(4, None::<Option<PaymentSecret>>, required),
			(5, self.latest_update_timestamp, required),
			(6, self.amount_msat, required),
			(7, self.fee_paid_msat, option),
			(8, self.direction, required),
			(10, self.status, required)
		});
		Ok(())
	}
}

impl Readable for PaymentDetails {
	fn read<R: lightning::io::Read>(reader: &mut R) -> Result<PaymentDetails, DecodeError> {
		let unix_time_secs = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or(Duration::from_secs(0))
			.as_secs();
		_init_and_read_len_prefixed_tlv_fields!(reader, {
			(0, id, required), // Used to be `hash`
			(1, lsp_fee_limits, option),
			(2, preimage, required),
			(3, kind_opt, option),
			(4, secret, required),
			(5, latest_update_timestamp, (default_value, unix_time_secs)),
			(6, amount_msat, required),
			(7, fee_paid_msat, option),
			(8, direction, required),
			(10, status, required)
		});

		let id: PaymentId = id.0.ok_or(DecodeError::InvalidValue)?;
		let preimage: Option<PaymentPreimage> = preimage.0.ok_or(DecodeError::InvalidValue)?;
		let secret: Option<PaymentSecret> = secret.0.ok_or(DecodeError::InvalidValue)?;
		let latest_update_timestamp: u64 =
			latest_update_timestamp.0.ok_or(DecodeError::InvalidValue)?;
		let amount_msat: Option<u64> = amount_msat.0.ok_or(DecodeError::InvalidValue)?;
		let direction: PaymentDirection = direction.0.ok_or(DecodeError::InvalidValue)?;
		let status: PaymentStatus = status.0.ok_or(DecodeError::InvalidValue)?;

		let kind = if let Some(kind) = kind_opt {
			// If we serialized the payment kind, use it.
			// This will always be the case for any version after v0.2.1.
			kind
		} else {
			// Otherwise we persisted with v0.2.1 or before, and puzzle together the kind from the
			// provided fields.

			// We used to track everything by hash, but switched to track everything by id
			// post-v0.2.1. As both are serialized identically, we just switched the `0`-type field above
			// from `PaymentHash` to `PaymentId` and serialize a separate `PaymentHash` in
			// `PaymentKind` when needed. Here, for backwards compat, we can just re-create the
			// `PaymentHash` from the id, as 'back then' `payment_hash == payment_id` was always
			// true.
			let hash = PaymentHash(id.0);

			if secret.is_some() {
				if let Some(lsp_fee_limits) = lsp_fee_limits {
					let counterparty_skimmed_fee_msat = None;
					PaymentKind::Bolt11Jit {
						hash,
						preimage,
						secret,
						counterparty_skimmed_fee_msat,
						lsp_fee_limits,
						description: None,
						bolt11: None,
					}
				} else {
					PaymentKind::Bolt11 { hash, preimage, secret, description: None, bolt11: None }
				}
			} else {
				PaymentKind::Spontaneous { hash, preimage }
			}
		};

		Ok(PaymentDetails {
			id,
			kind,
			amount_msat,
			fee_paid_msat,
			direction,
			status,
			latest_update_timestamp,
		})
	}
}

impl StorableObjectId for PaymentId {
	fn encode_to_hex_str(&self) -> String {
		hex_utils::to_string(&self.0)
	}
}
impl StorableObject for PaymentDetails {
	type Id = PaymentId;
	type Update = PaymentDetailsUpdate;

	fn id(&self) -> Self::Id {
		self.id
	}

	fn update(&mut self, update: &Self::Update) -> bool {
		debug_assert_eq!(
			self.id, update.id,
			"We should only ever override payment data for the same payment id"
		);

		let mut updated = false;

		macro_rules! update_if_necessary {
			($val:expr, $update:expr) => {
				if $val != $update {
					$val = $update;
					updated = true;
				}
			};
		}

		if let Some(hash_opt) = update.hash {
			match self.kind {
				PaymentKind::Bolt12Offer { ref mut hash, .. } => {
					debug_assert_eq!(
						self.direction,
						PaymentDirection::Outbound,
						"We should only ever override payment hash for outbound BOLT 12 payments"
					);
					debug_assert!(
						hash.is_none() || *hash == hash_opt,
						"We should never change a payment hash after being initially set"
					);
					update_if_necessary!(*hash, hash_opt);
				},
				PaymentKind::Bolt12Refund { ref mut hash, .. } => {
					debug_assert_eq!(
						self.direction,
						PaymentDirection::Outbound,
						"We should only ever override payment hash for outbound BOLT 12 payments"
					);
					debug_assert!(
						hash.is_none() || *hash == hash_opt,
						"We should never change a payment hash after being initially set"
					);
					update_if_necessary!(*hash, hash_opt);
				},
				_ => {
					// We can omit updating the hash for BOLT11 payments as the payment hash
					// will always be known from the beginning.
				},
			}
		}
		if let Some(preimage_opt) = update.preimage {
			match self.kind {
				PaymentKind::Bolt11 { ref mut preimage, .. } => {
					update_if_necessary!(*preimage, preimage_opt)
				},
				PaymentKind::Bolt11Jit { ref mut preimage, .. } => {
					update_if_necessary!(*preimage, preimage_opt)
				},
				PaymentKind::Bolt12Offer { ref mut preimage, .. } => {
					update_if_necessary!(*preimage, preimage_opt)
				},
				PaymentKind::Bolt12Refund { ref mut preimage, .. } => {
					update_if_necessary!(*preimage, preimage_opt)
				},
				PaymentKind::Spontaneous { ref mut preimage, .. } => {
					update_if_necessary!(*preimage, preimage_opt)
				},
				_ => {},
			}
		}

		if let Some(secret_opt) = update.secret {
			match self.kind {
				PaymentKind::Bolt11 { ref mut secret, .. } => {
					update_if_necessary!(*secret, secret_opt)
				},
				PaymentKind::Bolt11Jit { ref mut secret, .. } => {
					update_if_necessary!(*secret, secret_opt)
				},
				PaymentKind::Bolt12Offer { ref mut secret, .. } => {
					update_if_necessary!(*secret, secret_opt)
				},
				PaymentKind::Bolt12Refund { ref mut secret, .. } => {
					update_if_necessary!(*secret, secret_opt)
				},
				_ => {},
			}
		}

		// Direction can change for onchain payments as wallets sync; never downgrade from
		// Outbound since a pure receive always has sent=0 and can never compute as Outbound.
		// A downgrade means a wallet the send spent from is not loaded, so its amount and fee are
		// wrong too: keep them.
		let downgrade = self.direction == PaymentDirection::Outbound
			&& update.direction == Some(PaymentDirection::Inbound);

		if let Some(amount_opt) = update.amount_msat.filter(|_| !downgrade) {
			update_if_necessary!(self.amount_msat, amount_opt);
		}

		if let Some(fee_paid_msat_opt) = update.fee_paid_msat.filter(|_| !downgrade) {
			update_if_necessary!(self.fee_paid_msat, fee_paid_msat_opt);
		}

		if let Some(skimmed_fee_msat) = update.counterparty_skimmed_fee_msat {
			match self.kind {
				PaymentKind::Bolt11Jit { ref mut counterparty_skimmed_fee_msat, .. } => {
					update_if_necessary!(*counterparty_skimmed_fee_msat, skimmed_fee_msat);
				},
				_ => debug_assert!(
					false,
					"We should only ever override counterparty_skimmed_fee_msat for JIT payments"
				),
			}
		}

		if let Some(status) = update.status {
			update_if_necessary!(self.status, status);
		}

		if let Some(confirmation_status) = update.confirmation_status {
			match self.kind {
				PaymentKind::Onchain { ref mut status, .. } => {
					update_if_necessary!(*status, confirmation_status);
				},
				_ => {},
			}
		}

		if let Some(direction) = update.direction.filter(|_| !downgrade) {
			update_if_necessary!(self.direction, direction);
		}

		if updated {
			self.latest_update_timestamp = SystemTime::now()
				.duration_since(UNIX_EPOCH)
				.unwrap_or(Duration::from_secs(0))
				.as_secs();
		}

		updated
	}

	fn to_update(&self) -> Self::Update {
		self.into()
	}
}

/// Why LDK didn't take a payment to send.
pub(crate) enum NotSent {
	/// It isn't one to keep, so the store goes back to what it had under its ID.
	Refused(Error),
	/// It counts as a payment that failed.
	Failed(Error),
}

/// Outbound Lightning payments, which LDK sends and tells the result of.
impl<L: Deref> DataStore<PaymentDetails, L>
where
	L::Target: LdkLogger,
{
	/// Stores the pending `payment` and only then has `send` hand it to LDK, so that a node that
	/// stops right after that still knows of it. A payment that is already pending or succeeded, and
	/// one that can't be stored, isn't sent.
	pub(crate) fn insert_and_send<F: FnOnce() -> Result<(), NotSent>>(
		&self, payment: PaymentDetails, send: F,
	) -> Result<PaymentId, Error> {
		let id = payment.id;
		let (is_inserted, earlier) =
			self.insert_unless(payment.clone(), |stored| stored.status != PaymentStatus::Failed)?;
		if !is_inserted {
			return Err(Error::DuplicatePayment);
		}

		// A result may be stored before `send` returns, also after a refusal if LDK already had the
		// payment. So nothing is written after a success, and only the entry from above is replaced.
		match send() {
			Ok(()) => Ok(id),
			Err(NotSent::Refused(e)) => {
				// The store logs a failed write, after which `reconcile_sent` puts the entry right.
				let _ = self.replace_unchanged(&payment, earlier);
				Err(e)
			},
			Err(NotSent::Failed(e)) => {
				let failed = PaymentDetails { status: PaymentStatus::Failed, ..payment.clone() };
				self.replace_unchanged(&payment, Some(failed))?;
				Err(e)
			},
		}
	}

	/// Stores the result that LDK tells of a payment and then has `tell` queue its event. One without
	/// an entry gets one if its ID is its payment hash, as that of a BOLT 11 or spontaneous payment is,
	/// which LDK doesn't tell apart. Nor does it tell which offer any other payment was for, so for
	/// that one [`DataStoreUpdateResult::NotFound`] is returned.
	///
	/// LDK may repeat a result after a restart, and one that is stored already isn't told again. So if
	/// telling fails, the entry goes back to what it was, and the repeated result is told then. Only a
	/// failure whose entry can't go back isn't repeated, as that would end a newer try of the payment.
	pub(crate) async fn record_result<F: Future<Output = Result<(), Error>>>(
		&self, result: &PaymentDetailsUpdate, amount_msat: Option<u64>, tell: F,
	) -> Result<DataStoreUpdateResult, Error> {
		let mut earlier = None;
		let (res, recorded) = self.update_or_create(
			result,
			// LDK may tell of a failure after a success, which then has to be ignored.
			|stored| {
				earlier = Some(stored.clone());
				result.status == Some(PaymentStatus::Failed)
					&& stored.status == PaymentStatus::Succeeded
			},
			|| {
				(result.hash == Some(Some(PaymentHash(result.id.0))))
					.then(|| sent_by_hash(result.id, amount_msat))
			},
		)?;
		if res == DataStoreUpdateResult::Unchanged {
			return Ok(res);
		}
		if let Err(e) = tell.await {
			// The store logs a failed write, after which the entry keeps the result.
			let is_put_back = recorded
				.map_or(Ok(true), |recorded| self.replace_unchanged(&recorded, earlier))
				.unwrap_or(false);
			if !is_put_back && result.status == Some(PaymentStatus::Failed) {
				return Ok(DataStoreUpdateResult::Unchanged);
			}
			return Err(e);
		}
		Ok(res)
	}

	/// The outbound payments without a result whose ID is their payment hash.
	pub(crate) fn pending_sent_by_hash(&self) -> Vec<PaymentId> {
		self.list_filter(|payment| {
			payment.direction == PaymentDirection::Outbound
				&& payment.status == PaymentStatus::Pending
				&& matches!(
					payment.kind,
					PaymentKind::Bolt11 { .. } | PaymentKind::Spontaneous { .. }
				)
		})
		.into_iter()
		.map(|payment| payment.id)
		.collect()
	}

	/// Puts the outbound payments right after a restart, when LDK and the store may each know of one
	/// that the other doesn't. `recent_payments` are those of a `ChannelManager` that was read from the
	/// store and handled no event since. Payments that turn out to have failed are given to
	/// `tell_failed` before their entry says so. If telling fails, the entry stays pending, so that
	/// the next restart repeats it.
	///
	/// LDK lists a payment, also one that only the monitor of a channel still knows of, until its
	/// `PaymentSent` was handled or it failed. The monitor doesn't drop a settled one before that
	/// either. As every payment is stored before LDK gets it, one that is pending here and not listed
	/// never went out, or failed. This doesn't hold for the `unproven` ones, which stay as they are.
	pub(crate) fn reconcile_sent<F: FnMut(PaymentId) -> Result<(), Error>>(
		&self, recent_payments: Vec<RecentPaymentDetails>, unproven: &[PaymentId],
		mut tell_failed: F,
	) {
		let mut listed = HashSet::new();
		for payment in recent_payments {
			let (id, hash, amount_msat) = match payment {
				RecentPaymentDetails::Pending { payment_id, payment_hash, total_msat } => {
					(payment_id, payment_hash, Some(total_msat))
				},
				RecentPaymentDetails::Abandoned { payment_id, payment_hash } => {
					(payment_id, payment_hash, None)
				},
				RecentPaymentDetails::Fulfilled { payment_id, .. }
				| RecentPaymentDetails::AwaitingInvoice { payment_id } => {
					listed.insert(payment_id);
					continue;
				},
			};
			listed.insert(id);
			// The ID of a probe isn't its payment hash.
			if id.0 == hash.0 {
				// A failed write is logged, and LDK's result creates the entry then.
				let _ = self.insert_unless(sent_by_hash(id, amount_msat), |_| true);
			}
		}

		for id in self.pending_sent_by_hash() {
			if listed.contains(&id) || unproven.contains(&id) || tell_failed(id).is_err() {
				continue;
			}
			let failed = PaymentDetailsUpdate {
				status: Some(PaymentStatus::Failed),
				..PaymentDetailsUpdate::new(id)
			};
			// A failed write is logged, and the next restart tells it again.
			let _ = self.update(&failed);
		}
	}
}

/// A pending payment of which no more is known than LDK tells.
fn sent_by_hash(id: PaymentId, amount_msat: Option<u64>) -> PaymentDetails {
	let kind = PaymentKind::Bolt11 {
		hash: PaymentHash(id.0),
		preimage: None,
		secret: None,
		description: None,
		bolt11: None,
	};
	PaymentDetails::new(
		id,
		kind,
		amount_msat,
		None,
		PaymentDirection::Outbound,
		PaymentStatus::Pending,
	)
}

/// Represents the direction of a payment.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PaymentDirection {
	/// The payment is inbound.
	Inbound,
	/// The payment is outbound.
	Outbound,
}

impl_writeable_tlv_based_enum!(PaymentDirection,
	(0, Inbound) => {},
	(1, Outbound) => {}
);

/// Represents the current status of a payment.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PaymentStatus {
	/// The payment is still pending.
	Pending,
	/// The payment succeeded.
	Succeeded,
	/// The payment failed.
	Failed,
}

impl_writeable_tlv_based_enum!(PaymentStatus,
	(0, Pending) => {},
	(2, Succeeded) => {},
	(4, Failed) => {}
);

/// Represents the kind of a payment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaymentKind {
	/// An on-chain payment.
	///
	/// Payments of this kind will be considered pending until the respective transaction has
	/// reached [`ANTI_REORG_DELAY`] confirmations on-chain.
	///
	/// [`ANTI_REORG_DELAY`]: lightning::chain::channelmonitor::ANTI_REORG_DELAY
	Onchain {
		/// The transaction identifier of this payment.
		txid: Txid,
		/// The confirmation status of this payment.
		status: ConfirmationStatus,
	},
	/// A [BOLT 11] payment.
	///
	/// [BOLT 11]: https://github.com/lightning/bolts/blob/master/11-payment-encoding.md
	Bolt11 {
		/// The payment hash, i.e., the hash of the `preimage`.
		hash: PaymentHash,
		/// The pre-image used by the payment.
		preimage: Option<PaymentPreimage>,
		/// The secret used by the payment.
		secret: Option<PaymentSecret>,
		/// The description from the BOLT 11 invoice.
		description: Option<String>,
		/// The BOLT 11 invoice string.
		bolt11: Option<String>,
	},
	/// A [BOLT 11] payment intended to open an [bLIP-52 / LSPS 2] just-in-time channel.
	///
	/// [BOLT 11]: https://github.com/lightning/bolts/blob/master/11-payment-encoding.md
	/// [bLIP-52 / LSPS2]: https://github.com/lightning/blips/blob/master/blip-0052.md
	Bolt11Jit {
		/// The payment hash, i.e., the hash of the `preimage`.
		hash: PaymentHash,
		/// The pre-image used by the payment.
		preimage: Option<PaymentPreimage>,
		/// The secret used by the payment.
		secret: Option<PaymentSecret>,
		/// The value, in thousands of a satoshi, that was deducted from this payment as an extra
		/// fee taken by our channel counterparty.
		///
		/// Will only be `Some` once we received the payment. Will always be `None` for LDK Node
		/// v0.4 and prior.
		counterparty_skimmed_fee_msat: Option<u64>,
		/// Limits applying to how much fee we allow an LSP to deduct from the payment amount.
		///
		/// Allowing them to deduct this fee from the first inbound payment will pay for the LSP's
		/// channel opening fees.
		///
		/// See [`LdkChannelConfig::accept_underpaying_htlcs`] for more information.
		///
		/// [`LdkChannelConfig::accept_underpaying_htlcs`]: lightning::util::config::ChannelConfig::accept_underpaying_htlcs
		lsp_fee_limits: LSPFeeLimits,
		/// The description from the BOLT 11 invoice.
		description: Option<String>,
		/// The BOLT 11 invoice string.
		bolt11: Option<String>,
	},
	/// A [BOLT 12] 'offer' payment, i.e., a payment for an [`Offer`].
	///
	/// [BOLT 12]: https://github.com/lightning/bolts/blob/master/12-offer-encoding.md
	/// [`Offer`]: crate::lightning::offers::offer::Offer
	Bolt12Offer {
		/// The payment hash, i.e., the hash of the `preimage`.
		hash: Option<PaymentHash>,
		/// The pre-image used by the payment.
		preimage: Option<PaymentPreimage>,
		/// The secret used by the payment.
		secret: Option<PaymentSecret>,
		/// The ID of the offer this payment is for.
		offer_id: OfferId,
		/// The payer note for the payment.
		///
		/// Truncated to [`PAYER_NOTE_LIMIT`] characters.
		///
		/// This will always be `None` for payments serialized with version `v0.3.0`.
		///
		/// [`PAYER_NOTE_LIMIT`]: lightning::offers::invoice_request::PAYER_NOTE_LIMIT
		payer_note: Option<UntrustedString>,
		/// The quantity of an item requested in the offer.
		///
		/// This will always be `None` for payments serialized with version `v0.3.0`.
		quantity: Option<u64>,
	},
	/// A [BOLT 12] 'refund' payment, i.e., a payment for a [`Refund`].
	///
	/// [BOLT 12]: https://github.com/lightning/bolts/blob/master/12-offer-encoding.md
	/// [`Refund`]: lightning::offers::refund::Refund
	Bolt12Refund {
		/// The payment hash, i.e., the hash of the `preimage`.
		hash: Option<PaymentHash>,
		/// The pre-image used by the payment.
		preimage: Option<PaymentPreimage>,
		/// The secret used by the payment.
		secret: Option<PaymentSecret>,
		/// The payer note for the refund payment.
		///
		/// This will always be `None` for payments serialized with version `v0.3.0`.
		payer_note: Option<UntrustedString>,
		/// The quantity of an item that the refund is for.
		///
		/// This will always be `None` for payments serialized with version `v0.3.0`.
		quantity: Option<u64>,
	},
	/// A spontaneous ("keysend") payment.
	Spontaneous {
		/// The payment hash, i.e., the hash of the `preimage`.
		hash: PaymentHash,
		/// The pre-image used by the payment.
		preimage: Option<PaymentPreimage>,
	},
}

impl_writeable_tlv_based_enum!(PaymentKind,
	(0, Onchain) => {
		(0, txid, required),
		(2, status, required),
	},
	(2, Bolt11) => {
		(0, hash, required),
		(2, preimage, option),
		(4, secret, option),
		(6, description, option),
		(8, bolt11, option),
	},
	(4, Bolt11Jit) => {
		(0, hash, required),
		(1, counterparty_skimmed_fee_msat, option),
		(2, preimage, option),
		(4, secret, option),
		(6, lsp_fee_limits, required),
		(8, description, option),
		(10, bolt11, option),
	},
	(6, Bolt12Offer) => {
		(0, hash, option),
		(1, payer_note, option),
		(2, preimage, option),
		(3, quantity, option),
		(4, secret, option),
		(6, offer_id, required),
	},
	(8, Spontaneous) => {
		(0, hash, required),
		(2, preimage, option),
	},
	(10, Bolt12Refund) => {
		(0, hash, option),
		(1, payer_note, option),
		(2, preimage, option),
		(3, quantity, option),
		(4, secret, option),
	}
);

/// Represents the confirmation status of a transaction.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConfirmationStatus {
	/// The transaction is confirmed in the best chain.
	Confirmed {
		/// The hash of the block in which the transaction was confirmed.
		block_hash: BlockHash,
		/// The height under which the block was confirmed.
		height: u32,
		/// The timestamp, in seconds since start of the UNIX epoch, when this entry was last updated.
		timestamp: u64,
	},
	/// The transaction is unconfirmed.
	Unconfirmed,
}

impl_writeable_tlv_based_enum!(ConfirmationStatus,
	(0, Confirmed) => {
		(0, block_hash, required),
		(2, height, required),
		(4, timestamp, required),
	},
	(2, Unconfirmed) => {},
);

/// Limits applying to how much fee we allow an LSP to deduct from the payment amount.
///
/// See [`LdkChannelConfig::accept_underpaying_htlcs`] for more information.
///
/// [`LdkChannelConfig::accept_underpaying_htlcs`]: lightning::util::config::ChannelConfig::accept_underpaying_htlcs
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LSPFeeLimits {
	/// The maximal total amount we allow any configured LSP withhold from us when forwarding the
	/// payment.
	pub max_total_opening_fee_msat: Option<u64>,
	/// The maximal proportional fee, in parts-per-million millisatoshi, we allow any configured
	/// LSP withhold from us when forwarding the payment.
	pub max_proportional_opening_fee_ppm_msat: Option<u64>,
}

impl_writeable_tlv_based!(LSPFeeLimits, {
	(0, max_total_opening_fee_msat, option),
	(2, max_proportional_opening_fee_ppm_msat, option),
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaymentDetailsUpdate {
	pub id: PaymentId,
	pub hash: Option<Option<PaymentHash>>,
	pub preimage: Option<Option<PaymentPreimage>>,
	pub secret: Option<Option<PaymentSecret>>,
	pub amount_msat: Option<Option<u64>>,
	pub fee_paid_msat: Option<Option<u64>>,
	pub counterparty_skimmed_fee_msat: Option<Option<u64>>,
	pub direction: Option<PaymentDirection>,
	pub status: Option<PaymentStatus>,
	pub confirmation_status: Option<ConfirmationStatus>,
}

impl PaymentDetailsUpdate {
	pub fn new(id: PaymentId) -> Self {
		Self {
			id,
			hash: None,
			preimage: None,
			secret: None,
			amount_msat: None,
			fee_paid_msat: None,
			counterparty_skimmed_fee_msat: None,
			direction: None,
			status: None,
			confirmation_status: None,
		}
	}
}

impl From<&PaymentDetails> for PaymentDetailsUpdate {
	fn from(value: &PaymentDetails) -> Self {
		let (hash, preimage, secret) = match value.kind {
			PaymentKind::Bolt11 { hash, preimage, secret, .. } => (Some(hash), preimage, secret),
			PaymentKind::Bolt11Jit { hash, preimage, secret, .. } => (Some(hash), preimage, secret),
			PaymentKind::Bolt12Offer { hash, preimage, secret, .. } => (hash, preimage, secret),
			PaymentKind::Bolt12Refund { hash, preimage, secret, .. } => (hash, preimage, secret),
			PaymentKind::Spontaneous { hash, preimage, .. } => (Some(hash), preimage, None),
			_ => (None, None, None),
		};

		let confirmation_status = match value.kind {
			PaymentKind::Onchain { status, .. } => Some(status),
			_ => None,
		};

		let counterparty_skimmed_fee_msat = match value.kind {
			PaymentKind::Bolt11Jit { counterparty_skimmed_fee_msat, .. } => {
				Some(counterparty_skimmed_fee_msat)
			},
			_ => None,
		};

		Self {
			id: value.id,
			hash: Some(hash),
			preimage: Some(preimage),
			secret: Some(secret),
			amount_msat: Some(value.amount_msat),
			fee_paid_msat: Some(value.fee_paid_msat),
			counterparty_skimmed_fee_msat,
			direction: Some(value.direction),
			status: Some(value.status),
			confirmation_status,
		}
	}
}

impl StorableObjectUpdate<PaymentDetails> for PaymentDetailsUpdate {
	fn id(&self) -> <PaymentDetails as StorableObject>::Id {
		self.id
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use bitcoin::hashes::Hash;
	use bitcoin::io::Cursor;
	use lightning::util::ser::Readable;
	use lightning::util::test_utils::{TestLogger, TestStore};

	use super::*;
	use crate::io::test_utils::InMemoryStore;
	use crate::types::DynStore;

	type TestPaymentStore = DataStore<PaymentDetails, Arc<TestLogger>>;

	fn payment_store(payments: Vec<PaymentDetails>, kv_store: Arc<DynStore>) -> TestPaymentStore {
		DataStore::new(
			payments,
			"payments_test_primary".to_string(),
			"payments_test_secondary".to_string(),
			kv_store,
			Arc::new(TestLogger::new()),
		)
	}

	fn sent_payment(id: u8, status: PaymentStatus) -> PaymentDetails {
		let payment = sent_by_hash(PaymentId([id; 32]), Some(1_000));
		PaymentDetails { status, fee_paid_msat: Some(u64::from(id)), ..payment }
	}

	fn status(store: &TestPaymentStore, id: u8) -> Option<PaymentStatus> {
		store.get(&PaymentId([id; 32])).map(|payment| payment.status)
	}

	fn block_on<F: Future>(future: F) -> F::Output {
		tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(future)
	}

	// Also returns whether the result was told, which ends as `telling` says.
	fn record_and_tell(
		store: &TestPaymentStore, result: &PaymentDetailsUpdate, amount_msat: Option<u64>,
		telling: Result<(), Error>,
	) -> (Result<DataStoreUpdateResult, Error>, bool) {
		let mut is_told = false;
		let tell = async {
			is_told = true;
			telling
		};
		let res = block_on(store.record_result(result, amount_msat, tell));
		(res, is_told)
	}

	fn record_result(
		store: &TestPaymentStore, result: &PaymentDetailsUpdate, amount_msat: Option<u64>,
	) -> Result<DataStoreUpdateResult, Error> {
		record_and_tell(store, result, amount_msat, Ok(())).0
	}

	#[test]
	fn payment_is_stored_as_pending_before_it_is_sent() {
		let store = payment_store(Vec::new(), Arc::new(InMemoryStore::new()));
		let payment = sent_payment(1, PaymentStatus::Pending);

		let res = store.insert_and_send(payment.clone(), || {
			assert_eq!(Some(payment.clone()), store.get(&payment.id));
			Ok(())
		});
		assert_eq!(Ok(payment.id), res);
		assert_eq!(Some(PaymentStatus::Pending), status(&store, 1));

		// A result that came before the call returned stays.
		let res = store.insert_and_send(sent_payment(2, PaymentStatus::Pending), || {
			store.insert(sent_payment(2, PaymentStatus::Succeeded)).unwrap();
			Ok(())
		});
		assert_eq!(Ok(PaymentId([2; 32])), res);
		assert_eq!(Some(PaymentStatus::Succeeded), status(&store, 2));
	}

	#[test]
	fn payment_that_cannot_be_stored_or_is_a_duplicate_is_not_sent() {
		let store = payment_store(Vec::new(), Arc::new(TestStore::new(true)));
		let res = store.insert_and_send(sent_payment(1, PaymentStatus::Pending), || {
			panic!("Sent although it isn't stored")
		});
		assert_eq!(Err(Error::PersistenceFailed), res);
		assert_eq!(None, status(&store, 1));

		for stored in [PaymentStatus::Pending, PaymentStatus::Succeeded] {
			let store =
				payment_store(vec![sent_payment(1, stored)], Arc::new(InMemoryStore::new()));
			let res = store
				.insert_and_send(sent_payment(1, PaymentStatus::Pending), || panic!("Sent twice"));
			assert_eq!(Err(Error::DuplicatePayment), res);
			assert_eq!(Some(stored), status(&store, 1));
		}
	}

	#[test]
	fn payment_that_was_not_sent_counts_as_failed_or_leaves_what_was_stored() {
		let earlier =
			PaymentDetails { fee_paid_msat: Some(42), ..sent_payment(1, PaymentStatus::Failed) };
		for stored in [None, Some(earlier)] {
			let store =
				payment_store(stored.clone().into_iter().collect(), Arc::new(InMemoryStore::new()));
			let id = PaymentId([1; 32]);

			let res = store.insert_and_send(sent_payment(1, PaymentStatus::Pending), || {
				Err(NotSent::Refused(Error::DuplicatePayment))
			});
			assert_eq!(Err(Error::DuplicatePayment), res);
			assert_eq!(stored, store.get(&id));

			let res = store.insert_and_send(sent_payment(1, PaymentStatus::Pending), || {
				Err(NotSent::Failed(Error::PaymentSendingFailed))
			});
			assert_eq!(Err(Error::PaymentSendingFailed), res);
			assert_eq!(Some(PaymentStatus::Failed), status(&store, 1));

			// It can be sent again.
			let res = store.insert_and_send(sent_payment(1, PaymentStatus::Pending), || Ok(()));
			assert_eq!(Ok(id), res);
			assert_eq!(Some(PaymentStatus::Pending), status(&store, 1));
		}
	}

	#[test]
	fn result_that_comes_before_the_refusal_of_a_payment_stays() {
		let earlier = sent_payment(1, PaymentStatus::Failed);
		for stored in [None, Some(earlier)] {
			for not_sent in [
				NotSent::Refused(Error::DuplicatePayment),
				NotSent::Failed(Error::PaymentSendingFailed),
			] {
				let store = payment_store(
					stored.clone().into_iter().collect(),
					Arc::new(InMemoryStore::new()),
				);
				let id = PaymentId([1; 32]);
				let paid = result(id, PaymentHash(id.0), PaymentStatus::Succeeded);

				let res = store.insert_and_send(sent_payment(1, PaymentStatus::Pending), || {
					record_result(&store, &paid, Some(1_000)).unwrap();
					Err(not_sent)
				});

				assert!(res.is_err());
				let payment = store.get(&id).unwrap();
				assert_eq!(PaymentStatus::Succeeded, payment.status);
				assert!(matches!(payment.kind, PaymentKind::Bolt11 { preimage: Some(_), .. }));
			}
		}
	}

	fn result(id: PaymentId, hash: PaymentHash, status: PaymentStatus) -> PaymentDetailsUpdate {
		let preimage =
			(status == PaymentStatus::Succeeded).then_some(Some(PaymentPreimage([7; 32])));
		PaymentDetailsUpdate {
			hash: Some(Some(hash)),
			preimage,
			fee_paid_msat: Some(Some(3)),
			status: Some(status),
			..PaymentDetailsUpdate::new(id)
		}
	}

	#[test]
	fn result_of_a_payment_without_an_entry_creates_one() {
		for ended in [PaymentStatus::Succeeded, PaymentStatus::Failed] {
			let store = payment_store(Vec::new(), Arc::new(InMemoryStore::new()));
			let id = PaymentId([1; 32]);
			let result = result(id, PaymentHash(id.0), ended);

			let res = record_result(&store, &result, Some(5_000));
			assert_eq!(Ok(DataStoreUpdateResult::Updated), res);
			let payment = store.get(&id).unwrap();
			assert_eq!(ended, payment.status);
			assert_eq!(PaymentDirection::Outbound, payment.direction);
			assert_eq!((Some(5_000), Some(3)), (payment.amount_msat, payment.fee_paid_msat));
			let expected_preimage = result.preimage.flatten();
			assert!(matches!(
				payment.kind,
				PaymentKind::Bolt11 { hash, preimage, .. }
					if hash.0 == id.0 && preimage == expected_preimage
			));

			// LDK may tell it again.
			let res = record_result(&store, &result, Some(5_000));
			assert_eq!(Ok(DataStoreUpdateResult::Unchanged), res);
		}
	}

	#[test]
	fn repeated_result_is_told_only_if_that_failed_before() {
		for stored in [None, Some(sent_payment(1, PaymentStatus::Pending))] {
			for ended in [PaymentStatus::Succeeded, PaymentStatus::Failed] {
				let store = payment_store(
					stored.clone().into_iter().collect(),
					Arc::new(InMemoryStore::new()),
				);
				let id = PaymentId([1; 32]);
				let result = result(id, PaymentHash(id.0), ended);

				let failing = Err(Error::PersistenceFailed);
				let res = record_and_tell(&store, &result, Some(1_000), failing);
				assert_eq!((Err(Error::PersistenceFailed), true), res);
				assert_eq!(stored, store.get(&id));

				let res = record_and_tell(&store, &result, Some(1_000), Ok(()));
				assert_eq!((Ok(DataStoreUpdateResult::Updated), true), res);
				let res = record_and_tell(&store, &result, Some(1_000), Ok(()));
				assert_eq!((Ok(DataStoreUpdateResult::Unchanged), false), res);
				assert_eq!(Some(ended), status(&store, 1));
			}
		}
	}

	#[test]
	fn failure_that_could_not_be_told_is_not_repeated_onto_a_newer_try() {
		let id = PaymentId([1; 32]);
		let newer =
			PaymentDetails { fee_paid_msat: Some(42), ..sent_payment(1, PaymentStatus::Pending) };
		for (ended, expected) in [
			(PaymentStatus::Failed, Ok(DataStoreUpdateResult::Unchanged)),
			(PaymentStatus::Succeeded, Err(Error::PersistenceFailed)),
		] {
			let store = payment_store(
				vec![sent_payment(1, PaymentStatus::Pending)],
				Arc::new(InMemoryStore::new()),
			);
			let tell = async {
				store.insert(newer.clone()).unwrap();
				Err(Error::PersistenceFailed)
			};
			let result = result(id, PaymentHash(id.0), ended);
			assert_eq!(expected, block_on(store.record_result(&result, None, tell)));
			assert_eq!(Some(newer.clone()), store.get(&id));
		}
	}

	#[test]
	fn failure_does_not_override_a_success_and_an_unknown_offer_payment_gets_no_entry() {
		let id = PaymentId([1; 32]);
		let store = payment_store(
			vec![sent_payment(1, PaymentStatus::Succeeded)],
			Arc::new(InMemoryStore::new()),
		);
		let failed = result(id, PaymentHash(id.0), PaymentStatus::Failed);
		assert_eq!(Ok(DataStoreUpdateResult::Unchanged), record_result(&store, &failed, None));
		assert_eq!(Some(PaymentStatus::Succeeded), status(&store, 1));

		let store = payment_store(Vec::new(), Arc::new(InMemoryStore::new()));
		let paid = result(id, PaymentHash([9; 32]), PaymentStatus::Succeeded);
		let res = record_and_tell(&store, &paid, Some(5_000), Ok(()));
		assert_eq!((Ok(DataStoreUpdateResult::NotFound), true), res);
		assert_eq!(None, store.get(&id));
	}

	#[test]
	fn payments_known_to_ldk_only_are_stored_after_a_restart() {
		let known = sent_payment(1, PaymentStatus::Failed);
		let store = payment_store(vec![known.clone()], Arc::new(InMemoryStore::new()));
		let pending = |id: u8, hash: u8| RecentPaymentDetails::Pending {
			payment_id: PaymentId([id; 32]),
			payment_hash: PaymentHash([hash; 32]),
			total_msat: 5_000,
		};
		let recent_payments = vec![
			pending(1, 1),
			pending(2, 2),
			// A probe
			pending(3, 33),
			RecentPaymentDetails::Abandoned {
				payment_id: PaymentId([4; 32]),
				payment_hash: PaymentHash([4; 32]),
			},
			RecentPaymentDetails::Fulfilled {
				payment_id: PaymentId([5; 32]),
				payment_hash: Some(PaymentHash([5; 32])),
			},
			RecentPaymentDetails::AwaitingInvoice { payment_id: PaymentId([6; 32]) },
		];

		store.reconcile_sent(recent_payments, &[], |id| panic!("Payment {} failed", id));

		assert_eq!(Some(known), store.get(&PaymentId([1; 32])));
		let added = store.get(&PaymentId([2; 32])).unwrap();
		assert_eq!((PaymentStatus::Pending, Some(5_000)), (added.status, added.amount_msat));
		assert_eq!(Some(PaymentStatus::Pending), status(&store, 4));
		for id in [3, 5, 6] {
			assert_eq!(None, status(&store, id));
		}
	}

	#[test]
	fn pending_payment_unknown_to_ldk_failed_unless_it_may_have_missed_its_result() {
		let received = PaymentDetails {
			direction: PaymentDirection::Inbound,
			..sent_payment(3, PaymentStatus::Pending)
		};
		let offer = PaymentDetails {
			kind: PaymentKind::Bolt12Refund {
				hash: None,
				preimage: None,
				secret: None,
				payer_note: None,
				quantity: None,
			},
			..sent_payment(4, PaymentStatus::Pending)
		};
		let store = payment_store(
			vec![
				sent_payment(1, PaymentStatus::Pending),
				sent_payment(2, PaymentStatus::Pending),
				received,
				offer,
				sent_payment(5, PaymentStatus::Pending),
				sent_payment(6, PaymentStatus::Pending),
				sent_payment(7, PaymentStatus::Succeeded),
			],
			Arc::new(InMemoryStore::new()),
		);
		let recent_payments = vec![
			RecentPaymentDetails::Pending {
				payment_id: PaymentId([5; 32]),
				payment_hash: PaymentHash([5; 32]),
				total_msat: 1_000,
			},
			// Its success is still to be handled.
			RecentPaymentDetails::Fulfilled {
				payment_id: PaymentId([6; 32]),
				payment_hash: Some(PaymentHash([6; 32])),
			},
		];

		let mut failed = Vec::new();
		store.reconcile_sent(recent_payments, &[PaymentId([2; 32])], |id| {
			failed.push(id);
			Ok(())
		});

		assert_eq!(vec![PaymentId([1; 32])], failed);
		assert_eq!(Some(PaymentStatus::Failed), status(&store, 1));
		for id in 2..=6 {
			assert_eq!(Some(PaymentStatus::Pending), status(&store, id), "Payment {}", id);
		}
		assert_eq!(Some(PaymentStatus::Succeeded), status(&store, 7));
	}

	#[test]
	fn payment_counts_as_failed_only_once_that_was_told() {
		let store = payment_store(
			vec![sent_payment(1, PaymentStatus::Pending)],
			Arc::new(InMemoryStore::new()),
		);
		let mut told = 0;
		for (telling, expected) in [
			(Err(Error::PersistenceFailed), PaymentStatus::Pending),
			(Ok(()), PaymentStatus::Failed),
			(Ok(()), PaymentStatus::Failed),
		] {
			store.reconcile_sent(Vec::new(), &[], |_| {
				assert_eq!(Some(PaymentStatus::Pending), status(&store, 1));
				told += 1;
				telling
			});
			assert_eq!(Some(expected), status(&store, 1));
		}
		assert_eq!(2, told);
	}

	/// We refactored `PaymentDetails` to hold a payment id and moved some required fields into
	/// `PaymentKind`. Here, we keep the old layout available in order test de/ser compatibility.
	#[derive(Clone, Debug, PartialEq, Eq)]
	struct OldPaymentDetails {
		pub hash: PaymentHash,
		pub preimage: Option<PaymentPreimage>,
		pub secret: Option<PaymentSecret>,
		pub amount_msat: Option<u64>,
		pub direction: PaymentDirection,
		pub status: PaymentStatus,
		pub lsp_fee_limits: Option<LSPFeeLimits>,
	}

	impl_writeable_tlv_based!(OldPaymentDetails, {
		(0, hash, required),
		(1, lsp_fee_limits, option),
		(2, preimage, required),
		(4, secret, required),
		(6, amount_msat, required),
		(8, direction, required),
		(10, status, required)
	});

	#[test]
	fn old_payment_details_deser_compat() {
		// We refactored `PaymentDetails` to hold a payment id and moved some required fields into
		// `PaymentKind`. Here, we test compatibility with the old layout.
		let hash = PaymentHash([42u8; 32]);
		let preimage = Some(PaymentPreimage([43u8; 32]));
		let secret = Some(PaymentSecret([44u8; 32]));
		let amount_msat = Some(45_000_000);

		// Test `Bolt11` de/ser
		{
			let old_bolt11_payment = OldPaymentDetails {
				hash,
				preimage,
				secret,
				amount_msat,
				direction: PaymentDirection::Inbound,
				status: PaymentStatus::Pending,
				lsp_fee_limits: None,
			};

			let old_bolt11_encoded = old_bolt11_payment.encode();
			assert_eq!(
				old_bolt11_payment,
				OldPaymentDetails::read(&mut Cursor::new(old_bolt11_encoded.clone())).unwrap()
			);

			let bolt11_decoded =
				PaymentDetails::read(&mut Cursor::new(old_bolt11_encoded)).unwrap();
			let bolt11_reencoded = bolt11_decoded.encode();
			assert_eq!(
				bolt11_decoded,
				PaymentDetails::read(&mut Cursor::new(bolt11_reencoded)).unwrap()
			);

			match bolt11_decoded.kind {
				PaymentKind::Bolt11 {
					hash: h,
					preimage: p,
					secret: s,
					description: _,
					bolt11: _,
				} => {
					assert_eq!(hash, h);
					assert_eq!(preimage, p);
					assert_eq!(secret, s);
				},
				_ => {
					panic!("Unexpected kind!");
				},
			}
		}

		// Test `Bolt11Jit` de/ser
		{
			let lsp_fee_limits = Some(LSPFeeLimits {
				max_total_opening_fee_msat: Some(46_000),
				max_proportional_opening_fee_ppm_msat: Some(47_000),
			});

			let old_bolt11_jit_payment = OldPaymentDetails {
				hash,
				preimage,
				secret,
				amount_msat,
				direction: PaymentDirection::Inbound,
				status: PaymentStatus::Pending,
				lsp_fee_limits,
			};

			let old_bolt11_jit_encoded = old_bolt11_jit_payment.encode();
			assert_eq!(
				old_bolt11_jit_payment,
				OldPaymentDetails::read(&mut Cursor::new(old_bolt11_jit_encoded.clone())).unwrap()
			);

			let bolt11_jit_decoded =
				PaymentDetails::read(&mut Cursor::new(old_bolt11_jit_encoded)).unwrap();
			let bolt11_jit_reencoded = bolt11_jit_decoded.encode();
			assert_eq!(
				bolt11_jit_decoded,
				PaymentDetails::read(&mut Cursor::new(bolt11_jit_reencoded)).unwrap()
			);

			match bolt11_jit_decoded.kind {
				PaymentKind::Bolt11Jit {
					hash: h,
					preimage: p,
					secret: s,
					counterparty_skimmed_fee_msat: c,
					lsp_fee_limits: l,
					description: _,
					bolt11: _,
				} => {
					assert_eq!(hash, h);
					assert_eq!(preimage, p);
					assert_eq!(secret, s);
					assert_eq!(None, c);
					assert_eq!(lsp_fee_limits, Some(l));
				},
				_ => {
					panic!("Unexpected kind!");
				},
			}
		}

		// Test `Spontaneous` de/ser
		{
			let old_spontaneous_payment = OldPaymentDetails {
				hash,
				preimage,
				secret: None,
				amount_msat,
				direction: PaymentDirection::Inbound,
				status: PaymentStatus::Pending,
				lsp_fee_limits: None,
			};

			let old_spontaneous_encoded = old_spontaneous_payment.encode();
			assert_eq!(
				old_spontaneous_payment,
				OldPaymentDetails::read(&mut Cursor::new(old_spontaneous_encoded.clone())).unwrap()
			);

			let spontaneous_decoded =
				PaymentDetails::read(&mut Cursor::new(old_spontaneous_encoded)).unwrap();
			let spontaneous_reencoded = spontaneous_decoded.encode();
			assert_eq!(
				spontaneous_decoded,
				PaymentDetails::read(&mut Cursor::new(spontaneous_reencoded)).unwrap()
			);

			match spontaneous_decoded.kind {
				PaymentKind::Spontaneous { hash: h, preimage: p } => {
					assert_eq!(hash, h);
					assert_eq!(preimage, p);
				},
				_ => {
					panic!("Unexpected kind!");
				},
			}
		}
	}

	#[test]
	fn onchain_direction_never_downgrades_from_outbound() {
		// A change-only wallet syncing before an input-holding wallet can temporarily
		// make received > partial-sent, producing a spurious Inbound update. The guard
		// must reject it and leave direction as Outbound throughout.
		let txid = Txid::from_slice(&[1u8; 32]).unwrap();
		let id = PaymentId(txid.to_byte_array());
		let kind = PaymentKind::Onchain { txid, status: ConfirmationStatus::Unconfirmed };

		// Primary wallet has inputs, so initial direction is Outbound.
		let mut payment = PaymentDetails::new(
			id,
			kind.clone(),
			Some(5_000 * 1000),
			Some(100 * 1000),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		assert_eq!(payment.direction, PaymentDirection::Outbound);

		// Change-only secondary syncs: partial view would produce Inbound; guard blocks it.
		let mut update = PaymentDetailsUpdate::new(id);
		update.direction = Some(PaymentDirection::Inbound);
		update.amount_msat = Some(Some(8_000 * 1000));
		payment.update(&update);
		assert_eq!(payment.direction, PaymentDirection::Outbound);

		// Input secondary syncs: full picture, Outbound is confirmed.
		let mut update = PaymentDetailsUpdate::new(id);
		update.direction = Some(PaymentDirection::Outbound);
		update.amount_msat = Some(Some(1_000 * 1000));
		payment.update(&update);
		assert_eq!(payment.direction, PaymentDirection::Outbound);
	}

	#[test]
	fn onchain_direction_corrects_inbound_to_outbound() {
		// Primary wallet sees only the change output initially (Inbound); once a
		// secondary wallet syncs and reveals the spent inputs, direction must update.
		let txid = Txid::from_slice(&[2u8; 32]).unwrap();
		let id = PaymentId(txid.to_byte_array());
		let kind = PaymentKind::Onchain { txid, status: ConfirmationStatus::Unconfirmed };

		let mut payment = PaymentDetails::new(
			id,
			kind.clone(),
			Some(9_000 * 1000),
			Some(0),
			PaymentDirection::Inbound,
			PaymentStatus::Pending,
		);
		assert_eq!(payment.direction, PaymentDirection::Inbound);

		// Secondary wallet syncs with full view; direction must be corrected.
		let mut update = PaymentDetailsUpdate::new(id);
		update.direction = Some(PaymentDirection::Outbound);
		update.amount_msat = Some(Some(1_000 * 1000));
		payment.update(&update);
		assert_eq!(payment.direction, PaymentDirection::Outbound);
	}

	#[test]
	fn suppressed_outbound_downgrade_keeps_amount_and_fee() {
		let txid = Txid::from_slice(&[3u8; 32]).unwrap();
		let id = PaymentId(txid.to_byte_array());
		let kind = PaymentKind::Onchain { txid, status: ConfirmationStatus::Unconfirmed };
		let mut stored = PaymentDetails::new(
			id,
			kind.clone(),
			Some(10_000 * 1000),
			Some(1_000 * 1000),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		// What a resync builds while the wallet the send spent from is unloaded: the primary's change.
		let recomputed = PaymentDetails::new(
			id,
			kind,
			Some(89_000 * 1000),
			Some(0),
			PaymentDirection::Inbound,
			PaymentStatus::Pending,
		);
		assert!(!stored.update(&recomputed.to_update()));
		assert_eq!(stored.direction, PaymentDirection::Outbound);
		assert_eq!(stored.amount_msat, Some(10_000 * 1000));
		assert_eq!(stored.fee_paid_msat, Some(1_000 * 1000));
	}
}
