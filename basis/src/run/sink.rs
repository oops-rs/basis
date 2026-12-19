//! Where a run's events go.
//!
//! `basis spawn --json` writes JSONL to stdout; an in-process host wants a
//! callback or a buffer; P2's ACP server will want a protocol notification.
//! All of them are the same stream, so they are all the same trait.
//!
//! A host running many runs at once wants one view of all of them; that is
//! [`fan_in`](mod@fan_in), which is the same trait again with a tag on the
//! front.

mod fan_in;

use std::io::Write;

use crate::event::{Event, JsonlWriter};

pub use fan_in::{EventFanIn, MergedEvents, TaggedEvent, TaggedSink};

/// Delivery of a turn's event stream, independent of its execution outcome.
#[derive(Debug, Default)]
pub struct EventDelivery {
    /// Number of session events skipped by the upstream broadcast receiver.
    pub lagged: u64,
    /// The first failed write after the header was accepted.
    pub failure: Option<EventWriteFailure>,
}

/// An event the observer could not receive. The operation may already have run.
#[derive(Debug, thiserror::Error)]
#[error("failed to deliver {event}: {source}")]
pub struct EventWriteFailure {
    /// Stable wire name, without retaining the event's payload.
    pub event: &'static str,
    #[source]
    pub source: std::io::Error,
}

/// A destination for run events.
///
/// Rejecting the header prevents the turn from starting. After admission a
/// failed write mutes the sink for this turn, including the closing event.
/// Execution and approvals continue. See [`RunReport::delivery`](crate::RunReport::delivery).
pub trait EventSink: Send + 'static {
    fn emit(&mut self, event: Event) -> std::io::Result<()>;
}

/// A boxed sink is a sink, so a host can choose one at runtime — `--json` or a
/// progress pane or nothing — and still satisfy the `S: EventSink` that
/// [`execute_with_approver`](super::PreparedRun::execute_with_approver) asks
/// for. Without this the choice
/// has to be made in the type system, which is to say at every call site that
/// forwards it.
impl EventSink for Box<dyn EventSink> {
    fn emit(&mut self, event: Event) -> std::io::Result<()> {
        (**self).emit(event)
    }
}

impl<W: Write + Send + 'static> EventSink for JsonlWriter<W> {
    fn emit(&mut self, event: Event) -> std::io::Result<()> {
        self.write(event).map(|_| ())
    }
}

/// Keeps every event in memory. The natural sink for tests, and for a host
/// that wants the whole run before deciding what to do with it.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct CollectingSink {
    events: Vec<Event>,
}

impl CollectingSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn events(&self) -> &[Event] {
        &self.events
    }

    pub fn into_events(self) -> Vec<Event> {
        self.events
    }
}

impl EventSink for CollectingSink {
    fn emit(&mut self, event: Event) -> std::io::Result<()> {
        self.events.push(event);
        Ok(())
    }
}

/// Discards every event, for a host that only wants the final message.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NullSink;

impl EventSink for NullSink {
    fn emit(&mut self, _event: Event) -> std::io::Result<()> {
        Ok(())
    }
}

/// Calls a closure per event.
pub struct FnSink<F>(F)
where
    F: FnMut(Event) -> std::io::Result<()> + Send + 'static;

impl<F> FnSink<F>
where
    F: FnMut(Event) -> std::io::Result<()> + Send + 'static,
{
    pub fn new(callback: F) -> Self {
        Self(callback)
    }
}

impl<F> EventSink for FnSink<F>
where
    F: FnMut(Event) -> std::io::Result<()> + Send + 'static,
{
    fn emit(&mut self, event: Event) -> std::io::Result<()> {
        (self.0)(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::RunOutcome;

    fn delta(text: &str) -> Event {
        Event::AssistantDelta {
            text: text.to_string(),
        }
    }

    #[test]
    fn collecting_sink_keeps_order() {
        let mut sink = CollectingSink::new();
        sink.emit(delta("a")).expect("emits");
        sink.emit(delta("b")).expect("emits");

        assert_eq!(sink.into_events(), vec![delta("a"), delta("b")]);
    }

    #[test]
    fn null_sink_accepts_everything() {
        let mut sink = NullSink;

        assert!(
            sink.emit(Event::RunFinished {
                outcome: RunOutcome::Ok,
                stopped_by: None,
                usage: None
            })
            .is_ok()
        );
    }

    #[test]
    fn fn_sink_forwards_to_the_closure() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut sink = FnSink::new(move |event| {
            tx.send(event).expect("receiver alive");
            Ok(())
        });

        sink.emit(delta("x")).expect("emits");

        assert_eq!(rx.recv().expect("an event"), delta("x"));
    }

    #[test]
    fn a_jsonl_writer_is_a_sink() {
        let mut sink = JsonlWriter::new(Vec::new());
        sink.emit(delta("hi")).expect("emits");

        let written = String::from_utf8(sink.into_inner()).expect("utf-8");
        assert!(written.contains("\"type\":\"assistant_delta\""));
    }

    #[test]
    fn a_sink_chosen_at_runtime_is_still_a_sink() {
        // What a host with a `--json` flag actually has: one variable, two
        // possible destinations, and a run that only knows it takes a sink.
        let mut sink: Box<dyn EventSink> = if cfg!(test) {
            Box::new(CollectingSink::new())
        } else {
            Box::new(NullSink)
        };

        sink.emit(delta("boxed")).expect("emits");
    }
}
