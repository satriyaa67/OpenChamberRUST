//! Notices from one part of the server to others and to connected browsers.

use serde_json::Value;
use tokio::sync::broadcast;

#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// For example `openchamber:terminal-sessions-changed`.
    pub name: String,
    pub properties: Value,
}

#[derive(Clone)]
pub struct Events(broadcast::Sender<Event>);

impl Default for Events {
    fn default() -> Self {
        Self(broadcast::channel(1024).0)
    }
}

impl Events {
    pub fn publish(&self, name: impl Into<String>, properties: Value) {
        // It fails only when nobody listens.
        let _ = self.0.send(Event {
            name: name.into(),
            properties,
        });
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.0.subscribe()
    }
}
