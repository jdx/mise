use crate::progress::SingleReport;
use pretty_assertions::assert_eq;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// `cmd.stream` takes the exclusive side of RAW_LOCK while `os.execute` takes the
// shared side. Because both poll rather than await, a steady stream of readers
// starved the writer: a trivial `cmd.stream` child waited 8s behind three
// plugins looping on `os.execute`. Readers must yield to a pending writer. (#13254)
#[test]
fn raw_read_lock_yields_to_a_waiting_writer() {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    let waiting = super::RawWriterWaiting::new();
    let acquired = Arc::new(AtomicBool::new(false));
    let flag = acquired.clone();
    let reader = std::thread::spawn(move || {
        let _guard = super::raw_read_lock_blocking();
        flag.store(true, Ordering::SeqCst);
    });

    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !acquired.load(Ordering::SeqCst),
        "reader acquired the shared lock while a writer was waiting"
    );

    drop(waiting);
    reader.join().unwrap();
    assert!(acquired.load(Ordering::SeqCst));
}

// The counter must govern the async path too: mise's own installs acquire the
// shared side with `RAW_LOCK.read().await`, which queues behind an async writer
// but cannot see a sync one polling `try_write`. (#13254)
#[tokio::test]
async fn raw_read_lock_async_yields_to_a_waiting_writer() {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    let waiting = super::RawWriterWaiting::new();
    let acquired = Arc::new(AtomicBool::new(false));
    let flag = acquired.clone();
    let reader = tokio::spawn(async move {
        let _guard = super::raw_read_lock().await;
        flag.store(true, Ordering::SeqCst);
    });

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !acquired.load(Ordering::SeqCst),
        "async reader acquired the shared lock while a writer was waiting"
    );

    drop(waiting);
    reader.await.unwrap();
    assert!(acquired.load(Ordering::SeqCst));
}

// Readers acquire then verify, so a writer registering mid-acquisition is not
// bypassed. Exercising that interleaving deterministically would need a test-only
// injection point between the two steps; this covers the property it protects —
// continuous reader churn must not keep a writer out. (#13254)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn raw_write_lock_is_not_starved_by_reader_churn() {
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    let stop = Arc::new(AtomicBool::new(false));
    let churn: Vec<_> = (0..4)
        .map(|_| {
            let stop = stop.clone();
            tokio::spawn(async move {
                while !stop.load(Ordering::SeqCst) {
                    let guard = super::raw_read_lock().await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    drop(guard);
                }
            })
        })
        .collect();

    // Let the readers get going so the writer arrives mid-churn.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let started = Instant::now();
    drop(super::raw_write_lock().await);
    let waited = started.elapsed();

    stop.store(true, Ordering::SeqCst);
    for task in churn {
        task.await.unwrap();
    }
    assert!(
        waited < Duration::from_secs(5),
        "writer waited {waited:?} behind churning readers"
    );
}

#[derive(Debug, Default)]
struct RecordingReport {
    lines: Mutex<Vec<String>>,
    messages: Mutex<Vec<String>>,
}

impl SingleReport for RecordingReport {
    fn println(&self, message: String) {
        self.lines.lock().unwrap().push(message);
    }

    fn set_message(&self, message: String) {
        self.messages.lock().unwrap().push(message);
    }
}

#[test]
fn test_stderr_as_stdout_routes_through_process_output() {
    let report = RecordingReport::default();
    super::CmdLineRunner::new("sh")
        .args(["-c", "printf 'version banner\\n' >&2"])
        .with_pr(&report)
        .stderr_as_stdout()
        .execute()
        .unwrap();

    assert!(report.lines.lock().unwrap().is_empty());
    assert_eq!(
        *report.messages.lock().unwrap(),
        vec!["version banner".to_string()]
    );
}

#[test]
fn test_stderr_as_stdout_replays_hidden_output_on_failure() {
    let report = RecordingReport::default();
    drop(
        super::CmdLineRunner::new("sh")
            .args(["-c", "printf 'verification failed\\n' >&2; exit 1"])
            .with_pr(&report)
            .stderr_as_stdout()
            .execute()
            .unwrap_err(),
    );

    assert_eq!(
        *report.lines.lock().unwrap(),
        vec!["verification failed".to_string()]
    );
}

#[test]
fn test_stderr_callback_is_not_replayed_on_failure() {
    let report = RecordingReport::default();
    let callback_lines = Arc::new(Mutex::new(Vec::new()));
    let callback_lines_ref = Arc::clone(&callback_lines);
    drop(
        super::CmdLineRunner::new("sh")
            .args(["-c", "printf 'callback failure\n' >&2; exit 1"])
            .with_pr(&report)
            .stderr_as_stdout()
            .with_on_stderr(move |line| callback_lines_ref.lock().unwrap().push(line))
            .execute()
            .unwrap_err(),
    );

    assert!(report.lines.lock().unwrap().is_empty());
    assert_eq!(
        *callback_lines.lock().unwrap(),
        vec!["callback failure".to_string()]
    );
}

/// A command that fails during an install has already said why on stderr.
/// The error that ends the run carried only the exit status, so under
/// `--quiet` — where the reporter prints nothing — the reason was lost.
/// See: <https://github.com/jdx/mise/discussions/13306>
#[test]
fn test_failure_error_names_the_last_stderr_line() {
    let err = super::CmdLineRunner::new("sh")
            .args([
                "-c",
                "printf 'noise\n' >&2; printf 'error while loading shared libraries: libncurses.so.6\n' >&2; exit 127",
            ])
            .execute()
            .unwrap_err();

    let message = err.to_string();
    assert!(
        message.contains("exit code 127"),
        "expected the exit status, got {message:?}"
    );
    assert!(
        message.contains("last stderr: error while loading shared libraries: libncurses.so.6"),
        "expected the child's last stderr line, got {message:?}"
    );
}

#[test]
fn test_failure_error_without_stderr_is_unchanged() {
    let err = super::CmdLineRunner::new("sh")
        .args(["-c", "exit 3"])
        .execute()
        .unwrap_err();

    let message = err.to_string();
    assert_eq!(message, "sh exited with non-zero status: exit code 3");
}

#[test]
fn test_stderr_tail_for_error_ignores_stdout_and_blank_lines() {
    let output = vec![
        ("the reason".to_string(), super::OutputSource::Stderr),
        ("   ".to_string(), super::OutputSource::Stderr),
        ("later stdout".to_string(), super::OutputSource::Stdout),
    ];

    assert_eq!(
        super::stderr_tail_for_error(&output),
        Some("the reason".to_string())
    );
    assert_eq!(super::stderr_tail_for_error(&[]), None);
}

#[test]
fn test_stderr_tail_for_error_truncates_by_character_not_byte() {
    let line = "あ".repeat(super::STDERR_TAIL_MAX_CHARS + 10);
    let output = vec![(line, super::OutputSource::Stderr)];

    let tail = super::stderr_tail_for_error(&output).unwrap();
    assert!(tail.ends_with('…'));
    // Counting bytes would have cut a diagnostic in a non-ASCII locale at a
    // third of the documented limit.
    assert_eq!(
        tail.chars().count(),
        super::STDERR_TAIL_MAX_CHARS + 1,
        "expected {} characters plus the ellipsis",
        super::STDERR_TAIL_MAX_CHARS
    );
}

#[test]
fn test_stderr_tail_for_error_keeps_a_line_at_the_limit_whole() {
    let line = "あ".repeat(super::STDERR_TAIL_MAX_CHARS);
    let output = vec![(line.clone(), super::OutputSource::Stderr)];

    assert_eq!(super::stderr_tail_for_error(&output), Some(line));
}

#[test]
fn test_failure_output_tail_preserves_output_within_limit() {
    let mut output = super::FailureOutputTail::default();
    output.push("first".to_string());
    output.push("second".to_string());

    let lines = output
        .into_output()
        .into_iter()
        .map(|(line, _)| line)
        .collect::<Vec<_>>();
    assert_eq!(lines, ["first", "second"]);
}

#[test]
fn test_failure_output_tail_discards_oldest_output() {
    let mut output = super::FailureOutputTail::default();
    for i in 0..=super::FAILURE_OUTPUT_TAIL_BYTES / 8 {
        output.push(format!("{i:07}"));
    }

    assert!(output.bytes <= super::FAILURE_OUTPUT_TAIL_BYTES);
    let lines = output
        .into_output()
        .into_iter()
        .map(|(line, _)| line)
        .collect::<Vec<_>>();
    assert_eq!(
        lines.first().unwrap(),
        super::FAILURE_OUTPUT_TRUNCATED_NOTICE
    );
    assert!(!lines.iter().any(|i| i == "0000000"));
    assert_eq!(lines.last().unwrap(), "0008192");
}

#[test]
fn test_failure_output_tail_truncates_large_unicode_line() {
    let mut output = super::FailureOutputTail::default();
    output.push("あ".repeat(super::FAILURE_OUTPUT_TAIL_BYTES));

    assert!(output.bytes <= super::FAILURE_OUTPUT_TAIL_BYTES);
    let lines = output
        .into_output()
        .into_iter()
        .map(|(line, _)| line)
        .collect::<Vec<_>>();
    assert_eq!(
        lines.first().unwrap(),
        super::FAILURE_OUTPUT_TRUNCATED_NOTICE
    );
    assert!(
        lines
            .last()
            .unwrap()
            .is_char_boundary(lines.last().unwrap().len())
    );
    assert!(lines.last().unwrap().len() < super::FAILURE_OUTPUT_TAIL_BYTES);
}

#[test]
fn test_failure_output_tail_only_enabled_for_hidden_stdout() {
    let report = RecordingReport::default();
    assert!(
        super::CmdLineRunner::new("true")
            .with_pr(&report)
            .failure_output_tail()
            .is_some()
    );
    assert!(
        super::CmdLineRunner::new("true")
            .with_pr(&report)
            .with_on_stdout(|_| {})
            .failure_output_tail()
            .is_none()
    );
    assert!(
        super::CmdLineRunner::new("true")
            .failure_output_tail()
            .is_none()
    );
}

#[tokio::test]
async fn test_failure_output_tail_replayed_on_async_failure() {
    let report = RecordingReport::default();
    let err = super::CmdLineRunner::new("sh")
        .args([
            "-c",
            "i=0; while [ $i -lt 10000 ]; do printf '%07d\\n' $i; i=$((i + 1)); done; exit 1",
        ])
        .with_pr(&report)
        .execute_async()
        .await
        .unwrap_err();

    assert!(err.to_string().contains("exited with non-zero status"));
    let lines = report.lines.lock().unwrap();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with(super::FAILURE_OUTPUT_TRUNCATED_NOTICE));
    assert!(!lines[0].contains("0000000"));
    assert!(lines[0].ends_with("0009999"));
}

#[test]
fn test_child_process_isolation() {
    use super::ChildProcessIsolation::{Inherit, ProcessGroup, Session};

    assert_eq!(super::child_process_isolation(true, true, true), Inherit);
    assert_eq!(super::child_process_isolation(false, true, true), Session);
    assert_eq!(
        super::child_process_isolation(false, false, true),
        ProcessGroup
    );
    assert_eq!(
        super::child_process_isolation(false, true, false),
        ProcessGroup
    );
}

#[tokio::test]
async fn test_cmd_line_runner_execute_async() {
    let stdout = Arc::new(Mutex::new(Vec::new()));
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let observed_stdout = Arc::new(Mutex::new(Vec::new()));
    let observed_stderr = Arc::new(Mutex::new(Vec::new()));
    let stdout_clone = stdout.clone();
    let stderr_clone = stderr.clone();
    let observed_stdout_clone = observed_stdout.clone();
    let observed_stderr_clone = observed_stderr.clone();
    super::CmdLineRunner::new("sh")
        .args(["-c", "printf out; printf err >&2"])
        .with_on_stdout(move |line| stdout_clone.lock().unwrap().push(line))
        .with_on_stderr(move |line| stderr_clone.lock().unwrap().push(line))
        .with_stdout_observer(move |line| {
            observed_stdout_clone.lock().unwrap().push(line.to_string());
        })
        .with_stderr_observer(move |line| {
            observed_stderr_clone.lock().unwrap().push(line.to_string());
        })
        .execute_async()
        .await
        .unwrap();
    assert_eq!(stdout.lock().unwrap().as_slice(), ["out"]);
    assert_eq!(stderr.lock().unwrap().as_slice(), ["err"]);
    assert_eq!(observed_stdout.lock().unwrap().as_slice(), ["out"]);
    assert_eq!(observed_stderr.lock().unwrap().as_slice(), ["err"]);
}

#[tokio::test]
async fn test_output_observers_compose() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (first, second) = (seen.clone(), seen.clone());
    super::CmdLineRunner::new("sh")
        .args(["-c", "printf out"])
        .with_on_stdout(|_| {})
        .with_stdout_observer(move |line| first.lock().unwrap().push(format!("1:{line}")))
        .with_stdout_observer(move |line| second.lock().unwrap().push(format!("2:{line}")))
        .execute_async()
        .await
        .unwrap();
    assert_eq!(seen.lock().unwrap().as_slice(), ["1:out", "2:out"]);
}

#[cfg(unix)]
#[tokio::test]
async fn test_direct_inline_supervision() {
    let runner = || {
        super::CmdLineRunner::new("missing-shell")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .args(["-c", "sleep 10"])
            .optimize_inline("sleep 10", &[], true)
    };
    let err = runner()
        .with_timeout(std::time::Duration::from_millis(20))
        .execute_async()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err:?}");
    let err = runner()
        .execute_async_with_cancel_check(|| true)
        .await
        .unwrap_err();
    assert!(crate::errors::ProcessError::is_task_interrupted_before_start(&err));
    let output = super::CmdLineRunner::new("missing-shell")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .optimize_inline("cat", &[], true)
        .stdin_string("literal input")
        .read_bounded(1024)
        .await
        .unwrap();
    assert_eq!(output, "literal input");
}

#[cfg(unix)]
#[tokio::test]
async fn test_cmd_line_runner_read_bounded() {
    let output = super::CmdLineRunner::new("sh")
        .args(["-c", "cat"])
        .stdin_string("bounded input")
        .with_timeout(std::time::Duration::from_secs(1))
        .read_bounded(1024)
        .await
        .unwrap();
    assert_eq!(output, "bounded input");

    let err = super::CmdLineRunner::new("sh")
        .args(["-c", "printf 12345"])
        .with_timeout(std::time::Duration::from_secs(1))
        .read_bounded(4)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("output exceeded 4 bytes"));
}

#[tokio::test]
async fn test_on_spawn_runs_only_once_the_process_started() {
    let spawned = Arc::new(AtomicUsize::new(0));
    let runner = |program: &str| {
        let spawned = spawned.clone();
        super::CmdLineRunner::new(program)
            .args(["-c", "exit 3"])
            .with_on_spawn(move || {
                spawned.fetch_add(1, Ordering::SeqCst);
            })
    };
    let cancelled = runner("sh").execute_async_with_cancel_check(|| true).await;
    assert!(cancelled.is_err());
    let missing = runner("mise-test-missing-program").execute_async().await;
    assert!(missing.is_err());
    assert_eq!(spawned.load(Ordering::SeqCst), 0);
    // a command that starts and then fails has spawned
    let failed = runner("sh").execute_async().await;
    assert!(failed.is_err());
    assert_eq!(spawned.load(Ordering::SeqCst), 1);
}

#[test]
fn test_on_spawn_runs_for_a_synchronous_execute() {
    let spawned = Arc::new(AtomicUsize::new(0));
    let counter = spawned.clone();
    super::CmdLineRunner::new("sh")
        .args(["-c", "exit 0"])
        .with_on_spawn(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })
        .execute()
        .unwrap();
    assert_eq!(spawned.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_capped_lines_split_a_long_line_on_character_boundaries() {
    let input = "ab\r\néééé\nlast".as_bytes();
    let mut lines = super::CappedLines::with_max(input, 5, Default::default());
    let mut seen = Vec::new();
    while let Some(line) = lines.next_line().await.unwrap() {
        seen.push(line);
    }
    // "éééé\n" is 9 bytes: a 5-byte piece would cut the third "é", so it moves on
    assert_eq!(seen, ["ab", "éé", "éé", "last"]);

    // a line exactly the limit long is one line, not a line and an empty one
    let mut lines = super::CappedLines::with_max("abcde\nf".as_bytes(), 5, Default::default());
    assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("abcde"));
    assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("f"));
    assert_eq!(lines.next_line().await.unwrap(), None);

    // so is one that ends with CRLF, whose `\r` lies past the limit
    let pieces = capped_pieces(b"abcde\r\nf\r\n", Some(5), &[]).await;
    assert_eq!(pieces, ["abcde", "f"]);
}

#[tokio::test]
async fn test_capped_lines_bound_output_without_newlines() {
    let input = vec![b'x'; super::MAX_LINE_BYTES * 3 + 7];
    let mut lines = super::CappedLines::new(input.as_slice(), Default::default());
    let mut lengths = Vec::new();
    while let Some(line) = lines.next_line().await.unwrap() {
        lengths.push(line.len());
    }
    let max = super::MAX_LINE_BYTES;
    assert_eq!(lengths, [max, max, max, 7]);
}

async fn capped_pieces(input: &[u8], max: Option<usize>, secrets: &[&str]) -> Vec<String> {
    let redactor = crate::redactions::Redactor::new(secrets.iter().map(|s| s.to_string()));
    let mut lines = match max {
        Some(max) => super::CappedLines::with_max(input, max, redactor),
        None => super::CappedLines::new(input, redactor),
    };
    let mut pieces = Vec::new();
    while let Some(piece) = lines.next_line().await.unwrap() {
        pieces.push(piece);
    }
    pieces
}

#[tokio::test]
async fn test_capped_lines_never_cut_a_secret_at_the_limit() {
    let secret = "s3cr3t-ToKeN-value";
    let max = super::MAX_LINE_BYTES;
    // the secret starts 5 bytes before the cut, so a plain cut would split it
    let input = format!("{}{secret}{}", "x".repeat(max - 5), "y".repeat(100));
    let pieces = capped_pieces(input.as_bytes(), None, &[secret]).await;
    assert_eq!(pieces.concat(), input, "no output lost or repeated");
    assert!(pieces.iter().all(|piece| piece.len() < max + secret.len()));
    let redactor = crate::redactions::Redactor::new([secret.to_string()]);
    let shown: Vec<String> = pieces.iter().map(|piece| redactor.redact(piece)).collect();
    assert_eq!(shown.concat().matches("[redacted]").count(), 1);
    for part in ["s3c", "ToKeN", "value", "t-T"] {
        assert!(
            shown.iter().all(|piece| !piece.contains(part)),
            "{part} shown"
        );
    }
}

#[tokio::test]
async fn test_capped_lines_keep_overlapping_secrets_and_characters_whole() {
    // "é" is bytes 8 and 9, so 9 is no boundary; 8, 7 and 6 would expose part of "bcd" or
    // "cdé", so the cut moves back to 5, where both start whole in the next piece
    let input = "aaaaabcdéfff";
    let pieces = capped_pieces(input.as_bytes(), Some(9), &["bcd", "cdé"]).await;
    assert_eq!(pieces, ["aaaaa", "bcdéfff"]);
    // a secret longer than a piece stays whole, in one longer piece
    let pieces = capped_pieces(b"abcdefgh-z", Some(3), &["abcdefgh"]).await;
    assert_eq!(pieces[0], "abcdefgh");
    assert_eq!(pieces.concat(), "abcdefgh-z");
}

/// Which bytes of `text` redacting it would hide.
fn hidden(redactor: &crate::redactions::Redactor, text: &str) -> Vec<bool> {
    let mut mask = vec![false; text.len()];
    for (s, e) in redactor.match_spans(text.as_bytes()) {
        mask[s..e].iter_mut().for_each(|hidden| *hidden = true);
    }
    mask
}

#[tokio::test]
async fn test_capped_lines_keep_distinct_overlapping_secrets_whole() {
    let redactor = crate::redactions::Redactor::new(["abcde".into(), "cdefgh".into()]);
    let pieces = capped_pieces(b"xabcdefghy", Some(5), &["abcde", "cdefgh"]).await;
    assert_eq!(pieces, ["x", "abcdefgh", "y"]);
    let shown: String = pieces.iter().map(|p| redactor.redact(p)).collect();
    assert_eq!(shown, redactor.redact("xabcdefghy"));

    let redactor = crate::redactions::Redactor::new(["secret".into(), "secret-long".into()]);
    for max in 1..14 {
        let pieces = capped_pieces(b"zzsecret-longzz", Some(max), &["secret", "secret-long"]).await;
        let shown: String = pieces.iter().map(|p| redactor.redact(p)).collect();
        assert!(!shown.contains("-long"), "max {max}: {shown}");
        assert!(!shown.contains("secret"), "max {max}: {shown}");
    }
}

#[tokio::test]
async fn test_capped_lines_hide_what_redacting_the_whole_line_hides() {
    let cases: &[(&str, &[&str])] = &[
        ("xxabcdefghyyabcdezzcdefgh", &["abcde", "cdefgh"]),
        (
            "..secret-long..secret..secret-longer",
            &["secret", "secret-long"],
        ),
        ("aaaaaaaaaaaaaaaaaaaaaaaaab", &["aaaa"]),
        ("abababababab-ba-ab", &["aba", "bab"]),
        ("ééabcéédéabcé", &["abcé", "édé"]),
        ("no secrets in this line at all", &["zzz"]),
    ];
    for (line, secrets) in cases {
        let redactor = crate::redactions::Redactor::new(secrets.iter().map(|s| s.to_string()));
        let want = hidden(&redactor, line);
        for max in 1..=line.len() + 1 {
            // the line alone, and ended by `\n` or `\r\n`, which must add no empty line
            for ending in ["", "\n", "\r\n"] {
                let input = format!("{line}{ending}");
                let pieces = capped_pieces(input.as_bytes(), Some(max), secrets).await;
                if !ending.is_empty() && max >= 4 {
                    // and the line after it starts right after the line end
                    let input = format!("{line}{ending}next");
                    let mut more = capped_pieces(input.as_bytes(), Some(max), secrets).await;
                    assert_eq!(more.pop().as_deref(), Some("next"), "max {max} {ending:?}");
                    assert_eq!(more, pieces, "max {max} {ending:?}");
                }
                assert_eq!(
                    pieces.concat(),
                    *line,
                    "max {max} {ending:?}: lost or repeated output: {pieces:?}"
                );
                let got: Vec<bool> = pieces.iter().flat_map(|p| hidden(&redactor, p)).collect();
                assert_eq!(got, want, "max {max} {ending:?}: {pieces:?}");
            }
        }
    }
}

#[tokio::test]
async fn test_capped_lines_keep_url_credentials_whole() {
    let line = "fetch https://bob:hunter2@example.com/x done";
    for max in 1..line.len() {
        let pieces = capped_pieces(line.as_bytes(), Some(max), &[]).await;
        assert_eq!(pieces.concat(), line);
        for piece in &pieces {
            let shown = crate::redactions::redact_url_userinfo(piece);
            assert!(!shown.contains("hunter2"), "max {max}: {pieces:?}");
            assert!(!shown.contains("bob"), "max {max}: {pieces:?}");
        }
    }
}

#[tokio::test]
async fn test_capped_lines_cut_a_run_of_a_self_overlapping_secret_in_linear_time() {
    // every position of the run starts an "aaaa", so each cut lands inside one
    let input = vec![b'a'; super::MAX_LINE_BYTES * 4 + 3];
    let started = std::time::Instant::now();
    let pieces = capped_pieces(&input, None, &["aaaa"]).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "{elapsed:?}"
    );
    assert_eq!(pieces.concat().len(), input.len());
    // each cut moves forward past one occurrence, so pieces stay full-sized
    assert!(pieces.len() <= 5, "{} pieces", pieces.len());
    assert!(
        pieces
            .iter()
            .all(|piece| piece.len() < super::MAX_LINE_BYTES + 4)
    );
}

#[tokio::test]
async fn test_execute_async_skips_pre_cancelled_command() {
    let err = super::CmdLineRunner::new("sh")
        .args(["-c", "exit 0"])
        .execute_async_with_cancel_check(|| true)
        .await
        .unwrap_err();

    assert!(crate::errors::ProcessError::is_task_interrupted_before_start(&err));
}

#[tokio::test]
async fn test_execute_async_catches_cancellation_after_spawn() {
    let checks = Arc::new(AtomicUsize::new(0));
    let checks_c = checks.clone();
    let err = super::CmdLineRunner::new("sh")
        .args(["-c", "sleep 30"])
        .execute_async_with_cancel_check(move || checks_c.fetch_add(1, Ordering::SeqCst) > 0)
        .await
        .unwrap_err();

    assert!(crate::errors::ProcessError::is_sigint(&err));
    assert!(checks.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn test_execute_raw_async_catches_cancellation_after_spawn() {
    let checks = Arc::new(AtomicUsize::new(0));
    let checks_c = checks.clone();
    let err = super::CmdLineRunner::new("sh")
        .args(["-c", "sleep 30"])
        .raw(true)
        .execute_async_with_cancel_check(move || checks_c.fetch_add(1, Ordering::SeqCst) > 0)
        .await
        .unwrap_err();

    assert!(crate::errors::ProcessError::is_sigint(&err));
    assert!(checks.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn test_cmd_line_runner_read_ignores_raw_mode() {
    let output = super::CmdLineRunner::new("sh")
        .args(["-c", "printf out"])
        .raw(true)
        .read()
        .await
        .unwrap();
    assert_eq!(output, "out");
}

#[tokio::test]
async fn test_cmd_line_runner_read_replays_stderr_on_failure() {
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let stderr_clone = stderr.clone();
    let err = super::CmdLineRunner::new("sh")
        .args(["-c", "printf err >&2; exit 1"])
        .with_on_stderr(move |line| stderr_clone.lock().unwrap().push(line))
        .read()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("exited with non-zero status"));
    assert_eq!(stderr.lock().unwrap().as_slice(), ["err"]);
}

#[tokio::test]
async fn test_cmd_line_runner_execute_hashes_async() {
    let (stdout_hash, stderr_hash) = super::CmdLineRunner::new("sh")
        .args(["-c", "printf stdout; printf stderr >&2"])
        .execute_hashes_async(1024)
        .await
        .unwrap();
    assert_eq!(stdout_hash, blake3::hash(b"stdout").to_hex().to_string());
    assert_eq!(stderr_hash, blake3::hash(b"stderr").to_hex().to_string());
}

#[tokio::test]
async fn test_cmd_line_runner_execute_hashes_async_limits_output() {
    let err = super::CmdLineRunner::new("sh")
        .args(["-c", "printf 12345"])
        .execute_hashes_async(4)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("output exceeded 4 bytes"));
}

#[tokio::test]
async fn test_cmd_line_runner_execute_hashes_async_times_out() {
    let err = super::CmdLineRunner::new("sh")
        // Replace the shell so there is no descendant holding the pipes
        // after the timed-out process is terminated.
        .args(["-c", "exec sleep 60"])
        .with_timeout(std::time::Duration::from_millis(10))
        .execute_hashes_async(1024)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("timed out"));
}

#[tokio::test]
async fn test_cmd_line_runner_execute_hashes_async_rejects_undrained_pipes() {
    let err = super::CmdLineRunner::new("sh")
        .args(["-c", "sleep 60 &"])
        .execute_hashes_async_with_drain_timeout(
            1024,
            std::time::Duration::from_millis(20),
            std::time::Duration::from_millis(20),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("command output pipes did not close")
    );
}

/// A drain deadline that has already passed (a starved runtime never got to
/// the readers) must not fail a command whose pipes are closed.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn test_cmd_line_runner_execute_hashes_async_ignores_late_deadline_when_pipes_closed() {
    for _ in 0..15 {
        super::CmdLineRunner::new("sh")
            .args(["-c", "echo out; echo err >&2"])
            .execute_hashes_async_with_drain_timeout(
                1024,
                std::time::Duration::ZERO,
                std::time::Duration::from_millis(500),
            )
            .await
            .unwrap();
    }
}

/// A descendant that outlives the shell must not survive the drain
/// deadline — cleanup goes through the process group, so it reaches the
/// leaves even though only the shell is a direct child.
#[cfg(unix)]
#[tokio::test]
async fn test_cmd_line_runner_execute_hashes_async_kills_descendants() {
    if !super::should_use_pgroup() {
        // No pgroup of our own to killpg; an ancestor owns cleanup.
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("descendant.pid");
    let err = super::CmdLineRunner::new("sh")
        .args([
            "-c",
            &format!("sleep 60 & printf %s \"$!\" >{}", pid_file.display()),
        ])
        .execute_hashes_async_with_drain_timeout(
            1024,
            std::time::Duration::from_millis(20),
            std::time::Duration::from_millis(20),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("command output pipes did not close")
    );
    let pid: i32 = std::fs::read_to_string(&pid_file).unwrap().parse().unwrap();
    let pid = nix::unistd::Pid::from_raw(pid);
    for _ in 0..100 {
        if nix::sys::signal::kill(pid, None).is_err() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("descendant {pid} survived cleanup");
}

#[test]
fn test_env_values_treats_false_as_removal() {
    use std::ffi::OsStr;

    let runner = super::CmdLineRunner::new("true")
        .env("REMOVE", "inherited")
        .env_values([
            ("KEEP", crate::env_value::EnvValue::from("value")),
            ("REMOVE", crate::env_value::EnvValue::from(false)),
        ]);

    let env = runner.cmd.as_std().get_envs().collect::<Vec<_>>();
    assert!(
        env.iter().any(|(key, value)| {
            *key == OsStr::new("KEEP") && value == &Some(OsStr::new("value"))
        })
    );
    assert!(
        env.iter()
            .any(|(key, value)| *key == OsStr::new("REMOVE") && value.is_none())
    );
}

/// A deny_env sandbox clears the inherited environment, and says so through `inherit_env`: on
/// Windows a command with a timeout is rebuilt under a Ctrl+C group leader, which copies the
/// environment only by that flag and would otherwise hand mise's whole environment on.
#[tokio::test]
async fn test_deny_env_sandbox_marks_env_cleared() {
    use std::ffi::OsStr;

    let mut runner = super::CmdLineRunner::new("true")
        .env("KEEP", "value")
        .with_sandbox(crate::sandbox::SandboxConfig {
            deny_env: true,
            ..Default::default()
        });
    assert!(runner.inherit_env);

    runner.apply_sandbox().await.unwrap();

    assert!(!runner.inherit_env);
    assert!(
        runner.cmd.as_std().get_envs().any(|(key, value)| {
            key == OsStr::new("KEEP") && value == Some(OsStr::new("value"))
        })
    );
}

/// An env sandbox filters only the child's own environment. Without more, the child reads the
/// withheld variables back from `/proc/<mise pid>/environ` of the process that started it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn test_deny_env_sandbox_hides_parent_environ() {
    use nix::libc;

    // Root reads any process's environ whatever its dumpable flag, so there is nothing to test.
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let set_dumpable = |dumpable: libc::c_ulong| {
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_DUMPABLE, dumpable, 0, 0, 0) },
            0
        );
    };
    // Another test in this process may already have hidden it; start from the default.
    set_dumpable(1);
    let mut runner = super::CmdLineRunner::new("sh")
        .arg("-c")
        .arg("cat /proc/$PPID/environ >/dev/null 2>&1 && echo readable || echo hidden")
        .with_sandbox(crate::sandbox::SandboxConfig {
            deny_env: true,
            ..Default::default()
        });
    runner.apply_sandbox().await.unwrap();
    let output = runner.read().await;
    set_dumpable(1);
    assert_eq!(output.unwrap().trim(), "hidden");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn test_macos_sandbox_preserves_env_removals() {
    use std::ffi::OsStr;

    let mut runner = super::CmdLineRunner::new("true")
        .env("KEEP", "value")
        .env_remove("DROP")
        .with_sandbox(crate::sandbox::SandboxConfig {
            deny_read: true,
            ..Default::default()
        });

    runner.apply_sandbox().await.unwrap();

    let env = runner.cmd.as_std().get_envs().collect::<Vec<_>>();
    assert!(
        env.iter().any(|(key, value)| {
            *key == OsStr::new("KEEP") && value == &Some(OsStr::new("value"))
        })
    );
    assert!(
        env.iter()
            .any(|(key, value)| *key == OsStr::new("DROP") && value.is_none())
    );
}

/// The wrapper is looked up with the task's `PATH`, so a bare name would resolve to a
/// `sandbox-exec` in a tool's bin directory or a `_.path` entry.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn test_macos_sandbox_uses_system_sandbox_exec() {
    let mut runner = super::CmdLineRunner::new("true")
        .env("PATH", "/planted/bin:/usr/bin:/bin")
        .with_sandbox(crate::sandbox::SandboxConfig {
            deny_net: true,
            ..Default::default()
        });

    runner.apply_sandbox().await.unwrap();

    assert_eq!(runner.cmd.as_std().get_program(), "/usr/bin/sandbox-exec");
}

/// `deny_process` lets the program itself run, which on Linux includes the
/// dynamic loader the kernel opens to execute it (`/bin/cat` is dynamic).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn test_deny_process_sandbox_runs_a_dynamic_program() {
    let mut runner = super::CmdLineRunner::new("/bin/cat")
        .stdin_string("sandboxed stdin")
        .with_sandbox(crate::sandbox::SandboxConfig {
            deny_read: true,
            deny_write: true,
            deny_process: true,
            ..Default::default()
        });

    runner.apply_sandbox().await.unwrap();

    assert_eq!(runner.read().await.unwrap(), "sandboxed stdin");
}

/// A relative program is found from the directory it is started in, and so is
/// the loader it names.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn test_deny_process_sandbox_runs_a_relative_program() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy("/bin/cat", dir.path().join("cat")).unwrap();

    let mut runner = super::CmdLineRunner::new("./cat")
        .arg("/dev/null")
        .current_dir(dir.path())
        .with_sandbox(crate::sandbox::SandboxConfig {
            deny_process: true,
            ..Default::default()
        });

    runner.apply_sandbox().await.unwrap();

    assert_eq!(runner.read().await.unwrap(), "");
}

/// Letting the loader run does not let the program replace itself with another.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn test_deny_process_sandbox_refuses_a_second_program() {
    // A copy, so it cannot be the same file as the shell: on a busybox system
    // /bin/sh and /bin/cat are one executable.
    let dir = tempfile::tempdir().unwrap();
    let second = dir.path().join("cat");
    std::fs::copy("/bin/cat", &second).unwrap();
    // It runs without the sandbox, so a failure below is the sandbox's and not,
    // say, a temporary directory mounted noexec.
    let unsandboxed = std::process::Command::new("/bin/sh")
        .args(["-c", r#"exec "$0" /dev/null"#])
        .arg(&second)
        .status()
        .unwrap();
    assert!(unsandboxed.success());

    let mut runner = super::CmdLineRunner::new("/bin/sh")
        .args(["-c", r#"exec "$0" /dev/null"#])
        .arg(&second)
        .with_sandbox(crate::sandbox::SandboxConfig {
            deny_process: true,
            ..Default::default()
        });

    runner.apply_sandbox().await.unwrap();

    assert!(runner.read().await.is_err());
}

#[test]
fn test_running_pid_guard_removes_pid() {
    let pid = 424_242;
    assert!(!super::RUNNING_PIDS.lock().unwrap().contains_key(&pid));
    {
        let _guard = super::RunningPidGuard::new(Some(pid));
        assert!(super::RUNNING_PIDS.lock().unwrap().contains_key(&pid));
    }
    assert!(!super::RUNNING_PIDS.lock().unwrap().contains_key(&pid));
}

/// Raw mode hands the child mise's own stdout, which is why nothing passes
/// through the redactor there. `never_raw` is how a command carrying a
/// credential in its arguments opts out, so the observable contract is that
/// output is captured even with `raw` requested: in raw mode `on_stdout`
/// never fires at all.
#[test]
fn never_raw_keeps_output_captured_even_when_raw_is_requested() {
    let seen: Arc<Mutex<Vec<String>>> = Default::default();
    let sink = seen.clone();
    super::CmdLineRunner::new("echo")
        .arg("captured")
        .raw(true)
        .never_raw()
        .with_on_stdout(move |line| sink.lock().unwrap().push(line))
        .execute()
        .expect("echo should run");

    assert_eq!(
        seen.lock().unwrap().as_slice(),
        &["captured".to_string()],
        "raw mode was not refused, so nothing could be redacted"
    );
}

#[test]
fn test_cmd_body_args_unix_fallthrough() {
    // On Unix `cmd_body_args` must be exactly `args(flags).arg(body)` — the
    // non-regression contract shared by every CmdLineRunner call site.
    let r = super::CmdLineRunner::new("bash").cmd_body_args(&["-c".to_string()], "echo hi");
    assert_eq!(r.get_args(), vec!["-c".to_string(), "echo hi".to_string()]);
}

// The whole-run timeout sends its final SIGKILL only to trees it still sees
// alive, so an ID freed during the grace period is not signalled again.
#[cfg(unix)]
#[test]
fn alive_process_trees_drops_a_tree_once_it_is_gone() {
    use std::collections::HashSet;

    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("sleep should start");
    let pids = HashSet::from([child.id()]);
    assert_eq!(super::alive_process_trees(&pids), pids);

    child.kill().unwrap();
    child.wait().unwrap();
    assert!(super::alive_process_trees(&pids).is_empty());
}

/// Tasks go through `apply_sandbox`, which must reject a per-host network
/// exception before it builds the sandboxed command.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn test_apply_sandbox_rejects_allow_net() {
    let mut runner =
        super::CmdLineRunner::new("true").with_sandbox(crate::sandbox::SandboxConfig {
            allow_net: vec!["registry.npmjs.org".to_string()],
            ..Default::default()
        });
    let err = runner.apply_sandbox().await.unwrap_err();
    assert!(err.to_string().contains("--allow-net=<host>"), "{err}");
}

#[test]
fn test_spawn_error_names_a_missing_program() {
    let err = super::CmdLineRunner::new("mise-no-such-program-for-test")
        .arg("install")
        .execute()
        .unwrap_err();

    let message = format!("{err:#}");
    assert!(
        message.contains("`mise-no-such-program-for-test` not found"),
        "expected the missing program to be named, got {message:?}"
    );
}

#[tokio::test]
async fn test_spawn_error_names_a_missing_program_async() {
    let err = super::CmdLineRunner::new("mise-no-such-program-for-test")
        .arg("install")
        .execute_async()
        .await
        .unwrap_err();

    let message = format!("{err:#}");
    assert!(
        message.contains("`mise-no-such-program-for-test` not found"),
        "expected the missing program to be named, got {message:?}"
    );
}

#[test]
fn test_spawn_error_blames_a_missing_directory_not_the_program() {
    let err = super::CmdLineRunner::new("sh")
        .args(["-c", "true"])
        .current_dir("/mise-no-such-dir-for-test")
        .execute()
        .unwrap_err();

    let message = format!("{err:#}");
    assert!(!message.contains("not found"), "{message:?}");
    assert!(message.contains("No such file or directory"), "{message:?}");
}

#[test]
fn test_spawn_error_names_a_missing_program_in_raw_mode() {
    let err = super::CmdLineRunner::new("mise-no-such-program-for-test")
        .raw(true)
        .execute()
        .unwrap_err();

    let message = format!("{err:#}");
    assert!(
        message.contains("`mise-no-such-program-for-test` not found"),
        "expected the missing program to be named, got {message:?}"
    );
}

// A script whose interpreter is gone fails to spawn with the same ENOENT, but
// the script itself is there, so it must not be reported as missing.
#[test]
fn test_spawn_error_does_not_blame_a_program_that_exists() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script");
    std::fs::write(&script, "#!/mise-no-such-interpreter-for-test\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let err = super::CmdLineRunner::new(&script).execute().unwrap_err();

    let message = format!("{err:#}");
    assert!(!message.contains("not found"), "{message:?}");
    assert!(message.contains("No such file or directory"), "{message:?}");
}

/// A piped stdin nothing writes to must be closed, or a command that reads it
/// never exits. `measured` covers the path that reaps with `wait4`.
#[cfg(unix)]
#[tokio::test]
async fn execute_async_closes_an_unwritten_stdin_pipe() {
    use super::CmdLineRunner;
    use std::process::Stdio;
    use std::time::Duration;

    for measured in [false, true] {
        let piped = CmdLineRunner::new("cat").stdin(Stdio::piped());
        // Raw mode inherits stdin unless a string was given, which it then
        // doesn't write.
        let raw = CmdLineRunner::new("cat")
            .stdin_string("unwritten")
            .raw(true);
        for mut runner in [piped, raw] {
            if measured {
                runner = runner.record_usage(Default::default());
            }
            tokio::time::timeout(Duration::from_secs(10), runner.execute_async())
                .await
                .expect("cat should see the end of its input")
                .unwrap();
        }
    }
}

#[cfg(unix)]
#[test]
fn finds_what_a_command_sharing_our_process_group_started() {
    // `wait` keeps the shell as the parent of the `sleep`.
    let mut shell = std::process::Command::new("sh")
        .args(["-c", "sleep 30 & wait"])
        .spawn()
        .unwrap();
    let pgrp = nix::unistd::getpgrp().as_raw() as u32;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut found = Vec::new();
    while found.is_empty() && std::time::Instant::now() < deadline {
        found = super::descendants_in_group(&super::process_table().unwrap(), shell.id(), pgrp);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // Read before the `sleep` is gone: a record of it names its start time.
    let table = super::process_table().unwrap();
    let recorded: std::collections::HashMap<u32, String> = table
        .iter()
        .filter(|p| found.contains(&p.pid))
        .map(|p| (p.pid, p.started.clone()))
        .collect();
    for &pid in &found {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    let _ = shell.kill();
    let _ = shell.wait();
    assert_eq!(found.len(), 1);
    assert_eq!(super::still_running(&table, &recorded, pgrp), found);
    let reused = found
        .iter()
        .map(|&pid| (pid, "another".to_string()))
        .collect();
    assert!(super::still_running(&table, &reused, pgrp).is_empty());
}

/// A raw command is tracked while it runs, so `kill_all` can reach it.
#[cfg(unix)]
#[test]
fn a_raw_command_is_tracked_while_it_runs() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let release = dir.path().join("release");
    let script =
        r#"echo $$ > "$0.tmp" && mv "$0.tmp" "$0"; while [ ! -e "$1" ]; do sleep 0.05; done"#;
    let command = super::CmdLineRunner::new("sh")
        .args(["-c", script])
        .arg(&pid_file)
        .arg(&release)
        .raw(true);
    let running = std::thread::spawn(move || command.execute());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !pid_file.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // the pid is registered just after the spawn, which the script can beat
    while !super::RUNNING_PIDS.lock().unwrap().contains_key(&pid)
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let tracked = super::RUNNING_PIDS.lock().unwrap().contains_key(&pid);
    std::fs::write(&release, "").unwrap();
    running.join().unwrap().unwrap();
    assert!(tracked);
    assert!(!super::RUNNING_PIDS.lock().unwrap().contains_key(&pid));
}

#[cfg(unix)]
#[test]
fn a_command_does_not_share_the_record_of_an_earlier_one_under_its_pid() {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let pid = child.id();
    let earlier = super::claim_pid(pid);
    super::STOPPING_DESCENDANTS.lock().unwrap().insert(
        earlier,
        super::Stopping {
            command_started: None,
            descendants: Default::default(),
        },
    );
    let later = super::claim_pid(pid);
    // Not taken for the exited command, so it can still be signalled.
    let signal_pid = super::signal_descendants(pid, nix::sys::signal::Signal::SIGTERM);
    // Finishing drops its own record and not the other command's.
    super::STOPPING_DESCENDANTS.lock().unwrap().insert(
        later,
        super::Stopping {
            command_started: None,
            descendants: Default::default(),
        },
    );
    super::forget_descendants(later);
    let dropped = !super::STOPPING_DESCENDANTS
        .lock()
        .unwrap()
        .contains_key(&later);
    let kept = super::STOPPING_DESCENDANTS.lock().unwrap().remove(&earlier);
    let _ = child.kill();
    let _ = child.wait();
    assert!(signal_pid);
    assert!(dropped);
    assert!(kept.is_some());
}

#[cfg(unix)]
#[test]
fn only_the_recorded_processes_are_killed_once_a_pid_is_taken_over() {
    let sleep = || {
        std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap()
    };
    let (mut recorded, mut reused) = (sleep(), sleep());
    let table = super::process_table().unwrap();
    let started = |pid| {
        let process = table.iter().find(|p| p.pid == pid).unwrap();
        process.started.clone()
    };
    // No command has this PID, so no other test uses the key.
    let command = (u32::MAX, 1);
    super::STOPPING_DESCENDANTS.lock().unwrap().insert(
        command,
        super::Stopping {
            command_started: None,
            descendants: [
                (recorded.id(), started(recorded.id())),
                (reused.id(), "another".to_string()),
            ]
            .into(),
        },
    );
    super::kill_recorded_descendants(command);
    super::STOPPING_DESCENDANTS.lock().unwrap().remove(&command);
    let status = recorded.wait().unwrap();
    // A signal takes a moment to end a process, so watch it for a while.
    let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
    let mut spared = true;
    while spared && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(10));
        spared = reused.try_wait().unwrap().is_none();
    }
    let _ = reused.kill();
    let _ = reused.wait();
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(nix::sys::signal::Signal::SIGKILL as i32)
    );
    assert!(spared);
}

#[cfg(unix)]
#[test]
fn an_untracked_command_leaves_no_earlier_entry_under_its_pid() {
    // No process has this PID.
    let pid = u32::MAX - 1;
    let earlier = super::RunningPidGuard::new(Some(pid));
    super::claim_untracked_pid(pid);
    let listed = super::RUNNING_PIDS.lock().unwrap().contains_key(&pid);
    drop(earlier);
    assert!(!listed);
}

#[cfg(unix)]
#[test]
fn a_record_is_kept_while_something_in_it_is_still_running() {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let table = super::process_table().unwrap();
    let process = table.iter().find(|p| p.pid == child.id()).unwrap();
    // No command has this PID, so no other test uses the key.
    let command = (u32::MAX - 2, 1);
    super::STOPPING_DESCENDANTS.lock().unwrap().insert(
        command,
        super::Stopping {
            command_started: None,
            descendants: [(child.id(), process.started.clone())].into(),
        },
    );
    let recorded = || {
        super::STOPPING_DESCENDANTS
            .lock()
            .unwrap()
            .contains_key(&command)
    };
    super::forget_descendants(command);
    let kept = recorded();
    let _ = child.kill();
    let _ = child.wait();
    super::forget_descendants(command);
    assert!(kept);
    assert!(!recorded());
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
#[test]
fn a_child_is_unreaped_until_it_has_been_waited_for() {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let pid = child.id();
    let running = super::is_unreaped_child(pid);
    let _ = child.kill();
    let _ = child.wait();
    assert!(running);
    assert!(!super::is_unreaped_child(pid));
    // Our parent is certainly not our child.
    assert!(!super::is_unreaped_child(
        std::os::unix::process::parent_id()
    ));
}

#[cfg(unix)]
#[test]
fn a_leftover_record_signals_what_it_lists_and_not_its_pid() {
    let sleep = || {
        std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap()
    };
    // `holder` stands for an unrelated process now using the command's PID.
    let (mut listed, mut holder) = (sleep(), sleep());
    let table = super::process_table().unwrap();
    let process = table.iter().find(|p| p.pid == listed.id()).unwrap();
    let pid = holder.id();
    let command = (pid, u32::MAX);
    super::STOPPING_DESCENDANTS.lock().unwrap().insert(
        command,
        super::Stopping {
            command_started: None,
            descendants: [(listed.id(), process.started.clone())].into(),
        },
    );
    super::signal_recorded(|of| of.0 == pid, nix::sys::signal::Signal::SIGKILL);
    super::STOPPING_DESCENDANTS.lock().unwrap().remove(&command);
    let status = listed.wait().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    let spared = holder.try_wait().unwrap().is_none();
    let _ = holder.kill();
    let _ = holder.wait();
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(nix::sys::signal::Signal::SIGKILL as i32)
    );
    assert!(spared);
}

#[cfg(unix)]
#[test]
fn a_reaped_command_is_not_signalled_by_its_pid() {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let pid = child.id();
    let table = super::process_table().unwrap();
    let process = table.iter().find(|p| p.pid == pid).unwrap();
    let command = super::claim_pid(pid);
    super::STOPPING_DESCENDANTS.lock().unwrap().insert(
        command,
        super::Stopping {
            command_started: Some(process.started.clone()),
            descendants: Default::default(),
        },
    );
    let signal = nix::sys::signal::Signal::SIGTERM;
    let before = super::signal_descendants(pid, signal);
    super::mark_reaped(command);
    let after = super::signal_descendants(pid, signal);
    super::STOPPING_DESCENDANTS.lock().unwrap().remove(&command);
    let _ = child.kill();
    let _ = child.wait();
    assert!(before);
    assert!(!after);
}

#[cfg(unix)]
#[test]
fn only_pids_known_from_a_leftover_record_are_retained() {
    // No process has these PIDs, so no other test uses them.
    let (leftover, listed, raw) = (u32::MAX - 3, u32::MAX - 4, u32::MAX - 5);
    let commands = [leftover, listed, raw].map(super::claim_pid);
    for (command, started) in commands.iter().zip([None, None, Some("x".to_string())]) {
        super::STOPPING_DESCENDANTS.lock().unwrap().insert(
            *command,
            super::Stopping {
                command_started: started,
                descendants: Default::default(),
            },
        );
    }
    let retained = super::retained_pids(&[listed].into());
    for command in commands {
        super::STOPPING_DESCENDANTS.lock().unwrap().remove(&command);
    }
    assert!(retained.contains(&leftover));
    assert!(!retained.contains(&listed));
    assert!(!retained.contains(&raw));
}

#[cfg(unix)]
#[tokio::test]
async fn a_timed_out_hash_command_takes_its_process_group_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    // Ignores SIGTERM and holds neither output pipe.
    let script = format!(
        "(trap '' TERM; exec sleep 30) >/dev/null 2>&1 & echo $! > '{}'; wait",
        pid_file.display()
    );
    let err = super::CmdLineRunner::new("sh")
        .args(["-c", &script])
        .with_timeout(std::time::Duration::from_millis(500))
        .execute_hashes_async(1024)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err}");
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let table = super::process_table().unwrap();
    let alive = table.iter().any(|p| p.pid == pid as u32);
    if alive {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    assert!(!alive);
}

#[cfg(target_os = "linux")]
#[test]
fn only_a_missing_or_hidden_process_counts_as_gone_in_a_scan() {
    let gone = |errno: nix::errno::Errno| {
        super::is_gone_or_hidden(&std::io::Error::from_raw_os_error(errno as i32))
    };
    assert!(gone(nix::errno::Errno::ENOENT));
    assert!(gone(nix::errno::Errno::ESRCH));
    assert!(gone(nix::errno::Errno::EACCES));
    assert!(!gone(nix::errno::Errno::EMFILE));
    assert!(!gone(nix::errno::Errno::ENFILE));
    assert!(!gone(nix::errno::Errno::ENOMEM));
}

#[cfg(unix)]
#[test]
fn a_process_we_may_not_signal_still_counts_as_there() {
    assert!(super::probe_found(Ok(())));
    assert!(super::probe_found(Err(nix::errno::Errno::EPERM)));
    assert!(!super::probe_found(Err(nix::errno::Errno::ESRCH)));
}

/// A script that cannot be run until the returned writer is dropped.
#[cfg(target_os = "linux")]
fn busy_script() -> (tempfile::TempDir, std::path::PathBuf, std::fs::File) {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("busy");
    std::fs::write(&program, "#!/bin/sh\necho ran\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let writer = std::fs::OpenOptions::new()
        .append(true)
        .open(&program)
        .unwrap();
    (dir, program, writer)
}

// A child forked by another job can keep a newly written binary open for
// writing for more than a second. (#17402)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_busy_executable_is_run_once_its_writer_lets_go() {
    let (_dir, program, writer) = busy_script();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        drop(writer);
    });

    let output = super::CmdLineRunner::new(&program)
        .read_isolated(1024)
        .await
        .unwrap();
    release.join().unwrap();
    assert_eq!(output, "ran");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_timeout_ends_the_wait_for_a_busy_executable() {
    let (_dir, program, _writer) = busy_script();
    let started = std::time::Instant::now();
    let err = super::CmdLineRunner::new(&program)
        .with_timeout(std::time::Duration::from_millis(60))
        .execute_async()
        .await
        .unwrap_err();
    assert!(format!("{err:?}").contains("Text file busy"), "{err:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancellation_ends_the_wait_for_a_busy_executable() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (_dir, program, _writer) = busy_script();
    let checks = AtomicUsize::new(0);
    let mut runner = super::CmdLineRunner::new(&program);
    // As if Ctrl-C had signalled the running commands since this one was made.
    runner.sweeps_before = runner.sweeps_before.wrapping_sub(1);
    let err = runner
        // Not before the first attempt, then after the first wait.
        .execute_async_with_cancel_check(|| checks.fetch_add(1, Ordering::SeqCst) > 0)
        .await
        .unwrap_err();
    assert!(
        crate::errors::ProcessError::is_task_interrupted_before_start(&err),
        "{err:?}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_stopped_wait_for_a_busy_executable_says_so() {
    let (_dir, program, _writer) = busy_script();
    let err = super::CmdLineRunner::new(&program)
        .stop_once_registered_if(|| true)
        .execute_async()
        .await
        .unwrap_err();
    assert!(
        crate::errors::ProcessError::is_stopped_before_start(&err),
        "{err:?}"
    );
    let err = format!("{err:?}");
    assert!(err.contains("the run is stopping"), "{err}");
    assert!(!err.contains("Text file busy"), "{err}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stop_waiting_if_ends_only_the_wait() {
    super::CmdLineRunner::new("true")
        .stop_waiting_if(|| true)
        .execute_async()
        .await
        .unwrap();
    let (_dir, program, _writer) = busy_script();
    let err = super::CmdLineRunner::new(&program)
        .stop_waiting_if(|| true)
        .execute_async()
        .await
        .unwrap_err();
    assert!(
        crate::errors::ProcessError::is_stopped_before_start(&err),
        "{err:?}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_capture_still_waiting_at_its_timeout_says_it_timed_out() {
    let (_dir, program, _writer) = busy_script();
    let err = super::CmdLineRunner::new(&program)
        .with_timeout(std::time::Duration::from_millis(100))
        .output_isolated(1024)
        .await
        .unwrap_err();
    assert!(err.to_string().starts_with("timed out after"), "{err:?}");
    assert!(format!("{err:?}").contains("Text file busy"), "{err:?}");
}

/// A busy script, and a stop check that lets go of it and asks to stop only afterwards,
/// as a failure landing between the last check and the start would.
#[cfg(target_os = "linux")]
fn stopped_just_before_starting() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    impl Fn() -> bool + Send + Sync,
) {
    use std::sync::Mutex;

    let (dir, program, writer) = busy_script();
    std::fs::write(&program, "#!/bin/sh\nexec sleep 5\n").unwrap();
    let writer = Mutex::new(Some(writer));
    let stop = move || writer.lock().unwrap().take().is_none();
    (dir, program, stop)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_command_stopped_between_its_wait_and_its_start_is_signalled() {
    let (_dir, program, stop) = stopped_just_before_starting();
    let err = super::CmdLineRunner::new(&program)
        .stop_waiting_if(stop)
        .execute_async()
        .await
        .unwrap_err();
    assert!(
        crate::errors::ProcessError::is_killed_by_signal(&err),
        "{err:?}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_hashed_command_stopped_just_before_starting_reads_as_signalled() {
    let (_dir, program, stop) = stopped_just_before_starting();
    let err = super::CmdLineRunner::new(&program)
        .stop_waiting_if(stop)
        .execute_hashes_async(1024)
        .await
        .unwrap_err();
    assert!(
        crate::errors::ProcessError::is_killed_by_signal(&err),
        "{err:?}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_isolated_capture_stopped_just_before_starting_is_signalled() {
    let (_dir, program, stop) = stopped_just_before_starting();
    let output = super::CmdLineRunner::new(&program)
        .stop_waiting_if(stop)
        .with_timeout(std::time::Duration::from_secs(10))
        .output_isolated(1024)
        .await
        .unwrap();
    assert!(!output.status.success(), "{:?}", output.status);
}

// `with_on_spawn` runs once the process exists and before it is tracked, where a
// busy machine can leave the thread that started it for a while.
#[cfg(unix)]
#[tokio::test]
async fn a_failure_kill_between_a_start_and_its_tracking_is_not_lost() {
    use nix::sys::signal::SIGTERM;

    let err = super::CmdLineRunner::new("sleep")
        .arg("5")
        .with_on_spawn(|| super::CmdLineRunner::kill_unspared(SIGTERM))
        .execute_async()
        .await
        .unwrap_err();
    assert!(
        crate::errors::ProcessError::is_killed_by_signal(&err),
        "{err:?}"
    );
    // A raw command is not tracked, but is stopped all the same.
    let err = super::CmdLineRunner::new("sleep")
        .arg("5")
        .raw(true)
        .with_on_spawn(|| super::CmdLineRunner::kill_unspared(SIGTERM))
        .execute_async()
        .await
        .unwrap_err();
    assert!(
        crate::errors::ProcessError::is_killed_by_signal(&err),
        "{err:?}"
    );
    // Cleanup that a failure must not cut short still runs to its end.
    super::CmdLineRunner::new("sleep")
        .arg("0.1")
        .spare_from_failure_kill(true)
        .with_on_spawn(|| super::CmdLineRunner::kill_unspared(SIGTERM))
        .execute_async()
        .await
        .unwrap();
    // One that starts after the sweep is not affected by it.
    super::CmdLineRunner::new("sleep")
        .arg("0.1")
        .execute_async()
        .await
        .unwrap();
}

// macOS makes a pipe close-on-exec only after creating it. A command forked in
// between kept the pipe open, and whoever read the pipe waited for that command.
#[cfg(target_os = "macos")]
#[test]
fn a_command_does_not_inherit_a_pipe_that_is_still_being_set_up() {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    use std::os::fd::AsRawFd;

    let guard = super::spawn_guard();
    let (_reader, writer) = nix::unistd::pipe().unwrap();
    let fd = writer.as_raw_fd();
    let command = std::thread::spawn(move || {
        super::CmdLineRunner::new("/bin/sh")
            .args(["-c", &format!("! {{ true >&{fd}; }} 2>/dev/null")])
            .execute()
    });
    // Long enough for the command to be forked now, if nothing holds it back.
    std::thread::sleep(std::time::Duration::from_millis(200));
    fcntl(&writer, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).unwrap();
    drop(guard);
    command
        .join()
        .unwrap()
        .expect("the command inherited the pipe");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_sweep_ends_the_wait_unless_the_command_is_spared() {
    let (_dir, program, _writer) = busy_script();
    for spared in [false, true] {
        let mut runner = super::CmdLineRunner::new(&program)
            .spare_from_failure_kill(spared)
            .with_timeout(std::time::Duration::from_millis(100));
        runner.sweeps_before = runner.sweeps_before.wrapping_sub(1);
        let err = format!("{:?}", runner.execute_async().await.unwrap_err());
        // Cleanup keeps waiting, here until its timeout.
        assert_eq!(err.contains("Text file busy"), spared, "{err}");
        assert_eq!(err.contains("the run is stopping"), !spared, "{err}");
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_wait_for_a_busy_executable_counts_against_an_isolated_timeout() {
    let (_dir, program, writer) = busy_script();
    std::fs::write(&program, "#!/bin/sh\nsleep 0.4\n").unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(250));
        drop(writer);
    });

    // Long enough for the wait or the script, but not for both.
    let err = super::CmdLineRunner::new(&program)
        .with_timeout(std::time::Duration::from_millis(600))
        .read_isolated(1024)
        .await
        .unwrap_err();
    release.join().unwrap();
    assert!(err.to_string().contains("timed out"), "{err:?}");
}

#[cfg(unix)]
#[test]
fn a_busy_executable_is_given_up_on_after_about_ten_seconds() {
    let busy = std::io::Error::from_raw_os_error(nix::errno::Errno::ETXTBSY as i32);
    let mut retry = super::BusyRetry::new(None);
    let waited: std::time::Duration = std::iter::from_fn(|| retry.delay(&busy)).sum();
    assert_eq!(waited, std::time::Duration::from_millis(10_250));

    let missing = std::io::Error::from_raw_os_error(nix::errno::Errno::ENOENT as i32);
    assert_eq!(super::BusyRetry::new(None).delay(&missing), None);
    let expired = super::BusyRetry::new(Some(std::time::Duration::ZERO)).delay(&busy);
    assert_eq!(expired, None);
}

#[test]
fn a_command_does_not_inherit_overruled_certificates() {
    const NIX: &str = crate::env::NIX_SSL_CERT_FILE;
    let mut vars = crate::testing::EnvVarGuard::new();
    let ours = crate::env::NIX_CERTIFICATES.to_str().unwrap();
    vars.set(NIX, ours)
        .remove("SSL_CERT_FILE")
        .remove("SSL_CERT_DIR");
    let own = ("SSL_CERT_FILE", "/own.pem");
    let new = || super::CmdLineRunner::new("true");
    let removes = |cmd: super::CmdLineRunner| {
        let mut set = cmd.cmd.as_std().get_envs();
        set.any(|(key, value)| key == NIX && value.is_none())
    };
    assert_eq!(removes(new().envs([own])), cfg!(target_os = "macos"));
    assert!(!removes(new().envs([("OTHER", "1")])));
    // Decided for this command.
    assert!(!removes(new().envs([own, (NIX, ours)])));
    assert!(!removes(new().env_clear().envs([own])));
}

/// The search done before a child starts finds the file `execvp` finds in it.
#[cfg(unix)]
#[test]
fn find_on_path_finds_what_a_child_would_run() {
    use super::{command_on_path, find_on_path};
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    let write = |path: &str, mode: u32| {
        let file = cwd.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        // The missing first line is on purpose: `execvp` hands such a file to `sh`.
        std::fs::write(&file, format!("echo {path}\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    write("plain/tool", 0o644);
    std::fs::create_dir_all(cwd.join("dir/tool")).unwrap();
    write("broken/tool", 0o755);
    std::fs::write(cwd.join("broken/tool"), "#! /nonexistent/sh -e\n").unwrap();
    write("good/tool", 0o755);
    write("later/tool", 0o755);
    let absolute = |dir: &str| cwd.join(dir).display().to_string();
    for (path, expected) in [
        (
            [
                absolute("none"),
                absolute("plain"),
                absolute("dir"),
                absolute("broken"),
                absolute("good"),
                absolute("later"),
            ]
            .join(":"),
            Some("good/tool"),
        ),
        // Relative to the directory of the child, not to that of mise.
        ("plain:later:good".to_string(), Some("later/tool")),
        (absolute("plain"), None),
    ] {
        let path = std::ffi::OsStr::new(&path);
        let found = find_on_path("tool", path, cwd);
        assert_eq!(found, expected.map(|file| cwd.join(file)), "{path:?}");
        let output = command_on_path("tool", path, cwd)
            .env("PATH", path)
            .current_dir(cwd)
            .output();
        match expected {
            Some(file) => assert_eq!(
                String::from_utf8(output.unwrap().stdout).unwrap().trim(),
                file
            ),
            None => assert!(output.is_err()),
        }
    }
    assert_eq!(
        find_on_path("good/tool", std::ffi::OsStr::new("later"), cwd),
        None
    );
}
