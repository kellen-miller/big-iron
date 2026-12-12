//! Who gets into a founded machine and what each caller may call: the admission of a commissioned
//! key, the roles of anonymous callers, machines and the operator, and the gate's refusals of
//! everything else. The machine runs on loopback in this process and is observed only through
//! its methods and the HTTP status of its answers.

mod founded;

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;

use big_iron_identity::{PendingIdentity, SERVER_NAME, join_tls};
use big_iron_proto::generated::bigiron::v1 as proto;
use connectrpc::ErrorCode;
use founded::{
    CALL_LIMIT, Founded, OPERATOR, TestResult, ask, code, found, found_with, has_certificate,
    is_waiting, joined, machine_request, operator_request, options, refusal,
};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::header::CONTENT_TYPE;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

const JOIN: &str = "/bigiron.v1.JoinService/Join";
const OPERATOR_METHODS: [&str; 5] = [
    "/bigiron.v1.OperatorService/GetStatus",
    "/bigiron.v1.OperatorService/Commission",
    "/bigiron.v1.OperatorService/Deploy",
    "/bigiron.v1.OperatorService/Decommission",
    "/bigiron.v1.OperatorService/Move",
];
/// The methods for machines only: those of `ConsensusService` and of `UnitService`.
const MACHINE_METHODS: [&str; 7] = [
    "/bigiron.v1.ConsensusService/AppendEntries",
    "/bigiron.v1.ConsensusService/Vote",
    "/bigiron.v1.ConsensusService/PreVote",
    "/bigiron.v1.ConsensusService/InstallSnapshot",
    "/bigiron.v1.ConsensusService/Propose",
    "/bigiron.v1.UnitService/Prepare",
    "/bigiron.v1.UnitService/Receive",
];

/// One request on a fresh connection made with `tls`, shaped as a gRPC call with an empty
/// message whatever the path, and the HTTP status of its answer. A method the gate lets through
/// answers 200, with its own gRPC status.
async fn send(
    tls: Arc<ClientConfig>,
    to: SocketAddr,
    method: Method,
    path: &str,
) -> TestResult<StatusCode> {
    let exchange = async {
        let tcp = TcpStream::connect(to).await?;
        let tls = TlsConnector::from(tls)
            .connect(ServerName::try_from(SERVER_NAME)?, tcp)
            .await?;
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await?;
        tokio::spawn(connection);
        let request = Request::builder()
            .method(method)
            .uri(format!("https://{SERVER_NAME}{path}"))
            .header(CONTENT_TYPE, "application/grpc")
            .header("te", "trailers")
            .body(Full::new(Bytes::from_static(&[0, 0, 0, 0, 0])))?;
        let response = sender.send_request(request).await?;
        let status = response.status();
        response.into_body().collect().await?;
        Ok::<_, Box<dyn Error>>(status)
    };
    tokio::time::timeout(CALL_LIMIT, exchange).await?
}

#[tokio::test(flavor = "multi_thread")]
async fn one_commission_admits_only_its_key_and_only_once() -> TestResult {
    let Founded { machine, operator } = found("first").await?;
    let at = machine.address();
    let authority = machine.join_address().authority;

    let (a, b) = (PendingIdentity::generate()?, PendingIdentity::generate()?);
    operator.commission(at, code(&a)).await?;
    let answer = ask(at, &authority, machine_request(&b, 6_000_002, "b")).await?;
    assert!(is_waiting(&answer), "{:?}", refusal(&answer));
    let request = machine_request(&a, 6_000_001, "a");
    let answer = ask(at, &authority, request.clone()).await?;
    let joined = joined(answer).ok_or("the commissioned key was not admitted")?;

    // Asking again gets the certificate again, and the machine is listed once.
    let answer = ask(at, &authority, request).await?;
    assert!(has_certificate(&answer), "{:?}", refusal(&answer));
    let status = operator.status(at).await?;
    let listed = status
        .status
        .machines
        .iter()
        .filter(|line| line.node == 6_000_001);
    assert_eq!(listed.count(), 1);

    // The commission is used up: the same key cannot come in as another machine.
    let answer = ask(at, &authority, machine_request(&a, 6_000_003, "a")).await?;
    assert_eq!(refusal(&answer), Some(ErrorCode::PermissionDenied));

    // A machine certificate does not open the operator methods.
    let identity = a.complete(joined.certificate, joined.authority, &authority)?;
    for path in OPERATOR_METHODS {
        let status = send(identity.client_tls()?, at, Method::POST, path).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }

    machine.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_founding_operator_and_anyone_on_join_get_in() -> TestResult {
    let operator_key = PendingIdentity::generate()?;
    let Founded { machine, .. } = found_with("first", &operator_key).await?;
    let at = machine.address();
    let authority = machine.join_address().authority;

    // `Join` is reachable without a certificate.
    let stranger = PendingIdentity::generate()?;
    let answer = ask(at, &authority, operator_request(&stranger, OPERATOR)).await?;
    assert_eq!(refusal(&answer), Some(ErrorCode::PermissionDenied));
    let answer = ask(at, &authority, operator_request(&operator_key, "bob")).await?;
    assert_eq!(refusal(&answer), Some(ErrorCode::PermissionDenied));
    for _ in 0..2 {
        let answer = ask(at, &authority, operator_request(&operator_key, OPERATOR)).await?;
        assert!(has_certificate(&answer), "{:?}", refusal(&answer));
    }

    // Every other entry is refused to an anonymous caller.
    for path in OPERATOR_METHODS.into_iter().chain(MACHINE_METHODS) {
        let status = send(join_tls(&authority)?, at, Method::POST, path).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }

    let status = send(join_tls(&authority)?, at, Method::GET, "/nowhere").await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The JSON route is gone.
    let status = send(join_tls(&authority)?, at, Method::POST, "/join").await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    machine.stop().await;
    Ok(())
}

/// Who calls, with which TLS settings, and whether each method lets them in.
struct Caller {
    label: &'static str,
    tls: Arc<ClientConfig>,
    join: bool,
    operator: bool,
    machine: bool,
}

#[tokio::test(flavor = "multi_thread")]
async fn each_role_reaches_only_its_methods_and_the_json_routes_are_gone() -> TestResult {
    let Founded { machine, operator } = found("first").await?;
    let at = machine.address();
    let authority = machine.join_address().authority;

    // A machine's certificate, for a key commissioned and admitted as node 8 000 001.
    let key = PendingIdentity::generate()?;
    operator.commission(at, code(&key)).await?;
    let answer = ask(at, &authority, machine_request(&key, 8_000_001, "member")).await?;
    let joined = joined(answer).ok_or("the commissioned key was not admitted")?;
    let member = key.complete(joined.certificate, joined.authority, &authority)?;

    let callers = [
        Caller {
            label: "anonymous",
            tls: join_tls(&authority)?,
            join: true,
            operator: false,
            machine: false,
        },
        Caller {
            label: "machine",
            tls: member.client_tls()?,
            join: true,
            operator: false,
            machine: true,
        },
        Caller {
            label: "operator",
            tls: Arc::clone(&operator.tls),
            join: true,
            operator: true,
            machine: false,
        },
    ];
    for caller in &callers {
        let methods = [(JOIN, caller.join)]
            .into_iter()
            .chain(OPERATOR_METHODS.map(|path| (path, caller.operator)))
            .chain(MACHINE_METHODS.map(|path| (path, caller.machine)));
        for (path, reached) in methods {
            let expected = if reached {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            };
            let status = send(Arc::clone(&caller.tls), at, Method::POST, path).await?;
            assert_eq!(status, expected, "{} on {path}", caller.label);
        }

        // The routes of the JSON wire are gone for everyone.
        for (method, path) in [
            (Method::GET, "/api/status"),
            (Method::POST, "/api/commissions"),
            (Method::POST, "/api/apps"),
            (Method::POST, "/api/machines/x/decommission"),
            (Method::POST, "/raft/append"),
            (Method::POST, "/internal/propose"),
        ] {
            let status = send(Arc::clone(&caller.tls), at, method, path).await?;
            assert_eq!(status, StatusCode::NOT_FOUND, "{} on {path}", caller.label);
        }
    }

    // What the operator reached are the handlers: each answers the empty request as it must.
    let client = operator.client(at)?;
    let refusals = [
        client
            .commission_with_options(proto::CommissionRequest::default(), options())
            .await
            .err()
            .map(|error| error.code),
        client
            .deploy_with_options(proto::DeployRequest::default(), options())
            .await
            .err()
            .map(|error| error.code),
        client
            .decommission_with_options(proto::DecommissionRequest::default(), options())
            .await
            .err()
            .map(|error| error.code),
        client
            .move_with_options(proto::MoveRequest::default(), options())
            .await
            .err()
            .map(|error| error.code),
    ];
    assert_eq!(
        refusals,
        [
            Some(ErrorCode::InvalidArgument),
            Some(ErrorCode::InvalidArgument),
            Some(ErrorCode::NotFound),
            Some(ErrorCode::InvalidArgument)
        ]
    );

    machine.stop().await;
    Ok(())
}
