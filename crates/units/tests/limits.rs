//! Guests that compute forever must not take the runtime or the machine with them. These tests
//! each keep several guests spinning for the full deadline, so they live in their own test binary
//! and do not compete for processors with the shorter tests.

mod guests;

use std::sync::Arc;
use std::time::Duration;

use big_iron_units::{UNIT_CONCURRENCY, UnitError, Units};
use tokio::time::Instant;

use guests::{component, get, install, send, text};

const HELLO: &str = "hello";
const MISBEHAVE: &str = "misbehave";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spinning_guests_leave_the_runtime_responsive() {
    let units = Arc::new(Units::start().unwrap());
    install(&units, HELLO, &component("hello")).await.unwrap();
    install(&units, MISBEHAVE, &component("misbehave"))
        .await
        .unwrap();

    let started = Instant::now();
    let spinning: Vec<_> = (0..UNIT_CONCURRENCY)
        .map(|_| {
            let units = Arc::clone(&units);
            tokio::spawn(async move { send(&units, MISBEHAVE, get("/spin")).await.map(|_| ()) })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(500)).await;

    let slept = tokio::spawn(async {
        let asked = Instant::now();
        tokio::time::sleep(Duration::from_millis(100)).await;
        asked.elapsed()
    })
    .await
    .unwrap();
    assert!(slept < Duration::from_secs(1), "slept for {slept:?}");

    // Every place is taken, so this request waits until the spinning guests run out of time. It
    // asks late enough that their deadline, 30 seconds from their turns, comes before the end of
    // its own wait for a turn.
    tokio::time::sleep_until(started + Duration::from_secs(10)).await;
    let answer = tokio::spawn({
        let units = Arc::clone(&units);
        async move {
            let response = send(&units, HELLO, get("/")).await?;
            Ok::<_, UnitError>(text(response.into_body()).await)
        }
    })
    .await
    .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(answer, Ok("hello from big iron\n".to_owned()));
    assert!(
        (25..=45).contains(&elapsed.as_secs()),
        "answered after {elapsed:?}"
    );

    for spin in spinning {
        assert_eq!(spin.await.unwrap(), Err(UnitError::DeadlineExceeded));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_behind_spinning_guests_is_busy() {
    let units = Units::start().unwrap();
    install(&units, HELLO, &component("hello")).await.unwrap();
    install(&units, MISBEHAVE, &component("misbehave"))
        .await
        .unwrap();

    let spin = || async { send(&units, MISBEHAVE, get("/spin")).await.map(|_| ()) };
    let started = Instant::now();
    // `biased` starts the requests in order: four spins take the places, four more wait for one,
    // and the demo app's request waits behind them.
    let (s1, s2, s3, s4, s5, s6, s7, s8, (hello, elapsed)) = tokio::join!(
        biased;
        spin(),
        spin(),
        spin(),
        spin(),
        spin(),
        spin(),
        spin(),
        spin(),
        async {
            let answer = send(&units, HELLO, get("/")).await.map(|_| ());
            (answer, started.elapsed())
        },
    );

    assert_eq!(hello, Err(UnitError::Busy));
    assert!(
        (25..=45).contains(&elapsed.as_secs()),
        "busy after {elapsed:?}"
    );
    for running in [s1, s2, s3, s4] {
        assert_eq!(running, Err(UnitError::DeadlineExceeded));
    }

    for waiting in [s5, s6, s7, s8] {
        assert!(waiting.is_err(), "a waiting spin answered");
    }
}
