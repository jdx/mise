//! A transfer that can finish preparing out of order, then wait for the
//! preceding item before committing. Use stable CLX/1 IDs for those edges.
use super::{
    activity::Activity,
    progress_report::{ProgressIcon, SingleReport},
};
use clx::execution::protocol::{self, Record};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub(crate) struct OrderedTransfer {
    id: String,
    activity: Mutex<Option<Activity>>,
    bytes: Mutex<Bytes>,
}

#[derive(Debug, Default)]
struct Bytes {
    done: u64,
    total: u64,
    sent: Option<Instant>,
}

impl OrderedTransfer {
    pub fn new(label: &str) -> Option<Self> {
        let activity = Activity::start(label, None)?;
        Some(Self {
            id: activity.id().to_owned(),
            activity: Mutex::new(Some(activity)),
            bytes: Mutex::default(),
        })
    }

    fn update(&self, change: impl FnOnce(&mut Bytes)) {
        let mut bytes = self.bytes.lock().unwrap();
        change(&mut bytes);
        if bytes.total == 0
            || bytes.done > bytes.total
            || (bytes.done > 0
                && bytes.done < bytes.total
                && bytes
                    .sent
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(100)))
        {
            return;
        }
        bytes.sent = Some(Instant::now());
        let _ = protocol::send(&Record::Progress {
            id: self.id.clone(),
            done: bytes.done,
            total: bytes.total,
            unit: Some("bytes".into()),
        });
    }
}

impl SingleReport for OrderedTransfer {
    fn activity_id(&self) -> Option<&str> {
        Some(&self.id)
    }
    fn wait_for(&self, previous: &dyn SingleReport) {
        if let Some(on) = previous.activity_id() {
            let _ = protocol::send(&Record::Waiting {
                id: self.id.clone(),
                on: on.into(),
            });
        }
    }
    fn resume(&self) {
        let _ = protocol::send(&Record::Resume {
            id: self.id.clone(),
        });
    }
    fn retrying(&self) {
        self.set_message("retrying".into());
    }
    fn set_message(&self, message: String) {
        if let Some(activity) = self.activity.lock().unwrap().as_ref() {
            activity.message(mise_util::redactions::redact_output(&message).to_string());
        }
    }
    fn set_process_output(&self, _: String) {}
    fn println(&self, message: String) {
        super::multi_progress_report::print_unless_paused(move || {
            safe_eprintln!("{}", mise_util::redactions::redact_output(&message))
        });
    }
    fn set_length(&self, total: u64) {
        self.update(|b| {
            *b = Bytes {
                total,
                ..Default::default()
            }
        });
    }
    fn set_position(&self, done: u64) {
        self.update(|b| b.done = done);
    }
    fn inc(&self, delta: u64) {
        self.update(|b| b.done = b.done.saturating_add(delta));
    }
    fn finish_with_icon(&self, _: String, icon: ProgressIcon) {
        if let Some(activity) = self.activity.lock().unwrap().take() {
            activity.finish(!matches!(icon, ProgressIcon::Error));
        }
    }
    fn abandon(&self) {
        if let Some(activity) = self.activity.lock().unwrap().take() {
            // CLX/1 has two outcomes. As with ProgressIcon::Skipped, close
            // the row without blaming it for another formula's failure.
            activity.message("cancelled".into());
            activity.finish(true);
        }
    }
}
