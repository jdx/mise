use crate::Result;
use crate::config::env_directive::{EnvDirectiveContext, EnvResults};
use crate::env;
use crate::env_diff::{EnvDiff, EnvDiffOperation, EnvDiffOptions};
use indexmap::IndexMap;
use std::path::PathBuf;

impl EnvResults {
    pub(super) fn source(
        ctx: &mut EnvDirectiveContext<'_>,
        paths: &mut Vec<(PathBuf, PathBuf)>,
        input: String,
    ) -> Result<IndexMap<PathBuf, IndexMap<String, String>>> {
        // Note: in safe mode `_.source` directives are dropped during env
        // resolution (see EnvResults::resolve), so this is never reached.
        let mut out = IndexMap::new();
        let path = ctx.parse_path_template("_.source", &input)?;
        let s = path.path.to_string_lossy().to_string();
        let orig_path = ctx
            .exec_env
            .get(&*env::PATH_KEY)
            .cloned()
            .unwrap_or_default();
        let mut env_diff_opts = EnvDiffOptions::default();
        env_diff_opts.ignore_keys.shift_remove(&*env::PATH_KEY); // allow modifying PATH
        // A script that global config names outright is the operator's own. A glob, or a template
        // or `$VAR` such as `{{cwd}}/env.sh`, can match scripts in repositories, and elsewhere the
        // contents run on every load, so paranoid mode needs those approved like config.
        let operator_owned = crate::config::is_global_config(ctx.source)
            && !crate::config::is_glob_pattern(&s)
            && !super::is_templated(&input);
        if path.dir.is_some() {
            // A script that starts to match a glob is not in the env cache key.
            ctx.results.has_uncacheable = true;
        }
        for p in ctx.expand_path(&path) {
            if !p.exists() {
                // Nothing to run until it is there.
                ctx.results.watch_files.push(p);
                continue;
            }
            if !operator_owned
                && !crate::config::config_file::env_file_trust_check_from(&p, Some(ctx.source))?
            {
                // Trusting the file later changes nothing the cache key sees.
                ctx.results.has_uncacheable = true;
                continue;
            }
            let env = out.entry(p.clone()).or_insert_with(IndexMap::new);
            let env_diff = EnvDiff::from_bash_script(
                &p,
                ctx.config_root,
                ctx.exec_env.clone(),
                &env_diff_opts,
            )?;
            if !p.exists() {
                // It removed itself, so the next load does not run it.
                ctx.results.has_uncacheable = true;
            }
            for p in env_diff.to_patches() {
                match p {
                    EnvDiffOperation::Add(k, v) | EnvDiffOperation::Change(k, v) => {
                        if k == *env::PATH_KEY {
                            // `_.source` intentionally supports PATH prepends only. Preserving the
                            // original PATH as an exact suffix lets mise represent the additions in
                            // env_paths, where activation ordering and cleanup are managed. General
                            // PATH edits cannot be reproduced safely by that model.
                            if let Some(new_path) = v.strip_suffix(&orig_path) {
                                for p in env::split_paths(new_path) {
                                    if p.as_os_str().is_empty() {
                                        continue;
                                    }
                                    paths.push((p, ctx.source.to_path_buf()));
                                }
                            }
                        } else {
                            ctx.results.env_remove.remove(&k);
                            env.insert(k.clone(), v.clone());
                        }
                    }
                    EnvDiffOperation::Remove(k) => {
                        env.shift_remove(&k);
                        ctx.results.env_remove.insert(k);
                    }
                }
            }
        }
        Ok(out)
    }
}
