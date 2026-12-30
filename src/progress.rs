use crate::twitch_gql::{ChannelDropCampaign, Inventory};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

#[derive(Debug, PartialEq, Copy, Clone)]
pub enum Action {
    Diagnose,
    Rotate,
    Reconnect,
    Restart,
    Notify,
}

#[derive(Default)]
struct Counter {
    minutes: i32,
    earned: HashSet<String>,
    stalled: Duration,
    stage: usize,
    retry_at: u64,
}

impl Counter {
    fn advance(&mut self, minutes: i32, drops: impl Iterator<Item = String>) -> bool {
        let before = self.earned.len();
        self.earned.extend(drops);
        if minutes <= self.minutes && self.earned.len() == before {
            return false;
        }
        self.minutes = minutes.max(self.minutes);
        self.stalled = Duration::ZERO;
        self.stage = 0;
        self.retry_at = 0;
        true
    }

    fn due(&self, minutes: u64) -> Option<Action> {
        use Action::*;
        let (threshold, action) = match self.stage {
            0 => (5, Diagnose),
            1 => (10, Rotate),
            2 => (15, Reconnect),
            3 => (20, Restart),
            4 => (30, Notify),
            _ => (self.retry_at, Reconnect),
        };
        (minutes >= threshold).then_some(action)
    }

    fn acted(&mut self, minutes: u64) {
        self.stage += 1;
        if self.stage >= 5 {
            self.retry_at = minutes + (15 << (self.stage - 5).min(2));
        }
    }
}

#[derive(Default)]
pub struct Watchdog {
    counters: HashMap<String, Counter>,
    watching: HashSet<String>,
    pub elapsed: Duration,
}

impl Watchdog {
    pub fn start(&mut self, campaigns: &[ChannelDropCampaign]) {
        self.watching.clear();
        self.watching.extend(campaigns.iter().map(|c| c.id.clone()));
    }

    pub fn observe(
        &mut self,
        inv: &Inventory,
        completed: &HashSet<String>,
        live: &[ChannelDropCampaign],
        login: &str,
    ) -> Option<(Action, String, u64)> {
        let elapsed = std::mem::take(&mut self.elapsed);
        let mut growing = false;
        let mut pending = Vec::new();
        for p in &inv.campaigns {
            let counter = self.counters.entry(p.campaign_id.clone()).or_default();
            let grew = counter.advance(
                p.campaign_watched,
                p.earned_drops.iter().filter_map(|d| d.drop_id.clone()),
            );
            if !self.watching.contains(&p.campaign_id)
                || elapsed.is_zero()
                || p.allowed_channels
                    .as_ref()
                    .is_some_and(|names| !names.iter().any(|s| s == login))
            {
                continue;
            }
            let Some(c) = live.iter().find(|c| c.id == p.campaign_id) else {
                continue;
            };
            if grew {
                growing = true;
                tracing::debug!(
                    "Campaign {} advanced to {}/{}",
                    c.id,
                    p.campaign_watched,
                    p.campaign_total
                );
            } else if !completed.contains(&c.id) {
                counter.stalled += elapsed;
                // A healthy parallel campaign can report the same minute twice.
                growing |= counter.minutes > 0 && counter.stalled < Duration::from_secs(120);
                let minutes = counter.stalled.as_secs() / 60;
                if let Some(action) = counter.due(minutes.saturating_sub(c.mixed_watch_minutes)) {
                    pending.push((action, c.id.clone(), minutes, c.mixed_watch_minutes));
                }
            }
        }
        if growing {
            return None;
        }
        let &(action, ref id, minutes, _) = pending.iter().max_by_key(|a| a.2)?;
        let result = (action, id.clone(), minutes);
        for (other, id, time, grace) in pending {
            if other == action {
                self.counters.get_mut(&id).unwrap().acted(time - grace);
            }
        }
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_schedule_and_high_water_mark() {
        let mut c = Counter::default();
        assert!(c.advance(559, std::iter::empty()));
        for (minute, action) in [
            (5, Action::Diagnose),
            (10, Action::Rotate),
            (15, Action::Reconnect),
            (20, Action::Restart),
            (30, Action::Notify),
            (45, Action::Reconnect),
            (75, Action::Reconnect),
            (135, Action::Reconnect),
            (195, Action::Reconnect),
        ] {
            assert_eq!(c.due(minute - 1), None);
            assert_eq!(c.due(minute), Some(action));
            c.acted(minute);
            assert!(!c.advance(558, std::iter::empty()));
            assert!(!c.advance(559, std::iter::empty()));
        }
        assert!(c.advance(560, std::iter::empty()));
        assert_eq!(c.due(5), Some(Action::Diagnose));
        c.acted(5);
        assert!(c.advance(560, std::iter::once("reward".into())));
        assert!(!c.advance(560, std::iter::once("reward".into())));
        assert_eq!(c.due(5), Some(Action::Diagnose));
    }
}
