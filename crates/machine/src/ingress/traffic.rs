//! What passes through the ingress, for a drain to watch: how many requests are in flight, and
//! whether the app ports are open. A request is counted from the moment [`Ingress::answer`]
//! routes it, wherever it came from (an app's port, another machine's `/unit/` route or a call a
//! unit made), until its response has been sent, body included, or given up.
//!
//! [`Ingress::answer`]: super::Ingress

use std::sync::Arc;

use tokio::sync::watch;

/// The count of requests in flight and the switch of the app ports.
pub(crate) struct Traffic {
    in_flight: Arc<watch::Sender<usize>>,
    accepting: watch::Sender<bool>,
}

/// One request in flight. It is counted until this is dropped.
pub(super) struct Passing {
    in_flight: Arc<watch::Sender<usize>>,
}

impl Traffic {
    /// No request in flight, and the app ports open.
    pub(crate) fn new() -> Traffic {
        Traffic {
            in_flight: Arc::new(watch::Sender::new(0)),
            accepting: watch::Sender::new(true),
        }
    }

    /// Counts a request until the returned value is dropped.
    pub(super) fn begin(&self) -> Passing {
        self.in_flight.send_modify(|count| *count += 1);
        Passing {
            in_flight: Arc::clone(&self.in_flight),
        }
    }

    /// Whether the app ports are open, as it changes. The ingress closes or opens them to match.
    pub(super) fn accepting(&self) -> watch::Receiver<bool> {
        self.accepting.subscribe()
    }

    /// Closes every app's port: no connection is accepted from now on. Requests on connections
    /// already made are answered.
    pub(crate) fn stop_accepting(&self) {
        self.accepting.send_replace(false);
    }

    /// Opens the app ports again.
    pub(crate) fn accept_again(&self) {
        self.accepting.send_replace(true);
    }

    /// Resolves once no request is in flight. New ones may arrive on connections already made
    /// while the ports are closed, and a caller that must see none waits again.
    pub(crate) async fn idle(&self) {
        let mut counts = self.in_flight.subscribe();
        // The sender is held by `self`, so the wait ends only when the count is zero.
        drop(counts.wait_for(|count| *count == 0).await);
    }
}

impl Drop for Passing {
    fn drop(&mut self) {
        self.in_flight
            .send_modify(|count| *count = count.saturating_sub(1));
    }
}
