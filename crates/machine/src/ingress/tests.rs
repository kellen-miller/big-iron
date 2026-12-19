//! What needs no mainframe: the answer for a unit's failure, and the order of restart reports.

use big_iron_mainframe::{AppCommand, AppName, Command, RestartReason};
use big_iron_units::UnitError;
use http_body_util::BodyExt;
use hyper::StatusCode;
use hyper::header::RETRY_AFTER;

use super::{Reports, unit_failure};
use crate::two_machines::app;

/// The units limit the wait for a turn as well as the request does, and their limit can be the
/// one heard. It takes 25 s to reach, so the answer is asked for here.
#[tokio::test]
async fn a_wait_the_units_give_up_on_is_answered_as_busy_and_to_be_tried_again() {
    let response = unit_failure(&app(), &UnitError::Busy);

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[RETRY_AFTER], "1");
    let body = response.into_body().collect().await.expect("a body");
    assert_eq!(body.to_bytes(), "machine is busy\n");
}

/// The report that the unit of `app` crashed at second `at`.
fn crashed(app: &AppName, at: u64) -> Command {
    Command::App(AppCommand::NoteRestart {
        app: app.clone(),
        incarnation: 1,
        reason: RestartReason::Trapped,
        at,
    })
}

/// The app of the next report taken, and the second its unit crashed at.
fn taken(reports: &mut Reports) -> Option<(AppName, u64)> {
    match reports.take_next()? {
        (app, Command::App(AppCommand::NoteRestart { at, .. })) => Some((app, at)),
        _ => None,
    }
}

#[test]
fn an_app_that_restarts_again_does_not_keep_another_apps_report_waiting() {
    let [first, second] = ["api", "web"].map(|name| name.parse::<AppName>().expect("a name"));
    let mut reports = Reports::default();
    reports.waiting.insert(first.clone(), crashed(&first, 1));
    reports.waiting.insert(second.clone(), crashed(&second, 1));
    assert_eq!(taken(&mut reports), Some((first.clone(), 1)));

    reports.waiting.insert(first.clone(), crashed(&first, 2));
    assert_eq!(taken(&mut reports), Some((second, 1)));
    assert_eq!(taken(&mut reports), Some((first, 2)));
    assert_eq!(taken(&mut reports), None);
}
