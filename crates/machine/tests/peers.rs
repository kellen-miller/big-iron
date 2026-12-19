//! The client of other machines over real TLS on loopback: however many requests find no
//! connection to a peer yet and come at once, the peer is dialled once and they share the
//! connection. The test counts the connections a machine makes to its peer as the network does,
//! with a relay that passes each of them on and counts it.

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use big_iron::transport::{
    Access, BoundListener, Peer, Peers, ResponseBody, Route, RouteTable, Services,
};
use big_iron_identity::{Authority, Identity, PendingIdentity, Role};
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

/// How long a request to the peer may take.
const LIMIT: Duration = Duration::from_secs(10);
/// How many first requests come at once.
const AT_ONCE: usize = 32;
/// The node the peer is and the node the client is.
const PEER: u64 = 1;
const CLIENT: u64 = 7;

fn machine_identity(authority: &Authority, node: u64) -> TestResult<Identity> {
    let pending = PendingIdentity::generate()?;
    let issued = authority.issue(&pending.public_key(), &Role::Machine { node })?;
    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();
    Ok(pending.complete(issued, certificate, &fingerprint)?)
}

/// A relay on a loopback port that passes every connection to `to` and counts them.
async fn relay(to: SocketAddr) -> TestResult<(SocketAddr, Arc<AtomicUsize>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&connections);
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                if let Ok(mut peer) = TcpStream::connect(to).await {
                    // Ends when either side closes.
                    drop(copy_bidirectional(&mut client, &mut peer).await);
                }
            });
        }
    });
    Ok((address, connections))
}

/// One request to the peer: it passes the request on to `/unit/web/` and answers with what it
/// got.
async fn pass_on(peers: &Peers, peer: &Peer) -> TestResult<StatusCode> {
    let request = Request::get("/")
        .body(Empty::<Bytes>::new())
        .map_err(|error| error.to_string())?;
    let response = peers.forward(peer, "/unit/web/", request, LIMIT).await?;
    let status = response.status();
    response.into_body().collect().await?;
    Ok(status)
}

#[tokio::test(flavor = "multi_thread")]
async fn first_requests_to_one_peer_at_once_share_the_one_connection() -> TestResult {
    let authority = Authority::create()?;
    let answering = Route::new("/unit/", Access::MachineOnly, 1024, |_, _| async {
        let body: ResponseBody = Full::new(Bytes::from_static(b"web\n"))
            .map_err(|never| match never {})
            .boxed_unsync();
        Response::new(body)
    });
    let table = RouteTable {
        routes: vec![answering],
        services: Services::new(),
    };
    let bound = BoundListener::bind("127.0.0.1:0".parse()?).await?;
    let peer_listener = bound.serve(&machine_identity(&authority, PEER)?, table)?;
    let (address, connections) = relay(peer_listener.address()).await?;
    let peers = Arc::new(Peers::new(&machine_identity(&authority, CLIENT)?)?);
    let peer = Peer {
        node: PEER,
        address,
    };

    // None of these finds a connection, and each has to wait for the dial under way or make one.
    let requests: Vec<_> = (0..AT_ONCE)
        .map(|_| {
            let peers = Arc::clone(&peers);
            let peer = peer.clone();
            tokio::spawn(async move { pass_on(&peers, &peer).await })
        })
        .collect();
    for request in requests {
        assert_eq!(request.await??, StatusCode::OK);
    }

    assert_eq!(
        connections.load(Ordering::SeqCst),
        1,
        "after the first requests"
    );

    // The connection is kept for the ones that come later.
    assert_eq!(pass_on(&peers, &peer).await?, StatusCode::OK);
    assert_eq!(
        connections.load(Ordering::SeqCst),
        1,
        "after a later request"
    );
    peer_listener.stop().await;
    Ok(())
}
