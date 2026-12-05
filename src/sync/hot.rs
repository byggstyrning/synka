//! Per-folder poll tiers, for StreamBIM and ACC.
//!
//! StreamBIM asks clients not to poll hard (docs/specs/streambim-endpoints.md §10.1), and each
//! folder costs a request. ACC allows 300 folder listings a minute for every install of the app
//! together, and one install with two large projects listed more than that on its own (see
//! `budget`). So between full walks a poll lists only the folders where something happened in the
//! last ACTIVE_WINDOW:
//!
//! - the user opened the folder in Explorer, or opened, saved, renamed or deleted something in it;
//! - a poll found a remote change in it.
//!
//! Every populated folder is still listed at least every `full_every`, after "Sync now" and on the
//! first poll after start. It grows with the folder count, so full walks take at most a third of
//! the install's budget for the provider. A remote change in a folder nobody works in shows up
//! within 5 to 60 minutes on StreamBIM (Nobel, about 600 folders: 15) and 15 to 60 on ACC. When a poll finds that an item has left an
//! active folder, it lists the quiet folders too before it applies anything. The item may have
//! moved into one of them, and only a full listing keeps that a move. Otherwise it would be
//! deleted locally and come back as a new item at the next full walk.
//!
//! A StreamBIM project with a `since` cursor lists no folders between full walks: it asks the
//! server what changed since the cursor instead (two requests), and walks in full only the first
//! time and after "Sync now" (`full_wanted`). See `since_poll` in the sync module.
//!
//! An ACC project with a rollup cursor does the same with the folders' `lastModifiedTimeRollup`:
//! one `topFolders` request when nothing changed, and listings only of the populated folders
//! above a change. See `rollup_poll` in the sync module. The tiers above are for a project
//! without a cursor yet.
//!
//! The project's own tier (`interval_secs`) still decides when it polls.

use super::budget;
use super::ACTIVE_WINDOW;
use crate::model::{Pid, Provider};
use crate::store::Store;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::time::Instant;

/// The shortest full walk interval, and StreamBIM's floor (the default tier's 300 s).
pub(crate) const FULL_EVERY: Duration = Duration::from_secs(300);
/// ACC's floor.
const ACC_FULL_MIN: Duration = Duration::from_secs(15 * 60);
/// The longest full walk interval.
const FULL_MAX: Duration = Duration::from_secs(60 * 60);
/// A project that asks what changed (StreamBIM `since`, ACC folder rollups) walks in full only
/// when it has to: the first time, after "Sync now", or when its cursor or top folders no longer
/// fit. No timer: like Dropbox's and OneDrive's cursors and Nextcloud's ETags, the delta is
/// trusted. An hourly net was 96% of an idle install's requests (measured 2026-12-05, 20 h of
/// 0.3.22 with nothing changing). The last full walk is kept in the DB (`full_walk_key`), so a
/// restart does not start one either.
/// The kv key holding when `pid`'s last full walk started (epoch ms).
pub(crate) fn full_walk_key(pid: Pid) -> String {
    format!("full_walk_at:{pid}")
}
/// A poll can come up to 10 % early (jitter). A full walk this close to due is done now, so a
/// project on the 300 s tier lists everything on every poll.
const EARLY: Duration = Duration::from_secs(30);
/// Spots kept per project before the stale ones are dropped.
const PRUNE_AT: usize = 64;

/// True for the providers whose polls list only active folders between full walks.
pub(crate) fn per_folder(provider: Provider) -> bool {
    matches!(provider, Provider::StreamBim | Provider::Acc)
}

/// How often a project of `provider` with `folders` populated folders lists all of them: three
/// times what one full walk takes at the install's budget, between the provider's floor and 60
/// minutes. ACC, 970 folders at 100 a minute: every 29 minutes. StreamBIM, 600 folders at 120 a
/// minute: every 15 minutes.
pub(crate) fn full_every(provider: Provider, folders: usize) -> Duration {
    let floor = match provider {
        Provider::Acc => ACC_FULL_MIN,
        Provider::StreamBim | Provider::Interaxo => FULL_EVERY,
    };
    let Some(per_min) = budget::per_min(provider) else {
        return floor;
    };
    let walk = Duration::from_secs(60) * folders as u32 / per_min;
    (walk * 3).clamp(floor, FULL_MAX.max(floor))
}

/// Where something happened in a project.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Spot {
    /// In this folder: it was opened, or its listing changed.
    Folder(String),
    /// To this item, so in the folder that holds it: a file opened, an item renamed or deleted.
    In(String),
}

#[derive(Default)]
pub(crate) struct Hot {
    spots: HashMap<Pid, HashMap<Spot, Instant>>,
    /// When a walk last listed every populated folder of the project.
    full_at: HashMap<Pid, Instant>,
    /// Projects whose next poll lists every populated folder whatever `full_at` says ("Sync
    /// now", a missing top folder).
    wanted: HashSet<Pid>,
}

impl Hot {
    pub fn touch(&mut self, pid: Pid, spot: Spot, now: Instant) {
        let spots = self.spots.entry(pid).or_default();
        spots.insert(spot, now);
        if spots.len() > PRUNE_AT {
            spots.retain(|_, at| now.saturating_duration_since(*at) < ACTIVE_WINDOW);
        }
    }

    /// The spots of `pid` active within ACTIVE_WINDOW. Older ones are dropped.
    pub fn active(&mut self, pid: Pid, now: Instant) -> Vec<Spot> {
        let Some(spots) = self.spots.get_mut(&pid) else {
            return Vec::new();
        };
        spots.retain(|_, at| now.saturating_duration_since(*at) < ACTIVE_WINDOW);
        let out = spots.keys().cloned().collect();
        if spots.is_empty() {
            self.spots.remove(&pid);
        }
        out
    }

    /// True when the next poll of `pid` must list every populated folder: its last full walk is
    /// `every` old (`full_every`), or there was none.
    pub fn full_due(&self, pid: Pid, now: Instant, every: Duration) -> bool {
        self.wanted.contains(&pid)
            || self
                .full_at
                .get(&pid)
                .is_none_or(|at| now.saturating_duration_since(*at) + EARLY >= every)
    }

    /// A walk that started at `at` listed every populated folder of `pid`.
    pub fn walked_all(&mut self, pid: Pid, at: Instant) {
        self.full_at.insert(pid, at);
        self.wanted.remove(&pid);
    }

    /// After a start: the DB remembers a full walk of `pid`. Kept only when this run knows of
    /// none and none is wanted.
    pub fn remember_walk(&mut self, pid: Pid, now: Instant) {
        if !self.knows_walk(pid) {
            self.full_at.insert(pid, now);
        }
    }

    /// True when a project that asks what changed must walk in full: it never did in this run
    /// (and the DB remembers none), or one is wanted.
    pub fn full_wanted(&self, pid: Pid) -> bool {
        self.wanted.contains(&pid) || !self.full_at.contains_key(&pid)
    }

    /// True when this run knows when `pid` last walked in full, or wants it to.
    pub fn knows_walk(&self, pid: Pid) -> bool {
        self.wanted.contains(&pid) || self.full_at.contains_key(&pid)
    }

    /// The next poll of `pid` lists every populated folder ("Sync now").
    pub fn want_full(&mut self, pid: Pid) {
        self.full_at.remove(&pid);
        self.wanted.insert(pid);
    }

    pub fn forget(&mut self, pid: Pid) {
        self.spots.remove(&pid);
        self.full_at.remove(&pid);
        self.wanted.remove(&pid);
    }
}

/// The folder ids that `spots` point at. An item that is gone points nowhere.
pub(crate) fn folders(store: &Store, pid: Pid, spots: Vec<Spot>) -> Result<HashSet<String>> {
    let mut out = HashSet::new();
    for spot in spots {
        match spot {
            Spot::Folder(id) => {
                out.insert(id);
            }
            Spot::In(id) => {
                if let Some(parent) = store.item(pid, &id)?.and_then(|it| it.parent) {
                    out.insert(parent);
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(id: &str) -> Spot {
        Spot::Folder(id.into())
    }

    #[test]
    fn spots_stay_active_for_the_active_window() {
        let mut hot = Hot::default();
        let t0 = Instant::now();
        hot.touch(1, f("7"), t0);
        hot.touch(1, Spot::In("d12".into()), t0 + Duration::from_secs(300));
        hot.touch(2, f("9"), t0);
        let mut at_9_min = hot.active(1, t0 + Duration::from_secs(9 * 60));
        at_9_min.sort_by_key(|s| format!("{s:?}"));
        assert_eq!(at_9_min, [f("7"), Spot::In("d12".into())]);
        assert_eq!(
            hot.active(1, t0 + ACTIVE_WINDOW),
            [Spot::In("d12".into())],
            "the folder opened ten minutes ago is quiet"
        );
        assert!(hot.active(1, t0 + 2 * ACTIVE_WINDOW).is_empty());
        assert!(
            !hot.spots.contains_key(&1),
            "a project with no spots is dropped"
        );
        assert_eq!(hot.active(2, t0), [f("9")], "projects are kept apart");
    }

    #[test]
    fn many_spots_drop_the_stale_ones() {
        let mut hot = Hot::default();
        let t0 = Instant::now();
        for i in 0..PRUNE_AT {
            hot.touch(1, f(&i.to_string()), t0);
        }
        hot.touch(1, f("new"), t0 + ACTIVE_WINDOW);
        assert_eq!(hot.spots[&1].len(), 1);
    }

    #[test]
    fn a_full_walk_is_due_every_five_minutes_and_after_sync_now() {
        let mut hot = Hot::default();
        let t0 = Instant::now();
        assert!(hot.full_due(1, t0, FULL_EVERY), "the first poll lists everything");
        hot.walked_all(1, t0);
        for s in [0, 30, 120, 269] {
            assert!(!hot.full_due(1, t0 + Duration::from_secs(s), FULL_EVERY), "{s} s");
        }
        // The 300 s tier comes up to 30 s early and still lists everything.
        assert!(hot.full_due(1, t0 + Duration::from_secs(270), FULL_EVERY));
        assert!(hot.full_due(1, t0 + FULL_EVERY, FULL_EVERY));
        assert!(hot.full_due(2, t0, FULL_EVERY), "another project has its own walk");
        hot.want_full(1);
        assert!(hot.full_due(1, t0, FULL_EVERY));
        hot.walked_all(1, t0);
        hot.touch(1, f("7"), t0);
        hot.forget(1);
        assert!(hot.full_due(1, t0, FULL_EVERY));
        assert!(hot.active(1, t0).is_empty());
    }

    #[test]
    fn streambim_and_acc_have_per_folder_tiers() {
        assert!(per_folder(Provider::StreamBim));
        assert!(per_folder(Provider::Acc));
        assert!(!per_folder(Provider::Interaxo));
    }

    #[test]
    fn an_acc_full_walk_interval_grows_with_its_folders() {
        let min = |m: u64| Duration::from_secs(m * 60);
        assert_eq!(full_every(Provider::StreamBim, 9), FULL_EVERY, "StreamBIM's floor");
        assert_eq!(full_every(Provider::StreamBim, 600), min(15), "Nobel");
        assert_eq!(full_every(Provider::StreamBim, 20_000), min(60));
        assert_eq!(full_every(Provider::Interaxo, 600), FULL_EVERY);
        assert_eq!(full_every(Provider::Acc, 7), min(15), "a small project: the floor");
        // 973 folders take 9.7 minutes at 100 a minute; three times that.
        let opera = full_every(Provider::Acc, 973);
        assert!(opera > min(29) && opera < min(30), "{opera:?}");
        assert_eq!(full_every(Provider::Acc, 20_000), min(60), "the ceiling");
    }
}
