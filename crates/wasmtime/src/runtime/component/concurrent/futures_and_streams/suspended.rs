//! Capture and restore of guest tasks that wait in their async callback, for
//! runtime snapshots.
//!
//! An async-lifted task that waits has returned `WAIT` and a waitable set to
//! the runtime, so it has no native stack. All that the runtime still knows of
//! it is a small amount of data, plus the host calls that it waits for. A
//! restore puts that data into a fresh instance. The next call of the task's
//! export then takes the place of the call that created the task: it does not
//! enter the guest.
//!
//! The tasks share the guest's memory and handles, so none may run while
//! another is missing: it could drop a waitable set that only looks unused.
//! The last of the continuing calls therefore continues all tasks in one step.
//! It lets each act as if its export had just returned `WAIT` again, and then
//! starts the embedder's replacements of the host calls.
//!
//! Streams with both ends in the guest are carried because the bindings of
//! common guests need them, even when their WIT has no stream. With its feature
//! `inter-task-wakeup`, `wit-bindgen` for Rust gives each task that sleeps a
//! stream without payload and leaves a read of it pending, so that another
//! task can wake it with a write.
//!
//! The capture destructures each runtime structure without `..`, so a new
//! field does not compile until this module carries it, refuses it, or states
//! why it is at rest.

use super::*;
use crate::component::concurrent::{
    Caller, CurrentThread, GuestTask, GuestThread, GuestThreadState, HostCall, HostTask,
    HostTaskState, RuntimeActivityId, SyncResult, TaskGroupId, WaitMode, WaitableSet, WakeOnCancel,
    callback_code,
};
use crate::component::snapshot::{HandleTablesImage, InstanceHandlesImage, handle_slots};
use crate::component::{Accessor, ComponentNamedList, Func};
use crate::store::StoreId;
use crate::vm::component::{AsyncSlot, CallContext, RESERVED_REP, TypedResourceIndex};
use alloc::collections::{BTreeMap, BTreeSet};
use wasmtime_environ::NUM_COMPONENT_CONTEXT_SLOTS;
use wasmtime_environ::component::{
    CanonicalOptions, CanonicalOptionsDataModel, Export, ExportIndex, TypeFuncIndex,
    TypeResourceTable, TypeResourceTableIndex,
};

/// The guest tasks of a component instance that wait in their async callback,
/// and what they wait for.
///
/// This is plain data without references to the store, so an embedder can
/// encode it as it likes.
///
/// An image must be restored into the same component, compiled by the same
/// Wasmtime version, that it was captured from, and must be unchanged. The
/// embedder has to ensure this, for example with a hash of the component and a
/// digest of the image. The checks of [`Instance::restore_suspended`] only
/// prevent accesses out of bounds and inconsistent handles. They do not detect
/// an image of another component, or a call whose type and canonical options
/// do not belong together. Such an image can corrupt the state of the guest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SuspendedImage {
    /// The tasks, in the order in which the next export calls continue them.
    pub tasks: Vec<TaskImage>,
    /// Every waitable set, including those that no task waits on.
    pub sets: Vec<WaitableSetImage>,
    /// The pending async-lowered host calls, in the order in which they
    /// started in the captured store. They start again in this order.
    pub calls: Vec<CallImage>,
    /// The streams that have both ends in the guest.
    pub streams: Vec<StreamImage>,
}

/// What the captured store and its embedder know about a [`SuspendedImage`]
/// and the image does not hold, because it means nothing outside of this
/// process.
#[derive(Clone, Debug, Default)]
pub struct SuspendedLocals {
    /// The context from [`StoreContextMut::set_guest_task_context`] of each of
    /// [`SuspendedImage::tasks`]. Its pending host calls have the same one.
    ///
    /// The embedder must carry these itself, or discard the image if it
    /// cannot, and give them to [`Instance::restore_suspended`].
    pub contexts: Vec<Option<Arc<dyn Any + Send + Sync>>>,
    /// The activity of each of [`SuspendedImage::calls`] that the store's
    /// [`RuntimeObserver`](crate::component::RuntimeObserver) saw, if there is
    /// an observer. With it, the embedder finds its own record of a call.
    pub activities: Vec<Option<RuntimeActivityId>>,
}

/// A guest task that waits in its async callback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskImage {
    /// The runtime (sub)component instance that the task runs in.
    pub instance: u32,
    /// The component's index of the export that the host called.
    pub export: u32,
    /// The guest's `context.{get,set}` slots.
    pub context: [u32; NUM_COMPONENT_CONTEXT_SLOTS],
    /// The guest's index of the thread of the task.
    pub thread: u32,
    /// The guest handle of the waitable set that the task waits on.
    pub set: u32,
}

/// A waitable set without undelivered events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitableSetImage {
    /// The runtime (sub)component instance that holds the handle.
    pub instance: u32,
    /// The guest handle.
    pub handle: u32,
}

/// An async-lowered host call that has not completed. The embedder puts it
/// back in flight with [`CallImage::reissue`] or
/// [`CallImage::reissue_concurrent`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallImage {
    /// The position in [`SuspendedImage::tasks`] of the task that made the
    /// call.
    pub task: u32,
    /// The guest's subtask handle.
    pub handle: u32,
    /// The guest handle of the waitable set that the subtask is in.
    pub set: Option<u32>,
    /// The component's index of the type of the called function.
    pub ty: u32,
    /// The component's index of the canonical options of the call.
    pub options: u32,
    /// Where the result goes in linear memory, or 0 for a call without result.
    pub retptr: u32,
    /// The `own` handles of the guest that the call borrows, such as the `self`
    /// of a method, in the order in which it borrowed them. A handle that the
    /// call borrows twice is in here twice.
    ///
    /// The reissued call borrows them again, so the guest cannot drop them
    /// until it has completed. The host does not get the borrowed resources
    /// again. The embedder finds them with the handles in
    /// [`HandleTablesImage`], as it recreated them in
    /// [`Instance::restore_handle_tables`].
    pub lends: Vec<LendImage>,
}

/// An `own` handle that a pending host call borrows. The handle is in the same
/// (sub)component instance as the task that made the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LendImage {
    /// The guest handle.
    pub handle: u32,
    /// The component's resource table type of the handle, as in
    /// [`HandleSlot::Own`](crate::component::snapshot::HandleSlot::Own).
    pub table: u32,
}

/// A stream that has both ends in the same (sub)component instance and
/// carries no undelivered event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamImage {
    /// The runtime (sub)component instance that holds both handles.
    pub instance: u32,
    /// The component's stream table type of both handles.
    pub ty: u32,
    /// The writable end.
    pub write: StreamEndImage,
    /// The readable end.
    pub read: StreamEndImage,
    /// The read that waits for a write.
    pub pending_read: Option<StreamReadImage>,
}

/// The guest handle of one end of a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamEndImage {
    /// The guest handle.
    pub handle: u32,
    /// The guest handle of the waitable set that the end is in.
    pub set: Option<u32>,
}

/// A guest read that waits for a write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamReadImage {
    /// The position in [`SuspendedImage::tasks`] of the task that reads.
    pub task: u32,
    /// The component's index of the canonical options of the read.
    pub options: u32,
    /// The guest's buffer in linear memory.
    pub address: u32,
    /// The number of items that fit into the buffer.
    pub count: u32,
}

/// Where a waitable came from, as far as an image needs it.
///
/// The store reuses the ids of tasks and threads, so an id does not tell
/// whether a task still is the one that made a call. The number of its export
/// call does.
#[derive(Clone, Copy)]
pub(crate) enum Origin {
    /// The host called this export.
    Export {
        /// The number of the call in its store.
        seq: u64,
        export: ExportIndex,
    },
    /// The guest made this async-lowered host call.
    HostCall(CallSite),
    /// The number of the export call whose task made the last read of this
    /// readable end. It is `None` for a task that the host did not call.
    Read(Option<u64>),
}

/// An async-lowered host call that did not complete at once.
#[derive(Clone, Copy)]
pub(crate) struct CallSite {
    /// The number of the call in its store.
    seq: u64,
    /// The number of the export call whose task made this call. It is `None`
    /// for a task that the host did not call.
    caller: Option<u64>,
    ty: TypeFuncIndex,
    options: OptionsIndex,
    retptr: usize,
}

/// The state of this module in a store.
#[derive(Default)]
pub(crate) struct SuspendedCalls {
    /// The number of calls that got an [`Origin`].
    next_seq: u64,
    /// The restored tasks, until the last of their export calls is made.
    restored: Option<RestoredTasks>,
    /// The instance whose restored tasks have their export calls, but do not
    /// all wait again yet. It stays set if their continuation fails.
    continuing: Option<Instance>,
}

impl SuspendedCalls {
    fn take_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    pub(crate) fn violations(&self, out: &mut Vec<String>) {
        if let Some(restored) = &self.restored {
            out.push(format!(
                "{} restored task(s) wait for the export call that continues them",
                restored.tasks.len() - restored.threads.len()
            ));
        }
        if self.continuing.is_some() {
            out.push("the restored tasks do not wait again yet".into());
        }
    }
}

/// Restored tasks that continue together once each export was called.
struct RestoredTasks {
    owner: Instance,
    tasks: Vec<TaskImage>,
    /// The embedder's context of each task.
    contexts: Vec<Option<Arc<dyn Any + Send + Sync>>>,
    calls: Vec<ReissuedCall>,
    /// The pending reads, with the readable end of each.
    reads: Vec<(TableId<TransmitHandle>, StreamImage)>,
    /// The threads of the export calls so far, which belong to the first
    /// `tasks`. There are always fewer of them than tasks.
    threads: Vec<QualifiedThreadId>,
}

impl RestoredTasks {
    /// The task that the next export call continues.
    fn next(&self) -> Option<&TaskImage> {
        self.tasks.get(self.threads.len())
    }
}

/// Starts a host call and returns the status that the guest would have got.
type StartCall = Box<dyn FnOnce(&mut dyn VMStore, Instance) -> Result<u32> + Send>;

/// A pending host call of an image together with the embedder's future that
/// produces its result, for [`Instance::restore_suspended`].
pub struct ReissuedCall {
    call: CallImage,
    store: StoreId,
    typecheck: fn(&InterfaceType, &InstanceType<'_>) -> Result<()>,
    start: AlwaysMut<StartCall>,
}

impl CallImage {
    /// Puts this call back in flight with `future` as its effect.
    ///
    /// The future may be ready at once. The guest gets the result as an event
    /// in any case, because it already knows the call as pending.
    pub fn reissue<T, R>(
        &self,
        store: impl AsContextMut<Data = T>,
        future: impl Future<Output = Result<R>> + Send + 'static,
    ) -> ReissuedCall
    where
        T: 'static,
        R: ComponentNamedList + Lower + Send + Sync + 'static,
    {
        self.reissue_with(store, R::typecheck, move |store, call, instance| {
            start_call(store, call, instance, future)
        })
    }

    /// Puts this call back in flight with the future of `closure`, which gets
    /// an [`Accessor`] as a host function of
    /// [`func_wrap_concurrent`](crate::component::LinkerInstance::func_wrap_concurrent)
    /// does.
    ///
    /// `before` runs right before the call starts, as the task that made the
    /// call. The runtime observer sees the new activity of the call next. An
    /// error of `before` ends the event loop and poisons the store. `closure`
    /// runs later, when the event loop polls the call for the first time.
    pub fn reissue_concurrent<T, R, B, F>(
        &self,
        store: impl AsContextMut<Data = T>,
        before: B,
        closure: F,
    ) -> ReissuedCall
    where
        T: 'static,
        R: ComponentNamedList + Lower + Send + Sync + 'static,
        B: FnOnce(StoreContextMut<'_, T>) -> Result<()> + Send + 'static,
        F: FnOnce(&Accessor<T>) -> Pin<Box<dyn Future<Output = Result<R>> + Send + '_>>
            + Send
            + Sync
            + 'static,
    {
        self.reissue_with(store, R::typecheck, move |mut store, call, instance| {
            before(store.as_context_mut())?;
            let future = store.as_context_mut().wrap_call(closure);
            start_call(store, call, instance, future)
        })
    }

    fn reissue_with<T: 'static>(
        &self,
        mut store: impl AsContextMut<Data = T>,
        typecheck: fn(&InterfaceType, &InstanceType<'_>) -> Result<()>,
        start: impl FnOnce(StoreContextMut<'_, T>, CallImage, Instance) -> Result<u32> + Send + 'static,
    ) -> ReissuedCall {
        let store = store.as_context_mut();
        let call = self.clone();
        ReissuedCall {
            call: call.clone(),
            store: store.0.id(),
            typecheck,
            start: {
                let token = StoreToken::new(store);
                AlwaysMut::new(Box::new(move |store, instance| {
                    start(token.as_context_mut(store), call, instance)
                }))
            },
        }
    }
}

/// Starts `future` as the host call that `call` describes, on behalf of the
/// current guest thread, and returns the status that the guest would have got.
fn start_call<T: 'static, R: ComponentNamedList + Lower + Send + Sync + 'static>(
    mut store: StoreContextMut<'_, T>,
    call: CallImage,
    instance: Instance,
    future: impl Future<Output = Result<R>> + Send + 'static,
) -> Result<u32> {
    // `first_poll` returns the result of a future that is ready at once
    // instead of a subtask. The guest already has the subtask and waits for
    // its event, so the future is not ready at the first poll. It needs no
    // wake-up: the event loop polls every future that it takes over.
    let mut first = true;
    let future = async move {
        future::poll_fn(|_| {
            if mem::take(&mut first) {
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;
        future.await
    };
    let ty = TypeFuncIndex::from_u32(call.ty);
    let options = OptionsIndex::from_u32(call.options);
    let retptr = usize::try_from(call.retptr)?;
    let entered = store.0.host_task_create()?;
    // The new host task is the scope of these, so its end returns the handles.
    for lend in &call.lends {
        let mut tables = store.0.component_resource_tables(Some(instance))?;
        tables.resource_lift_borrow(TypedResourceIndex::Component {
            index: lend.handle,
            ty: TypeResourceTableIndex::from_u32(lend.table),
        })?;
    }
    let status = instance.first_poll(
        store.as_context_mut(),
        entered,
        future,
        move |store, result: Option<R>, immediate, _| {
            if immediate {
                bail_bug!("a reissued call completed at its first poll");
            }
            let mut lower = LowerContext::new(store, options, instance);
            lower.validate_scope_exit()?;
            if let Some(result) = result {
                let ty = InterfaceType::Tuple(lower.types[ty].results);
                result.linear_lower_to_memory(&mut lower, ty, retptr)?;
            }
            Ok(())
        },
    )?;
    instance.note_async_host_call(store.0, ty, options, retptr, status)?;
    Ok(status)
}

/// A (sub)component instance and a guest handle in it.
type GuestHandle = (u32, u32);

/// The waitable sets with a guest handle.
type SetHandles = BTreeMap<TableId<WaitableSet>, GuestHandle>;

/// The thread and the position in the image of each captured task, by the
/// number of its export call.
type TaskPositions = BTreeMap<u64, (QualifiedThreadId, u32)>;

/// Returns the position of the captured task that `thread` belonged to when
/// the export call `seq` ran in it.
fn task_position(
    tasks: &TaskPositions,
    seq: Option<u64>,
    thread: QualifiedThreadId,
) -> Option<u32> {
    let (task_thread, position) = tasks.get(&seq?)?;
    (*task_thread == thread).then_some(*position)
}

impl Instance {
    /// Captures the handle tables of this instance together with its guest
    /// tasks, all of which must wait in their async callback. The store is not
    /// changed and can keep running.
    ///
    /// This is the counterpart of [`Instance::capture_handle_tables`] for an
    /// instance that is not idle. The caller captures memories, globals and
    /// tables at the same point. An idle instance gives an image without
    /// tasks.
    ///
    /// `rank` gives the order of [`SuspendedImage::tasks`], lowest first, from
    /// the task group of each task. The next export calls of the restored
    /// instance continue the tasks in this order. `rank` is called once for
    /// each task in the order in which their calls were staged, and tasks of
    /// equal rank keep that order. A [`TaskGroupId`] tells tasks apart only
    /// with the `task-group-hook` feature. Without it all are equal.
    ///
    /// `host_futures` is the number of futures that the embedder itself has in
    /// the store, such as tasks of [`Accessor::spawn`]. The image does not
    /// hold them. The capture fails when the store has any other future that
    /// is not a call in the image.
    ///
    /// [`SuspendedLocals`] is for the embedder that captures. If it ignores a
    /// context of a task in there, the image loses it.
    ///
    /// # Errors
    ///
    /// Fails without changing anything when the image would lose state:
    ///
    /// * the store runs, has queued work, or is poisoned;
    /// * a task waits on a native stack, was called by a guest, runs in more
    ///   than one thread, or has already returned its result;
    /// * two tasks wait on the same waitable set;
    /// * an event has not been delivered to the guest yet;
    /// * a handle is borrowed, or is a future, a guest subtask, an error
    ///   context, or a stream end that is not at rest or whose other end is not
    ///   in the same (sub)component instance;
    /// * an `own` handle is lent to anything but the pending host calls in the
    ///   image;
    /// * a host call has completed or is cancelled but its handle still
    ///   exists, holds a `borrow` handle, or borrows a resource of the host;
    /// * a pending host call got a borrow that the guest itself had only
    ///   borrowed, even if the guest has dropped its `borrow` handle since;
    /// * a pending host call or stream read was made by a task that has exited;
    /// * the context of a task was replaced or cleared while one of its host
    ///   calls was pending, because that call still has the old one.
    ///
    /// # Panics
    ///
    /// Panics if `store` does not own this instance.
    pub fn capture_suspended<K: Ord>(
        &self,
        mut store: impl AsContextMut,
        host_futures: usize,
        mut rank: impl FnMut(TaskGroupId) -> K,
    ) -> Result<(HandleTablesImage, SuspendedImage, SuspendedLocals)> {
        let store = store.as_context_mut().0;
        self.id().assert_belongs_to(store.id());
        let mut violations = store.store_data_mut().suspended_image_violations();
        let instances = self.instance_count(store)?;
        for i in 0..instances {
            let mut found = Vec::new();
            let index = RuntimeComponentInstanceIndex::from_u32(i);
            // SAFETY: the flags pointer is valid for the instance's lifetime.
            if !unsafe { self.id().get(store).instance_flags(index).may_leave() } {
                found.push("may_leave is clear".into());
            }
            store
                .instance_state(self.runtime_instance(index))
                .concurrent_state()
                .idle_violations(&mut found);
            for violation in found {
                violations.push(format!("instance {i}: {violation}"));
            }
        }
        if !violations.is_empty() {
            bail!(
                "the instance does not just wait in callbacks: {}",
                violations.join("; ")
            );
        }

        let mut tables = Vec::new();
        let mut handles = Vec::new();
        let mut lent = BTreeMap::new();
        for i in 0..instances {
            let index = RuntimeComponentInstanceIndex::from_u32(i);
            let state = store.instance_state(self.runtime_instance(index));
            let table = state
                .handle_table()
                .export_suspended()
                .with_context(|| format!("instance {i}"))?;
            tables.push(InstanceHandlesImage {
                backpressure: state.concurrent_state().backpressure(),
                next_free: table.next,
                slots: handle_slots(&table.slots),
            });
            for (handle, slot) in table.handles {
                handles.push(((i, handle), slot));
            }
            for (handle, count) in table.lent {
                lent.insert((i, handle), count);
            }
        }

        let state = store.concurrent_state_mut()?;
        let mut sets = SetHandles::new();
        for (place, slot) in &handles {
            if let AsyncSlot::WaitableSet { rep } = slot {
                sets.insert(TableId::new(*rep), *place);
            }
        }
        let mut waiting = Vec::new();
        for (set, place) in &sets {
            if let Some(thread) = state.capture_set(*set, *place)? {
                waiting.push((thread, *place));
            }
        }
        if waiting.len() != state.interesting_tasks {
            bail!(
                "{} of {} running task(s) wait in a callback; a wait on a native stack cannot be \
                 imaged",
                waiting.len(),
                state.interesting_tasks
            );
        }
        let mut captured = Vec::new();
        for (thread, place) in waiting {
            let (seq, task, context) = self.capture_task(state, thread, place)?;
            captured.push((seq, thread, task, context));
        }
        captured.sort_by_key(|(seq, ..)| *seq);
        let mut ranked = Vec::new();
        for (seq, thread, task, context) in captured {
            let rank = rank(state.get_mut(thread.task)?.group);
            ranked.push((rank, seq, thread, task, context));
        }
        ranked.sort_by(|(a, ..), (b, ..)| a.cmp(b));

        let mut image = SuspendedImage::default();
        let mut locals = SuspendedLocals::default();
        let mut positions = TaskPositions::new();
        for (_, seq, thread, task, context) in ranked {
            positions.insert(seq, (thread, u32::try_from(image.tasks.len())?));
            image.tasks.push(task);
            locals.contexts.push(context);
        }
        image.sets = sets
            .values()
            .map(|&(instance, handle)| WaitableSetImage { instance, handle })
            .collect();
        image.sets.sort_by_key(|set| (set.instance, set.handle));

        self.capture_streams(store, &handles, &sets, &positions, &mut image)?;

        let component = self.id().get(store).component().clone();
        let state = store.concurrent_state_mut()?;
        let mut calls = Vec::new();
        for (place, slot) in &handles {
            if let AsyncSlot::HostTask { rep } = slot {
                let call = state.capture_call(
                    component.types(),
                    TableId::new(*rep),
                    *place,
                    &sets,
                    &positions,
                    &locals.contexts,
                )?;
                calls.push(call);
            }
        }
        calls.sort_by_key(|(seq, ..)| *seq);
        for (_, call, activity) in calls {
            image.calls.push(call);
            locals.activities.push(activity);
        }
        check_lends(&image, &lent)?;

        // Whatever the image does not hold is still in one of these two: a
        // thread that the guest started, a stream or future that the host
        // holds, a task of another instance, a transfer.
        let per_task = if cfg!(feature = "task-group-hook") {
            4 // task, thread, set for synchronous calls, task group
        } else {
            3
        };
        let expected = image.tasks.len() * per_task
            + image.sets.len()
            + image.calls.len()
            + image.streams.len() * 3; // state and both ends
        let entries = state.table.get_mut().iter_mut().count();
        if entries != expected {
            bail!(
                "the store has {entries} task and waitable entries, but the image accounts for \
                 {expected}"
            );
        }
        let futures = state.futures_mut()?.len();
        if futures != image.calls.len() + host_futures {
            bail!(
                "the store has {futures} pending host future(s), but the image has {} call(s) and \
                 the embedder declares {host_futures} future(s)",
                image.calls.len()
            );
        }
        Ok((HandleTablesImage { instances: tables }, image, locals))
    }

    /// Puts the tasks of `image` into this instance, so that the next calls of
    /// their exports continue them.
    ///
    /// This must be a fresh, idle instance of the component that the image is
    /// from. The caller has restored its memories, globals and tables, and has
    /// called [`Instance::restore_handle_tables`] with the handle tables that
    /// [`Instance::capture_suspended`] returned with `image`.
    ///
    /// `contexts` has one entry for each of [`SuspendedImage::tasks`], in the
    /// same order. Each task and its host calls get the context as if
    /// [`StoreContextMut::set_guest_task_context`] had set it before the calls
    /// started.
    ///
    /// `calls` has one entry for each of [`SuspendedImage::calls`], in the
    /// same order.
    ///
    /// # Continuing the tasks
    ///
    /// The embedder then makes one concurrent export call for each task, in the
    /// order of [`SuspendedImage::tasks`]. The call ignores its parameters, does
    /// not start the export again, and completes with the result of the captured
    /// task.
    ///
    /// No task runs, and no host call starts, until the last of these calls is
    /// made. The event loop then continues all tasks together: each waits
    /// again, and after that the host calls start in the order of `calls`, each
    /// as the task that made it. A concurrent call after the last task is an
    /// ordinary new call, and runs after that.
    ///
    /// The embedder must therefore be able to make every continuing call before
    /// any of `calls` has started. If it needs the progress of one of `calls`
    /// before it makes the next export call, both wait forever.
    ///
    /// A call is made when it is staged:
    /// [`TypedFunc::start_call_concurrent`](crate::component::TypedFunc::start_call_concurrent)
    /// does this at once, and
    /// [`TypedFunc::call_concurrent`](crate::component::TypedFunc::call_concurrent)
    /// when its future is first polled. A future that is dropped before that
    /// does not count.
    ///
    /// Do not wait for
    /// [`Accessor::poll_ready_for_concurrent_call`] before a continuing call.
    /// Restored backpressure keeps it pending until a continued task clears it.
    /// Backpressure does not hold back the continuing calls.
    ///
    /// Synchronous calls into this instance fail until the event loop has
    /// continued the tasks, which is after the last call is made. A call that
    /// fails does not enter the guest. Until then,
    /// [`Instance::runtime_image_violations`] also reports that the instance is
    /// not idle, and no new image can be captured.
    ///
    /// Until the last call is made:
    ///
    /// * A concurrent call of another export than the next one fails before it
    ///   enters the guest, and continues no task.
    ///   [`TypedFunc::start_call_concurrent`](crate::component::TypedFunc::start_call_concurrent)
    ///   then leaves the store usable. [`Func::start_call_concurrent`] and
    ///   synchronous calls poison the store, as they do after every error.
    /// * The event loop has no work for this instance.
    ///   [`run_concurrent`](StoreContextMut::run_concurrent) runs other work,
    ///   returns when its closure is done, and otherwise waits without polling.
    ///   A closure that awaits one of the calls before it has made all of them
    ///   waits forever.
    /// * [`TypedFunc::call_async`](crate::component::TypedFunc::call_async)
    ///   borrows the store until its task has returned, so only the last of the
    ///   continuing calls can be one. An earlier one waits for other host
    ///   futures in the store, and traps with [`Trap::AsyncDeadlock`] when there
    ///   are none.
    /// * [`run_concurrent_and_drain`](StoreContextMut::run_concurrent_and_drain)
    ///   and [`run_concurrent_and_settle`](StoreContextMut::run_concurrent_and_settle)
    ///   can succeed while no continuing call is made, because they do not wait
    ///   for the restored tasks. After the first such call they wait for its
    ///   task, and trap like `call_async`.
    ///
    /// Dropping a call or its future, before or after the last call is made,
    /// gives up its result only, as for every export call. The call still
    /// counts, and its task continues with the others. To cancel the tasks,
    /// drop the store.
    ///
    /// The image is not tied to the parameters or to the identity of a call,
    /// so the runtime cannot detect two calls of the same export in the wrong
    /// order.
    ///
    /// # Errors
    ///
    /// Fails without changing this instance when it is not idle, when `image`
    /// has an index or address out of bounds or inconsistent handles, or when
    /// `contexts` or `calls` do not match. This does not prove that the image
    /// is from this component, see [`SuspendedImage`]. An error after these
    /// checks, such as a failed allocation, can leave the instance with a part
    /// of the image. The embedder must drop the store then.
    ///
    /// # Panics
    ///
    /// Panics if `store` does not own this instance.
    pub fn restore_suspended(
        &self,
        mut store: impl AsContextMut,
        image: &SuspendedImage,
        contexts: Vec<Option<Arc<dyn Any + Send + Sync>>>,
        calls: Vec<ReissuedCall>,
    ) -> Result<()> {
        let mut store = store.as_context_mut();
        let mut violations = self.runtime_image_violations(&mut store);
        let store = store.0;
        if !store.concurrency_support() {
            violations.push("the store has no concurrency support".into());
        }
        if !violations.is_empty() {
            bail!("target instance is not idle: {}", violations.join("; "));
        }
        ensure!(
            contexts.len() == image.tasks.len(),
            "{} context(s) for {} task(s) of the image",
            contexts.len(),
            image.tasks.len()
        );
        self.check_image(store, image)?;
        self.check_calls(store, image, &calls)?;

        for set in &image.sets {
            let rep = store
                .concurrent_state_mut()?
                .push(WaitableSet::default())?
                .rep();
            self.insert_async(
                store,
                (set.instance, set.handle),
                AsyncSlot::WaitableSet { rep },
            )?;
        }
        let mut reads = Vec::new();
        for stream in &image.streams {
            let read = self.restore_stream(store, stream)?;
            if stream.pending_read.is_some() {
                reads.push((read, *stream));
            }
        }
        for task in &image.tasks {
            let (state, counter) = store.instance_state_and_handle_counter(
                self.runtime_instance(RuntimeComponentInstanceIndex::from_u32(task.instance)),
            );
            state.thread_handle_table().reserve(counter, task.thread)?;
        }
        for call in &image.calls {
            let place = (image_task(&image.tasks, call.task)?.instance, call.handle);
            self.insert_async(store, place, AsyncSlot::HostTask { rep: RESERVED_REP })?;
        }
        if !image.tasks.is_empty() {
            store.concurrent_state_mut()?.suspended.restored = Some(RestoredTasks {
                owner: *self,
                tasks: image.tasks.clone(),
                contexts,
                calls,
                reads,
                threads: Vec::new(),
            });
        }
        Ok(())
    }

    fn instance_count(&self, store: &mut StoreOpaque) -> Result<u32> {
        let instances = self.id().get_mut(store).instance_states().0.len();
        Ok(u32::try_from(instances)?)
    }

    /// Captures the task of `thread`, which waits on the set at `place`,
    /// together with the number of its call in the store and its context.
    fn capture_task(
        &self,
        state: &mut ConcurrentState,
        thread: QualifiedThreadId,
        place: GuestHandle,
    ) -> Result<(u64, TaskImage, Option<Arc<dyn Any + Send + Sync>>)> {
        let GuestTask {
            common:
                WaitableCommon {
                    event: common_event,
                    set: common_set,
                    handle,
                    origin,
                },
            lower_params,
            lift_result,
            result,
            callback,
            caller,
            call_context,
            sync_result,
            cancel_request_delivered,
            // Only decides whether a caller hears that the task has started.
            starting_sent: _,
            instance,
            event,
            exited,
            threads,
            // Says whether the embedder still awaits the call. The call that
            // continues the task has its own.
            host_future_state: _,
            // Properties of the export.
            async_typed: _,
            async_lifted: _,
            embedder_context,
            decremented_interesting_task_count,
            // The call that continues the task has its own.
            group: _,
        } = state.get_mut(thread.task)?;
        ensure!(
            matches!(
                caller,
                Caller::Host {
                    // The embedder's receivers of the result. The call that
                    // continues the task has its own.
                    tx: _,
                    host_future_present: _,
                    caller: None
                }
            ),
            "a running task was not called by the top-level host"
        );
        ensure!(
            lift_result.is_some() && result.is_none(),
            "a task that has returned its result still runs"
        );
        // The host has no handle of a task that it called, so nothing consumes
        // the event which says that backpressure delayed the start.
        let no_event = matches!(
            common_event,
            None | Some(Event::Subtask {
                status: Status::Starting
            })
        );
        ensure!(
            no_event
                && common_set.is_none()
                && handle.is_none()
                && lower_params.is_none()
                && callback.is_some()
                && matches!(sync_result, SyncResult::NotProduced)
                && !*cancel_request_delivered
                && event.is_none()
                && !*exited
                && !*decremented_interesting_task_count,
            "a waiting task is not at rest"
        );
        ensure!(call_context.is_empty(), "a waiting task holds borrows");
        let embedder_context = embedder_context.clone();
        ensure!(threads.len() == 1, "a task has {} threads", threads.len());
        ensure!(
            *instance == self.runtime_instance(RuntimeComponentInstanceIndex::from_u32(place.0)),
            "a task waits on a set of another instance"
        );
        let Some(Origin::Export { seq, export }) = *origin else {
            bail_bug!("a task that the host called has no export");
        };

        let GuestThread {
            context,
            parent_task: _,
            wake_on_cancel,
            state: thread_state,
            instance_rep,
            sync_call_set,
            old_do_not_suspend,
        } = state.get_mut(thread.thread)?;
        ensure!(
            matches!(wake_on_cancel, WakeOnCancel::Waiting(_))
                && matches!(thread_state, GuestThreadState::Running)
                && old_do_not_suspend.is_none(),
            "a waiting thread is not at rest"
        );
        let Some(index) = *instance_rep else {
            bail_bug!("a waiting thread has no index");
        };
        let image = TaskImage {
            instance: place.0,
            export: export.as_u32(),
            context: *context,
            thread: index,
            set: place.1,
        };
        let WaitableSet {
            ready,
            waiting,
            is_sync_call_set: _,
        } = {
            let set = *sync_call_set;
            state.get_mut(set)?
        };
        ensure!(
            ready.is_empty() && waiting.is_empty(),
            "a waiting thread also waits for a synchronous call"
        );
        Ok((seq, image, embedder_context))
    }

    /// Captures the streams in `handles` into `image`.
    fn capture_streams(
        &self,
        store: &mut StoreOpaque,
        handles: &[(GuestHandle, AsyncSlot)],
        sets: &SetHandles,
        tasks: &TaskPositions,
        image: &mut SuspendedImage,
    ) -> Result<()> {
        let component = self.id().get(store).component().clone();
        let types = component.types();
        let state = store.concurrent_state_mut()?;
        let mut ends = BTreeMap::new();
        for (place, slot) in handles {
            if let AsyncSlot::Stream {
                ty,
                rep,
                state: local,
            } = slot
            {
                ends.insert(TableId::<TransmitHandle>::new(*rep), (*place, *ty, local));
            }
        }
        for (end, &((instance, handle), ty, local)) in &ends {
            let TransmitHandle { common, state: id } = state.get_mut(*end)?;
            let set = captured_set(common, (instance, handle), sets)?;
            let id = *id;
            let read_handle = state.get_mut(id)?.read_handle;
            let read_origin = state.get_mut(read_handle)?.common.origin;
            let TransmitState {
                write_handle,
                read_handle,
                write,
                read,
                done,
                terminal_observer,
                read_observer,
                write_observer,
                write_interceptor,
                pending_write_consumer,
                native_reader_dropped,
                read_cancelled,
                origin,
            } = state.get_mut(id)?;
            let (write_handle, read_handle) = (*write_handle, *read_handle);
            let other = if *end == write_handle {
                read_handle
            } else {
                write_handle
            };
            let Some(&((other_instance, other_handle), other_ty, other_local)) = ends.get(&other)
            else {
                bail!("the other end of stream {handle} is in the host");
            };
            if other_instance != instance {
                bail!("the other end of stream {handle} is in another sub-instance");
            }
            if *end == read_handle {
                continue; // The writable end captures both.
            }
            ensure!(
                matches!(local, TransmitLocalState::Write { done: false })
                    && matches!(write, WriteState::Open)
                    && !*done,
                "stream {handle} has a pending write or a dropped end"
            );
            ensure!(
                terminal_observer.is_none()
                    && read_observer.is_none()
                    && write_observer.is_none()
                    && write_interceptor.is_none()
                    && pending_write_consumer.is_none()
                    && !*native_reader_dropped,
                "the host observes stream {handle}"
            );
            ensure!(
                other_ty == ty
                    && matches!(
                        origin,
                        TransmitOrigin::GuestStream(id, origin_ty)
                            if *id == self.id().instance() && *origin_ty == ty
                    ),
                "stream {handle} was made by another instance"
            );
            let pending_read = match (read, other_local) {
                // The flag is left over from an earlier read, and the next
                // read clears it.
                (ReadState::Open, TransmitLocalState::Read { done: false }) => None,
                (
                    ReadState::GuestReady {
                        ty: read_ty,
                        caller_instance,
                        caller_thread,
                        flat_abi,
                        instance: read_instance,
                        options,
                        address,
                        count,
                        handle: read_guest_handle,
                    },
                    TransmitLocalState::Busy,
                ) => {
                    ensure!(
                        matches!(read_ty, TransmitIndex::Stream(read_ty) if *read_ty == ty)
                            && caller_instance.as_u32() == instance
                            && *flat_abi == stream_flat_abi(types, ty)
                            && read_instance.id() == self.id()
                            && *read_guest_handle == other_handle
                            && !*read_cancelled,
                        "the read of stream {other_handle} is not at rest"
                    );
                    let caller = match read_origin {
                        Some(Origin::Read(caller)) => caller,
                        _ => None,
                    };
                    let Some(task) = task_position(tasks, caller, *caller_thread) else {
                        bail!("stream {other_handle} is read by a task that has exited");
                    };
                    Some(StreamReadImage {
                        task,
                        options: options.as_u32(),
                        address: u32::try_from(*address)?,
                        count: count.as_u32(),
                    })
                }
                _ => bail!("stream {other_handle} has a dropped end or a read of the host"),
            };
            let read_common = &state.get_mut(read_handle)?.common;
            image.streams.push(StreamImage {
                instance,
                ty: ty.as_u32(),
                write: StreamEndImage { handle, set },
                read: StreamEndImage {
                    handle: other_handle,
                    set: captured_set(read_common, (instance, other_handle), sets)?,
                },
                pending_read,
            });
        }
        image
            .streams
            .sort_by_key(|stream| (stream.instance, stream.write.handle));
        Ok(())
    }

    /// Checks that `image` is consistent and fits this instance.
    fn check_image(&self, store: &mut StoreOpaque, image: &SuspendedImage) -> Result<()> {
        let component = self.id().get(store).component().clone();
        let env = component.env_component();
        let types = component.types();
        let instances = self.instance_count(store)?;
        let canonical_options = |options: u32, instance: u32| -> Result<&CanonicalOptions> {
            ensure!(
                to_usize(options) < env.options.len(),
                "the image has unknown canonical options {options}"
            );
            let options = &env.options[OptionsIndex::from_u32(options)];
            ensure!(
                options.instance.as_u32() == instance && options.async_,
                "the image has canonical options that do not fit"
            );
            Ok(options)
        };

        let mut taken = BTreeSet::new();
        let mut take = |store: &mut StoreOpaque, instance: u32, handle: u32| {
            ensure!(
                instance < instances,
                "the image has unknown instance {instance}"
            );
            let rt = self.runtime_instance(RuntimeComponentInstanceIndex::from_u32(instance));
            ensure!(
                store.instance_state(rt).handle_table().is_free(handle)
                    && taken.insert((instance, handle)),
                "instance {instance}: handle {handle} is not free for the image"
            );
            Ok(())
        };
        let mut sets = BTreeSet::new();
        for set in &image.sets {
            take(store, set.instance, set.handle)?;
            sets.insert((set.instance, set.handle));
        }
        let check_set = |instance: u32, set: Option<u32>| {
            ensure!(
                set.is_none_or(|set| sets.contains(&(instance, set))),
                "the image has no waitable set {set:?} in instance {instance}"
            );
            Ok(())
        };

        let limit = {
            let (_, counter) = self.id().get_mut_and_handle_counter(store);
            let lends: usize = image.calls.iter().map(|call| call.lends.len()).sum();
            let new = image.tasks.len()
                + image.sets.len()
                + image.calls.len()
                + lends
                + image.streams.len() * 2;
            counter.check_replace_live(0, new)?;
            counter.limit()
        };
        let mut threads = BTreeSet::new();
        let mut waited = BTreeSet::new();
        for task in &image.tasks {
            check_set(task.instance, Some(task.set))?;
            ensure!(
                waited.insert((task.instance, task.set)),
                "two tasks of the image wait on waitable set {}",
                task.set
            );
            ensure!(
                to_usize(task.export) < env.export_items.len(),
                "the image has unknown export {}",
                task.export
            );
            let Export::LiftedFunction { options, .. } =
                &env.export_items[ExportIndex::from_u32(task.export)]
            else {
                bail!("export {} of the image is not a function", task.export);
            };
            let options = canonical_options(options.as_u32(), task.instance)?;
            ensure!(
                options.callback.is_some(),
                "export {} of the image has no callback",
                task.export
            );
            // A table never grows beyond the limit of live handles, so a
            // larger index is wrong and would only waste memory.
            ensure!(
                task.thread != 0
                    && to_usize(task.thread) <= limit
                    && threads.insert((task.instance, task.thread)),
                "the image has a wrong thread index {}",
                task.thread
            );
        }

        for call in &image.calls {
            let instance = image_task(&image.tasks, call.task)?.instance;
            take(store, instance, call.handle)?;
            check_set(instance, call.set)?;
            let rt = self.runtime_instance(RuntimeComponentInstanceIndex::from_u32(instance));
            for lend in &call.lends {
                ensure!(
                    store
                        .instance_state(rt)
                        .handle_table()
                        .own_type(lend.handle)
                        == Some(lend.table),
                    "instance {instance}: a call of the image borrows handle {}, which is not an \
                     own handle of type {}",
                    lend.handle,
                    lend.table
                );
            }
            ensure!(
                to_usize(call.ty) < types.functions_len(),
                "the image has unknown function type {}",
                call.ty
            );
            let results = types[TypeFuncIndex::from_u32(call.ty)].results;
            let options = canonical_options(call.options, instance)?;
            let CanonicalOptionsDataModel::LinearMemory(memory) = options.data_model else {
                bail!("a call of the image does not use linear memory");
            };
            ensure!(
                options.callback.is_none()
                    && (memory.realloc.is_some()
                        || !needs_realloc(types, &InterfaceType::Tuple(results))),
                "a call of the image has canonical options that do not fit"
            );
            if types[results].types.is_empty() {
                ensure!(call.retptr == 0, "a call of the image has no result");
            } else {
                func::validate_inbounds_dynamic(
                    &types[results].abi,
                    self.options_memory(store, OptionsIndex::from_u32(call.options)),
                    &ValRaw::u32(call.retptr),
                )
                .context("the image has a wrong address for a result")?;
            }
        }

        for stream in &image.streams {
            take(store, stream.instance, stream.write.handle)?;
            take(store, stream.instance, stream.read.handle)?;
            check_set(stream.instance, stream.write.set)?;
            check_set(stream.instance, stream.read.set)?;
            ensure!(
                to_usize(stream.ty) < env.num_stream_tables,
                "the image has unknown stream type {}",
                stream.ty
            );
            let ty = TypeStreamTableIndex::from_u32(stream.ty);
            ensure!(
                types[ty].instance.as_u32() == stream.instance,
                "stream type {} of the image belongs to another instance",
                stream.ty
            );
            if let Some(read) = &stream.pending_read {
                ensure!(
                    image_task(&image.tasks, read.task)?.instance == stream.instance,
                    "a task of the image reads a stream of another instance"
                );
                canonical_options(read.options, stream.instance)?;
                self.check_bounds(
                    store,
                    OptionsIndex::from_u32(read.options),
                    TransmitIndex::Stream(ty),
                    to_usize(read.address),
                    ItemCount::new(read.count)?.as_usize(),
                )?;
            }
        }
        Ok(())
    }

    /// Checks that `calls` reissues the calls of `image`, which
    /// [`Instance::check_image`] accepted.
    fn check_calls(
        &self,
        store: &StoreOpaque,
        image: &SuspendedImage,
        calls: &[ReissuedCall],
    ) -> Result<()> {
        ensure!(
            calls.iter().map(|call| &call.call).eq(&image.calls),
            "the reissued calls are not the {} call(s) of the image in their order",
            image.calls.len()
        );
        let types = InstanceType::new(self.id().get(store));
        for ReissuedCall {
            call,
            store: call_store,
            typecheck,
            start: _,
        } in calls
        {
            ensure!(
                *call_store == store.id(),
                "a call was reissued for another store"
            );
            let results = types.types[TypeFuncIndex::from_u32(call.ty)].results;
            typecheck(&InterfaceType::Tuple(results), &types).with_context(|| {
                format!("wrong result type for the reissued call {}", call.handle)
            })?;
        }
        Ok(())
    }

    fn insert_async(
        &self,
        store: &mut StoreOpaque,
        (instance, handle): GuestHandle,
        slot: AsyncSlot,
    ) -> Result<()> {
        let instance = RuntimeComponentInstanceIndex::from_u32(instance);
        let (state, counter) =
            store.instance_state_and_handle_counter(self.runtime_instance(instance));
        state.handle_table().insert_async(counter, handle, slot)
    }

    /// Creates the stream of `image` and returns its readable end. The end is
    /// busy if it has a pending read, which starts when the tasks continue.
    fn restore_stream(
        &self,
        store: &mut StoreOpaque,
        image: &StreamImage,
    ) -> Result<TableId<TransmitHandle>> {
        let ty = TypeStreamTableIndex::from_u32(image.ty);
        let instance = RuntimeComponentInstanceIndex::from_u32(image.instance);
        let state = store.concurrent_state_mut()?;
        let (write, read) =
            state.new_transmit(TransmitOrigin::GuestStream(self.id().instance(), ty))?;
        state.get_mut(write)?.common.handle = Some(image.write.handle);
        state.get_mut(read)?.common.handle = Some(image.read.handle);
        let read_state = if image.pending_read.is_some() {
            TransmitLocalState::Busy
        } else {
            TransmitLocalState::Read { done: false }
        };
        for (end, rep, state) in [
            (
                &image.write,
                write.rep(),
                TransmitLocalState::Write { done: false },
            ),
            (&image.read, read.rep(), read_state),
        ] {
            let place = (image.instance, end.handle);
            self.insert_async(store, place, AsyncSlot::Stream { ty, rep, state })?;
            if let Some(set) = end.set {
                self.waitable_join(store, instance, end.handle, set)?;
            }
        }
        Ok(read)
    }

    /// Starts the pending read of `image` on its readable end `read` again, as
    /// `thread`.
    fn restore_read(
        &self,
        store: &mut StoreOpaque,
        read: TableId<TransmitHandle>,
        image: &StreamImage,
        pending: &StreamReadImage,
        thread: QualifiedThreadId,
    ) -> Result<()> {
        let ty = TypeStreamTableIndex::from_u32(image.ty);
        let flat_abi = stream_flat_abi(self.id().get(store).component().types(), ty);
        note_read(store, read, thread)?;
        let state = store.concurrent_state_mut()?;
        let id = state.get_mut(read)?.state;
        state.get_mut(id)?.read = ReadState::GuestReady {
            ty: TransmitIndex::Stream(ty),
            caller_instance: RuntimeComponentInstanceIndex::from_u32(image.instance),
            caller_thread: thread,
            flat_abi,
            instance: *self,
            options: OptionsIndex::from_u32(pending.options),
            address: to_usize(pending.address),
            count: ItemCount::new(pending.count)?,
            handle: image.read.handle,
        };
        Ok(())
    }

    /// Records where the result goes of an async-lowered host call that
    /// returned `status` to the current guest thread.
    pub(crate) fn note_async_host_call(
        self,
        store: &mut StoreOpaque,
        ty: TypeFuncIndex,
        options: OptionsIndex,
        retptr: usize,
        status: u32,
    ) -> Result<()> {
        let handle = status >> 4;
        if handle == 0 {
            return Ok(()); // The call has completed.
        }
        let caller = store.current_guest_thread()?;
        let state = store.concurrent_state_mut()?;
        let seq = state.suspended.take_seq();
        let caller_seq = state.export_call_seq(caller)?;
        let instance = state.get_mut(caller.task)?.instance;
        let (rep, _) = store
            .instance_state(instance)
            .handle_table()
            .subtask_rep(handle)?;
        let task = TableId::<HostTask>::new(rep);
        store.concurrent_state_mut()?.get_mut(task)?.common.origin =
            Some(Origin::HostCall(CallSite {
                seq,
                caller: caller_seq,
                ty,
                options,
                retptr,
            }));
        Ok(())
    }
}

/// Records that `thread` reads from the readable end `read`.
pub(super) fn note_read(
    store: &mut StoreOpaque,
    read: TableId<TransmitHandle>,
    thread: QualifiedThreadId,
) -> Result<()> {
    let state = store.concurrent_state_mut()?;
    let caller = state.export_call_seq(thread)?;
    state.get_mut(read)?.common.origin = Some(Origin::Read(caller));
    Ok(())
}

/// Fails when restored tasks are left and a call of `func` cannot continue the
/// next one.
pub(crate) fn check_export_call(store: &mut StoreOpaque, func: &Func) -> Result<()> {
    if !store.concurrency_support() {
        return Ok(());
    }
    let state = store.concurrent_state_mut_without_forcing_current_thread();
    if let Some(restored) = &state.suspended.restored
        && restored.owner.id() == func.instance().id()
        && let Some(next) = restored.next()
        && next.export != func.index.as_u32()
    {
        bail!(
            "the next call must continue a restored task of export {}, not call export {}",
            next.export,
            func.index.as_u32()
        );
    }
    Ok(())
}

/// Fails when the instance of `func` has restored tasks that do not wait
/// again yet. A synchronous call would run before them.
pub(crate) fn check_sync_call(store: &mut StoreOpaque, func: &Func) -> Result<()> {
    if !store.concurrency_support() {
        return Ok(());
    }
    let state = store.concurrent_state_mut_without_forcing_current_thread();
    let suspended = &state.suspended;
    let restored = suspended.restored.as_ref().map(|r| r.owner);
    let owner = restored.or(suspended.continuing);
    ensure!(
        owner.is_none_or(|owner| owner.id() != func.instance().id()),
        "a synchronous call cannot run before the restored tasks of the instance wait again"
    );
    Ok(())
}

/// Records that `thread` runs a call of `func` from the host. Returns `true`
/// when the call continues a restored task instead of a start of the export.
/// The last of these calls stages the continuation of all restored tasks.
pub(crate) fn stage_export_call(
    store: &mut StoreOpaque,
    func: &Func,
    thread: QualifiedThreadId,
) -> Result<bool> {
    let state = store.concurrent_state_mut()?;
    let seq = state.suspended.take_seq();
    state.get_mut(thread.task)?.common.origin = Some(Origin::Export {
        seq,
        export: func.index,
    });
    let Some(restored) = &mut state.suspended.restored else {
        return Ok(false);
    };
    if restored.owner.id() != func.instance().id() {
        return Ok(false);
    }
    restored.threads.push(thread);
    let is_last = restored.next().is_none();
    // The guest got its parameters before the capture.
    state.get_mut(thread.task)?.lower_params = None;
    if is_last && let Some(restored) = state.suspended.restored.take() {
        // This is not a queued guest call, which backpressure would hold back:
        // the captured tasks have started, so backpressure does not apply. A
        // concurrent call from now on is queued behind it.
        state.suspended.continuing = Some(restored.owner);
        store.queue_task(move |store| restored.continue_tasks(store))?;
    }
    Ok(true)
}

impl RestoredTasks {
    /// Makes the thread of each export call the thread of its captured task,
    /// and then starts the host calls.
    fn continue_tasks(self, store: &mut dyn VMStore) -> Result<()> {
        let RestoredTasks {
            owner,
            tasks,
            contexts,
            calls,
            reads,
            threads,
        } = self;
        let thread_of = |task: u32| match threads.get(to_usize(task)) {
            Some(thread) => Ok(*thread),
            None => bail_bug!("restored task {task} has no thread"),
        };

        for ((image, context), thread) in tasks.iter().zip(contexts).zip(&threads) {
            let index = RuntimeComponentInstanceIndex::from_u32(image.instance);
            let (state, counter) =
                store.instance_state_and_handle_counter(owner.runtime_instance(index));
            state
                .thread_handle_table()
                .guest_thread_remove(counter, image.thread)?;
            let got = owner.add_guest_thread_to_instance_table(thread.thread, store, index)?;
            if got != image.thread {
                bail_bug!(
                    "a restored thread got index {got} instead of {}",
                    image.thread
                );
            }
            let state = store.concurrent_state_mut()?;
            state.get_mut(thread.thread)?.context = image.context;
            state.get_mut(thread.task)?.embedder_context = context;
            store.set_running(thread.thread)?;
            let wait = callback_code::WAIT | (image.set << 4);
            owner.handle_callback_code(store, *thread, index, wait)?;
        }
        for (end, stream) in &reads {
            if let Some(pending) = &stream.pending_read {
                owner.restore_read(store, *end, stream, pending, thread_of(pending.task)?)?;
            }
        }

        for ReissuedCall { call, start, .. } in calls {
            let index =
                RuntimeComponentInstanceIndex::from_u32(image_task(&tasks, call.task)?.instance);
            let (state, counter) =
                store.instance_state_and_handle_counter(owner.runtime_instance(index));
            state
                .handle_table()
                .release_reserved_task(counter, call.handle)?;
            store.set_thread(thread_of(call.task)?)?;
            let handle = start.into_inner()(store, owner)? >> 4;
            store.set_thread(CurrentThread::None)?;
            if handle != call.handle {
                bail!(
                    "a reissued call got handle {handle} instead of {}",
                    call.handle
                );
            }
            if let Some(set) = call.set {
                owner.waitable_join(store, index, handle, set)?;
            }
        }
        store.concurrent_state_mut()?.suspended.continuing = None;
        Ok(())
    }
}

impl ConcurrentState {
    /// Returns the number of the export call that `thread` works for, if the
    /// host called its task.
    fn export_call_seq(&mut self, thread: QualifiedThreadId) -> Result<Option<u64>> {
        Ok(match self.get_mut(thread.task)?.common.origin {
            Some(Origin::Export { seq, .. }) => Some(seq),
            _ => None,
        })
    }

    /// Returns the thread that waits on `set`, which has the guest handle
    /// `place`.
    fn capture_set(
        &mut self,
        set: TableId<WaitableSet>,
        (_, handle): GuestHandle,
    ) -> Result<Option<QualifiedThreadId>> {
        let WaitableSet {
            ready,
            waiting,
            is_sync_call_set,
        } = self.get_mut(set)?;
        ensure!(
            ready.is_empty(),
            "waitable set {handle} has an undelivered event"
        );
        ensure!(
            !*is_sync_call_set,
            "waitable set {handle} is an internal set"
        );
        for mode in waiting.values() {
            if let WaitMode::Fiber(_) = mode {
                bail!("a task waits for waitable set {handle} on a native stack");
            }
        }
        // An event of the set wakes the thread with the lowest id, and a
        // restored thread has another id.
        ensure!(
            waiting.len() <= 1,
            "{} tasks wait on waitable set {handle}",
            waiting.len()
        );
        Ok(waiting.keys().next().copied())
    }

    /// Captures the host call `id`, which has the subtask handle `place`,
    /// together with its number and its activity in the store.
    fn capture_call(
        &mut self,
        types: &ComponentTypes,
        id: TableId<HostTask>,
        place: GuestHandle,
        sets: &SetHandles,
        tasks: &TaskPositions,
        contexts: &[Option<Arc<dyn Any + Send + Sync>>],
    ) -> Result<(u64, CallImage, Option<RuntimeActivityId>)> {
        let HostTask {
            common,
            call,
            call_context,
            state,
            // The group of the caller.
            group: _,
        } = self.get_mut(id)?;
        let HostCall {
            caller,
            context,
            // The table entry of this call.
            task: _,
            // The embedder's own observer. A reissued call registers its own.
            terminal: _,
            activity,
        } = &**call;
        let handle = place.1;
        let set = captured_set(common, place, sets)?;
        ensure!(
            matches!(state, HostTaskState::CalleeRunning(_)),
            "host call {handle} has completed or is cancelled"
        );
        let CallContext {
            lenders,
            borrow_count,
            forwards_borrow,
        } = call_context;
        ensure!(
            *borrow_count == 0,
            "host call {handle} holds borrowed handles"
        );
        ensure!(
            !*forwards_borrow,
            "host call {handle} borrows through a borrow handle"
        );
        let mut lends = Vec::new();
        for lender in lenders.iter() {
            let TypedResourceIndex::Component { index, ty } = *lender else {
                bail!("host call {handle} borrows a resource of the host");
            };
            // The image names the handle alone, and a restore looks for it in
            // the instance of the task.
            ensure!(
                matches!(
                    &types[ty],
                    TypeResourceTable::Concrete { instance, .. } if instance.as_u32() == place.0
                ),
                "host call {handle} borrows a handle of another instance"
            );
            lends.push(LendImage {
                handle: index,
                table: ty.as_u32(),
            });
        }
        let Some(Origin::HostCall(site)) = common.origin else {
            bail_bug!("host call {handle} has no call site");
        };
        let Some(task) = task_position(tasks, site.caller, *caller) else {
            bail!("host call {handle} was made by a task that has exited");
        };
        let same_context = match (context, contexts.get(to_usize(task))) {
            (None, Some(None)) => true,
            (Some(call), Some(Some(task))) => {
                core::ptr::addr_eq(Arc::as_ptr(call), Arc::as_ptr(task))
            }
            _ => false,
        };
        ensure!(
            same_context,
            "host call {handle} has another embedder context than its task"
        );
        let image = CallImage {
            task,
            handle,
            set,
            ty: site.ty.as_u32(),
            options: site.options.as_u32(),
            retptr: u32::try_from(site.retptr)?,
            lends,
        };
        let activity = activity.as_ref().map(|activity| activity.activity);
        Ok((site.seq, image, activity))
    }
}

/// Checks that the calls of `image` account for exactly the number of lends of
/// each `own` handle in `lent`.
fn check_lends(image: &SuspendedImage, lent: &BTreeMap<GuestHandle, u32>) -> Result<()> {
    let mut found = BTreeMap::new();
    for call in &image.calls {
        let instance = image_task(&image.tasks, call.task)?.instance;
        for lend in &call.lends {
            *found.entry((instance, lend.handle)).or_insert(0) += 1;
        }
    }
    for (place, count) in lent {
        let found = found.remove(place).unwrap_or(0);
        ensure!(
            found == *count,
            "instance {}: handle {}: own handle is lent out {count} time(s), but the image \
             accounts for {found}",
            place.0,
            place.1
        );
    }
    if let Some((_, handle)) = found.keys().next() {
        bail_bug!("a host call borrows handle {handle}, which is not lent out");
    }
    Ok(())
}

/// Returns the guest handle of the set that a waitable with the guest handle
/// `place` is in.
fn captured_set(
    common: &WaitableCommon,
    (instance, handle): GuestHandle,
    sets: &SetHandles,
) -> Result<Option<u32>> {
    let WaitableCommon {
        event,
        set,
        handle: known,
        origin: _,
    } = common;
    ensure!(event.is_none(), "handle {handle} has an undelivered event");
    if *known != Some(handle) {
        bail_bug!("handle {handle} is known as {known:?}");
    }
    set.map(|set| match sets.get(&set) {
        Some((set_instance, set)) if *set_instance == instance => Ok(*set),
        _ => bail!("handle {handle} is in a waitable set that the guest does not hold"),
    })
    .transpose()
}

/// The layout that compiled code passes to a read or write of stream type
/// `ty`.
fn stream_flat_abi(types: &ComponentTypes, ty: TypeStreamTableIndex) -> Option<FlatAbi> {
    let payload = types[types[ty].ty].payload.as_ref();
    allow_intra_component_read_write(payload).then(|| {
        let abi = payload.map_or(&CanonicalAbiInfo::ZERO, |ty| types.canonical_abi(ty));
        FlatAbi {
            size: abi.size32,
            align: abi.align32,
        }
    })
}

/// Whether lowering a value of type `ty` into linear memory needs `realloc`.
fn needs_realloc(types: &ComponentTypes, ty: &InterfaceType) -> bool {
    let any = |ty: &Option<InterfaceType>| ty.is_some_and(|ty| needs_realloc(types, &ty));
    match ty {
        InterfaceType::String | InterfaceType::List(_) | InterfaceType::Map(_) => true,
        InterfaceType::Record(i) => types[*i].fields.iter().any(|f| needs_realloc(types, &f.ty)),
        InterfaceType::Variant(i) => types[*i].cases.values().any(any),
        InterfaceType::Tuple(i) => types[*i].types.iter().any(|ty| needs_realloc(types, ty)),
        InterfaceType::Option(i) => needs_realloc(types, &types[*i].ty),
        InterfaceType::Result(i) => any(&types[*i].ok) || any(&types[*i].err),
        InterfaceType::FixedLengthList(i) => needs_realloc(types, &types[*i].element),
        InterfaceType::Bool
        | InterfaceType::S8
        | InterfaceType::U8
        | InterfaceType::S16
        | InterfaceType::U16
        | InterfaceType::S32
        | InterfaceType::U32
        | InterfaceType::S64
        | InterfaceType::U64
        | InterfaceType::Float32
        | InterfaceType::Float64
        | InterfaceType::Char
        | InterfaceType::Flags(_)
        | InterfaceType::Enum(_)
        | InterfaceType::Own(_)
        | InterfaceType::Borrow(_)
        | InterfaceType::Future(_)
        | InterfaceType::Stream(_)
        | InterfaceType::ErrorContext(_) => false,
    }
}

fn image_task(tasks: &[TaskImage], task: u32) -> Result<&TaskImage> {
    tasks
        .get(to_usize(task))
        .ok_or_else(|| format_err!("the image has no task {task}"))
}

/// Component model async needs a 32-bit or 64-bit host.
fn to_usize(value: u32) -> usize {
    usize::try_from(value).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_calls_account_for_each_lend() {
        let call = |task, handles: &[u32]| CallImage {
            task,
            handle: 9,
            set: None,
            ty: 0,
            options: 0,
            retptr: 0,
            lends: handles
                .iter()
                .map(|&handle| LendImage { handle, table: 0 })
                .collect(),
        };
        let task = |instance| TaskImage {
            instance,
            export: 0,
            context: Default::default(),
            thread: 1,
            set: 1,
        };
        let image = SuspendedImage {
            tasks: vec![task(0), task(1)],
            calls: vec![call(0, &[3, 3]), call(0, &[3, 4]), call(1, &[3])],
            ..Default::default()
        };
        let check = |lent: &[(GuestHandle, u32)]| {
            check_lends(&image, &lent.iter().copied().collect()).is_ok()
        };
        assert!(check(&[((0, 3), 3), ((0, 4), 1), ((1, 3), 1)]));
        // Something else has a lend of a handle of the calls.
        assert!(!check(&[((0, 3), 4), ((0, 4), 1), ((1, 3), 1)]));
        assert!(!check(&[((0, 3), 3), ((0, 4), 1), ((1, 3), 2)]));
        // Something else has the only lend of another handle.
        assert!(!check(&[
            ((0, 3), 3),
            ((0, 4), 1),
            ((1, 3), 1),
            ((0, 5), 1)
        ]));
    }
}
