//! A stale pending nonce (CRD ch.35 R35.1.12A items 1 to 4): the nonce of the last accepted broadcast of a chain
//! and sending address is kept in memory, and step 1 of a send whose nodes report a pending nonce not above it is
//! asked again for a bounded time.

use super::*;

/// The pause between two askings of a stale step 1 (R35.1.12A item 2).
const STALE_NONCE_PAUSE_S: f64 = 1.;

/// How long a stale step 1 is asked again, counted from its first stale answer (R35.1.12A items 2 and 3).
const STALE_NONCE_BOUND_S: f64 = 30.;

/// The chain part of the key of a record (R35.1.12A item 1). A platform coin and its tokens give the same value.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NonceChain {
    /// The coin's chain id, which its tokens carry too.
    Id(u64),
    /// A coin without a chain id: the ticker of its platform coin.
    Platform(String),
}

impl NonceChain {
    /// The chain of a coin with `chain_id` whose platform coin is `platform`.
    pub(crate) fn of(chain_id: Option<u64>, platform: &str) -> NonceChain {
        match chain_id {
            Some(id) => NonceChain::Id(id),
            None => NonceChain::Platform(platform.to_owned()),
        }
    }
}

impl EthCoinImpl {
    /// The chain this coin's sends share their nonces with (R35.1.12A item 1).
    pub(crate) fn nonce_chain(&self) -> NonceChain { NonceChain::of(self.chain_id, &self.gas_price_chain()) }

    /// Whether the sends of this coin keep the record of R35.1.12A item 1 and wait on a stale step 1 (items 2 and
    /// 3). Always `true` today; a configuration key may set it later.
    pub(crate) fn guards_stale_nonce(&self) -> bool { true }
}

/// The nonces of the last accepted broadcasts, by chain and sending address (R35.1.12A item 1), in memory only.
#[derive(Default)]
pub(crate) struct AcceptedNonces {
    records: parking_lot::Mutex<HashMap<(NonceChain, Address), U256>>,
    /// The clock a test runs the waits on, instead of the real one.
    #[cfg(test)]
    test_clock: parking_lot::Mutex<Option<Arc<SteppedClock>>>,
}

impl AcceptedNonces {
    /// Records `nonce` for `chain` and `addr` after an accepted broadcast; a higher nonce replaces a lower one.
    pub(crate) fn record(&self, chain: &NonceChain, addr: Address, nonce: U256) {
        let mut records = self.records.lock();
        let recorded = records.entry((chain.clone(), addr)).or_insert(nonce);
        if nonce > *recorded {
            *recorded = nonce;
        }
    }

    /// The recorded nonce of `chain` and `addr`, if any.
    pub(crate) fn recorded(&self, chain: &NonceChain, addr: Address) -> Option<U256> {
        self.records.lock().get(&(chain.clone(), addr)).copied()
    }

    fn forget(&self, chain: &NonceChain, addr: Address) { self.records.lock().remove(&(chain.clone(), addr)); }

    fn now(&self) -> f64 {
        #[cfg(test)]
        {
            let clock = self.test_clock.lock().clone();
            if let Some(clock) = clock {
                return clock.now();
            }
        }
        common::now_float()
    }

    async fn pause(&self, seconds: f64) {
        #[cfg(test)]
        {
            let clock = self.test_clock.lock().clone();
            if let Some(clock) = clock {
                clock.advance(seconds);
                return;
            }
        }
        Timer::sleep(seconds).await
    }

    /// Runs the waits of this context on `clock` from now on.
    #[cfg(test)]
    pub(crate) fn use_test_clock(&self, clock: Arc<SteppedClock>) { *self.test_clock.lock() = Some(clock); }
}

/// A clock that moves only when a wait pauses on it, so a test waits for nothing.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct SteppedClock {
    now: parking_lot::Mutex<f64>,
    pauses: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl SteppedClock {
    fn now(&self) -> f64 { *self.now.lock() }

    fn advance(&self, seconds: f64) {
        *self.now.lock() += seconds;
        self.pauses.fetch_add(1, AtomicOrdering::SeqCst);
    }

    /// How many pauses were made on this clock.
    pub(crate) fn pauses(&self) -> usize { self.pauses.load(AtomicOrdering::SeqCst) }
}

/// The warn line of the first stale answer of a send (R35.1.12A item 2).
pub(crate) fn stale_nonce_text(ticker: &str, reported: U256, addr: Address, recorded: U256) -> String {
    format!(
        "[{ticker}] the nodes report pending nonce {reported} for addr {addr:?}, not above nonce {recorded} of the \
         last accepted transaction; asking again"
    )
}

/// The warn line of a send that goes on with a stale answer after the bound (R35.1.12A item 3).
pub(crate) fn stale_nonce_bound_text(ticker: &str, reported: U256, addr: Address) -> String {
    format!("[{ticker}] the nodes still report pending nonce {reported} for addr {addr:?} after 30 s; going on with it")
}

/// Step 1 of R35.1.12, made by `ask`, under R35.1.12A items 2 and 3: while a record of `chain` and `addr` exists
/// and the answer is not above it, `ask` is made again after a pause, up to [`STALE_NONCE_BOUND_S`] from the first
/// stale answer; then the record is deleted and the answer taken. A failing `ask` fails at once.
pub(crate) async fn pending_nonce_not_stale<F, Fut>(
    records: &AcceptedNonces,
    ticker: &str,
    chain: &NonceChain,
    addr: Address,
    mut ask: F,
) -> Result<PendingNonce, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<PendingNonce, String>>,
{
    let mut first_stale_at: Option<f64> = None;
    loop {
        let pending = ask().await?;
        let Some(recorded) = records.recorded(chain, addr) else {
            return Ok(pending);
        };
        if pending.nonce > recorded {
            return Ok(pending);
        }
        let now = records.now();
        match first_stale_at {
            None => {
                common::log::warn!("{}", stale_nonce_text(ticker, pending.nonce, addr, recorded));
                first_stale_at = Some(now);
            },
            Some(since) if now - since >= STALE_NONCE_BOUND_S => {
                records.forget(chain, addr);
                common::log::warn!("{}", stale_nonce_bound_text(ticker, pending.nonce, addr));
                return Ok(pending);
            },
            Some(_) => (),
        }
        records.pause(STALE_NONCE_PAUSE_S).await;
    }
}
