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
        let mut violations = data.embedder_violations();
        match &mut data.task_state {
            ComponentTaskState::NotConcurrent(state) => {
                if !state.scopes.is_empty() {
                    violations.push(format!("{} call scope(s) active", state.scopes.len()));
                }
            }
            #[cfg(feature = "component-model-async")]
            ComponentTaskState::Concurrent(state) => state.idle_violations(&mut violations),
        }
        (
            data.instances[id].as_mut().unwrap().get_mut(),
            &mut data.handle_counter,
            violations,
        )
    }
    /// Lists each store-wide part that prevents an image of tasks that wait
    /// in their callbacks.
    #[cfg(feature = "component-model-async")]
    pub(crate) fn suspended_image_violations(&mut self) -> Vec<String> {
        let data = &mut self.components;
        let mut violations = data.embedder_violations();
        // This counts neither sub-instances nor instances whose instantiation
        // has failed. The latter stay in `instances`, but can never run again.
        if data.num_component_instances > 1 {
            violations.push(format!(
                "the store has {} component instances",
                data.num_component_instances
            ));
        }
        match &mut data.task_state {
            ComponentTaskState::NotConcurrent(_) => {
                violations.push("the store has no concurrency support".into())
            }
            ComponentTaskState::Concurrent(state) => state.running_violations(&mut violations),
        }
        violations
    }
}

impl ComponentStoreData {
    fn embedder_violations(&self) -> Vec<String> {
        let mut violations = Vec::new();
        if self.trapped {
            violations.push("the store is poisoned by an earlier trap".into());
        }
        if !self.component_host_table.is_empty() {
            violations.push("the host holds component resources (ResourceAny)".into());
        }
        violations
    }
}
