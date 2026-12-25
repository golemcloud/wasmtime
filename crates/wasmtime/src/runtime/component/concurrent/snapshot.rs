//! Idle checks and persistent flags of the concurrent state, for runtime
//! snapshots.
//!
//! The checks name every field, so a new field does not compile until a
//! check, a capture or a reason to ignore it is added here.

pub(crate) use super::futures_and_streams::suspended;
use super::*;

impl ConcurrentInstanceState {
    /// Appends to `out` each part of this state that is not at rest.
    /// `backpressure` is guest state that persists between calls, so it is
    /// captured instead of required to be zero.
    pub fn idle_violations(&self, out: &mut Vec<String>) {
        let ConcurrentInstanceState {
            backpressure: _,
            do_not_enter,
            do_not_suspend,
            pending,
        } = self;
        if *do_not_enter {
            out.push("do_not_enter is set (a sync call is running)".into());
        }
        if *do_not_suspend {
            out.push("do_not_suspend is set".into());
        }
        if !pending.is_empty() {
            out.push(format!("{} pending call(s)", pending.len()));
        }
    }

    pub fn backpressure(&self) -> u16 {
        self.backpressure
    }

    pub fn set_backpressure(&mut self, value: u16) {
        self.backpressure = value;
    }
}

impl ConcurrentState {
    /// Appends to `out` each part of the store-wide task state that is not at
    /// rest: anything that would refer to a task, thread, or waitable of an
    /// instance whose memory is about to be imaged.
    pub(crate) fn idle_violations(&mut self, out: &mut Vec<String>) {
        self.running_violations(out);
        if self.interesting_tasks != 0 {
            out.push(format!("{} task(s) still running", self.interesting_tasks));
        }
        if let Some(futures) = self.futures.get_mut()
            && !futures.is_empty()
        {
            out.push(format!("{} host task future(s) pending", futures.len()));
        }
        if !self.table.get_mut().is_empty() {
            out.push(format!(
                "{} live task/waitable table entr(ies)",
                self.table.get_mut().iter_mut().count()
            ));
        }
    }

    /// Appends to `out` each part of the store-wide task state that shows
    /// running or queued work. Tasks that wait in their callbacks, and the
    /// host futures and table entries behind them, are not such work.
    pub(crate) fn running_violations(&mut self, out: &mut Vec<String>) {
        let ConcurrentState {
            suspended,
            unforced_current_thread,
            deferred_host_call,
            deferred_host_call_context,
            futures,
            switch_item,
            next_switch_item,
            high_priority,
            low_priority,
            suspend_reason,
            worker_item,
            global_error_context_ref_counts,
            event_loop_running,
            saved_next_switch_items,

            // The callers check these.
            table: _,
            interesting_tasks: _,

            // A copy of the context of the current thread, and there is none.
            nearest_guest_context: _,

            // The embedder installs these in each store.
            runtime_observer: _,
            observer_frozen: _,
            #[cfg(feature = "task-group-hook")]
                task_group_hook: _,

            // A fiber that has no work.
            worker: _,

            // Wakers of host futures.
            interesting_tasks_empty_waker: _,
            ready_for_concurrent_call_waker: _,

            // Only set while an error poisons the store.
            #[cfg(feature = "task-group-hook")]
                trapping_thread: _,
        } = self;
        suspended.violations(out);
        if !unforced_current_thread.is_none() {
            out.push(format!("current thread is {unforced_current_thread:?}"));
        }
        if deferred_host_call.is_some() || deferred_host_call_context.is_some() {
            out.push("a deferred host call is in progress".into());
        }
        if switch_item.is_some() || next_switch_item.is_some() {
            out.push("a switch item is queued".into());
        }
        if !high_priority.is_empty() || !low_priority.is_empty() {
            out.push(format!(
                "{} queued work item(s)",
                high_priority.len() + low_priority.len()
            ));
        }
        if suspend_reason.is_some() || worker_item.is_some() {
            out.push("a fiber is suspended or resuming".into());
        }
        if !saved_next_switch_items.is_empty() {
            out.push("a sync-to-sync call is in progress".into());
        }
        if !global_error_context_ref_counts.is_empty() {
            out.push(format!(
                "{} live error context(s)",
                global_error_context_ref_counts.len()
            ));
        }
        // The event loop takes the futures out while it polls them.
        if *event_loop_running || futures.get_mut().is_none() {
            out.push("the event loop is running".into());
        }
    }
}
