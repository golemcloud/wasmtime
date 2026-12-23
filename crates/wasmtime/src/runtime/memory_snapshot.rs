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
    /// The data image that instantiation of this memory's module maps
    /// copy-on-write, or `None` when the module maps none. A page that the
    /// guest has not written since instantiation holds the image's bytes,
    /// or zeros outside the image. The image belongs to the module, so every
    /// instance of the module shares it.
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
