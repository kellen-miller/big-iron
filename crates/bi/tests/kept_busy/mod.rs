//! Requests that keep the counter app's unit busy for as long as a move lasts, however long the
//! target takes to prepare before the capture begins. A unit gives a request 30 s, so one held
//! request covers only that much. Another is sent every [`HOLD_EVERY`], and each is ended once it
//! has been held for [`HELD_FOR`]: whenever the capture begins, the request sent last has been in
//! the unit for at most `HOLD_EVERY`, and stays longer than the capture waits for it, 8 s.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::Duration;

use big_iron_mainframe::LastMoveStatus;
use tokio::time::Instant;

use crate::app_reply::Reply;
use crate::formation::TestResult;
use crate::held::Held;
use crate::moving::Counting;

const HOLD_EVERY: Duration = Duration::from_secs(5);
const HELD_FOR: Duration = Duration::from_secs(20);

/// A held request and when it was sent.
struct Sent {
    at: Instant,
    held: Held,
}

/// The requests sent to keep a unit busy.
pub(crate) struct KeptBusy {
    /// Those still held, the oldest first.
    held: VecDeque<Sent>,
    answered: Vec<Reply>,
}

impl KeptBusy {
    /// Keeps the unit reached at `entrance` busy, beginning with `first`, which it has already,
    /// until the move `id` of `counting` has ended. Returns how it ended, with the requests.
    pub(crate) async fn through(
        counting: &Counting,
        entrance: SocketAddr,
        id: u64,
        first: Held,
    ) -> TestResult<(LastMoveStatus, KeptBusy)> {
        let mut kept = KeptBusy {
            held: VecDeque::from([Sent {
                at: Instant::now(),
                held: first,
            }]),
            answered: Vec::new(),
        };
        let ended = counting.ended(id);
        tokio::pin!(ended);
        loop {
            if let Ok(last) = tokio::time::timeout(HOLD_EVERY, &mut ended).await {
                return Ok((last?, kept));
            }

            kept.held.push_back(Sent {
                at: Instant::now(),
                held: Held::begin(entrance),
            });
            while let Some(sent) = kept.held.pop_front_if(|sent| sent.at.elapsed() >= HELD_FOR) {
                kept.answered.push(sent.held.release().await?);
            }
        }
    }

    /// Ends the requests still held and returns the answers of all.
    pub(crate) async fn release(mut self) -> TestResult<Vec<Reply>> {
        for sent in self.held {
            self.answered.push(sent.held.release().await?);
        }

        Ok(self.answered)
    }
}
