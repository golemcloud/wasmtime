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
    /// The baseline of the copy-on-write mapping of this memory's module
    /// data: the module's data image, which holds the bytes that the active
    /// data segments give a zeroed memory and which instantiation maps
    /// copy-on-write. `None` means that the module has no image, for example
    /// with copy-on-write initialization off, and that instantiation wrote
    /// the active data segments into the memory.
    ///
    /// The result depends only on the module, not on the current state of
    /// the memory: a growth that moves the memory (and copies every page), a
    /// start function, or a later [`Memory::snapshot_map_image`] remap does
    /// not change it. It is not the current contents of the memory. Every
    /// page outside the image is zero in the baseline. A consumer that wants
    /// the contents must overlay every write after instantiation: the writes
    /// of instantiation itself, of the host, and of the guest, including the
    /// copy that a moving growth makes. The image belongs to the module and
    /// keeps its bytes alive after the store, the module and the engine are
    /// dropped.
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
