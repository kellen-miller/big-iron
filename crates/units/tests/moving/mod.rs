//! What the tests that capture units share: a unit of a guest, questions to it, and the size of
//! its memory.

use std::time::Duration;

use big_iron_units::{Snapshot, UnitId, Units};

use crate::guests::{component, get, install, send, start_units, text};

/// A guest that counts, grows its memory and holds handles on request.
pub(crate) const STATEFUL: &str = "stateful";
/// A guest like [`STATEFUL`] whose memory declares a 16 MiB maximum.
pub(crate) const BOUNDED: &str = "bounded";
/// How long the tests let a capture wait when they expect it to be answered, not given up as
/// busy. A capture returns as soon as it is answered, so this costs a passing run nothing; it only
/// tells a capture left waiting for good from a slow machine, which runs the tests of a file at
/// once and may have to compile a unit's component while a capture waits for its restart, so it
/// is a minute and not a few seconds.
pub(crate) const PATIENCE: Duration = Duration::from_secs(60);
/// Pages the cap of 64 MiB lets a stateful unit's memory grow to.
pub(crate) const CAP_PAGES: usize = 1024;
/// Pages the memory of [`BOUNDED`] declares as its largest size.
pub(crate) const BOUNDED_PAGES: usize = 256;

/// Sends a `GET` for `path` to `app` and reads the answer.
pub(crate) async fn ask(units: &Units, app: &str, path: &str) -> String {
    let response = send(units, app, get(path))
        .await
        .unwrap_or_else(|error| panic!("{path} was not answered: {error}"));
    text(response.into_body()).await
}

/// Starts units with the guest `app` installed under its own name, and says which unit it is.
pub(crate) async fn started(app: &str) -> (Units, UnitId) {
    let units = start_units();
    let unit = install(&units, app, &component(app))
        .await
        .unwrap_or_else(|error| panic!("loading {app}: {error}"));
    (units, unit)
}

/// Restores `snapshot` of a unit deployed as `component` and installs the unit, frozen, under
/// `app`, and says which unit it is.
pub(crate) async fn restored(
    units: &Units,
    app: &str,
    snapshot: &Snapshot,
    component: &[u8],
) -> UnitId {
    let unit = units
        .restore(snapshot, component)
        .await
        .unwrap_or_else(|error| panic!("restoring {app}: {error}"));
    let id = unit.id();
    units.install(app, unit);
    id
}

/// The size of the memory of the guest of `app`, in pages.
pub(crate) async fn pages(units: &Units, app: &str) -> usize {
    let answer = ask(units, app, "/pages").await;
    answer
        .trim()
        .strip_prefix("pages=")
        .and_then(|pages| pages.parse().ok())
        .unwrap_or_else(|| panic!("/pages answered {answer:?}"))
}

/// Grows the memory of the guest of `app` until it has `target` pages.
pub(crate) async fn fill(units: &Units, app: &str, target: usize) {
    loop {
        let room = target.saturating_sub(pages(units, app).await);
        if room == 0 {
            return;
        }

        // Far from the target, take most of the room; near it, a little at a time, so that a
        // growth never overshoots.
        let kib = if room > 4 { (room - 3) * 64 - 16 } else { 16 };
        ask(units, app, &format!("/grow?kib={kib}")).await;
    }
}
