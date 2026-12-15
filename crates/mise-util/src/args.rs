//! Locating the subcommand in mise's raw arguments without building the clap
//! tree, for code that runs before arguments are parsed.

/// Long and short forms of the top-level flags that consume a following argument.
///
/// Hardcoded rather than derived because `env.rs` needs it from `Lazy` statics
/// during startup — before anything has parsed arguments — and deriving it means
/// building the entire clap tree, which costs ~3.1M instructions. Doing that
/// there is what made every mise command ~6.3M instructions more expensive.
///
/// mise's `test_global_flags_with_values_matches_clap` asserts this equals what clap
/// reports, so adding a value-taking flag to its `Cli` without updating this list
/// fails CI rather than silently mis-parsing arguments.
pub const GLOBAL_FLAGS_WITH_VALUES: &[&str] = &[
    "--cd",
    "-C",
    "--env",
    "-E",
    "--jobs",
    "-j",
    "--profile",
    "-P",
    "--shell",
    "-s",
    "--tool",
    "-t",
    "--log-level",
    "--output",
];

/// Whether the short flags in `arg`, one or clustered (`-C`, `-qE`, `-j4`), take the next argument
/// as a value: the first that takes one takes the rest of the cluster, or else the next argument.
fn cluster_takes_next_arg(takes_value: impl Fn(&str) -> bool, arg: &str) -> bool {
    let mut flags = arg.chars().skip(1);
    while let Some(flag) = flags.next() {
        if takes_value(&format!("-{flag}")) {
            return flags.next().is_none();
        }
    }
    false
}

/// The index of the first argument that is not a global flag or one of its
/// values, against [`GLOBAL_FLAGS_WITH_VALUES`].
///
/// For callers with no `Command` to hand, which would otherwise build the whole
/// tree just to read its top-level arguments.
pub fn first_non_global_arg_idx_cached(args: &[String]) -> Option<usize> {
    first_non_global_arg_idx_with(|f| GLOBAL_FLAGS_WITH_VALUES.contains(&f), args)
}

/// As [`first_non_global_arg_idx_cached`], with `takes_value` deciding which
/// flags consume the next argument.
pub fn first_non_global_arg_idx_with(
    takes_value: impl Fn(&str) -> bool,
    args: &[String],
) -> Option<usize> {
    let mut i = 1;
    while i < args.len() {
        let arg = &args[i];

        if arg == "--" {
            return None;
        }

        if !arg.starts_with('-') {
            return Some(i);
        }

        let flag_takes_separate_value = if arg.starts_with("--") {
            if arg.contains('=') {
                false
            } else {
                let flag_name = arg.split('=').next().unwrap();
                takes_value(flag_name)
            }
        } else {
            cluster_takes_next_arg(&takes_value, arg)
        };

        if flag_takes_separate_value && i + 1 < args.len() {
            i += 2;
        } else {
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clustered_flag_takes_its_value_as_the_parser_does() {
        let index = |line: &str| {
            let args: Vec<String> = line.split(' ').map(String::from).collect();
            first_non_global_arg_idx_cached(&args)
        };
        // the value is the next argument
        assert_eq!(index("mise -E prod ls"), Some(3));
        assert_eq!(index("mise -qE prod ls"), Some(3));
        assert_eq!(index("mise -qC dir ls"), Some(3));
        // the value is the rest of the cluster
        assert_eq!(index("mise -Eprod ls"), Some(2));
        assert_eq!(index("mise -qEprod ls"), Some(2));
        assert_eq!(index("mise -qj4 ls"), Some(2));
        // no flag in the cluster takes a value
        assert_eq!(index("mise -qv ls"), Some(2));
    }
}
