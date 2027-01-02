use std::time::Duration;

pub fn format_duration(dur: Duration) -> String {
    if dur < Duration::from_millis(1) {
        format!("{dur:.0?}")
    } else if dur < Duration::from_secs(1) {
        format!("{dur:.1?}")
    } else {
        format!("{dur:.2?}")
    }
}

/// Whether `after` is enough above `before`, both in milliseconds, to tell someone:
/// at least two seconds and a quarter. Less is noise.
pub fn is_much_slower(after: u64, before: u64) -> bool {
    after >= before.saturating_add(2_000) && after - before >= before / 4
}

#[test]
fn small_changes_are_noise() {
    assert!(is_much_slower(5_000, 2_000));
    assert!(!is_much_slower(3_000, 2_000), "below two seconds");
    assert!(!is_much_slower(63_000, 60_000), "below a quarter");
}
