use jdx_err::Result;

use crate::env;

/// Print the path to mise's cache directory
///
/// Shows the cache directory, which holds version lists and other cached
/// metadata (controlled by `MISE_CACHE_DIR`). Archives that installs use are
/// stored under `MISE_DOWNLOADS_DIR`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    visible_alias = "dir",
    example("mise cache path", help = "Print the cache directory path")
)]
pub(super) struct CachePath {}

impl CachePath {
    pub(super) fn run(self) -> Result<()> {
        miseprintln!("{}", env::MISE_CACHE_DIR.display());
        Ok(())
    }
}
