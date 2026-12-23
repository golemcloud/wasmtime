//! Idle checks and persistent flags of the concurrent state, for runtime
//! snapshots.

use super::*;

impl ConcurrentInstanceState {
    /// Appends to `out` each part of this state that is not at rest.
    /// `backpressure` is guest state that persists between calls, so it is
    /// captured instead of required to be zero.
    pub fn idle_violations(&self, out: &mut Vec<String>) {
        if self.do_not_enter {
            out.push("do_not_enter is set (a sync call is running)".into());
        }
        if self.do_not_suspend {
            out.push("do_not_suspend is set".into());
        }
        if !self.pending.is_empty() {
            out.push(format!("{} pending call(s)", self.pending.len()));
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
        if !self.unforced_current_thread.is_none() {
            out.push(format!(
                "current thread is {:?}",
                self.unforced_current_thread
            ));
        }
        if self.deferred_host_call.is_some() || self.deferred_host_call_context.is_some() {
            out.push("a deferred host call is in progress".into());
        }
        if self.switch_item.is_some() || self.next_switch_item.is_some() {
            out.push("a switch item is queued".into());
        }
        if !self.high_priority.is_empty() || !self.low_priority.is_empty() {
            out.push(format!(
                "{} queued work item(s)",
                self.high_priority.len() + self.low_priority.len()
            ));
        }
        if self.suspend_reason.is_some() || self.worker_item.is_some() {
            out.push("a fiber is suspended or resuming".into());
        }
        if self.interesting_tasks != 0 {
            out.push(format!("{} task(s) still running", self.interesting_tasks));
        }
        if !self.saved_next_switch_items.is_empty() {
            out.push("a sync-to-sync call is in progress".into());
        }
        if !self.global_error_context_ref_counts.is_empty() {
            out.push(format!(
                "{} live error context(s)",
                self.global_error_context_ref_counts.len()
            ));
        }
        // The event loop takes the futures out while it polls them, so a
        // missing collection means the event loop is running.
        match self.futures.get_mut().as_ref() {
            None => out.push("the event loop is running".into()),
            Some(futures) if !futures.is_empty() => {
                out.push(format!("{} host task future(s) pending", futures.len()))
            }
            Some(_) => {}
        }
        if !self.table.get_mut().is_empty() {
            out.push(format!(
                "{} live task/waitable table entr(ies)",
                self.table.get_mut().iter_mut().count()
            ));
        }
    }
}
