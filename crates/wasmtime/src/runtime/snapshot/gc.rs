//! Raw images of a store's GC heap.
//!
//! The image is a byte copy of the live part of the copying collector's
//! active semi-space, kept at the same offsets, with the allocator state.
//! References inside the heap and in reference globals are heap offsets, so
//! they stay valid in a heap that holds the same bytes at the same offsets.
//! Two things are store- or engine-specific and are translated:
//!
//! * The funcref side table holds `VMFuncRef` addresses. They are saved as
//!   [`FuncRefId`]s and resolved again in the restoring component instance.
//! * Object headers hold engine-wide type indices. They are saved as
//!   [`TypeKey`]s (a core instance and a type of its module) and rewritten
//!   to the restoring engine's indices.
//!
//! Only the copying collector can be imaged. Externrefs and exception
//! objects refer to host or store data, so a heap that holds any declines,
//! and so does a heap that a GC root other than a global refers to.

use super::{FuncRefId, FuncRefIds};
use crate::component;
use crate::prelude::*;
use crate::runtime::vm;
#[cfg(feature = "async")]
use crate::runtime::vm::VMStore;
#[cfg(feature = "async")]
use crate::store::Asyncness;
use crate::store::StoreOpaque;
use crate::{AsContextMut, Global};
use std::collections::HashMap;
use wasmtime_environ::{EngineOrModuleTypeIndex, TypeIndex};

/// A type of a core module, identified independently of the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TypeKey {
    /// Position of the core instance in
    /// [`component::Instance::snapshot_core_instances`].
    pub instance: u32,
    /// Index in that instance's module type index space.
    pub ty: u32,
}

/// A byte image of a store's GC heap. See the module documentation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GcHeapImage {
    /// Allocator state: active start and end, idle start and end, bump
    /// pointer.
    pub state: [u32; 5],
    /// Heap bytes from the active start to the bump pointer.
    pub bytes: Vec<u8>,
    /// The funcref side table, indexed by the IDs stored in the heap.
    pub func_refs: Vec<Option<FuncRefId>>,
    /// Each engine type index found in an object header, with its key.
    pub types: Vec<(u32, TypeKey)>,
    /// The size of the heap in bytes, which can exceed the semi-spaces while
    /// the second half is active.
    pub capacity: u64,
    /// The allocated bytes after the last collection, which steer whether
    /// the next allocation that does not fit collects or grows the heap.
    pub last_post_gc_allocated_bytes: Option<u64>,
}

impl component::Instance {
    /// Captures the GC heap of `store`, which only this component instance
    /// uses. Returns `None` when the store has no GC heap.
    ///
    /// Dead objects are imaged too, and a dead externref or exception object
    /// declines the image. Fails when a GC
    /// root other than a global refers to the heap (see
    /// [`component::Instance::snapshot_restore_gc_heap`]).
    pub fn snapshot_gc_heap(
        &self,
        mut store: impl AsContextMut,
        ids: &FuncRefIds,
    ) -> Result<Option<GcHeapImage>> {
        let store = store.as_context_mut().0;
        assert_eq!(store.id(), ids.store, "funcref ids belong to another store");
        if store.optional_gc_store_mut().is_none() {
            return Ok(None);
        }
        let keys = self.type_keys(store);
        check_roots(store)?;
        let gc = store.require_gc_store_mut()?;
        let state = vm::snapshot_heap_state(&*gc.gc_heap)?;
        let types = vm::snapshot_heap_types(&mut *gc.gc_heap, None)?
            .into_iter()
            .map(|ty| {
                keys.get(&ty)
                    .map(|key| (ty, *key))
                    .ok_or_else(|| format_err!("GC type {ty} belongs to no core instance"))
            })
            .collect::<Result<_>>()?;
        let bytes = gc.gc_heap.heap_slice()[state[0] as usize..state[4] as usize].to_vec();
        let capacity = u64::try_from(gc.gc_heap.heap_slice().len())?;
        let last_post_gc_allocated_bytes = gc
            .last_post_gc_allocated_bytes
            .map(u64::try_from)
            .transpose()?;
        let func_refs = gc
            .func_ref_table
            .snapshot_entries()
            .into_iter()
            .map(|addr| match addr {
                0 => Ok(None),
                addr => ids.by_addr.get(&addr).copied().map(Some).ok_or_else(|| {
                    format_err!("the GC heap refers to a function outside this component instance")
                }),
            })
            .collect::<Result<_>>()?;
        Ok(Some(GcHeapImage {
            state,
            bytes,
            func_refs,
            types,
            capacity,
            last_post_gc_allocated_bytes,
        }))
    }

    /// Replaces the contents of the GC heap of `store`, which only this
    /// freshly instantiated component instance uses, with `image`. The heap
    /// grows through the store's resource limiter.
    ///
    /// Both heaps must belong to the copying collector and hold no
    /// externrefs, and no GC root other than a global may refer to either
    /// heap: Wasm frames, tables, passive element segments, host roots and
    /// the pending exception. Everything is checked, and the heap grown,
    /// before the heap contents change.
    ///
    /// # Safety
    ///
    /// `image` must come from [`component::Instance::snapshot_gc_heap`] on an
    /// instance of the same component. A forged image corrupts the guest's
    /// view of its heap.
    ///
    /// Objects of the old heap are lost, so global references to them
    /// dangle. Restore every reference global with
    /// [`Global::snapshot_set_gc_ref`] before the next collection or call
    /// into the instance.
    #[cfg(feature = "async")]
    pub async unsafe fn snapshot_restore_gc_heap(
        &self,
        mut store: impl AsContextMut,
        image: &GcHeapImage,
    ) -> Result<()> {
        let mut store = store.as_context_mut();
        let func_refs = image
            .func_refs
            .iter()
            .map(|id| match id {
                None => Ok(None),
                Some(id) => {
                    let func = self.snapshot_func(&mut store, *id)?;
                    Ok(Some(vm::SendSyncPtr::new(func.vm_func_ref(store.0))))
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let (mut limiter, store) = store.0.resource_limiter_and_store_opaque();
        let by_key: HashMap<TypeKey, u32> = self
            .type_keys(store)
            .into_iter()
            .map(|(ty, key)| (key, ty))
            .collect();
        let type_map = image
            .types
            .iter()
            .map(|(old, key)| {
                by_key
                    .get(key)
                    .map(|new| (*old, *new))
                    .ok_or_else(|| format_err!("GC type {key:?} is not in this instance"))
            })
            .collect::<Result<HashMap<u32, u32>>>()?;
        let [start, active_end, _, idle_end, bump] = image.state;
        ensure!(
            start <= bump && (bump - start) as usize == image.bytes.len(),
            "GC heap image bytes do not match its state"
        );
        store.ensure_gc_store(limiter.as_mut()).await?;
        vm::snapshot_heap_state(&*store.require_gc_store()?.gc_heap)?;
        check_roots(store)?;
        let have = store.require_gc_store()?.gc_heap.heap_slice().len();
        let need = usize::try_from(image.capacity)?;
        ensure!(
            active_end.max(idle_end) as usize <= need,
            "GC heap image state does not fit its capacity"
        );
        if have < need {
            store
                .grow_gc_heap(limiter.as_mut(), (need - have) as u64, Asyncness::Yes)
                .await?;
        }
        let gc = store.require_gc_store_mut()?;
        ensure!(
            gc.gc_heap.heap_slice().len() >= need,
            "could not grow the GC heap to the image size"
        );
        gc.last_post_gc_allocated_bytes = image
            .last_post_gc_allocated_bytes
            .map(usize::try_from)
            .transpose()?;
        vm::snapshot_set_heap_state(&mut *gc.gc_heap, image.state)?;
        gc.gc_heap.heap_slice_mut()[start as usize..bump as usize].copy_from_slice(&image.bytes);
        if type_map.iter().any(|(old, new)| old != new) {
            vm::snapshot_heap_types(&mut *gc.gc_heap, Some(&|ty| type_map.get(&ty).copied()))?;
        }
        // SAFETY: every pointer was taken from a function of this store above.
        unsafe { gc.func_ref_table.snapshot_replace(&func_refs) };
        Ok(())
    }

    fn type_keys(&self, store: &mut StoreOpaque) -> HashMap<u32, TypeKey> {
        let mut keys = HashMap::new();
        let ids: Vec<_> = self.id().get(store).snapshot_instance_ids().collect();
        for (position, id) in ids.into_iter().enumerate() {
            let module = crate::Instance::from_wasmtime(id, store)._module(store);
            let env = module.env_module();
            for (index, ty) in env.types.iter() {
                let shared = match *ty {
                    EngineOrModuleTypeIndex::Engine(shared) => Some(shared),
                    EngineOrModuleTypeIndex::Module(index) => {
                        module.signatures().shared_type(index)
                    }
                    EngineOrModuleTypeIndex::RecGroup(_) => None,
                };
                if let Some(shared) = shared {
                    keys.entry(shared.bits()).or_insert(TypeKey {
                        instance: u32::try_from(position).unwrap(),
                        ty: TypeIndex::as_u32(index),
                    });
                }
            }
        }
        keys
    }
}

fn check_roots(store: &mut StoreOpaque) -> Result<()> {
    let violations = store.snapshot_gc_root_violations();
    if !violations.is_empty() {
        bail!("GC roots refer to the heap: {}", violations.join("; "));
    }
    Ok(())
}

impl Global {
    /// Reads a global of the `any` or `extern` hierarchy as a raw GC heap
    /// reference (0 for null). Function references are read with
    /// [`Global::get`] and [`FuncRefIds`].
    pub fn snapshot_gc_ref(&self, mut store: impl AsContextMut) -> Result<u32> {
        self.snapshot_gc_ref_slot(store.as_context_mut().0, None)
    }

    /// Writes a raw GC heap reference read by [`Global::snapshot_gc_ref`],
    /// ignoring the global's mutability. Requires the copying collector, and
    /// a nullable global for 0.
    ///
    /// # Safety
    ///
    /// `raw` must be 0 or a reference to an object of the global's type in
    /// the store's GC heap.
    pub unsafe fn snapshot_set_gc_ref(&self, mut store: impl AsContextMut, raw: u32) -> Result<()> {
        self.snapshot_gc_ref_slot(store.as_context_mut().0, Some(raw))
            .map(drop)
    }
}
