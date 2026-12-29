use std::path::PathBuf;
use std::str::FromStr;
use std::{fmt::Display, sync::Arc};

use crate::args::BackendArg;
use crate::toolset::{ToolRequest, ToolSource};
use crate::ui::style;
use console::style;
use jdx_err::bail;
use xx::regex;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ToolArg {
    pub short: String,
    pub ba: Arc<BackendArg>,
    pub version: Option<String>,
    pub version_type: ToolVersionType,
    pub tvr: Option<ToolRequest>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum ToolVersionType {
    Path(PathBuf),
    Prefix(String),
    Ref(String, String),
    Sub { sub: String, orig_version: String },
    System,
    Version(String),
}

impl FromStr for ToolArg {
    type Err = jdx_err::Error;

    fn from_str(input: &str) -> jdx_err::Result<Self> {
        let (backend_input, version) = split_tool_version(input);

        let ba: Arc<BackendArg> = Arc::new(backend_input.parse()?);
        let version_type = match version.as_ref() {
            Some(version) => version.parse()?,
            None => ToolVersionType::Version(String::from("latest")),
        };
        let tvr = version
            .as_ref()
            .map(|v| ToolRequest::new(ba.clone(), v, ToolSource::Argument))
            .transpose()?;
        let ba = tvr
            .as_ref()
            .map(|request| request.ba().clone())
            .unwrap_or(ba);
        Ok(Self {
            short: ba.short.clone(),
            tvr,
            version: version.map(|v| v.to_string()),
            version_type,
            ba,
        })
    }
}

impl FromStr for ToolVersionType {
    type Err = jdx_err::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        trace!("parsing ToolVersionType from: {}", s);
        Ok(match s.split_once(':') {
            Some((ref_type @ ("ref" | "tag" | "branch" | "rev"), r)) => {
                Self::Ref(ref_type.to_string(), r.to_string())
            }
            Some(("prefix", p)) => Self::Prefix(p.to_string()),
            Some(("path", p)) => Self::Path(PathBuf::from(p)),
            Some((p, v)) if p.starts_with("sub-") => Self::Sub {
                sub: p.split_once('-').unwrap().1.to_string(),
                orig_version: v.to_string(),
            },
            Some((p, _)) => bail!("invalid prefix: {}", style::ered(p)),
            None if s == "system" => Self::System,
            None => Self::Version(s.to_string()),
        })
    }
}

impl Display for ToolVersionType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Path(p) => write!(f, "path:{}", p.to_string_lossy()),
            Self::Prefix(p) => write!(f, "prefix:{p}"),
            Self::Ref(rt, r) => write!(f, "{rt}:{r}"),
            Self::Sub { sub, orig_version } => write!(f, "sub-{sub}:{orig_version}"),
            Self::System => write!(f, "system"),
            Self::Version(v) => write!(f, "{v}"),
        }
    }
}

impl ToolArg {
    /// this handles the case where the user typed in:
    /// mise local node 20.0.0
    /// instead of
    /// mise local node@20.0.0
    ///
    /// We can detect this, and we know what they meant, so make it work the way
    /// they expected.
    pub fn double_tool_condition(tools: &[ToolArg]) -> jdx_err::Result<Vec<ToolArg>> {
        let mut tools = tools.to_vec();
        if tools.len() == 2 {
            let re = regex!(r"^\d+(\.\d+)*$");
            let a = tools[0].clone();
            let b = tools[1].clone();
            if a.tvr.is_none() && b.tvr.is_none() && re.is_match(&b.ba.tool_name) {
                tools[1].short = a.short.clone();
                tools[1].tvr = Some(ToolRequest::new(
                    a.ba.clone(),
                    &b.ba.tool_name,
                    ToolSource::Argument,
                )?);
                tools[1].ba = tools[1].tvr.as_ref().unwrap().ba().clone();
                tools[1].version_type = b.ba.tool_name.parse()?;
                tools[1].version = Some(b.ba.tool_name.clone());
                tools.remove(0);
            }
        }
        Ok(tools)
    }

    /// A tool and its version from separate parts, as a task declares one. An
    /// npm tarball URL is the whole tool name, `@` included, so its version
    /// cannot be joined on and split off again.
    pub fn from_parts(tool: &str, version: &str) -> jdx_err::Result<Self> {
        let tarball = tool
            .strip_prefix("npm:")
            .is_some_and(|rest| rest.starts_with("https://") || rest.starts_with("http://"));
        if tarball {
            // `with_version` unwraps, and a task can declare any string here.
            let arg: Self = tool.parse()?;
            let request = ToolRequest::new(arg.ba.clone(), version, ToolSource::Argument)?;
            Ok(Self {
                ba: request.ba().clone(),
                tvr: Some(request),
                version: Some(version.into()),
                version_type: version.parse()?,
                ..arg
            })
        } else {
            format!("{tool}@{version}").parse()
        }
    }

    pub fn with_version(self, version: &str) -> Self {
        let request = ToolRequest::new(self.ba.clone(), version, ToolSource::Argument).unwrap();
        Self {
            ba: request.ba().clone(),
            tvr: Some(request),
            version: Some(version.into()),
            version_type: version.parse().unwrap(),
            ..self
        }
    }

    pub fn style(&self) -> String {
        let version = self
            .tvr
            .as_ref()
            .map(|t| t.version())
            .unwrap_or(String::from("latest"));
        format!(
            "{}{}",
            style(&self.short).blue().for_stderr(),
            style(&format!("@{version}")).for_stderr()
        )
    }
}

impl Display for ToolArg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.tvr {
            Some(tvr) => write!(f, "{tvr}"),
            _ => write!(f, "{}", self.ba.tool_name),
        }
    }
}

/// Splits `TOOL@VERSION` into the tool and its version, the way `mise use` reads
/// its arguments: scoped npm names, URLs with userinfo and inline options keep
/// their own `@`.
pub fn split_tool_version(s: &str) -> (&str, Option<&str>) {
    // An identity or URL in inline options may contain '@'. Only a separator
    // after the closing bracket starts a version; scoped package names still
    // follow the ordinary rules below.
    if let Some((name, _, suffix)) = super::backend_arg::split_bracketed_opts_with_suffix(s)
        && split_tool_version(name) == (name, None)
    {
        if suffix.is_empty() {
            return (s, None);
        }
        if let Some(version) = suffix.strip_prefix('@') {
            return (
                &s[..s.len() - suffix.len()],
                (!version.is_empty()).then_some(version),
            );
        }
    }

    // An npm tarball URL is the whole tool name: its path may hold '@' (a
    // scope, or a `@ref` like pkg.pr.new's `…/pkg@343`), and it has no versions
    // to choose from.
    if s.strip_prefix("npm:")
        .is_some_and(|rest| rest.starts_with("https://") || rest.starts_with("http://"))
    {
        return (s, None);
    }

    let Some((left, right)) = s.split_once('@') else {
        return (s, None);
    };

    // A URL's userinfo ("git+ssh://git@github.com/...") is part of the tool
    // name, so the next '@' after it starts the version.
    if let Some(scheme_end) = left.find("://")
        && !left[scheme_end + 3..].contains('/')
    {
        return match right.split_once('@') {
            Some((url_rest, version)) => (
                &s[..left.len() + 1 + url_rest.len()],
                (!version.is_empty()).then_some(version),
            ),
            None => (s, None),
        };
    }

    if left.is_empty() {
        // Scoped package name starting with '@' (e.g., "@anthropic-ai/claude-code")
        // The first '@' is part of the name, not a version separator
        // Look for a second '@' to separate name from version
        return right
            .split_once('@')
            .map(|(name, version)| {
                (
                    &s[..name.len() + 1],
                    if version.is_empty() {
                        None
                    } else {
                        Some(version)
                    },
                )
            })
            .unwrap_or((s, None));
    }

    if left.ends_with(':') {
        // Backend format: try to find version in the remaining part
        return right
            .split_once('@')
            .map(|(tool, version)| {
                (
                    &s[..left.len() + tool.len() + 1],
                    if version.is_empty() {
                        None
                    } else {
                        Some(version)
                    },
                )
            })
            .unwrap_or((s, None));
    }

    // Simple "tool@version" format
    (left, if right.is_empty() { None } else { Some(right) })
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use crate::config::Config;

    use super::*;

    #[tokio::test]
    async fn test_tool_arg() {
        let _config = Config::get().await.unwrap();
        let tool = ToolArg::from_str("node").unwrap();
        assert_eq!(
            tool,
            ToolArg {
                short: "node".into(),
                ba: Arc::new("node".into()),
                version: None,
                version_type: ToolVersionType::Version("latest".into()),
                tvr: None,
            }
        );
    }

    #[tokio::test]
    async fn test_tool_arg_with_version() {
        let _config = Config::get().await.unwrap();
        let tool = ToolArg::from_str("node@20").unwrap();
        assert_eq!(
            tool,
            ToolArg {
                short: "node".into(),
                ba: Arc::new("node".into()),
                version: Some("20".into()),
                version_type: ToolVersionType::Version("20".into()),
                tvr: Some(
                    ToolRequest::new(Arc::new("node".into()), "20", ToolSource::Argument).unwrap()
                ),
            }
        );
    }

    #[tokio::test]
    async fn test_tool_arg_with_version_and_alias() {
        let _config = Config::get().await.unwrap();
        let tool = ToolArg::from_str("nodejs@lts").unwrap();
        assert_eq!(
            tool,
            ToolArg {
                short: "node".into(),
                ba: Arc::new("node".into()),
                version: Some("lts".into()),
                version_type: ToolVersionType::Version("lts".into()),
                tvr: Some(
                    ToolRequest::new(Arc::new("node".into()), "lts", ToolSource::Argument).unwrap()
                ),
            }
        );
    }

    #[tokio::test]
    async fn test_tool_arg_from_parts_keeps_tarball_url_whole() {
        let _config = Config::get().await.unwrap();
        let url = "npm:https://pkg.pr.new/kjanat/actionlint/@kjanat/actionlint@343";
        let arg = ToolArg::from_parts(url, "latest").unwrap();
        assert_eq!(arg.ba.tool_name, url.strip_prefix("npm:").unwrap());
        assert_eq!(arg.version.as_deref(), Some("latest"));
        // an invalid version is an error, not a panic
        assert!(ToolArg::from_parts(url, "bad:123").is_err());
        // and the same URL parsed as an argument is one whole tool name
        let parsed = ToolArg::from_str(url).unwrap();
        assert_eq!(parsed.ba.tool_name, url.strip_prefix("npm:").unwrap());
        assert_eq!(parsed.version, None);
        let arg = ToolArg::from_parts("erlang", "27.2").unwrap();
        assert_eq!(arg.ba.tool_name, "erlang");
        assert_eq!(arg.version.as_deref(), Some("27.2"));
    }

    #[tokio::test]
    async fn test_tool_arg_parse_input() {
        let _config = Config::get().await.unwrap();
        let t = |input: &str, f: &str, v: Option<&str>| {
            let (backend, version) = split_tool_version(input);
            assert_eq!(backend, f);
            assert_eq!(version, v);
        };
        t("erlang", "erlang", None);
        t("erlang@", "erlang", None);
        t("erlang@27.2", "erlang", Some("27.2"));
        t("npm:@antfu/ni", "npm:@antfu/ni", None);
        t("npm:@antfu/ni@", "npm:@antfu/ni", None);
        t("npm:@antfu/ni@1.0.0", "npm:@antfu/ni", Some("1.0.0"));
        t("npm:@antfu/ni@1.0.0@1", "npm:@antfu/ni", Some("1.0.0@1"));
        t("npm:", "npm:", None);
        t("npm:prettier", "npm:prettier", None);
        t("npm:prettier@1.0.0", "npm:prettier", Some("1.0.0"));
        // an npm tarball URL keeps every '@' in its path
        let tarball = "npm:https://pkg.pr.new/kjanat/actionlint/@kjanat/actionlint@343";
        t(tarball, tarball, None);
        t("npm:https://h/p/tool.tgz", "npm:https://h/p/tool.tgz", None);
        // a trailing ref is part of the URL, never a version
        let latest = format!("{tarball}@latest");
        t(&latest, &latest, None);
        // URL userinfo is part of the name, not a version separator
        let ssh = "pypi:git+ssh://git@github.com/psf/black.git";
        t(ssh, ssh, None);
        t(&format!("{ssh}@"), ssh, None);
        t(&format!("{ssh}@24.2.0"), ssh, Some("24.2.0"));
        t(
            &format!("{ssh}@ref:branch@name"),
            ssh,
            Some("ref:branch@name"),
        );
        t(
            "pipx:git+ssh://git@example.com",
            "pipx:git+ssh://git@example.com",
            None,
        );
        t(
            "pipx:git+ssh://git@example.com@v1",
            "pipx:git+ssh://git@example.com",
            Some("v1"),
        );
        t(
            "pypi:git+https://github.com/psf/black.git@24.2.0",
            "pypi:git+https://github.com/psf/black.git",
            Some("24.2.0"),
        );
        t("node@path:///tmp/node", "node", Some("path:///tmp/node"));
        t(
            "github:BurntSushi/ripgrep[bin=rg]",
            "github:BurntSushi/ripgrep[bin=rg]",
            None,
        );
        t(
            "github:BurntSushi/ripgrep[bin=rg,match=musl]",
            "github:BurntSushi/ripgrep[bin=rg,match=musl]",
            None,
        );
        t(
            "github:BurntSushi/ripgrep[bin=rg,match=musl]@1.0.0",
            "github:BurntSushi/ripgrep[bin=rg,match=musl]",
            Some("1.0.0"),
        );
        // Scoped package names without backend prefix
        t(
            "@anthropic-ai/claude-code",
            "@anthropic-ai/claude-code",
            None,
        );
        t("@biomejs/biome", "@biomejs/biome", None);
        t("@biomejs/biome@latest", "@biomejs/biome", Some("latest"));
        t("@biomejs/biome@1.0.0", "@biomejs/biome", Some("1.0.0"));
        t("@biomejs/biome@", "@biomejs/biome", None);
        for backend in [
            "packslip:packslip.dev[identity_prefix=https://github.com/jdx/packslip/.github/workflows/release.yml@,list_identity_prefix=https://github.com/jdx/packslip/.github/workflows/packslip-releases.yml@]",
            "npm:@scope/tool[registry=https://user@example.com]",
            "@scope/tool[registry=https://user@example.com]",
            "http:tool[url='https://example.com/a]@b']",
            r#"http:tool[values=["a@b", "c[d]"]]"#,
        ] {
            t(backend, backend, None);
            t(&format!("{backend}@"), backend, None);
            t(&format!("{backend}@1.0.0"), backend, Some("1.0.0"));
            t(
                &format!("{backend}@path:/tmp/[tool]"),
                backend,
                Some("path:/tmp/[tool]"),
            );
            t(
                &format!("{backend}@ref:branch@name"),
                backend,
                Some("ref:branch@name"),
            );
        }
    }
}
