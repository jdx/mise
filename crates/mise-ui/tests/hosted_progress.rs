#![cfg(unix)]

use clx::execution::{State, protocol::Session};
use mise_ui::progress_report::{ProgressIcon, ProgressReport, SingleReport};
use std::process::Command;

#[test]
fn publish_phases_but_keep_build_output_local() {
    // clx attaches process-wide, so only the child opts in. Duplicate
    // the captured pipe above stderr and discard the test harness output.
    if std::env::var_os("MISE_TEST_PROGRESS_CHILD").is_some() {
        assert!(clx::progress::pipe::attach());
        // The account child starts with an empty environment. Verify the
        // inherited parent on a real write, including nested remote applies.
        let mut account = Command::new("/bin/sh");
        account.env_clear().args(["-c", r#"
            test "$CLX_PROTOCOL_VERSION:$CLX_PROGRESS_FD:$CLX_PARENT_ID" = 1:9:root || exit 1
            test -z "$MISE_CLX_EVENTS" || exit 1
            printf '{"event":"start","id":"pkg","parent":"%s","label":"brew:account"}\n' "$CLX_PARENT_ID" >&9
        "#]);
        mise_ui::activity::inherit_progress(&mut account);
        assert!(account.status().unwrap().success());
        let report = ProgressReport::new("brew:example".into());
        report.set_message("building formula".into());
        report.set_process_output("private build output".into());
        report.set_detail("private detail".into());
        report.finish_with_message("installed".into());
        mise_settings::set_loader(mise_settings::load_defaults);
        let mpr = mise_ui::multi_progress_report::MultiProgressReport::get();
        let first = mpr.add_ordered_transfer("brew:first");
        let second = mpr.add_ordered_transfer("brew:second");
        first.set_length(500);
        first.inc(42);
        first.retrying();
        second.set_process_output("private build output".into());
        let pause = mpr.pause_progress();
        second.println("private source build".into());
        std::io::Write::write_all(&mut std::io::stderr(), b"prompt finished\n").unwrap();
        drop(pause);
        second.wait_for(&*first);
        first.inc(458);
        first.finish();
        second.resume();
        second.finish();
        let failed = mpr.add_ordered_transfer("brew:failed");
        let cancelled = mpr.add_ordered_transfer("brew:cancelled");
        failed.finish_with_icon("failed".into(), ProgressIcon::Error);
        cancelled.abandon();
        return;
    }
    let output = Command::new("sh")
        .args(["-c", r#"exec 9>&1; exec "$0" >/dev/null"#])
        .arg(std::env::current_exe().unwrap())
        .env("MISE_TEST_PROGRESS_CHILD", "1")
        .env("MISE_CLX_EVENTS", "private")
        .env("CLX_PROGRESS_FD", "9")
        .env("CLX_PROTOCOL_VERSION", "1")
        .env("CLX_PARENT_ID", "root")
        .env_remove("CLX_NO_PROGRESS")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("prompt finished\nprivate source build\n"),
        "{stderr}"
    );
    let events = String::from_utf8(output.stdout).unwrap();
    assert!(events.contains("brew:account"), "{events}");
    assert!(events.contains("building formula"), "{events}");
    assert!(!events.contains("private"), "{events}");
    let mut session = Session::new("bootstrap".into());
    session.feed(0, events.as_bytes(), |_| {});
    assert_eq!(session.rejected, 0, "{events}");
    let row = |label: &str| {
        session
            .run
            .activities
            .values()
            .find(|a| a.label == label)
            .unwrap()
    };
    assert_eq!(row("brew:failed").state, State::Failed);
    assert_eq!(row("brew:cancelled").state, State::Done);
    assert_eq!(row("brew:cancelled").detail, "cancelled");
    for field in [
        r#""event":"waiting""#,
        r#""event":"resume""#,
        "retrying",
        r#""done":500"#,
    ] {
        assert!(events.contains(field), "{events}");
    }
}
