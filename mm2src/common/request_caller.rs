//! Who started a read that reaches a node (CRD ch.35, status note of 2026-12-26 after T35.67, item 2).
//!
//! # Purpose
//!
//! The EVM coin layer counts every request it sends to a node under the *caller*: a fixed word set where the read
//! starts. The place that starts a read wraps its future with [`with_caller`]; the transport reads [`current_caller`]
//! when it sends a request. The word is never taken from a request or an answer.
//!
//! # Public exports
//!
//! - [`RequestCaller`] — the callers, with their fixed names.
//! - [`with_caller`] — runs a future under a caller.
//! - [`current_caller`] — the caller of the code being polled now.
//!
//! # Invariants
//!
//! - The caller is carried by the polling of the future handed to [`with_caller`], not by a task: it is in place while
//!   that future is polled and only then, on the native and the wasm32 target alike. A future that is spawned from it
//!   runs under no caller, unless it is wrapped itself.
//! - When a future under a caller polls one under another caller, the inner one counts while the inner future is polled,
//!   and the outer one again afterwards. A panic inside a poll restores the outer caller as well.
//! - Code polled under no caller reads [`RequestCaller::Other`].

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

/// Where a read that reaches a node starts. [`RequestCaller::name`] is the word a count is shown under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RequestCaller {
    /// The balance requests of the client.
    MyBalance,
    /// The maker balance watch, and the recalculation that follows a balance change.
    BalanceWatch,
    /// The checks of `setprice`, `update_maker_order`, `buy`, `sell` and their order-loop repeats.
    OrderCheck,
    /// `trade_preimage`.
    TradePreimage,
    /// `max_maker_vol` and `max_taker_vol`.
    MaxVolume,
    /// The readiness check before a pause or a swap.
    Readiness,
    /// The probe of what a node can do for a swap.
    Probe,
    /// The check of a node of the node-health model, whoever's request started it.
    NodeCheck,
    /// The swap state machines, v1 and v2, and their recovery.
    Swap,
    /// Withdraw and the broadcast of a signed transaction.
    Withdraw,
    /// The transaction history.
    History,
    /// The balance and fee streams.
    Stream,
    /// The activation of a coin or token.
    Activation,
    /// Any read whose start sets no caller.
    Other,
}

impl RequestCaller {
    /// The fixed word of the caller.
    pub const fn name(self) -> &'static str {
        match self {
            RequestCaller::MyBalance => "my_balance",
            RequestCaller::BalanceWatch => "balance_watch",
            RequestCaller::OrderCheck => "order_check",
            RequestCaller::TradePreimage => "trade_preimage",
            RequestCaller::MaxVolume => "max_volume",
            RequestCaller::Readiness => "readiness",
            RequestCaller::Probe => "probe",
            RequestCaller::NodeCheck => "node_check",
            RequestCaller::Swap => "swap",
            RequestCaller::Withdraw => "withdraw",
            RequestCaller::History => "history",
            RequestCaller::Stream => "stream",
            RequestCaller::Activation => "activation",
            RequestCaller::Other => "other",
        }
    }
}

thread_local! {
    static CURRENT: Cell<RequestCaller> = const { Cell::new(RequestCaller::Other) };
}

/// The caller of the code being polled now; [`RequestCaller::Other`] outside every [`with_caller`].
pub fn current_caller() -> RequestCaller { CURRENT.with(Cell::get) }

/// Puts a caller in place for the duration of one poll and restores the previous one afterwards, also when the poll
/// panics.
struct EnterGuard {
    previous: RequestCaller,
}

impl EnterGuard {
    fn enter(caller: RequestCaller) -> EnterGuard {
        EnterGuard {
            previous: CURRENT.with(|current| current.replace(caller)),
        }
    }
}

impl Drop for EnterGuard {
    fn drop(&mut self) { CURRENT.with(|current| current.set(self.previous)); }
}

/// The future of [`with_caller`].
pub struct WithCaller<F> {
    caller: RequestCaller,
    future: Pin<Box<F>>,
}

impl<F: Future> Future for WithCaller<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let _guard = EnterGuard::enter(self.caller);
        self.future.as_mut().poll(cx)
    }
}

/// Runs `future` under `caller`: every request it sends to a node while it is polled counts under `caller`, unless a
/// future it polls runs under a caller of its own.
pub fn with_caller<F: Future>(caller: RequestCaller, future: F) -> WithCaller<F> {
    WithCaller {
        caller,
        future: Box::pin(future),
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::block_on;

    #[test]
    fn the_inner_caller_counts_and_the_outer_one_comes_back() {
        assert_eq!(current_caller(), RequestCaller::Other);
        let seen = block_on(with_caller(RequestCaller::MyBalance, async {
            let outer = current_caller();
            let inner = with_caller(RequestCaller::Probe, async { current_caller() }).await;
            (outer, inner, current_caller())
        }));
        assert_eq!(
            seen,
            (RequestCaller::MyBalance, RequestCaller::Probe, RequestCaller::MyBalance),
            "the callers seen inside the scopes"
        );
        assert_eq!(current_caller(), RequestCaller::Other, "the caller outlived its scope");
    }

    #[test]
    fn a_panic_inside_a_poll_restores_the_caller() {
        let outcome = std::panic::catch_unwind(|| {
            block_on(with_caller(RequestCaller::Swap, async { panic!("inside the scope") }))
        });
        assert!(outcome.is_err());
        assert_eq!(
            current_caller(),
            RequestCaller::Other,
            "a panic left the caller in place"
        );
    }
}
