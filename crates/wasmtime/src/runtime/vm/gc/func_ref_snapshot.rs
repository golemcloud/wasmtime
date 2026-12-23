//! Runtime snapshot accessors.

use super::*;

impl FuncRefTable {
    /// Returns every entry's `VMFuncRef` address (0 for null), indexed by ID.
    pub fn snapshot_entries(&self) -> alloc::vec::Vec<usize> {
        let mut out = alloc::vec::Vec::new();
        for (id, f) in self.slab.iter() {
            let i = id.into_raw() as usize;
            if out.len() <= i {
                out.resize(i + 1, 0);
            }
            out[i] = f.map_or(0, |p| p.as_ptr() as usize);
        }
        out
    }

    /// Replaces the table with `entries`, so that each entry gets its index as ID.
    ///
    /// # Safety
    ///
    /// Every entry must point to a valid `VMFuncRef` owned by this store.
    pub unsafe fn snapshot_replace(&mut self, entries: &[Option<SendSyncPtr<VMFuncRef>>]) {
        *self = FuncRefTable::default();
        for (i, &ptr) in entries.iter().enumerate() {
            let id = FuncRefTableId(self.slab.alloc(ptr).panic_on_oom());
            debug_assert_eq!(id.0.into_raw() as usize, i);
            self.interned.entry(ptr).or_insert(id);
        }
    }
}
