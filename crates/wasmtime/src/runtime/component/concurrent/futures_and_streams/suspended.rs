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
//! A task can return its result with `task.return` and go on, for example to
//! write the items of a stream that it has returned. The result went to the
//! embedder before the capture, so the image only says that there was one. The
//! export call that continues such a task cannot give it again, and completes
//! with [`TaskAlreadyReturned`].
//!
//! Streams with both ends in the guest are carried because the bindings of
//! common guests need them, even when their WIT has no stream. With its feature
//! `inter-task-wakeup`, `wit-bindgen` for Rust gives each task that sleeps a
//! stream without payload and leaves a read of it pending, so that another
//! task can wake it with a write.
//!
//! Futures and streams whose other end is in the host are carried without the
//! host's part. A producer or consumer is code of the embedder, so the image
//! only says what the guest holds, and the embedder makes the host's part
//! again, as it does for the effect of a host call. The bindings of `wasi:http`
//! show which ends a guest keeps while it waits: the readable ends of a body
//! and its trailers, and the writable end of the future that it gave to
//! `consume-body`, which it writes only once it has read the body.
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
use crate::component::{Accessor, ComponentNamedList, Func, FutureReader, StreamReader};
use crate::store::StoreId;
use crate::vm::component::{AsyncSlot, CallContext, RESERVED_REP, TypedResourceIndex};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Weak;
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
    /// The streams and futures that have both ends in the guest.
    pub streams: Vec<StreamImage>,
    /// The guest's ends of streams and futures whose other end is not in the
    /// guest, by instance and handle. Their waiting reads and writes start
    /// again in this order.
    pub host_ends: Vec<HostEndImage>,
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
    /// The identifier of the host's part of each of
    /// [`SuspendedImage::host_ends`], from [`FutureReader::set_host_end_id`] or
    /// [`StreamReader::set_host_end_id`]. Only an end without a host's part,
    /// see [`HostEndState::is_done`], can have none.
    pub host_ends: Vec<Option<u64>>,
    /// The identifiers of the futures and streams that the guest has no end
    /// of, in ascending order: the host holds the reader or has piped it into
    /// a consumer.
    ///
    /// The image holds nothing of these. The embedder must carry them itself,
    /// or discard the image if it cannot. A producer can have given items that
    /// its consumer has not taken yet. The runtime buffers this rest and the
    /// capture does not report it, so only the embedder can know of it.
    pub host_pairs: Vec<u64>,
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
    /// Whether the task has already returned its result, which the embedder
    /// got from the captured store. The call that continues the task completes
    /// with [`TaskAlreadyReturned`].
    pub returned: bool,
}

/// The error of an export call that continues a task which had returned its
/// result before the capture, see [`TaskImage::returned`].
///
/// This is not a failure of the task, which goes on running, and does not
/// poison the store. The embedder recognizes it with
/// [`Error::is`](crate::Error::is) or
/// [`Error::downcast_ref`](crate::Error::downcast_ref) and takes the result
/// from its own records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskAlreadyReturned;

impl core::fmt::Display for TaskAlreadyReturned {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("the restored task had returned its result before the capture")
    }
}

impl core::error::Error for TaskAlreadyReturned {}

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

/// A stream or future table type of the component, which a handle has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransmitType {
    /// The index of a stream table type.
    Stream(u32),
    /// The index of a future table type.
    Future(u32),
}

impl From<TransmitIndex> for TransmitType {
    fn from(ty: TransmitIndex) -> Self {
        match ty {
            TransmitIndex::Stream(ty) => TransmitType::Stream(ty.as_u32()),
            TransmitIndex::Future(ty) => TransmitType::Future(ty.as_u32()),
        }
    }
}

impl TransmitType {
    fn index(self) -> TransmitIndex {
        match self {
            TransmitType::Stream(ty) => TransmitIndex::Stream(TypeStreamTableIndex::from_u32(ty)),
            TransmitType::Future(ty) => TransmitIndex::Future(TypeFutureTableIndex::from_u32(ty)),
        }
    }

    fn is_future(self) -> bool {
        matches!(self, TransmitType::Future(_))
    }
}

/// A stream or future that has both ends in the same (sub)component instance
/// and carries no undelivered event. No value of a future has been written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamImage {
    /// The runtime (sub)component instance that holds both handles.
    pub instance: u32,
    /// The type of both handles.
    pub ty: TransmitType,
    /// The writable end.
    pub write: StreamEndImage,
    /// The readable end.
    pub read: StreamEndImage,
    /// The read that waits for a write.
    pub pending_read: Option<StreamReadImage>,
}

/// The guest handle of one end of a stream or future.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamEndImage {
    /// The guest handle.
    pub handle: u32,
    /// The guest handle of the waitable set that the end is in.
    pub set: Option<u32>,
}

/// A guest read of a stream or future that waits for a write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamReadImage {
    /// The position in [`SuspendedImage::tasks`] of the task that reads.
    pub task: u32,
    /// The component's index of the canonical options of the read.
    pub options: u32,
    /// The guest's buffer in linear memory.
    pub address: u32,
    /// The number of items that fit into the buffer, which is 1 for a future.
    pub count: u32,
}

/// A guest write to a stream or future that waits for the host, which has
/// taken nothing of it.
///
/// The runtime needs no task to complete a write, so the task that wrote may
/// have exited and the image does not name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamWriteImage {
    /// The component's index of the canonical options of the write.
    pub options: u32,
    /// The guest's buffer in linear memory.
    pub address: u32,
    /// The number of items in the buffer, which is 1 for a future.
    pub count: u32,
}

/// The guest's end of a stream or future whose other end is not in the guest.
///
/// Unless it is done, the embedder makes the host's part again with one of
/// the methods of this type, which gives a [`HostEnd`] for
/// [`Instance::restore_suspended`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostEndImage {
    /// The runtime (sub)component instance that holds the handle.
    pub instance: u32,
    /// The type of the handle.
    pub ty: TransmitType,
    /// The guest's end.
    pub end: StreamEndImage,
    /// Which end it is, and what it does.
    pub state: HostEndState,
}

/// The state of a [`HostEndImage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostEndState {
    /// The guest reads what a producer of the host writes.
    Readable {
        /// The read that waits for the producer.
        pending: Option<StreamReadImage>,
    },
    /// The guest writes to the host.
    Writable {
        /// The write that waits for the host.
        pending: Option<StreamWriteImage>,
    },
    /// A readable end that has given everything, and the guest knows it: the
    /// writer of the stream is gone, or the value of the future was read. The
    /// guest can only drop it.
    ReadableDone,
    /// A writable end that takes nothing more, and the guest knows it: the
    /// reader of the stream is gone, or the future has its value. The guest
    /// can only drop it.
    WritableDone,
}

impl HostEndState {
    /// Whether the end has no host's part anymore, so that a restore takes no
    /// [`HostEnd`] for it.
    pub fn is_done(&self) -> bool {
        matches!(
            self,
            HostEndState::ReadableDone | HostEndState::WritableDone
        )
    }
}

/// Where a waitable came from, as far as an image needs it.
///
/// The store reuses the ids of tasks and threads, so an id does not tell
/// whether a task still is the one that made a call. The number of its export
/// call does.
#[derive(Clone)]
pub(crate) enum Origin {
    /// The host called this export.
    Export {
        /// The number of the call in its store.
        seq: u64,
        export: ExportIndex,
        /// Alive while the embedder has neither taken the result from the
        /// future of the call nor dropped that future.
        unread: Weak<()>,
    },
    /// The guest made this async-lowered host call.
    HostCall(CallSite),
    /// The number of the export call whose task made the last read of this
    /// readable end. It is `None` for a task that the host did not call.
    Read(Option<u64>),
    /// The embedder's identifier of the host's part of a future or stream, on
    /// the end that the host holds.
    HostEnd(u64),
    /// A restore made this readable end, and the guest does not have it yet.
    Restored,
}

/// The number of items that a producer of the host has produced and the reader
/// has not taken yet. The `try_into` function of a host writer answers this
/// type itself instead of asking its producer.
pub(super) struct BufferedItems(pub(super) usize);

/// Returns the number of buffered items of a host writer, or `None` if it is
/// piped into a consumer.
fn buffered_items(try_into: &TryInto) -> Option<usize> {
    let items = try_into(TypeId::of::<BufferedItems>())?;
    Some(items.downcast_ref::<BufferedItems>()?.0)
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
    /// The instance that [`Instance::restore_suspended`] changes. It stays set
    /// if the restore fails.
    restoring: Option<Instance>,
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
        if self.restoring.is_some() {
            out.push("a restore of an instance has not finished or has failed".into());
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
    /// The ends with a waiting read or write of the host's part.
    host_ends: Vec<(TableId<TransmitHandle>, HostEndImage)>,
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

type CreateReader = Box<dyn FnOnce(&mut dyn VMStore) -> Result<TableId<TransmitHandle>> + Send>;
type AcceptReader = Box<dyn FnOnce(&mut dyn VMStore, TableId<TransmitHandle>) -> Result<()> + Send>;

/// Makes the host's part of a [`HostEndImage`].
enum AttachHostEnd {
    /// Makes the readable end that the guest gets.
    Produce(AlwaysMut<CreateReader>),
    /// Gets the readable end of what the guest writes.
    Consume(AlwaysMut<AcceptReader>),
}

/// The guest's end of a future or stream of an image together with the
/// embedder's new part of it, for [`Instance::restore_suspended`].
pub struct HostEnd {
    image: HostEndImage,
    store: StoreId,
    is_future: bool,
    typecheck: fn(Option<&InterfaceType>, &InstanceType<'_>) -> Result<()>,
    attach: AttachHostEnd,
}

impl HostEndImage {
    /// Gives this readable end of a future a new `producer`, as
    /// [`FutureReader::new`] does.
    ///
    /// [`Instance::restore_suspended`] makes the reader and gives it to
    /// `configure`, which does what the embedder does with each reader before a
    /// guest gets it, such as [`FutureReader::set_host_end_id`] and
    /// [`FutureReader::register_terminal_observer`]. The producer is first
    /// polled when the guest reads, or after the tasks have continued if a
    /// read already waits.
    ///
    /// The reader belongs to the guest. `configure` must not close, pipe or
    /// replace it, and must not keep another reader of the same end or give one
    /// away, such as a clone of a [`FutureAny`](crate::component::FutureAny).
    /// This can invalidate the handle of the guest. The restore detects common
    /// violations and fails then, but it does not detect all of them, and none
    /// after it has returned.
    pub fn produce_future<T, R>(
        &self,
        store: impl AsContextMut<Data = T>,
        producer: impl FutureProducer<T, Item = R>,
        configure: impl FnOnce(StoreContextMut<'_, T>, &mut FutureReader<R>) -> Result<()>
        + Send
        + 'static,
    ) -> HostEnd
    where
        T: 'static,
        R: Lower + Lift + Send + Sync + 'static,
    {
        self.attach::<T, R>(store, true, |token| {
            AttachHostEnd::Produce(AlwaysMut::new(Box::new(move |store| {
                let mut store = token.as_context_mut(store);
                let mut reader = FutureReader::new(&mut store, producer)?;
                let made = reader.id();
                mark_restored_reader(store.0, made)?;
                configure(store.as_context_mut(), &mut reader)?;
                ensure!(reader.id() == made, "{READER_CHANGED}");
                Ok(made)
            })))
        })
    }

    /// Like [`HostEndImage::produce_future`] for a readable end of a stream,
    /// with the same rules for `configure`.
    ///
    /// The guest has every item that the captured producer gave to its
    /// [`Destination`](crate::component::Destination), so the new producer
    /// starts with the next one.
    pub fn produce_stream<T, R>(
        &self,
        store: impl AsContextMut<Data = T>,
        producer: impl StreamProducer<T, Item = R>,
        configure: impl FnOnce(StoreContextMut<'_, T>, &mut StreamReader<R>) -> Result<()>
        + Send
        + 'static,
    ) -> HostEnd
    where
        T: 'static,
        R: Lower + Lift + Send + Sync + 'static,
    {
        self.attach::<T, R>(store, false, |token| {
            AttachHostEnd::Produce(AlwaysMut::new(Box::new(move |store| {
                let mut store = token.as_context_mut(store);
                let mut reader = StreamReader::new(&mut store, producer)?;
                let made = reader.id();
                mark_restored_reader(store.0, made)?;
                configure(store.as_context_mut(), &mut reader)?;
                ensure!(reader.id() == made, "{READER_CHANGED}");
                Ok(made)
            })))
        })
    }

    /// Gives `accept` the reader of what the guest writes to this future.
    ///
    /// `accept` runs in [`Instance::restore_suspended`]. It does what the
    /// embedder did with the captured reader: set an identifier, register an
    /// interceptor, and then pipe or keep it. A waiting write starts again
    /// after the tasks have continued. An interceptor gets a new
    /// [`write_started`](crate::component::GuestWriteInterceptor::write_started)
    /// for it.
    pub fn consume_future<T: 'static, R: ComponentType + 'static>(
        &self,
        store: impl AsContextMut<Data = T>,
        accept: impl FnOnce(StoreContextMut<'_, T>, FutureReader<R>) -> Result<()> + Send + 'static,
    ) -> HostEnd {
        self.attach::<T, R>(store, true, |token| {
            AttachHostEnd::Consume(AlwaysMut::new(Box::new(move |store, id| {
                accept(token.as_context_mut(store), FutureReader::new_(id))
            })))
        })
    }

    /// Like [`HostEndImage::consume_future`] for a writable end of a stream.
    pub fn consume_stream<T: 'static, R: ComponentType + 'static>(
        &self,
        store: impl AsContextMut<Data = T>,
        accept: impl FnOnce(StoreContextMut<'_, T>, StreamReader<R>) -> Result<()> + Send + 'static,
    ) -> HostEnd {
        self.attach::<T, R>(store, false, |token| {
            AttachHostEnd::Consume(AlwaysMut::new(Box::new(move |store, id| {
                accept(token.as_context_mut(store), StreamReader::new_(id))
            })))
        })
    }

    fn attach<T: 'static, R: ComponentType>(
        &self,
        mut store: impl AsContextMut<Data = T>,
        is_future: bool,
        attach: impl FnOnce(StoreToken<T>) -> AttachHostEnd,
    ) -> HostEnd {
        let store = store.as_context_mut();
        HostEnd {
            image: *self,
            store: store.0.id(),
            is_future,
            typecheck: types::typecheck_payload::<R>,
            attach: attach(StoreToken::new(store)),
        }
    }
}

/// Marks `read`, which is new. The store reuses the ids of closed ends, so an
/// id alone does not tell whether an end is still the same one.
fn mark_restored_reader(store: &mut StoreOpaque, read: TableId<TransmitHandle>) -> Result<()> {
    let state = store.concurrent_state_mut()?;
    state.get_mut(read)?.common.origin = Some(Origin::Restored);
    Ok(())
}

const READER_CHANGED: &str =
    "a closure has closed, piped, replaced or given away the reader of a restored end";

/// Fails unless `read` is still the end that [`mark_restored_reader`] marked,
/// has the guest handle `handle`, is in `set`, and is unused.
///
/// This detects common violations of the rules for `configure`, not all. For
/// example, another instance can have given a copy of the reader the same
/// handle.
fn check_restored_reader(
    store: &mut StoreOpaque,
    read: TableId<TransmitHandle>,
    handle: Option<u32>,
    set: Option<TableId<WaitableSet>>,
) -> Result<()> {
    let state = store.concurrent_state_mut()?;
    let Ok(TransmitHandle { common, state: id }) = state.get_mut(read) else {
        bail!("{READER_CHANGED}");
    };
    let is_same = matches!(common.origin, Some(Origin::Restored))
        && common.handle == handle
        && common.set == set;
    let id = *id;
    let transmit = state.get_mut(id)?;
    let is_unused = matches!(transmit.read, ReadState::Open)
        && matches!(
            &transmit.write,
            WriteState::HostReady { try_into, .. } if buffered_items(try_into) == Some(0)
        );
    ensure!(is_same && is_unused, "{READER_CHANGED}");
    Ok(())
}

impl<T> FutureReader<T> {
    /// Identifies the host's part of this future for
    /// [`Instance::capture_suspended`], which refuses a future with a part in
    /// the host that has no identifier.
    ///
    /// For a future of the host this is the producer, so set it before the
    /// reader goes to the guest. For a future of the guest it is what the
    /// embedder does with this reader, so set it before the reader is piped.
    ///
    /// A future of the host that goes to the guest and comes back keeps its
    /// identifier. A future of the guest keeps it only until the guest reads
    /// it. The embedder must set a new one each time that it takes the reader
    /// over, or it cannot tell the new use from the old one.
    ///
    /// The reader must belong to `store`. As for the other methods of a reader,
    /// a wrong store is not always detected, and then another future or stream
    /// can get the identifier.
    ///
    /// The capture returns `id` in [`SuspendedLocals`] and gives it no meaning.
    /// The embedder should not use one twice in a store. A later call replaces
    /// the identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if this future has already been closed.
    pub fn set_host_end_id(&mut self, mut store: impl AsContextMut, id: u64) -> Result<()> {
        set_host_end_id(store.as_context_mut().0, self.id(), id)
    }

    /// Returns the identifier that [`FutureReader::set_host_end_id`] gave to
    /// the host's part of this future, or `None` if it has none.
    ///
    /// With it, the embedder recognizes a future that it gave to a guest and
    /// that comes back, before it takes the reader over and sets a new
    /// identifier. A future that a guest made has no identifier when it first
    /// comes to the host.
    ///
    /// The reader must belong to `store` and be the only one of this future. A
    /// copy, as [`FutureAny`](crate::component::FutureAny) allows, is invalid
    /// after the future was closed, and can then give the identifier of another
    /// future.
    ///
    /// # Errors
    ///
    /// Returns an error if this future has already been closed.
    pub fn host_end_id(&self, mut store: impl AsContextMut) -> Result<Option<u64>> {
        host_end_id(store.as_context_mut().0, self.id())
    }
}

impl<T> StreamReader<T> {
    /// Like [`FutureReader::set_host_end_id`] for a stream.
    pub fn set_host_end_id(&mut self, mut store: impl AsContextMut, id: u64) -> Result<()> {
        set_host_end_id(store.as_context_mut().0, self.id(), id)
    }

    /// Like [`FutureReader::host_end_id`] for a stream.
    pub fn host_end_id(&self, mut store: impl AsContextMut) -> Result<Option<u64>> {
        host_end_id(store.as_context_mut().0, self.id())
    }
}

fn set_host_end_id(store: &mut StoreOpaque, read: TableId<TransmitHandle>, id: u64) -> Result<()> {
    let state = store.concurrent_state_mut()?;
    let transmit = state.get_mut(read)?.state;
    let end = state.get_mut(transmit)?.host_end();
    state.get_mut(end)?.common.origin = Some(Origin::HostEnd(id));
    Ok(())
}

fn host_end_id(store: &mut StoreOpaque, read: TableId<TransmitHandle>) -> Result<Option<u64>> {
    let state = store.concurrent_state_mut_without_forcing_current_thread();
    let transmit = state.get_mut(read)?.state;
    let end = state.get_mut(transmit)?.host_end();
    state.host_end_id(end)
}

impl TransmitState {
    /// The end that the host holds if one end is not in the guest. A guest can
    /// only pass on the readable end, so the host writes what it created and
    /// reads everything else.
    fn host_end(&self) -> TableId<TransmitHandle> {
        match self.origin {
            TransmitOrigin::Host { typecheck: _ } => self.write_handle,
            TransmitOrigin::GuestFuture(..) | TransmitOrigin::GuestStream(..) => self.read_handle,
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
    /// is not a call in the image or a transfer of an identified future or
    /// stream. The embedder does not count those.
    ///
    /// # Futures and streams of the host
    ///
    /// The host's part of a future or stream is a producer, a consumer or a
    /// reader that the embedder holds. The image does not hold it, nor its
    /// observers and interceptors. The embedder identifies each one with
    /// [`FutureReader::set_host_end_id`] or [`StreamReader::set_host_end_id`],
    /// finds it in [`SuspendedLocals`], and carries what it needs to make it
    /// again. An end that is done, see [`HostEndState::is_done`], needs no
    /// identifier.
    ///
    /// [`SuspendedLocals`] is for the embedder that captures. If it ignores a
    /// context of a task in there, the image loses it.
    ///
    /// # Tasks that have returned
    ///
    /// A task can go on after it has returned its result. The image holds the
    /// task and says so in [`TaskImage::returned`], but it does not hold the
    /// result. The embedder must keep that itself if it needs it after the
    /// restore.
    ///
    /// # Errors
    ///
    /// Fails without changing anything when the image would lose state:
    ///
    /// * the store runs, has queued work, or is poisoned;
    /// * the store has another component instance, because it could hold a copy
    ///   of a stream or future of this one. One whose instantiation has failed
    ///   does not count;
    /// * a task waits on a native stack, was called by a guest, runs in more
    ///   than one thread;
    /// * a waiting task has returned its result, but the embedder has neither
    ///   taken it from the future of the call nor dropped that future;
    /// * two tasks wait on the same waitable set;
    /// * an event has not been delivered to the guest yet;
    /// * a handle is borrowed, or is a guest subtask or an error context;
    /// * a stream or future has both ends in the guest, but in different
    ///   (sub)component instances, or has a pending write, a written value or a
    ///   dropped end that the guest does not know of;
    /// * two handles name the same end of a stream or future;
    /// * the host's part of a stream or future has no identifier;
    /// * a producer of the host has produced items that the guest has not
    ///   read, or the host has taken a part of a pending write;
    /// * a read or write is cancelled but has not settled, or the host has
    ///   dropped the reader of a stream or future and the guest does not know;
    /// * a guest wrote to a future before the host piped its reader, and that
    ///   write still waits;
    /// * an `own` handle is lent to anything but the pending host calls in the
    ///   image;
    /// * a host call has completed or is cancelled but its handle still
    ///   exists, holds a `borrow` handle, or borrows a resource of the host;
    /// * a pending host call got a borrow that the guest itself had only
    ///   borrowed, even if the guest has dropped its `borrow` handle since;
    /// * a pending host call, or read of a stream or future, was made by a task
    ///   that has exited;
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

        let host = self.capture_streams(store, &handles, &sets, &positions, &mut image)?;
        locals.host_ends = host.ends;
        locals.host_pairs = host.pairs;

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
        // holds, a transfer.
        let per_task = if cfg!(feature = "task-group-hook") {
            4 // task, thread, set for synchronous calls, task group
        } else {
            3
        };
        let expected = image.tasks.len() * per_task
            + image.sets.len()
            + image.calls.len()
            // state and both ends
            + (image.streams.len() + image.host_ends.len() + locals.host_pairs.len()) * 3;
        let entries = state.table.get_mut().iter_mut().count();
        if entries != expected {
            bail!(
                "the store has {entries} task and waitable entries, but the image accounts for \
                 {expected}"
            );
        }
        let futures = state.futures_mut()?.len();
        if futures != image.calls.len() + host.transfers + host_futures {
            bail!(
                "the store has {futures} pending host future(s), but the image has {} call(s) and \
                 {} transfer(s), and the embedder declares {host_futures} future(s)",
                image.calls.len(),
                host.transfers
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
    /// `host_ends` has one entry for each of [`SuspendedImage::host_ends`] that
    /// is not done, in the same order. Their closures run in this order before
    /// this function returns, and after every check of the arguments. The
    /// embedder also makes the futures and streams of
    /// [`SuspendedLocals::host_pairs`] and its own futures again. It does this
    /// after this function has returned or in a closure, because the store must
    /// be idle before.
    ///
    /// The closures cannot call into this instance, and neither can an
    /// interceptor that hears of a waiting write before this function returns.
    /// Such a call fails. The restore fails too if a closure or interceptor has
    /// poisoned the store, even if it does not report that: a failed synchronous
    /// call and a failed [`Func::start_call_concurrent`] do this. A failed
    /// [`TypedFunc::start_call_concurrent`](crate::component::TypedFunc::start_call_concurrent)
    /// does not.
    ///
    /// # Continuing the tasks
    ///
    /// The embedder then makes one concurrent export call for each task, in the
    /// order of [`SuspendedImage::tasks`]. The call ignores its parameters, does
    /// not start the export again, and completes with the result of the captured
    /// task.
    ///
    /// A task with [`TaskImage::returned`] needs its call too. This call has a
    /// task and a task group as every other one, and completes with the error
    /// [`TaskAlreadyReturned`] when the event loop has continued the tasks. The
    /// task goes on, and its task group ends when it exits.
    ///
    /// No task runs, and no host call starts, until the last of these calls is
    /// made. The event loop then continues all tasks together: each waits
    /// again, then the waiting reads and writes of `host_ends` start in their
    /// order, and then the host calls in the order of `calls`, each as the task
    /// that made it. A concurrent call after the last task is an ordinary new
    /// call, and runs after that.
    ///
    /// The event loop first polls the producers and consumers of `host_ends`
    /// when all of this has started, in no particular order among themselves
    /// and the effects of `calls`. No guest task is current then. One that is
    /// ready at once completes the read or write with an event, because the
    /// guest already knows it as pending. If the image has no tasks, its waiting
    /// writes start before this function returns, and the event loop polls
    /// their consumers when it runs next.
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
    /// `contexts`, `calls` or `host_ends` do not match, which includes the
    /// payload type of an end. This does not prove that the image is from this
    /// component, see [`SuspendedImage`]. An error after these checks, such as
    /// a failed allocation or an error of a closure of `host_ends`, can leave
    /// the instance with a part of the image. The instance then refuses every
    /// call, and the embedder must drop the store.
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
        host_ends: Vec<HostEnd>,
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
        self.check_host_ends(store, image, &host_ends)?;

        // The closures of the embedder must not enter an instance that has only
        // a part of the image, and nothing may enter it after a failure.
        store.concurrent_state_mut()?.suspended.restoring = Some(*self);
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
        // No end gets its handle before the last of these closures has run. A
        // reader with a handle was then given to another instance.
        let mut attached = Vec::new();
        let mut host_ends = host_ends.into_iter();
        for image in &image.host_ends {
            if image.state.is_done() {
                continue;
            }
            let Some(host_end) = host_ends.next() else {
                bail_bug!("a checked end has no host's part");
            };
            attached.push((self.attach_host_end(store, image, host_end.attach)?, *image));
        }
        let mut waiting_ends = Vec::new();
        let mut readers = Vec::new();
        for (end, image) in attached {
            let (at_rest, is_waiting) = match image.state {
                HostEndState::Readable { pending } => {
                    (TransmitLocalState::Read { done: false }, pending.is_some())
                }
                HostEndState::Writable { pending } => {
                    (TransmitLocalState::Write { done: false }, pending.is_some())
                }
                _ => bail_bug!("an end that is done has a host's part"),
            };
            let is_readable = matches!(at_rest, TransmitLocalState::Read { .. });
            let local = if is_waiting {
                waiting_ends.push((end, image));
                TransmitLocalState::Busy
            } else {
                at_rest
            };
            if is_readable {
                check_restored_reader(store, end, None, None)?;
            }
            self.insert_end(store, image.instance, image.ty, &image.end, end, local)?;
            if is_readable {
                let set = store.concurrent_state_mut()?.get_mut(end)?.common.set;
                readers.push((end, image.end.handle, set));
            }
        }
        for image in &image.host_ends {
            if image.state.is_done() {
                self.restore_done_end(store, image)?;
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
        let restored = RestoredTasks {
            owner: *self,
            tasks: image.tasks.clone(),
            contexts,
            calls,
            reads,
            host_ends: waiting_ends,
            threads: Vec::new(),
        };
        if restored.tasks.is_empty() {
            restored.start_transfers(store)?;
        }
        // An interceptor of a write that has just started is the last code of
        // the embedder that could have taken a reader.
        for (end, handle, set) in readers {
            check_restored_reader(store, end, Some(handle), set)?;
            store.concurrent_state_mut()?.get_mut(end)?.common.origin = None;
        }
        let suspended = &mut store.concurrent_state_mut()?.suspended;
        if !restored.tasks.is_empty() {
            suspended.restored = Some(restored);
        }
        suspended.restoring = None;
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
                    // The embedder's receiver of the result. It is gone when
                    // the task has returned. Else the call that continues the
                    // task has its own.
                    tx: _,
                    host_future_present: _,
                    caller: None
                }
            ),
            "a running task was not called by the top-level host"
        );
        let returned = lift_result.is_none();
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
                // Only the caller in a guest gets its result from here.
                && result.is_none()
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
        let Some(Origin::Export {
            seq,
            export,
            unread,
        }) = origin
        else {
            bail_bug!("a task that the host called has no export");
        };
        let (seq, export) = (*seq, *export);
        ensure!(
            !returned || unread.strong_count() == 0,
            "the embedder has not taken the result of a task that has returned"
        );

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
            returned,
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

    /// Captures the streams and futures in `handles` into `image`, and finds
    /// those that only the host holds.
    fn capture_streams(
        &self,
        store: &mut StoreOpaque,
        handles: &[(GuestHandle, AsyncSlot)],
        sets: &SetHandles,
        tasks: &TaskPositions,
        image: &mut SuspendedImage,
    ) -> Result<CapturedHostEnds> {
        let component = self.id().get(store).component().clone();
        let state = store.concurrent_state_mut()?;
        let mut ends = GuestEnds::new();
        for (place, slot) in handles {
            let (ty, rep, local) = match slot {
                AsyncSlot::Stream { ty, rep, state } => (TransmitIndex::Stream(*ty), rep, state),
                AsyncSlot::Future { ty, rep, state } => (TransmitIndex::Future(*ty), rep, state),
                AsyncSlot::HostTask { .. } | AsyncSlot::WaitableSet { .. } => continue,
            };
            let end = GuestEnd {
                place: *place,
                ty: ty.into(),
                local,
            };
            // The host can give a guest several copies of a `StreamAny` or
            // `FutureAny`.
            if let Some(other) = ends.insert(TableId::new(*rep), end) {
                bail!(
                    "handles {} and {} name the same end of a stream or future",
                    other.place.1,
                    place.1
                );
            }
        }
        let mut host = CapturedHostEnds::default();
        let mut host_ends = Vec::new();
        for (id, end) in &ends {
            let TransmitHandle {
                common,
                state: transmit,
            } = state.get_mut(*id)?;
            let place = StreamEndImage {
                handle: end.place.1,
                set: captured_set(common, end.place, sets)?,
            };
            let transmit = *transmit;
            let (write, read) = {
                let transmit = state.get_mut(transmit)?;
                (transmit.write_handle, transmit.read_handle)
            };
            let read_end = state.get_mut(read)?;
            let read_origin = read_end.common.origin.clone();
            match (ends.get(&write), ends.get(&read)) {
                (Some(writer), Some(reader)) => {
                    // The writable end captures both.
                    if *id == write {
                        let read = StreamEndImage {
                            handle: reader.place.1,
                            set: captured_set(&read_end.common, reader.place, sets)?,
                        };
                        let pending_read = self.capture_pair(
                            component.types(),
                            state.get_mut(transmit)?,
                            (writer, reader),
                            read_origin,
                            tasks,
                        )?;
                        image.streams.push(StreamImage {
                            instance: writer.place.0,
                            ty: writer.ty,
                            write: place,
                            read,
                            pending_read,
                        });
                    }
                }
                _ => {
                    let other = if *id == write { read } else { write };
                    state.check_host_end_at_rest(other)?;
                    let host_id = state.host_end_id(other)?;
                    let (captured, transfers) = self.capture_host_end(
                        component.types(),
                        state.get_mut(transmit)?,
                        *id == read,
                        end,
                        read_origin,
                        tasks,
                    )?;
                    ensure!(
                        host_id.is_some() || captured.is_done(),
                        "the other end of handle {} is in the host and has no identifier",
                        place.handle
                    );
                    // Only the end that is left of a done one can still have
                    // the handle of the guest that dropped it.
                    ensure!(
                        captured.is_done() || state.get_mut(other)?.common.handle.is_none(),
                        "the other end of handle {} is in another instance",
                        place.handle
                    );
                    host.transfers += transfers;
                    host_ends.push((
                        HostEndImage {
                            instance: end.place.0,
                            ty: end.ty,
                            end: place,
                            state: captured,
                        },
                        host_id,
                    ));
                }
            }
        }
        image
            .streams
            .sort_by_key(|stream| (stream.instance, stream.write.handle));
        host_ends.sort_by_key(|(end, _)| (end.instance, end.end.handle));
        (image.host_ends, host.ends) = host_ends.into_iter().unzip();
        state.capture_host_pairs(&ends, &mut host)?;
        Ok(host)
    }

    /// Checks that a stream or future with both ends in the guest is at rest,
    /// and returns its pending read.
    fn capture_pair(
        &self,
        types: &ComponentTypes,
        transmit: &TransmitState,
        (writer, reader): (&GuestEnd<'_>, &GuestEnd<'_>),
        read_origin: Option<Origin>,
        tasks: &TaskPositions,
    ) -> Result<Option<StreamReadImage>> {
        let TransmitState {
            write_handle: _,
            read_handle: _,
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
        } = transmit;
        let handle = writer.place.1;
        ensure!(
            writer.place.0 == reader.place.0,
            "the other end of handle {handle} is in another sub-instance"
        );
        ensure!(
            matches!(writer.local, TransmitLocalState::Write { done: false })
                && matches!(write, WriteState::Open)
                && !*done,
            "handle {handle} has a pending or completed write, or a dropped end"
        );
        ensure!(
            terminal_observer.is_none()
                && read_observer.is_none()
                && write_observer.is_none()
                && write_interceptor.is_none()
                && pending_write_consumer.is_none()
                && !*native_reader_dropped,
            "the host observes the stream or future of handle {handle}"
        );
        ensure!(
            writer.ty == reader.ty && self.created(origin, writer.ty),
            "the stream or future of handle {handle} was made by another instance"
        );
        self.capture_read(types, read, *read_cancelled, reader, read_origin, tasks)
    }

    /// Captures the guest's `end` of a stream or future whose other end is not
    /// in the guest, together with the number of its futures in the store.
    fn capture_host_end(
        &self,
        types: &ComponentTypes,
        transmit: &TransmitState,
        is_readable: bool,
        end: &GuestEnd<'_>,
        read_origin: Option<Origin>,
        tasks: &TaskPositions,
    ) -> Result<(HostEndState, usize)> {
        let TransmitState {
            write_handle: _,
            read_handle: _,
            write,
            read,
            done,
            terminal_observer,
            read_observer,
            write_observer,
            write_interceptor,
            // Set while an interceptor waits for the host to pipe the reader.
            // The embedder does both again.
            pending_write_consumer: _,
            native_reader_dropped,
            read_cancelled,
            origin,
        } = transmit;
        let GuestEnd {
            place: (instance, handle),
            ty,
            local,
        } = *end;

        // What is left of the host's part of such an end never runs again.
        let is_done = match local {
            TransmitLocalState::Read { done: local_done } => {
                matches!(read, ReadState::Open)
                    && match ty {
                        TransmitType::Future(_) => *done,
                        TransmitType::Stream(_) => {
                            *local_done && matches!(write, WriteState::Dropped)
                        }
                    }
            }
            TransmitLocalState::Write { done: local_done } => {
                matches!(write, WriteState::Open)
                    && match ty {
                        TransmitType::Future(_) => *done,
                        TransmitType::Stream(_) => {
                            *local_done && matches!(read, ReadState::Dropped)
                        }
                    }
            }
            TransmitLocalState::Busy => false,
        };
        if is_done {
            ensure!(
                terminal_observer.is_none() && read_observer.is_none() && write_observer.is_none(),
                "an observer of handle {handle}, which is done, has not been called"
            );
            let state = if is_readable {
                HostEndState::ReadableDone
            } else {
                HostEndState::WritableDone
            };
            return Ok((state, 0));
        }

        // The embedder registers the observers and interceptors again.
        if is_readable {
            let WriteState::HostReady {
                produce: _,
                try_into,
                guest_offset,
                cancel,
                cancel_waker: _,
            } = write
            else {
                bail!("the writer of handle {handle} is gone, and the guest does not know");
            };
            ensure!(
                !*done && !*cancel && *guest_offset == 0,
                "the read of handle {handle} is cancelled or partly complete"
            );
            let pending =
                self.capture_read(types, read, *read_cancelled, end, read_origin, tasks)?;
            // A producer that has to wait has no items, and is in use.
            if pending.is_none() {
                match buffered_items(try_into) {
                    Some(0) => {}
                    Some(items) => bail!(
                        "the host has produced {items} item(s) for handle {handle} that the guest \
                         has not read"
                    ),
                    None => bail_bug!("the producer of handle {handle} is in use"),
                }
            }
            let transfers = usize::from(pending.is_some());
            return Ok((HostEndState::Readable { pending }, transfers));
        }

        let is_piped = match read {
            // The host holds the reader.
            ReadState::Open => false,
            ReadState::HostReady {
                consume: _,
                guest_offset,
                cancel,
                cancel_waker: _,
            } => {
                ensure!(
                    !*cancel && *guest_offset == 0,
                    "the write of handle {handle} is cancelled or partly complete"
                );
                true
            }
            _ => bail!("the reader of handle {handle} is gone, and the guest does not know"),
        };
        ensure!(
            !*native_reader_dropped,
            "the consumer of handle {handle} is gone, and the guest does not know"
        );
        ensure!(
            self.created(origin, ty),
            "the stream or future of handle {handle} was made by another instance"
        );
        let pending = match (write, local) {
            (WriteState::Open, TransmitLocalState::Write { done: false }) => None,
            (
                WriteState::GuestReady {
                    instance: write_instance,
                    caller,
                    ty: write_ty,
                    flat_abi,
                    options,
                    address,
                    count,
                    handle: write_handle,
                },
                TransmitLocalState::Busy,
            ) => {
                ensure!(
                    TransmitType::from(*write_ty) == ty
                        && caller.as_u32() == instance
                        && *flat_abi == transmit_flat_abi(types, *write_ty)
                        && write_instance.id() == self.id()
                        && *write_handle == handle,
                    "the write of handle {handle} is not at rest"
                );
                // A restored write starts at the host's part that is there
                // then. This decides whether the guest may write to the future
                // again after it has cancelled the write.
                ensure!(
                    *done == (ty.is_future() && is_piped && write_interceptor.is_none()),
                    "the write of handle {handle} started before the host piped the reader"
                );
                Some(StreamWriteImage {
                    options: options.as_u32(),
                    address: u32::try_from(*address)?,
                    count: count.as_u32(),
                })
            }
            _ => bail!("handle {handle} is not at rest"),
        };
        let transfers = usize::from(is_piped && pending.is_some());
        Ok((HostEndState::Writable { pending }, transfers))
    }

    /// Returns the pending guest read in `read`, the state of the guest's
    /// readable end `reader`.
    fn capture_read(
        &self,
        types: &ComponentTypes,
        read: &ReadState,
        read_cancelled: bool,
        reader: &GuestEnd<'_>,
        read_origin: Option<Origin>,
        tasks: &TaskPositions,
    ) -> Result<Option<StreamReadImage>> {
        let GuestEnd {
            place: (reader_instance, reader_handle),
            ty: reader_ty,
            local,
        } = *reader;
        let ReadState::GuestReady {
            ty,
            caller_instance,
            caller_thread,
            flat_abi,
            instance,
            options,
            address,
            count,
            handle,
        } = read
        else {
            // The cancellation flag is left over from an earlier read, and the
            // next read clears it.
            ensure!(
                matches!(
                    (read, local),
                    (ReadState::Open, TransmitLocalState::Read { done: false })
                ),
                "handle {reader_handle} has a dropped end or a read of the host"
            );
            return Ok(None);
        };
        ensure!(
            matches!(local, TransmitLocalState::Busy)
                && TransmitType::from(*ty) == reader_ty
                && caller_instance.as_u32() == reader_instance
                && *flat_abi == transmit_flat_abi(types, *ty)
                && instance.id() == self.id()
                && *handle == reader_handle
                && !read_cancelled,
            "the read of handle {reader_handle} is not at rest"
        );
        let caller = match read_origin {
            Some(Origin::Read(caller)) => caller,
            _ => None,
        };
        let Some(task) = task_position(tasks, caller, *caller_thread) else {
            bail!("handle {reader_handle} is read by a task that has exited");
        };
        Ok(Some(StreamReadImage {
            task,
            options: options.as_u32(),
            address: u32::try_from(*address)?,
            count: count.as_u32(),
        }))
    }

    /// Whether the guest created a stream or future of `origin` in this
    /// instance with the type `ty`.
    fn created(&self, origin: &TransmitOrigin, ty: TransmitType) -> bool {
        let (id, origin_ty) = match *origin {
            TransmitOrigin::Host { typecheck: _ } => return false,
            TransmitOrigin::GuestFuture(id, ty) => (id, TransmitIndex::Future(ty)),
            TransmitOrigin::GuestStream(id, ty) => (id, TransmitIndex::Stream(ty)),
        };
        id == self.id().instance() && ty == origin_ty.into()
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

        let check_type = |ty: TransmitType, instance: u32| {
            let owner = match ty {
                TransmitType::Stream(ty) if to_usize(ty) < env.num_stream_tables => {
                    types[TypeStreamTableIndex::from_u32(ty)].instance
                }
                TransmitType::Future(ty) if to_usize(ty) < env.num_future_tables => {
                    types[TypeFutureTableIndex::from_u32(ty)].instance
                }
                _ => bail!("the image has an unknown {ty:?}"),
            };
            ensure!(
                owner.as_u32() == instance,
                "{ty:?} of the image belongs to another instance"
            );
            Ok(())
        };
        // The type and the instance are checked already.
        let check_transfer = |store: &StoreOpaque,
                              ty: TransmitType,
                              instance: u32,
                              options_index: u32,
                              address: u32,
                              count: u32,
                              needs_lower: bool| {
            let options = canonical_options(options_index, instance)?;
            let CanonicalOptionsDataModel::LinearMemory(memory) = options.data_model else {
                bail!("a read or write of the image does not use linear memory");
            };
            let ty_index = ty.index();
            ensure!(
                !needs_lower
                    || memory.realloc.is_some()
                    || !ty_index
                        .payload(types)
                        .is_some_and(|payload| needs_realloc(types, payload)),
                "a read of the image has canonical options that do not fit"
            );
            ensure!(
                !ty.is_future() || count == 1,
                "the image transfers {count} items of a future"
            );
            self.check_bounds(
                store,
                OptionsIndex::from_u32(options_index),
                ty_index,
                to_usize(address),
                ItemCount::new(count)?.as_usize(),
            )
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
                + image.streams.len() * 2
                + image.host_ends.len();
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

        let check_read = |store: &StoreOpaque, ty, instance, read: &StreamReadImage| {
            ensure!(
                image_task(&image.tasks, read.task)?.instance == instance,
                "a task of the image reads a handle of another instance"
            );
            check_transfer(
                store,
                ty,
                instance,
                read.options,
                read.address,
                read.count,
                true,
            )
        };
        for stream in &image.streams {
            take(store, stream.instance, stream.write.handle)?;
            take(store, stream.instance, stream.read.handle)?;
            check_set(stream.instance, stream.write.set)?;
            check_set(stream.instance, stream.read.set)?;
            check_type(stream.ty, stream.instance)?;
            if let Some(read) = &stream.pending_read {
                check_read(store, stream.ty, stream.instance, read)?;
            }
        }
        for end in &image.host_ends {
            take(store, end.instance, end.end.handle)?;
            check_set(end.instance, end.end.set)?;
            check_type(end.ty, end.instance)?;
            match &end.state {
                HostEndState::Readable {
                    pending: Some(read),
                } => check_read(store, end.ty, end.instance, read)?,
                HostEndState::Writable {
                    pending: Some(write),
                } => check_transfer(
                    store,
                    end.ty,
                    end.instance,
                    write.options,
                    write.address,
                    write.count,
                    false,
                )?,
                HostEndState::Readable { pending: None }
                | HostEndState::Writable { pending: None }
                | HostEndState::ReadableDone
                | HostEndState::WritableDone => {}
            }
        }
        Ok(())
    }

    /// Checks that `host_ends` has the host's part of each end of `image`,
    /// which [`Instance::check_image`] accepted.
    fn check_host_ends(
        &self,
        store: &StoreOpaque,
        image: &SuspendedImage,
        host_ends: &[HostEnd],
    ) -> Result<()> {
        ensure!(
            host_ends
                .iter()
                .map(|end| &end.image)
                .eq(image.host_ends.iter().filter(|end| !end.state.is_done())),
            "the host ends are not those of the image in their order"
        );
        let types = InstanceType::new(self.id().get(store));
        for HostEnd {
            image,
            store: end_store,
            is_future,
            typecheck,
            attach,
        } in host_ends
        {
            let handle = image.end.handle;
            ensure!(
                *end_store == store.id(),
                "a host end was made for another store"
            );
            let is_readable = matches!(image.state, HostEndState::Readable { .. });
            let produces = matches!(attach, AttachHostEnd::Produce(_));
            ensure!(
                *is_future == image.ty.is_future() && produces == is_readable,
                "the host end for handle {handle} is of another kind"
            );
            typecheck(image.ty.index().payload(types.types), &types)
                .with_context(|| format!("wrong payload type for the host end of {handle}"))?;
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

    /// Gives the end `id` of a stream or future of type `ty` the guest handle
    /// of `end`.
    fn insert_end(
        &self,
        store: &mut StoreOpaque,
        instance: u32,
        ty: TransmitType,
        end: &StreamEndImage,
        id: TableId<TransmitHandle>,
        state: TransmitLocalState,
    ) -> Result<()> {
        store.concurrent_state_mut()?.get_mut(id)?.common.handle = Some(end.handle);
        let rep = id.rep();
        let slot = match ty.index() {
            TransmitIndex::Stream(ty) => AsyncSlot::Stream { ty, rep, state },
            TransmitIndex::Future(ty) => AsyncSlot::Future { ty, rep, state },
        };
        self.insert_async(store, (instance, end.handle), slot)?;
        if let Some(set) = end.set {
            let instance = RuntimeComponentInstanceIndex::from_u32(instance);
            self.waitable_join(store, instance, end.handle, set)?;
        }
        Ok(())
    }

    /// Creates the stream or future of `image` and returns its readable end.
    /// The end is busy if it has a pending read, which starts when the tasks
    /// continue.
    fn restore_stream(
        &self,
        store: &mut StoreOpaque,
        image: &StreamImage,
    ) -> Result<TableId<TransmitHandle>> {
        let (write, read) = self.new_guest_transmit(store, image.ty)?;
        self.insert_end(
            store,
            image.instance,
            image.ty,
            &image.write,
            write,
            TransmitLocalState::Write { done: false },
        )?;
        let state = if image.pending_read.is_some() {
            TransmitLocalState::Busy
        } else {
            TransmitLocalState::Read { done: false }
        };
        self.insert_end(store, image.instance, image.ty, &image.read, read, state)?;
        Ok(read)
    }

    /// Creates a stream or future as the guest would, and returns the writable
    /// and the readable end.
    fn new_guest_transmit(
        &self,
        store: &mut StoreOpaque,
        ty: TransmitType,
    ) -> Result<(TableId<TransmitHandle>, TableId<TransmitHandle>)> {
        store
            .concurrent_state_mut()?
            .new_transmit(TransmitOrigin::guest(self.id().instance(), ty.index()))
    }

    /// Creates the end of `image`, which is done.
    fn restore_done_end(&self, store: &mut StoreOpaque, image: &HostEndImage) -> Result<()> {
        let (write, read) = self.new_guest_transmit(store, image.ty)?;
        let state = store.concurrent_state_mut()?;
        let id = state.get_mut(read)?.state;
        let transmit = state.get_mut(id)?;
        transmit.done = true;
        let (end, local) = if matches!(image.state, HostEndState::ReadableDone) {
            transmit.write = WriteState::Dropped;
            (read, TransmitLocalState::Read { done: true })
        } else {
            transmit.read = ReadState::Dropped;
            (write, TransmitLocalState::Write { done: true })
        };
        self.insert_end(store, image.instance, image.ty, &image.end, end, local)
    }

    /// Makes the host's part of `image` and returns the guest's end, which has
    /// no handle yet.
    fn attach_host_end(
        &self,
        store: &mut dyn VMStore,
        image: &HostEndImage,
        attach: AttachHostEnd,
    ) -> Result<TableId<TransmitHandle>> {
        let end = match attach {
            AttachHostEnd::Produce(create) => create.into_inner()(store)?,
            AttachHostEnd::Consume(accept) => {
                let (write, read) = self.new_guest_transmit(store, image.ty)?;
                accept.into_inner()(store, read)?;
                write
            }
        };
        ensure!(
            store.may_enter(),
            "a closure of a host end has poisoned the store"
        );
        Ok(end)
    }

    /// Starts the guest read `pending` on the readable end `read` again, as
    /// `thread`, and returns the stream or future.
    fn restore_read(
        &self,
        store: &mut StoreOpaque,
        read: TableId<TransmitHandle>,
        (instance, handle): GuestHandle,
        ty: TransmitType,
        pending: &StreamReadImage,
        thread: QualifiedThreadId,
    ) -> Result<TableId<TransmitState>> {
        let ty = ty.index();
        let flat_abi = transmit_flat_abi(self.id().get(store).component().types(), ty);
        note_read(store, read, thread)?;
        let state = store.concurrent_state_mut()?;
        let id = state.get_mut(read)?.state;
        state.get_mut(id)?.read = ReadState::GuestReady {
            ty,
            caller_instance: RuntimeComponentInstanceIndex::from_u32(instance),
            caller_thread: thread,
            flat_abi,
            instance: *self,
            options: OptionsIndex::from_u32(pending.options),
            address: to_usize(pending.address),
            count: ItemCount::new(pending.count)?,
            handle,
        };
        Ok(id)
    }

    /// Starts the guest write `pending` on the writable end `write` of `image`
    /// again. Its result always arrives as an event.
    fn restore_write(
        &self,
        store: &mut dyn VMStore,
        write: TableId<TransmitHandle>,
        image: &HostEndImage,
        pending: &StreamWriteImage,
    ) -> Result<()> {
        let ty = image.ty.index();
        let flat_abi = transmit_flat_abi(self.id().get(store).component().types(), ty);
        let state = store.concurrent_state_mut()?;
        let id = state.get_mut(write)?.state;
        let interceptor = state.get_mut(id)?.write_interceptor.clone();
        if let Some(interceptor) = &interceptor {
            interceptor.take()?.write_started(store)?;
            ensure!(
                store.may_enter(),
                "the start of a guest write has poisoned the store"
            );
        }
        let state = store.concurrent_state_mut()?;
        let transmit = state.get_mut(id)?;
        let is_dropped = matches!(transmit.read, ReadState::Dropped);
        if is_dropped {
            // The embedder has closed the reader. The guest gets to know now.
            state.take_event(write.rep())?;
            let code = ReturnCode::Dropped(ItemCount::ZERO);
            return state.send_write_result(ty, id, image.end.handle, code);
        }
        transmit.write = WriteState::GuestReady {
            instance: *self,
            caller: RuntimeComponentInstanceIndex::from_u32(image.instance),
            ty,
            flat_abi,
            options: OptionsIndex::from_u32(pending.options),
            address: to_usize(pending.address),
            count: ItemCount::new(pending.count)?,
            handle: image.end.handle,
        };
        if let ReadState::HostReady { consume, .. } = &transmit.read {
            let future = consume();
            transmit.done = image.ty.is_future() && interceptor.is_none();
            store.pipe_from_guest(ty.kind(), id, future);
        }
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
/// next one, or when the restore of its instance has not finished.
pub(crate) fn check_export_call(store: &mut StoreOpaque, func: &Func) -> Result<()> {
    if !store.concurrency_support() {
        return Ok(());
    }
    let state = store.concurrent_state_mut_without_forcing_current_thread();
    ensure!(
        state
            .suspended
            .restoring
            .is_none_or(|owner| owner.id() != func.instance().id()),
        "a call cannot start before the restore of the instance has finished"
    );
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

/// Fails when the restore of the instance of `func` has not finished, or its
/// restored tasks do not wait again yet. A synchronous call would run before
/// them.
pub(crate) fn check_sync_call(store: &mut StoreOpaque, func: &Func) -> Result<()> {
    if !store.concurrency_support() {
        return Ok(());
    }
    let state = store.concurrent_state_mut_without_forcing_current_thread();
    let suspended = &state.suspended;
    let restored = suspended.restored.as_ref().map(|r| r.owner);
    let owner = restored.or(suspended.continuing).or(suspended.restoring);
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
        unread: Weak::new(),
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

/// Returns what the future of the export call that created `task` holds until
/// it completes or is dropped.
pub(crate) fn track_result(store: &mut StoreOpaque, task: TableId<GuestTask>) -> Result<Arc<()>> {
    let token = try_new::<Arc<_>>(())?;
    let task = store.concurrent_state_mut()?.get_mut(task)?;
    let Some(Origin::Export { unread, .. }) = &mut task.common.origin else {
        bail_bug!("a task that the host called has no export");
    };
    *unread = Arc::downgrade(&token);
    Ok(token)
}

impl RestoredTasks {
    /// Makes the thread of each export call the thread of its captured task,
    /// and then starts the host calls.
    fn continue_tasks(mut self, store: &mut dyn VMStore) -> Result<()> {
        let RestoredTasks {
            owner,
            tasks,
            contexts,
            calls: _,
            reads: _,
            host_ends: _,
            threads,
        } = &mut self;
        let owner = *owner;
        for ((image, context), thread) in tasks.iter().zip(mem::take(contexts)).zip(&*threads) {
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
            let task = state.get_mut(thread.task)?;
            task.embedder_context = context;
            if image.returned {
                // This is what `task.return` leaves, so another one traps, and
                // the exit of the task ends it.
                task.lift_result = None;
                if let Caller::Host { tx, .. } = &mut task.caller
                    && let Some(tx) = tx.take()
                {
                    // The embedder may have dropped the call.
                    _ = tx.send(Box::new(TaskAlreadyReturned));
                }
            }
            store.set_running(thread.thread)?;
            let wait = callback_code::WAIT | (image.set << 4);
            owner.handle_callback_code(store, *thread, index, wait)?;
        }
        self.start_transfers(store)?;

        for ReissuedCall { call, start, .. } in mem::take(&mut self.calls) {
            let index = RuntimeComponentInstanceIndex::from_u32(
                image_task(&self.tasks, call.task)?.instance,
            );
            let (state, counter) =
                store.instance_state_and_handle_counter(owner.runtime_instance(index));
            state
                .handle_table()
                .release_reserved_task(counter, call.handle)?;
            store.set_thread(self.thread_of(call.task)?)?;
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

    fn thread_of(&self, task: u32) -> Result<QualifiedThreadId> {
        match self.threads.get(to_usize(task)) {
            Some(thread) => Ok(*thread),
            None => bail_bug!("restored task {task} has no thread"),
        }
    }

    /// Starts the waiting reads and writes of the streams and futures.
    fn start_transfers(&self, store: &mut dyn VMStore) -> Result<()> {
        let restore_read = |store: &mut dyn VMStore, end, place, ty, pending: &StreamReadImage| {
            let thread = self.thread_of(pending.task)?;
            self.owner
                .restore_read(store, end, place, ty, pending, thread)
        };
        for (end, stream) in &self.reads {
            if let Some(pending) = &stream.pending_read {
                let place = (stream.instance, stream.read.handle);
                restore_read(store, *end, place, stream.ty, pending)?;
            }
        }
        for (end, image) in &self.host_ends {
            match &image.state {
                HostEndState::Readable {
                    pending: Some(pending),
                } => {
                    let place = (image.instance, image.end.handle);
                    let id = restore_read(store, *end, place, image.ty, pending)?;
                    let transmit = store.concurrent_state_mut()?.get_mut(id)?;
                    let WriteState::HostReady { produce, .. } = &transmit.write else {
                        bail!("the reader for handle {} was closed", place.1);
                    };
                    // This is the read of a guest whose producer was not ready
                    // at once, so its result always arrives as an event.
                    let future = produce();
                    store.pipe_to_guest(image.ty.index().kind(), id, future);
                }
                HostEndState::Writable {
                    pending: Some(pending),
                } => self.owner.restore_write(store, *end, image, pending)?,
                _ => {}
            }
        }
        Ok(())
    }
}

/// A guest's end of a stream or future, as its handle table has it.
struct GuestEnd<'a> {
    place: GuestHandle,
    ty: TransmitType,
    local: &'a TransmitLocalState,
}

/// The ends of streams and futures that the guest holds.
type GuestEnds<'a> = BTreeMap<TableId<TransmitHandle>, GuestEnd<'a>>;

/// The host's parts of streams and futures that a capture found.
#[derive(Default)]
struct CapturedHostEnds {
    /// See [`SuspendedLocals::host_ends`].
    ends: Vec<Option<u64>>,
    /// See [`SuspendedLocals::host_pairs`].
    pairs: Vec<u64>,
    /// The number of their futures in the store.
    transfers: usize,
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

    /// Returns the embedder's identifier of `end`, which the host holds or
    /// which is gone.
    fn host_end_id(&mut self, end: TableId<TransmitHandle>) -> Result<Option<u64>> {
        Ok(match self.get_mut(end)?.common.origin {
            Some(Origin::HostEnd(id)) => Some(id),
            _ => None,
        })
    }

    /// Fails unless `end`, which the host holds or which is gone, has no event
    /// and is in no set.
    fn check_host_end_at_rest(&mut self, end: TableId<TransmitHandle>) -> Result<()> {
        let WaitableCommon {
            event,
            set,
            // The caller checks this, because a guest that dropped the end
            // leaves it set.
            handle: _,
            origin: _,
        } = &self.get_mut(end)?.common;
        ensure!(
            event.is_none() && set.is_none(),
            "the host's end of a stream or future is not at rest"
        );
        Ok(())
    }

    /// Finds the streams and futures of which the guest has none of `ends`.
    fn capture_host_pairs(
        &mut self,
        ends: &GuestEnds<'_>,
        host: &mut CapturedHostEnds,
    ) -> Result<()> {
        let mut pairs = Vec::new();
        for (_, entry) in self.table.get_mut().iter_mut() {
            let Some(transmit) = entry.downcast_mut::<TransmitState>() else {
                continue;
            };
            if ends.contains_key(&transmit.write_handle) || ends.contains_key(&transmit.read_handle)
            {
                continue;
            }
            // The embedder carries all of this, so only the number of futures
            // matters here.
            let transfers = match (&transmit.write, &transmit.read) {
                (WriteState::HostReady { .. }, ReadState::HostToHost { .. }) => Some(1),
                // The reader is with the host, or a consumer has not taken all
                // of an item yet.
                (WriteState::HostReady { try_into, .. }, ReadState::Open) => {
                    Some(usize::from(buffered_items(try_into).is_none()))
                }
                // The guest has dropped its writable end.
                (WriteState::Dropped, ReadState::Open) => Some(0),
                _ => None,
            };
            pairs.push((transmit.read_handle, transmit.host_end(), transfers));
        }
        for (read, end, transfers) in pairs {
            // A handle means that another instance reads.
            let (None, Some(transfers)) = (self.get_mut(read)?.common.handle, transfers) else {
                bail!("a stream or future of another instance is in use");
            };
            // The dropped writer leaves an event for the reader.
            let Some(Origin::HostEnd(id)) = self.get_mut(end)?.common.origin else {
                bail!("the host holds a stream or future that has no identifier");
            };
            host.pairs.push(id);
            host.transfers += transfers;
        }
        host.pairs.sort();
        Ok(())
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

/// The layout that compiled code passes to a read or write of type `ty`.
fn transmit_flat_abi(types: &ComponentTypes, ty: TransmitIndex) -> Option<FlatAbi> {
    let payload = ty.payload(types);
    (matches!(ty, TransmitIndex::Stream(_)) && allow_intra_component_read_write(payload)).then(
        || {
            let abi = payload.map_or(&CanonicalAbiInfo::ZERO, |ty| types.canonical_abi(ty));
            FlatAbi {
                size: abi.size32,
                align: abi.align32,
            }
        },
    )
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
            returned: false,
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
