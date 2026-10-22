//! Bounded parallel execution for `upgrade`: up to [`MAX_THREADS`] tools at
//! once, with tools that share a package manager queued in one serial lane.

use anyhow::{Context, Result};
use rayon::prelude::*;

/// Upper bound on concurrently running tools.
pub const MAX_THREADS: usize = 6;

/// Run `f` over `items` and return the results in input order.
///
/// Items whose `lane` is `Some(k)` run one at a time, in input order, with
/// every other item of lane `k`; `None` items each run on their own. While
/// more than one lane exists, each item announces itself with a live
/// `started <label>` line, and its `step!`/`detail!`/log lines are captured
/// and flushed to stderr as one block when it finishes, so concurrent items
/// never interleave. A single lane runs inline with live output.
///
/// `on_done(index, &result)` runs on the CALLING thread as each item finishes
/// (completion order), e.g. to persist it right away. Its first error stops
/// further `on_done` calls; the remaining items still finish, then `run`
/// returns that error.
pub fn run<T, R, K>(
    items: &[T],
    lane: impl Fn(&T) -> Option<K>,
    label: impl Fn(&T) -> String + Sync,
    f: impl Fn(&T) -> R + Sync,
    mut on_done: impl FnMut(usize, &R) -> Result<()>,
) -> Result<Vec<R>>
where
    T: Sync,
    R: Send,
    K: PartialEq,
{
    let lanes = group_lanes(items, lane);
    let mut slots: Vec<Option<R>> = items.iter().map(|_| None).collect();
    let mut failed: Option<anyhow::Error> = None;
    let mut deliver = |i: usize, r: R| {
        if failed.is_none() {
            if let Err(e) = on_done(i, &r) {
                failed = Some(e);
            }
        }
        slots[i] = Some(r);
    };
    if lanes.len() <= 1 {
        for (i, item) in items.iter().enumerate() {
            deliver(i, f(item));
        }
    } else {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(lanes.len().min(MAX_THREADS))
            .build()
            .context("starting the upgrade thread pool")?;
        let (tx, rx) = std::sync::mpsc::channel::<(usize, R)>();
        std::thread::scope(|s| {
            // The pool blocks its caller, so drive it from a helper thread and
            // keep this one free to receive results as they land.
            s.spawn(|| {
                pool.install(|| {
                    lanes
                        .par_iter()
                        // One lane per task: items block on network/subprocesses,
                        // so never let rayon batch two lanes onto one leaf.
                        .with_max_len(1)
                        .for_each(|idxs| {
                            for &i in idxs {
                                crate::progress::emit_live(&format!(
                                    "==> started {}",
                                    label(&items[i])
                                ));
                                let (r, log) = crate::progress::capture(|| f(&items[i]));
                                crate::progress::flush_block(&log);
                                // The receiver lives until every sender is gone.
                                let _ = tx.send((i, r));
                            }
                        })
                });
                drop(tx);
            });
            for (i, r) in rx {
                deliver(i, r);
            }
        });
    }
    if let Some(e) = failed {
        return Err(e);
    }
    Ok(slots.into_iter().map(|r| r.expect("every item ran")).collect())
}

/// Group item indices into lanes: one per distinct `Some` key (input order
/// kept within a lane), one per `None` item. Serial lanes come first so the
/// longest queues start earliest.
fn group_lanes<T, K: PartialEq>(items: &[T], lane: impl Fn(&T) -> Option<K>) -> Vec<Vec<usize>> {
    let mut keyed: Vec<(K, Vec<usize>)> = Vec::new();
    let mut solo: Vec<Vec<usize>> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        match lane(item) {
            Some(k) => match keyed.iter_mut().find(|(lk, _)| *lk == k) {
                Some((_, idxs)) => idxs.push(i),
                None => keyed.push((k, vec![i])),
            },
            None => solo.push(vec![i]),
        }
    }
    keyed.into_iter().map(|(_, idxs)| idxs).chain(solo).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    #[test]
    fn group_lanes_queues_same_key_and_isolates_none() {
        let items = ["npm1", "gh1", "cargo1", "npm2", "gh2", "cargo2"];
        let lanes = group_lanes(&items, |s| {
            (!s.starts_with("gh")).then(|| s.trim_end_matches(char::is_numeric).to_string())
        });
        assert_eq!(lanes, vec![vec![0, 3], vec![2, 5], vec![1], vec![4]]);
    }

    /// Concurrency is capped at MAX_THREADS, a lane never overlaps itself, and
    /// results come back in input order.
    #[test]
    fn run_caps_threads_serializes_lanes_and_keeps_order() {
        let items: Vec<usize> = (0..20).collect();
        // Items 0..4 share lane "npm", 4..8 lane "cargo", the rest are solo.
        let lane = |i: &usize| match *i {
            0..=3 => Some("npm"),
            4..=7 => Some("cargo"),
            _ => None,
        };
        let running = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let lane_busy = [AtomicUsize::new(0), AtomicUsize::new(0)];
        let lane_peak = [AtomicUsize::new(0), AtomicUsize::new(0)];
        let lane_order = Mutex::new(Vec::new());
        let main_tid = std::thread::current().id();
        let mut done_order = Vec::new();
        let out = run(&items, lane, |i| i.to_string(), |&i| {
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            let l = (i < 8).then_some(i / 4);
            if let Some(l) = l {
                let b = lane_busy[l].fetch_add(1, Ordering::SeqCst) + 1;
                lane_peak[l].fetch_max(b, Ordering::SeqCst);
                lane_order.lock().unwrap().push(i);
            }
            std::thread::sleep(Duration::from_millis(20));
            if let Some(l) = l {
                lane_busy[l].fetch_sub(1, Ordering::SeqCst);
            }
            running.fetch_sub(1, Ordering::SeqCst);
            i * 10
        }, |i, r| {
            // Results reach the caller's thread one at a time, as they finish.
            assert_eq!(std::thread::current().id(), main_tid);
            assert_eq!(*r, i * 10);
            done_order.push(i);
            Ok(())
        })
        .unwrap();
        done_order.sort();
        assert_eq!(done_order, items);
        assert_eq!(out, items.iter().map(|i| i * 10).collect::<Vec<_>>());
        let peak = peak.load(Ordering::SeqCst);
        assert!(peak <= MAX_THREADS, "peak {peak}");
        assert!(peak > 1, "nothing ran in parallel");
        assert_eq!(lane_peak[0].load(Ordering::SeqCst), 1);
        assert_eq!(lane_peak[1].load(Ordering::SeqCst), 1);
        // Within a lane, input order is kept.
        let order = lane_order.into_inner().unwrap();
        let npm: Vec<_> = order.iter().filter(|&&i| i < 4).copied().collect();
        let cargo: Vec<_> = order.iter().filter(|&&i| (4..8).contains(&i)).copied().collect();
        assert_eq!(npm, vec![0, 1, 2, 3]);
        assert_eq!(cargo, vec![4, 5, 6, 7]);
    }

    #[test]
    fn single_lane_runs_inline_in_order() {
        let items = [1, 2, 3];
        let tid = std::thread::current().id();
        let mut seen = Vec::new();
        let out = run(&items, |_| Some(()), |i| i.to_string(), |&i| {
            assert_eq!(std::thread::current().id(), tid);
            i + 1
        }, |i, _| {
            seen.push(i);
            Ok(())
        })
        .unwrap();
        assert_eq!(out, vec![2, 3, 4]);
        assert_eq!(seen, vec![0, 1, 2]);
    }

    /// A failing `on_done` stops later callbacks but every item still runs,
    /// and `run` surfaces that first error.
    #[test]
    fn on_done_error_is_returned_after_all_items_finish() {
        let items: Vec<usize> = (0..8).collect();
        let ran = AtomicUsize::new(0);
        let mut calls = 0;
        let err = run(&items, |_| None::<()>, |i| i.to_string(), |_| {
            ran.fetch_add(1, Ordering::SeqCst);
        }, |_, _| {
            calls += 1;
            anyhow::bail!("disk full")
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "disk full");
        assert_eq!(calls, 1);
        assert_eq!(ran.load(Ordering::SeqCst), 8);
    }
}
