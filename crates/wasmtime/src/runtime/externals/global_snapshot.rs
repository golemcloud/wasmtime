//! Runtime snapshot accessors.

use super::*;

impl Global {
    /// Reads, and with `set` writes, the raw GC heap reference of a global of
    /// the `any` or `extern` hierarchy, for runtime snapshots. A write
    /// requires the copying collector, whose heap needs no write barrier, and
    /// a nullable global for null.
    #[cfg(all(feature = "snapshot", feature = "gc-copying"))]
    pub(crate) fn snapshot_gc_ref_slot(
        &self,
        store: &mut StoreOpaque,
        set: Option<u32>,
    ) -> Result<u32> {
        let ref_ty = match self._ty(store).content() {
            ValType::Ref(r) => r.clone(),
            _ => bail!("the global does not hold a reference"),
        };
        ensure!(
            matches!(
                ref_ty.heap_type().top(),
                crate::HeapTopType::Any | crate::HeapTopType::Extern
            ),
            "the global does not hold a GC heap reference"
        );
        if let Some(raw) = set {
            ensure!(
                raw != 0 || ref_ty.is_nullable(),
                "cannot write null to a non-nullable global"
            );
            match store.optional_gc_store_mut() {
                Some(gc) => {
                    crate::runtime::vm::snapshot_heap_state(&*gc.gc_heap)?;
                }
                None => ensure!(raw == 0, "the store has no GC heap"),
            }
        }
        // SAFETY: the definition belongs to this store and holds a GC reference.
        unsafe {
            let def = self.definition(store).as_mut();
            if let Some(raw) = set {
                *def.as_u32_mut() = raw;
            }
            Ok(*def.as_u32())
        }
    }
}
