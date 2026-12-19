//! Callers that keep asking a counting app while a test moves it, and what their answers say:
//! whether every request was answered, whether the counts are unbroken, and which machine's unit
//! answered each.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use hyper::StatusCode;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::app_reply::Reply;
use crate::app_requests::get;
use crate::formation::TestResult;

/// What callers got: each request's answer, or why it was not answered.
pub(crate) type Answers = Vec<TestResult<Reply>>;

/// Tasks that each send `GET path` to one entrance, one request after another, until
/// [`Callers::finish`].
pub(crate) struct Callers {
    stop: Arc<AtomicBool>,
    tasks: Vec<JoinHandle<Answers>>,
    /// The longest any request has taken, in milliseconds.
    longest: Arc<AtomicU64>,
}

impl Callers {
    /// Starts `count` callers of `path` at `entrance`.
    pub(crate) fn start(entrance: SocketAddr, path: &'static str, count: usize) -> Callers {
        let stop = Arc::new(AtomicBool::new(false));
        let longest = Arc::new(AtomicU64::new(0));
        let tasks = (0..count)
            .map(|_| {
                let (stop, longest) = (Arc::clone(&stop), Arc::clone(&longest));
                tokio::spawn(async move {
                    let mut answers = Answers::new();
                    while !stop.load(Ordering::SeqCst) {
                        let asked = Instant::now();
                        answers.push(get(entrance, path).await);
                        let took = u64::try_from(asked.elapsed().as_millis()).unwrap_or(u64::MAX);
                        longest.fetch_max(took, Ordering::SeqCst);
                    }

                    answers
                })
            })
            .collect();
        Callers {
            stop,
            tasks,
            longest,
        }
    }

    /// Like [`Callers::finish`], with the longest any request took.
    pub(crate) async fn finish_timed(self) -> TestResult<(Vec<Reply>, Duration)> {
        let longest = Arc::clone(&self.longest);
        let replies = self.finish().await?;
        let longest = Duration::from_millis(longest.load(Ordering::SeqCst));
        Ok((replies, longest))
    }

    /// Stops the callers once their requests in flight are answered, and returns every answer,
    /// or the error of a request that was not answered at all.
    pub(crate) async fn finish(self) -> TestResult<Vec<Reply>> {
        self.finish_each().await?.into_iter().collect()
    }

    /// Like [`Callers::finish`], with each request's own result: a request that was not answered
    /// at all is an error in the list.
    pub(crate) async fn finish_each(self) -> TestResult<Answers> {
        self.stop.store(true, Ordering::SeqCst);
        let mut answers = Answers::new();
        for task in self.tasks {
            answers.extend(task.await?);
        }

        Ok(answers)
    }
}

/// The number the counting apps answered with.
pub(crate) fn count_of(reply: &Reply) -> TestResult<u32> {
    let number = reply
        .body
        .trim()
        .strip_prefix("counter=")
        .ok_or_else(|| format!("{reply:?} is not a count"))?;
    Ok(number.parse()?)
}

/// Checks that every reply is a 200 and that their counts are exactly `first`, `first + 1`, and so
/// on with no gap and no repeat, however many callers asked. Returns the machines that answered,
/// in the order of the counts, with each run of the same machine as one.
pub(crate) fn unbroken(replies: &[Reply], first: u32) -> TestResult<Vec<String>> {
    unbroken_but(replies, first, 0)
}

/// Like [`unbroken`], for requests of which `lost` may have been counted by the unit and never
/// answered, because the machine they entered through stopped: the counts rise with no repeat, and
/// at most `lost` are missing.
pub(crate) fn unbroken_but(replies: &[Reply], first: u32, lost: usize) -> TestResult<Vec<String>> {
    let mut counted = Vec::new();
    for reply in replies {
        if reply.status != StatusCode::OK {
            return Err(format!("a request failed: {reply:?}").into());
        }

        counted.push((count_of(reply)?, reply.machine.clone().unwrap_or_default()));
    }

    counted.sort();
    let counts: Vec<u32> = counted.iter().map(|(count, _)| *count).collect();
    // How many counts there are from `first` to the last one, answered or not.
    let spanned = counts.last().map_or(0, |last| {
        usize::try_from(last.saturating_sub(first) + 1).unwrap_or(usize::MAX)
    });
    let rising = counts.windows(2).all(|pair| pair[0] < pair[1]);
    let from_first = counts.first().is_none_or(|count| *count >= first);
    if !(rising && from_first && spanned <= counts.len() + lost) {
        return Err(format!("the counts are {counts:?}, from {first} with {lost} lost").into());
    }

    let mut machines: Vec<String> = counted.into_iter().map(|(_, machine)| machine).collect();
    machines.dedup();
    Ok(machines)
}
