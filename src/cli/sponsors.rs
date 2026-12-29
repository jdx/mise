use jdx_err::Result;

/// Show the companies sponsoring mise and the jdx.dev open source tools
///
/// Prints the list of corporate sponsors supporting mise and links to
/// https://jdx.dev/sponsors.html. For individual Patron-tier supporters, see
/// `mise patrons`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise sponsors", help = "List mise's corporate sponsors")
)]
pub(crate) struct Sponsors;

impl Sponsors {
    pub(crate) fn run(&self) -> Result<()> {
        miseprintln!(
            "mise and the jdx.dev open source tools are sponsored by:\n\n  entire.io - https://entire.io\n  Omacom Foundation - https://omarchy.org/patrons/\n\nView all sponsors: https://jdx.dev/sponsors.html"
        );
        Ok(())
    }
}
