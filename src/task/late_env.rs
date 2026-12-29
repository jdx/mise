//! Task env values that read `{{ secrets.X }}`, which render when the task is spawned rather than
//! when its env resolves.

use super::Task;
use crate::config::env_directive::EnvDirective;
use jdx_err::{Result, bail, err};
use std::path::{Path, PathBuf};

impl Task {
    /// Records the task's own `env` values that use `{{ secrets.X }}`. Called where a task is
    /// loaded, before anything is appended to its env, so only the task's own directives are
    /// recorded. A value that mixes a reference with other template syntax is an error (T3).
    pub(crate) fn record_late_secret_env(&mut self, file: &Path) -> Result<()> {
        use crate::secrets::template;
        self.late_secret_env.retain(|l| l.overlay);
        let mut late = vec![];
        for directive in &self.env.0 {
            if let EnvDirective::Val(key, value, _) = directive
                && template::has_secret_ref(value)
            {
                let refs = template::secret_refs(value)
                    .map_err(|_| err!("{}", template::mixed_message(&self.name, key)))?;
                if template::dollar_before_ref(value) {
                    bail!(
                        "{}",
                        template::dollar_before_ref_message(&self.name, key, value)
                    );
                }
                late.push(crate::secrets::LateSecretEnv {
                    key: key.clone(),
                    template: value.clone(),
                    refs,
                    file: file.to_path_buf(),
                    overlay: false,
                });
            }
        }
        late.extend(std::mem::take(&mut self.late_secret_env));
        self.late_secret_env = late;
        Ok(())
    }

    /// Env directives in resolution order, without the values rendered at spawn. See
    /// [`Self::plan_late_env`].
    pub(crate) fn render_env_directives(&self) -> Vec<(EnvDirective, PathBuf)> {
        self.plan_late_env().0
    }

    /// The recorded `{{ secrets.X }}` values that still apply: the ones no later directive
    /// for the same key overrides.
    pub(crate) fn live_late_secret_env(&self) -> Vec<&crate::secrets::LateSecretEnv> {
        self.plan_late_env().1
    }

    /// Resolves env precedence for values rendered at spawn. Directives are applied in the
    /// order the env resolves in: inherited env, the task's own env (template entries first,
    /// dependency env last), then the overlay's. A recorded value is matched by key and text,
    /// once each, within the task's own env or within the overlay's, so identical text that
    /// arrived through dependency or run-entry env is not recorded and still fails as an
    /// undefined Tera variable.
    ///
    /// A recorded value is a writer like `Val`, `Age` and `Rm`. If it is the last writer for
    /// its key, every earlier directive for the key is dropped, and so is every `default` and
    /// `required`, which it satisfies. If a later writer follows, that directive stays and the
    /// recorded value is dropped from the live set: it is never granted, rendered or fetched.
    /// Directives that do not name their key (`_.file`, `_.source`, ...) are left alone.
    pub(crate) fn plan_late_env(
        &self,
    ) -> (
        Vec<(EnvDirective, PathBuf)>,
        Vec<&crate::secrets::LateSecretEnv>,
    ) {
        use mise_util::env::env_key_eq;
        let mut own = self.late_matcher(false);
        let mut overlay = self.late_matcher(true);
        let mut items: Vec<(&EnvDirective, PathBuf, Option<usize>)> = vec![];
        for d in &self.inherited_env.0 {
            items.push((d, self.config_source.clone(), None));
        }
        for d in &self.env.0 {
            items.push((d, self.config_source.clone(), own(d)));
        }
        for (d, source) in &self.overlay_env {
            items.push((d, source.clone(), overlay(d)));
        }
        fn writes(d: &EnvDirective) -> Option<&str> {
            match d {
                EnvDirective::Val(k, ..) | EnvDirective::Rm(k, _) => Some(k.as_str()),
                EnvDirective::Age { key, .. } => Some(key.as_str()),
                _ => None,
            }
        }
        let late_key = |i: usize| self.late_secret_env[i].key.as_str();
        // a recorded value is live when no later item writes its key
        let live_at: Vec<Option<usize>> = items
            .iter()
            .enumerate()
            .map(|(at, (_, _, late))| {
                let i = (*late)?;
                let key = late_key(i);
                let overridden = items[at + 1..].iter().any(|(d, _, l)| {
                    l.map_or_else(
                        || writes(d).is_some_and(|k| env_key_eq(k, key)),
                        |j| env_key_eq(late_key(j), key),
                    )
                });
                (!overridden).then_some(i)
            })
            .collect();
        let live_keys: Vec<&str> = live_at.iter().flatten().map(|i| late_key(*i)).collect();
        let mut directives = vec![];
        for (at, (d, source, late)) in items.iter().enumerate() {
            if late.is_some() {
                continue;
            }
            let covered = |key: &str| live_keys.iter().any(|k| env_key_eq(k, key));
            let drop = match d {
                EnvDirective::Default(k, ..) | EnvDirective::Required(k, _) => covered(k),
                other => writes(other).is_some_and(|k| {
                    // a live composite later in the list takes the key over
                    live_at[at + 1..]
                        .iter()
                        .flatten()
                        .any(|i| env_key_eq(late_key(*i), k))
                }),
            };
            if !drop {
                directives.push(((*d).clone(), source.clone()));
            }
        }
        let live = live_at
            .into_iter()
            .flatten()
            .map(|i| &self.late_secret_env[i])
            .collect();
        (directives, live)
    }

    fn late_matcher(&self, overlay: bool) -> impl FnMut(&EnvDirective) -> Option<usize> + use<'_> {
        self.late_matcher_with(overlay, mise_util::env::env_key_eq)
    }

    /// `eq` compares env names, so a test can run the case-insensitive (Windows) rule anywhere.
    fn late_matcher_with(
        &self,
        overlay: bool,
        eq: fn(&str, &str) -> bool,
    ) -> impl FnMut(&EnvDirective) -> Option<usize> + use<'_> {
        let mut remaining: Vec<(usize, &str, &str)> = self
            .late_secret_env
            .iter()
            .enumerate()
            .filter(|(_, l)| l.overlay == overlay)
            .map(|(i, l)| (i, l.key.as_str(), l.template.as_str()))
            .collect();
        move |directive| {
            let EnvDirective::Val(key, value, _) = directive else {
                return None;
            };
            let at = remaining
                .iter()
                .position(|(_, k, v)| eq(k, key) && *v == value.as_str())?;
            Some(remaining.remove(at).0)
        }
    }

    /// Every text in the task's env that could read another env var through a template:
    /// values and defaults under their key, and path-like directives under `_.file`,
    /// `_.path` and `_.source`.
    pub(crate) fn non_late_env_texts(&self) -> Vec<(String, String)> {
        self.render_env_directives()
            .into_iter()
            .flat_map(|(d, _)| match d {
                EnvDirective::Val(k, v, _) | EnvDirective::Default(k, v, _) => vec![(k, v)],
                EnvDirective::File(p, _) => vec![("_.file".to_string(), p)],
                EnvDirective::FileGroup(paths, _) => paths
                    .into_iter()
                    .map(|p| ("_.file".to_string(), p))
                    .collect(),
                EnvDirective::Path(p, _) => vec![("_.path".to_string(), p)],
                EnvDirective::Source(p, _) => vec![("_.source".to_string(), p)],
                EnvDirective::PythonVenv { path, .. } => vec![("_.python.venv".to_string(), path)],
                _ => vec![],
            })
            .collect()
    }

    /// The keys the task asks for: `secrets = [...]`, then the ones its env values name.
    pub fn secret_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .secrets
            .as_ref()
            .map(|s| s.names().to_vec())
            .unwrap_or_default();
        for late in self.live_late_secret_env() {
            for name in &late.refs {
                if !names.iter().any(|n| n == name.as_str()) {
                    names.push(name.to_string());
                }
            }
        }
        names
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use std::path::Path;

    use crate::task::Task;

    use pretty_assertions::assert_eq;

    fn late_task(env: &str) -> Task {
        let body = format!("[tasks.m]\nrun = 'true'\n{env}\n");
        let mut tasks: BTreeMap<String, crate::task::TaskDecl> =
            toml::from_str::<toml::Table>(&body).unwrap()["tasks"]
                .clone()
                .try_into()
                .unwrap();
        let mut task = Task::from_decl(tasks.remove("m").unwrap());
        task.name = "m".into();
        task.record_late_secret_env(Path::new("/p/mise.toml"))
            .unwrap();
        task
    }

    fn val(key: &str, value: &str) -> crate::config::env_directive::EnvDirective {
        crate::config::env_directive::EnvDirective::Val(
            key.into(),
            value.into(),
            Default::default(),
        )
    }

    #[test]
    fn env_references_extend_the_grant_and_are_deferred() {
        let task = late_task(
            "env.PGURL = 'p://{{ secrets.DB_PASSWORD }}@{{secrets.HOST}}'\nenv.PLAIN = 'x'",
        );
        assert_eq!(task.late_secret_env.len(), 1);
        assert_eq!(task.secret_names(), ["DB_PASSWORD", "HOST"]);
        let (grant, problems) = crate::secrets::grant_for_task(&task);
        assert!(problems.is_empty());
        assert_eq!(grant.keys.len(), 2);
        assert!(grant.exported_keys().next().is_none());
        assert_eq!(
            grant.granted_by(&crate::secrets::SecretName::new("HOST").unwrap()),
            "{{ secrets.HOST }} in env.PGURL"
        );
        // the late directive is not resolved with the rest of the env
        let keys: Vec<_> = task
            .render_env_directives()
            .into_iter()
            .map(|(d, _)| format!("{d:?}"))
            .collect();
        assert_eq!(keys.len(), 1);
        assert!(keys[0].contains("PLAIN") && !keys.join("").contains("secrets"));
    }

    #[test]
    fn dependency_env_with_identical_text_is_not_late() {
        let text = "{{ secrets.DB_PASSWORD }}";
        let task = late_task(&format!("env.PGURL = '{text}'"));
        // env that arrives later is never recorded, however it is spelled
        let dep = task.with_dependency_env(&[val("PGURL", text)]);
        assert_eq!(dep.late_secret_env.len(), 1);
        let remaining = dep.render_env_directives();
        assert_eq!(remaining.len(), 1, "the dependency's copy still resolves");
        assert!(crate::secrets::grant_for_task(&dep).0.late.is_empty());
        // inherited env comes first, so the task's own composite overrides it
        let inherited = task.derive_env(&[val("PGURL", text)]);
        assert!(inherited.render_env_directives().is_empty());
        assert_eq!(crate::secrets::grant_for_task(&inherited).0.late.len(), 1);
        // and a task with only dependency env records nothing
        let plain = Task::default().with_dependency_env(&[val("PGURL", text)]);
        assert!(plain.late_secret_env.is_empty());
        assert_eq!(plain.render_env_directives().len(), 1);
    }

    #[test]
    fn late_values_match_env_names_by_the_platform_rule() {
        let task = late_task("env.PGURL = 'p://{{ secrets.DB_PASSWORD }}@h'");
        let text = "p://{{ secrets.DB_PASSWORD }}@h";
        // the case-insensitive rule (Windows) matches a differently cased name
        let mut insensitive = task.late_matcher_with(false, |a, b| a.eq_ignore_ascii_case(b));
        assert_eq!(insensitive(&val("pgurl", text)), Some(0));
        // the exact rule (Unix) does not
        let mut exact = task.late_matcher_with(false, |a, b| a == b);
        assert_eq!(exact(&val("pgurl", text)), None);
        assert_eq!(exact(&val("PGURL", text)), Some(0));
    }

    #[cfg(windows)]
    #[test]
    fn late_matcher_is_case_insensitive_on_windows() {
        let task = late_task("env.PGURL = 'p://{{ secrets.DB_PASSWORD }}@h'");
        let mut matcher = task.late_matcher(false);
        assert_eq!(
            matcher(&val("pgurl", "p://{{ secrets.DB_PASSWORD }}@h")),
            Some(0)
        );
    }

    #[test]
    fn a_composed_value_follows_env_precedence() {
        use crate::config::config_file::mise_toml::EnvList;
        use crate::config::env_directive::EnvDirective;
        let composite = "env.PGURL = 'postgres://{{ secrets.DB_PASSWORD }}@h'";
        let plain = |directive: EnvDirective| Task {
            name: "m".into(),
            env: EnvList(vec![directive]),
            ..Default::default()
        };
        let check = |task: &Task, directives: usize, late: usize| {
            assert_eq!(task.render_env_directives().len(), directives, "{task:?}");
            assert_eq!(
                crate::secrets::grant_for_task(task).0.late.len(),
                late,
                "{task:?}"
            );
        };
        let base = late_task(composite);
        // a parent's env is inherited first, so the composite overrides it
        check(&base.derive_env(&[val("PGURL", "sqlite://parent")]), 0, 1);
        // a dependency's env is appended after the task's own, so it wins
        let dep = base.with_dependency_env(&[val("PGURL", "sqlite://test")]);
        check(&dep, 1, 0);
        // a plain base, then an overlay composite
        let mut overlaid = plain(val("PGURL", "sqlite://base"));
        overlaid.merge_toml_overlay(late_task(composite));
        check(&overlaid, 0, 1);
        // a composite base, then an overlay plain value
        let mut overlaid = base.clone();
        overlaid.merge_toml_overlay(plain(val("PGURL", "sqlite://over")));
        check(&overlaid, 1, 0);
        // then an overlay that unsets the key: nothing is fetched
        let mut unset = base.clone();
        unset.merge_toml_overlay(plain(EnvDirective::Rm("PGURL".into(), Default::default())));
        check(&unset, 1, 0);
        let (grant, _) = crate::secrets::grant_for_task(&unset);
        assert!(grant.keys.is_empty());
        // an overlay default is satisfied by the composite
        let mut defaulted = base.clone();
        defaulted.merge_toml_overlay(plain(EnvDirective::Default(
            "PGURL".into(),
            "x".into(),
            Default::default(),
        )));
        check(&defaulted, 0, 1);
        // a template's env goes ahead of the task's own
        let template: crate::task::TaskTemplate =
            toml::from_str("env.PGURL = 'postgres://localhost/dev'").unwrap();
        let mut extended = base.clone();
        extended.merge_extended_template(&template);
        check(&extended, 0, 1);
    }

    #[test]
    fn a_dollar_before_a_reference_fails_to_load() {
        let mut task = Task {
            name: "m".into(),
            env: crate::config::config_file::mise_toml::EnvList(vec![val("A", "${{ secrets.B }}")]),
            ..Default::default()
        };
        let err = task.record_late_secret_env(Path::new("/p")).unwrap_err();
        assert!(
            err.to_string()
                .contains("task m: env.A has ${{ secrets.B }}; drop the $"),
            "{err}"
        );
        // other `$` syntax is a spawn-time problem that follows env_shell_expand
        let mut task = Task {
            name: "m".into(),
            env: crate::config::config_file::mise_toml::EnvList(vec![val(
                "A",
                "p://$USER:{{ secrets.B }}@h",
            )]),
            ..Default::default()
        };
        task.record_late_secret_env(Path::new("/p")).unwrap();
    }

    #[test]
    fn mixing_secrets_with_other_syntax_fails_to_load() {
        let mut task = Task {
            name: "m".into(),
            env: crate::config::config_file::mise_toml::EnvList(vec![val(
                "A",
                "{{ secrets.B | upper }}",
            )]),
            ..Default::default()
        };
        let err = task.record_late_secret_env(Path::new("/p")).unwrap_err();
        assert!(err.to_string().contains("task m: env.A mixes"), "{err}");
    }
}
