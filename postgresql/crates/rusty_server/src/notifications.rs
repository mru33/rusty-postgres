//! LISTEN/NOTIFY routing.
//!
//! Every session that runs `LISTEN channel` registers an [`mpsc::Sender`]
//! with the server's [`NotificationHub`]. A `NOTIFY` (or `pg_notify()`)
//! looks up the listeners for that channel in the same database and sends one
//! [`Notification`] to each. Listeners whose session has ended are dropped
//! when their channel is closed.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError, mpsc::Sender};

/// One asynchronous notification delivered to a listening session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Notification {
    /// Backend pid of the session that issued the notification.
    pub(crate) pid: i32,
    /// Channel name.
    pub(crate) channel: String,
    /// Payload string (empty when the sender omitted it).
    pub(crate) payload: String,
}

struct Listener {
    pid: i32,
    database: String,
    sender: Sender<Notification>,
}

/// Routes notifications from senders to listening sessions.
#[derive(Default)]
pub(crate) struct NotificationHub {
    listeners: Mutex<BTreeMap<String, Vec<Listener>>>,
}

impl NotificationHub {
    /// Creates an empty hub.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Registers `pid` as a listener for `channel` in `database`.
    ///
    /// Listening twice on the same channel is a no-op.
    pub(crate) fn listen(
        &self,
        pid: i32,
        database: &str,
        channel: &str,
        sender: Sender<Notification>,
    ) {
        let mut listeners = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = listeners.entry(channel.to_owned()).or_default();
        if entry.iter().any(|listener| listener.pid == pid) {
            return;
        }
        entry.push(Listener {
            pid,
            database: database.to_owned(),
            sender,
        });
    }

    /// Removes `pid` from the listeners of one channel.
    pub(crate) fn unlisten(&self, pid: i32, channel: &str) {
        let mut listeners = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = listeners.get_mut(channel) {
            entry.retain(|listener| listener.pid != pid);
            if entry.is_empty() {
                listeners.remove(channel);
            }
        }
    }

    /// Removes `pid` from every channel's listener list.
    pub(crate) fn unlisten_all(&self, pid: i32) {
        let mut listeners = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        listeners.retain(|_, entry| {
            entry.retain(|listener| listener.pid != pid);
            !entry.is_empty()
        });
    }

    /// Sends one notification to every listener of `channel` in `database`.
    ///
    /// Listeners whose receiver has been dropped are removed.
    pub(crate) fn notify(&self, channel: &str, payload: &str, database: &str, pid: i32) {
        let mut listeners = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = listeners.get_mut(channel) else {
            return;
        };
        let notification = Notification {
            pid,
            channel: channel.to_owned(),
            payload: payload.to_owned(),
        };
        entry.retain(|listener| {
            if listener.database != database {
                return true;
            }
            listener.sender.send(notification.clone()).is_ok()
        });
        if entry.is_empty() {
            listeners.remove(channel);
        }
    }

    /// Channels `pid` is currently listening on, in sorted order.
    #[cfg(test)]
    pub(crate) fn channels_for(&self, pid: i32) -> Vec<String> {
        let listeners = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut channels: Vec<String> = listeners
            .iter()
            .filter(|(_, entry)| entry.iter().any(|listener| listener.pid == pid))
            .map(|(channel, _)| channel.clone())
            .collect();
        channels.sort();
        channels
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn routes_only_to_matching_channel_and_database() {
        let hub = NotificationHub::new();
        let (tx1, rx1) = mpsc::channel();
        let (tx2, rx2) = mpsc::channel();
        let (tx3, rx3) = mpsc::channel();
        hub.listen(1, "postgres", "chan1", tx1);
        hub.listen(2, "postgres", "chan1", tx2);
        hub.listen(3, "other", "chan1", tx3);
        hub.listen(1, "postgres", "chan2", mpsc::channel().0);
        hub.listen(1, "postgres", "chan1", mpsc::channel().0);

        hub.notify("chan1", "hello", "postgres", 9);
        assert_eq!(
            rx1.recv().expect("first listener"),
            Notification {
                pid: 9,
                channel: "chan1".to_owned(),
                payload: "hello".to_owned(),
            }
        );
        assert_eq!(rx2.recv().expect("second listener").payload, "hello");
        assert!(rx3.try_recv().is_err());
        assert_eq!(
            hub.channels_for(1),
            vec!["chan1".to_owned(), "chan2".to_owned()]
        );

        hub.unlisten(1, "chan1");
        hub.notify("chan1", "again", "postgres", 9);
        assert!(rx1.try_recv().is_err());
        assert_eq!(
            rx2.recv().expect("other listener still listening").payload,
            "again"
        );

        hub.unlisten_all(2);
        assert!(hub.channels_for(2).is_empty());
    }

    #[test]
    fn closed_listener_is_removed() {
        let hub = NotificationHub::new();
        let (tx, rx) = mpsc::channel();
        hub.listen(1, "postgres", "chan1", tx);
        drop(rx);
        hub.notify("chan1", "lost", "postgres", 1);
        assert!(hub.channels_for(1).is_empty());
    }
}
