use ed25519_dalek::{Digest as _, Sha512};
use serde::Deserialize;
use std::{convert::TryInto, env};

#[derive(Debug, Deserialize, PartialEq)]
pub(super) enum Mode {
    A3,
    A5,
}

/// Per-process settings from the benchmark launcher. IDs refer to launch order,
/// so the timing samples do not depend on freshly generated signing keys.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProposalProfile {
    pub mode: Mode,
    pub launch_id: u64,
    seed: u64,
    delay_ms: u64,
    delayed: bool,
    #[serde(skip)]
    committee_size: usize,
}

#[derive(Debug, PartialEq)]
pub(super) enum Action {
    Propose,
    Wait(u64),
    #[allow(dead_code)]
    Omit,
}

impl ProposalProfile {
    pub fn from_env(committee_size: usize, legacy_faults: usize) -> Option<Self> {
        let value = match env::var("BULLSHARK_BENCH_PROPOSAL_PROFILE") {
            Ok(value) if value.is_empty() => return None,
            Ok(value) => value,
            Err(env::VarError::NotPresent) => return None,
            Err(error) => panic!("Invalid benchmark proposal profile: {}", error),
        };
        let profile = Self::parse(&value, committee_size, legacy_faults)
            .unwrap_or_else(|message| panic!("Invalid benchmark proposal profile: {}", message));
        Some(profile)
    }

    pub fn parse(value: &str, committee_size: usize, legacy_faults: usize) -> Result<Self, String> {
        let mut profile: Self = serde_json::from_str(value).map_err(|err| err.to_string())?;
        if legacy_faults != 0 {
            return Err("A3/A5 require BULLSHARK_FAULTS=0".into());
        }
        if profile.launch_id >= committee_size as u64 {
            return Err("launch_id must be in the committee".into());
        }
        if profile.mode == Mode::A5 && !profile.delayed {
            return Err("A5 requires every proposer to participate".into());
        }
        if profile.delay_ms > 86_400_000 {
            return Err("delay_ms exceeds one day".into());
        }
        profile.committee_size = committee_size;
        Ok(profile)
    }

    pub fn action(
        &self,
        round: u64,
        steady_leader_launch_id: Option<u64>,
        max_header_delay: u64,
    ) -> Action {
        let f = (self.committee_size.saturating_sub(1) / 3) as u64;
        // Strict per-round budget of exactly `f` fixed-delay nodes:
        // - Even rounds: Steady Leader waits `max_header_delay`, plus `f - 1` fixed nodes `0..(f-1)`
        //   (or `0..f` when the Steady Leader is already in `0..(f-1)`).
        // - Odd rounds: fixed nodes `0..f` wait `delay_ms`.
        if let Some(leader_id) = steady_leader_launch_id.filter(|_| round % 2 == 0) {
            if self.launch_id == leader_id {
                return if max_header_delay == 0 {
                    Action::Propose
                } else {
                    Action::Wait(max_header_delay)
                };
            }
            let in_fixed_slow = if f == 0 {
                false
            } else if leader_id < f - 1 {
                self.launch_id < f
            } else {
                self.launch_id < f - 1
            };
            if in_fixed_slow {
                return if self.delay_ms == 0 {
                    Action::Propose
                } else {
                    Action::Wait(self.delay_ms)
                };
            }
        } else if self.launch_id < f {
            return if self.delay_ms == 0 {
                Action::Propose
            } else {
                Action::Wait(self.delay_ms)
            };
        }

        if self.delay_ms == 0 {
            return Action::Propose;
        }
        match self.mode {
            Mode::A3 => Action::Propose,
            Mode::A5 => {
                // Remaining `n - f` nodes in A5 suffer uniform random delay 0..=delay_ms.
                let mut hasher = Sha512::new();
                hasher.update(b"local-proposal-delay-v1");
                hasher.update(self.seed.to_le_bytes());
                hasher.update(self.launch_id.to_le_bytes());
                hasher.update(round.to_le_bytes());
                let sample = u64::from_le_bytes(hasher.finalize()[..8].try_into().unwrap());
                match sample % (self.delay_ms + 1) {
                    0 => Action::Propose,
                    delay => Action::Wait(delay),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(mode: Mode, launch_id: u64, delayed: bool) -> ProposalProfile {
        ProposalProfile {
            mode,
            seed: 1,
            launch_id,
            delay_ms: 5000,
            delayed,
            committee_size: 20,
        }
    }

    #[test]
    fn exact_f_budget_every_round_and_steady_leader_waits_max_header_delay() {
        // For n=20, f=6: every round has strictly 6 fixed-delay nodes (5000ms).
        for mode in [Mode::A3, Mode::A5] {
            // Odd round: 0..6 fixed 5000ms.
            let odd_fixed: Vec<u64> = (0..20)
                .filter(|&id| {
                    let p = profile(
                        if mode == Mode::A3 { Mode::A3 } else { Mode::A5 },
                        id,
                        true,
                    );
                    p.action(3, None, 5000) == Action::Wait(5000)
                })
                .collect();
            if mode == Mode::A3 {
                assert_eq!(odd_fixed, vec![0, 1, 2, 3, 4, 5]);
            } else {
                for id in 0..6 {
                    assert!(odd_fixed.contains(&id));
                }
            }

            // Even round with steady leader inside 0..5 (e.g. leader=2) -> fixed set is 0..6.
            let even_in_fixed: Vec<u64> = (0..20)
                .filter(|&id| {
                    let p = profile(
                        if mode == Mode::A3 { Mode::A3 } else { Mode::A5 },
                        id,
                        true,
                    );
                    p.action(2, Some(2), 5000) == Action::Wait(5000)
                })
                .collect();
            if mode == Mode::A3 {
                assert_eq!(even_in_fixed, vec![0, 1, 2, 3, 4, 5]);
            } else {
                for id in 0..6 {
                    assert!(even_in_fixed.contains(&id));
                }
            }

            // Even round with steady leader outside 0..5 (e.g. leader=12) -> fixed set is 0..5 U {12}.
            let even_out_fixed: Vec<u64> = (0..20)
                .filter(|&id| {
                    let p = profile(
                        if mode == Mode::A3 { Mode::A3 } else { Mode::A5 },
                        id,
                        true,
                    );
                    p.action(4, Some(12), 5000) == Action::Wait(5000)
                })
                .collect();
            if mode == Mode::A3 {
                assert_eq!(even_out_fixed, vec![0, 1, 2, 3, 4, 12]);
            } else {
                for id in [0, 1, 2, 3, 4, 12] {
                    assert!(even_out_fixed.contains(&id));
                }
            }

            // Steady leader always uses max_header_delay (distinct from delay_ms if different).
            let p_leader = profile(
                if mode == Mode::A3 { Mode::A3 } else { Mode::A5 },
                12,
                true,
            );
            assert_eq!(p_leader.action(4, Some(12), 4321), Action::Wait(4321));

            // Pure fallback (DAG-Rider, steady_leader_launch_id=None) on EVEN round delays 0..6.
            let pure_fb_even: Vec<u64> = (0..20)
                .filter(|&id| {
                    let p = profile(
                        if mode == Mode::A3 { Mode::A3 } else { Mode::A5 },
                        id,
                        true,
                    );
                    p.action(4, None, 5000) == Action::Wait(5000)
                })
                .collect();
            if mode == Mode::A3 {
                assert_eq!(pure_fb_even, vec![0, 1, 2, 3, 4, 5]);
            } else {
                for id in 0..6 {
                    assert!(pure_fb_even.contains(&id));
                }
            }
        }
    }

    #[test]
    fn a5_non_fixed_nodes_are_deterministic_uniform_and_seed_sensitive() {
        let mut p_rand = profile(Mode::A5, 6, true);
        let schedule = |p: &ProposalProfile| {
            (1..=32)
                .map(|r| p.action(r, Some(19), 5000))
                .collect::<Vec<_>>()
        };
        let first = schedule(&p_rand);
        assert_eq!(first, schedule(&p_rand));
        assert!(first
            .iter()
            .all(|a| matches!(a, Action::Propose | Action::Wait(1..=5000))));
        assert!(first.windows(2).any(|v| v[0] != v[1]));
        p_rand.seed += 1;
        assert_ne!(first, schedule(&p_rand));
        p_rand.seed -= 1;
        p_rand.launch_id += 1;
        assert_ne!(first, schedule(&p_rand));
        p_rand.delay_ms = 0;
        assert_eq!(p_rand.action(1, None, 5000), Action::Propose);
    }
}
