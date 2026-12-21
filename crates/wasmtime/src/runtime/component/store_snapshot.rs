//! Runtime snapshot accessors.

use super::*;

impl StoreData {
    /// Splits out what a runtime image of component instance `id` reads and
    /// writes: the instance, the store-wide handle counter, and the task
    /// state. The returned list starts with each store-wide part that is not
    /// at rest.
    pub(crate) fn runtime_image_parts(
        &mut self,
        id: ComponentInstanceId,
    ) -> (Pin<&mut ComponentInstance>, &mut HandleCounter, Vec<String>) {
        let data = &mut self.components;
        let mut violations = Vec::new();
        if data.trapped {
            violations.push("the store is poisoned by an earlier trap".into());
        }
        match &mut data.task_state {
            ComponentTaskState::NotConcurrent(state) => {
                if !state.scopes.is_empty() {
                    violations.push(format!("{} call scope(s) active", state.scopes.len()));
                }
            }
            #[cfg(feature = "component-model-async")]
            ComponentTaskState::Concurrent(state) => state.idle_violations(&mut violations),
        }
        if !data.component_host_table.is_empty() {
            violations.push("the host holds component resources (ResourceAny)".into());
        }
        (
            data.instances[id].as_mut().unwrap().get_mut(),
            &mut data.handle_counter,
            violations,
        )
    }
}
