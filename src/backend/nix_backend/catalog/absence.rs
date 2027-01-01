//! Notes in mise's cache that nixpkgs does not have a tool for a platform. They only save
//! `mise install` from evaluating nixpkgs again for a platform that the lockfile already lists as
//! unsupported. The lockfile can't replace them: it does not say which mise found that out, and
//! an older one can have been wrong.
use super::{PlatformInfo, Source, native};
use crate::build_time::BUILD_TIME;
use crate::version::VERSION;
use jdx_err::{Result, err};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// What the answer depends on. A note for anything else is not used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Question {
    /// The version and the build, since another one can evaluate more.
    mise: String,
    /// The checksum of the nixpkgs source.
    nixpkgs: String,
    index: String,
    tool: String,
    version: String,
    platform: String,
    build: bool,
}

#[derive(Serialize, Deserialize)]
struct Note {
    question: Question,
    message: String,
}

pub(in super::super) struct Absence {
    path: PathBuf,
    question: Question,
}

impl Absence {
    /// The note in `dir` about `version` of the tool `name`. `pinned` is the lockfile entry whose
    /// nixpkgs is used instead of the current one.
    pub(in super::super) fn new(
        dir: &Path,
        name: &str,
        platform: &str,
        version: &str,
        pinned: Option<&PlatformInfo>,
        build: bool,
    ) -> Result<Self> {
        let nixpkgs = match pinned {
            Some(info) => {
                native::locked_source(info)?;
                (info.checksum.clone()).ok_or_else(|| err!("missing nixpkgs checksum"))?
            }
            None => native::checksum(&super::super::nixpkgs::source_hash()?)?,
        };
        let question = Question {
            mise: format!("{} {}", *VERSION, *BUILD_TIME),
            nixpkgs,
            index: format!("{:?}", Source::configured()?),
            tool: name.to_owned(),
            version: version.to_owned(),
            platform: platform.to_owned(),
            build,
        };
        // One file for each version and platform, so that a newer note replaces an older one.
        let file = Sha256::digest(serde_json::to_vec(&(name, version, platform))?);
        Ok(Self {
            path: dir.join(format!("nix-absent-{}.json", hex::encode(file))),
            question,
        })
    }

    /// The message that the tool is not available, if there is a note.
    pub(in super::super) fn read(&self) -> Option<String> {
        let note: Note = serde_json::from_slice(&std::fs::read(&self.path).ok()?).ok()?;
        (note.question == self.question).then_some(note.message)
    }

    /// Without the note, the next install only evaluates again.
    pub(in super::super) fn write(&self, message: &str) {
        let write = || -> Result<()> {
            let note = serde_json::to_vec(&Note {
                question: self.question.clone(),
                message: message.to_owned(),
            })?;
            if let Some(dir) = self.path.parent() {
                crate::file::create_dir_all(dir)?;
            }
            crate::file::write_atomic_unsynced(&self.path, note)
        };
        if let Err(error) = write() {
            debug!("not saving that a nix tool is not available: {error:#}");
        }
    }
}

/// A note says that the tool is not available, so nixpkgs was not evaluated.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(in super::super) struct Noted(pub(in super::super) String);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_answers_only_its_own_question() {
        let dir = tempfile::tempdir().unwrap();
        let question = Question {
            mise: "1".into(),
            nixpkgs: "sha256:a".into(),
            index: "Automatic".into(),
            tool: "strace".into(),
            version: "7.3".into(),
            platform: "macos-arm64".into(),
            build: false,
        };
        let path = dir.path().join("cache/note.json");
        let absence = |question: &Question| Absence {
            path: path.clone(),
            question: question.clone(),
        };
        let own = absence(&question);
        assert_eq!(own.read(), None);
        own.write("not there");
        assert_eq!(own.read().as_deref(), Some("not there"));

        let change: [fn(&mut Question); 7] = [
            |q| q.mise = "2".into(),
            |q| q.nixpkgs = "sha256:b".into(),
            |q| q.index = "Nixpkgs".into(),
            |q| q.tool = "ltrace".into(),
            |q| q.version = "7.4".into(),
            |q| q.platform = "linux-x64".into(),
            |q| q.build = true,
        ];
        for change in change {
            let mut other = question.clone();
            change(&mut other);
            assert_eq!(absence(&other).read(), None, "{other:?}");
        }

        // A damaged note is none, and a new one replaces it.
        for damaged in ["", "{", "{}", "[1]"] {
            std::fs::write(&path, damaged).unwrap();
            assert_eq!(own.read(), None, "{damaged}");
        }
        own.write("not there");
        assert!(own.read().is_some());

        // Neither is a folder that can't be written an error.
        std::fs::write(dir.path().join("file"), "").unwrap();
        let blocked = Absence {
            path: dir.path().join("file/note.json"),
            question,
        };
        blocked.write("not there");
        assert_eq!(blocked.read(), None);
    }
}
