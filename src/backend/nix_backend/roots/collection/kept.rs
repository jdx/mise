//! What a cleanup kept because it could not check it, and what to do about
//! it, in words for the user.
use crate::backend::nix_backend::gc::DAMAGED;
use jdix_lib::nix::{Object, gc::KeptObject};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// One text for everything `kept` in `store`, or None if that is nothing.
/// `state` is what the store has and whether it lets `mise nix store repair`
/// set a package aside. Without it, the text doesn't say how to remove one.
pub(super) fn report(
    store: &Path,
    kept: &[KeptObject],
    state: Option<&(Vec<Object>, bool)>,
) -> Option<String> {
    if kept.is_empty() {
        return None;
    }
    let mut lines = vec![
        "these Nix packages stay in the store, with what they need, because they are damaged or \
         only a newer mise can check them. Everything else is cleaned up as usual:"
            .to_string(),
    ];
    let state = state.map(|(objects, repairable)| State::new(objects, kept, *repairable));
    for kept in kept {
        let path = store.join(name(&kept.store_path));
        let path = path.display();
        lines.push(format!("  {path}: {}", cause(&kept.reason)));
        // The reason says what to do, and a repair would refuse the package.
        if kept.reason.contains("is owned by another user") {
            continue;
        }
        let advice = (state.as_ref()).map(|state| state.advice(&kept.store_path, &path));
        let advice = if is_damaged(&kept.reason) {
            advice
        } else {
            // It can be fine, and what follows would take it from the newer mise.
            let update = "if a newer mise installed it, update this mise and leave the package";
            Some(match advice {
                Some(advice) => format!("{update}. If not, it is damaged: {advice}"),
                None => update.to_string(),
            })
        };
        lines.extend(advice.map(|text| format!("    {text}")));
    }
    Some(lines.join("\n"))
}

/// What decides how a package can leave the store.
struct State<'a> {
    objects: &'a [Object],
    /// What each kept package needs, itself included. All of that stays too.
    needs: Vec<(&'a str, HashSet<&'a str>)>,
    repairable: bool,
}

impl<'a> State<'a> {
    fn new(objects: &'a [Object], kept: &'a [KeptObject], repairable: bool) -> Self {
        let references: HashMap<&str, &[String]> = objects
            .iter()
            .map(|object| (object.store_path.as_str(), object.references.as_slice()))
            .collect();
        let needs = |root: &'a str| {
            let mut found = HashSet::from([root]);
            let mut next = vec![root];
            while let Some(path) = next.pop() {
                for path in references.get(path).copied().unwrap_or_default() {
                    if found.insert(path) {
                        next.push(path);
                    }
                }
            }
            (root, found)
        };
        Self {
            objects,
            needs: kept.iter().map(|kept| needs(&kept.store_path)).collect(),
            repairable,
        }
    }

    /// How to get the damaged `package` out of the store, which has it at `path`.
    fn advice(&self, package: &str, path: &std::path::Display<'_>) -> String {
        // Without a package that another one refers to, every cleanup fails until
        // it is installed again. So don't suggest to take it away before those.
        let mut users = self.objects.iter().filter(|object| {
            object.store_path != package && object.references.iter().any(|path| path == package)
        });
        let stays = |user: &Object| {
            let path = user.store_path.as_str();
            self.needs.iter().any(|(_, needs)| needs.contains(path))
        };
        // One that stays itself is no use to wait for, and can hide one that a tool uses.
        let user = users.clone().find(|user| !stays(user));
        if let Some(user) = user {
            // A repair only helps if a tool is reinstalled then, which restores this package.
            let used = if self.repairable {
                format!("run `mise nix store repair {path}` and reinstall the tools that use it")
            } else {
                "leave it, as this older store can't set it aside".to_string()
            };
            return format!(
                "{} still needs it. If a tool uses that, {used}. Otherwise a later cleanup removes \
                 it, unless another damaged package needs it, and then says how to remove this one",
                name(&user.store_path)
            );
        }
        if users.next().is_some() {
            let first = (self.needs.iter())
                .find(|(root, needs)| *root != package && needs.contains(package))
                .map_or(package, |(root, _)| root);
            return format!(
                "{} still needs it and stays as well. See to that one first, and the next \
                 cleanup says what to do about this one",
                name(first)
            );
        }
        if self.repairable {
            format!(
                "run `mise nix store repair {path}` to move it out of the store, and reinstall \
                 any tools it lists"
            )
        } else {
            "leave it, as this older store can't set it aside".into()
        }
    }
}

/// Whether the contents are not the recorded ones. Any other reason can also be something that
/// this version doesn't know.
fn is_damaged(reason: &str) -> bool {
    ["SHA-256 mismatch", "size mismatch", "size exceeded"]
        .iter()
        .any(|wrong| reason.contains(wrong))
}

/// What is wrong, without the parts that name jdix's own API.
fn cause(reason: &str) -> String {
    if let Some((_, rest)) = reason.split_once(DAMAGED)
        && let Some((why, _)) = rest.split_once("). ")
    {
        return if is_damaged(why) {
            format!("its contents changed{why})")
        } else {
            why.trim_start_matches(" (").to_string()
        };
    }
    reason
        .split(" Repair the object with Registry::repair")
        .next()
        .unwrap_or(reason)
        .trim_end_matches('.')
        .to_string()
}

fn name(store_path: &str) -> &str {
    store_path.strip_prefix("/nix/store/").unwrap_or(store_path)
}
