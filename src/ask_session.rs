//! Running ask sessions and the event streams that follow them.
//!
//! A session is started once, by the POST to a channel's ask URL, and
//! registered under a random id. A GET of its stream only subscribes: it
//! replays the events after its Last-Event-ID, then follows live ones. Any
//! number of GETs may follow one session, and a repeated GET never starts or
//! bills anything.
//!
//! A session nobody has followed for IDLE_GRACE is dropped, which closes its
//! event channel and abandons the session at its next turn. A finished session
//! stays subscribable for the same grace so a stream that broke just before
//! the last event can still collect it.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::ai::SseEvent;

/// How long a session may go unfollowed before it is dropped.
pub const IDLE_GRACE: Duration = Duration::from_secs(15);
/// How often a relay looks for subscribers that went away.
const PRUNE_EVERY: Duration = Duration::from_secs(1);

/// An event as sent on the wire: SSE event name and JSON data.
#[derive(Clone, Debug, PartialEq)]
pub struct WireEvent {
    /// The SSE `event:` field.
    pub kind: &'static str,
    /// The SSE `data:` field.
    pub data: String,
}

impl WireEvent {
    fn ends_session(&self) -> bool {
        matches!(self.kind, "done" | "ask_error")
    }
}

impl From<SseEvent> for WireEvent {
    fn from(event: SseEvent) -> Self {
        let (kind, data) = match event {
            SseEvent::ToolCall {
                name,
                input_summary,
            } => (
                "tool_call",
                serde_json::json!({"name": name, "input": input_summary}),
            ),
            SseEvent::ToolResult {
                name,
                output_preview,
            } => (
                "tool_result",
                serde_json::json!({"name": name, "output": output_preview}),
            ),
            SseEvent::Display(text) => ("display", serde_json::json!({"text": text})),
            SseEvent::Done { url, output } => {
                ("done", serde_json::json!({"url": url, "output": output}))
            }
            SseEvent::Error(msg) => ("ask_error", serde_json::json!({"error": msg})),
        };
        WireEvent {
            kind,
            data: data.to_string(),
        }
    }
}

/// An event with its position in the session, the SSE `id:`.
pub type Numbered = (usize, WireEvent);

struct Subscribe {
    after: Option<usize>,
    tx: mpsc::UnboundedSender<Numbered>,
}

/// The sessions that can still be subscribed to, by id.
#[derive(Default)]
pub struct AskSessions {
    relays: Mutex<HashMap<String, mpsc::UnboundedSender<Subscribe>>>,
}

impl AskSessions {
    /// Registers a session fed by `events` under `id` and relays it until
    /// nobody has followed it for IDLE_GRACE.
    pub fn start(
        self: &std::sync::Arc<Self>,
        id: String,
        events: mpsc::UnboundedReceiver<SseEvent>,
    ) {
        let (subscribe, subscriptions) = mpsc::unbounded_channel();
        self.relays()
            .insert(id.clone(), subscribe);
        let sessions = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            relay(&id, events, subscriptions).await;
            sessions
                .relays()
                .remove(&id);
        });
    }

    /// The events of session `id` after `after`, then its live ones; `None`
    /// when no such session is registered.
    pub fn subscribe(
        &self,
        id: &str,
        after: Option<usize>,
    ) -> Option<mpsc::UnboundedReceiver<Numbered>> {
        let (tx, rx) = mpsc::unbounded_channel();
        // A relay that has just ended refuses the send: same as not found.
        self.relays()
            .get(id)?
            .send(Subscribe { after, tx })
            .ok()?;
        Some(rx)
    }

    /// The map only holds channel handles, so a panic elsewhere cannot leave
    /// it inconsistent.
    fn relays(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, mpsc::UnboundedSender<Subscribe>>> {
        self.relays
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Keeps every event of a session and hands them to subscribers, until
/// nobody has followed the session for IDLE_GRACE.
async fn relay(
    id: &str,
    mut events: mpsc::UnboundedReceiver<SseEvent>,
    mut subscriptions: mpsc::UnboundedReceiver<Subscribe>,
) {
    let mut history: Vec<WireEvent> = Vec::new();
    let mut subscribers: Vec<mpsc::UnboundedSender<Numbered>> = Vec::new();
    let mut running = true;
    let mut subscriptions_seen = 0usize;
    let mut idle_since = Some(Instant::now());
    let mut prune = tokio::time::interval(PRUNE_EVERY);
    loop {
        tokio::select! {
            event = events.recv(), if running => match event {
                Some(event) => {
                    let event = WireEvent::from(event);
                    let n = history.len();
                    subscribers.retain(|s| s.send((n, event.clone())).is_ok());
                    history.push(event);
                }
                None => {
                    running = false;
                    if !history.last().is_some_and(WireEvent::ends_session) {
                        let event = WireEvent::from(SseEvent::Error(
                            "the session ended without a result".into(),
                        ));
                        let n = history.len();
                        for s in &subscribers {
                            let _ = s.send((n, event.clone()));
                        }
                        history.push(event);
                    }
                    // Dropping the senders ends each stream after its last event.
                    subscribers.clear();
                }
            },
            Some(sub) = subscriptions.recv() => {
                subscriptions_seen += 1;
                if subscriptions_seen > 1 {
                    eprintln!(
                        "ask: session {id} subscribed again ({subscriptions_seen} times), resuming after {:?} of {} events",
                        sub.after,
                        history.len()
                    );
                }
                let start = sub.after.map_or(0, |a| a + 1);
                for (n, event) in history.iter().enumerate().skip(start) {
                    let _ = sub.tx.send((n, event.clone()));
                }
                if running {
                    subscribers.push(sub.tx);
                }
            }
            _ = prune.tick() => {}
        }
        subscribers.retain(|s| !s.is_closed());
        if !subscribers.is_empty() {
            idle_since = None;
        } else if idle_since
            .get_or_insert_with(Instant::now)
            .elapsed()
            >= IDLE_GRACE
        {
            if running {
                eprintln!("ask: session {id} has no subscriber, abandoning it");
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn display(text: &str) -> SseEvent {
        SseEvent::Display(text.into())
    }

    fn texts(rx: &mut mpsc::UnboundedReceiver<Numbered>) -> Vec<(usize, String)> {
        let mut out = Vec::new();
        while let Ok((n, event)) = rx.try_recv() {
            out.push((n, event.data));
        }
        out
    }

    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_subscriber_gets_the_history_then_live_events() {
        let sessions = Arc::new(AskSessions::default());
        let (tx, rx) = mpsc::unbounded_channel();
        sessions.start("s".into(), rx);
        let mut first = sessions
            .subscribe("s", None)
            .unwrap();
        tx.send(display("a"))
            .unwrap();
        settle().await;
        let mut second = sessions
            .subscribe("s", None)
            .unwrap();
        settle().await;
        tx.send(display("b"))
            .unwrap();
        settle().await;
        let a = (0, r#"{"text":"a"}"#.to_owned());
        let b = (1, r#"{"text":"b"}"#.to_owned());
        assert_eq!(texts(&mut first), [a.clone(), b.clone()]);
        assert_eq!(texts(&mut second), [a, b]);
    }

    #[tokio::test(start_paused = true)]
    async fn last_event_id_resumes_after_that_event() {
        let sessions = Arc::new(AskSessions::default());
        let (tx, rx) = mpsc::unbounded_channel();
        sessions.start("s".into(), rx);
        let _keep = sessions.subscribe("s", None);
        for t in ["a", "b", "c"] {
            tx.send(display(t))
                .unwrap();
        }
        settle().await;
        let mut resumed = sessions
            .subscribe("s", Some(1))
            .unwrap();
        settle().await;
        assert_eq!(texts(&mut resumed), [(2, r#"{"text":"c"}"#.to_owned())]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unfollowed_session_is_abandoned_after_the_grace() {
        let sessions = Arc::new(AskSessions::default());
        let (tx, rx) = mpsc::unbounded_channel();
        sessions.start("s".into(), rx);
        let sub = sessions.subscribe("s", None);
        settle().await;
        drop(sub);
        tokio::time::sleep(IDLE_GRACE - Duration::from_secs(2)).await;
        settle().await;
        assert!(!tx.is_closed(), "abandoned before the grace ran out");
        let back = sessions
            .subscribe("s", None)
            .unwrap();
        tokio::time::sleep(IDLE_GRACE * 2).await;
        settle().await;
        assert!(!tx.is_closed(), "abandoned while followed");
        drop(back);
        tokio::time::sleep(IDLE_GRACE + PRUNE_EVERY * 2).await;
        settle().await;
        assert!(tx.is_closed());
        assert!(
            sessions
                .subscribe("s", None)
                .is_none()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_finished_session_replays_to_a_late_subscriber_and_ends_its_stream() {
        let sessions = Arc::new(AskSessions::default());
        let (tx, rx) = mpsc::unbounded_channel();
        sessions.start("s".into(), rx);
        tx.send(display("a"))
            .unwrap();
        drop(tx);
        settle().await;
        let mut late = sessions
            .subscribe("s", None)
            .unwrap();
        settle().await;
        let got = texts(&mut late);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(
            got[1]
                .1
                .contains("without a result"),
            "{got:?}"
        );
        assert!(
            late.recv()
                .await
                .is_none(),
            "the stream stays open after the last event"
        );
    }
}
