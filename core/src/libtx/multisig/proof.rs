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

//! Shared proof contributions

use crate::libtx::error::Error;

use rand::RngCore;
use sha2::{Digest, Sha256};
use util::secp::key::{PublicKey, SecretKey, ZERO_KEY};
use util::secp::pedersen::{Commitment, ProofMessage, RangeProof};
use util::secp::Secp256k1;
use zeroize::Zeroize;

/// One participant's proof share
pub struct ProofShare {
	/// Revealed nonce points
	pub points: [PublicKey; 2],
	/// Weighted public key
	pub key: PublicKey,
	/// Proof scalar
	pub tau: SecretKey,
}

/// Native Bulletproof challenges
pub struct ProofTranscript {
	x: SecretKey,
	x_squared: SecretKey,
	z_squared: SecretKey,
}

impl ProofTranscript {
	/// Verify a proof and read its challenges
	pub fn new(secp: &Secp256k1, commit: Commitment, proof: RangeProof) -> Result<Self, Error> {
		secp.verify_bullet_proof(commit, proof, None)?;
		Self::read(secp, commit, proof)
	}

	// Follow the verifier in rangeproof_impl.h
	fn read(secp: &Secp256k1, commit: Commitment, proof: RangeProof) -> Result<Self, Error> {
		let data = proof.bytes();
		if data.len() < 193 {
			return Err(Error::RangeProof("Truncated proof transcript".into()));
		}
		let hash = |previous: &[u8], flags: u8, coordinates: &[u8]| -> [u8; 32] {
			let mut h = Sha256::new();
			h.update(previous);
			h.update([flags]);
			h.update(coordinates);
			h.finalize().into()
		};
		let h = secp.commit_value(1)?;
		let mut coordinates = commit.0[1..].to_vec();
		coordinates.extend_from_slice(&h.0[1..]);
		let initial = hash(
			&[0; 32],
			((commit.0[0] & 1) << 1) | (h.0[0] & 1),
			&coordinates,
		);
		// The flags use quadratic-residue signs
		let flags = ((data[64] & 1) << 1) | ((data[64] >> 1) & 1);
		let y = hash(&initial, flags, &data[65..129]);
		let z = hash(&y, flags, &data[65..129]);
		let flags = (((data[64] >> 2) & 1) << 1) | ((data[64] >> 3) & 1);
		let x = SecretKey::from_slice(secp, &hash(&z, flags, &data[129..193]))?;
		let mut x_squared = x.clone();
		x_squared.mul_assign(secp, &x)?;
		let mut z_squared = SecretKey::from_slice(secp, &z)?;
		z_squared.mul_assign(secp, &z_squared.clone())?;
		Ok(Self {
			x,
			x_squared,
			z_squared,
		})
	}

	/// Verify each share. The caller checks the quorum
	pub fn verify_shares(&self, secp: &Secp256k1, shares: &[ProofShare]) -> Result<(), Error> {
		for (i, share) in shares.iter().enumerate() {
			self.verify(
				secp,
				share.points[0],
				share.points[1],
				share.key,
				&share.tau,
			)
			.map_err(|_| Error::InvalidProofShare(i))?;
		}
		Ok(())
	}

	/// Check tau*G = x*U + x²*V + z²*B for one share
	pub fn verify(
		&self,
		secp: &Secp256k1,
		mut one: PublicKey,
		mut two: PublicKey,
		mut key: PublicKey,
		tau: &SecretKey,
	) -> Result<(), Error> {
		SecretKey::from_slice(secp, &tau.0)?;
		one.mul_assign(secp, &self.x)?;
		two.mul_assign(secp, &self.x_squared)?;
		key.mul_assign(secp, &self.z_squared)?;
		let expected = PublicKey::from_combination(secp, vec![&one, &two, &key])?;
		if PublicKey::from_secret_key(secp, tau)? != expected {
			return Err(Error::RangeProof("Invalid proof contribution".into()));
		}
		Ok(())
	}
}

/// Fixed inputs to a shared proof
pub struct ProofContext {
	/// Scope supplied by the wallet
	pub scope: [u8; 32],
	/// Output value
	pub amount: u64,
	/// Aggregate output commitment
	pub commitment: Commitment,
	/// Rewind nonce, separate from proof nonces
	pub rewind_nonce: SecretKey,
	/// Native proof message
	pub message: ProofMessage,
}

/// Live proof contribution
pub struct ProofContribution {
	context: ProofContext,
	key: SecretKey,
	round: [u8; 32],
	nonce: SecretKey,
	started: bool,
	points: Option<(PublicKey, PublicKey)>,
	aggregate: Option<(PublicKey, PublicKey)>,
	consumed: bool,
	finished: bool,
}

/// Proof state without secret keys or nonces
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofCheckpoint {
	version: u8,
	scope: [u8; 32],
	amount: u64,
	commitment: Commitment,
	message: Vec<u8>,
	round: [u8; 32],
	points: Option<(PublicKey, PublicKey)>,
	aggregate: Option<(PublicKey, PublicKey)>,
	consumed: bool,
	finished: bool,
}

enum Step {
	Finish = 0,
	Points = 1,
	Share = 2,
}

impl ProofContribution {
	/// Save public proof state
	pub fn checkpoint(&self) -> ProofCheckpoint {
		ProofCheckpoint {
			version: 1,
			scope: self.context.scope,
			amount: self.context.amount,
			commitment: self.context.commitment,
			message: self.context.message.as_bytes().to_vec(),
			round: self.round,
			points: self.points,
			aggregate: self.aggregate,
			consumed: self.consumed,
			finished: self.finished,
		}
	}
	/// Restore a finished proof
	pub fn from_checkpoint(secp: &Secp256k1, state: ProofCheckpoint) -> Result<Self, Error> {
		if state.version != 1
			|| state.round == [0; 32]
			|| state.message.len() != 20
			|| state.points.is_none()
			|| state.aggregate.is_none()
			|| !state.finished
			|| !state.consumed
		{
			return Err(Error::RangeProof(
				"Invalid proof contribution checkpoint".into(),
			));
		}
		state.commitment.to_pubkey(secp)?;
		Ok(Self {
			context: ProofContext {
				scope: state.scope,
				amount: state.amount,
				commitment: state.commitment,
				rewind_nonce: SecretKey([0; 32]),
				message: ProofMessage::from_bytes(&state.message),
			},
			key: SecretKey([0; 32]),
			round: state.round,
			nonce: SecretKey([0; 32]),
			started: state.points.is_some(),
			points: state.points,
			aggregate: state.aggregate,
			consumed: state.consumed,
			finished: true,
		})
	}
	/// Start a round with a fresh nonce
	pub fn new(secp: &Secp256k1, context: ProofContext, key: SecretKey) -> Result<Self, Error> {
		SecretKey::from_slice(secp, &key.0)?;
		SecretKey::from_slice(secp, &context.rewind_nonce.0)?;
		context.commitment.to_pubkey(secp)?;
		if context.message.as_bytes().len() != 20 {
			return Err(Error::RangeProof("Invalid proof message length".into()));
		}
		let mut rng = rand::thread_rng();
		let mut round = [0; 32];
		rng.fill_bytes(&mut round);
		Ok(Self {
			context,
			key,
			round,
			nonce: SecretKey::new(secp, &mut rng),
			started: false,
			points: None,
			aggregate: None,
			consumed: false,
			finished: false,
		})
	}

	/// Round ID
	pub fn round_id(&self) -> [u8; 32] {
		self.round
	}

	/// Reveal the points after collecting all commitments
	pub fn start(&mut self, secp: &Secp256k1) -> Result<(PublicKey, PublicKey), Error> {
		if self.started {
			return Err(Error::RangeProof(
				"Proof contribution already started".into(),
			));
		}
		self.started = true;
		let (mut one, mut two) = (PublicKey::new(), PublicKey::new());
		self.prove(secp, Step::Points, None, &mut one, &mut two)?;
		if !one.is_valid() || !two.is_valid() {
			return Err(Error::RangeProof("Invalid proof nonce points".into()));
		}
		self.points = Some((one, two));
		Ok((one, two))
	}

	/// Answer once for the agreed points
	pub fn respond(
		&mut self,
		secp: &Secp256k1,
		round: &[u8; 32],
		scope: &[u8; 32],
		mut one: PublicKey,
		mut two: PublicKey,
	) -> Result<SecretKey, Error> {
		self.check(round, scope)?;
		if self.points.is_none() || self.consumed || !one.is_valid() || !two.is_valid() {
			return Err(Error::RangeProof("Invalid proof contribution state".into()));
		}
		self.consumed = true;
		self.aggregate = Some((one, two));
		let mut tau = SecretKey([0xff; 32]);
		self.prove(secp, Step::Share, Some(&mut tau), &mut one, &mut two)?;
		if tau != ZERO_KEY {
			SecretKey::from_slice(secp, &tau.0)?;
		}
		Ok(tau)
	}

	/// Finalize and verify the shared proof
	pub fn finish(
		&mut self,
		secp: &Secp256k1,
		round: &[u8; 32],
		scope: &[u8; 32],
		tau: SecretKey,
	) -> Result<RangeProof, Error> {
		self.finish_proof(secp, round, scope, tau, &[])
	}

	/// Verify shares and finish the proof. The caller checks the quorum
	pub fn finish_checked(
		&mut self,
		secp: &Secp256k1,
		round: &[u8; 32],
		scope: &[u8; 32],
		shares: &[ProofShare],
	) -> Result<RangeProof, Error> {
		if shares.is_empty() {
			return Err(Error::RangeProof("Missing proof shares".into()));
		}
		let scalars = shares
			.iter()
			.enumerate()
			.map(|(i, share)| {
				SecretKey::from_slice(secp, &share.tau.0).map_err(|_| Error::InvalidProofShare(i))
			})
			.collect::<Result<Vec<_>, _>>()?;
		let tau = match secp.blind_sum(scalars, vec![]) {
			// A valid scalar sum may be zero
			Err(util::secp::Error::InvalidSecretKey) => ZERO_KEY,
			result => result?,
		};
		self.finish_proof(secp, round, scope, tau, shares)
	}

	fn finish_proof(
		&mut self,
		secp: &Secp256k1,
		round: &[u8; 32],
		scope: &[u8; 32],
		mut tau: SecretKey,
		shares: &[ProofShare],
	) -> Result<RangeProof, Error> {
		self.check(round, scope)?;
		if !self.consumed || self.finished {
			return Err(Error::RangeProof("Invalid proof contribution state".into()));
		}
		if tau != ZERO_KEY {
			SecretKey::from_slice(secp, &tau.0)?;
		}
		let (mut one, mut two) = self
			.aggregate
			.ok_or_else(|| Error::RangeProof("Missing aggregate proof nonces".into()))?;
		let proof = self
			.prove(secp, Step::Finish, Some(&mut tau), &mut one, &mut two)?
			.ok_or_else(|| Error::RangeProof("Missing shared proof".into()))?;
		if !shares.is_empty() {
			ProofTranscript::read(secp, self.context.commitment, proof)?
				.verify_shares(secp, shares)?;
		}
		secp.verify_bullet_proof(self.context.commitment, proof, None)?;
		self.finished = true;
		self.key.0.zeroize();
		self.nonce.0.zeroize();
		self.context.rewind_nonce.0.zeroize();
		Ok(proof)
	}

	fn prove(
		&self,
		secp: &Secp256k1,
		step: Step,
		tau: Option<&mut SecretKey>,
		one: &mut PublicKey,
		two: &mut PublicKey,
	) -> Result<Option<RangeProof>, Error> {
		secp.commit_value(1)?;
		Ok(secp.bullet_proof_multisig(
			self.context.amount,
			self.key.clone(),
			self.context.rewind_nonce.clone(),
			None,
			Some(self.context.message.clone()),
			tau,
			Some(one),
			Some(two),
			vec![self.context.commitment],
			Some(&self.nonce),
			step as u8,
		))
	}

	fn check(&self, round: &[u8; 32], scope: &[u8; 32]) -> Result<(), Error> {
		if round != &self.round || scope != &self.context.scope {
			return Err(Error::RangeProof(
				"Proof contribution context changed".into(),
			));
		}
		Ok(())
	}
}
