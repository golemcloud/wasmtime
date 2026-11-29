#![cfg(feature = "component-model-async")]

use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use std::task::{Context, Poll, Wake, Waker};
use wasmtime::component::{
    Accessor, Component, Destination, FutureProducer, FutureReader, Linker, RuntimeActivityId,
    RuntimeActivityKind, RuntimeInvalidation, RuntimeObservation, Source, StreamConsumer,
    StreamProducer, StreamReader, StreamResult,
};
use wasmtime::{AsContextMut, Config, Engine, Store, StoreContextMut};

#[derive(Default)]
struct WakeCount(AtomicUsize);

impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, SeqCst);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, SeqCst);
    }
}

fn poll<F: Future>(future: Pin<&mut F>, wakes: &Arc<WakeCount>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(&Waker::from(wakes.clone())))
}

struct Background(Arc<AtomicUsize>, bool);

impl Background {
    async fn run(self, _: &Accessor<()>) -> wasmtime::Result<()> {
        self.0.fetch_add(1, SeqCst);
        if self.1 {
            let mut first = true;
            std::future::poll_fn(|cx| {
                if std::mem::take(&mut first) {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
        }
        pending().await
    }
}

struct Producer(Arc<AtomicUsize>);

impl StreamProducer<()> for Producer {
    type Item = u8;
    type Buffer = Option<u8>;

    fn poll_produce<'a>(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: StoreContextMut<'a, ()>,
        _: Destination<'a, u8, Option<u8>>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        self.0.fetch_add(1, SeqCst);
        if finish {
            Poll::Ready(Ok(StreamResult::Cancelled))
        } else {
            Poll::Pending
        }
    }
}

struct Consumer;

#[test]
fn successive_driver_runs_are_ordered_and_saved_wakes_keep_their_run() -> wasmtime::Result<()> {
    fn wake_old_on_clone(old: Waker) -> Waker {
        use std::mem::ManuallyDrop;
        use std::task::{RawWaker, RawWakerVTable};
        fn raw(old: Arc<Waker>) -> RawWaker {
            RawWaker::new(Arc::into_raw(old).cast(), &VTABLE)
        }
        unsafe fn clone(data: *const ()) -> RawWaker {
            // The raw waker owns one Arc; cloning borrows it without consuming it.
            let old = ManuallyDrop::new(unsafe { Arc::<Waker>::from_raw(data.cast()) });
            old.wake_by_ref();
            raw(Arc::clone(&old))
        }
        unsafe fn wake(data: *const ()) {
            let old = unsafe { Arc::<Waker>::from_raw(data.cast()) };
            old.wake_by_ref();
        }
        unsafe fn wake_by_ref(data: *const ()) {
            let old = ManuallyDrop::new(unsafe { Arc::<Waker>::from_raw(data.cast()) });
            old.wake_by_ref();
        }
        unsafe fn drop_waker(data: *const ()) {
            drop(unsafe { Arc::<Waker>::from_raw(data.cast()) });
        }
        const VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop_waker);
        // Every vtable operation preserves or consumes exactly its owned Arc.
        unsafe { Waker::from_raw(raw(Arc::new(old))) }
    }

    let mut config = Config::new();
    config
        .wasm_component_model_async(true)
        .concurrency_support(true);
    let engine = Engine::new(&config)?;
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let mut store = Store::new(&engine, ());
    store
        .as_context_mut()
        .set_runtime_observer(Arc::new(move |event| {
            observed.lock().unwrap().push(event);
        }))?;
    drop(store.run_concurrent(async |_| ()));
    assert!(events.lock().unwrap().is_empty());

    let saved = Arc::new(Mutex::new(None::<Waker>));
    let captured = saved.clone();
    let wakes = Arc::new(WakeCount::default());
    let mut first = Box::pin(store.run_concurrent(async move |_| {
        std::future::poll_fn(|cx| {
            *captured.lock().unwrap() = Some(cx.waker().clone());
            Poll::<()>::Pending
        })
        .await
    }));
    assert!(poll(first.as_mut(), &wakes).is_pending());
    drop(first);
    let parent = wake_old_on_clone(saved.lock().unwrap().as_ref().unwrap().clone());
    let before = wakes.0.load(SeqCst);
    let mut second = Box::pin(store.run_concurrent(async |_| ()));
    assert!(
        second
            .as_mut()
            .poll(&mut Context::from_waker(&parent))
            .is_ready()
    );
    drop(second);
    assert!(wakes.0.load(SeqCst) > before);
    let polls = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| {
            if let RuntimeObservation::DriverInvalidated {
                run,
                reason: RuntimeInvalidation::Poll,
                ..
            } = event
            {
                Some(*run)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(polls.len(), 2);
    assert!(polls[0] < polls[1]);
    {
        let events = events.lock().unwrap();
        let old_wake = events.iter().position(|event| matches!(event,
            RuntimeObservation::DriverInvalidated { run, reason: RuntimeInvalidation::Wake, .. } if *run == polls[0])).unwrap();
        let new_poll = events.iter().position(|event| matches!(event,
            RuntimeObservation::DriverInvalidated { run, reason: RuntimeInvalidation::Poll, .. } if *run == polls[1])).unwrap();
        assert!(old_wake < new_poll);
    }
    saved.lock().unwrap().as_ref().unwrap().wake_by_ref();
    assert!(
        matches!(events.lock().unwrap().last(), Some(RuntimeObservation::DriverInvalidated { run, reason: RuntimeInvalidation::Wake, .. }) if *run == polls[0])
    );
    Ok(())
}

#[test]
fn consumer_poll_activity_is_live_and_not_reused_after_drop() -> wasmtime::Result<()> {
    struct BufferedProducer;
    impl StreamProducer<()> for BufferedProducer {
        type Item = u8;
        type Buffer = Option<u8>;

        fn poll_produce<'a>(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: StoreContextMut<'a, ()>,
            mut destination: Destination<'a, u8, Option<u8>>,
            finish: bool,
        ) -> Poll<wasmtime::Result<StreamResult>> {
            if finish {
                Poll::Ready(Ok(StreamResult::Cancelled))
            } else {
                destination.set_buffer(Some(42));
                Poll::Ready(Ok(StreamResult::Completed))
            }
        }
    }

    struct ObservedConsumer {
        events: Arc<Mutex<Vec<RuntimeObservation>>>,
        seen: Arc<Mutex<Vec<RuntimeActivityId>>>,
        dropped: Arc<AtomicUsize>,
    }
    impl Drop for ObservedConsumer {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, SeqCst);
        }
    }
    impl StreamConsumer<()> for ObservedConsumer {
        type Item = u8;

        fn poll_consume(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            store: StoreContextMut<'_, ()>,
            _: Source<'_, u8>,
            _: bool,
        ) -> Poll<wasmtime::Result<StreamResult>> {
            let activity = store.runtime_activity().expect("consumer poll has an ID");
            let events = self.events.lock().unwrap();
            assert!(events.iter().any(|event| matches!(event,
                RuntimeObservation::ActivityStarted {
                    activity: started, kind: RuntimeActivityKind::Transfer,
                } if *started == activity)));
            assert!(!events.iter().any(|event| matches!(event,
                RuntimeObservation::ActivityFinished { activity: finished }
                    if *finished == activity)));
            self.seen.lock().unwrap().push(activity);
            Poll::Pending
        }
    }

    let mut config = Config::new();
    config.wasm_component_model_async(true);
    let engine = Engine::new(&config)?;
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let dropped = Arc::new(AtomicUsize::new(0));
    let wakes = Arc::new(WakeCount::default());
    let mut previous = None;
    for iteration in 0..2 {
        let mut store = Store::new(&engine, ());
        let observed = events.clone();
        store
            .as_context_mut()
            .set_runtime_observer(Arc::new(move |event| {
                observed.lock().unwrap().push(event);
            }))?;
        let before = seen.lock().unwrap().len();
        StreamReader::new(&mut store, BufferedProducer)?.pipe(
            &mut store,
            ObservedConsumer {
                events: events.clone(),
                seen: seen.clone(),
                dropped: dropped.clone(),
            },
        )?;
        assert_eq!(store.as_context_mut().runtime_activity(), None);
        let mut driver = Box::pin(store.run_concurrent(async |_| pending::<()>().await));
        assert!(poll(driver.as_mut(), &wakes).is_pending());
        let activity = seen.lock().unwrap()[before];
        assert_ne!(Some(activity), previous);
        assert!(
            seen.lock().unwrap()[before..]
                .iter()
                .all(|id| *id == activity)
        );
        drop(driver);
        assert_eq!(store.as_context_mut().runtime_activity(), None);
        assert_eq!(dropped.load(SeqCst), iteration);
        assert!(!events.lock().unwrap().iter().any(|event| matches!(event,
            RuntimeObservation::ActivityFinished { activity: finished }
                if *finished == activity)));
        drop(store);
        assert_eq!(dropped.load(SeqCst), iteration + 1);
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| matches!(event,
            RuntimeObservation::ActivityFinished { activity: finished }
                if *finished == activity))
                .count(),
            1
        );
        previous = Some(activity);
    }
    Ok(())
}

#[test]
fn transfer_poll_activity_is_scoped_and_store_local() -> wasmtime::Result<()> {
    struct ObservedProducer {
        seen: Arc<Mutex<Vec<RuntimeActivityId>>>,
        nested: Store<()>,
        panic: bool,
    }
    impl StreamProducer<()> for ObservedProducer {
        type Item = u8;
        type Buffer = Option<u8>;

        fn poll_produce<'a>(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            store: StoreContextMut<'a, ()>,
            _: Destination<'a, u8, Option<u8>>,
            _: bool,
        ) -> Poll<wasmtime::Result<StreamResult>> {
            let activity = store.runtime_activity().expect("transfer poll has an ID");
            self.seen.lock().unwrap().push(activity);
            assert_eq!(self.nested.as_context_mut().runtime_activity(), None);
            assert_eq!(store.runtime_activity(), Some(activity));
            assert!(!self.panic, "producer panic");
            Poll::Pending
        }
    }

    let mut config = Config::new();
    config.wasm_component_model_async(true);
    let engine = Engine::new(&config)?;
    let mut ids = Vec::new();
    for panic in [false, false, true] {
        let mut store = Store::new(&engine, ());
        let events = Arc::new(Mutex::new(Vec::new()));
        let observed = events.clone();
        store
            .as_context_mut()
            .set_runtime_observer(Arc::new(move |event| {
                observed.lock().unwrap().push(event);
            }))?;
        let seen = Arc::new(Mutex::new(Vec::new()));
        StreamReader::new(
            &mut store,
            ObservedProducer {
                seen: seen.clone(),
                nested: Store::new(&engine, ()),
                panic,
            },
        )?
        .pipe(&mut store, Consumer)?;
        assert_eq!(store.as_context_mut().runtime_activity(), None);
        let transfer = events
            .lock()
            .unwrap()
            .iter()
            .find_map(|event| match event {
                RuntimeObservation::ActivityStarted {
                    activity,
                    kind: RuntimeActivityKind::Transfer,
                } => Some(*activity),
                _ => None,
            })
            .unwrap();
        assert!(!ids.contains(&transfer));
        ids.push(transfer);
        let wakes = Arc::new(WakeCount::default());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut driver = Box::pin(store.run_concurrent(async |_| pending::<()>().await));
            assert!(poll(driver.as_mut(), &wakes).is_pending());
        }));
        assert_eq!(outcome.is_err(), panic);
        assert!(!seen.lock().unwrap().is_empty());
        assert!(seen.lock().unwrap().iter().all(|id| *id == transfer));
        assert_eq!(store.as_context_mut().runtime_activity(), None);
        drop(store);
        assert!(events.lock().unwrap().iter().any(|event| matches!(event,
            RuntimeObservation::ActivityFinished { activity } if *activity == transfer)));
    }
    Ok(())
}

impl StreamConsumer<()> for Consumer {
    type Item = u8;

    fn poll_consume(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: StoreContextMut<'_, ()>,
        _: Source<'_, u8>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        if finish {
            Poll::Ready(Ok(StreamResult::Cancelled))
        } else {
            Poll::Pending
        }
    }
}

const GUEST_FUTURE_COMPONENT: &str = r#"
(component
  (core module $libc (memory (export "memory") 1))
  (core instance $libc (instantiate $libc))
  (core module $m
    (import "" "future.read" (func $read (param i32 i32) (result i32)))
    (import "" "waitable.join" (func $join (param i32 i32)))
    (import "" "waitable-set.new" (func $new (result i32)))
    (import "" "waitable-set.wait" (func $wait (param i32 i32) (result i32)))
    (func (export "run") (param $future i32) (local $set i32)
      (call $read (local.get $future) (i32.const 0x100))
      i32.const -1 i32.ne if unreachable end
      (local.set $set (call $new))
      (call $join (local.get $future) (local.get $set))
      (drop (call $wait (local.get $set) (i32.const 0x200)))))
  (type $future (future u32))
  (core func $read (canon future.read $future async (memory (core memory $libc "memory"))))
  (canon waitable.join (core func $join))
  (canon waitable-set.new (core func $new))
  (canon waitable-set.wait (memory (core memory $libc "memory")) (core func $wait))
  (core instance $i (instantiate $m (with "" (instance
    (export "future.read" (func $read))
    (export "waitable.join" (func $join))
    (export "waitable-set.new" (func $new))
    (export "waitable-set.wait" (func $wait))))))
  (func (export "run") async (param "future" $future)
    (canon lift (core func $i "run") (memory (core memory $libc "memory")))))
"#;

struct YieldFuture(bool, Arc<Mutex<Vec<Option<RuntimeActivityId>>>>);

impl FutureProducer<()> for YieldFuture {
    type Item = u32;

    fn poll_produce(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<'_, ()>,
        finish: bool,
    ) -> Poll<wasmtime::Result<Option<Self::Item>>> {
        self.1.lock().unwrap().push(store.runtime_activity());
        if finish {
            Poll::Ready(Ok(None))
        } else if std::mem::replace(&mut self.0, true) {
            Poll::Ready(Ok(Some(42)))
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

#[test]
fn background_activity_outlives_driver_until_store_drop() -> wasmtime::Result<()> {
    struct PendingTask(Arc<Mutex<Option<RuntimeActivityId>>>);
    impl PendingTask {
        async fn run(self, accessor: &Accessor<()>) -> wasmtime::Result<()> {
            *self.0.lock().unwrap() = accessor.runtime_activity();
            pending().await
        }
    }

    let mut config = Config::new();
    config.wasm_component_model_async(true);
    let engine = Engine::new(&config)?;
    let mut store = Store::new(&engine, ());
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    store
        .as_context_mut()
        .set_runtime_observer(Arc::new(move |event| {
            observed.lock().unwrap().push(event);
        }))?;
    let seen = Arc::new(Mutex::new(None));
    let task = PendingTask(seen.clone());
    store
        .as_context_mut()
        .spawn(async move |accessor| task.run(accessor).await)?;
    let activity = match events.lock().unwrap().as_slice() {
        [
            RuntimeObservation::ActivityStarted {
                activity,
                kind: RuntimeActivityKind::Background,
            },
        ] => *activity,
        events => panic!("background task must remain live after admission: {events:?}"),
    };
    let finishes = || {
        events.lock().unwrap().iter().filter(|event| matches!(event,
        RuntimeObservation::ActivityFinished { activity: finished } if *finished == activity
    )).count()
    };
    let wakes = Arc::new(WakeCount::default());
    let mut driver = Box::pin(store.run_concurrent(async |_| pending::<()>().await));
    assert!(poll(driver.as_mut(), &wakes).is_pending());
    assert_eq!(*seen.lock().unwrap(), Some(activity));
    assert_eq!(finishes(), 0);
    drop(driver);
    assert_eq!(finishes(), 0, "driver loss does not remove the stored task");
    drop(store);
    assert_eq!(finishes(), 1);
    Ok(())
}

#[test]
fn provisional_transfer_activities_outlive_driver_until_store_drop() -> wasmtime::Result<()> {
    let mut config = Config::new();
    config.wasm_component_model_async(true);
    let engine = Engine::new(&config)?;
    let mut store = Store::new(&engine, ());
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    store
        .as_context_mut()
        .set_runtime_observer(Arc::new(move |event| {
            observed.lock().unwrap().push(event);
        }))?;

    StreamReader::new(&mut store, Producer(Arc::new(AtomicUsize::new(0))))?
        .pipe(&mut store, Consumer)?;
    let transfers = || {
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                RuntimeObservation::ActivityStarted {
                    activity,
                    kind: RuntimeActivityKind::Transfer,
                } => Some(*activity),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let finishes = |activities: &[RuntimeActivityId]| {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| match event {
                RuntimeObservation::ActivityFinished { activity } => activities.contains(activity),
                _ => false,
            })
            .count()
    };
    let transfers = transfers();
    assert!(!transfers.is_empty());
    assert_eq!(finishes(&transfers), 0);

    let wakes = Arc::new(WakeCount::default());
    let mut driver = Box::pin(store.run_concurrent(async |_| pending::<()>().await));
    assert!(poll(driver.as_mut(), &wakes).is_pending());
    assert_eq!(finishes(&transfers), 0);
    drop(driver);
    assert_eq!(finishes(&transfers), 0);
    drop(store);
    assert_eq!(finishes(&transfers), transfers.len());
    Ok(())
}

#[test]
fn observation_distinguishes_runnable_work_from_blocking() -> wasmtime::Result<()> {
    let mut config = Config::new();
    config.wasm_component_model(true);
    config.wasm_component_model_async(true);
    let engine = Engine::new(&config)?;
    let events = Arc::new(Mutex::new(Vec::new()));
    let wakes = Arc::new(WakeCount::default());

    let mut store = Store::new(&engine, ());
    let observed = events.clone();
    store
        .as_context_mut()
        .set_runtime_observer(Arc::new(move |event| observed.lock().unwrap().push(event)))?;

    // The root queues work during the final poll after queue inspection. The driver must take
    // another turn instead of publishing blocked and relying on a wake which does not exist.
    let started = Arc::new(AtomicUsize::new(0));
    let count = started.clone();
    let mut root_polls = 0;
    let mut driver = Box::pin(store.run_concurrent(async move |accessor| {
        std::future::poll_fn(|_| {
            root_polls += 1;
            if root_polls == 2 {
                let task = Background(count.clone(), false);
                accessor
                    .spawn(async move |accessor| task.run(accessor).await)
                    .unwrap();
            }
            Poll::<()>::Pending
        })
        .await
    }));
    assert!(poll(driver.as_mut(), &wakes).is_pending());
    assert_eq!(started.load(SeqCst), 1);
    drop(driver);
    drop(store);

    // A yielding batch returns Pending for fairness while admitted tasks remain runnable. No
    // blocked event may describe that poll; once all tasks park, a later poll may publish one.
    let mut store = Store::new(&engine, ());
    let observed = events.clone();
    store
        .as_context_mut()
        .set_runtime_observer(Arc::new(move |event| observed.lock().unwrap().push(event)))?;
    let started = Arc::new(AtomicUsize::new(0));
    for _ in 0..128 {
        let task = Background(started.clone(), true);
        store
            .as_context_mut()
            .spawn(async move |accessor| task.run(accessor).await)?;
    }
    let before = events.lock().unwrap().len();
    let mut driver = Box::pin(store.run_concurrent(async |_| pending::<()>().await));
    assert!(poll(driver.as_mut(), &wakes).is_pending());
    assert!(started.load(SeqCst) < 128);
    assert!(
        !events.lock().unwrap()[before..]
            .iter()
            .any(|event| matches!(event, RuntimeObservation::DriverBlocked { .. }))
    );
    while started.load(SeqCst) < 128 {
        assert!(poll(driver.as_mut(), &wakes).is_pending());
    }
    for _ in 0..16 {
        let before = wakes.0.load(SeqCst);
        assert!(poll(driver.as_mut(), &wakes).is_pending());
        if wakes.0.load(SeqCst) == before {
            break;
        }
    }
    let blocked = events
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|event| match event {
            RuntimeObservation::DriverBlocked { run, generation } => Some((*run, *generation)),
            _ => None,
        })
        .expect("parked runtime publishes blocked");
    drop(driver);
    drop(store);
    assert!(events.lock().unwrap().iter().any(|event| matches!(event,
        RuntimeObservation::DriverInvalidated { run, generation, reason: RuntimeInvalidation::DriverDrop }
        if *run == blocked.0 && *generation > blocked.1)));

    // Transfers are runtime activity even when no host import exists.
    let mut store = Store::new(&engine, ());
    let observed = events.clone();
    store
        .as_context_mut()
        .set_runtime_observer(Arc::new(move |event| observed.lock().unwrap().push(event)))?;
    let produced = Arc::new(AtomicUsize::new(0));
    StreamReader::new(&mut store, Producer(produced.clone()))?.pipe(&mut store, Consumer)?;
    let mut driver = Box::pin(store.run_concurrent(async |_| pending::<()>().await));
    assert!(poll(driver.as_mut(), &wakes).is_pending());
    assert!(produced.load(SeqCst) > 0);
    drop(driver);
    drop(store);

    let events = events.lock().unwrap();
    let starts = events
        .iter()
        .filter(|event| matches!(event, RuntimeObservation::ActivityStarted { .. }))
        .count();
    let finishes = events
        .iter()
        .filter(|event| matches!(event, RuntimeObservation::ActivityFinished { .. }))
        .count();
    assert_eq!(starts, finishes);
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeObservation::ActivityStarted {
            kind: RuntimeActivityKind::Root,
            ..
        }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeObservation::ActivityStarted {
            kind: RuntimeActivityKind::Background,
            ..
        }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeObservation::ActivityStarted {
            kind: RuntimeActivityKind::Transfer,
            ..
        }
    )));
    Ok(())
}

#[tokio::test]
async fn guest_future_transfer_is_observed_from_admission_through_dispatch() -> wasmtime::Result<()>
{
    let mut config = Config::new();
    config.wasm_component_model_async(true);
    config.wasm_component_model_more_async_builtins(true);
    let engine = Engine::new(&config)?;
    let component = Component::new(&engine, GUEST_FUTURE_COMPONENT)?;
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut store = Store::new(&engine, ());
    let observed = events.clone();
    store
        .as_context_mut()
        .set_runtime_observer(Arc::new(move |event| observed.lock().unwrap().push(event)))?;
    let instance = Linker::new(&engine)
        .instantiate_async(&mut store, &component)
        .await?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let reader = FutureReader::new(&mut store, YieldFuture(false, seen.clone()))?;
    instance
        .get_typed_func::<(FutureReader<u32>,), ()>(&mut store, "run")?
        .call_async(&mut store, (reader,))
        .await?;
    assert_eq!(store.as_context_mut().runtime_activity(), None);
    drop(store);

    let events = events.lock().unwrap();
    let transfer = events.iter().find_map(|event| match event {
        RuntimeObservation::ActivityStarted {
            activity,
            kind: RuntimeActivityKind::Transfer,
        } => Some(*activity),
        _ => None,
    });
    let transfer = transfer.expect("guest future read registers transfer activity");
    assert!(seen.lock().unwrap().len() >= 2);
    assert_eq!(seen.lock().unwrap()[0], None);
    assert!(
        seen.lock().unwrap()[1..]
            .iter()
            .all(|id| *id == Some(transfer))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeObservation::ActivityFinished { activity }
            if *activity == transfer
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeObservation::ActivityStarted {
            kind: RuntimeActivityKind::GuestCall,
            ..
        }
    )));
    Ok(())
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_pending_synchronously_lowered_import_reports_that_it_holds_its_caller()
-> wasmtime::Result<()> {
    let mut config = Config::new();
    config.wasm_component_model_async(true);
    let engine = Engine::new(&config)?;
    let component = Component::new(
        &engine,
        r#"
        (component
            (import "ready" (func $ready async))
            (import "pending" (func $pending async))
            (core func $ready (canon lower (func $ready)))
            (core func $pending (canon lower (func $pending)))
            (core module $m
                (import "" "ready" (func $ready))
                (import "" "pending" (func $pending))
                (func (export "run") call $ready call $pending))
            (core instance $i (instantiate $m (with "" (instance
                (export "ready" (func $ready))
                (export "pending" (func $pending))))))
            (func (export "run") async (canon lift (core func $i "run"))))
    "#,
    )?;
    let mut linker = Linker::new(&engine);
    linker
        .root()
        .func_wrap_concurrent("ready", |_: &Accessor<()>, (): ()| {
            Box::pin(async { Ok(()) })
        })?;
    linker
        .root()
        .func_wrap_concurrent("pending", |_: &Accessor<()>, (): ()| {
            Box::pin(async {
                tokio::task::yield_now().await;
                Ok(())
            })
        })?;
    let mut store = Store::new(&engine, ());
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    store
        .as_context_mut()
        .set_runtime_observer(Arc::new(move |event| observed.lock().unwrap().push(event)))?;
    let instance = linker.instantiate_async(&mut store, &component).await?;
    let run = instance.get_typed_func::<(), ()>(&mut store, "run")?;
    store
        .run_concurrent(async |accessor| run.call_concurrent(accessor, ()).await)
        .await??;

    let events = events.lock().unwrap();
    let imports = events
        .iter()
        .filter_map(|event| match event {
            RuntimeObservation::ActivityStarted {
                activity,
                kind: RuntimeActivityKind::Import,
            } => Some(*activity),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(imports.len(), 2);
    let position = |predicate: &dyn Fn(&RuntimeObservation) -> bool| {
        events.iter().position(|event| predicate(event))
    };
    let holds = |activity: RuntimeActivityId| {
        position(
            &|event| matches!(event, RuntimeObservation::ImportHoldsCaller { activity: held } if *held == activity),
        )
    };
    let finished = |activity: RuntimeActivityId| {
        position(
            &|event| matches!(event, RuntimeObservation::ActivityFinished { activity: done } if *done == activity),
        )
    };
    assert_eq!(
        holds(imports[0]),
        None,
        "an import that completes at once holds no caller"
    );
    let held = holds(imports[1]).expect("the pending import holds its caller");
    assert!(held < finished(imports[1]).expect("the pending import finished"));
    Ok(())
}
