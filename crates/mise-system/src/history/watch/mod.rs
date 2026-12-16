//! The history watcher: filesystem watches for the tracked set (`plan`),
//! per-file adaptive save scheduling (`schedule`), the report of throttled
//! paths (`noise`), the foreground process (`runtime`), and the notice an
//! operation leaves when it stops that process (`stop`).

pub mod noise;
pub(crate) mod plan;
pub mod runtime;
pub(crate) mod schedule;
pub(crate) mod stop;
