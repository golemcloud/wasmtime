//! Copy-on-write images of runtime snapshots.

use super::*;

impl MemoryImage {
    /// Creates an image of a whole linear memory, starting at offset 0, from
    /// the bytes of a runtime snapshot. The length must be a multiple of the
    /// host page size.
    pub fn from_snapshot(data: Vec<u8>) -> Result<MemoryImage> {
        let len = HostAlignedByteCount::new(data.len())
            .map_err(|_| format_err!("snapshot memory image is not page-aligned"))?;
        let source = MemoryImageSource::from_data(&data)?
            .ok_or_else(|| format_err!("copy-on-write memory images are not supported here"))?;
        return Ok(MemoryImage {
            source,
            len,
            source_offset: 0,
            linear_memory_offset: HostAlignedByteCount::ZERO,
            module_source: try_new::<Arc<_>>(SnapshotBytes(data))?,
            module_source_offset: 0,
        });

        // The pooling allocator resets pages it keeps resident from these
        // bytes, as it does from a module's data.
        struct SnapshotBytes(Vec<u8>);

        impl ModuleMemoryImageSource for SnapshotBytes {
            fn wasm_data(&self) -> &[u8] {
                &self.0
            }
            fn mmap(&self) -> Option<&crate::runtime::vm::MmapVec> {
                None
            }
        }
    }

    /// Creates an image of a whole linear memory, starting at offset 0, that
    /// maps `file` instead of copying it. The file's length must be a
    /// multiple of the host page size.
    ///
    /// # Safety
    ///
    /// See [`crate::snapshot::MemoryImage::from_file`].
    #[cfg(unix)]
    pub unsafe fn from_snapshot_file(file: std::fs::File) -> Result<MemoryImage> {
        let mmap = crate::runtime::vm::MmapVec::from_file(file)?;
        let len = HostAlignedByteCount::new(mmap.len())
            .map_err(|_| format_err!("snapshot memory image is not page-aligned"))?;
        let source = mmap
            .original_file()
            .and_then(MemoryImageSource::from_file)
            .ok_or_else(|| format_err!("copy-on-write memory images are not supported here"))?;
        return Ok(MemoryImage {
            source,
            len,
            source_offset: 0,
            linear_memory_offset: HostAlignedByteCount::ZERO,
            module_source: try_new::<Arc<_>>(SnapshotFile(mmap))?,
            module_source_offset: 0,
        });

        // The pooling allocator resets pages it keeps resident from the
        // read-only mapping of the file.
        struct SnapshotFile(crate::runtime::vm::MmapVec);

        impl ModuleMemoryImageSource for SnapshotFile {
            fn wasm_data(&self) -> &[u8] {
                &self.0
            }
            fn mmap(&self) -> Option<&crate::runtime::vm::MmapVec> {
                Some(&self.0)
            }
        }
    }

    /// The length of this image in bytes.
    pub fn byte_len(&self) -> usize {
        self.len.byte_count()
    }
}

impl MemoryImageSlot {
    /// Replaces the contents of this slot with a copy-on-write mapping of a
    /// snapshot `image` that starts at offset 0 and covers all accessible
    /// memory. The slot then tracks `image` as its image, so a later reset or
    /// reuse restores or unmaps it like a module's image.
    /// An empty image leaves an empty slot unchanged.
    pub(crate) fn map_snapshot_image(&mut self, image: &Arc<MemoryImage>) -> Result<()> {
        assert!(image.linear_memory_offset.is_zero());
        ensure!(
            image.len == self.accessible,
            "snapshot image covers {} bytes but {} bytes are accessible",
            image.len.byte_count(),
            self.accessible.byte_count()
        );
        if image.len.is_zero() {
            return Ok(());
        }
        // The fixed mapping below drops the slot's protection key, and
        // reapplying it can fail after the old contents are gone.
        ensure!(
            self.pkey.is_none(),
            "snapshot images cannot be mapped into slots with memory protection keys"
        );
        unsafe {
            image.map_at(&self.base)?;
        }
        self.image = Some(image.clone());
        self.dirty = true;
        Ok(())
    }
}

impl MemoryImage {
    /// The offset in the linear memory where this image starts, and its
    /// bytes.
    pub(crate) fn snapshot_data(&self) -> (usize, &[u8]) {
        let bytes = self.module_source.wasm_data();
        (
            self.linear_memory_offset.byte_count(),
            &bytes[self.module_source_offset..][..self.len.byte_count()],
        )
    }
}
