//! A TCP relay in front of one machine, for the tests that cut what reaches it and mend it again:
//! the machine advertises the relay's address, so the other machines dial it through the relay.
//! TLS passes through unread.

use std::net::{Ipv4Addr, SocketAddr};

use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::formation::TestResult;

pub(crate) struct Relay {
    pub(crate) address: SocketAddr,
    /// Whether connections pass.
    passing: watch::Sender<bool>,
    /// Changes each time a new connection is closed because the relay is cut.
    refused: watch::Sender<()>,
}

impl Relay {
    /// A relay to `target`, on a loopback port of its own, that passes everything until it is cut.
    pub(crate) async fn to(target: SocketAddr) -> TestResult<Relay> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let address = listener.local_addr()?;
        let (passing, passes) = watch::channel(true);
        let (refused, _) = watch::channel(());
        let refusing = refused.clone();
        tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                if !*passes.borrow() {
                    refusing.send_replace(());
                }

                let mut passes = passes.clone();
                tokio::spawn(async move {
                    // Returning closes both ends.
                    tokio::select! {
                        biased;
                        _ = passes.wait_for(|passing| !passing) => {}
                        () = async {
                            if let Ok(mut outbound) = TcpStream::connect(target).await {
                                let _ended = copy_bidirectional(&mut inbound, &mut outbound).await;
                            }
                        } => {}
                    }
                });
            }
        });
        Ok(Relay {
            address,
            passing,
            refused,
        })
    }

    /// Closes every connection through the relay, and each new one at once. The receiver returned
    /// changes when a machine next tries to open one.
    pub(crate) fn cut(&self) -> watch::Receiver<()> {
        let refused = self.refused.subscribe();
        self.passing.send_replace(false);
        refused
    }

    /// Lets new connections pass again.
    pub(crate) fn mend(&self) {
        self.passing.send_replace(true);
    }
}
