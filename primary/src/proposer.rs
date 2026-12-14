// Copyright(C) Facebook, Inc. and its affiliates.
use crate::adversary;
use crate::messages::{Certificate, Header};
use crate::primary::{PrimaryWorkerMessage, Round};
#[cfg(feature = "benchmark")]
use crate::proposal_profile::{Action, ProposalProfile};
use bytes::Bytes;
use config::{Committee, WorkerId};
use crypto::Hash as _;
use crypto::{Digest, PublicKey, SignatureService};
#[cfg(feature = "benchmark")]
use log::info;
use log::{debug, log_enabled, warn};
use network::{CancelHandler, ReliableSender};
use std::cmp::Ordering;
use std::net::SocketAddr;
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::time::{sleep, Duration, Instant};

#[cfg(test)]
#[path = "tests/proposer_tests.rs"]
pub mod proposer_tests;

/// The proposer creates new headers and send them to the core for broadcasting and further processing.
pub struct Proposer {
    /// The public key of this primary.
    name: PublicKey,
    /// The committee information.
    committee: Committee,
    /// Authorities in the stable order used by the adversary schedule.
    authorities: Vec<PublicKey>,
    /// Number of dynamically silent authorities in each round.
    adversary_faults: usize,
    /// Makes the random adversary schedule reproducible.
    adversary_seed: u64,
    #[cfg(feature = "benchmark")]
    proposal_profile: Option<ProposalProfile>,
    /// True in forced-fallback adversary modes (A3/A5 or legacy BULLSHARK_FAULTS > 0),
    /// where the asynchronous Fallback path advances immediately on 2f+1 parents without
    /// waiting `max_header_delay` for steady-state leaders.
    forced_fallback: bool,
    /// Round for which `silent` was computed.
    silence_round: Round,
    /// Cached decision for `silence_round`.
    silent: bool,
    /// Whether a silent authority also pauses local batch production.
    pause_batches_during_silence: bool,
    /// Local workers that must pause batch production with this proposer.
    worker_addresses: Vec<SocketAddr>,
    worker_network: ReliableSender,
    worker_handlers: Vec<CancelHandler>,
    /// Service to sign headers.
    signature_service: SignatureService,
    /// The size of the headers' payload.
    header_size: usize,
    /// The maximum delay to wait for batches' digests.
    max_header_delay: u64,

    /// Receives the parents to include in the next header (along with their round number).
    rx_core: Receiver<(Vec<Certificate>, Round)>,
    /// Receives the batches' digests from our workers.
    rx_workers: Receiver<(Digest, WorkerId)>,
    /// Sends newly created headers to the `Core`.
    tx_core: Sender<Header>,

    /// The current round of the dag.
    round: Round,
    /// Holds the certificates' ids waiting to be included in the next header.
    last_parents: Vec<Certificate>,
    /// Holds the certificate of the last leader (if any).
    last_leader: Option<Certificate>,
    /// Holds the batches' digests waiting to be included in the next header.
    digests: Vec<(Digest, WorkerId)>,
    /// Keeps track of the size (in bytes) of batches' digests that we received so far.
    payload_size: usize,
}

impl Proposer {
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        name: PublicKey,
        committee: Committee,
        signature_service: SignatureService,
        header_size: usize,
        max_header_delay: u64,
        rx_core: Receiver<(Vec<Certificate>, Round)>,
        rx_workers: Receiver<(Digest, WorkerId)>,
        tx_core: Sender<Header>,
    ) {
        let authorities = committee.authorities.keys().cloned().collect();
        let adversary_faults = std::env::var("BULLSHARK_FAULTS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let adversary_seed = std::env::var("BULLSHARK_ADVERSARY_SEED")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        let pause_batches_during_silence =
            match std::env::var("BULLSHARK_CLIENT_DURING_SILENCE").as_deref() {
                Ok("send") => false,
                Ok("pause") | Err(std::env::VarError::NotPresent) => true,
                Ok(value) => panic!(
                    "BULLSHARK_CLIENT_DURING_SILENCE must be send or pause, got {}",
                    value
                ),
                Err(error) => panic!("Invalid BULLSHARK_CLIENT_DURING_SILENCE: {}", error),
            };
        let worker_addresses = committee
            .our_workers(&name)
            .expect("Our public key or worker id is not in the committee")
            .iter()
            .map(|worker| worker.primary_to_worker)
            .collect();
        let genesis = Certificate::genesis(&committee);
        #[cfg(feature = "benchmark")]
        let proposal_profile = ProposalProfile::from_env(committee.size(), adversary_faults);
        let pure_fallback = std::env::var("BULLSHARK_PURE_FALLBACK")
            .ok()
            .map_or(false, |v| {
                matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            });
        // Legacy BULLSHARK_FAULTS > 0 or explicit BULLSHARK_PURE_FALLBACK=1 (DAG-Rider 4-round Coin)
        // runs in pure asynchronous Fallback mode; ordinary Bullshark keeps Steady Leader enabled.
        let forced_fallback = adversary_faults > 0 || pure_fallback;
        tokio::spawn(async move {
            Self {
                name,
                committee,
                authorities,
                adversary_faults,
                adversary_seed,
                #[cfg(feature = "benchmark")]
                proposal_profile,
                forced_fallback,
                silence_round: Round::default(),
                silent: false,
                pause_batches_during_silence,
                worker_addresses,
                worker_network: ReliableSender::new(),
                worker_handlers: Vec::new(),
                signature_service,
                header_size,
                max_header_delay,
                rx_core,
                rx_workers,
                tx_core,
                round: 0,
                last_parents: genesis,
                last_leader: None,
                digests: Vec::with_capacity(2 * header_size),
                payload_size: 0,
            }
            .run()
            .await;
        });
    }

    fn compute_silence(&self, round: Round) -> bool {
        let steady = self.committee.leader(round as usize);
        adversary::selected(
            &self.name,
            &self.authorities,
            round,
            self.adversary_faults,
            self.adversary_seed,
            steady,
        )
    }

    async fn prepare_round(&mut self, round: Round) {
        self.silence_round = round;
        self.silent = self.compute_silence(round);
        if self.adversary_faults == 0 {
            return;
        }
        let pause_batches = self.silent && self.pause_batches_during_silence;
        let message = PrimaryWorkerMessage::BatchSilent(round, pause_batches);
        let bytes = bincode::serialize(&message).expect("Failed to serialize batch state");
        self.worker_handlers = self
            .worker_network
            .broadcast(self.worker_addresses.clone(), Bytes::from(bytes))
            .await;
    }

    fn max_batches_per_header(&self) -> usize {
        if self.header_size == 0 {
            return usize::MAX;
        }
        // LemonShark Appendix E.2: cap each block at `header_size` bytes (~32 batches for 1000B).
        self.header_size.saturating_add(31) / 32
    }

    fn drain_worker_digests(&mut self) {
        let cap = self.max_batches_per_header();
        while self.digests.len() < cap {
            match self.rx_workers.try_recv() {
                Ok((digest, worker_id)) => {
                    self.payload_size += digest.size();
                    self.digests.push((digest, worker_id));
                }
                Err(_) => break,
            }
        }
    }

    async fn make_header(&mut self) {
        self.drain_worker_digests();
        let take = self.digests.len().min(self.max_batches_per_header());
        let batch: Vec<_> = self.digests.drain(..take).collect();
        self.payload_size = self.digests.iter().map(|(d, _)| d.size()).sum();

        // Make a new header.
        let header = Header::new(
            self.name,
            self.round,
            batch.into_iter().collect(),
            self.last_parents.drain(..).map(|x| x.digest()).collect(),
            &mut self.signature_service,
        )
        .await;
        debug!("Created {:?}", header);

        #[cfg(feature = "benchmark")]
        info!(
            "Header created round {} digest {:?}",
            header.round,
            header.digest()
        );

        #[cfg(feature = "benchmark")]
        for digest in header.payload.keys() {
            // NOTE: This log entry is used to compute performance.
            info!("Created {} -> {:?}", header, digest);
        }

        // Send the new header to the `Core` that will broadcast and process it.
        self.tx_core
            .send(header)
            .await
            .expect("Failed to send header");
    }

    /// Update the last leader.
    fn update_leader(&mut self) -> bool {
        let leader_name = self.committee.leader(self.round as usize);
        self.last_leader = self
            .last_parents
            .iter()
            .find(|x| x.origin() == leader_name)
            .cloned();

        if let Some(leader) = self.last_leader.as_ref() {
            debug!("Got leader {} for round {}", leader.origin(), self.round);
        }

        self.last_leader.is_some()
    }

    /// Check whether if we have (i) 2f+1 votes for the leader, (ii) f+1 nodes not voting for the leader,
    /// or (iii) there is no leader to vote for.
    fn enough_votes(&self) -> bool {
        let leader = match &self.last_leader {
            Some(x) => x.digest(),
            None => return true,
        };

        let mut votes_for_leader = 0;
        let mut no_votes = 0;
        for certificate in &self.last_parents {
            let stake = self.committee.stake(&certificate.origin());
            if certificate.header.parents.contains(&leader) {
                votes_for_leader += stake;
            } else {
                no_votes += stake;
            }
        }

        let mut enough_votes = votes_for_leader >= self.committee.quorum_threshold();
        if log_enabled!(log::Level::Debug) && enough_votes {
            if let Some(leader) = self.last_leader.as_ref() {
                debug!(
                    "Got enough support for leader {} at round {}",
                    leader.origin(),
                    self.round
                );
            }
        }
        enough_votes |= no_votes >= self.committee.validity_threshold();
        enough_votes
    }

    /// Main loop listening to incoming messages.
    pub async fn run(&mut self) {
        debug!("Dag starting at round {}", self.round);
        let mut advance = true;
        #[cfg(feature = "benchmark")]
        let mut waiting_for_profile = false;
        #[cfg(feature = "benchmark")]
        let mut profile_delay_armed_ms: u64 = 0;
        self.prepare_round(self.round + 1).await;

        let timer = sleep(Duration::from_millis(self.max_header_delay));
        tokio::pin!(timer);
        let profile_timer = sleep(Duration::from_millis(0));
        tokio::pin!(profile_timer);

        loop {
            // Check if we can propose a new header. We propose a new header when we have a quorum of parents
            // and one of the following conditions is met:
            // (i) the timer expired (we timed out on the leader or gave up gather votes for the leader),
            // (ii) we have enough digests (minimum header size) and we are on the happy path (we can vote for
            // the leader or the leader has enough votes to enable a commit).
            let enough_parents = !self.last_parents.is_empty();
            let has_digests = !self.digests.is_empty();
            let enough_digests = self.payload_size >= self.header_size || has_digests;
            let timer_expired = timer.is_elapsed();

            let eligible = (timer_expired || (enough_digests && advance)) && enough_parents;
            let header_timeout = timer_expired && eligible;
            #[cfg(feature = "benchmark")]
            let header_timeout = header_timeout && !waiting_for_profile;
            if header_timeout {
                warn!("Timer expired for round {}", self.round);
            }
            #[cfg(not(feature = "benchmark"))]
            let omit = false;
            #[cfg(feature = "benchmark")]
            let (eligible, omit) = if waiting_for_profile {
                if enough_parents && profile_timer.is_elapsed() {
                    let next = self.round + 1;
                    let is_steady_leader = !self.forced_fallback
                        && next % 2 == 0
                        && self.committee.leader(next as usize) == self.name;
                    let required_steady_ms = self.max_header_delay;
                    if is_steady_leader && profile_delay_armed_ms < required_steady_ms {
                        let extra = required_steady_ms - profile_delay_armed_ms;
                        profile_delay_armed_ms = required_steady_ms;
                        profile_timer
                            .as_mut()
                            .reset(Instant::now() + Duration::from_millis(extra));
                        (false, false)
                    } else {
                        waiting_for_profile = false;
                        profile_delay_armed_ms = 0;
                        (true, false)
                    }
                } else {
                    (false, false)
                }
            } else if let Some(profile) = self.proposal_profile.as_ref().filter(|_| eligible) {
                let next = self.round + 1;
                let steady_leader_id = if !self.forced_fallback && next % 2 == 0 {
                    let leader_key = self.committee.leader(next as usize);
                    self.authorities
                        .iter()
                        .position(|k| *k == leader_key)
                        .map(|i| i as u64)
                } else {
                    None
                };
                match profile.action(next, steady_leader_id, self.max_header_delay) {
                    Action::Omit => {
                        info!(
                            "BENCH_PROPOSAL_PROFILE mode={:?} launch_id={} round={} action=omit",
                            profile.mode, profile.launch_id, next
                        );
                        (true, true)
                    }
                    Action::Wait(ms) => {
                        // Keep consuming batch digests and newer parents during the local delay.
                        debug!(
                            "BENCH_PROPOSAL_PROFILE mode={:?} launch_id={} round={} action=delay delay_ms={}",
                            profile.mode, profile.launch_id, next, ms
                        );
                        profile_timer
                            .as_mut()
                            .reset(Instant::now() + Duration::from_millis(ms));
                        waiting_for_profile = true;
                        profile_delay_armed_ms = ms;
                        (false, false)
                    }
                    Action::Propose => (true, false),
                }
            } else {
                (eligible, false)
            };

            if eligible {
                #[cfg(feature = "benchmark")]
                {
                    waiting_for_profile = false;
                    profile_delay_armed_ms = 0;
                }

                // Advance to the next round.
                self.round += 1;
                debug!("Dag moved to round {}", self.round);

                if self.silence_round != self.round {
                    self.prepare_round(self.round).await;
                }
                if self.silent || omit {
                    self.last_parents.clear();
                    self.last_leader = None;
                } else {
                    // Make a new header (payload_size is updated for any remaining queued digests).
                    self.make_header().await;
                }

                // Reschedule the timer.
                let deadline = Instant::now() + Duration::from_millis(self.max_header_delay);
                timer.as_mut().reset(deadline);
            }

            tokio::select! {
                Some((parents, round)) = self.rx_core.recv() => {
                    // Compare the parents' round number with our current round.
                    match round.cmp(&self.round) {
                        Ordering::Greater => {
                            // We accept round bigger than our current round to jump ahead in case we were
                            // late (or just joined the network). Keep any armed profile delay running so
                            // slow proposers still emit at their latest round once the delay expires.
                            self.round = round;
                            self.last_parents = parents;
                            self.prepare_round(round).await;
                        },
                        Ordering::Less => {
                            // Ignore parents from older rounds.
                        },
                        Ordering::Equal => {
                            // The core gives us the parents the first time they are enough to form a quorum.
                            // Then it keeps giving us all the extra parents.
                            self.last_parents.extend(parents)
                        }
                    }

                    // Check whether we can advance to the next round. Note that if we timeout,
                    // we ignore this check and advance anyway. In forced-fallback mode (A3/A5
                    // or BULLSHARK_FAULTS > 0), advance immediately once 2f+1 parents arrive.
                    advance = if self.forced_fallback {
                        true
                    } else {
                        match self.round % 2 {
                            0 => self.update_leader(),
                            _ => self.enough_votes(),
                        }
                    };
                }
                Some((digest, worker_id)) = self.rx_workers.recv() => {
                    self.payload_size += digest.size();
                    self.digests.push((digest, worker_id));
                }
                () = &mut profile_timer, if {
                    #[cfg(feature = "benchmark")]
                    { waiting_for_profile }
                    #[cfg(not(feature = "benchmark"))]
                    { false }
                } => {
                    // Re-evaluated at the top of the loop.
                }
                () = &mut timer, if !timer_expired => {
                    // Nothing to do.
                }
            }
        }
    }
}
