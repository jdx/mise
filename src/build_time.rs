use jiff::ZonedDateTime;
use std::sync::LazyLock as Lazy;

// `built` emits public constants because it also supports library crates. This
// module is private to the mise binary, so those generated visibilities cannot
// be narrowed at the source.
#[allow(unreachable_pub)]
pub mod built_info {
    include!(concat!(env!("OUT_DIR"), "/built.rs"));
}

pub static BUILD_TIME: Lazy<ZonedDateTime> =
    Lazy::new(|| jiff::fmt::rfc2822::parse(built_info::BUILT_TIME_UTC).unwrap());

pub static TARGET: &str = built_info::TARGET;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_time_prints_in_utc() {
        let printed = BUILD_TIME.strftime("%Y-%m-%d %H:%M:%S %:z").to_string();
        assert_eq!(printed.len(), "2026-12-14 12:00:00 +00:00".len());
        assert!(printed.ends_with(" +00:00"), "{printed}");
    }
}
