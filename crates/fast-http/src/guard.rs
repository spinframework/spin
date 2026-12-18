//! Bounds how long a guest can hold its worker thread.
//!
//! Each worker is one single-threaded runtime: while a guest runs, nothing else on that core
//! does, and nothing on the runtime can interrupt it. Wasmtime's epoch interruption is the
//! way in. One ticker thread advances the epoch of every engine, compiled guest code checks
//! it at loop headers and function entries, and the callback set by [`install`] then decides
//! whether the guest may continue.
//!
//! Two limits are enforced there:
//! - a single uninterrupted run on the worker thread (`SPIN_FAST_MAX_RUN_SECS`, 30 s unless
//!   set, `0` for no limit). Time spent awaiting does not count: the run starts again each
//!   time the guest's future is polled.
//! - the request timeout, when one is configured.

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use wasmtime::{Engine, EngineWeak, Store, UpdateDeadline};

const EPOCH_TICK: Duration = Duration::from_millis(10);
const DEFAULT_MAX_RUN: Duration = Duration::from_secs(30);

/// The longest uninterrupted run allowed by `SPIN_FAST_MAX_RUN_SECS`.
pub(crate) fn configured_max_run() -> Option<Duration> {
    static MAX_RUN: OnceLock<Option<Duration>> = OnceLock::new();
    *MAX_RUN.get_or_init(|| {
        let Some(raw) = std::env::var_os("SPIN_FAST_MAX_RUN_SECS") else {
            return Some(DEFAULT_MAX_RUN);
        };
        match raw.to_str().and_then(|s| s.trim().parse::<u64>().ok()) {
            Some(0) => None,
            Some(secs) => Some(Duration::from_secs(secs)),
            None => {
                tracing::warn!(
                    value = ?raw,
                    "spin-fast-http: SPIN_FAST_MAX_RUN_SECS is not a whole number of seconds, using the default"
                );
                Some(DEFAULT_MAX_RUN)
            }
        }
    })
}

/// Advances `engine`'s epoch every [`EPOCH_TICK`] for as long as the engine is alive.
///
/// All engines share one thread, started on first use.
pub(crate) fn drive_epoch(engine: &Engine) -> std::io::Result<()> {
    struct Ticker {
        started: bool,
        engines: Vec<EngineWeak>,
    }
    static TICKER: Mutex<Ticker> = Mutex::new(Ticker {
        started: false,
        engines: Vec::new(),
    });

    let mut ticker = TICKER.lock().unwrap_or_else(PoisonError::into_inner);
    if !ticker.started {
        std::thread::Builder::new()
            .name("spin-fast-epoch".to_owned())
            .spawn(|| {
                loop {
                    std::thread::sleep(EPOCH_TICK);
                    let mut ticker = TICKER.lock().unwrap_or_else(PoisonError::into_inner);
                    ticker.engines.retain(|engine| match engine.upgrade() {
                        Some(engine) => {
                            engine.increment_epoch();
                            true
                        }
                        None => false,
                    });
                }
            })?;
        ticker.started = true;
    }
    ticker.engines.push(engine.weak());
    Ok(())
}

fn now_nanos() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let nanos = ORIGIN.get_or_init(Instant::now).elapsed().as_nanos();
    u64::try_from(nanos).unwrap_or(u64::MAX)
}

/// Marks the moments a guest is handed the worker thread.
///
/// Shared between the store's [`RunGuard`] and whatever polls the guest's future, which
/// cannot reach into the store while the future borrows it.
#[derive(Clone)]
pub(crate) struct RunClock(Arc<AtomicU64>);

impl RunClock {
    fn new() -> Self {
        Self(Arc::new(AtomicU64::new(now_nanos())))
    }

    /// Records that the guest is about to run.
    #[inline]
    pub(crate) fn start(&self) {
        self.0.store(now_nanos(), Ordering::Relaxed);
    }

    /// Polls `fut` to completion, starting a new run at every poll.
    pub(crate) fn track<F: Future>(&self, mut fut: Pin<&mut F>) -> impl Future<Output = F::Output> {
        poll_fn(move |cx| {
            self.start();
            fut.as_mut().poll(cx)
        })
    }
}

/// Per-store limits consulted each time the engine's epoch advances under a running guest.
pub struct RunGuard {
    clock: RunClock,
    max_run: Option<Duration>,
    /// End of the current request's timeout, in [`now_nanos`] time.
    request_deadline: Option<u64>,
}

impl RunGuard {
    pub(crate) fn new(max_run: Option<Duration>) -> Self {
        Self {
            clock: RunClock::new(),
            max_run,
            request_deadline: None,
        }
    }

    pub(crate) fn clock(&self) -> RunClock {
        self.clock.clone()
    }

    /// Starts a run for a new request, with `timeout` as the request's wall-clock limit.
    #[inline]
    pub(crate) fn begin_request(&mut self, timeout: Option<Duration>) {
        self.clock.start();
        self.request_deadline = timeout.map(|timeout| {
            let timeout = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
            now_nanos().saturating_add(timeout)
        });
    }

    fn check(&self) -> wasmtime::Result<UpdateDeadline> {
        let now = now_nanos();
        if let Some(max_run) = self.max_run {
            let started = self.clock.0.load(Ordering::Relaxed);
            let ran = Duration::from_nanos(now.saturating_sub(started));
            if ran > max_run {
                return Err(wasmtime::format_err!(
                    "guest ran for {ran:?} without yielding; the limit is {max_run:?} (SPIN_FAST_MAX_RUN_SECS)"
                ));
            }
        }
        if self
            .request_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            return Err(wasmtime::format_err!("request exceeded its timeout"));
        }
        Ok(UpdateDeadline::Continue(1))
    }
}

/// Makes `store` stop a guest that exceeds the limits of the [`RunGuard`] in its data.
///
/// The engine must have epoch interruption enabled and be registered with [`drive_epoch`].
pub(crate) fn install<T: 'static>(store: &mut Store<T>, guard: fn(&T) -> &RunGuard) {
    store.epoch_deadline_callback(move |state| guard(state.data()).check());
    store.set_epoch_deadline(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasmtime::{Config, Linker, Module};

    const SPIN: &str = r#"(module (func (export "run") (loop (br 0))))"#;

    fn store(max_run: Option<Duration>) -> Store<RunGuard> {
        let mut config = Config::new();
        config.epoch_interruption(true);
        let engine = Engine::new(&config).unwrap();
        drive_epoch(&engine).unwrap();
        let mut store = Store::new(&engine, RunGuard::new(max_run));
        install(&mut store, |guard| guard);
        store
    }

    #[test]
    fn a_guest_that_never_returns_is_stopped_at_the_run_limit() {
        let mut store = store(Some(Duration::from_millis(50)));
        let module = Module::new(store.engine(), SPIN).unwrap();
        let instance = Linker::new(store.engine())
            .instantiate(&mut store, &module)
            .unwrap();
        let run = instance
            .get_typed_func::<(), ()>(&mut store, "run")
            .unwrap();

        store.data_mut().begin_request(None);
        let started = Instant::now();
        let err = run.call(&mut store, ()).unwrap_err();

        assert!(format!("{err:?}").contains("without yielding"), "{err:?}");
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_guest_is_stopped_at_the_request_timeout() {
        let mut store = store(None);
        let module = Module::new(store.engine(), SPIN).unwrap();
        let instance = Linker::new(store.engine())
            .instantiate(&mut store, &module)
            .unwrap();
        let run = instance
            .get_typed_func::<(), ()>(&mut store, "run")
            .unwrap();

        store
            .data_mut()
            .begin_request(Some(Duration::from_millis(50)));
        let err = run.call(&mut store, ()).unwrap_err();

        assert!(
            format!("{err:?}").contains("exceeded its timeout"),
            "{err:?}"
        );
    }

    #[test]
    fn a_guest_within_its_limits_runs_to_completion() {
        let mut store = store(Some(Duration::from_secs(30)));
        let module = Module::new(
            store.engine(),
            r#"(module (func (export "run") (result i32)
                 (local i32)
                 (loop
                   (br_if 0 (i32.lt_u
                     (local.tee 0 (i32.add (local.get 0) (i32.const 1)))
                     (i32.const 50000000))))
                 (local.get 0)))"#,
        )
        .unwrap();
        let instance = Linker::new(store.engine())
            .instantiate(&mut store, &module)
            .unwrap();
        let run = instance
            .get_typed_func::<(), i32>(&mut store, "run")
            .unwrap();

        store
            .data_mut()
            .begin_request(Some(Duration::from_secs(30)));
        assert_eq!(run.call(&mut store, ()).unwrap(), 50_000_000);
    }

    /// Awaiting is not running: a guest whose waits add up to more than the run limit is left
    /// alone as long as no single run exceeds it.
    #[tokio::test]
    async fn time_spent_awaiting_does_not_count_towards_the_run_limit() {
        let mut store = store(Some(Duration::from_millis(100)));
        let module = Module::new(
            store.engine(),
            r#"(module
                 (import "host" "wait" (func $wait))
                 (func (export "run") (local i32)
                   (loop
                     (call $wait)
                     (br_if 0 (i32.lt_u
                       (local.tee 0 (i32.add (local.get 0) (i32.const 1)))
                       (i32.const 6))))))"#,
        )
        .unwrap();
        let mut linker = Linker::new(store.engine());
        linker
            .func_wrap_async("host", "wait", |_caller, (): ()| {
                Box::new(tokio::time::sleep(Duration::from_millis(50)))
            })
            .unwrap();
        let instance = linker.instantiate_async(&mut store, &module).await.unwrap();
        let run = instance
            .get_typed_func::<(), ()>(&mut store, "run")
            .unwrap();

        let clock = store.data().clock();
        store.data_mut().begin_request(None);
        let started = Instant::now();
        let call = std::pin::pin!(run.call_async(&mut store, ()));
        clock.track(call).await.unwrap();

        assert!(started.elapsed() >= Duration::from_millis(300));
    }
}
