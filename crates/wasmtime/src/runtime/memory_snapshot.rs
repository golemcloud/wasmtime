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
