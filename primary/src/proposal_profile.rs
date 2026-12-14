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
        is_steady_leader: impl FnOnce() -> bool,
        max_header_delay: u64,
    ) -> Action {
        // Every even-round Steady Leader in A3/A5 is delayed by max_header_delay * 2.
        if round % 2 == 0 && is_steady_leader() {
            let steady_delay = max_header_delay.saturating_mul(2);
            return if steady_delay == 0 {
                Action::Propose
            } else {
                Action::Wait(steady_delay)
            };
        }
        if self.delay_ms == 0 {
            return Action::Propose;
        }
        match self.mode {
            Mode::A3 => {
                // A3: f delayed nodes suffer fixed `delay_ms`; remaining nodes suffer 0.
                if self.delayed {
                    Action::Wait(self.delay_ms)
                } else {
                    Action::Propose
                }
            }
            Mode::A5 => {
                // A5: first f nodes (0..f) suffer fixed `delay_ms`; others suffer uniform 0..=delay_ms.
                let fixed_f = (self.committee_size.saturating_sub(1) / 3) as u64;
                if self.launch_id < fixed_f {
                    return Action::Wait(self.delay_ms);
                }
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
    fn steady_leaders_always_wait_double_max_header_delay() {
        for p in &[
            profile(Mode::A3, 0, true),
            profile(Mode::A3, 10, false),
            profile(Mode::A5, 0, true),
            profile(Mode::A5, 10, true),
        ] {
            for round in (2..=32).step_by(2) {
                assert_eq!(p.action(round, || true, 5000), Action::Wait(10_000));
            }
        }
    }

    #[test]
    fn a3_fixed_f_and_a5_fixed_f_plus_uniform_others() {
        let a3_slow = profile(Mode::A3, 0, true);
        let a3_fast = profile(Mode::A3, 6, false);
        for r in 1..=32 {
            assert_eq!(a3_slow.action(r, || false, 5000), Action::Wait(5000));
            assert_eq!(a3_fast.action(r, || false, 5000), Action::Propose);
        }

        // For n=20, f=6 => launch_id 0..6 fixed 5000ms, 6..20 uniform 0..=5000ms.
        for id in 0..6 {
            let p = profile(Mode::A5, id, true);
            for r in 1..=16 {
                assert_eq!(p.action(r, || false, 5000), Action::Wait(5000));
            }
        }
        let mut p_rand = profile(Mode::A5, 6, true);
        let schedule =
            |p: &ProposalProfile| (1..=32).map(|r| p.action(r, || false, 5000)).collect::<Vec<_>>();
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
        assert_eq!(p_rand.action(1, || false, 5000), Action::Propose);
    }
}
