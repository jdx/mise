//! Copying a repository into another object format (`sha1` to `sha256`, or
//! back). Every object gets a new id, so the copy reports each commit's and
//! blob's old and new id, and a commit message that names an earlier commit
//! can be rewritten to name its copy.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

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
            commits: vec![],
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
        let (mut map, commits) = copied?;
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
        self.pair_trees(dest, &commits, &mut map)?;
        Ok(map)
    }

    /// Adds the trees to `map` by walking each copied commit's tree beside
    /// the original's, entry by entry, checking every pair already known.
    ///
    /// fast-import drops a directory that holds no file at any depth (an
    /// empty tree, or one holding only such directories), so the copy may
    /// lack one; every other entry must be there.
    fn pair_trees(
        &self,
        dest: &GitPlumbing,
        commits: &[(String, String)],
        map: &mut ObjectMap,
    ) -> Result<()> {
        // the original is only read; the copy gets the object written
        let old_empty = self
            .output_str(PlumbingCall::new(["hash-object", "-t", "tree", "--stdin"]).stdin(b""))?;
        let new_empty = dest.output_str(PlumbingCall::new(["mktree"]).stdin(b""))?;
        map.insert(old_empty.clone(), new_empty);
        let (mut old_objects, mut new_objects) = (Batch::open(self)?, Batch::open(dest)?);
        let mut trees = vec![];
        for (old, new) in commits {
            trees.push((old_objects.commit_tree(old)?, new_objects.commit_tree(new)?));
        }
        while let Some((old, new)) = trees.pop() {
            match map.get(&old) {
                Some(known) if *known != new => {
                    bail!("the copy of {old} is {known}, but a copied commit holds {new}")
                }
                Some(_) => continue,
                None => {
                    map.insert(old.clone(), new.clone());
                }
            }
            let copied = new_objects.tree(&new)?;
            for (mode, name, old_id) in old_objects.tree(&old)? {
                let Some((_, _, new_id)) = copied.iter().find(|(_, other, _)| *other == name)
                else {
                    if mode == "40000"
                        && (old_id == old_empty || old_objects.holds_no_file(&old_id)?)
                    {
                        continue;
                    }
                    bail!(
                        "the copy of tree {old} lacks {:?}",
                        String::from_utf8_lossy(&name)
                    );
                };
                match mode.as_str() {
                    "160000" => {}
                    "40000" => trees.push((old_id, new_id.clone())),
                    _ => match map.get(&old_id) {
                        Some(known) if known != new_id => {
                            bail!(
                                "the copy of {old_id} is {known}, but a copied tree holds {new_id}"
                            )
                        }
                        Some(_) => {}
                        None => {
                            map.insert(old_id, new_id.clone());
                        }
                    },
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

/// A `git cat-file --batch` process, reading objects one at a time.
struct Batch {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Batch {
    fn open(repo: &GitPlumbing) -> Result<Self> {
        let mut child = repo
            .command(&PlumbingCall::new(["cat-file", "--batch"]))?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .wrap_err("starting git cat-file")?;
        let input = child.stdin.take().expect("stdin was piped");
        let output = BufReader::new(child.stdout.take().expect("stdout was piped"));
        Ok(Self {
            child,
            input,
            output,
        })
    }

    /// The object's type and content.
    fn read(&mut self, id: &str) -> Result<(String, Vec<u8>)> {
        writeln!(self.input, "{id}")?;
        self.input.flush()?;
        let mut header = String::new();
        self.output.read_line(&mut header)?;
        let mut fields = header.split_whitespace();
        let (Some(_), Some(kind), Some(size)) = (fields.next(), fields.next(), fields.next())
        else {
            bail!("cannot read object {id}: {}", header.trim());
        };
        let size: usize = size.parse()?;
        let mut content = vec![0; size + 1];
        self.output.read_exact(&mut content)?;
        content.pop();
        Ok((kind.to_string(), content))
    }

    fn commit_tree(&mut self, commit: &str) -> Result<String> {
        let (kind, content) = self.read(commit)?;
        String::from_utf8_lossy(&content)
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("tree "))
            .filter(|_| kind == "commit")
            .map(str::to_string)
            .ok_or_else(|| eyre!("{commit} is not a commit"))
    }

    /// Whether a tree holds no file, nor a link to another repository, at
    /// any depth.
    fn holds_no_file(&mut self, tree: &str) -> Result<bool> {
        for (mode, _, id) in self.tree(tree)? {
            if mode != "40000" || !self.holds_no_file(&id)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// A tree's entries as `(mode, name, id)`; a directory's mode is
    /// `40000`, as git stores it.
    fn tree(&mut self, tree: &str) -> Result<Vec<(String, Vec<u8>, String)>> {
        let (kind, content) = self.read(tree)?;
        if kind != "tree" {
            bail!("{tree} is not a tree");
        }
        let id_len = tree.len() / 2;
        let mut entries = vec![];
        let mut rest = content.as_slice();
        while !rest.is_empty() {
            let malformed = || eyre!("malformed tree {tree}");
            let space = rest.iter().position(|b| *b == b' ').ok_or_else(malformed)?;
            let nul = rest.iter().position(|b| *b == 0).ok_or_else(malformed)?;
            if nul < space || rest.len() < nul + 1 + id_len {
                return Err(malformed());
            }
            let id: String = rest[nul + 1..nul + 1 + id_len]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            entries.push((
                String::from_utf8_lossy(&rest[..space]).into_owned(),
                rest[space + 1..nul].to_vec(),
                id,
            ));
            rest = &rest[nul + 1 + id_len..];
        }
        Ok(entries)
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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
    /// Each commit's old and new id.
    commits: Vec<(String, String)>,
    /// The mark, old id and whether it is a commit, of the last object,
    /// resolved when the next command starts and the object is complete.
    pending: Option<(String, Option<String>, bool)>,
    /// The destination's object format, for gitlinks.
    format: String,
}

impl<R: Read, A: Read> Stream<R, A> {
    fn copy(
        mut self,
        message: &mut impl FnMut(&[u8], &ObjectMap) -> Vec<u8>,
    ) -> Result<(ObjectMap, Vec<(String, String)>)> {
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
                self.pending = Some((mark.to_string(), None, in_commit));
            } else if let Some(oid) = command.strip_prefix("original-oid ") {
                if let Some((_, old, _)) = &mut self.pending {
                    *old = Some(oid.to_string());
                }
                // fast-import ignores it; nothing more to pass on
                continue;
            } else if let Some(rest) = command.strip_prefix("M 160000 ") {
                // a gitlink keeps its foreign commit id, which may not fit;
                // the path after it is passed on as it is, in any encoding
                let commit = rest
                    .split_once(' ')
                    .map(|(commit, _)| commit)
                    .ok_or_else(|| eyre!("unexpected fast-export line {command:?}"))?;
                let path = &line["M 160000 ".len() + commit.len() + 1..];
                write!(
                    self.output,
                    "M 160000 {} ",
                    gitlink_id(commit, &self.format)
                )?;
                self.output.write_all(path)?;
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
        Ok((self.map, self.commits))
    }

    fn resolve(&mut self) -> Result<()> {
        let Some((mark, old, commit)) = self.pending.take() else {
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
        if commit {
            self.commits.push((old.clone(), new.to_string()));
        }
        self.map.insert(old, new.to_string());
        Ok(())
    }
}
