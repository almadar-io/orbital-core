//! An armed event of a session-placed trait is a message to the session that armed it (EXEC-TICK-9).

use super::*;
use crate::kernel::deadlines::DeadlineKey;

impl crate::kernel::Turn<'_> {
    /// Sent as a tick naming the event, with the event as its one row so two armed events never coalesce.
    pub(super) fn mail_armed_event(&self, trait_name: &str, viewer: &Arc<str>, event: String, firing: bool) {
        let tick = DeadlineKey::Armed(event.as_str().into()).spelled();
        self.send_tick_rows(trait_name, tick.as_str(), Some(Arc::clone(viewer)), vec![(event, String::new())], firing);
    }

    /// The receiving side of [`Self::mail_armed_event`], in the session's own process.
    pub(super) fn run_mailed_armed(&self, trait_name: &str, rows: &[(String, String)]) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let session = self.thread_session();
        self.run_armed_events(trait_name, rows.iter().map(|(event, _)| (session.clone(), event.clone())).collect(), false)
    }
}
