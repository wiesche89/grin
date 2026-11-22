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

use crate::libtx::multisig::proof::{ProofContext, ProofContribution, ProofTranscript};
use crate::libtx::proof::{standard_message, verify};
use keychain::{ExtKeychain, Keychain, SwitchCommitmentType};
use rand::{thread_rng, Rng};
use util::secp::{
	key::{PublicKey, SecretKey},
	pedersen::ProofMessage,
	ContextFlag, Secp256k1,
};

fn key(secp: &Secp256k1, n: u8) -> SecretKey {
	let mut bytes = [0; 32];
	bytes[31] = n;
	SecretKey::from_slice(secp, &bytes).unwrap()
}

#[test]
fn regular_proof() {
	let secp = Secp256k1::with_caps(ContextFlag::Commit);
	let parts = vec![key(&secp, 7), key(&secp, 19), key(&secp, 31)];
	let total = secp.blind_sum(parts.clone(), vec![]).unwrap();
	let commit = secp.commit(42, total.clone()).unwrap();
	let mut sessions: Vec<_> = parts
		.clone()
		.into_iter()
		.map(|part| {
			ProofContribution::new(
				&secp,
				ProofContext {
					scope: [17; 32],
					amount: 42,
					commitment: commit,
					rewind_nonce: key(&secp, 77),
					message: ProofMessage::from_bytes(&[1; 20]),
				},
				part,
			)
			.unwrap()
		})
		.collect();
	let points: Vec<_> = sessions
		.iter_mut()
		.map(|s| s.start(&secp).unwrap())
		.collect();
	let one = PublicKey::from_combination(&secp, points.iter().map(|p| &p.0).collect()).unwrap();
	let two = PublicKey::from_combination(&secp, points.iter().map(|p| &p.1).collect()).unwrap();
	let mut shares = Vec::new();
	for session in &mut sessions {
		let round = session.round_id();
		assert!(session.start(&secp).is_err());
		assert!(session
			.respond(&secp, &[0; 32], &[17; 32], one, two)
			.is_err());
		assert!(session.respond(&secp, &round, &[18; 32], one, two).is_err());
		let mut legacy = serde_json::to_value(session.checkpoint()).unwrap();
		for field in ["key", "nonce", "rewind_nonce"] {
			assert!(legacy.get(field).is_none());
			legacy[field] = serde_json::json!([1u8; 32].to_vec());
		}
		assert!(serde_json::from_value::<super::super::proof::ProofCheckpoint>(legacy).is_err());
		let before_answer = serde_json::to_vec(&session.checkpoint()).unwrap();
		shares.push(session.respond(&secp, &round, &[17; 32], one, two).unwrap());
		assert!(ProofContribution::from_checkpoint(
			&secp,
			serde_json::from_slice(&before_answer).unwrap()
		)
		.is_err());
		assert!(session.respond(&secp, &round, &[17; 32], one, two).is_err());
	}
	for session in &mut sessions {
		assert!(session
			.respond(&secp, &session.round_id(), &[17; 32], one, two)
			.is_err());
	}
	let tau = secp.blind_sum(shares.clone(), vec![]).unwrap();
	let round = sessions[0].round_id();
	let mut inputs: Vec<_> = parts
		.iter()
		.zip(&points)
		.zip(&shares)
		.map(
			|((key, &(one, two)), tau)| super::super::proof::ProofShare {
				points: [one, two],
				key: PublicKey::from_secret_key(&secp, key).unwrap(),
				tau: tau.clone(),
			},
		)
		.collect();
	inputs[1].tau.add_assign(&secp, &key(&secp, 1)).unwrap();
	assert!(matches!(
		sessions[0].finish_checked(&secp, &round, &[17; 32], &inputs),
		Err(crate::libtx::Error::InvalidProofShare(1))
	));
	inputs[1].tau = shares[1].clone();
	let proof = sessions[0]
		.finish_checked(&secp, &round, &[17; 32], &inputs)
		.unwrap();
	let checkpoint = serde_json::to_value(sessions[0].checkpoint()).unwrap();
	assert_eq!(checkpoint["version"], 1);
	for version in [2, 3] {
		let mut saved = checkpoint.clone();
		saved["version"] = serde_json::json!(version);
		assert!(
			ProofContribution::from_checkpoint(&secp, serde_json::from_value(saved).unwrap())
				.is_err()
		);
	}
	let mut restored =
		ProofContribution::from_checkpoint(&secp, serde_json::from_value(checkpoint).unwrap())
			.unwrap();
	assert!(restored
		.finish(&secp, &round, &[17; 32], tau.clone())
		.is_err());
	secp.verify_bullet_proof(commit, proof, None).unwrap();
	let transcript = ProofTranscript::new(&secp, commit, proof).unwrap();
	for ((part, share), (one, two)) in parts.iter().zip(&shares).zip(&points) {
		let point = PublicKey::from_secret_key(&secp, part).unwrap();
		transcript.verify(&secp, *one, *two, point, share).unwrap();
		let mut changed = share.clone();
		changed.add_assign(&secp, &key(&secp, 1)).unwrap();
		assert!(transcript
			.verify(&secp, *one, *two, point, &changed)
			.is_err());
		assert!(transcript.verify(&secp, *two, *one, point, share).is_err());
	}
	assert!(ProofTranscript::new(&secp, secp.commit(43, total.clone()).unwrap(), proof).is_err());
	assert!(sessions[0].finish(&secp, &round, &[17; 32], tau).is_err());
	let info = secp
		.rewind_bullet_proof(commit, key(&secp, 77), None, proof)
		.unwrap();
	assert_eq!(info.value, 42);
	assert_ne!(info.blinding, total);
}

#[test]
fn shared_output_proof() {
	let keychains = [
		ExtKeychain::from_random_seed(true).unwrap(),
		ExtKeychain::from_random_seed(true).unwrap(),
	];
	let secp = keychains[0].secp();
	let rng = &mut thread_rng();
	let id = ExtKeychain::derive_key_id(3, rng.gen(), rng.gen(), rng.gen(), 0);
	let amount = 12_345_678;
	let common = SecretKey::new(secp, rng);
	let mut commitments = Vec::new();
	for switch in [SwitchCommitmentType::Regular, SwitchCommitmentType::None] {
		let parts = [
			secp.commit(
				amount,
				keychains[0].derive_key(amount, &id, switch).unwrap(),
			)
			.unwrap(),
			secp.commit(0, keychains[1].derive_key(amount, &id, switch).unwrap())
				.unwrap(),
		];
		let commit = secp.commit_sum(parts.to_vec(), vec![]).unwrap();
		let mut rounds: Vec<_> = keychains
			.iter()
			.map(|keys| {
				ProofContribution::new(
					secp,
					ProofContext {
						scope: [1; 32],
						amount,
						commitment: commit,
						rewind_nonce: common.clone(),
						message: standard_message(&id, switch),
					},
					keys.derive_key(amount, &id, switch).unwrap(),
				)
				.unwrap()
			})
			.collect();
		let points: Vec<_> = rounds
			.iter_mut()
			.map(|round| round.start(secp).unwrap())
			.collect();
		let one = PublicKey::from_combination(secp, points.iter().map(|point| &point.0).collect())
			.unwrap();
		let two = PublicKey::from_combination(secp, points.iter().map(|point| &point.1).collect())
			.unwrap();
		let shares: Vec<_> = rounds
			.iter_mut()
			.map(|round| {
				round
					.respond(secp, &round.round_id(), &[1; 32], one, two)
					.unwrap()
			})
			.collect();
		let share = secp.blind_sum(shares, vec![]).unwrap();
		let round = rounds[0].round_id();
		let proof = rounds[0].finish(secp, &round, &[1; 32], share).unwrap();
		verify(secp, commit, proof, None).unwrap();
		secp.verify_bullet_proof_multi(vec![commit], vec![proof], None)
			.unwrap();
		commitments.push(commit);
	}
	assert_ne!(commitments[0], commitments[1]);
}

#[test]
fn deferred_points() {
	let secp = Secp256k1::with_caps(ContextFlag::Commit);
	let nonce = key(&secp, 3);
	let points = |amount, blind: SecretKey| {
		let commit = secp.commit(amount, blind.clone()).unwrap();
		let (mut one, mut two) = (PublicKey::new(), PublicKey::new());
		secp.bullet_proof_multisig(
			amount,
			blind.clone(),
			blind,
			None,
			Some(ProofMessage::from_bytes(&[0; 20])),
			None,
			Some(&mut one),
			Some(&mut two),
			vec![commit],
			Some(&nonce),
			1,
		);
		assert!(one.is_valid() && two.is_valid());
		(one, two)
	};
	assert_eq!(points(0, key(&secp, 7)), points(42, key(&secp, 11)));
}
