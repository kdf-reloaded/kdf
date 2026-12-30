//! The expiry of a promoted withdraw entry of the recently-spent record (CRD ch.38 R38.5B.10).
//!
//! An entry that a withdraw's accepted broadcast promoted into the record expires after three block gaps of the
//! chain, at least 5 minutes and at most 24 hours. The gap is the larger of the mean gap of the last eleven blocks
//! and the time since the newest of them, so a stalled chain or server stretches the period by itself. Swap entries
//! never expire.
//!
//! This module holds the clocks, the period function and the per-coin state of the block window: the window last
//! read, the tip height of the last read attempt, and the one background refresh. The removal itself lives with the
//! record ([`super::RecentlySpentOutPoints`]).
//!
//! # Invariants
//!
//! - The listing path never makes a request: it reads the held window and at most starts a refresh it does not
//!   await.
//! - One refresh runs at a time, and none starts within 60 seconds of the last start. A refresh reads the window only
//!   at a tip height it has not attempted yet, and ends after 60 seconds at most, as a failed read when cut off.
//! - The refresh holds only a weak reference to the state, and the state holds the refresh's abort handle: dropping
//!   the record (with the coin) ends the refresh.

use super::header_layout_fallback::HeaderReadPolicy;
use super::rpc_clients::UtxoRpcClientEnum;
use super::UtxoCoinConf;
use common::custom_futures::FutureTimerExt;
use futures::compat::Future01CompatExt;
use futures::future::{abortable, AbortHandle};
use futures::FutureExt;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

/// The multiple of the gap that a withdraw entry lives (R38.5B.10 item 3).
const GAP_MULTIPLE: u64 = 3;
/// The shortest period, in seconds (R38.5B.10 item 3).
pub(crate) const PERIOD_FLOOR_SECS: u64 = 5 * 60;
/// The longest period, in seconds, and the period while no window is known (R38.5B.10 item 3).
pub(crate) const PERIOD_CEILING_SECS: u64 = 24 * 60 * 60;
/// No refresh starts within this time of the last start (R38.5B.10 item 6).
pub(crate) const REFRESH_INTERVAL_MS: u64 = 60_000;
/// One refresh, the tip request and the window read together, ends after this time at most: a request that never
/// answers must not keep the refresh running, which would start no later one.
pub(crate) const REFRESH_CUTOFF: Duration = Duration::from_secs(60);
/// The blocks of the window: the same eleven the median time past reads (R38.5B.10 item 5).
pub(crate) const WINDOW_BLOCKS: NonZeroU64 = match NonZeroU64::new(11) {
    Some(count) => count,
    None => panic!("the window has blocks"),
};

/// Milliseconds on the process's monotonic clock (R38.5B.10 item 2). Only differences of two readings mean anything.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn monotonic_ms() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;

    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let elapsed = ORIGIN.get_or_init(Instant::now).elapsed().as_millis();
    u64::try_from(elapsed).unwrap_or(u64::MAX)
}

/// Milliseconds on the page's monotonic clock, `performance.now()` (R38.5B.10 item 2). A global scope without
/// `performance` (no browser or worker scope has none) falls back to the wall clock.
#[cfg(target_arch = "wasm32")]
pub(crate) fn monotonic_ms() -> u64 {
    use js_sys::{Function, Reflect};
    use wasm_bindgen::{JsCast, JsValue};

    let performance_now = || -> Option<f64> {
        let performance = Reflect::get(&js_sys::global(), &JsValue::from_str("performance")).ok()?;
        let now: Function = Reflect::get(&performance, &JsValue::from_str("now"))
            .ok()?
            .dyn_into()
            .ok()?;
        now.call0(&performance).ok()?.as_f64()
    };
    match performance_now() {
        Some(ms) if ms >= 0. => ms as u64,
        _ => common::now_ms(),
    }
}

/// Seconds since the epoch on the wall clock: the clock block times are compared with.
pub(crate) fn wall_secs() -> u64 { common::now_ms() / 1000 }

/// What the node holds of the last window read (R38.5B.10 item 5).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BlockWindow {
    /// The tip height the window ends at.
    pub(crate) tip: u64,
    /// The newest block time of the window, in seconds.
    pub(crate) newest: u64,
    /// `(newest − oldest) / (n − 1)` in whole seconds; `None` with fewer than two blocks.
    pub(crate) mean_gap: Option<u64>,
}

impl BlockWindow {
    /// The window of the block times `times` (in any order) that end at `tip`; `None` when there are none.
    pub(crate) fn from_times(tip: u64, times: &[u32]) -> Option<BlockWindow> {
        let newest = u64::from(*times.iter().max()?);
        let oldest = u64::from(*times.iter().min()?);
        let intervals = (times.len() as u64).saturating_sub(1);
        let mean_gap = (intervals > 0).then(|| (newest - oldest) / intervals);
        Some(BlockWindow { tip, newest, mean_gap })
    }
}

/// The period after which a withdraw entry expires, in seconds (R38.5B.10 item 3): `3 × gap` within
/// [[`PERIOD_FLOOR_SECS`], [`PERIOD_CEILING_SECS`]], the ceiling when no window is known. The gap is the larger of
/// the window's mean gap and the time from its newest block to `wall_now_secs` (zero when that block is ahead).
pub(crate) fn expiry_period_secs(window: Option<&BlockWindow>, wall_now_secs: u64) -> u64 {
    let Some(window) = window else {
        return PERIOD_CEILING_SECS;
    };
    let since_newest = wall_now_secs.saturating_sub(window.newest);
    let gap = window.mean_gap.unwrap_or(0).max(since_newest);
    gap.saturating_mul(GAP_MULTIPLE)
        .clamp(PERIOD_FLOOR_SECS, PERIOD_CEILING_SECS)
}

/// The state a refresh shares with the record.
#[derive(Debug, Default)]
pub(crate) struct WindowState {
    /// The last window read successfully.
    pub(crate) window: Option<BlockWindow>,
    /// The tip height of the last window read attempted, a failed one included.
    pub(crate) attempted_tip: Option<u64>,
    /// When the last refresh started, on [`monotonic_ms`].
    pub(crate) started_ms: Option<u64>,
    /// Whether a refresh is running.
    pub(crate) running: bool,
}

/// Aborts the refresh when dropped.
#[derive(Debug)]
struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) { self.0.abort(); }
}

/// The per-coin window state of the record and its one background refresh (R38.5B.10 items 5 and 6).
#[derive(Debug, Default)]
pub(crate) struct WithdrawExpiry {
    state: Arc<Mutex<WindowState>>,
    /// The handle of the last refresh started; replacing or dropping it aborts that refresh (a finished one is not
    /// affected).
    refresh: Option<AbortOnDrop>,
    /// The header read policy of the chain the record belongs to, held by a record that coins of one platform share
    /// (QTUM and its QRC20 tokens): the platform's, whichever coin's listing starts the refresh. `None` for a record
    /// that one coin owns, whose listings read with that coin's own policy.
    read_policy: Option<HeaderReadPolicy>,
}

fn lock(state: &Mutex<WindowState>) -> MutexGuard<'_, WindowState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl WithdrawExpiry {
    /// The state of a record that coins of one platform share, whose window is read with `policy`, the platform's.
    pub(crate) fn shared(policy: HeaderReadPolicy) -> Self {
        WithdrawExpiry {
            read_policy: Some(policy),
            ..Default::default()
        }
    }

    /// The policy a refresh reads the window with: the platform's for a shared record, else the policy of `owner`,
    /// the configuration of the coin that owns the record.
    pub(crate) fn read_policy(&self, owner: &UtxoCoinConf) -> HeaderReadPolicy {
        match &self.read_policy {
            Some(platform) => platform.clone(),
            None => HeaderReadPolicy::for_conf(owner),
        }
    }

    /// The state shared with the refresh. The lock is never held across an await.
    pub(crate) fn state(&self) -> MutexGuard<'_, WindowState> { lock(&self.state) }

    /// The window held now.
    pub(crate) fn window(&self) -> Option<BlockWindow> { self.state().window.clone() }

    /// Marks a refresh as started at `mono_now_ms` and returns `true` when none is running and none started within
    /// [`REFRESH_INTERVAL_MS`]; otherwise changes nothing and returns `false`.
    pub(crate) fn begin_refresh_at(&self, mono_now_ms: u64) -> bool {
        let mut state = self.state();
        let recent = state
            .started_ms
            .is_some_and(|started| mono_now_ms.saturating_sub(started) < REFRESH_INTERVAL_MS);
        if state.running || recent {
            return false;
        }
        state.running = true;
        state.started_ms = Some(mono_now_ms);
        true
    }

    /// Spawns the refresh that [`Self::begin_refresh_at`] admitted. It is not awaited here.
    pub(crate) fn spawn_refresh(&mut self, rpc: UtxoRpcClientEnum, policy: HeaderReadPolicy) {
        let (task, handle) = abortable(refresh_window(Arc::downgrade(&self.state), rpc, policy));
        self.refresh = Some(AbortOnDrop(handle));
        common::executor::spawn(task.map(|_| ()));
    }
}

/// One refresh (R38.5B.10 item 6), ended after [`REFRESH_CUTOFF`] at most.
async fn refresh_window(state: Weak<Mutex<WindowState>>, rpc: UtxoRpcClientEnum, policy: HeaderReadPolicy) {
    refresh_window_within(state, rpc, policy, REFRESH_CUTOFF).await
}

/// One refresh: asks the tip height and, at a tip not attempted yet, reads the window that ends there, both within
/// `cutoff`. A failed read, or one cut off, keeps the window held before; either way the refresh is no longer running.
/// Ends quietly when the record is gone.
async fn refresh_window_within(
    state: Weak<Mutex<WindowState>>,
    rpc: UtxoRpcClientEnum,
    policy: HeaderReadPolicy,
    cutoff: Duration,
) {
    let read = Box::pin(read_window(&state, &rpc, policy))
        .timeout(cutoff)
        .await
        .ok()
        .flatten();
    if let Some(state) = state.upgrade() {
        let mut state = lock(&state);
        if let Some(window) = read {
            state.window = Some(window);
        }
        state.running = false;
    }
}

/// Asks the tip height and, at a tip not attempted yet, reads the window that ends there; `None` when either request
/// fails, the tip was attempted before, or the record is gone.
async fn read_window(
    state: &Weak<Mutex<WindowState>>,
    rpc: &UtxoRpcClientEnum,
    policy: HeaderReadPolicy,
) -> Option<BlockWindow> {
    let tip = rpc.get_block_count().compat().await.ok()?;
    let fresh_tip = {
        let state = state.upgrade()?;
        let mut state = lock(&state);
        let fresh = state.attempted_tip != Some(tip);
        state.attempted_tip = Some(tip);
        fresh
    };
    if !fresh_tip {
        return None;
    }
    let times = rpc.window_block_times(tip, WINDOW_BLOCKS, policy).compat().await.ok()?;
    BlockWindow::from_times(tip, &times)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "withdraw_expiry_tests.rs"]
mod withdraw_expiry_tests;
