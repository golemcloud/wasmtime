//! Copy-on-write restore of runtime snapshot images into memories.

use super::*;

impl Memory {
    /// Replaces the whole contents of this memory with a copy-on-write
    /// mapping of `image`.
    pub fn map_snapshot_image(&mut self, image: &Arc<MemoryImage>) -> Result<()> {
        match self {
            Memory::Local(mem) => mem.map_snapshot_image(image),
            Memory::Shared(_) => bail!("shared memories are not snapshotted"),
        }
    }
}

impl LocalMemory {
    /// Replaces the whole contents of this memory with a copy-on-write
    /// mapping of `image`. The memory must already have the image's size.
    pub fn map_snapshot_image(&mut self, image: &Arc<MemoryImage>) -> Result<()> {
        ensure!(
            self.alloc.byte_size() == image.byte_len(),
            "memory has {} bytes but the snapshot image has {}",
            self.alloc.byte_size(),
            image.byte_len()
        );
        if self.memory_image.is_none() {
            let MemoryBase::Mmap(base) = self.alloc.base() else {
                bail!("copy-on-write images need an mmap-based memory");
            };
            let accessible = HostAlignedByteCount::new(self.alloc.byte_size())
                .map_err(|_| format_err!("memory size is not page-aligned"))?;
            self.memory_image = Some(MemoryImageSlot::create(
                base,
                accessible,
                self.alloc.byte_capacity(),
                None,
            ));
        }
        self.memory_image
            .as_mut()
            .unwrap()
            .map_snapshot_image(image)
    }
}
