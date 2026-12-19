//! What passes through the ingress, for a drain to close and watch: whether requests are let in,
//! how many let in are not over yet, and how many app listeners are open or still finishing their
//! connections. The three are one value, changed in one step, so closing admission and reading
//! what is in flight cannot interleave with a request being let in.
//!
//! A request is counted from the moment it is let in, wherever it came from (an app's port,
//! another machine's `/unit/` route or a call a unit made), until its response has been handed
//! to the connection, body included, or given up. An app listener is counted from when it opens
//! until its task ends, which is after its last connection has written its last answer and
//! closed.

use std::sync::Arc;

use tokio::sync::watch;

/// Admission and what it let in, shared by everything that counts in and out.
pub(crate) struct Traffic {
    admission: Arc<watch::Sender<Admission>>,
}

/// Whether requests are let in, and what was let in that is not over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Admission {
    /// Whether requests are let in and the app ports are open.
    pub(super) open: bool,
    /// Requests let in whose response is not over.
    requests: usize,
    /// App listeners whose task has not ended.
    listeners: usize,
}

/// What a [`Counted`] counts.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Request,
    Listener,
}

impl Admission {
    fn count(&mut self, kind: Kind) -> &mut usize {
        match kind {
            Kind::Request => &mut self.requests,
            Kind::Listener => &mut self.listeners,
        }
    }
}

/// One request in flight, or one app listener with its connections: counted until dropped.
pub(super) struct Counted {
    admission: Arc<watch::Sender<Admission>>,
    kind: Kind,
}

impl Traffic {
    /// Requests let in, and nothing in flight.
    pub(crate) fn new() -> Traffic {
        Traffic {
            admission: Arc::new(watch::Sender::new(Admission {
                open: true,
                requests: 0,
                listeners: 0,
            })),
        }
    }

    /// Lets a request in and counts it until the returned value is dropped; `None`, counting
    /// nothing, once admission is closed.
    pub(super) fn begin(&self) -> Option<Counted> {
        self.count_in(Kind::Request)
    }

    /// Counts an app listener that opens until the returned value is dropped; `None` once
    /// admission is closed, when no listener may open.
    pub(super) fn listen(&self) -> Option<Counted> {
        self.count_in(Kind::Listener)
    }

    fn count_in(&self, kind: Kind) -> Option<Counted> {
        let admitted = self.admission.send_if_modified(|admission| {
            if admission.open {
                *admission.count(kind) += 1;
            }

            admission.open
        });
        admitted.then(|| Counted {
            admission: Arc::clone(&self.admission),
            kind,
        })
    }

    /// Admission as it changes. The ingress opens or closes the app ports to match.
    pub(super) fn admission(&self) -> watch::Receiver<Admission> {
        self.admission.subscribe()
    }

    /// Closes admission: from now on no request is let in and no app listener opens. What was
    /// let in goes on. Nothing opens it again: a draining machine only ever goes down.
    pub(crate) fn close(&self) {
        self.admission
            .send_modify(|admission| admission.open = false);
    }

    /// Resolves once admission is closed, no request is in flight and every app listener's task
    /// has ended. Nothing is counted in while admission is closed, so it stays so.
    pub(crate) async fn quiet(&self) {
        let mut admission = self.admission.subscribe();
        // The sender is held by `self`, so the wait ends only when the condition holds.
        drop(
            admission
                .wait_for(|now| !now.open && now.requests == 0 && now.listeners == 0)
                .await,
        );
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        let kind = self.kind;
        self.admission.send_modify(|admission| {
            let count = admission.count(kind);
            *count = count.saturating_sub(1);
        });
    }
}

#[cfg(test)]
mod tests;
