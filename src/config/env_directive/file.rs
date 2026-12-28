use crate::config::{
    Config,
    env_directive::{EnvDirectiveContext, EnvResults},
};
use crate::env_diff::EnvMap as TeraEnvMap;
use crate::file::display_path;
use crate::{Result, file, sops};
use eyre::{WrapErr, bail, eyre};
use indexmap::IndexMap;
use rops::file::format::{JsonFileFormat, TomlFileFormat, YamlFileFormat};
use std::{
    fs,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

// use indexmap so source is after value for `mise env --json` output
type EnvMap = IndexMap<String, String>;
/// A name `find_up` looks for in each directory: a path relative to the directory, and the glob
/// matched below that path, if any.
type FindUpName = (PathBuf, Option<String>);

#[derive(serde::Serialize, serde::Deserialize)]
struct Env<V> {
    #[serde(default = "IndexMap::new")]
    sops: IndexMap<String, V>,
    #[serde(flatten)]
    env: IndexMap<String, V>,
}

/// A YAML env file. Values are read as written, so `VERSION: 1.10` is `1.10`
/// and `ZIP: 02134` keeps its leading zero; a null, list or mapping value is
/// an error. `sops` is the encryption metadata of a sops-encrypted file.
#[derive(Default)]
struct YamlEnv {
    sops: bool,
    env: EnvMap,
}

impl<'de> serde::Deserialize<'de> for YamlEnv {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct EnvVisitor;

        impl<'de> serde::de::Visitor<'de> for EnvVisitor {
            type Value = YamlEnv;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a mapping of environment variables")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<YamlEnv, A::Error> {
                let mut out = YamlEnv::default();
                while let Some(key) = map.next_key::<String>()? {
                    if key == "sops" {
                        let sops: IndexMap<String, mise_util::yaml::Value> = map.next_value()?;
                        out.sops = !sops.is_empty();
                    } else {
                        let value: YamlEnvValue = map.next_value()?;
                        out.env.insert(key, value.0);
                    }
                }
                Ok(out)
            }
        }

        deserializer.deserialize_map(EnvVisitor)
    }
}

/// An env value asked for as a string, so the parser hands over the scalar's
/// text instead of guessing a number or boolean from it.
struct YamlEnvValue(String);

impl<'de> serde::Deserialize<'de> for YamlEnvValue {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct ValueVisitor;

        impl serde::de::Visitor<'_> for ValueVisitor {
            type Value = YamlEnvValue;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string, number or boolean")
            }

            fn visit_str<E: serde::de::Error>(
                self,
                v: &str,
            ) -> std::result::Result<YamlEnvValue, E> {
                Ok(YamlEnvValue(v.to_string()))
            }

            fn visit_bool<E: serde::de::Error>(
                self,
                v: bool,
            ) -> std::result::Result<YamlEnvValue, E> {
                Ok(YamlEnvValue(v.to_string()))
            }

            fn visit_i64<E: serde::de::Error>(
                self,
                v: i64,
            ) -> std::result::Result<YamlEnvValue, E> {
                Ok(YamlEnvValue(v.to_string()))
            }

            fn visit_u64<E: serde::de::Error>(
                self,
                v: u64,
            ) -> std::result::Result<YamlEnvValue, E> {
                Ok(YamlEnvValue(v.to_string()))
            }

            fn visit_f64<E: serde::de::Error>(
                self,
                v: f64,
            ) -> std::result::Result<YamlEnvValue, E> {
                Ok(YamlEnvValue(mise_util::yaml::Number::from(v).to_string()))
            }
        }

        deserializer.deserialize_str(ValueVisitor)
    }
}

/// Resolves `.` and `..` components lexically, so the parents of `/repo/pkg/..` are those of
/// `/repo`, not `/repo/pkg`.
fn normalize_dots(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

impl EnvResults {
    pub(super) async fn file(
        ctx: &mut EnvDirectiveContext<'_>,
        inputs: Vec<String>,
        expand: bool,
        find_up: bool,
    ) -> Result<IndexMap<PathBuf, EnvMap>> {
        let mut out = IndexMap::new();
        let mut patterns = Vec::with_capacity(inputs.len());
        for input in &inputs {
            patterns.push(ctx.parse_path_template("_.file", input)?);
        }
        let has_glob = patterns
            .iter()
            .any(|pattern| crate::config::is_glob_pattern(&pattern.path.to_string_lossy()));
        // A global entry that names its file outright is the operator's own choice. One that
        // searches upward, a glob, or a template or `$VAR` such as `{{cwd}}/.env`, can find files
        // in repositories, so those need approval like project config.
        let operator_owned = !find_up
            && !has_glob
            && !inputs.iter().any(|input| super::is_templated(input))
            && crate::config::is_global_config(ctx.source);
        // Safe mode refuses each file such an entry finds (see `env_file_trust_check_from`). A
        // repository can link one to a network share, so it is not even looked for.
        if !operator_owned && crate::config::avoids_network_shares() {
            debug!(
                "safe mode: not looking for the env files of {}",
                display_path(ctx.source)
            );
            return Ok(out);
        }
        let expand = expand && crate::config::Settings::get().env_shell_expand;
        if patterns.iter().any(|pattern| pattern.dir.is_some()) {
            // A file that starts to match a glob is not in the env cache key.
            ctx.results.has_uncacheable = true;
        }
        // Accumulate loaded vars so opted-in expansion can reference values from
        // an earlier file in the same directive or an earlier env block.
        let mut acc: TeraEnvMap = ctx.exec_env.clone();
        let paths: Vec<PathBuf> = if find_up {
            // A file turning up in a parent directory is not in the env cache key.
            ctx.results.has_uncacheable = true;
            // A relative name starts at the config root, like every other relative path in a
            // config. An absolute path, such as `{{cwd}}/.env`, starts at its own directory and
            // searches for its file name. Consecutive names with the same start are searched
            // together, directory by directory, and groups apply in the order written. A glob is
            // matched below each directory, from the directory it is written in.
            let mut groups: Vec<(PathBuf, Vec<FindUpName>)> = Vec::new();
            for pattern in &patterns {
                let (start, name) = match &pattern.dir {
                    None => {
                        let path = file::replace_path(&pattern.path);
                        if path.is_absolute() {
                            match (path.parent(), path.file_name()) {
                                (Some(dir), Some(name)) => {
                                    (normalize_dots(dir), (PathBuf::from(name), None))
                                }
                                _ => continue,
                            }
                        } else {
                            (ctx.config_root.to_path_buf(), (path, None))
                        }
                    }
                    Some((dir, glob)) => {
                        let dir = file::replace_path(dir);
                        if dir.is_absolute() {
                            (normalize_dots(&dir), (PathBuf::new(), Some(glob.clone())))
                        } else {
                            (ctx.config_root.to_path_buf(), (dir, Some(glob.clone())))
                        }
                    }
                };
                match groups.last_mut() {
                    Some((dir, names)) if *dir == start => names.push(name),
                    _ => groups.push((start, vec![name])),
                }
            }
            let mut paths = Vec::new();
            for (start, names) in groups {
                // Walk the nearest directory first and the later name first, then reverse, so the
                // loader sees the farthest directory first, and within one directory the names in
                // the order written. The file nearest the start then wins, and within one
                // directory a later name wins. A single name is the same walk with one name.
                let mut nearest_first = Vec::new();
                for dir in start.ancestors() {
                    for (name, glob) in names.iter().rev() {
                        let mut matches = match glob {
                            None => vec![dir.join(name)],
                            Some(glob) => super::glob_files_in(&dir.join(name), glob),
                        };
                        matches.reverse();
                        nearest_first.extend(matches);
                    }
                }
                paths.extend(nearest_first.into_iter().rev());
            }
            paths
        } else {
            patterns
                .iter()
                .flat_map(|pattern| ctx.expand_path(pattern))
                .collect()
        };
        for p in paths {
            if !operator_owned
                && !crate::config::config_file::env_file_trust_check_from(&p, Some(ctx.source))?
            {
                // Trusting the file later changes nothing the cache key sees. A file that is not
                // there has nothing to trust.
                if p.exists() {
                    ctx.results.has_uncacheable = true;
                } else {
                    // Once it is there, it has to be checked.
                    ctx.results.watch_files.push(p);
                }
                continue;
            }
            let config = ctx.config;
            let exec_env = ctx.exec_env;
            // The loaders expand templates in values read from the file and do
            // not carry the key from inside it, so label by the file itself.
            let origin = display_path(&p);
            let parse_template = |s: String| ctx.parse_template(&origin, &s);
            let ext = p
                .extension()
                .map(|e| e.to_string_lossy().to_string())
                .unwrap_or_default();
            let mut sops_used = false;
            let mut loaded = match ext.as_str() {
                "json" => Self::json(config, exec_env, &p, parse_template, &mut sops_used).await?,
                "yaml" => Self::yaml(config, exec_env, &p, parse_template, &mut sops_used).await?,
                "toml" => Self::toml(config, exec_env, &p, parse_template, &mut sops_used).await?,
                _ => Self::dotenv(&p, &acc, expand).await?,
            };
            // Decrypted values must not be written to the env cache, nor values from a file that
            // is gone already.
            if sops_used || (!loaded.is_empty() && !p.exists()) {
                ctx.results.has_uncacheable = true;
            }
            // Structured files are literal by default. With `expand = true`, run
            // their values through the same `$VAR` engine used by `[env]` values
            // and accumulate key-by-key for same-file references.
            if expand && matches!(ext.as_str(), "json" | "yaml" | "toml") {
                for (k, v) in loaded.iter_mut() {
                    let mut missing = Vec::new();
                    let expanded = super::shell_expand_env(&*v, &acc, &mut missing);
                    super::warn_unexpanded_vars(missing, k, &p);
                    *v = expanded;
                    acc.insert(k.clone(), v.clone());
                }
            } else {
                for (k, v) in &loaded {
                    acc.insert(k.clone(), v.clone());
                }
            }
            // A file named twice, or matched by overlapping globs, loads each time so that a file
            // between the two can still expand values from it, but it ends up at its last position.
            // The result is keyed by path, so a plain insert would keep its first place.
            out.shift_remove(&p);
            out.insert(p, loaded);
        }
        Ok(out)
    }

    async fn json<PT>(
        config: &Arc<Config>,
        exec_env: &TeraEnvMap,
        p: &Path,
        parse_template: PT,
        sops_used: &mut bool,
    ) -> Result<EnvMap>
    where
        PT: FnMut(String) -> Result<String>,
    {
        let errfn = || eyre!("failed to parse json file: {}", display_path(p));
        if let Ok(raw) = file::read_to_string(p) {
            // serde_json rejects a leading byte-order mark, so an env file saved by an editor that
            // writes one fails the whole config. Measured: yaml and toml accept it and are left
            // alone; json does not.
            let raw = file::strip_utf8_bom(&raw);
            let mut f: Env<serde_json::Value> = serde_json::from_str(raw).wrap_err_with(errfn)?;
            if !f.sops.is_empty() {
                *sops_used = true;
                let decrypted = sops::decrypt::<_, JsonFileFormat>(
                    config,
                    exec_env,
                    raw,
                    parse_template,
                    "json",
                )
                .await?;
                if !decrypted.is_empty() {
                    f = serde_json::from_str(&decrypted).wrap_err_with(errfn)?;
                } else {
                    return Ok(EnvMap::new());
                }
            }
            f.env
                .into_iter()
                .map(|(k, v)| {
                    Ok((
                        k,
                        match v {
                            serde_json::Value::String(s) => s,
                            serde_json::Value::Number(n) => n.to_string(),
                            serde_json::Value::Bool(b) => b.to_string(),
                            _ => bail!("unsupported json value: {v:?}"),
                        },
                    ))
                })
                .collect()
        } else {
            Ok(EnvMap::new())
        }
    }

    async fn yaml<PT>(
        config: &Arc<Config>,
        exec_env: &TeraEnvMap,
        p: &Path,
        parse_template: PT,
        sops_used: &mut bool,
    ) -> Result<EnvMap>
    where
        PT: FnMut(String) -> Result<String>,
    {
        let errfn = || eyre!("failed to parse yaml file: {}", display_path(p));
        if let Ok(raw) = file::read_to_string(p) {
            let parse = |text: &str| {
                mise_util::yaml::from_str::<Option<YamlEnv>>(text)
                    .map(Option::unwrap_or_default)
                    .wrap_err_with(errfn)
            };
            let mut f = parse(&raw)?;
            if f.sops {
                *sops_used = true;
                let decrypted = sops::decrypt::<_, YamlFileFormat>(
                    config,
                    exec_env,
                    &raw,
                    parse_template,
                    "yaml",
                )
                .await?;
                if !decrypted.is_empty() {
                    f = parse(&decrypted)?;
                } else {
                    return Ok(EnvMap::new());
                }
            }
            Ok(f.env)
        } else {
            Ok(EnvMap::new())
        }
    }

    async fn toml<PT>(
        config: &Arc<Config>,
        exec_env: &TeraEnvMap,
        p: &Path,
        parse_template: PT,
        sops_used: &mut bool,
    ) -> Result<EnvMap>
    where
        PT: FnMut(String) -> Result<String>,
    {
        let errfn = || eyre!("failed to parse toml file: {}", display_path(p));
        if let Ok(raw) = file::read_to_string(p) {
            let mut f: Env<toml::Value> = toml::from_str(&raw).wrap_err_with(errfn)?;
            if !f.sops.is_empty() {
                *sops_used = true;
                let decrypted = sops::decrypt::<_, TomlFileFormat>(
                    config,
                    exec_env,
                    &raw,
                    parse_template,
                    "toml",
                )
                .await?;
                if !decrypted.is_empty() {
                    f = toml::from_str(&decrypted).wrap_err_with(errfn)?;
                } else {
                    return Ok(EnvMap::new());
                }
            }
            f.env
                .into_iter()
                .map(|(k, v)| {
                    Ok((
                        k,
                        match v {
                            toml::Value::String(s) => s,
                            toml::Value::Integer(n) => n.to_string(),
                            toml::Value::Boolean(b) => b.to_string(),
                            _ => bail!("unsupported toml value: {v:?}"),
                        },
                    ))
                })
                .collect()
        } else {
            Ok(EnvMap::new())
        }
    }

    async fn dotenv(p: &Path, acc: &TeraEnvMap, expand: bool) -> Result<EnvMap> {
        let errfn = || eyre!("failed to parse dotenv file: {}", display_path(p));
        // Read here rather than letting dotenvy open the file, so a byte-order mark can be taken
        // off before the parser sees it. A mark belongs to the first key's name as far as dotenvy
        // is concerned, and one bad line fails the whole file — so a `.env` saved by an editor
        // that writes one is rejected entirely, naming a character nobody can see.
        //
        // `decode_text` rather than `read_to_string`: the latter is UTF-8 only, and Windows
        // PowerShell 5.1's `>` and `Out-File` write UTF-16LE by default, so a `.env` saved with
        // the shell that ships with the OS used to be thrown away here without a word.
        let Ok(bytes) = fs::read(p) else {
            // Unchanged: a file that cannot be opened yields nothing rather than an error, which
            // is what the original `if let Ok(..)` did. A glob can match a file that has since
            // gone, and that is not worth a diagnostic.
            return Ok(EnvMap::new());
        };
        let content = match file::decode_text(&bytes) {
            Ok(content) => content,
            Err(err) => {
                // Read and then discarded is a different thing from never opened, and it is the
                // silence this exists to end: the user wrote a file mise looked at and dropped.
                warn!("ignoring {}: {err:#}", display_path(p));
                return Ok(EnvMap::new());
            }
        };
        // `${VAR}` resolves against earlier assignments in this file first, so a file's own
        // values are never shadowed by variables that happen to be set already (e.g. exported
        // by `mise activate` from another `.env`). Only then do the surrounding values apply:
        // everything loaded so far when `expand = true`, otherwise the process environment.
        let outer: Vec<(String, String)> = if expand {
            acc.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        } else {
            mise_util::env::vars_without_inherited_secrets().collect()
        };
        let mut env = EnvMap::new();
        for (k, v) in mise_dotenv::parse(&content, true, outer).wrap_err_with(errfn)? {
            env.insert(k, v);
        }
        Ok(env)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Settings, SettingsExt};
    use rops::{
        cryptography::{cipher::AES256GCM, hasher::SHA512},
        file::builder::RopsFileBuilder,
        integration::{AgeIntegration, Integration},
    };

    const AGE_PUBLIC_KEY: &str = "age1se5ghfycr4n8kcwc3qwf234ymvmr2lex2a99wh8gpfx97glwt9hqch4569";
    const AGE_PRIVATE_KEY: &str =
        "AGE-SECRET-KEY-1EQUCGFZH8UZKSZ0Z5N5T234YRNDT4U9H7QNYXWRRNJYDDVXE6FWSCPGNJ7";
    const UNRELATED_AGE_PRIVATE_KEY: &str =
        "AGE-SECRET-KEY-1W92VNVAX0YKJX4WQ6SV7T7X2PZYUC0STF5TKJLQ9ZUWM62HLMN3QYQZJ6F";
    static ENV_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn encrypted_toml() -> String {
        RopsFileBuilder::<TomlFileFormat>::new(r#"SECRET = "mysecret""#)
            .unwrap()
            .add_integration_key::<AgeIntegration>(
                AgeIntegration::parse_key_id(AGE_PUBLIC_KEY).unwrap(),
            )
            .encrypt::<AES256GCM, SHA512>()
            .unwrap()
            .to_string()
    }

    fn restore_env_var(key: &str, prev: Option<String>) {
        match prev {
            Some(v) => crate::env::set_var(key, v),
            None => crate::env::remove_var(key),
        }
    }

    #[tokio::test]
    async fn decrypts_sops_toml_file() {
        let _settings = crate::test::SettingsGuard::lock();
        let _lock = ENV_MUTEX.lock().await;
        let prev_age_key = crate::env::var("MISE_SOPS_AGE_KEY").ok();
        let prev_rops = crate::env::var("MISE_SOPS_ROPS").ok();
        crate::env::remove_var("MISE_SOPS_ROPS");
        crate::env::set_var("MISE_SOPS_AGE_KEY", AGE_PRIVATE_KEY);
        Settings::reset(None);
        let config = Config::reset().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(".env.toml");

        file::write(&p, encrypted_toml()).unwrap();

        let exec_env = TeraEnvMap::new();
        let mut sops_used = false;
        let env = EnvResults::toml(&config, &exec_env, &p, Ok, &mut sops_used)
            .await
            .unwrap();
        assert_eq!(env.get("SECRET").unwrap(), "mysecret");
        assert!(sops_used, "decrypted sops values must not be env-cached");

        restore_env_var("MISE_SOPS_AGE_KEY", prev_age_key);
        restore_env_var("MISE_SOPS_ROPS", prev_rops);
    }

    #[tokio::test]
    async fn decrypts_sops_toml_file_with_exec_env_mise_age_key_file() {
        let _settings = crate::test::SettingsGuard::lock();
        let _lock = ENV_MUTEX.lock().await;
        let prev_age_key = crate::env::var("MISE_SOPS_AGE_KEY").ok();
        let prev_age_key_file = crate::env::var("MISE_SOPS_AGE_KEY_FILE").ok();
        let prev_rops = crate::env::var("MISE_SOPS_ROPS").ok();
        crate::env::remove_var("MISE_SOPS_AGE_KEY");
        crate::env::remove_var("MISE_SOPS_AGE_KEY_FILE");
        crate::env::remove_var("MISE_SOPS_ROPS");
        Settings::reset(None);
        let config = Config::reset().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(".env.toml");
        let key_file = tmp.path().join("age.txt");
        file::write(&p, encrypted_toml()).unwrap();
        file::write(&key_file, AGE_PRIVATE_KEY).unwrap();

        let mut exec_env = TeraEnvMap::new();
        exec_env.insert(
            "MISE_SOPS_AGE_KEY_FILE".into(),
            key_file.to_string_lossy().to_string(),
        );
        let env = EnvResults::toml(&config, &exec_env, &p, Ok, &mut false)
            .await
            .unwrap();
        assert_eq!(env.get("SECRET").unwrap(), "mysecret");

        restore_env_var("MISE_SOPS_AGE_KEY", prev_age_key);
        restore_env_var("MISE_SOPS_AGE_KEY_FILE", prev_age_key_file);
        restore_env_var("MISE_SOPS_ROPS", prev_rops);
    }

    #[tokio::test]
    async fn resolved_age_key_file_is_not_rendered_as_a_template() {
        // Panics rather than failing the render: the age key lookup falls back to other keys
        // when a template fails, so an error here could go unnoticed.
        fn not_a_template(s: String) -> Result<String> {
            panic!("age key file was rendered as a template: {s}")
        }

        let _settings = crate::test::SettingsGuard::lock();
        let _lock = ENV_MUTEX.lock().await;
        // Restores the variables even when an assertion fails. Declared after the settings
        // guard, so it drops first and the settings reset reads them restored.
        let mut environment = crate::test::EnvVarGuard::new();
        // The key must come from the key file, not from a key the process happens to have.
        for var in [
            "MISE_SOPS_AGE_KEY",
            "MISE_SOPS_AGE_KEY_FILE",
            "SOPS_AGE_KEY",
            "SOPS_AGE_KEY_FILE",
            "MISE_SOPS_ROPS",
        ] {
            environment.remove(var);
        }
        Settings::reset(None);
        let config = Config::reset().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(".env.toml");
        // A resolved value is a path, whatever it looks like: it can come from an env file or
        // hold a directory name.
        let key_file = tmp.path().join("{{ exec(command='false') }}.txt");
        file::write(&p, encrypted_toml()).unwrap();
        file::write(&key_file, AGE_PRIVATE_KEY).unwrap();
        let key_file = key_file.to_string_lossy().to_string();

        // Set by an earlier env directive.
        for var in ["MISE_SOPS_AGE_KEY_FILE", "SOPS_AGE_KEY_FILE"] {
            let mut exec_env = TeraEnvMap::new();
            exec_env.insert(var.into(), key_file.clone());
            let env = EnvResults::toml(&config, &exec_env, &p, not_a_template, &mut false)
                .await
                .unwrap();
            assert_eq!(env.get("SECRET").unwrap(), "mysecret", "{var}");
        }

        // Set in the process environment, which for MISE_SOPS_AGE_KEY_FILE is the
        // sops.age_key_file setting.
        for var in ["MISE_SOPS_AGE_KEY_FILE", "SOPS_AGE_KEY_FILE"] {
            environment.set(var, &key_file);
            Settings::reset(None);
            let exec_env = TeraEnvMap::new();
            let env = EnvResults::toml(&config, &exec_env, &p, not_a_template, &mut false)
                .await
                .unwrap();
            assert_eq!(env.get("SECRET").unwrap(), "mysecret", "{var}");
            environment.remove(var);
        }
    }

    #[tokio::test]
    async fn decrypts_sops_toml_file_with_multiple_age_keys() {
        let _settings = crate::test::SettingsGuard::lock();
        let _lock = ENV_MUTEX.lock().await;
        let prev_age_key = crate::env::var("MISE_SOPS_AGE_KEY").ok();
        let prev_age_key_file = crate::env::var("MISE_SOPS_AGE_KEY_FILE").ok();
        let prev_rops = crate::env::var("MISE_SOPS_ROPS").ok();
        crate::env::remove_var("MISE_SOPS_AGE_KEY");
        crate::env::remove_var("MISE_SOPS_AGE_KEY_FILE");
        crate::env::remove_var("MISE_SOPS_ROPS");
        Settings::reset(None);
        let config = Config::reset().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(".env.toml");
        let key_file = tmp.path().join("age.txt");
        file::write(&p, encrypted_toml()).unwrap();
        file::write(
            &key_file,
            format!(
                "# unrelated identity\r\n{UNRELATED_AGE_PRIVATE_KEY}\r\n\r\n# matching identity\r\n{AGE_PRIVATE_KEY}\r\n"
            ),
        )
        .unwrap();

        let mut exec_env = TeraEnvMap::new();
        exec_env.insert(
            "MISE_SOPS_AGE_KEY_FILE".into(),
            key_file.to_string_lossy().to_string(),
        );
        let env = EnvResults::toml(&config, &exec_env, &p, Ok, &mut false)
            .await
            .unwrap();
        assert_eq!(env.get("SECRET").unwrap(), "mysecret");

        restore_env_var("MISE_SOPS_AGE_KEY", prev_age_key);
        restore_env_var("MISE_SOPS_AGE_KEY_FILE", prev_age_key_file);
        restore_env_var("MISE_SOPS_ROPS", prev_rops);
    }

    #[tokio::test]
    async fn rejects_invalid_non_comment_age_key_lines() {
        let _settings = crate::test::SettingsGuard::lock();
        let _lock = ENV_MUTEX.lock().await;
        let prev_age_key = crate::env::var("MISE_SOPS_AGE_KEY").ok();
        let prev_age_key_file = crate::env::var("MISE_SOPS_AGE_KEY_FILE").ok();
        let prev_rops = crate::env::var("MISE_SOPS_ROPS").ok();
        crate::env::remove_var("MISE_SOPS_AGE_KEY");
        crate::env::remove_var("MISE_SOPS_AGE_KEY_FILE");
        crate::env::remove_var("MISE_SOPS_ROPS");
        Settings::reset(None);
        let config = Config::reset().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(".env.toml");
        let key_file = tmp.path().join("age.txt");
        file::write(&p, encrypted_toml()).unwrap();
        file::write(&key_file, format!("not-an-age-key\n{AGE_PRIVATE_KEY}\n")).unwrap();

        let mut exec_env = TeraEnvMap::new();
        exec_env.insert(
            "MISE_SOPS_AGE_KEY_FILE".into(),
            key_file.to_string_lossy().to_string(),
        );
        let err = EnvResults::toml(&config, &exec_env, &p, Ok, &mut false)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("failed to decrypt sops file"),
            "{err}"
        );

        restore_env_var("MISE_SOPS_AGE_KEY", prev_age_key);
        restore_env_var("MISE_SOPS_AGE_KEY_FILE", prev_age_key_file);
        restore_env_var("MISE_SOPS_ROPS", prev_rops);
    }

    #[tokio::test]
    async fn ambient_sops_age_key_file_precedes_exec_env_sops_age_key() {
        let _settings = crate::test::SettingsGuard::lock();
        let _lock = ENV_MUTEX.lock().await;
        let prev_mise_age_key = crate::env::var("MISE_SOPS_AGE_KEY").ok();
        let prev_sops_age_key = crate::env::var("SOPS_AGE_KEY").ok();
        let prev_sops_age_key_file = crate::env::var("SOPS_AGE_KEY_FILE").ok();
        let prev_rops = crate::env::var("MISE_SOPS_ROPS").ok();
        crate::env::remove_var("MISE_SOPS_AGE_KEY");
        crate::env::remove_var("SOPS_AGE_KEY");
        crate::env::remove_var("MISE_SOPS_ROPS");
        Settings::reset(None);
        let config = Config::reset().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(".env.toml");
        let key_file = tmp.path().join("age.txt");
        file::write(&p, encrypted_toml()).unwrap();
        file::write(&key_file, AGE_PRIVATE_KEY).unwrap();
        crate::env::set_var("SOPS_AGE_KEY_FILE", key_file.to_string_lossy().to_string());

        let mut exec_env = TeraEnvMap::new();
        exec_env.insert("SOPS_AGE_KEY".into(), "not-an-age-key".into());
        let env = EnvResults::toml(&config, &exec_env, &p, Ok, &mut false)
            .await
            .unwrap();
        assert_eq!(env.get("SECRET").unwrap(), "mysecret");

        restore_env_var("MISE_SOPS_AGE_KEY", prev_mise_age_key);
        restore_env_var("SOPS_AGE_KEY", prev_sops_age_key);
        restore_env_var("SOPS_AGE_KEY_FILE", prev_sops_age_key_file);
        restore_env_var("MISE_SOPS_ROPS", prev_rops);
    }

    #[tokio::test]
    async fn errors_when_sops_cli_is_configured_for_toml_file() {
        let _settings = crate::test::SettingsGuard::lock();
        let _lock = ENV_MUTEX.lock().await;
        let prev_age_key = crate::env::var("MISE_SOPS_AGE_KEY").ok();
        let prev_rops = crate::env::var("MISE_SOPS_ROPS").ok();
        crate::env::set_var("MISE_SOPS_AGE_KEY", AGE_PRIVATE_KEY);
        crate::env::set_var("MISE_SOPS_ROPS", "0");
        Settings::reset(None);
        let config = Config::reset().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(".env.toml");

        file::write(&p, encrypted_toml()).unwrap();

        let exec_env = TeraEnvMap::new();
        let err = EnvResults::toml(&config, &exec_env, &p, Ok, &mut false)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("sops.rops=false is not supported for TOML SOPS files"),
            "{err}"
        );

        restore_env_var("MISE_SOPS_AGE_KEY", prev_age_key);
        restore_env_var("MISE_SOPS_ROPS", prev_rops);
    }

    #[tokio::test]
    async fn dotenv_reads_a_file_whatever_it_is_encoded_in() {
        // Windows PowerShell 5.1's `>` and `Out-File` write UTF-16LE by default, so the shell
        // that ships with the OS produces the second of these. It used to yield nothing at all,
        // with no diagnostic -- the variable was simply absent.
        async fn read(dir: &Path, name: &str, bytes: &[u8]) -> EnvMap {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            EnvResults::dotenv(&path, &TeraEnvMap::new(), false)
                .await
                .unwrap()
        }
        let tmp = tempfile::tempdir().unwrap();

        let utf8 = read(tmp.path(), "utf8.env", b"FROM_ENV=hello\n").await;
        let utf16 = read(
            tmp.path(),
            "utf16.env",
            b"\xff\xfeF\0R\0O\0M\0_\0E\0N\0V\0=\0h\0e\0l\0l\0o\0\n\0",
        )
        .await;

        assert_eq!(utf8.get("FROM_ENV").map(String::as_str), Some("hello"));
        // Stated as equality rather than two separate assertions: the claim is that the encoding
        // makes no difference, not merely that each one happens to work.
        assert_eq!(utf16, utf8);
    }
}
