//! Detect system-fallback handoffs that repeat, in a Unix `exec` chain or from child to child.

use crate::{env, file};
use jdx_err::{Error, Result, bail, err};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

const CHAIN_ENV: &str = "__MISE_SHIM_FALLBACK_CHAIN";
const MAX_HANDOFFS: usize = 32;
// A program that execs into its last command (bash -c 'bash ...') legitimately
// re-enters the same shim from the same fallback, so a few repeats are not a cycle.
const MAX_REPEATS: usize = 8;

/// How many times each command was handed on by this process and the ones it descends from. Unlike
/// the chain it crosses process boundaries, and a configured tool in between does not end it:
/// a launcher written in node reaches the shim again through the node shim.
const NESTING_ENV: &str = "__MISE_SHIM_FALLBACK_NESTING";
// Calls do nest for good reasons (scripts that run scripts, recursive make), so this is far above
// what they need, and low enough to stop a loop before it uses up the process limit.
const MAX_NESTING: usize = 64;

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Chain {
    pid: u32,
    // Keep the path's exact bytes: Unix executable names need not be UTF-8.
    handoffs: Vec<(String, Vec<u8>)>,
}

impl Chain {
    pub(super) fn take_inherited() -> Self {
        let inherited = env::var(CHAIN_ENV).unwrap_or_default();
        // A configured tool or command wrapper ends the fallback chain. Only
        // record it again after the final resolution selects a system fallback.
        env::remove_var(CHAIN_ENV);
        Self::parse(&inherited, std::process::id())
    }

    fn parse(value: &str, pid: u32) -> Self {
        serde_json::from_str::<Self>(value)
            .ok()
            .filter(|chain| chain.pid == pid)
            .unwrap_or(Self {
                pid,
                ..Self::default()
            })
    }

    /// Whether this process already handed `bin_name` on to `fallback`, a canonical path as
    /// [`Self::record`] takes it.
    pub(super) fn handed_off_to(&self, bin_name: &str, fallback: &Path) -> bool {
        let fallback = fallback.as_os_str().as_encoded_bytes();
        self.handoffs
            .iter()
            .any(|(name, path)| name == bin_name && path == fallback)
    }

    pub(super) fn record(self, bin_name: &str, fallback: &Path) -> Result<()> {
        let nesting = env::var(NESTING_ENV).unwrap_or_default();
        let nesting = nested(&nesting, bin_name, fallback)?;
        env::set_var(CHAIN_ENV, self.extended(bin_name, fallback)?);
        env::set_var(NESTING_ENV, nesting);
        Ok(())
    }

    fn extended(mut self, bin_name: &str, fallback: &Path) -> Result<String> {
        let handoff = (
            bin_name.to_owned(),
            fallback.as_os_str().as_encoded_bytes().to_vec(),
        );
        // exec preserves the PID. A child process (e.g. bun run invoking bun)
        // starts a fresh chain, so legitimate nested shim calls still work;
        // `nested` bounds those.
        if self.handoffs.iter().filter(|h| **h == handoff).count() >= MAX_REPEATS {
            return Err(recursion(bin_name, fallback));
        }
        if self.handoffs.len() >= MAX_HANDOFFS {
            bail!(
                "shim fallback chain for {bin_name} reached its {MAX_HANDOFFS}-entry limit before executing {}. Set a version for {bin_name}, or remove mise's shim for it.",
                file::display_path(fallback)
            );
        }
        self.handoffs.push(handoff);
        Ok(serde_json::to_string(&self)?)
    }
}

/// The value of [`NESTING_ENV`] with one more handoff of `bin_name`.
fn nested(value: &str, bin_name: &str, fallback: &Path) -> Result<String> {
    let mut nesting: BTreeMap<String, usize> = serde_json::from_str(value).unwrap_or_default();
    let count = nesting.entry(bin_name.to_owned()).or_default();
    if *count >= MAX_NESTING {
        return Err(recursion(bin_name, fallback));
    }
    *count += 1;
    Ok(serde_json::to_string(&nesting)?)
}

fn recursion(bin_name: &str, fallback: &Path) -> Error {
    err!(
        "shim fallback recursion detected for {bin_name}: {} keeps resolving back through mise. Set a version for {bin_name}, or remove mise's shim for it.",
        file::display_path(fallback)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    const PID: u32 = 4242;

    fn start() -> Chain {
        Chain::parse("", PID)
    }

    #[test]
    fn repeated_handoff_in_one_process_is_rejected() {
        let mut value = String::new();
        for _ in 0..MAX_REPEATS {
            value = Chain::parse(&value, PID)
                .extended("npx", Path::new("/wrapper/npx"))
                .unwrap();
            value = Chain::parse(&value, PID)
                .extended("node", Path::new("/wrapper/node"))
                .unwrap();
        }
        let err = Chain::parse(&value, PID)
            .extended("npx", Path::new("/wrapper/npx"))
            .unwrap_err();
        assert!(err.to_string().contains("recursion detected for npx"));
    }

    #[test]
    fn a_few_repeated_handoffs_are_allowed() {
        // bash -c 'bash --version' execs its final command back into the shim.
        let mut value = String::new();
        for _ in 0..MAX_REPEATS {
            value = Chain::parse(&value, PID)
                .extended("bash", Path::new("/bin/bash"))
                .unwrap();
        }
    }

    #[test]
    fn child_process_starts_a_new_chain() {
        let value = start().extended("bun", Path::new("/system/bun")).unwrap();
        let child = Chain::parse(&value, PID + 1);
        assert!(child.handoffs.is_empty());
        assert_eq!(child.pid, PID + 1);
        assert!(child.extended("bun", Path::new("/system/bun")).is_ok());
    }

    #[test]
    fn distinct_handoffs_are_allowed_until_the_limit() {
        let mut value = String::new();
        for n in 0..MAX_HANDOFFS {
            value = Chain::parse(&value, PID)
                .extended("tool", Path::new(&format!("/wrappers/{n}/tool")))
                .unwrap();
        }
        let err = Chain::parse(&value, PID)
            .extended("tool", Path::new("/next/tool"))
            .unwrap_err();
        assert!(err.to_string().contains("32-entry limit"));
    }

    #[test]
    fn handed_off_to_reports_this_process_handoffs() {
        let value = start()
            .extended("tool", Path::new("/wrapper/tool"))
            .unwrap();
        let chain = Chain::parse(&value, PID);
        assert!(chain.handed_off_to("tool", Path::new("/wrapper/tool")));
        assert!(!chain.handed_off_to("tool", Path::new("/usr/bin/tool")));
        assert!(!chain.handed_off_to("other", Path::new("/wrapper/tool")));
        assert!(!Chain::parse(&value, PID + 1).handed_off_to("tool", Path::new("/wrapper/tool")));
    }

    #[test]
    fn command_name_is_part_of_the_handoff() {
        let value = start().extended("one", Path::new("/wrapper")).unwrap();
        assert!(
            Chain::parse(&value, PID)
                .extended("two", Path::new("/wrapper"))
                .is_ok()
        );
    }

    #[test]
    fn malformed_values_start_a_new_chain() {
        for value in ["", "invalid", "{}", r#"{"pid":4242,"handoffs":null}"#] {
            let chain = Chain::parse(value, PID);
            assert!(chain.handoffs.is_empty());
            assert_eq!(chain.pid, PID);
        }
    }

    #[test]
    fn handoffs_preserve_delimiters_and_non_utf8_paths() {
        let one = Path::new(OsStr::from_bytes(b"/w/\xff\x1f\x1e"));
        let two = Path::new(OsStr::from_bytes(b"/w/\xfe\x1f\x1e"));
        let mut value = String::new();
        for _ in 0..MAX_REPEATS {
            value = Chain::parse(&value, PID).extended("tool", one).unwrap();
        }
        assert!(Chain::parse(&value, PID).extended("tool", two).is_ok());
        assert!(Chain::parse(&value, PID).extended("tool", one).is_err());
    }

    #[test]
    fn nested_handoffs_of_one_command_are_bounded() {
        let mut value = String::new();
        for n in 0..MAX_NESTING {
            // The program handed the command may differ each time.
            value = nested(&value, "tool", Path::new(&format!("/w/{n}/tool"))).unwrap();
        }
        let err = nested(&value, "tool", Path::new("/w/tool")).unwrap_err();
        assert!(err.to_string().contains("recursion detected for tool"));
        assert!(nested(&value, "other", Path::new("/w/other")).is_ok());
    }

    #[test]
    fn malformed_nesting_starts_a_new_count() {
        for value in ["", "invalid", "[]", r#"{"tool":-1}"#] {
            assert_eq!(
                nested(value, "tool", Path::new("/w/tool")).unwrap(),
                r#"{"tool":1}"#
            );
        }
    }
}
