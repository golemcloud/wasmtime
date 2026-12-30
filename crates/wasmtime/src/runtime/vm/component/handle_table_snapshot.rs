//! Export and import of handle tables for runtime snapshots.

use super::*;

/// One slot of a [`HandleTable`] as exported by [`HandleTable::export`].
///
/// Only slots that can exist while the owning instance is idle and that
/// carry no store-level state are exportable: free slots and `own` resource
/// handles that are not lent out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotImage {
    /// A free slot and the next entry of the free list.
    Free { next: u32 },
    /// An `own` handle of resource table type `ty` with representation `rep`.
    Own { ty: u32, rep: u32 },
}

impl HandleTable {
    /// The number of slots, free or taken, that [`HandleTable::export`]
    /// exports.
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// Exports every slot, including the free list, so that
    /// [`HandleTable::import`] reproduces the same handle indices and the
    /// same order of future allocations.
    ///
    /// Fails, naming the slot, on any slot that is not representable by
    /// [`SlotImage`]: borrows, lent `own` handles, host-table resources, and
    /// every async handle (streams, futures, subtasks, waitable sets,
    /// error contexts).
    pub fn export(&self) -> Result<(u32, TryVec<SlotImage>)> {
        let mut out = TryVec::new();
        for (i, slot) in self.slots.iter().enumerate() {
            out.push(slot_image(i + 1, slot)?)?;
        }
        Ok((self.next, out))
    }

    /// Checks that `slots` and `next` from [`HandleTable::export`] form a
    /// table, and returns its number of `own` handles.
    ///
    /// The free list must start at `next`, visit every free slot exactly
    /// once, and end at `slots.len()`, where [`HandleTable`] grows.
    pub fn check_import(next: u32, slots: &[SlotImage]) -> Result<usize> {
        // `insert` hands out index `i + 1` only while it is below
        // `MAX_HANDLE`, so a table holds at most `MAX_HANDLE - 1` slots.
        if slots.len() >= MAX_HANDLE as usize {
            bail!("handle table image has too many slots");
        }
        let free = slots
            .iter()
            .filter(|s| matches!(s, SlotImage::Free { .. }))
            .count();
        let mut at = next as usize;
        let mut visited = 0;
        while at != slots.len() {
            match slots.get(at) {
                Some(SlotImage::Free { next }) if visited < free => {
                    visited += 1;
                    at = *next as usize;
                }
                Some(SlotImage::Free { .. }) => {
                    bail!("handle table image: free list has a cycle")
                }
                Some(SlotImage::Own { .. }) => {
                    bail!(
                        "handle table image: free list reaches occupied slot {}",
                        at + 1
                    )
                }
                None => bail!("handle table image: free list leaves the table"),
            }
        }
        if visited != free {
            bail!(
                "handle table image: {} free slot(s) are not on the free list",
                free - visited
            );
        }
        Ok(slots.len() - free)
    }

    /// Builds the table of `slots` that [`HandleTable::check_import`]
    /// accepted. `map` turns each exported `(ty, rep)` into the resource to
    /// store at the same index.
    pub fn prepare_import(
        next: u32,
        slots: &[SlotImage],
        mut map: impl FnMut(u32, u32) -> TypedResource,
    ) -> Result<PreparedHandleTable> {
        let mut new = TryVec::new();
        for slot in slots {
            new.push(match *slot {
                SlotImage::Free { next } => Slot::Free { next },
                SlotImage::Own { ty, rep } => Slot::ResourceOwn {
                    resource: map(ty, rep),
                    lend_count: 0,
                },
            })?;
        }
        Ok(PreparedHandleTable { slots: new, next })
    }

    /// Replaces the contents of this table with `prepared`. The caller has
    /// exported this table (so it holds only free slots and `own` handles
    /// that are not lent) and has moved the handle counter with
    /// [`HandleCounter::replace_live`].
    pub fn install(&mut self, prepared: PreparedHandleTable) {
        self.slots = prepared.slots;
        self.next = prepared.next;
    }
}

/// A handle table built by [`HandleTable::prepare_import`].
pub struct PreparedHandleTable {
    slots: TryVec<Slot>,
    next: u32,
}

impl HandleCounter {
    /// Replaces `old` live `own` handles with `new` ones, failing when that
    /// would exceed the limit.
    pub fn check_replace_live(&self, old: usize, new: usize) -> Result<()> {
        if self.live - old + new > self.limit {
            bail!("cannot import handle tables: store handle limit exceeded");
        }
        Ok(())
    }

    /// Applies a change that [`HandleCounter::check_replace_live`] accepted.
    pub fn replace_live(&mut self, old: usize, new: usize) {
        self.live = self.live - old + new;
    }
}

/// Exports `slot`, which guest handle `index` names.
fn slot_image(index: usize, slot: &Slot) -> Result<SlotImage> {
    Ok(match slot {
        Slot::Free { next } => SlotImage::Free { next: *next },
        Slot::ResourceOwn {
            resource: TypedResource::Component { ty, rep },
            lend_count: 0,
        } => SlotImage::Own {
            ty: ty.as_u32(),
            rep: *rep,
        },
        Slot::ResourceOwn { lend_count, .. } if *lend_count != 0 => {
            bail!("handle {index}: own handle is lent out {lend_count} time(s)")
        }
        other => bail!("handle {index}: cannot export {}", slot_kind(other)),
    })
}

fn slot_kind(slot: &Slot) -> &'static str {
    match slot {
        Slot::Free { .. } => "free slot",
        Slot::ResourceOwn {
            resource: TypedResource::Host(_),
            ..
        } => "own handle in the host table",
        Slot::ResourceOwn { .. } => "own handle",
        Slot::ResourceBorrow { .. } => "borrow handle",
        Slot::HostTask { .. } => "host subtask",
        Slot::GuestTask { .. } => "guest subtask",
        #[cfg(feature = "component-model-async")]
        Slot::GuestThread { .. } => "guest thread",
        Slot::Stream { .. } => "stream end",
        Slot::Future { .. } => "future end",
        Slot::WaitableSet { .. } => "waitable set",
        Slot::ErrorContext { .. } => "error context",
    }
}

/// An async handle that [`HandleTable::export_suspended`] takes out of the
/// table image, with its store-level representation.
#[cfg(feature = "component-model-async")]
#[derive(Debug)]
pub enum AsyncSlot {
    HostTask {
        rep: u32,
    },
    WaitableSet {
        rep: u32,
    },
    Stream {
        ty: TypeStreamTableIndex,
        rep: u32,
        state: TransmitLocalState,
    },
    Future {
        ty: TypeFutureTableIndex,
        rep: u32,
        state: TransmitLocalState,
    },
}

#[cfg(feature = "component-model-async")]
fn local_state(state: &TransmitLocalState) -> TransmitLocalState {
    match *state {
        TransmitLocalState::Write { done } => TransmitLocalState::Write { done },
        TransmitLocalState::Read { done } => TransmitLocalState::Read { done },
        TransmitLocalState::Busy => TransmitLocalState::Busy,
    }
}

/// The representation in a slot that is reserved for a host task or a thread
/// that does not exist yet. No store entry has it, so a guest that uses the
/// handle early gets an error.
#[cfg(feature = "component-model-async")]
pub const RESERVED_REP: u32 = u32::MAX;

/// A table that [`HandleTable::export_suspended`] exported.
#[cfg(feature = "component-model-async")]
pub struct SuspendedTable {
    /// The head of the free list.
    pub next: u32,
    pub slots: TryVec<SlotImage>,
    /// The async handles, whose slots are exported as free.
    pub handles: TryVec<(u32, AsyncSlot)>,
    /// The `own` handles that are lent out, with the number of lends. Their
    /// slots do not show it, so the caller has to account for each lend.
    pub lent: TryVec<(u32, u32)>,
}

#[cfg(feature = "component-model-async")]
impl HandleTable {
    /// Like [`HandleTable::export`] for a table that also holds host
    /// subtasks, waitable sets, stream and future ends, and lent `own` handles.
    /// It returns the async ones by guest handle, and exports their slots as
    /// free slots at the start of the free list. [`HandleTable::insert_async`]
    /// puts them back, after which the free list has its original order.
    pub fn export_suspended(&self) -> Result<SuspendedTable> {
        let mut next = self.next;
        let mut slots = TryVec::new();
        let mut handles = TryVec::new();
        let mut lent = TryVec::new();
        for (i, slot) in self.slots.iter().enumerate() {
            let handle = match slot {
                Slot::HostTask { rep } => AsyncSlot::HostTask { rep: *rep },
                Slot::WaitableSet { rep } => AsyncSlot::WaitableSet { rep: *rep },
                Slot::Stream { ty, rep, state } => AsyncSlot::Stream {
                    ty: *ty,
                    rep: *rep,
                    state: local_state(state),
                },
                Slot::Future { ty, rep, state } => AsyncSlot::Future {
                    ty: *ty,
                    rep: *rep,
                    state: local_state(state),
                },
                Slot::ResourceOwn {
                    resource: TypedResource::Component { ty, rep },
                    lend_count,
                } if *lend_count != 0 => {
                    lent.push((u32::try_from(i + 1)?, *lend_count))?;
                    slots.push(SlotImage::Own {
                        ty: ty.as_u32(),
                        rep: *rep,
                    })?;
                    continue;
                }
                other => {
                    slots.push(slot_image(i + 1, other)?)?;
                    continue;
                }
            };
            let index = u32::try_from(i)?;
            handles.push((index + 1, handle))?;
            slots.push(SlotImage::Free {
                next: mem::replace(&mut next, index),
            })?;
        }
        Ok(SuspendedTable {
            next,
            slots,
            handles,
            lent,
        })
    }

    /// Returns the resource table type of `handle`, or `None` if it does not
    /// name an `own` handle.
    pub fn own_type(&self, handle: u32) -> Option<u32> {
        let index = self.handle_index_to_table_index(handle)?;
        match self.slots.get(index)? {
            Slot::ResourceOwn {
                resource: TypedResource::Component { ty, .. },
                ..
            } => Some(ty.as_u32()),
            _ => None,
        }
    }

    /// Whether `handle` names a free slot of this table.
    pub fn is_free(&self, handle: u32) -> bool {
        self.handle_index_to_table_index(handle)
            .and_then(|i| self.slots.get(i))
            .is_some_and(|slot| matches!(slot, Slot::Free { .. }))
    }

    /// Puts an async handle into the free slot that `handle` names, and keeps
    /// the order of the other free slots.
    pub fn insert_async(
        &mut self,
        counter: &mut HandleCounter,
        handle: u32,
        slot: AsyncSlot,
    ) -> Result<()> {
        self.insert_at(
            counter,
            handle,
            match slot {
                AsyncSlot::HostTask { rep } => Slot::HostTask { rep },
                AsyncSlot::WaitableSet { rep } => Slot::WaitableSet { rep },
                AsyncSlot::Stream { ty, rep, state } => Slot::Stream { ty, rep, state },
                AsyncSlot::Future { ty, rep, state } => Slot::Future { ty, rep, state },
            },
        )
    }

    /// Frees the slot that `handle` reserves for a host task, so that the next
    /// insertion takes it.
    pub fn release_reserved_task(
        &mut self,
        counter: &mut HandleCounter,
        handle: u32,
    ) -> Result<()> {
        match self.get_mut(handle)? {
            Slot::HostTask { rep: RESERVED_REP } => self.remove(counter, handle),
            _ => bail!("handle {handle} is not reserved for a host task"),
        }
    }

    fn insert_at(&mut self, counter: &mut HandleCounter, handle: u32, slot: Slot) -> Result<()> {
        if !self.is_free(handle) {
            bail!("handle {handle} is not free");
        }
        let index = handle - 1;
        if self.next != index {
            // Move the slot to the head of the free list, where `insert`
            // takes it.
            let mut at = self.next;
            let after = loop {
                match self.slots.get(at as usize) {
                    Some(Slot::Free { next }) if *next == index => break at,
                    Some(Slot::Free { next }) => at = *next,
                    _ => bail!("handle {handle} is not on the free list"),
                }
            };
            let head = mem::replace(&mut self.next, index);
            let rest = mem::replace(&mut self.slots[index as usize], Slot::Free { next: head });
            self.slots[after as usize] = rest;
        }
        self.insert(counter, slot)?;
        Ok(())
    }
}

#[cfg(feature = "component-model-async")]
impl ThreadHandleTable {
    /// Reserves `index` for a guest thread that does not exist yet.
    /// [`ThreadHandleTable::guest_thread_remove`] frees it again, so that the
    /// next insertion takes it. The table grows up to `index`.
    pub fn reserve(&mut self, counter: &mut HandleCounter, index: u32) -> Result<()> {
        let table = &mut self.0;
        // The free list ends at the length of the table, so a slot appended
        // with the new length as its link extends the list.
        while table.slots.len() < index as usize {
            let next = u32::try_from(table.slots.len() + 1)?;
            table.slots.push(Slot::Free { next })?;
        }
        table.insert_at(counter, index, Slot::GuestThread { rep: RESERVED_REP })
    }
}
