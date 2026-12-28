// Shared by build.rs and the floating registry reader. Expand a per-shell
// file map into disjoint entries so both use the same shell selection.
pub(crate) struct Entry<'a> {
    pub command: &'a str,
    pub file: bool,
    pub value: &'a str,
    pub shells: Vec<&'a str>,
    /// Variables set for the command in `value`; always empty for a file.
    pub env: Vec<(&'a str, &'a str)>,
}

pub(crate) fn parse<'a>(value: Option<&'a toml::Value>) -> Result<Vec<Entry<'a>>, String> {
    const SHELLS: [&str; 4] = ["bash", "zsh", "fish", "powershell"];
    let mut entries = vec![];
    let Some(value) = value else {
        return Ok(entries);
    };
    for (name, value) in value
        .as_table()
        .ok_or("completions must be a table keyed by command")?
    {
        let command = name.as_str();
        let key = format!("completions.{command}");
        if !command
            .bytes()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
            || !command
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-.+".contains(&c))
        {
            return Err(format!("{key}: not the name of a command"));
        }
        let mut add = |file, value: &'a toml::Value, shells, env| {
            let field = if file { "file" } else { "run" };
            let value = value
                .as_str()
                .ok_or_else(|| format!("{key}.{field} must be a string"))?;
            if value.trim().is_empty() {
                return Err(format!("{key}.{field} must not be blank"));
            }
            entries.push(Entry {
                command,
                file,
                value,
                shells,
                env,
            });
            Ok(())
        };
        match value {
            toml::Value::String(_) => add(false, value, vec![], vec![])?,
            toml::Value::Table(options) if options.contains_key("files") => {
                let files = options["files"]
                    .as_table()
                    .filter(|t| !t.is_empty() && options.len() == 1)
                    .ok_or_else(|| {
                        format!("{key}.files must be a nonempty shell map without other options")
                    })?;
                for (shell, path) in files {
                    if !SHELLS.contains(&shell.as_str()) {
                        return Err(format!("{key}.files: unknown shell {shell}"));
                    }
                    add(true, path, vec![shell.as_str()], vec![])?;
                }
            }
            toml::Value::Table(options) => {
                let file = options.contains_key("file");
                let field = if file { "file" } else { "run" };
                if let Some(other) = options
                    .keys()
                    .find(|k| *k != field && *k != "shells" && (file || *k != "env"))
                {
                    return Err(format!("{key}: unknown key {other:?}"));
                }
                let source = options
                    .get(field)
                    .ok_or_else(|| format!("{key}.{field} must be a string"))?;
                let mut shells = vec![];
                if let Some(list) = options.get("shells") {
                    for item in list
                        .as_array()
                        .ok_or_else(|| format!("{key}.shells must be an array"))?
                    {
                        let shell =
                            item.as_str()
                                .filter(|s| SHELLS.contains(s))
                                .ok_or_else(|| {
                                    format!("{key}.shells must list bash, zsh, fish or powershell")
                                })?;
                        if shells.contains(&shell) {
                            return Err(format!("{key}.shells must not list a shell twice"));
                        }
                        shells.push(shell);
                    }
                    if shells.is_empty() {
                        return Err(format!("{key}.shells must not be empty"));
                    }
                }
                let mut env = vec![];
                if let Some(vars) = options.get("env") {
                    for (name, value) in vars
                        .as_table()
                        .ok_or_else(|| format!("{key}.env must be a table"))?
                    {
                        // What `[completions]` in mise.toml refuses: no process can be
                        // given these, and mise sets PATH itself.
                        if name.is_empty()
                            || name.contains(['=', '\0'])
                            || name.eq_ignore_ascii_case("PATH")
                        {
                            return Err(format!("{key}.env must not set {name:?}"));
                        }
                        let value =
                            value
                                .as_str()
                                .filter(|v| !v.contains('\0'))
                                .ok_or_else(|| {
                                    format!("{key}.env.{name} must be a string without NUL")
                                })?;
                        env.push((name.as_str(), value));
                    }
                }
                add(file, source, shells, env)?;
            }
            _ => return Err(format!("{key} must be a command or a table")),
        }
    }
    Ok(entries)
}
