//! What a cleanup kept because it could not check it, and what to do about
//! it, in words for the user.
use crate::backend::nix_backend::gc::DAMAGED;
use jdix_lib::nix::{Object, gc::KeptObject};
use std::path::Path;

/// One text for everything `kept` in `store`, or None if that is nothing.
/// `state` is what the store has and whether it lets `mise nix store repair`
/// set a package aside. Without it, the text gives no advice.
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
    for kept in kept {
        let path = store.join(name(&kept.store_path));
        let path = path.display();
        lines.push(format!("  {path}: {}", cause(&kept.reason)));
        let advice = state.and_then(|(objects, links)| advice(kept, objects, *links, &path));
        lines.extend(advice.map(|text| format!("    {text}")));
    }
    lines.push("If a newer mise installed one, update this mise instead".to_string());
    Some(lines.join("\n"))
}

fn advice(
    kept: &KeptObject,
    objects: &[Object],
    repairable: bool,
    path: &std::path::Display<'_>,
) -> Option<String> {
    // The reason says what to do, and a repair would refuse the package.
    if kept.reason.contains("is owned by another user") {
        return None;
    }
    // Without a package that another one refers to, every cleanup fails until
    // it is installed again. So don't suggest to take it away before those.
    let needed_by = objects.iter().find(|object| {
        object.store_path != kept.store_path && object.references.contains(&kept.store_path)
    });
    Some(match needed_by {
        Some(user) => format!(
            "{} still needs it. If no tool uses that, a later cleanup removes it, and then says \
             how to remove this one. Otherwise run `mise nix store repair {path}` and reinstall \
             the tools that use it",
            name(&user.store_path)
        ),
        None if repairable => format!(
            "run `mise nix store repair {path}` to move it out of the store, and reinstall any \
             tools it lists"
        ),
        None => "this older store can't set it aside. Remove it by hand only if no installed tool \
                 uses it and no other mise command runs"
            .into(),
    })
}

/// What is wrong, without the parts that name jdix's own API.
fn cause(reason: &str) -> String {
    if let Some((_, rest)) = reason.split_once(DAMAGED)
        && let Some((why, _)) = rest.split_once("). ")
    {
        return format!("its contents changed{why})");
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
