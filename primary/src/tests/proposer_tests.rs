// Copyright(C) Facebook, Inc. and its affiliates.
use super::*;
use crate::common::{committee, keys};
use tokio::sync::mpsc::channel;

#[tokio::test]
async fn propose_empty() {
    let (name, secret) = keys().pop().unwrap();
    let signature_service = SignatureService::new(secret);

    let (_tx_parents, rx_parents) = channel(1);
    let (_tx_our_digests, rx_our_digests) = channel(1);
    let (tx_headers, mut rx_headers) = channel(1);

    // Spawn the proposer.
    Proposer::spawn(
        name,
        committee(),
        signature_service,
        /* header_size */ 1_000,
        /* max_header_delay */ 20,
        /* rx_core */ rx_parents,
        /* rx_workers */ rx_our_digests,
        /* tx_core */ tx_headers,
    );

    // Ensure the proposer makes a correct empty header.
    let header = rx_headers.recv().await.unwrap();
    assert_eq!(header.round, 1);
    assert!(header.payload.is_empty());
    assert!(header.verify(&committee()).is_ok());
}

#[tokio::test]
async fn propose_payload() {
    let (name, secret) = keys().pop().unwrap();
    let signature_service = SignatureService::new(secret);

    let (_tx_parents, rx_parents) = channel(1);
    let (tx_our_digests, rx_our_digests) = channel(1);
    let (tx_headers, mut rx_headers) = channel(1);

    // Spawn the proposer.
    Proposer::spawn(
        name,
        committee(),
        signature_service,
        /* header_size */ 32,
        /* max_header_delay */ 1_000_000, // Ensure it is not triggered.
        /* rx_core */ rx_parents,
        /* rx_workers */ rx_our_digests,
        /* tx_core */ tx_headers,
    );

    // Send enough digests for the header payload.
    let digest = Digest(name.0);
    let worker_id = 0;
    tx_our_digests
        .send((digest.clone(), worker_id))
        .await
        .unwrap();

    // Ensure the proposer makes a correct header from the provided payload.
    let header = rx_headers.recv().await.unwrap();
    assert_eq!(header.round, 1);
    assert_eq!(header.payload.get(&digest), Some(&worker_id));
    assert!(header.verify(&committee()).is_ok());
}

#[tokio::test]
async fn proposer_caps_single_header_payload_and_carries_overflow_to_next_round() {
    let (name, secret) = keys().pop().unwrap();
    let signature_service = SignatureService::new(secret);

    let (tx_parents, rx_parents) = channel(8);
    let (tx_our_digests, rx_our_digests) = channel(16);
    let (tx_headers, mut rx_headers) = channel(8);

    // Queue 3 batches before spawning so all 3 are deterministically available for round 1.
    for i in 1u8..=3 {
        tx_our_digests.send((Digest([i; 32]), 0)).await.unwrap();
    }

    // header_size = 64 => upper-limit of 2 batch digests per header (LemonShark bound).
    Proposer::spawn(
        name,
        committee(),
        signature_service,
        /* header_size */ 64,
        /* max_header_delay */ 5_000,
        /* rx_core */ rx_parents,
        /* rx_workers */ rx_our_digests,
        /* tx_core */ tx_headers,
    );

    let h1 = tokio::time::timeout(Duration::from_secs(2), rx_headers.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(h1.round, 1);
    assert_eq!(h1.payload.len(), 2);

    // Supply round-1 parents including the round-1 leader so round 2 advances immediately
    // with the 3rd queued batch (without waiting for the 5,000 ms leader timeout).
    let round1_parents: Vec<_> = committee()
        .authorities
        .keys()
        .copied()
        .map(|author| Certificate {
            header: Header {
                author,
                round: 1,
                ..Header::default()
            },
            ..Certificate::default()
        })
        .collect();
    tx_parents.send((round1_parents, 1)).await.unwrap();

    let h2 = tokio::time::timeout(Duration::from_secs(2), rx_headers.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(h2.round, 2);
    assert_eq!(h2.payload.len(), 1);
}

#[cfg(feature = "benchmark")]
#[tokio::test]
async fn a3_and_a5_propose_round_four_and_advance_immediately_in_fallback() {
    for (mode, delayed) in &[("A3", false), ("A5", true)] {
        let committee = committee();
        let name = committee.leader(4);
        let (_, secret) = keys().into_iter().find(|(id, _)| *id == name).unwrap();
        let authorities: Vec<_> = committee.authorities.keys().copied().collect();
        let launch_id = authorities.iter().position(|key| *key == name).unwrap();
        let profile = serde_json::json!({
            "mode": mode, "launch_id": launch_id, "seed": 1, "delay_ms": 0, "delayed": delayed,
        });
        let profile = ProposalProfile::parse(&profile.to_string(), committee.size(), 0).unwrap();
        let parents = |round| {
            authorities
                .iter()
                .copied()
                .filter(|id| *id != name)
                .map(|author| Certificate {
                    header: Header {
                        author,
                        round,
                        ..Header::default()
                    },
                    ..Certificate::default()
                })
                .collect::<Vec<_>>()
        };
        let round_three = parents(3);
        let round_four = parents(4);
        let expected_parents_4: std::collections::BTreeSet<_> =
            round_three.iter().map(|cert| cert.digest()).collect();
        let expected_parents_5: std::collections::BTreeSet<_> =
            round_four.iter().map(|cert| cert.digest()).collect();
        let digest_4 = Digest(name.0);
        let digest_5 = Digest([9u8; 32]);
        let (tx_parents, rx_core) = channel(2);
        let (tx_digests, rx_workers) = channel(2);
        let (tx_core, mut rx_headers) = channel(2);
        let mut proposer = Proposer {
            name,
            committee,
            authorities,
            adversary_faults: 0,
            adversary_seed: 0,
            proposal_profile: Some(profile),
            forced_fallback: true,
            silence_round: 0,
            silent: false,
            pause_batches_during_silence: false,
            worker_addresses: Vec::new(),
            worker_network: ReliableSender::new(),
            worker_handlers: Vec::new(),
            signature_service: SignatureService::new(secret),
            header_size: digest_4.size(),
            max_header_delay: 5_000,
            rx_core,
            rx_workers,
            tx_core,
            round: 3,
            last_parents: round_three,
            last_leader: None,
            digests: vec![(digest_4.clone(), 0)],
            payload_size: digest_4.size(),
        };

        let run = proposer.run();
        tokio::pin!(run);
        // Round 4 must NOT be omitted under A3/A5.
        let h4 = tokio::select! {
            _ = &mut run => panic!("proposer exited"),
            value = tokio::time::timeout(Duration::from_secs(2), rx_headers.recv()) => value,
        }
        .expect("round four timed out")
        .unwrap();
        assert_eq!(h4.round, 4, "{}", mode);
        assert_eq!(h4.payload.get(&digest_4), Some(&0), "{}", mode);
        assert_eq!(h4.parents, expected_parents_4, "{}", mode);
        assert!(h4.verify(&crate::common::committee()).is_ok());

        // Round 5 advances immediately on round-4 parents without waiting 5,000 ms.
        tx_digests.send((digest_5.clone(), 0)).await.unwrap();
        tx_parents.send((round_four, 4)).await.unwrap();
        let h5 = tokio::select! {
            _ = &mut run => panic!("proposer exited"),
            value = tokio::time::timeout(Duration::from_secs(2), rx_headers.recv()) => value,
        }
        .expect("round five timed out")
        .unwrap();
        assert_eq!(h5.round, 5, "{}", mode);
        assert_eq!(h5.payload.get(&digest_5), Some(&0), "{}", mode);
        assert_eq!(h5.parents, expected_parents_5, "{}", mode);
        assert!(h5.verify(&crate::common::committee()).is_ok());
    }
}
