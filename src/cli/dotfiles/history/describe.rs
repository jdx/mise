use jdx_err::Result;

use crate::system::history::checkpoint::annotate;
use crate::system::history::store::{Annotation, DescriptionSource};

/// Set the description of a checkpoint
#[derive(Debug, usage_rs::Args)]
#[usage(example(
    "mise dot history describe latest \"before the theme change\"",
    help = "Describe the newest checkpoint"
))]
pub(crate) struct HistoryDescribe {
    /// Numeric checkpoint ID, `latest`, `latest~N`, or `commit:<sha>`
    #[usage(value_name = "REF")]
    reference: String,

    /// The new description
    #[usage(value_name = "TEXT")]
    text: String,
}

impl HistoryDescribe {
    pub(crate) async fn run(self) -> Result<()> {
        let (store, _tracked, entries) = super::open().await?;
        let entry = super::resolve(&self.reference, &entries, None)?;
        let annotation = Annotation {
            description: Some(self.text.trim().to_string()),
            description_source: Some(DescriptionSource::User),
            labels: None,
            updated_at: crate::system::history::store::now_rfc3339(),
        };
        annotate(&store, &entry, annotation)?;
        info!("history: checkpoint {} described", entry.id);
        Ok(())
    }
}
