//! Epoch-based directory group commit for newly published index records.
//!
//! When a new `<id>.json` is atomically renamed into `tasks/`, POSIX / APFS
//! requires syncing the parent directory so the directory entry itself survives
//! sudden power loss (process crashes are already covered once `rename(2)`
//! returns into the OS page cache).
//!
//! Under concurrent publishes into the same directory, independent per-caller
//! `dir.sync_all()` calls serialize against each other on the filesystem's
//! flush barrier. [`DirSyncer`] coalesces concurrent directory syncs without
//! weakening per-caller durability:
//!
//! - Every publisher receives an epoch *after* its own `rename(2)` succeeds.
//! - A leader snapshots `flush_up_to = renamed_epoch` *before* opening and
//!   syncing the directory, then opens `dir` fresh (never caching a stale
//!   directory fd across path replacements) and runs `sync_all()`.
//! - A publisher returns only once a directory sync that started strictly
//!   *after* its own rename has completed.
//! - Single-publisher traffic (`preparing == 0`) incurs zero coalescing wait;
//!   when sibling publishers are actively preparing/renaming, the leader waits
//!   briefly (at most [`COALESCE_WINDOW`], waking immediately when `preparing`
//!   reaches zero) so concurrent publishes share one directory flush.
//! - If opening or syncing the directory fails after `rename(2)` has already
//!   made `<id>.json` visible on disk, the error is logged without rolling back
//!   publication (which would contradict disk on restart) and without deadlocking
//!   waiting followers; `durable_epoch` is not advanced on failure.

use std::{
    fs, io,
    path::Path,
    sync::{Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// Upper bound a leader waits for sibling publishers that are already inside
/// `persist(sync_dir=true)` before starting a shared directory `sync_all()`.
/// Single-publisher traffic (`preparing == 0`) never waits.
const COALESCE_WINDOW: Duration = Duration::from_millis(3);

/// Coordinates directory `sync_all()` calls across concurrent index publishers.
pub(super) struct DirSyncer {
    coalesce_window: Duration,
    state: Mutex<DirSyncState>,
    ready: Condvar,
}

#[derive(Default)]
struct DirSyncState {
    /// Publishers currently between entering `persist(sync_dir=true)` and
    /// finishing `rename(2)`.
    preparing: usize,
    /// Monotonic epoch assigned immediately after each successful `rename(2)`.
    renamed_epoch: u64,
    /// Highest epoch covered by a directory sync attempt that started after
    /// that epoch's rename and has finished (whether `Ok` or logged `Err`).
    completed_epoch: u64,
    /// Highest epoch covered by a *successful* directory `sync_all()`.
    durable_epoch: u64,
    /// True while one leader is executing `open(dir)` + `sync_all()`.
    syncing: bool,
}

/// RAII tracker for a publisher between entering `persist(sync_dir=true)` and
/// completing `rename(2)`. Decrements `preparing` and wakes any waiting leader
/// even on early write/rename failure or panic.
pub(super) struct PrepareGuard<'a> {
    syncer: &'a DirSyncer,
    active: bool,
}

impl PrepareGuard<'_> {
    /// Marks `rename(2)` complete, atomically decrementing `preparing`,
    /// minting the caller's post-rename epoch, and waking waiting leaders.
    pub(super) fn finish_rename(mut self) -> u64 {
        self.active = false;
        let mut state = self.syncer.lock();
        state.preparing = state.preparing.saturating_sub(1);
        state.renamed_epoch += 1;
        let epoch = state.renamed_epoch;
        self.syncer.ready.notify_all();
        epoch
    }
}

impl Drop for PrepareGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.syncer.lock();
            state.preparing = state.preparing.saturating_sub(1);
            self.syncer.ready.notify_all();
        }
    }
}

/// Ensures `syncing` is cleared and waiters are woken even if a sync callback
/// panics.
struct LeaderGuard<'a> {
    syncer: &'a DirSyncer,
    flush_up_to: u64,
    finished: bool,
}

impl LeaderGuard<'_> {
    fn complete(mut self, succeeded: bool) {
        self.finished = true;
        let mut state = self.syncer.lock();
        state.syncing = false;
        state.completed_epoch = state.completed_epoch.max(self.flush_up_to);
        if succeeded {
            state.durable_epoch = state.durable_epoch.max(self.flush_up_to);
        }
        self.syncer.ready.notify_all();
    }
}

impl Drop for LeaderGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let mut state = self.syncer.lock();
            // Do NOT advance `completed_epoch` on unwind: the directory sync
            // never finished, so any coalesced follower waiting on
            // `epoch <= flush_up_to` must wake, take over leadership, and run
            // its own post-rename sync attempt.
            state.syncing = false;
            self.syncer.ready.notify_all();
        }
    }
}

impl Default for DirSyncer {
    fn default() -> Self {
        Self::with_window(COALESCE_WINDOW)
    }
}

impl DirSyncer {
    pub(super) fn with_window(coalesce_window: Duration) -> Self {
        Self {
            coalesce_window,
            state: Mutex::new(DirSyncState::default()),
            ready: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, DirSyncState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Registers an in-flight publish before temp-file creation/write/rename.
    pub(super) fn begin_prepare(&self) -> PrepareGuard<'_> {
        let mut state = self.lock();
        state.preparing += 1;
        PrepareGuard {
            syncer: self,
            active: true,
        }
    }

    /// Waits until a directory `sync_all()` that started strictly after `epoch`
    /// has completed. Best-effort after `rename(2)`: failures are logged rather
    /// than failing back to "unpublished", because `<id>.json` is already
    /// visible on disk.
    pub(super) fn sync(&self, dir: &Path, epoch: u64) {
        self.sync_with(dir, epoch, sync_dir_once);
    }

    /// Core group-commit implementation parameterized by the directory sync
    /// operation for deterministic fault injection and ordering tests.
    pub(super) fn sync_with<F>(&self, dir: &Path, epoch: u64, sync_op: F)
    where
        F: FnOnce(&Path) -> io::Result<()>,
    {
        let mut waited_for_peers = false;
        let mut sync_op = Some(sync_op);

        loop {
            let flush_up_to = {
                let mut state = self.lock();
                if state.completed_epoch >= epoch {
                    return;
                }
                if state.syncing {
                    let _state = self
                        .ready
                        .wait_while(state, |s| s.syncing && s.completed_epoch < epoch)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    continue;
                }
                if !waited_for_peers && state.preparing > 0 && !self.coalesce_window.is_zero() {
                    waited_for_peers = true;
                    let deadline = Instant::now() + self.coalesce_window;
                    while state.preparing > 0 && !state.syncing && state.completed_epoch < epoch {
                        let Some(remaining) = deadline.checked_duration_since(Instant::now())
                        else {
                            break;
                        };
                        if remaining.is_zero() {
                            break;
                        }
                        let (next, timeout) = self
                            .ready
                            .wait_timeout(state, remaining)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        state = next;
                        if timeout.timed_out() {
                            break;
                        }
                    }
                    continue;
                }
                // Snapshot the highest epoch already renamed *before* opening
                // and syncing `dir`, so every covered entry exists prior to the
                // sync barrier.
                let flush_up_to = state.renamed_epoch;
                state.syncing = true;
                flush_up_to
            };

            let guard = LeaderGuard {
                syncer: self,
                flush_up_to,
                finished: false,
            };
            let op = sync_op
                .take()
                .expect("a caller becomes leader at most once per sync()");
            let outcome = op(dir);
            let succeeded = match outcome {
                Ok(()) => true,
                Err(error) => {
                    eprintln!("basis-a2a: sync index directory {}: {error}", dir.display());
                    false
                }
            };
            guard.complete(succeeded);
            return;
        }
    }

    #[cfg(test)]
    pub(super) fn snapshot(&self) -> (usize, u64, u64, u64) {
        let s = self.lock();
        (
            s.preparing,
            s.renamed_epoch,
            s.completed_epoch,
            s.durable_epoch,
        )
    }
}

fn sync_dir_once(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn single_publisher_has_zero_coalescing_wait_and_advances_durable_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let syncer = DirSyncer::with_window(Duration::from_secs(5));
        let start = Instant::now();
        let guard = syncer.begin_prepare();
        let epoch = guard.finish_rename();
        let calls = AtomicUsize::new(0);
        syncer.sync_with(dir.path(), epoch, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "single publisher must not wait for coalescing window"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(syncer.snapshot(), (0, 1, 1, 1));
    }

    #[test]
    fn concurrent_publishers_coalesce_and_every_rename_precedes_its_sync() {
        const N: usize = 6;
        let dir = tempfile::tempdir().unwrap();
        let syncer = Arc::new(DirSyncer::with_window(Duration::from_secs(2)));
        let entered = Arc::new(Barrier::new(N));
        let renamed_count = Arc::new(AtomicUsize::new(0));
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_started_at = Arc::new(Mutex::new(Vec::<usize>::new()));

        let mut handles = Vec::new();
        for i in 0..N {
            let syncer = Arc::clone(&syncer);
            let entered = Arc::clone(&entered);
            let renamed_count = Arc::clone(&renamed_count);
            let sync_calls = Arc::clone(&sync_calls);
            let sync_started_at = Arc::clone(&sync_started_at);
            let path = dir.path().to_path_buf();
            handles.push(std::thread::spawn(move || {
                let guard = syncer.begin_prepare();
                entered.wait();
                // Stagger renames slightly while all N are registered as preparing.
                if i > 0 {
                    std::thread::sleep(Duration::from_millis(2 * i as u64));
                }
                let my_rename_order = renamed_count.fetch_add(1, Ordering::SeqCst) + 1;
                let epoch = guard.finish_rename();
                syncer.sync_with(&path, epoch, |_| {
                    let seen = renamed_count.load(Ordering::SeqCst);
                    sync_started_at.lock().unwrap().push(seen);
                    sync_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                });
                (epoch, my_rename_order)
            }));
        }
        for h in handles {
            let (epoch, _) = h.join().unwrap();
            assert!(epoch >= 1 && epoch <= N as u64);
        }

        // All N publishers arrived inside the window and should coalesce into 1 sync.
        assert_eq!(sync_calls.load(Ordering::SeqCst), 1);
        assert_eq!(*sync_started_at.lock().unwrap(), vec![N]);
        assert_eq!(syncer.snapshot(), (0, N as u64, N as u64, N as u64));
    }

    #[test]
    fn failed_prepare_unblocks_waiting_leader_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let syncer = Arc::new(DirSyncer::with_window(Duration::from_secs(5)));
        let both_preparing = Arc::new(Barrier::new(2));

        let s1 = Arc::clone(&syncer);
        let b1 = Arc::clone(&both_preparing);
        let p1 = dir.path().to_path_buf();
        let leader = std::thread::spawn(move || {
            let guard = s1.begin_prepare();
            b1.wait();
            let epoch = guard.finish_rename();
            let t0 = Instant::now();
            s1.sync_with(&p1, epoch, |_| Ok(()));
            t0.elapsed()
        });

        let s2 = Arc::clone(&syncer);
        let b2 = Arc::clone(&both_preparing);
        let failing = std::thread::spawn(move || {
            let guard = s2.begin_prepare();
            b2.wait();
            std::thread::sleep(Duration::from_millis(10));
            // Simulate write or rename error: drop without finish_rename().
            drop(guard);
        });

        failing.join().unwrap();
        let elapsed = leader.join().unwrap();
        assert!(
            elapsed < Duration::from_secs(1),
            "dropping PrepareGuard must wake leader promptly, took {elapsed:?}"
        );
        assert_eq!(syncer.snapshot(), (0, 1, 1, 1));
    }

    #[test]
    fn dir_sync_failure_wakes_followers_without_advancing_durable_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let syncer = Arc::new(DirSyncer::with_window(Duration::from_millis(50)));
        let entered = Arc::new(Barrier::new(2));
        let calls = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..2 {
            let s = Arc::clone(&syncer);
            let b = Arc::clone(&entered);
            let c = Arc::clone(&calls);
            let p = dir.path().to_path_buf();
            handles.push(std::thread::spawn(move || {
                let g = s.begin_prepare();
                b.wait();
                let epoch = g.finish_rename();
                s.sync_with(&p, epoch, |_| {
                    c.fetch_add(1, Ordering::SeqCst);
                    Err(io::Error::other("injected dir sync failure"))
                });
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Completed epoch advanced so followers returned cleanly, but durable_epoch stayed 0.
        assert_eq!(syncer.snapshot(), (0, 2, 2, 0));

        // Subsequent publish still triggers a fresh sync and advances durable_epoch.
        let g = syncer.begin_prepare();
        let epoch = g.finish_rename();
        syncer.sync_with(dir.path(), epoch, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(syncer.snapshot(), (0, 3, 3, 3));
    }

    #[test]
    fn rename_during_in_flight_sync_waits_for_a_subsequent_post_rename_sync() {
        let dir = tempfile::tempdir().unwrap();
        let syncer = Arc::new(DirSyncer::with_window(Duration::ZERO));
        let (in_sync_tx, in_sync_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let rename2_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let second_sync_saw_rename2 = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let g1 = syncer.begin_prepare();
        let e1 = g1.finish_rename();
        let s1 = Arc::clone(&syncer);
        let p1 = dir.path().to_path_buf();
        let c1 = Arc::clone(&sync_calls);
        let leader = std::thread::spawn(move || {
            s1.sync_with(&p1, e1, |_| {
                c1.fetch_add(1, Ordering::SeqCst);
                in_sync_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            });
        });

        // Wait until Leader 1 is actively inside `sync_op` for epoch 1.
        in_sync_rx.recv().unwrap();

        // Thread 2 completes its rename *while* Leader 1's sync is in flight.
        let g2 = syncer.begin_prepare();
        let e2 = g2.finish_rename();
        assert_eq!(e2, 2);
        rename2_done.store(true, Ordering::SeqCst);

        let (t2_done_tx, t2_done_rx) = std::sync::mpsc::channel();
        let s2 = Arc::clone(&syncer);
        let p2 = dir.path().to_path_buf();
        let c2 = Arc::clone(&sync_calls);
        let r2 = Arc::clone(&rename2_done);
        let saw = Arc::clone(&second_sync_saw_rename2);
        let follower = std::thread::spawn(move || {
            s2.sync_with(&p2, e2, |_| {
                assert!(r2.load(Ordering::SeqCst));
                saw.store(true, Ordering::SeqCst);
                c2.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
            t2_done_tx.send(()).unwrap();
        });

        // Thread 2 must remain blocked while Leader 1 is still syncing epoch 1.
        assert!(t2_done_rx.recv_timeout(Duration::from_millis(30)).is_err());

        // Release Leader 1; Thread 2 must run a *second* sync started after e2.
        release_tx.send(()).unwrap();
        leader.join().unwrap();
        follower.join().unwrap();

        assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
        assert!(second_sync_saw_rename2.load(Ordering::SeqCst));
        assert_eq!(syncer.snapshot(), (0, 2, 2, 2));
    }

    #[test]
    fn panic_during_dir_sync_lets_coalesced_follower_take_over_and_sync() {
        let dir = tempfile::tempdir().unwrap();
        let syncer = Arc::new(DirSyncer::with_window(Duration::ZERO));
        let (leader_entered_tx, leader_entered_rx) = std::sync::mpsc::channel();
        let (release_panic_tx, release_panic_rx) = std::sync::mpsc::channel();
        let (follower_done_tx, follower_done_rx) = std::sync::mpsc::channel();
        let follower_synced = Arc::new(AtomicUsize::new(0));

        // Both publishers finish `rename` before the leader starts syncing, so
        // the leader snapshots `flush_up_to == 2` covering both epochs.
        let g1 = syncer.begin_prepare();
        let g2 = syncer.begin_prepare();
        let e1 = g1.finish_rename();
        let e2 = g2.finish_rename();
        assert_eq!((e1, e2), (1, 2));

        let s1 = Arc::clone(&syncer);
        let p1 = dir.path().to_path_buf();
        let leader = std::thread::spawn(move || {
            s1.sync_with(&p1, e1, |_| -> io::Result<()> {
                leader_entered_tx.send(()).unwrap();
                release_panic_rx.recv().unwrap();
                panic!("simulated panic during dir sync");
            });
        });

        // Deterministically wait until Leader 1 is inside `sync_op` with
        // `syncing == true` and `flush_up_to == 2`.
        leader_entered_rx.recv().unwrap();

        let s2 = Arc::clone(&syncer);
        let p2 = dir.path().to_path_buf();
        let fs2 = Arc::clone(&follower_synced);
        let follower = std::thread::spawn(move || {
            s2.sync_with(&p2, e2, |_| {
                fs2.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
            follower_done_tx.send(()).unwrap();
        });

        // Follower must stay parked while Leader 1 is syncing.
        assert!(
            follower_done_rx
                .recv_timeout(Duration::from_millis(30))
                .is_err()
        );

        // Trigger panic in Leader 1.
        release_panic_tx.send(()).unwrap();
        assert!(leader.join().is_err());

        // The coalesced follower must NOT return without syncing; it takes over
        // leadership, runs its sync_op, and advances durable_epoch to 2.
        follower.join().unwrap();
        assert_eq!(follower_synced.load(Ordering::SeqCst), 1);
        assert_eq!(syncer.snapshot(), (0, 2, 2, 2));
    }
}
