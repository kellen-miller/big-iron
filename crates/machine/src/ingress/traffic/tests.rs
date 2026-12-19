//! Admission and the count, as one value.

use std::time::Duration;

use super::Traffic;

/// Long enough for a wait that could end to have ended.
const SETTLE: Duration = Duration::from_millis(50);

/// Whether [`Traffic::quiet`] resolves within [`SETTLE`].
async fn quiet_now(traffic: &Traffic) -> bool {
    tokio::time::timeout(SETTLE, traffic.quiet()).await.is_ok()
}

#[tokio::test]
async fn a_request_let_in_before_admission_closes_is_waited_for_and_one_after_is_refused() {
    let traffic = Traffic::new();
    let before = traffic.begin().expect("let in while admission is open");
    traffic.close();

    assert!(traffic.begin().is_none(), "let in after admission closed");
    assert!(!quiet_now(&traffic).await, "quiet with a request in flight");

    drop(before);
    assert!(quiet_now(&traffic).await);
    assert!(
        traffic.begin().is_none(),
        "admission opened again by itself"
    );
}

#[tokio::test]
async fn an_app_listener_is_waited_for_and_none_opens_once_admission_is_closed() {
    let traffic = Traffic::new();
    let listener = traffic
        .listen()
        .expect("a listener opens while admission is open");
    traffic.close();

    assert!(
        traffic.listen().is_none(),
        "a listener opened after admission closed"
    );
    assert!(
        !quiet_now(&traffic).await,
        "quiet with a listener finishing"
    );

    drop(listener);
    assert!(quiet_now(&traffic).await);
}

#[tokio::test]
async fn nothing_is_quiet_while_admission_is_open() {
    let traffic = Traffic::new();
    assert!(!quiet_now(&traffic).await);
}
