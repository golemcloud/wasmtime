//! Runtime snapshot accessors.

use super::*;

impl Memory {
    /// Replaces the whole contents of this memory with a copy-on-write
    /// mapping of `image`, the way instantiation maps a module's data. Pages
    /// are read from the image when first touched and copied when first
    /// written. The memory must already have the image's size; grow it first.
    ///
    /// # Panics
    ///
    /// Panics if this memory doesn't belong to `store`.
    #[cfg(all(feature = "snapshot", has_virtual_memory))]
    pub fn snapshot_map_image(
        &self,
        mut store: impl AsContextMut,
        image: &crate::snapshot::MemoryImage,
    ) -> Result<()> {
        let store = store.as_context_mut().0;
        self.instance
            .get_mut(store)
            .get_defined_memory_mut(self.index)
            .map_snapshot_image(&image.0)
    }
}

impl Memory {
    /// The baseline of the copy-on-write mapping that instantiation made of
    /// this memory's module data, or `None` when instantiation made no
    /// mapping, for example with copy-on-write initialization off or for a
    /// memory whose size is not a multiple of the host page size. With
    /// `None`, instantiation wrote the active data segments into the memory.
    ///
    /// The image is not the current contents of the memory. Every page
    /// outside the image is zero in the baseline. A consumer that wants the
    /// contents must overlay every write after the mapping: the writes of
    /// instantiation (data segments that the image does not hold), of the
    /// host, and of the guest. A later [`Memory::snapshot_map_image`] remap
    /// of the memory is not reflected: the result stays the module's image.
    /// The image belongs to the module and keeps its bytes alive after the
    /// store, the module and the engine are dropped.
    ///
    /// # Panics
    ///
    /// Panics if this memory doesn't belong to `store`.
    #[cfg(all(feature = "snapshot", has_virtual_memory))]
    pub fn snapshot_data_image(
        &self,
        store: impl AsContext,
    ) -> Result<Option<crate::snapshot::DataImage>> {
        let store = store.as_context().0;
        Ok(self
            .instance
            .get(store)
            .snapshot_module_memory_image(self.index)?
            .map(crate::snapshot::DataImage))
    }
}
