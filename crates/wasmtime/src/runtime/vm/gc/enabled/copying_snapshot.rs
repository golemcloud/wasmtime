//! Raw images of the copying collector's heap, for runtime snapshots.
//!
//! Only this collector can be imaged: its live objects form one contiguous
//! range of the active semi-space, so an image is that byte range plus the
//! allocator state.

use super::*;

/// Returns the allocator state of `heap` that an image restores: active
/// start and end, idle start and end, bump pointer. Fails when `heap` is not
/// the copying collector's or holds externrefs, which refer to host data.
pub fn snapshot_heap_state(heap: &dyn GcHeap) -> Result<[u32; 5]> {
    let heap = copying(heap.as_any())?;
    ensure!(
        heap.active_extern_ref_set_head.is_none() && heap.idle_extern_ref_set_head.is_none(),
        "the GC heap holds externrefs"
    );
    Ok([
        heap.active_space_start,
        heap.active_space_end(),
        heap.idle_space_start,
        heap.idle_space_end,
        heap.bump_ptr(),
    ])
}

/// Sets the allocator state of `heap`, which [`snapshot_heap_state`]
/// accepted, to `state`, as a completed collection leaves it.
#[cfg(feature = "async")]
pub fn snapshot_set_heap_state(heap: &mut dyn GcHeap, state: [u32; 5]) -> Result<()> {
    let heap = copying_mut(heap.as_any_mut())?;
    let [active_start, active_end, idle_start, idle_end, bump] = state;
    ensure!(
        active_start <= bump
            && bump <= active_end
            && idle_start <= idle_end
            && active_end.max(idle_end) <= heap.capacity(),
        "GC heap image state is malformed"
    );
    heap.active_space_start = active_start;
    heap.set_active_space_end(active_end);
    heap.idle_space_start = idle_start;
    heap.idle_space_end = idle_end;
    heap.set_bump_ptr(bump);
    heap.worklist_ptr = bump;
    Ok(())
}

/// Walks the objects of the active semi-space once and returns their
/// distinct engine type indices. When `map` is given, rewrites each type
/// index through it. Fails on an exception object, which refers to
/// store-specific tags, and on a type index `map` lacks.
pub fn snapshot_heap_types(
    heap: &mut dyn GcHeap,
    map: Option<&dyn Fn(u32) -> Option<u32>>,
) -> Result<Vec<u32>> {
    let heap = copying_mut(heap.as_any_mut())?;
    let mut at = heap.active_space_start;
    if heap.active_space_end() - heap.active_space_start >= ALIGN {
        at += ALIGN;
    }
    let mut seen = alloc::collections::BTreeSet::new();
    while at < heap.bump_ptr() {
        let gc_ref = VMGcRef::from_heap_index(NonZeroU32::new(at).unwrap()).unwrap();
        let object = heap.index_mut(copying_ref(&gc_ref))?;
        ensure!(
            !matches!(object.header.kind(), Some(k) if k.matches(VMGcKind::ExnRef)),
            "the GC heap holds exception objects"
        );
        if let Some(ty) = object.header.ty() {
            seen.insert(ty.bits());
            if let Some(map) = map {
                let Some(new) = map(ty.bits()) else {
                    bail!("no mapping for GC type index {}", ty.bits())
                };
                object.header.snapshot_set_ty(VMSharedTypeIndex::new(new));
            }
        }
        ensure!(object.object_size > 0, "the GC heap is corrupt");
        at += object.object_size;
    }
    Ok(seen.into_iter().collect())
}

fn copying(heap: &dyn Any) -> Result<&CopyingHeap> {
    heap.downcast_ref()
        .ok_or_else(|| format_err!("only the copying collector's GC heap can be imaged"))
}

fn copying_mut(heap: &mut dyn Any) -> Result<&mut CopyingHeap> {
    heap.downcast_mut()
        .ok_or_else(|| format_err!("only the copying collector's GC heap can be imaged"))
}
