//! A per-install budget for the folder listings of polls.
//!
//! Autodesk counts its limits per APS app, for every install of Synka together: 300 folder
//! listings a minute (see `throttle`). Before this budget one install with two large ACC
//! projects (about 2,150 opened folders) listed at about 340 a minute on its own, and got 429
//! answers every minute (measured 2026-12-04). The budget hands out listing slots per provider,
//! shared by every project of the install, so one install stays at a third of the app's limit.
//!
//! StreamBIM publishes no limits, but asked us about a spike of about 300 requests a second
//! (2026-12-03). Its budget, 2 listings a second per install, keeps any bug or retry storm in
//! the walk far below that.
//!
//! Only the listings of a poll wait for a slot. A folder the user opens in Explorer, a download
//! and an upload never do. A provider without a budget is not slowed down.

use crate::model::Provider;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tokio::time::Instant;

/// ACC folder listings a minute for one install: a third of the app's 300.
pub(crate) const ACC_PER_MIN: u32 = 100;
/// StreamBIM folder listings a minute for one install.
pub(crate) const STREAMBIM_PER_MIN: u32 = 120;
/// Slots that can be used at once after a quiet spell, so a small poll is not slowed down.
const BURST: u32 = 20;

#[derive(Default)]
pub struct Budget(Mutex<HashMap<Provider, Instant>>);

/// The listings a minute one install may make to `provider`, or None when it has no budget.
pub(crate) fn per_min(provider: Provider) -> Option<u32> {
    match provider {
        Provider::Acc => Some(ACC_PER_MIN),
        Provider::StreamBim => Some(STREAMBIM_PER_MIN),
        Provider::Interaxo => None,
    }
}

/// The time between two listing slots of `provider`, or None when it has no budget.
fn interval(provider: Provider) -> Option<Duration> {
    per_min(provider).map(|n| Duration::from_secs(60) / n)
}

impl Budget {
    fn map(&self) -> MutexGuard<'_, HashMap<Provider, Instant>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait for the next listing slot of `provider`. Slots go out in the order they are asked
    /// for, across all projects.
    pub async fn take(&self, provider: Provider) {
        if let Some(slot) = self.slot(provider, Instant::now()) {
            tokio::time::sleep_until(slot).await;
        }
    }

    /// Book the next slot of `provider` at `now`: when it may be used, or None without a budget.
    fn slot(&self, provider: Provider, now: Instant) -> Option<Instant> {
        let every = interval(provider)?;
        // Unused slots of a quiet spell are kept, but no more than BURST of them.
        let earliest = now.checked_sub(every * (BURST - 1)).unwrap_or(now);
        let mut map = self.map();
        let next = map.entry(provider).or_insert(earliest);
        let slot = (*next).max(earliest);
        *next = slot + every;
        Some(slot.max(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acc_gets_a_burst_then_one_slot_per_interval() {
        let budget = Budget::default();
        let now = Instant::now();
        let every = Duration::from_secs(60) / ACC_PER_MIN;
        let slots: Vec<Instant> = (0..BURST + 3)
            .map(|_| budget.slot(Provider::Acc, now).unwrap())
            .collect();
        assert!(
            slots[..BURST as usize].iter().all(|s| *s == now),
            "the burst is used at once"
        );
        assert_eq!(slots[BURST as usize], now + every);
        assert_eq!(slots[BURST as usize + 2], now + every * 3);
    }

    #[test]
    fn a_minute_of_acc_listings_is_the_budget() {
        let budget = Budget::default();
        let now = Instant::now();
        let in_a_minute = (0..1000)
            .map(|_| budget.slot(Provider::Acc, now).unwrap())
            .filter(|s| *s < now + Duration::from_secs(60))
            .count();
        // The burst at once, then one slot every 0.6 s.
        assert_eq!(in_a_minute as u32, BURST + ACC_PER_MIN - 1);
    }

    #[test]
    fn a_quiet_spell_refills_only_the_burst() {
        let budget = Budget::default();
        let now = Instant::now();
        for _ in 0..BURST {
            budget.slot(Provider::Acc, now);
        }
        let later = now + Duration::from_secs(3600);
        let at_once = (0..BURST * 2)
            .map(|_| budget.slot(Provider::Acc, later).unwrap())
            .filter(|s| *s == later)
            .count();
        assert_eq!(at_once as u32, BURST);
    }

    #[test]
    fn streambim_has_its_own_budget_and_interaxo_none() {
        let budget = Budget::default();
        let now = Instant::now();
        for _ in 0..1000 {
            budget.slot(Provider::Acc, now);
        }
        assert_eq!(
            budget.slot(Provider::StreamBim, now),
            Some(now),
            "ACC's queue does not hold StreamBIM up"
        );
        let in_a_minute = (0..1000)
            .map(|_| budget.slot(Provider::StreamBim, now).unwrap())
            .filter(|s| *s < now + Duration::from_secs(60))
            .count();
        // The slot above was the first of them.
        assert_eq!(in_a_minute as u32 + 1, BURST + STREAMBIM_PER_MIN - 1);
        assert_eq!(budget.slot(Provider::Interaxo, now), None);
    }
}
