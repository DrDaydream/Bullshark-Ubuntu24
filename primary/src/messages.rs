// Copyright(C) Facebook, Inc. and its affiliates.
use crate::error::{DagError, DagResult};
use crate::primary::Round;
use config::{Committee, WorkerId};
use crypto::{Digest, Hash, PublicKey, Signature, SignatureService};
use ed25519_dalek::Digest as _;
use ed25519_dalek::Sha512;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::convert::TryInto;
use std::fmt;

/// Domain separator for Bullshark's 4-round fallback threshold coin leader.
pub const BULLSHARK_FALLBACK_COIN_DOMAIN: &[u8] = b"bullshark-fallback-coin-v1";
/// Placeholder threshold coin share length in bytes (models a compressed BLS12-381 G1 share).
pub const COIN_SHARE_LEN: usize = 48;

/// Simulated threshold coin share piggybacked on wave-round-4 headers (`round >= 5 && round % 4 == 1`)
/// to elect wave-round-1's fallback leader (`round - 3`) once 2f+1 shares arrive.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct CoinShare {
    pub target_round: Round,
    pub share: Vec<u8>,
}

impl CoinShare {
    pub fn new(domain: &[u8], target_round: Round, author: &PublicKey) -> Self {
        let mut hasher = Sha512::new();
        hasher.update(b"coin-share-v1");
        hasher.update(domain);
        hasher.update(target_round.to_le_bytes());
        hasher.update(&author.0);
        let digest = hasher.finalize();
        Self {
            target_round,
            share: digest.as_slice()[..COIN_SHARE_LEN].to_vec(),
        }
    }

    pub fn verify_for_header(
        &self,
        domain: &[u8],
        expected_target: Round,
        author: &PublicKey,
    ) -> bool {
        self.target_round == expected_target
            && self.share.len() == COIN_SHARE_LEN
            && *self == Self::new(domain, expected_target, author)
    }
}

/// Deterministically elect a unique fallback leader for `target_round` once 2f+1 valid
/// `CoinShare`s for `target_round` have been observed at wave round 4 (`target_round + 3`).
pub fn elect_fallback_coin_leader(target_round: Round, committee: &Committee) -> PublicKey {
    let mut keys: Vec<_> = committee.authorities.keys().copied().collect();
    keys.sort();
    let mut hasher = Sha512::new();
    hasher.update(b"coin-leader-v1");
    hasher.update(BULLSHARK_FALLBACK_COIN_DOMAIN);
    hasher.update(target_round.to_le_bytes());
    let digest = hasher.finalize();
    let seed = u64::from_le_bytes(digest.as_slice()[..8].try_into().unwrap());
    keys[(seed as usize) % keys.len()]
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Header {
    pub author: PublicKey,
    pub round: Round,
    pub payload: BTreeMap<Digest, WorkerId>,
    pub parents: BTreeSet<Digest>,
    /// Fallback coin share piggybacked on wave-round-4 headers (`round >= 5 && round % 4 == 1`).
    pub coin_share: Option<CoinShare>,
    pub id: Digest,
    pub signature: Signature,
}

impl Header {
    pub async fn new(
        author: PublicKey,
        round: Round,
        payload: BTreeMap<Digest, WorkerId>,
        parents: BTreeSet<Digest>,
        signature_service: &mut SignatureService,
    ) -> Self {
        let coin_share = (round >= 5 && round % 4 == 1)
            .then(|| CoinShare::new(BULLSHARK_FALLBACK_COIN_DOMAIN, round - 3, &author));
        let header = Self {
            author,
            round,
            payload,
            parents,
            coin_share,
            id: Digest::default(),
            signature: Signature::default(),
        };
        let id = header.digest();
        let signature = signature_service.request_signature(id.clone()).await;
        Self {
            id,
            signature,
            ..header
        }
    }

    pub fn verify(&self, committee: &Committee) -> DagResult<()> {
        // Ensure the header id is well formed.
        ensure!(self.digest() == self.id, DagError::InvalidHeaderId);

        // Ensure the authority has voting rights.
        let voting_rights = committee.stake(&self.author);
        ensure!(voting_rights > 0, DagError::UnknownAuthority(self.author));

        // Ensure all worker ids are correct.
        for worker_id in self.payload.values() {
            committee
                .worker(&self.author, worker_id)
                .map_err(|_| DagError::MalformedHeader(self.id.clone()))?;
        }

        // Verify fallback coin share on wave-round-4 headers (`round >= 5 && round % 4 == 1`).
        if self.round >= 5 && self.round % 4 == 1 {
            let valid_share = self.coin_share.as_ref().map_or(false, |share| {
                share.verify_for_header(
                    BULLSHARK_FALLBACK_COIN_DOMAIN,
                    self.round - 3,
                    &self.author,
                )
            });
            ensure!(valid_share, DagError::MalformedHeader(self.id.clone()));
        } else {
            ensure!(
                self.coin_share.is_none(),
                DagError::MalformedHeader(self.id.clone())
            );
        }

        // Check the signature.
        self.signature
            .verify(&self.id, &self.author)
            .map_err(DagError::from)
    }
}

impl Hash for Header {
    fn digest(&self) -> Digest {
        let mut hasher = Sha512::new();
        hasher.update(&self.author);
        hasher.update(self.round.to_le_bytes());
        for (x, y) in &self.payload {
            hasher.update(x);
            hasher.update(y.to_le_bytes());
        }
        for x in &self.parents {
            hasher.update(x);
        }
        if let Some(share) = &self.coin_share {
            hasher.update(b"coin-share");
            hasher.update(share.target_round.to_le_bytes());
            hasher.update((share.share.len() as u64).to_le_bytes());
            hasher.update(&share.share);
        }
        Digest(hasher.finalize().as_slice()[..32].try_into().unwrap())
    }
}

impl fmt::Debug for Header {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        write!(
            f,
            "{}: B{}({}, {})",
            self.id,
            self.round,
            self.author,
            self.payload.keys().map(|x| x.size()).sum::<usize>(),
        )
    }
}

impl fmt::Display for Header {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        write!(f, "B{}({})", self.round, self.author)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Vote {
    pub id: Digest,
    pub round: Round,
    pub origin: PublicKey,
    pub author: PublicKey,
    pub signature: Signature,
}

impl Vote {
    pub async fn new(
        header: &Header,
        author: &PublicKey,
        signature_service: &mut SignatureService,
    ) -> Self {
        let vote = Self {
            id: header.id.clone(),
            round: header.round,
            origin: header.author,
            author: *author,
            signature: Signature::default(),
        };
        let signature = signature_service.request_signature(vote.digest()).await;
        Self { signature, ..vote }
    }

    pub fn verify(&self, committee: &Committee) -> DagResult<()> {
        // Ensure the authority has voting rights.
        ensure!(
            committee.stake(&self.author) > 0,
            DagError::UnknownAuthority(self.author)
        );

        // Check the signature.
        self.signature
            .verify(&self.digest(), &self.author)
            .map_err(DagError::from)
    }
}

impl Hash for Vote {
    fn digest(&self) -> Digest {
        let mut hasher = Sha512::new();
        hasher.update(&self.id);
        hasher.update(self.round.to_le_bytes());
        hasher.update(&self.origin);
        Digest(hasher.finalize().as_slice()[..32].try_into().unwrap())
    }
}

impl fmt::Debug for Vote {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        write!(
            f,
            "{}: V{}({}, {})",
            self.digest(),
            self.round,
            self.author,
            self.id
        )
    }
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Certificate {
    pub header: Header,
    pub votes: Vec<(PublicKey, Signature)>,
}

impl Certificate {
    pub fn genesis(committee: &Committee) -> Vec<Self> {
        committee
            .authorities
            .keys()
            .map(|name| Self {
                header: Header {
                    author: *name,
                    ..Header::default()
                },
                ..Self::default()
            })
            .collect()
    }

    pub fn verify(&self, committee: &Committee) -> DagResult<()> {
        // Genesis certificates are always valid.
        if Self::genesis(committee).contains(self) {
            return Ok(());
        }

        // Check the embedded header.
        self.header.verify(committee)?;

        // Ensure the certificate has a quorum.
        let mut weight = 0;
        let mut used = HashSet::new();
        for (name, _) in self.votes.iter() {
            ensure!(!used.contains(name), DagError::AuthorityReuse(*name));
            let voting_rights = committee.stake(name);
            ensure!(voting_rights > 0, DagError::UnknownAuthority(*name));
            used.insert(*name);
            weight += voting_rights;
        }
        ensure!(
            weight >= committee.quorum_threshold(),
            DagError::CertificateRequiresQuorum
        );

        // Check the signatures.
        Signature::verify_batch(&self.digest(), &self.votes).map_err(DagError::from)
    }

    pub fn round(&self) -> Round {
        self.header.round
    }

    pub fn origin(&self) -> PublicKey {
        self.header.author
    }
}

impl Hash for Certificate {
    fn digest(&self) -> Digest {
        let mut hasher = Sha512::new();
        hasher.update(&self.header.id);
        hasher.update(self.round().to_le_bytes());
        hasher.update(&self.origin());
        Digest(hasher.finalize().as_slice()[..32].try_into().unwrap())
    }
}

impl fmt::Debug for Certificate {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        write!(
            f,
            "{}: C{}({}, {})",
            self.digest(),
            self.round(),
            self.origin(),
            self.header.id
        )
    }
}

impl PartialEq for Certificate {
    fn eq(&self, other: &Self) -> bool {
        let mut ret = self.header.id == other.header.id;
        ret &= self.round() == other.round();
        ret &= self.origin() == other.origin();
        ret
    }
}
