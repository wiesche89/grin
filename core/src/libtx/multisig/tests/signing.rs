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

use crate::{
	core::{FeeFields, KernelFeatures},
	libtx::{
		aggsig,
		multisig::signing::{verify_nonce_partial_sig, KernelContribution},
	},
};
use util::secp::{
	key::{PublicKey, SecretKey},
	ContextFlag, Secp256k1,
};

fn key(secp: &Secp256k1, n: u8) -> SecretKey {
	let mut bytes = [0; 32];
	bytes[31] = n;
	SecretKey::from_slice(secp, &bytes).unwrap()
}

#[test]
fn ordinary_peer() {
	let secp = Secp256k1::with_caps(ContextFlag::Commit);
	let features = KernelFeatures::Plain {
		fee: FeeFields::new(0, 3).unwrap(),
	};
	let msg = features.kernel_sig_msg().unwrap();
	let parts = [key(&secp, 7), key(&secp, 19)];
	let keys: Vec<_> = parts
		.iter()
		.map(|k| PublicKey::from_secret_key(&secp, k).unwrap())
		.collect();
	let mut local: Vec<_> = parts
		.iter()
		.map(|k| KernelContribution::new(&secp, [9; 32], features, k.clone()).unwrap())
		.collect();
	let points: Vec<_> = local.iter().map(|l| l.public_nonce()).collect();
	let side_nonce = PublicKey::from_combination(&secp, points.iter().collect()).unwrap();
	let side_key = PublicKey::from_combination(&secp, keys.iter().collect()).unwrap();
	let peer = key(&secp, 31);
	let peer_key = PublicKey::from_secret_key(&secp, &peer).unwrap();
	let peer_nonce = aggsig::create_secnonce(&secp).unwrap();
	let peer_point = PublicKey::from_secret_key(&secp, &peer_nonce).unwrap();
	let total_nonce = PublicKey::from_combination(&secp, vec![&side_nonce, &peer_point]).unwrap();
	let total_key = PublicKey::from_combination(&secp, vec![&side_key, &peer_key]).unwrap();
	let mut signatures = Vec::new();
	for ((session, public), nonce) in local.iter_mut().zip(keys).zip(&points) {
		let round = session.round_id();
		assert!(session
			.respond(&secp, &[0; 32], &[9; 32], &total_nonce, &total_key)
			.is_err());
		assert!(session
			.respond(&secp, &round, &[0; 32], &total_nonce, &total_key)
			.is_err());
		let mut legacy = serde_json::to_value(session.checkpoint()).unwrap();
		for field in ["key", "nonce"] {
			assert!(legacy.get(field).is_none());
			legacy[field] = serde_json::json!([1u8; 32].to_vec());
		}
		assert!(
			serde_json::from_value::<super::super::signing::ContributionCheckpoint>(legacy)
				.is_err()
		);
		let before_answer = serde_json::to_vec(&session.checkpoint()).unwrap();
		let partial = session
			.respond(&secp, &round, &[9; 32], &total_nonce, &total_key)
			.unwrap();
		assert!(KernelContribution::from_checkpoint(
			serde_json::from_slice(&before_answer).unwrap()
		)
		.is_err());
		*session = KernelContribution::from_checkpoint(
			serde_json::from_slice(&serde_json::to_vec(&session.checkpoint()).unwrap()).unwrap(),
		)
		.unwrap();
		assert!(session
			.respond(&secp, &round, &[9; 32], &total_nonce, &total_key)
			.is_err());
		aggsig::verify_partial_sig(
			&secp,
			&partial,
			&total_nonce,
			&public,
			Some(&total_key),
			&msg,
		)
		.unwrap();
		verify_nonce_partial_sig(
			&secp,
			&partial,
			nonce,
			&total_nonce,
			&public,
			&total_key,
			&msg,
		)
		.unwrap();
		let mut opposite = *nonce;
		let mut minus_one = key(&secp, 1);
		minus_one.neg_assign(&secp).unwrap();
		opposite.mul_assign(&secp, &minus_one).unwrap();
		assert!(verify_nonce_partial_sig(
			&secp,
			&partial,
			&opposite,
			&total_nonce,
			&public,
			&total_key,
			&msg
		)
		.is_err());
		signatures.push(partial);
	}
	let side = aggsig::add_signatures(&secp, signatures.iter().collect(), &side_nonce).unwrap();
	aggsig::verify_partial_sig(
		&secp,
		&side,
		&total_nonce,
		&side_key,
		Some(&total_key),
		&msg,
	)
	.unwrap();
	let peer_sig = aggsig::calculate_partial_sig(
		&secp,
		&peer,
		&peer_nonce,
		&total_nonce,
		Some(&total_key),
		&msg,
	)
	.unwrap();
	let signature = aggsig::add_signatures(&secp, vec![&side, &peer_sig], &total_nonce).unwrap();
	aggsig::verify_completed_sig(&secp, &signature, &total_key, Some(&total_key), &msg).unwrap();
}

#[test]
fn invoice_nonce_reuse() {
	let secp = Secp256k1::with_caps(ContextFlag::Commit);
	let secret = key(&secp, 7);
	let public = PublicKey::from_secret_key(&secp, &secret).unwrap();
	let features = KernelFeatures::Plain {
		fee: FeeFields::new(0, 3).unwrap(),
	};
	let mut nonce = KernelContribution::new_deferred(&secp, [9; 32], secret.clone()).unwrap();
	let round = nonce.round_id();
	let point = nonce.public_nonce();
	assert!(nonce
		.respond(&secp, &round, &[9; 32], &point, &public)
		.is_err());
	assert!(nonce
		.respond_deferred(&secp, &round, &[0; 32], &point, &public, features)
		.is_err());
	let signature = nonce
		.respond_deferred(&secp, &round, &[9; 32], &point, &public, features)
		.unwrap();
	verify_nonce_partial_sig(
		&secp,
		&signature,
		&point,
		&point,
		&public,
		&public,
		&features.kernel_sig_msg().unwrap(),
	)
	.unwrap();
	let other = KernelFeatures::Plain {
		fee: FeeFields::new(0, 4).unwrap(),
	};
	assert!(nonce
		.respond_deferred(&secp, &round, &[9; 32], &point, &public, other)
		.is_err());
	let mut fixed = KernelContribution::new(&secp, [9; 32], features, secret).unwrap();
	assert!(fixed
		.respond_deferred(
			&secp,
			&fixed.round_id(),
			&[9; 32],
			&fixed.public_nonce(),
			&public,
			other
		)
		.is_err());
}

#[test]
fn verifies_nonce_signs() {
	let secp = Secp256k1::with_caps(ContextFlag::Commit);
	let features = KernelFeatures::Plain {
		fee: FeeFields::new(0, 3).unwrap(),
	};
	let keys = [key(&secp, 7), key(&secp, 19)];
	let public: Vec<_> = keys
		.iter()
		.map(|key| PublicKey::from_secret_key(&secp, key).unwrap())
		.collect();
	let key_sum = PublicKey::from_combination(&secp, public.iter().collect()).unwrap();
	let mut seen = [false; 2];
	for n in 1..=32 {
		let nonce = [key(&secp, n), key(&secp, n + 32)];
		let points: Vec<_> = nonce
			.iter()
			.map(|nonce| PublicKey::from_secret_key(&secp, nonce).unwrap())
			.collect();
		let nonce_sum = PublicKey::from_combination(&secp, points.iter().collect()).unwrap();
		let sign = usize::from(
			util::secp::pedersen::Commitment::from_pubkey(&secp, &nonce_sum)
				.unwrap()
				.0[0] == 9,
		);
		seen[sign] = true;
		for i in 0..2 {
			let sig = aggsig::calculate_partial_sig(
				&secp,
				&keys[i],
				&nonce[i],
				&nonce_sum,
				Some(&key_sum),
				&features.kernel_sig_msg().unwrap(),
			)
			.unwrap();
			verify_nonce_partial_sig(
				&secp,
				&sig,
				&points[i],
				&nonce_sum,
				&public[i],
				&key_sum,
				&features.kernel_sig_msg().unwrap(),
			)
			.unwrap();
		}
	}
	assert_eq!(seen, [true, true]);
}

#[test]
fn statement_domain() {
	use crate::libtx::multisig::signing::{MessageContribution, StatementMessage};
	let secp = Secp256k1::with_caps(ContextFlag::Commit);
	let kernel = KernelFeatures::Plain {
		fee: FeeFields::new(0, 3).unwrap(),
	}
	.kernel_sig_msg()
	.unwrap();
	assert_ne!(
		StatementMessage::new(b"a", b"bc").unwrap().message(),
		StatementMessage::new(b"ab", b"c").unwrap().message()
	);
	let statement = StatementMessage::new(b"test/statement", kernel.as_ref()).unwrap();
	let secret = key(&secp, 3);
	let public = PublicKey::from_secret_key(&secp, &secret).unwrap();
	let mut round = MessageContribution::new(&secp, [5; 32], statement, secret).unwrap();
	let nonce = round.public_nonce();
	let sig = round
		.respond(&secp, &round.round_id(), &[5; 32], &nonce, &public)
		.unwrap();
	aggsig::verify_partial_sig(
		&secp,
		&sig,
		&nonce,
		&public,
		Some(&public),
		&statement.message(),
	)
	.unwrap();
	assert!(
		aggsig::verify_partial_sig(&secp, &sig, &nonce, &public, Some(&public), &kernel).is_err()
	);
	assert!(KernelContribution::from_checkpoint(round.checkpoint()).is_err());
	MessageContribution::from_checkpoint(round.checkpoint()).unwrap();
	let mut current = serde_json::to_value(round.checkpoint()).unwrap();
	assert_eq!(current["version"], 1);
	for version in [2, 3] {
		let mut saved = current.clone();
		saved["version"] = serde_json::json!(version);
		assert!(
			MessageContribution::from_checkpoint(serde_json::from_value(saved).unwrap()).is_err()
		);
	}
	current.as_object_mut().unwrap().remove("kind");
	assert!(
		serde_json::from_value::<super::super::signing::ContributionCheckpoint>(current).is_err()
	);
}
