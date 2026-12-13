//! Non-blocking per-application AX frame presenter with latest-wins coalescing.
//!
//! During interactive gestures (`Scrolling`) and strip animations
//! (`RepositionMarker`), synchronous `par_iter_mut()` position writes block the
//! main loop until the slowest application finishes its Accessibility IPC.
//! [`PositionPresenter`] assigns each application PID to a dedicated worker
//! lane (up to [`MAX_LANES`], sharing the least-busy lane beyond that). Each
//! lane keeps a single latest-wins slot per window so newer motion frames
//! overwrite unwritten older frames in place without queueing or stalling other
//! applications.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::warn;

use crate::platform::{Pid, WinID};

/// Maximum number of concurrent per-app worker threads.
pub const MAX_LANES: usize = 16;

/// Snapshot of presenter activity for diagnostics and tests.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PresenterStats {
    pub submitted: u64,
    pub coalesced: u64,
    pub written: u64,
}

#[derive(Default)]
struct StatsAtomic {
    submitted: AtomicU64,
    coalesced: AtomicU64,
    written: AtomicU64,
}

impl StatsAtomic {
    fn snapshot(&self) -> PresenterStats {
        PresenterStats {
            submitted: self.submitted.load(Ordering::Relaxed),
            coalesced: self.coalesced.load(Ordering::Relaxed),
            written: self.written.load(Ordering::Relaxed),
        }
    }
}

struct LaneState<T> {
    slots: HashMap<WinID, T>,
    order: VecDeque<WinID>,
    in_flight: bool,
    closed: bool,
}

impl<T> Default for LaneState<T> {
    fn default() -> Self {
        Self {
            slots: HashMap::new(),
            order: VecDeque::new(),
            in_flight: false,
            closed: false,
        }
    }
}

struct Lane<T> {
    state: Arc<(Mutex<LaneState<T>>, Condvar)>,
    assigned_apps: usize,
    _handle: Option<JoinHandle<()>>,
}

impl<T: Send + 'static> Lane<T> {
    fn spawn<F>(index: usize, stats: Arc<StatsAtomic>, mut sink: F) -> Option<Self>
    where
        F: FnMut(WinID, T) + Send + 'static,
    {
        let lane_state = Arc::new((Mutex::new(LaneState::<T>::default()), Condvar::new()));
        let worker_state = Arc::clone(&lane_state);
        let handle = thread::Builder::new()
            .name(format!("paneru-ax-lane-{index}"))
            .spawn(move || {
                let (lock, condvar) = &*worker_state;
                loop {
                    let next = {
                        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        while guard.order.is_empty() && !guard.closed {
                            guard = condvar.wait(guard).unwrap_or_else(PoisonError::into_inner);
                        }
                        if guard.closed && guard.order.is_empty() {
                            return;
                        }
                        let Some(window_id) = guard.order.pop_front() else {
                            continue;
                        };
                        let Some(payload) = guard.slots.remove(&window_id) else {
                            continue;
                        };
                        guard.in_flight = true;
                        (window_id, payload)
                    };

                    objc2::rc::autoreleasepool(|_| sink(next.0, next.1));
                    stats.written.fetch_add(1, Ordering::Relaxed);

                    let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.in_flight = false;
                    if guard.order.is_empty() {
                        condvar.notify_all();
                    }
                }
            })
            .inspect_err(|err| warn!("failed to spawn AX presenter lane {index}: {err}"))
            .ok()?;

        Some(Self {
            state: lane_state,
            assigned_apps: 0,
            _handle: Some(handle),
        })
    }

    fn submit(&self, window_id: WinID, payload: T, stats: &StatsAtomic) {
        let (lock, condvar) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.closed {
            return;
        }
        stats.submitted.fetch_add(1, Ordering::Relaxed);
        if guard.slots.insert(window_id, payload).is_some() {
            stats.coalesced.fetch_add(1, Ordering::Relaxed);
        } else {
            guard.order.push_back(window_id);
            condvar.notify_one();
        }
    }

    fn wait_idle(&self, deadline: Instant) -> bool {
        let (lock, condvar) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !guard.order.is_empty() || guard.in_flight {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next_guard, timeout) = condvar
                .wait_timeout(guard, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next_guard;
            if timeout.timed_out() && (!guard.order.is_empty() || guard.in_flight) {
                return false;
            }
        }
        true
    }
}

struct Registry<T> {
    lanes: Vec<Lane<T>>,
    app_lanes: HashMap<Pid, usize>,
}

impl<T> Default for Registry<T> {
    fn default() -> Self {
        Self {
            lanes: Vec::new(),
            app_lanes: HashMap::new(),
        }
    }
}

/// Coordinates per-application latest-wins worker lanes.
pub struct PositionPresenter<T, F> {
    max_lanes: usize,
    registry: Mutex<Registry<T>>,
    stats: Arc<StatsAtomic>,
    make_sink: F,
}

impl<T, F, S> PositionPresenter<T, F>
where
    T: Send + 'static,
    S: FnMut(WinID, T) + Send + 'static,
    F: Fn() -> S + Send + Sync + 'static,
{
    pub fn new(make_sink: F) -> Self {
        Self::with_max_lanes(MAX_LANES, make_sink)
    }

    pub fn with_max_lanes(max_lanes: usize, make_sink: F) -> Self {
        Self {
            max_lanes: max_lanes.max(1),
            registry: Mutex::new(Registry::default()),
            stats: Arc::new(StatsAtomic::default()),
            make_sink,
        }
    }

    /// Submits the latest target payload for `(pid, window_id)` without
    /// blocking on AX IPC. Returns `false` only if no lane could be spawned.
    pub fn submit(&self, pid: Pid, window_id: WinID, payload: T) -> bool {
        let mut registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);

        let lane_idx = if let Some(&existing) = registry.app_lanes.get(&pid) {
            existing
        } else if registry.lanes.len() < self.max_lanes {
            let idx = registry.lanes.len();
            let sink = (self.make_sink)();
            if let Some(mut lane) = Lane::spawn(idx, Arc::clone(&self.stats), sink) {
                lane.assigned_apps = 1;
                registry.lanes.push(lane);
                registry.app_lanes.insert(pid, idx);
                idx
            } else if !registry.lanes.is_empty() {
                let idx = least_busy_lane(&registry.lanes);
                registry.lanes[idx].assigned_apps += 1;
                registry.app_lanes.insert(pid, idx);
                idx
            } else {
                return false;
            }
        } else {
            let idx = least_busy_lane(&registry.lanes);
            registry.lanes[idx].assigned_apps += 1;
            registry.app_lanes.insert(pid, idx);
            idx
        };

        registry.lanes[lane_idx].submit(window_id, payload, &self.stats);
        true
    }

    /// Waits up to `timeout` for all lanes to finish in-flight writes.
    pub fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let states: Vec<Arc<(Mutex<LaneState<T>>, Condvar)>> = {
            let registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
            registry
                .lanes
                .iter()
                .map(|l| Arc::clone(&l.state))
                .collect()
        };
        let mut all_idle = true;
        for state in states {
            let lane = Lane {
                state,
                assigned_apps: 0,
                _handle: None,
            };
            if !lane.wait_idle(deadline) {
                all_idle = false;
            }
        }
        all_idle
    }

    #[cfg(test)]
    pub fn lane_count(&self) -> usize {
        self.registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .lanes
            .len()
    }

    #[must_use]
    pub fn stats(&self) -> PresenterStats {
        self.stats.snapshot()
    }
}

fn least_busy_lane<T>(lanes: &[Lane<T>]) -> usize {
    lanes
        .iter()
        .enumerate()
        .min_by_key(|(_, lane)| lane.assigned_apps)
        .map_or(0, |(idx, _)| idx)
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use super::*;

    #[test]
    fn coalesces_superseded_frames_in_place_for_a_busy_window() {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let recorded = Arc::new(Mutex::new(Vec::<(WinID, i32)>::new()));

        let presenter = PositionPresenter::with_max_lanes(4, {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            let recorded = Arc::clone(&recorded);
            move || {
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                let recorded = Arc::clone(&recorded);
                let mut first = true;
                move |wid, x: i32| {
                    if first {
                        first = false;
                        entered.wait();
                        release.wait();
                    }
                    recorded.lock().unwrap().push((wid, x));
                }
            }
        });

        assert!(presenter.submit(100, 1, 10));
        entered.wait();

        // While frame 10 is blocked in flight, frames 20 and 30 are overwritten
        // by frame 40 in the single latest-wins slot.
        assert!(presenter.submit(100, 1, 20));
        assert!(presenter.submit(100, 1, 30));
        assert!(presenter.submit(100, 1, 40));

        release.wait();
        assert!(presenter.flush(Duration::from_secs(2)));

        let written = recorded.lock().unwrap().clone();
        assert_eq!(written, vec![(1, 10), (1, 40)]);
        let stats = presenter.stats();
        assert_eq!(stats.submitted, 4);
        assert_eq!(stats.coalesced, 2);
        assert_eq!(stats.written, 2);
    }

    #[test]
    fn slow_app_lane_does_not_block_other_apps() {
        let slow_entered = Arc::new(Barrier::new(2));
        let slow_release = Arc::new(Barrier::new(2));
        let fast_done = Arc::new(Mutex::new(Vec::<(WinID, i32)>::new()));

        let presenter = PositionPresenter::with_max_lanes(4, {
            let slow_entered = Arc::clone(&slow_entered);
            let slow_release = Arc::clone(&slow_release);
            let fast_done = Arc::clone(&fast_done);
            move || {
                let slow_entered = Arc::clone(&slow_entered);
                let slow_release = Arc::clone(&slow_release);
                let fast_done = Arc::clone(&fast_done);
                move |wid, x: i32| {
                    if wid == 1 {
                        slow_entered.wait();
                        slow_release.wait();
                    } else {
                        fast_done.lock().unwrap().push((wid, x));
                    }
                }
            }
        });

        assert!(presenter.submit(10, 1, 100));
        slow_entered.wait();

        // App 20 must finish while app 10 is still blocked.
        assert!(presenter.submit(20, 2, 200));
        let deadline = Instant::now() + Duration::from_secs(2);
        while fast_done.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "fast app lane was blocked");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*fast_done.lock().unwrap(), vec![(2, 200)]);

        slow_release.wait();
        assert!(presenter.flush(Duration::from_secs(2)));
    }

    #[test]
    fn respects_max_lanes_cap_and_delivers_all_windows() {
        let seen = Arc::new(Mutex::new(HashMap::<WinID, i32>::new()));
        let presenter = PositionPresenter::with_max_lanes(MAX_LANES, {
            let seen = Arc::clone(&seen);
            move || {
                let seen = Arc::clone(&seen);
                move |wid, x: i32| {
                    seen.lock().unwrap().insert(wid, x);
                }
            }
        });

        for idx in 1..=24 {
            assert!(presenter.submit(idx * 10, idx, idx * 100));
        }
        assert_eq!(presenter.lane_count(), MAX_LANES);
        assert!(presenter.flush(Duration::from_secs(2)));
        let map = seen.lock().unwrap();
        assert_eq!(map.len(), 24);
        for idx in 1..=24 {
            assert_eq!(map.get(&idx), Some(&(idx * 100)));
        }
    }
}
