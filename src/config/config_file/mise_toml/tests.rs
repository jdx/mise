use std::collections::BTreeSet;
use std::sync::Arc;

use indoc::{formatdoc, indoc};
use insta::{assert_debug_snapshot, assert_snapshot};

use crate::config::env_directive::{AgeFormat, EnvValue};
use crate::dirs;
use crate::file;
use crate::task::Silent;
use crate::test::replace_path;
use crate::toolset::{CoreToolOptions, ToolRequest};
use crate::{config::Config, dirs::CWD};
use mise_config::packages::PackageTomlConfig;
use serde::Deserialize;

use super::deferred::{Deferred, scan_template, shield_version_expressions};
use super::env_edit::load_env;
use super::load::is_safe_config_body;
use super::unlent_templates::{
    PLATFORM_TABLES, drop_unlent_templates, drop_unverified_platform_urls, drops_unverified_url,
    flat_platform_option, keep_lent_parts,
};
use super::*;

mod bootstrap;
mod deferred;
mod edit;
mod env_edit;
mod load;
mod template;
mod unlent_templates;
mod write_tools;

fn parse(s: String) -> MiseToml {
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(&p, s).unwrap();
    let cfg = MiseToml::from_file(&p).unwrap();
    file::remove_file(&p).unwrap();

    cfg
}

fn parse_env(toml: String) -> String {
    parse(toml).env_entries().unwrap().into_iter().join("\n")
}

fn parse_error(toml: &str) -> String {
    #[derive(Debug, Deserialize)]
    struct TestConfig {
        #[allow(dead_code)]
        env: EnvList,
    }

    toml::from_str::<TestConfig>(toml).unwrap_err().to_string()
}
