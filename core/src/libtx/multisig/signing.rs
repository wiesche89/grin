// Copyright 2026 The Grin Developers
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Shared signature contributions

use crate::core::KernelFeatures;
use crate::libtx::aggsig::{calculate_partial_sig, create_secnonce, verify_partial_sig};
use crate::libtx::error::Error;
use rand::RngCore;
use sha2::{Digest, Sha256};
use util::secp::key::{PublicKey, SecretKey};
use util::secp::pedersen::Commitment;
use util::secp::{Message, Secp256k1, Signature};
use zeroize::Zeroize;

/// One-use kernel signing state
/// Check who owns each key before aggregating nonces
pub struct KernelContribution {
	scope: [u8; 32],
	round: [u8; 32],
	message: Option<Message>,
	key: SecretKey,
	nonce: SecretKey,
	point: PublicKey,
	consumed: bool,
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Kind {
	Kernel,
	Statement,
}

/// Signing state without secret keys or nonces
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContributionCheckpoint {
	version: u8,
	kind: Kind,
	scope: [u8; 32],
	round: [u8; 32],
	message: Option<[u8; 32]>,
	point: PublicKey,
	consumed: bool,
}

impl KernelContribution {
	/// Save public state
	pub fn checkpoint(&self) -> ContributionCheckpoint {
		ContributionCheckpoint {
			version: 1,
			kind: Kind::Kernel,
			scope: self.scope,
			round: self.round,
			message: self.message.map(|message| {
				let mut bytes = [0; 32];
				bytes.copy_from_slice(message.as_ref());
				bytes
			}),
			point: self.point,
			consumed: self.consumed,
		}
	}
	/// Restore a spent contribution
	pub fn from_checkpoint(state: ContributionCheckpoint) -> Result<Self, Error> {
		Self::restore(state, Kind::Kernel)
	}
	fn restore(state: ContributionCheckpoint, kind: Kind) -> Result<Self, Error> {
		if state.version != 1
			|| state.kind != kind
			|| !state.consumed
			|| state.round == [0; 32]
			|| !state.point.is_valid()
		{
			return Err(Error::Signature("Invalid spent contribution".into()));
		}
		Ok(Self {
			scope: state.scope,
			round: state.round,
			message: state
				.message
				.map(|bytes| Message::from_slice(&bytes))
				.transpose()?,
			key: SecretKey([0; 32]),
			nonce: SecretKey([0; 32]),
			point: state.point,
			consumed: state.consumed,
		})
	}
	/// Allocate a kernel nonce
	pub fn new(
		secp: &Secp256k1,
		scope: [u8; 32],
		features: KernelFeatures,
		key: SecretKey,
	) -> Result<Self, Error> {
		Self::allocate(secp, scope, Some(features.kernel_sig_msg()?), key)
	}
	/// Allocate a nonce before the kernel features are known
	/// Save approval of the final transaction before signing
	pub fn new_deferred(secp: &Secp256k1, scope: [u8; 32], key: SecretKey) -> Result<Self, Error> {
		Self::allocate(secp, scope, None, key)
	}
	fn allocate(
		secp: &Secp256k1,
		scope: [u8; 32],
		message: Option<Message>,
		key: SecretKey,
	) -> Result<Self, Error> {
		SecretKey::from_slice(secp, &key.0)?;
		let nonce = create_secnonce(secp)?;
		let point = PublicKey::from_secret_key(secp, &nonce)?;
		let mut round = [0; 32];
		rand::thread_rng().fill_bytes(&mut round);
		Ok(Self {
			scope,
			round,
			message,
			key,
			nonce,
			point,
			consumed: false,
		})
	}
	/// Round ID
	pub fn round_id(&self) -> [u8; 32] {
		self.round
	}
	/// Reveal after collecting all nonce commitments
	pub fn public_nonce(&self) -> PublicKey {
		self.point
	}
	/// Sign once with the aggregate key and nonce
	pub fn respond(
		&mut self,
		secp: &Secp256k1,
		round: &[u8; 32],
		scope: &[u8; 32],
		nonce: &PublicKey,
		key: &PublicKey,
	) -> Result<Signature, Error> {
		let message = self
			.message
			.ok_or_else(|| Error::Signature("Deferred kernel requires final features".into()))?;
		self.respond_message(secp, round, scope, nonce, key, message)
	}
	/// Sign once with the final kernel features
	pub fn respond_deferred(
		&mut self,
		secp: &Secp256k1,
		round: &[u8; 32],
		scope: &[u8; 32],
		nonce: &PublicKey,
		key: &PublicKey,
		features: KernelFeatures,
	) -> Result<Signature, Error> {
		if self.message.is_some() {
			return Err(Error::Signature(
				"Kernel features were fixed at allocation".into(),
			));
		}
		self.respond_message(secp, round, scope, nonce, key, features.kernel_sig_msg()?)
	}
	fn respond_message(
		&mut self,
		secp: &Secp256k1,
		round: &[u8; 32],
		scope: &[u8; 32],
		nonce: &PublicKey,
		key: &PublicKey,
		message: Message,
	) -> Result<Signature, Error> {
		if round != &self.round
			|| scope != &self.scope
			|| self.consumed
			|| !nonce.is_valid()
			|| !key.is_valid()
		{
			return Err(Error::Signature("Invalid kernel contribution state".into()));
		}
		self.consumed = true;
		let answer =
			calculate_partial_sig(secp, &self.key, &self.nonce, nonce, Some(key), &message);
		self.key.0.zeroize();
		self.nonce.0.zeroize();
		answer
	}
}

/// Domain-separated digest of a protocol statement
#[derive(Clone, Copy)]
pub struct StatementMessage(Message);

impl StatementMessage {
	/// Hash the protocol tag and statement
	pub fn new(tag: &'static [u8], statement: &[u8]) -> Result<Self, Error> {
		if tag.is_empty() {
			return Err(Error::Signature("Missing statement domain".into()));
		}
		let mut hash = Sha256::new();
		hash.update(b"grin/statement/v2");
		hash.update((tag.len() as u64).to_be_bytes());
		hash.update(tag);
		hash.update(statement);
		Ok(Self(Message::from_slice(&hash.finalize())?))
	}

	/// Message for signature verification
	pub fn message(self) -> Message {
		self.0
	}
}

/// One-use signing state for a statement
/// Keep separate from kernel nonces
pub struct MessageContribution(KernelContribution);
impl MessageContribution {
	/// Save public state
	pub fn checkpoint(&self) -> ContributionCheckpoint {
		let mut state = self.0.checkpoint();
		state.kind = Kind::Statement;
		state
	}
	/// Restore a spent statement contribution
	pub fn from_checkpoint(state: ContributionCheckpoint) -> Result<Self, Error> {
		let inner = KernelContribution::restore(state, Kind::Statement)?;
		if inner.message.is_none() {
			return Err(Error::Signature(
				"Statement checkpoint lacks its message".into(),
			));
		}
		Ok(Self(inner))
	}
	/// Allocate a nonce for one message and scope
	pub fn new(
		secp: &Secp256k1,
		scope: [u8; 32],
		message: StatementMessage,
		key: SecretKey,
	) -> Result<Self, Error> {
		Ok(Self(KernelContribution::allocate(
			secp,
			scope,
			Some(message.message()),
			key,
		)?))
	}
	/// Round ID
	pub fn round_id(&self) -> [u8; 32] {
		self.0.round_id()
	}
	/// Reveal after collecting all nonce commitments
	pub fn public_nonce(&self) -> PublicKey {
		self.0.public_nonce()
	}
	/// Sign once with the aggregate key and nonce
	pub fn respond(
		&mut self,
		secp: &Secp256k1,
		round: &[u8; 32],
		scope: &[u8; 32],
		nonce: &PublicKey,
		key: &PublicKey,
	) -> Result<Signature, Error> {
		self.0.respond(secp, round, scope, nonce, key)
	}
}

/// Verify a partial signature against its nonce
pub fn verify_nonce_partial_sig(
	secp: &Secp256k1,
	signature: &Signature,
	nonce: &PublicKey,
	nonce_sum: &PublicKey,
	key: &PublicKey,
	key_sum: &PublicKey,
	message: &Message,
) -> Result<(), Error> {
	verify_partial_sig(secp, signature, nonce_sum, key, Some(key_sum), message)?;
	let raw = signature.to_raw_data();
	if raw[..32] != nonce.serialize_vec(secp, true)[1..] {
		return Err(Error::Signature("Partial nonce differs".into()));
	}
	// Match secp256k1_compute_sighash_single
	let mut hash = Sha256::new();
	hash.update(&nonce_sum.serialize_vec(secp, true)[1..]);
	hash.update(key_sum.serialize_vec(secp, true));
	hash.update(message.as_ref());
	let challenge = SecretKey::from_slice(secp, &hash.finalize())?;
	let answer = SecretKey::from_slice(secp, &raw[32..])?;
	let mut term = *key;
	term.mul_assign(secp, &challenge)?;
	let mut normalized = *nonce;
	if Commitment::from_pubkey(secp, nonce_sum)?.0[0] == 9 {
		let mut one = [0; 32];
		one[31] = 1;
		let mut minus_one = SecretKey::from_slice(secp, &one)?;
		minus_one.neg_assign(secp)?;
		normalized.mul_assign(secp, &minus_one)?;
	}
	let expected = PublicKey::from_combination(secp, vec![&normalized, &term])?;
	if PublicKey::from_secret_key(secp, &answer)? != expected {
		return Err(Error::Signature(
			"Partial nonce normalization differs".into(),
		));
	}
	Ok(())
}
