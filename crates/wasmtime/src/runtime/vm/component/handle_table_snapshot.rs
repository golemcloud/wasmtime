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
            let index = i + 1;
            out.push(match slot {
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
            })?;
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
