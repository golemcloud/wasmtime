//! Root checks of runtime snapshots of GC heaps.

use super::*;
use crate::prelude::*;
use crate::runtime::vm::TableElementType;

impl StoreOpaque {
    /// Describes each kind of GC root, other than a global, that refers to
    /// an object in the GC heap: Wasm frames, continuations, table elements,
    /// passive element segments, host roots and the pending exception. A heap image keeps
    /// object offsets but rewrites the heap, so it can be taken or restored
    /// only when no such root exists. Globals are saved and restored by the
    /// embedder.
    pub(crate) fn snapshot_gc_root_violations(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        let mut list = GcRootsList::default();
        self.trace_wasm_stack_roots(&mut list);
        Self::push_object_roots(&mut list, "Wasm frame", &mut out);
        // A table value is not in the image, so every non-null value of a
        // GC table counts, `i31ref`s included.
        let table_values: usize = self
            .instances
            .iter_mut()
            .map(|(_, instance)| {
                instance
                    .handle
                    .get_mut()
                    .tables_mut()
                    .values_mut()
                    .filter(|(_, table)| table.element_type() == TableElementType::GcRef)
                    .map(|(_, table)| table.gc_refs_mut().iter().flatten().count())
                    .sum::<usize>()
            })
            .sum();
        if table_values != 0 {
            out.push(format!("{table_values} GC reference(s) in table elements"));
        }
        #[cfg(feature = "stack-switching")]
        {
            self.trace_wasm_continuation_roots(&mut list);
            Self::push_object_roots(&mut list, "continuation", &mut out);
        }
        self.trace_instance_roots(&mut list);
        Self::push_object_roots(&mut list, "passive element segment", &mut out);
        self.trace_user_roots(&mut list);
        Self::push_object_roots(&mut list, "host root", &mut out);
        self.trace_pending_exception_roots(&mut list);
        Self::push_object_roots(&mut list, "pending exception", &mut out);
        out
    }

    fn push_object_roots(list: &mut GcRootsList, kind: &str, out: &mut Vec<String>) {
        // SAFETY: the roots were traced just now and nothing ran since.
        let count = unsafe { list.iter() }
            .filter(|root| root.get().is_ok_and(|r| !r.is_i31()))
            .count();
        if count != 0 {
            out.push(format!("{count} GC reference(s) in {kind}s"));
        }
        list.clear();
    }
}
