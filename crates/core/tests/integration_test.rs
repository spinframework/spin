use std::{
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};

use anyhow::Context;
use serde_json::json;
use spin_core::{AsState, Component, Config, Engine, State, Store, StoreBuilder, Trap};
use spin_factor_wasi::{DummyFilesMounter, WasiFactor};
use spin_factors::{App, AsInstanceState, RuntimeFactors};
use spin_locked_app::locked::LockedApp;
use tokio::fs;

#[tokio::test(flavor = "multi_thread")]
async fn test_max_memory_size_obeyed() {
    let max = 10_000_000;
    let alloc = max / 10;
    run_test(
        ["alloc", &format!("{alloc}")],
        |store_builder| {
            store_builder.max_memory_size(max);
        },
        |_| {},
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn test_max_memory_size_violated() {
    let max = 10_000_000;
    let alloc = max * 2;
    let err = run_test(
        ["alloc", &format!("{alloc}")],
        |store_builder| {
            store_builder.max_memory_size(max);
        },
        |_| {},
    )
    .await
    .unwrap_err();
    assert!(format!("{err:?}").contains("command failed"))
}

// FIXME: racy timing test
#[tokio::test(flavor = "multi_thread")]
async fn test_set_deadline_obeyed() {
    run_test(
        ["sleep", "20"],
        |_| {},
        |store| {
            store.set_deadline(Instant::now() + Duration::from_millis(10000));
        },
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn test_set_deadline_violated() {
    let err = run_test(
        ["sleep", "100"],
        |_| {},
        |store| {
            store.set_deadline(Instant::now() + Duration::from_millis(10));
        },
    )
    .await
    .unwrap_err();
    let trap = err.downcast::<Trap>().expect("trap");
    assert_eq!(trap, Trap::Interrupt);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_panic() {
    let err = run_test(["panic"], |_| {}, |_| {}).await.unwrap_err();
    let trap = err.downcast::<Trap>().expect("trap");
    assert_eq!(trap, Trap::UnreachableCodeReached);
}

const BUSY_LOOP_COMPONENT: &str = r#"
    (component
        (core module $m
            (func (export "busy")
                (loop (br 0))
            )
        )
        (core instance $i (instantiate $m))
        (func (export "busy") (canon lift (core func $i "busy")))
    )
"#;

async fn instantiate_busy_loop(
    engine: &Engine<State>,
    update_store: impl FnOnce(&mut Store<State>),
) -> (
    Store<State>,
    spin_core::wasmtime::component::TypedFunc<(), ()>,
) {
    let component = Component::new(engine.as_ref(), BUSY_LOOP_COMPONENT).unwrap();
    let instance_pre = engine.instantiate_pre(&component).unwrap();
    let mut store = engine.store_builder().build(State::default()).unwrap();
    update_store(&mut store);
    let instance = instance_pre.instantiate_async(&mut store).await.unwrap();
    let func = instance
        .get_typed_func::<(), ()>(&mut store, "busy")
        .unwrap();
    (store, func)
}

fn assert_busy_loop_yields_on_single_epoch_tick(update_store: impl FnOnce(&mut Store<State>)) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();

    let mut builder = Engine::builder(&Config::default()).unwrap();
    builder.epoch_ticker_thread(false);
    let engine = builder.build();
    let (mut store, func) = rt.block_on(instantiate_busy_loop(&engine, update_store));

    let (started_tx, started_rx) = mpsc::channel();
    let guest = rt.spawn(async move {
        started_tx.send(()).unwrap();
        func.call_async(&mut store, ()).await
    });
    started_rx.recv().unwrap();

    let (done_tx, done_rx) = mpsc::channel();
    rt.spawn(async move {
        done_tx.send(()).unwrap();
    });

    // A single epoch increment must yield past Tokio's LIFO slot so queued
    // tasks on the same worker thread can run immediately.
    engine.as_ref().increment_epoch();

    if done_rx.recv_timeout(Duration::from_secs(2)).is_err() {
        rt.shutdown_background();
        panic!("queued task did not run after a single epoch tick");
    }
    assert!(!guest.is_finished());

    guest.abort();
    while !guest.is_finished() {
        engine.as_ref().increment_epoch();
        std::thread::yield_now();
    }
    let err = rt.block_on(guest).unwrap_err();
    assert!(err.is_cancelled());
}

#[test]
fn test_cpu_busy_guest_yields_on_single_epoch_tick() {
    assert_busy_loop_yields_on_single_epoch_tick(|_| {});
}

#[test]
fn test_set_deadline_cpu_busy_guest_yields_before_deadline() {
    assert_busy_loop_yields_on_single_epoch_tick(|store| {
        store.set_deadline(Instant::now() + Duration::from_secs(10));
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn test_set_deadline_interrupts_cpu_busy_guest() {
    let engine = Engine::builder(&Config::default()).unwrap().build();
    let (mut store, func) = instantiate_busy_loop(&engine, |store| {
        store.set_deadline(Instant::now() + Duration::from_millis(50));
    })
    .await;

    let err = func.call_async(&mut store, ()).await.unwrap_err();
    let trap = err.downcast::<Trap>().expect("trap");
    assert_eq!(trap, Trap::Interrupt);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_set_deadline_in_past_interrupts_immediately() {
    let mut builder = Engine::builder(&Config::default()).unwrap();
    builder.epoch_ticker_thread(false);
    let engine = builder.build();
    let past = Instant::now()
        .checked_sub(Duration::from_millis(1))
        .unwrap_or_else(Instant::now);
    let (mut store, func) = instantiate_busy_loop(&engine, |store| {
        store.set_deadline(past);
    })
    .await;

    let err = func.call_async(&mut store, ()).await.unwrap_err();
    let trap = err.downcast::<Trap>().expect("trap");
    assert_eq!(trap, Trap::Interrupt);
}

#[derive(RuntimeFactors)]
struct TestFactors {
    wasi: WasiFactor,
}

struct TestState {
    core: State,
    factors: TestFactorsInstanceState,
}

impl AsState for TestState {
    fn as_state(&mut self) -> &mut State {
        &mut self.core
    }
}

impl AsInstanceState<TestFactorsInstanceState> for TestState {
    fn as_instance_state(&mut self) -> &mut TestFactorsInstanceState {
        &mut self.factors
    }
}

async fn run_test(
    args: impl IntoIterator<Item = &'_ str>,
    update_store_builder: impl FnOnce(&mut StoreBuilder),
    update_store: impl FnOnce(&mut Store<TestState>),
    // FIXME: this should be `anyhow::Error` and below there should be no usages
    // of `map_err(wasmtime::Error::from_anyhow)` ideally. That requires
    // bytecodealliance/wasmtime#12689 to be released first. Once that's
    // released switch this back to `anyhow::Result` and delete usages of
    // `from_anyhow` below.
) -> wasmtime::Result<()> {
    let mut factors = TestFactors {
        wasi: WasiFactor::new(DummyFilesMounter),
    };

    let mut config = Config::default();
    config
        .wasmtime_config()
        .wasm_backtrace_details(wasmtime::WasmBacktraceDetails::Enable);

    let mut builder = Engine::builder(&config).unwrap();
    factors.init(builder.linker())?;
    let engine = builder.build();

    let mut store_builder = engine.store_builder();
    update_store_builder(&mut store_builder);

    let locked: LockedApp = serde_json::from_value(json!({
        "spin_lock_version": 1,
        "triggers": [],
        "components": [{
            "id": "test-component",
            "source": {
                "content_type": "application/wasm",
                "content": {},
            },
        }]
    }))?;
    let app = App::new("test-app", locked);
    let configured_app = factors.configure_app(app, Default::default())?;
    let mut builders = factors.prepare(&configured_app, "test-component")?;
    builders.wasi().args(args);
    let instance_state = factors.build_instance_state(builders)?;
    let state = TestState {
        core: State::default(),
        factors: instance_state,
    };

    let mut store = store_builder
        .build(state)
        .map_err(wasmtime::Error::from_anyhow)?;
    update_store(&mut store);

    let module_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-programs/core-wasi-test.wasm");
    let module_bytes = fs::read(module_path).await?;
    let component = spin_componentize::componentize_if_necessary(&module_bytes)
        .map_err(wasmtime::Error::from_anyhow)?;
    let component = Component::new(engine.as_ref(), &component)?;
    let instance_pre = engine
        .instantiate_pre(&component)
        .map_err(wasmtime::Error::from_anyhow)?;
    let instance = instance_pre.instantiate_async(&mut store).await?;
    let func = {
        let func = instance
            .get_export_index(&mut store, None, "wasi:cli/run@0.2.0")
            .and_then(|i| instance.get_export_index(&mut store, Some(&i), "run"))
            .context("missing the expected 'wasi:cli/run@0.2.0/run' function")
            .map_err(wasmtime::Error::from_anyhow)?;
        instance.get_typed_func::<(), (Result<(), ()>,)>(&mut store, &func)?
    };

    func.call_async(&mut store, ())
        .await?
        .0
        .map_err(|()| wasmtime::format_err!("command failed"))
}
