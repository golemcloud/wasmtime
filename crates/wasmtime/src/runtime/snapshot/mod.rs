//! Host access to the state of a component instance, for runtime snapshots.
//!
//! A runtime snapshot captures what a component instance's core instances
//! define: linear memories, globals and tables. It restores them into a fresh
//! instantiation of the same component in the same store layout. This module
//! exposes that state without rewriting the component:
//!
//! * [`component::Instance::snapshot_core_instances`] lists the core
//!   instances in an order that is the same for every instantiation of the
//!   same component.
//! * [`Instance::snapshot_memories`], [`Instance::snapshot_globals`] and
//!   [`Instance::snapshot_tables`] list the defined (not imported) entities of
//!   one core instance, exported or not, as the ordinary [`Memory`],
//!   [`Global`] and [`Table`] handles, whose existing methods read and write
//!   them.
//! * [`FuncRefIds`] and [`component::Instance::snapshot_func`] translate a
//!   `funcref` held in a table or global into a [`FuncRefId`] that does not
//!   depend on the store, and back.
//! * [`component::Instance::capture_suspended`] and
//!   [`component::Instance::restore_suspended`] carry the guest tasks that wait
//!   in their async callbacks, and the guest's ends of futures and streams, so
//!   that an instance need not be idle.
//! * [`MemoryImage`] and [`Memory::snapshot_map_image`] restore a memory by
//!   mapping an image copy-on-write, as instantiation maps a module's data.
//! * [`DataImage`] and [`Memory::snapshot_data_image`] give the module's data
//!   image, the baseline of the copy-on-write mapping of a memory's module
//!   data. It does not follow the memory's current contents or slot state;
//!   the consumer overlays the writes made after instantiation.

use crate::component;
use crate::prelude::*;
use crate::runtime::vm;
use crate::store::{StoreId, StoreOpaque};
use crate::{AsContext, AsContextMut, Func, Global, Instance, Memory, Table};
use alloc::sync::Arc;
use std::collections::HashMap;
use wasmtime_environ::component::TrampolineIndex;
use wasmtime_environ::{EntityRef, FuncIndex};

/// A `funcref` value in terms that hold across instantiations of the same
/// component.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FuncRefId {
    /// Function `func` (in the module's function index space) as seen by the
    /// core instance at position `instance` of
    /// [`component::Instance::snapshot_core_instances`]. Imported functions
    /// are identified by the importing instance's view of them.
    Core {
        /// Position of the core instance.
        instance: u32,
        /// Function index within that core instance's module.
        func: u32,
    },
    /// A function that the component itself provides to core instances, such
    /// as a lowered import or a canonical built-in.
    Trampoline(u32),
}

/// Translates `funcref` values of one component instance into [`FuncRefId`]s.
pub struct FuncRefIds {
    store: StoreId,
    by_addr: HashMap<usize, FuncRefId>,
}

impl FuncRefIds {
    /// Returns the identifier of `func`, or `None` when `func` was not
    /// created by this component instance (for example a host function).
    ///
    /// # Panics
    ///
    /// Panics if `func` or these ids do not belong to `store`.
    pub fn id(&self, store: impl AsContext, func: &Func) -> Option<FuncRefId> {
        let store = store.as_context().0;
        assert_eq!(
            store.id(),
            self.store,
            "funcref ids belong to another store"
        );
        let addr = func.vm_func_ref(store).as_ptr().addr();
        self.by_addr.get(&addr).copied()
    }

    /// The number of distinct funcrefs this component instance can produce.
    pub fn len(&self) -> usize {
        self.by_addr.len()
    }
}

impl component::Instance {
    /// Returns every core instance of this component instance, including
    /// adapter and shim instances. The order is the same for every
    /// instantiation of the same component.
    pub fn snapshot_core_instances(&self, mut store: impl AsContextMut) -> Vec<Instance> {
        let store = store.as_context_mut().0;
        let ids: Vec<_> = self.id().get(store).snapshot_instance_ids().collect();
        ids.into_iter()
            .map(|id| Instance::from_wasmtime(id, store))
            .collect()
    }

    /// Builds the translation of this component instance's `funcref` values
    /// into [`FuncRefId`]s.
    pub fn snapshot_func_ref_ids(&self, mut store: impl AsContextMut) -> FuncRefIds {
        let store: &mut StoreOpaque = store.as_context_mut().0;
        let component = self.id().get(store);
        let mut by_addr = HashMap::new();
        for (position, id) in component.snapshot_instance_ids().enumerate() {
            let instance = u32::try_from(position).unwrap();
            for (func, addr) in store.instance(id).snapshot_func_ref_addrs() {
                by_addr.insert(
                    addr,
                    FuncRefId::Core {
                        instance,
                        func: func.as_u32(),
                    },
                );
            }
        }
        let trampolines = component.component().env_component().trampolines.len();
        for i in 0..trampolines {
            let addr = component
                .trampoline_func_ref(TrampolineIndex::new(i))
                .as_ptr()
                .addr();
            by_addr.insert(addr, FuncRefId::Trampoline(u32::try_from(i).unwrap()));
        }
        FuncRefIds {
            store: store.id(),
            by_addr,
        }
    }

    /// Returns the function that `id` identifies in this component instance.
    pub fn snapshot_func(&self, mut store: impl AsContextMut, id: FuncRefId) -> Result<Func> {
        let store: &mut StoreOpaque = store.as_context_mut().0;
        let store_id = store.id();
        match id {
            FuncRefId::Core { instance, func } => {
                let instance_id = self
                    .id()
                    .get(store)
                    .snapshot_instance_ids()
                    .nth(usize::try_from(instance)?)
                    .ok_or_else(|| format_err!("no core instance at position {instance}"))?;
                let (_, registry, vm_instance) =
                    store.optional_gc_store_and_registry_and_instance_mut(instance_id);
                let index = FuncIndex::from_u32(func);
                let module = vm_instance.env_module();
                // Only imported and escaping functions have a `VMFuncRef`;
                // no funcref value can name any other function.
                ensure!(
                    module
                        .functions
                        .get(index)
                        .is_some_and(|f| { module.is_imported_function(index) || f.is_escaping() }),
                    "core instance {instance} has no funcref for function {func}"
                );
                // SAFETY: `store` owns this instance and its functions.
                Ok(unsafe { vm_instance.get_exported_func(registry, store_id, index) })
            }
            FuncRefId::Trampoline(i) => {
                let component = self.id().get(store);
                let index = usize::try_from(i)?;
                ensure!(
                    index < component.component().env_component().trampolines.len(),
                    "no trampoline {i}"
                );
                let func_ref = component.trampoline_func_ref(TrampolineIndex::new(index));
                // SAFETY: `store` owns this component instance's trampolines.
                Ok(unsafe { Func::from_vm_func_ref(store_id, func_ref) })
            }
        }
    }
}

impl Instance {
    /// Returns the memories this instance defines, with their index in the
    /// module's memory index space. Imported and shared memories are left out.
    pub fn snapshot_memories(&self, mut store: impl AsContextMut) -> Vec<(u32, Memory)> {
        let store = store.as_context_mut().0;
        let store_id = store.id();
        let instance = self.id.get(store);
        let imported = instance.env_module().num_imported_memories;
        instance
            .all_memories(store_id)
            .skip(imported)
            .filter_map(|(index, memory)| match memory {
                vm::ExportMemory::Unshared(memory) => Some((index.as_u32(), memory)),
                vm::ExportMemory::Shared(..) => None,
            })
            .collect()
    }

    /// Returns the globals this instance defines, mutable or not, with their
    /// index in the module's global index space.
    pub fn snapshot_globals(&self, mut store: impl AsContextMut) -> Vec<(u32, Global)> {
        let store = store.as_context_mut().0;
        let store_id = store.id();
        let instance = self.id.get(store);
        let imported = instance.env_module().num_imported_globals;
        instance
            .all_globals(store_id)
            .skip(imported)
            .map(|(index, global)| (index.as_u32(), global))
            .collect()
    }

    /// Returns the segments that `data.drop` and `elem.drop` dropped. They
    /// are guest state outside memories, globals and tables.
    ///
    /// Fails when a passive element segment holds a GC reference.
    pub fn snapshot_dropped_segments(
        &self,
        mut store: impl AsContextMut,
    ) -> Result<DroppedSegments> {
        let store = store.as_context_mut().0;
        let (data, elements) = self.id.get(store).snapshot_dropped_segments()?;
        Ok(DroppedSegments { data, elements })
    }

    /// Drops `segments` in this instance, which is a fresh instance of the
    /// same module as the one [`Instance::snapshot_dropped_segments`] ran on.
    ///
    /// Fails, changing nothing, when a passive element segment of this
    /// instance holds a GC reference.
    pub fn snapshot_drop_segments(
        &self,
        mut store: impl AsContextMut,
        segments: &DroppedSegments,
    ) -> Result<()> {
        let store = store.as_context_mut().0;
        self.id.get(store).snapshot_dropped_segments()?;
        self.id
            .get_mut(store)
            .snapshot_drop_segments(&segments.data, &segments.elements)
    }

    /// Returns the tables this instance defines, with their index in the
    /// module's table index space.
    pub fn snapshot_tables(&self, mut store: impl AsContextMut) -> Vec<(u32, Table)> {
        let store = store.as_context_mut().0;
        let store_id = store.id();
        let instance = self.id.get(store);
        let module = instance.env_module();
        module
            .tables
            .keys()
            .skip(module.num_imported_tables)
            .map(|index| (index.as_u32(), instance.get_exported_table(store_id, index)))
            .collect()
    }
}

/// The data and element segments of a core instance that `data.drop` and
/// `elem.drop` dropped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DroppedSegments {
    /// Runtime data segment indices.
    pub data: Vec<u32>,
    /// Passive element segment indices.
    pub elements: Vec<u32>,
}

/// An image of a whole linear memory that [`Memory::snapshot_map_image`]
/// maps copy-on-write. Creating one copies the bytes once into an anonymous
/// file; every restore then maps that file instead of copying.
#[derive(Clone)]
pub struct MemoryImage(pub(crate) Arc<vm::MemoryImage>);

impl MemoryImage {
    /// Creates an image from the bytes of a memory. The length must be a
    /// multiple of the host page size, which every memory with 64 KiB pages
    /// satisfies.
    pub fn new(bytes: Vec<u8>) -> Result<MemoryImage> {
        Ok(MemoryImage(try_new::<Arc<_>>(
            vm::MemoryImage::from_snapshot(bytes)?,
        )?))
    }

    /// Creates an image that maps `file` read-only instead of copying it.
    /// The file's length must be a multiple of the host page size.
    ///
    /// # Safety
    ///
    /// Nothing may write to or truncate the file while the image or any
    /// memory mapping it lives. A pooling allocator keeps the mapping in its
    /// slot after the store that restored it is dropped, until the slot is
    /// reused or the allocator is dropped. A change to the file changes guest
    /// memory, and a truncation raises `SIGBUS` on the next access.
    #[cfg(unix)]
    pub unsafe fn from_file(file: std::fs::File) -> Result<MemoryImage> {
        Ok(MemoryImage(try_new::<Arc<_>>(
            // SAFETY: the caller upholds the same contract.
            unsafe { vm::MemoryImage::from_snapshot_file(file)? },
        )?))
    }

    /// The length of the image in bytes.
    pub fn len(&self) -> usize {
        self.0.byte_len()
    }
}

/// The data image of a module's linear memory, the baseline of its
/// copy-on-write mapping, which [`Memory::snapshot_data_image`] gives. Pages
/// outside it are zero in the baseline.
#[cfg(has_virtual_memory)]
#[derive(Clone)]
pub struct DataImage(pub(crate) Arc<vm::MemoryImage>);

#[cfg(has_virtual_memory)]
impl DataImage {
    /// The offset in the linear memory where the image starts. It is a
    /// multiple of the host page size.
    pub fn offset(&self) -> usize {
        self.0.snapshot_data().0
    }

    /// The bytes of the image. Their length is a multiple of the host page
    /// size.
    pub fn bytes(&self) -> &[u8] {
        self.0.snapshot_data().1
    }
}

#[cfg(feature = "component-model-async")]
pub use crate::component::concurrent::snapshot::suspended::{
    CallImage, HostEnd, HostEndImage, HostEndState, LendImage, ReissuedCall, StreamEndImage,
    StreamImage, StreamReadImage, StreamWriteImage, SuspendedImage, SuspendedLocals,
    TaskAlreadyReturned, TaskImage, TransmitType, WaitableSetImage,
};
pub use crate::component::snapshot::{
    HandleInfo, HandleSlot, HandleTablesImage, InstanceHandlesImage,
};

#[cfg(feature = "gc-copying")]
mod gc;
#[cfg(feature = "gc-copying")]
pub use gc::{GcHeapImage, TypeKey};
