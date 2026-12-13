//! A relay that delivers what a machine sends late, for the tests of an answer that is lost: what
//! the client sends reaches the machine at once, so the machine acts on it, and the test can cut
//! the connection before the answer arrives. TLS passes through unread.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until};

use crate::formation::TestResult;

pub(crate) struct LateAnswers {
    pub(crate) address: SocketAddr,
    /// Changes each time the connections are cut.
    cut: watch::Sender<()>,
}

impl LateAnswers {
    /// A relay to `target`, on a loopback port of its own, whose answers arrive `delay` late.
    pub(crate) async fn to(target: SocketAddr, delay: Duration) -> TestResult<LateAnswers> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let address = listener.local_addr()?;
        let (cut, _) = watch::channel(());
        let cuts = cut.clone();
        tokio::spawn(async move {
            while let Ok((inbound, _)) = listener.accept().await {
                let mut cut = cuts.subscribe();
                tokio::spawn(async move {
                    // Returning closes both ends.
                    tokio::select! {
                        biased;
                        _ = cut.changed() => {}
                        _ended = pass(inbound, target, delay) => {}
                    }
                });
            }
        });
        Ok(LateAnswers { address, cut })
    }

    /// Closes every connection open through the relay, with whatever it has not delivered yet.
    /// New ones pass.
    pub(crate) fn cut(&self) {
        self.cut.send_replace(());
    }
}

/// Passes `inbound` to `target` as it comes, and what `target` sends back `delay` after it came.
async fn pass(inbound: TcpStream, target: SocketAddr, delay: Duration) -> io::Result<()> {
    let outbound = TcpStream::connect(target).await?;
    let (mut asking, mut client) = inbound.into_split();
    let (mut answering, mut machine) = outbound.into_split();
    let (arrived, mut due) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let asked = tokio::io::copy(&mut asking, &mut machine);
    let answered = async move {
        let mut buffer = vec![0; 16 * 1024];
        loop {
            let read = answering.read(&mut buffer).await?;
            let due_at = Instant::now() + delay;
            if read == 0 || arrived.send((due_at, buffer[..read].to_vec())).is_err() {
                return Ok(());
            }
        }
    };
    let delivered = async {
        while let Some((due_at, bytes)) = due.recv().await {
            sleep_until(due_at).await;
            client.write_all(&bytes).await?;
        }

        Ok(())
    };
    tokio::try_join!(asked, answered, delivered).map(drop)
}
