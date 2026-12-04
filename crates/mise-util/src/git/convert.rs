//! Copying a repository into another object format (`sha1` to `sha256`, or
//! back). Every object gets a new id, so the copy reports each commit's and
//! blob's old and new id, and a commit message that names an earlier commit
//! can be rewritten to name its copy.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Stdio};

use eyre::{Result, WrapErr, bail, eyre};

use super::{GitPlumbing, PlumbingCall};

/// Old object id to new object id, for every object copied.
pub type ObjectMap = BTreeMap<String, String>;

/// The id a gitlink records in a repository of `format`. A gitlink names a
/// commit of another repository, which may use the other object format; its
/// id is then replaced by a stand-in of the right length, derived from it so
/// the same commit always gets the same stand-in.
pub fn gitlink_id(commit: &str, format: &str) -> String {
    let len = if format == "sha256" { 64 } else { 40 };
    match commit.len() {
        n if n == len => commit.to_string(),
        n if n > len => commit[..len].to_string(),
        _ => crate::hash::hash_sha256_to_str(commit)[..len].to_string(),
    }
}

impl GitPlumbing {
    /// Copies every commit reachable from a ref of this repository, and the
    /// refs themselves, into `dest`: an empty repository, normally of the
    /// other object format. `message` may rewrite a commit message given the
    /// ids copied so far (a commit's ancestors are always copied before it).
    ///
    /// Refs to blobs and trees are copied too; an annotated tag is refused,
    /// since nothing mise writes uses one.
    pub fn copy_into(
        &self,
        dest: &GitPlumbing,
        mut message: impl FnMut(&[u8], &ObjectMap) -> Vec<u8>,
    ) -> Result<ObjectMap> {
        let refs = self.refs()?;
        let format = dest.object_format()?;
        if refs.iter().any(|(_, kind, _)| kind == "tag") {
            bail!("cannot convert a repository that holds annotated tags");
        }
        let mut export = self
            .command(&PlumbingCall::new([
                "fast-export",
                "--all",
                "--show-original-ids",
                "--signed-tags=strip",
                "--use-done-feature",
            ]))?
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .wrap_err("starting git fast-export")?;
        let mut import = dest
            .command(&PlumbingCall::new(["fast-import", "--quiet", "--done"]))?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .wrap_err("starting git fast-import")?;
        let export_errors = drain(&mut export);
        let import_errors = drain(&mut import);
        let copied = Stream {
            input: BufReader::new(export.stdout.take().expect("stdout was piped")),
            output: import.stdin.take().expect("stdin was piped"),
            answers: BufReader::new(import.stdout.take().expect("stdout was piped")),
            map: ObjectMap::new(),
            pending: None,
            format: format.clone(),
        }
        .copy(&mut message);
        let exported = export.wait()?;
        let imported = import.wait()?;
        let export_errors = export_errors.join().unwrap_or_default();
        let import_errors = import_errors.join().unwrap_or_default();
        if !exported.success() {
            bail!("git fast-export failed: {}", export_errors.trim());
        }
        if !imported.success() {
            bail!("git fast-import failed: {}", import_errors.trim());
        }
        let mut map = copied?;
        // fast-export skips refs that name a blob or a tree
        for (name, kind, oid) in refs {
            let new = match kind.as_str() {
                "commit" => map
                    .get(&oid)
                    .cloned()
                    .ok_or_else(|| eyre!("{name} was not copied"))?,
                _ => {
                    let new = self.copy_object(dest, &oid, &format, &mut map)?;
                    dest.run(PlumbingCall::new(["update-ref", &name, &new]))?;
                    new
                }
            };
            let copied = dest.output_str(PlumbingCall::new(["rev-parse", "--verify", &name]))?;
            if copied != new {
                bail!("{name} was copied as {copied}, not {new}");
            }
        }
        self.pair_objects(dest, &mut map)?;
        Ok(map)
    }

    /// Adds the trees to `map`. Both repositories hold the same history, so
    /// they list their objects in the same order: each old object pairs with
    /// the new one at the same position, and every pair already known is
    /// checked against it.
    fn pair_objects(&self, dest: &GitPlumbing, map: &mut ObjectMap) -> Result<()> {
        let list = |repo: &GitPlumbing| {
            repo.output(PlumbingCall::new(["rev-list", "--objects", "--all"]))
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        };
        let (old, new) = (list(self)?, list(dest)?);
        let (old, new): (Vec<_>, Vec<_>) = (old.lines().collect(), new.lines().collect());
        if old.len() != new.len() {
            bail!("the copy holds {} objects, not {}", new.len(), old.len());
        }
        for (old, new) in old.iter().zip(&new) {
            let (old_id, old_path) = old.split_once(' ').unwrap_or((old, ""));
            let (new_id, new_path) = new.split_once(' ').unwrap_or((new, ""));
            if old_path != new_path {
                bail!("the copy lists {new_path:?} where the original lists {old_path:?}");
            }
            match map.get(old_id) {
                Some(known) if known != new_id => {
                    bail!("the copy of {old_id} is {known}, but it is listed as {new_id}")
                }
                Some(_) => {}
                None => {
                    map.insert(old_id.to_string(), new_id.to_string());
                }
            }
        }
        Ok(())
    }

    /// Every ref as `(name, object type, object id)`.
    fn refs(&self) -> Result<Vec<(String, String, String)>> {
        Ok(self
            .output_str(PlumbingCall::new([
                "for-each-ref",
                "--format=%(refname) %(objecttype) %(objectname)",
            ]))?
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(3, ' ');
                Some((
                    parts.next()?.to_string(),
                    parts.next()?.to_string(),
                    parts.next()?.to_string(),
                ))
            })
            .collect())
    }

    /// Copies one blob or tree, and a tree's entries, into `dest`.
    fn copy_object(
        &self,
        dest: &GitPlumbing,
        oid: &str,
        format: &str,
        map: &mut ObjectMap,
    ) -> Result<String> {
        if let Some(new) = map.get(oid) {
            return Ok(new.clone());
        }
        let kind = self.output_str(PlumbingCall::new(["cat-file", "-t", oid]))?;
        let new = match kind.as_str() {
            "blob" => {
                let bytes = self.output(PlumbingCall::new(["cat-file", "blob", oid]))?;
                dest.output_str(PlumbingCall::new(["hash-object", "-w", "--stdin"]).stdin(&bytes))?
            }
            "tree" => {
                let listing = self.output(PlumbingCall::new(["ls-tree", "-z", oid]))?;
                let mut entries = Vec::new();
                for entry in listing.split(|byte| *byte == 0).filter(|e| !e.is_empty()) {
                    let tab = entry
                        .iter()
                        .position(|byte| *byte == b'\t')
                        .ok_or_else(|| eyre!("unexpected ls-tree output"))?;
                    let header = String::from_utf8_lossy(&entry[..tab]).to_string();
                    let mut fields = header.split(' ');
                    let (Some(mode), Some(_), Some(child)) =
                        (fields.next(), fields.next(), fields.next())
                    else {
                        bail!("unexpected ls-tree output");
                    };
                    let (kind, child) = match mode {
                        "160000" => ("commit", gitlink_id(child, format)),
                        "040000" => ("tree", self.copy_object(dest, child, format, map)?),
                        _ => ("blob", self.copy_object(dest, child, format, map)?),
                    };
                    entries.extend_from_slice(format!("{mode} {kind} {child}\t").as_bytes());
                    entries.extend_from_slice(&entry[tab + 1..]);
                    entries.push(0);
                }
                dest.output_str(PlumbingCall::new(["mktree", "-z"]).stdin(&entries))?
            }
            other => bail!("cannot copy a ref to a {other}"),
        };
        map.insert(oid.to_string(), new.clone());
        Ok(new)
    }
}

fn drain(child: &mut Child) -> std::thread::JoinHandle<String> {
    let mut stderr = child.stderr.take().expect("stderr was piped");
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    })
}

/// A fast-export stream passed to fast-import, asking fast-import for each
/// object's new id once it is written.
struct Stream<R, A> {
    input: BufReader<R>,
    output: ChildStdin,
    answers: BufReader<A>,
    map: ObjectMap,
    /// The mark and old id of the last object, resolved when the next
    /// command starts and the object is complete.
    pending: Option<(String, Option<String>)>,
    /// The destination's object format, for gitlinks.
    format: String,
}

impl<R: Read, A: Read> Stream<R, A> {
    fn copy(mut self, message: &mut impl FnMut(&[u8], &ObjectMap) -> Vec<u8>) -> Result<ObjectMap> {
        let mut in_commit = false;
        let mut line = Vec::new();
        loop {
            line.clear();
            if self.input.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            let text = String::from_utf8_lossy(&line).to_string();
            let command = text.trim_end_matches('\n');
            if [
                "blob",
                "reset ",
                "commit ",
                "tag ",
                "done",
                "feature ",
                "progress ",
            ]
            .iter()
            .any(|start| command == start.trim_end() || command.starts_with(start))
            {
                self.resolve()?;
                in_commit = command.starts_with("commit ");
            }
            if let Some(mark) = command.strip_prefix("mark ") {
                self.pending = Some((mark.to_string(), None));
            } else if let Some(oid) = command.strip_prefix("original-oid ") {
                if let Some((_, old)) = &mut self.pending {
                    *old = Some(oid.to_string());
                }
                // fast-import ignores it; nothing more to pass on
                continue;
            } else if let Some(rest) = command.strip_prefix("M 160000 ") {
                // a gitlink keeps its foreign commit id, which may not fit
                let (commit, path) = rest
                    .split_once(' ')
                    .ok_or_else(|| eyre!("unexpected fast-export line {command:?}"))?;
                let commit = gitlink_id(commit, &self.format);
                writeln!(self.output, "M 160000 {commit} {path}")?;
                continue;
            } else if let Some(size) = command.strip_prefix("data ") {
                let size: usize = size
                    .parse()
                    .map_err(|_| eyre!("unexpected fast-export data header {command:?}"))?;
                let mut bytes = vec![0; size];
                self.input.read_exact(&mut bytes)?;
                if in_commit {
                    // the commit's message is its only data
                    bytes = message(&bytes, &self.map);
                    in_commit = false;
                }
                writeln!(self.output, "data {}", bytes.len())?;
                self.output.write_all(&bytes)?;
                continue;
            }
            self.output.write_all(&line)?;
        }
        self.resolve()?;
        self.output.flush()?;
        drop(self.output);
        Ok(self.map)
    }

    fn resolve(&mut self) -> Result<()> {
        let Some((mark, old)) = self.pending.take() else {
            return Ok(());
        };
        let Some(old) = old else {
            bail!("git fast-export gave mark {mark} no original id");
        };
        writeln!(self.output, "get-mark {mark}")?;
        self.output.flush()?;
        let mut answer = String::new();
        self.answers.read_line(&mut answer)?;
        let new = answer.trim();
        if new.is_empty() {
            bail!("git fast-import did not report the id of {old}");
        }
        self.map.insert(old, new.to_string());
        Ok(())
    }
}
