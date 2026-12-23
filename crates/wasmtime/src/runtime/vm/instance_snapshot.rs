//! Runtime snapshot accessors.

use super::*;

impl Instance {
    /// Returns the address of the `VMFuncRef` that a `ref.func` of each
    /// function produces: the import slot for imported functions and the
    /// `func_refs` slot for escaping defined functions. The addresses do not
    /// require the lazily initialized funcrefs to be initialized.
    #[cfg(feature = "snapshot")]
    pub(crate) fn snapshot_func_ref_addrs(&self) -> impl Iterator<Item = (FuncIndex, usize)> + '_ {
        let module = self.env_module();
        module.functions.iter().filter_map(move |(index, func)| {
            if module.is_imported_function(index) {
                let import: *const VMFunctionImport = self.imported_function(index);
                Some((index, import.addr()))
            } else if func.is_escaping() {
                // SAFETY: `func.func_ref` is a valid index into this
                // instance's `func_refs` array.
                let ptr: NonNull<VMFuncRef> = unsafe {
                    self.vmctx_plus_offset_raw(self.offsets().func_refs().at(func.func_ref))
                };
                Some((index, ptr.as_ptr().addr()))
            } else {
                None
            }
        })
    }
}

impl Instance {
    /// Returns the runtime data segments that `data.drop` emptied, and the
    /// passive element segments that `elem.drop` cleared. Fails when a
    /// passive element segment holds a GC reference, which a heap image
    /// cannot carry.
    #[cfg(feature = "snapshot")]
    pub(crate) fn snapshot_dropped_segments(&self) -> Result<(Vec<u32>, Vec<u32>)> {
        let module = self.env_module();
        let mut data = Vec::new();
        for (index, range) in module.runtime_data.iter() {
            // SAFETY: the offset is the length slot of a runtime data
            // segment of this instance.
            let len = unsafe {
                *self
                    .vmctx_plus_offset_raw::<u32>(self.offsets().runtime_data_lengths().at(index))
                    .as_ref()
            };
            if len == 0 && !range.is_empty() {
                data.push(index.as_u32());
            }
        }
        let mut elements = Vec::new();
        for (index, (_, len)) in module.passive_elements.iter() {
            let segment = &self.passive_elements[index.index()];
            if segment.elements.is_empty() && *len != 0 {
                elements.push(index.as_u32());
            }
            if segment.needs_gc_rooting
                && segment
                    .elements
                    .iter()
                    .any(|v| VMGcRef::from_raw_u32(v.get_anyref()).is_some_and(|r| !r.is_i31()))
            {
                bail!(
                    "passive element segment {} holds GC references",
                    index.as_u32()
                );
            }
        }
        Ok((data, elements))
    }

    /// Drops the segments that [`Instance::snapshot_dropped_segments`]
    /// returned, as `data.drop` and `elem.drop` would.
    #[cfg(feature = "snapshot")]
    pub(crate) fn snapshot_drop_segments(
        mut self: Pin<&mut Self>,
        data: &[u32],
        elements: &[u32],
    ) -> Result<()> {
        let module = self.env_module().clone();
        for &index in data {
            let index = RuntimeDataIndex::from_u32(index);
            ensure!(
                module.runtime_data.get(index).is_some(),
                "no runtime data segment {}",
                index.as_u32()
            );
            let offset = self.offsets().runtime_data_lengths().at(index);
            // SAFETY: the offset is the length slot of a runtime data
            // segment of this instance, and zero is the dropped length.
            unsafe { self.as_mut().vmctx_plus_offset_raw::<u32>(offset).write(0) };
        }
        for &index in elements {
            let index = PassiveElemIndex::from_u32(index);
            ensure!(
                module.passive_elements.get(index).is_some(),
                "no passive element segment {}",
                index.as_u32()
            );
            // The segment holds no GC reference, so no GC store is needed.
            self.as_mut().passive_elem_drop(None, index)?;
        }
        Ok(())
    }
}

impl Instance {
    /// The module's copy-on-write image that instantiation mapped into the
    /// defined memory `index`, or `None` when instantiation mapped none and
    /// initialized the memory by writes.
    #[cfg(all(feature = "snapshot", has_virtual_memory))]
    pub(crate) fn snapshot_module_memory_image(
        &self,
        index: DefinedMemoryIndex,
    ) -> Result<Option<Arc<crate::runtime::vm::MemoryImage>>> {
        if self.memories[index].1.needs_init() {
            return Ok(None);
        }
        Ok(self.runtime_info.memory_image(index)?.cloned())
    }
}
