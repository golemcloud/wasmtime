//! Capture and restore of the guest-visible Component Model state of an idle
//! component instance, for runtime images: a fresh instance of the same
//! component takes over the linear memories, globals, and handle tables of
//! an earlier one.
//!
//! Linear memories and globals are guest-owned bytes. Handle tables are
//! not: they live in the runtime, and an `own` handle of a host-defined
//! resource stores an index chosen by the host. This module exports the
//! tables of every (sub)instance slot by slot, including the free list, and
//! imports them into a fresh instance at the same indices. The embedder
//! recreates each host resource and supplies its new representation.

use crate::component::matching::InstanceType;
use crate::component::{Instance, ResourceType};
use crate::prelude::*;
use crate::runtime::vm::component::{HandleTable, SlotImage, TypedResource};
use crate::{AsContextMut, Result, bail};
use wasmtime_environ::component::{
    RuntimeComponentInstanceIndex, TypeResourceTable, TypeResourceTableIndex,
};

/// The handle tables of all (sub)instances of a component instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandleTablesImage {
    /// One entry per runtime (sub)component instance, in index order.
    pub instances: Vec<InstanceHandlesImage>,
}

/// The handle table and persistent async flags of one (sub)instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstanceHandlesImage {
    /// The guest-controlled `backpressure` counter, which persists between
    /// calls.
    pub backpressure: u16,
    /// Head of the free list: the slot the next allocation takes.
    pub next_free: u32,
    /// Slot `i` holds guest handle index `i + 1`.
    pub slots: Vec<HandleSlot>,
}

/// One slot of a handle table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandleSlot {
    /// A free slot and the next entry of the free list.
    Free {
        /// Next free slot.
        next: u32,
    },
    /// An `own` handle. Borrows never outlive a call, so an idle instance
    /// holds none.
    Own {
        /// The component's resource table type, which identifies the
        /// resource type within the component.
        table: u32,
        /// The representation: for a host-defined type the host's index
        /// (for example in a `ResourceTable`), else a guest value.
        rep: u32,
    },
}

/// An `own` handle of an image, with its resource type resolved against an
/// instance.
#[derive(Clone, Copy, Debug)]
pub struct HandleInfo {
    /// Runtime (sub)component instance index.
    pub instance: u32,
    /// Guest-visible handle index.
    pub index: u32,
    /// See [`HandleSlot::Own::table`].
    pub table: u32,
    /// See [`HandleSlot::Own::rep`].
    pub rep: u32,
    /// The resource type in the instance this was resolved against.
    pub ty: ResourceType,
}

impl Instance {
    /// Lists each part of this instance's Component Model state, and of the
    /// store-wide task state, that is not at rest. An instance can be imaged
    /// or restored only when this is empty.
    pub fn runtime_image_violations(&self, mut store: impl AsContextMut) -> Vec<String> {
        let store = store.as_context_mut().0;
        let id = self.id();
        id.assert_belongs_to(store.id());
        let (mut instance, _, mut out) = store.store_data_mut().runtime_image_parts(id.instance());
        let count = instance.as_mut().instance_states().0.len();
        for i in 0..count {
            let i = RuntimeComponentInstanceIndex::from_u32(u32::try_from(i).unwrap());
            // SAFETY: the flags pointer is valid for the instance's lifetime.
            if !unsafe { instance.as_ref().instance_flags(i).may_leave() } {
                out.push(format!("instance {}: may_leave is clear", i.as_u32()));
            }
            let state = instance.as_mut().instance_state(i);
            if let Err(e) = state.handle_table().export() {
                out.push(format!("instance {}: {e}", i.as_u32()));
            }
            #[cfg(feature = "component-model-async")]
            {
                let mut v = Vec::new();
                state.concurrent_state().idle_violations(&mut v);
                if !state.thread_handle_table().is_empty() {
                    v.push("thread handle table is not empty".into());
                }
                out.extend(
                    v.into_iter()
                        .map(|v| format!("instance {}: {v}", i.as_u32())),
                );
            }
        }
        out
    }

    /// The number of handle table slots, free or taken, of all
    /// (sub)instances. [`Instance::capture_handle_tables`] exports one slot
    /// for each, so an embedder can bound what a capture allocates before it
    /// captures.
    pub fn handle_table_slots(&self, mut store: impl AsContextMut) -> usize {
        let store = store.as_context_mut().0;
        let id = self.id();
        id.assert_belongs_to(store.id());
        let (mut instance, _, _) = store.store_data_mut().runtime_image_parts(id.instance());
        instance
            .as_mut()
            .instance_states()
            .0
            .iter_mut()
            .map(|(_, state)| state.handle_table().slot_count())
            .sum()
    }

    /// Exports the handle tables of this instance, which must be idle (see
    /// [`Instance::runtime_image_violations`]).
    ///
    /// Fails on any handle that a fresh instance cannot take over: borrows,
    /// lent handles, and all async handles (streams, futures, subtasks,
    /// waitable sets, error contexts).
    pub fn capture_handle_tables(&self, mut store: impl AsContextMut) -> Result<HandleTablesImage> {
        let mut store = store.as_context_mut();
        let violations = self.runtime_image_violations(&mut store);
        if !violations.is_empty() {
            bail!("instance is not idle: {}", violations.join("; "));
        }
        let store = store.0;
        let (mut instance, _, _) = store
            .store_data_mut()
            .runtime_image_parts(self.id().instance());
        let mut instances = Vec::new();
        for (i, state) in instance.as_mut().instance_states().0.iter_mut() {
            let (next_free, slots) = state
                .handle_table()
                .export()
                .with_context(|| format!("instance {}", i.as_u32()))?;
            #[cfg(feature = "component-model-async")]
            let backpressure = state.concurrent_state().backpressure();
            #[cfg(not(feature = "component-model-async"))]
            let backpressure = 0;
            instances.push(InstanceHandlesImage {
                backpressure,
                next_free,
                slots: handle_slots(&slots),
            });
        }
        Ok(HandleTablesImage { instances })
    }

    /// Resolves the resource type of each `own` handle in `image` against
    /// this instance.
    pub fn handle_infos(
        &self,
        mut store: impl AsContextMut,
        image: &HandleTablesImage,
    ) -> Result<Vec<HandleInfo>> {
        let store = store.as_context_mut().0;
        let instance = self.id().get(store);
        let num_tables = instance.component().types().resource_tables_len();
        let ty = InstanceType::new(instance);
        let mut out = Vec::new();
        for (i, table) in image.instances.iter().enumerate() {
            let i = u32::try_from(i)?;
            for (slot, s) in table.slots.iter().enumerate() {
                let slot = u32::try_from(slot)?;
                if let HandleSlot::Own { table, rep } = *s {
                    let index = TypeResourceTableIndex::from_u32(table);
                    let owner = if (table as usize) < num_tables {
                        Some(&instance.component().types()[index])
                    } else {
                        None
                    };
                    if !matches!(
                        owner,
                        Some(TypeResourceTable::Concrete { instance, .. })
                            if *instance == RuntimeComponentInstanceIndex::from_u32(i)
                    ) {
                        bail!(
                            "instance {i} handle {}: resource table {table} does not belong to it",
                            slot + 1
                        );
                    }
                    out.push(HandleInfo {
                        instance: i,
                        index: slot + 1,
                        table,
                        rep,
                        ty: ty.resource_type(index),
                    });
                }
            }
        }
        Ok(out)
    }

    /// Imports `image` into this instance, which must be idle, at the same
    /// handle indices, and returns the `own` handles of host-defined
    /// resources that the instance held before. The embedder deletes those
    /// resources: the restored memory no longer refers to them. Handles of
    /// guest-defined resources the instance held are dropped without running
    /// destructors, because their state lived in the replaced memory.
    ///
    /// `host_rep` is called once per `own` handle of a host-defined resource
    /// type in `image` and returns the representation of the recreated
    /// resource. Guest representations are copied, because they refer to
    /// restored guest memory. Everything is checked before `host_rep` runs,
    /// and nothing is imported when `host_rep` fails.
    pub fn restore_handle_tables(
        &self,
        mut store: impl AsContextMut,
        image: &HandleTablesImage,
        mut host_rep: impl FnMut(&HandleInfo) -> Result<u32>,
    ) -> Result<Vec<HandleInfo>> {
        let mut store = store.as_context_mut();
        let violations = self.runtime_image_violations(&mut store);
        if !violations.is_empty() {
            bail!("target instance is not idle: {}", violations.join("; "));
        }
        let current = self.capture_handle_tables(&mut store)?;
        if current.instances.len() != image.instances.len() {
            bail!(
                "image has {} instance(s), target has {}",
                image.instances.len(),
                current.instances.len()
            );
        }
        let mut new_owns = 0;
        for (i, table) in image.instances.iter().enumerate() {
            new_owns += HandleTable::check_import(table.next_free, &slot_images(table))
                .with_context(|| format!("instance {i}"))?;
        }
        let dropped = self.handle_infos(&mut store, &current)?;
        let infos = self.handle_infos(&mut store, image)?;
        {
            let (_, counter, _) = store
                .0
                .store_data_mut()
                .runtime_image_parts(self.id().instance());
            counter.check_replace_live(dropped.len(), new_owns)?;
        }
        let mut reps = Vec::with_capacity(infos.len());
        for info in &infos {
            reps.push(if info.ty.is_host_defined() {
                host_rep(info)?
            } else {
                info.rep
            });
        }
        let mut reps = reps.into_iter();
        let mut prepared = Vec::with_capacity(image.instances.len());
        for table in &image.instances {
            prepared.push(HandleTable::prepare_import(
                table.next_free,
                &slot_images(table),
                |ty, _| TypedResource::Component {
                    ty: TypeResourceTableIndex::from_u32(ty),
                    rep: reps.next().unwrap(),
                },
            )?);
        }
        let store = store.0;
        let (mut instance, counter, _) = store
            .store_data_mut()
            .runtime_image_parts(self.id().instance());
        counter.replace_live(dropped.len(), new_owns);
        let states = instance.as_mut().instance_states().0;
        for (((_, state), table), prepared) in states.iter_mut().zip(&image.instances).zip(prepared)
        {
            state.handle_table().install(prepared);
            #[cfg(feature = "component-model-async")]
            state
                .concurrent_state()
                .set_backpressure(table.backpressure);
            #[cfg(not(feature = "component-model-async"))]
            let _ = table;
        }
        Ok(dropped
            .into_iter()
            .filter(|info| info.ty.is_host_defined())
            .collect())
    }
}

pub(crate) fn handle_slots(slots: &[SlotImage]) -> Vec<HandleSlot> {
    slots
        .iter()
        .map(|s| match *s {
            SlotImage::Free { next } => HandleSlot::Free { next },
            SlotImage::Own { ty, rep } => HandleSlot::Own { table: ty, rep },
        })
        .collect()
}

fn slot_images(table: &InstanceHandlesImage) -> Vec<SlotImage> {
    table
        .slots
        .iter()
        .map(|s| match *s {
            HandleSlot::Free { next } => SlotImage::Free { next },
            HandleSlot::Own { table, rep } => SlotImage::Own { ty: table, rep },
        })
        .collect()
}
