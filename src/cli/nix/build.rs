use jdx_err::Result;

/// [experimental] Build a local flake package using the signed Nix cache
///
/// Like Nix, mise installs what the signed cache has and builds the rest in a
/// sandbox with no network, credentials or home directory: Bubblewrap on
/// Linux, Seatbelt on macOS. It lists
/// what it will download and build first. Uncached fixed outputs, such as
/// source tarballs, are downloaded over HTTPS and checked against their pinned
/// hashes. For those mise cannot download itself, such as npm dependencies,
/// their own builder runs in the sandbox with network access, as in Nix, and
/// its result is checked too. Use --no-build or nix.local_builds = false to only
/// substitute.
/// Offline, an earlier local build is verified and reused without building.
///
/// After an update that changes how mise makes packages run outside
/// /nix/store, the next build makes a new copy from the kept originals, once,
/// without building again. It downloads only a flake input that a local build
/// needs and that is no longer cached. The earlier copy stays where it is.
/// If a local build can't be copied again, because an original is missing or
/// there is too little space, mise warns and prints the earlier path.
///
/// Prints the absolute path of a private copy that remains available after
/// mise exits. On supported Linux filesystems and on macOS, repeated builds
/// of a cached output verify and reuse a signed copy. Changes to a retained
/// copy stop the build. When the host has labeled the copy so it cannot be
/// verified (macOS provenance, an SELinux label), the build makes a fresh
/// copy at a new path instead, and the labeled one is never used. Requires a
/// trusted flake on Linux or macOS. No hooks run, and no result link is made
/// in the checkout unless --out-link names one.
///
/// After a build, at most once a day, mise removes build outputs that no
/// --out-link points into and no build has used for seven days, up to eight
/// at a time. Use --out-link to keep one; a printed path or a link you made
/// or moved yourself does not. Outputs built by earlier mise versions are
/// never removed. Set MISE_NIX_AUTO_GC=0 to disable this. A custom
/// MISE_NIX_ROOT is never cleaned.
///
/// It also removes the sources and tools it kept of local builds that
/// nothing used for seven days, once a build of the same package from other
/// sources was used later or the project's folder is gone. An --out-link to
/// its output keeps them.
///
/// An older mise sharing the root does not record what it links or reuses.
/// Before cleanup runs again, repeat those builds with --out-link using this
/// version, or set MISE_NIX_AUTO_GC=0.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise nix build", help = "Get the default package"),
    example(
        "mise nix build '.#zlib' --output dev",
        help = "Get the development output"
    ),
    example(
        "mise nix build -o result",
        help = "Also link ./result to the built output"
    )
)]
pub(super) struct Build {
    #[usage(flatten)]
    source: super::Source,

    /// Select one output instead of the package’s default output
    #[usage(long, value_name = "NAME")]
    output: Option<String>,

    /// Also make a symlink at PATH to the built output. Only a symlink
    /// already at PATH is replaced; anything else there is refused. If
    /// another process puts something else at PATH while mise replaces the
    /// link, mise keeps that in a .mise-link-* directory beside PATH and
    /// names it.
    #[usage(short = 'o', long, value_name = "PATH")]
    out_link: Option<std::path::PathBuf>,

    /// Set by the root -n. A build has no preview, so -o refuses it.
    #[usage(skip)]
    preview: bool,

    #[usage(flatten)]
    approvals: Approvals,
}

/// Builder and input permissions shared by packages and applications.
#[derive(Debug, usage_rs::Args)]
pub(super) struct Approvals {
    /// Never build: use the signed cache, and fail, naming what is missing. Like
    /// nix.local_builds = false. To evaluate the flake, mise still downloads
    /// pinned sources if it can check their contents, from hosts that the
    /// flake's code chooses
    #[usage(long)]
    pub(super) no_build: bool,

    /// Allow local builds to use one independently verified shallow
    /// Git tree. Repeat root=SRI,url=HTTPS,rev=SHA1,lastModified=SECONDS,narHash=SRI
    /// for each tree the selection demands (up to 32). All evaluated code
    /// can read these trees. Repeat the exact grants for offline replay.
    #[usage(long, value_name = "PIN", conflicts = ["no_build", "public_go_module", "go_vendor", "go_toolchain"])]
    allow_shallow_git: Vec<String>,

    /// For local builds, allow only this exact public Go module and version
    /// to be sent to proxy.golang.org for a missing gomod2nix input
    /// or a missing --go-vendor input (.mod and .zip files).
    /// Repeat for each public module and repeat the approvals offline.
    /// Never supply private names. The only redirect followed is the
    /// proxy's own HTTPS hop to its storage.googleapis.com bucket. No fallback
    /// to Go or Git.
    #[usage(long, value_name = "MODULE@VERSION", conflicts = ["no_build"])]
    public_go_module: Vec<String>,

    /// With --go-vendor, approve sending ALL module names and versions in
    /// the snapshot's root go.sum to proxy.golang.org, including go.mod-only
    /// entries. Never use this for private modules. First review every line
    /// of go.sum in the selected flake root. From that directory, run
    /// sha256sum go.sum (on macOS, shasum -a 256 go.sum) and supply its
    /// 64 hex digits.
    /// Repeat that reviewed digest offline. Do not compute it inline or
    /// combine it with --public-go-module.
    #[usage(long, value_name = "SHA256", requires = "go_vendor", var_max = 1)]
    public_go_sum: Vec<String>,

    /// On Linux, allow vendoring only this exact /nix/store/...-go-modules.drv
    /// after a signed cache 404. Requires local builds, --go-toolchain and
    /// either --public-go-module for every version or --public-go-sum.
    /// Repeat all approvals for offline reuse.
    #[usage(long, value_name = "DRV", conflicts = ["no_build"])]
    go_vendor: Option<String>,

    /// Authorize the signed Go store path declared by --go-vendor.
    /// Its bin/go runs offline in Bubblewrap against verified module files.
    #[usage(long, value_name = "STORE_PATH", conflicts = ["no_build"])]
    go_toolchain: Option<String>,
}

#[cfg(nix_store)]
impl From<Approvals> for crate::backend::nix_flake::BuildOptions {
    fn from(args: Approvals) -> Self {
        Self {
            build_local: crate::backend::nix_flake::local_builds_enabled(args.no_build),
            allow_shallow_git: args.allow_shallow_git,
            public_go_module: args.public_go_module,
            public_go_sum: args.public_go_sum.into_iter().next(),
            go_vendor: args.go_vendor,
            go_toolchain: args.go_toolchain,
        }
    }
}

impl Build {
    #[cfg(nix_store)]
    pub(super) async fn run(self) -> Result<()> {
        jdx_err::ensure!(
            !(self.preview && self.out_link.is_some()),
            "mise nix build has no dry run, so -n cannot preview --out-link; run it without -n"
        );
        let config = crate::config::Config::get().await?;
        let (path, cleanup, held) = crate::backend::nix_flake::build(
            config,
            self.source.request(self.approvals.no_build)?,
            self.output,
            self.approvals.into(),
        )
        .await?;
        if let Some(link) = &self.out_link {
            use jdx_err::WrapErr;
            let link = crate::backend::nix_flake::link_location(link)
                .wrap_err_with(|| format!("linking {}", link.display()))?;
            // Recorded first: a link cleanup does not know of would dangle.
            crate::backend::nix_flake::keep_build(&path, Some(&link))?;
            out_link(&path, &link)?;
        }
        miseprintln!("{}", path.display());
        // Last, so the result is not held back by what cleanup removes.
        drop(held);
        if let Some(root) = cleanup {
            crate::backend::nix_flake::clean_builds(&root);
        }
        Ok(())
    }

    #[cfg(not(nix_store))]
    pub(super) async fn run(self) -> Result<()> {
        jdx_err::bail!(
            "building Nix flake packages requires mise's Nix backend (Linux or macOS, built with the `nix` feature)"
        )
    }
}

impl Build {
    pub(super) fn inherit_dry_run(&mut self, dry_run: bool) {
        self.preview |= dry_run;
    }
}

/// Point `link` at `target`, replacing only a symlink that is already there.
///
/// Anything else at `link` is refused before mise touches it. A new link is
/// created only where nothing is. An existing symlink is replaced by an
/// atomic swap (RENAME_EXCHANGE on Linux, RENAME_SWAP on macOS) with a link
/// made in a fresh private directory beside it: never by a rename over
/// whatever is there, and never by deleting a path found by its name. If
/// another process puts something other than a symlink at `link` between
/// the check and the swap, it is kept in that directory and named, not
/// swapped back over a change that may be newer still.
#[cfg(nix_store)]
fn out_link(target: &std::path::Path, link: &std::path::Path) -> Result<()> {
    out_link_with(target, link, || {})
}

/// `out_link`, running `between` after the check and before the swap, where
/// tests stand in for another process.
#[cfg(nix_store)]
fn out_link_with(
    target: &std::path::Path,
    link: &std::path::Path,
    mut between: impl FnMut(),
) -> Result<()> {
    use jdx_err::WrapErr;
    use rustix::{
        fs::{CWD, RenameFlags, renameat_with},
        io::Errno,
    };
    use std::os::unix::fs::symlink;
    let context = || format!("linking {}", link.display());
    let parent = match link.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => std::path::Path::new("."),
    };
    // Each pass either finishes or saw `link` vanish after finding it.
    for _ in 0..3 {
        match symlink(target, link) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err).wrap_err_with(context),
        }
        match link.symlink_metadata() {
            Ok(meta) if meta.is_symlink() => {}
            Ok(_) => jdx_err::bail!("{} exists and is not a symlink", link.display()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err).wrap_err_with(context),
        }
        // Created exclusively, so it is never `link` or anything else's;
        // dropping it removes it with whatever the swap put inside.
        let scratch = tempfile::Builder::new()
            .prefix(".mise-link-")
            .tempdir_in(parent)
            .wrap_err_with(context)?;
        let temp = scratch.path().join("link");
        symlink(target, &temp).wrap_err_with(context)?;
        between();
        match renameat_with(CWD, &temp, CWD, link, RenameFlags::EXCHANGE) {
            Ok(()) => {}
            Err(Errno::NOENT) => continue,
            Err(err) => {
                return Err(std::io::Error::from(err)).wrap_err_with(|| {
                    format!(
                        "replacing {} atomically; remove it and run the build again",
                        link.display()
                    )
                });
            }
        }
        // `temp` now holds what was at `link`: the old link, unless something
        // else arrived after the check.
        if temp.symlink_metadata().is_ok_and(|meta| meta.is_symlink()) {
            return Ok(());
        }
        let kept = scratch.keep().join("link");
        jdx_err::bail!(
            "{} changed to something other than a symlink while it was linked; \
             it now links to the build, and what had appeared there is at {}",
            link.display(),
            kept.display()
        );
    }
    jdx_err::bail!("{} kept changing while it was linked", link.display())
}

#[cfg(nix_store)]
#[test]
fn out_link_replaces_only_a_symlink() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (first, second) = (dir.path().join("first"), dir.path().join("second"));
    let link = dir.path().join("result");
    out_link(&first, &link)?;
    assert_eq!(std::fs::read_link(&link)?, first);
    out_link(&second, &link)?;
    assert_eq!(std::fs::read_link(&link)?, second);
    // A dangling link is a symlink too.
    std::fs::remove_file(&link)?;
    std::os::unix::fs::symlink(dir.path().join("gone"), &link)?;
    out_link(&first, &link)?;
    assert_eq!(std::fs::read_link(&link)?, first);
    // Anything else is swapped back untouched, and no temporary link stays.
    let file = dir.path().join("file");
    std::fs::write(&file, "kept")?;
    let err = out_link(&first, &file).unwrap_err();
    assert!(err.to_string().contains("is not a symlink"), "{err:#}");
    assert_eq!(std::fs::read_to_string(&file)?, "kept");
    let sub = dir.path().join("dir");
    std::fs::create_dir(&sub)?;
    std::fs::write(sub.join("inside"), "kept")?;
    assert!(out_link(&first, &sub).is_err());
    assert_eq!(std::fs::read_to_string(sub.join("inside"))?, "kept");
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 3);
    // A destination named like mise's scratch space is just a destination.
    let scratchy = dir
        .path()
        .join(format!(".mise-link-{}", std::process::id()));
    out_link(&first, &scratchy)?;
    out_link(&second, &scratchy)?;
    assert_eq!(std::fs::read_link(&scratchy)?, second);
    std::fs::remove_file(&scratchy)?;
    // A name at the length limit can be replaced too.
    let long = dir.path().join("l".repeat(255));
    out_link(&first, &long)?;
    out_link(&second, &long)?;
    assert_eq!(std::fs::read_link(&long)?, second);
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 4);
    Ok(())
}

#[cfg(nix_store)]
#[test]
fn out_link_keeps_what_appears_during_the_swap() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (old, build) = (dir.path().join("old"), dir.path().join("build"));
    let link = dir.path().join("result");
    std::os::unix::fs::symlink(&old, &link)?;
    // Another process saves a file over the link after mise checked it.
    let err = out_link_with(&build, &link, || {
        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, "saved").unwrap();
    })
    .unwrap_err();
    assert_eq!(std::fs::read_link(&link)?, build);
    let kept = std::fs::read_dir(dir.path())?
        .map(|entry| entry.unwrap().path().join("link"))
        .find(|path| path.is_file())
        .expect("the saved file is kept");
    assert_eq!(std::fs::read_to_string(&kept)?, "saved");
    assert!(
        err.to_string().contains(&kept.display().to_string()),
        "{err:#}"
    );
    // Another process replaces the link with its own: that is a symlink,
    // which -o replaces, and nothing is left behind.
    let theirs = dir.path().join("theirs");
    out_link_with(&build, &link, || {
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&theirs, &link).unwrap();
    })?;
    assert_eq!(std::fs::read_link(&link)?, build);
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 2);
    Ok(())
}

#[test]
fn out_link_is_opt_in() {
    use crate::cli::{Cli, Commands};
    for (argv, link) in [
        (&["mise", "nix", "build"][..], None),
        (
            &["mise", "nix", "build", "-o", "result"][..],
            Some("result"),
        ),
        (
            &["mise", "nix", "build", "--out-link", "out"][..],
            Some("out"),
        ),
    ] {
        let argv = argv.iter().map(std::ffi::OsStr::new).collect::<Vec<_>>();
        let Some(Commands::Nix(nix)) = Cli::parse_from_argv(&argv).unwrap().command else {
            panic!("expected nix");
        };
        let super::Command::Build(args) = nix.command else {
            panic!("expected build");
        };
        assert_eq!(args.out_link.as_deref(), link.map(std::path::Path::new));
    }
}

#[tokio::test]
async fn root_preview_reaches_build() {
    use crate::cli::{Cli, Commands};
    for flag in ["-n", "--dry-run"] {
        let argv = ["mise", flag, "nix", "build", "-o", "result"].map(std::ffi::OsStr::new);
        let command = Cli::parse_from_argv(&argv)
            .unwrap()
            .get_command()
            .await
            .unwrap();
        let Commands::Nix(nix) = command else {
            panic!("expected nix");
        };
        let super::Command::Build(build) = nix.command else {
            panic!("expected build");
        };
        assert!(build.preview, "{flag}");
    }
}

#[test]
fn explicit_go_vendor_flags() {
    use crate::cli::{Cli, Commands};
    let argv = [
        "mise",
        "nix",
        "build",
        ".#demo",
        "--go-vendor",
        "vendor.drv",
        "--go-toolchain",
        "toolchain",
        "--public-go-module",
        "example.org/demo@v1.0.0",
        "--public-go-module",
        "example.org/lib@v1.1.0",
    ]
    .map(std::ffi::OsStr::new);
    let Some(Commands::Nix(nix)) = Cli::parse_from_argv(&argv).unwrap().command else {
        panic!("expected flake");
    };
    let super::Command::Build(args) = nix.command else {
        panic!("expected build");
    };
    assert!(!args.approvals.no_build);
    assert_eq!(args.approvals.go_vendor.as_deref(), Some("vendor.drv"));
    assert_eq!(args.approvals.go_toolchain.as_deref(), Some("toolchain"));
    assert_eq!(
        args.approvals.public_go_module,
        ["example.org/demo@v1.0.0", "example.org/lib@v1.1.0"]
    );
}

#[test]
fn shallow_git_flags_preserve_independent_pins() {
    use crate::cli::{Cli, Commands};
    let argv = [
        "mise",
        "nix",
        "build",
        ".#demo",
        "--allow-shallow-git",
        "root=a,url=b,rev=c,lastModified=1,narHash=d=",
        "--allow-shallow-git",
        "root=a,url=e,rev=f,lastModified=2,narHash=g=",
    ]
    .map(std::ffi::OsStr::new);
    let Some(Commands::Nix(nix)) = Cli::parse_from_argv(&argv).unwrap().command else {
        panic!("expected flake")
    };
    let super::Command::Build(args) = nix.command else {
        panic!("expected build")
    };
    assert_eq!(
        args.approvals.allow_shallow_git,
        [
            "root=a,url=b,rev=c,lastModified=1,narHash=d=",
            "root=a,url=e,rev=f,lastModified=2,narHash=g=",
        ]
    );
    assert!(!args.approvals.no_build && args.approvals.public_go_module.is_empty());
}

#[test]
fn reviewed_sum_option() {
    use crate::cli::{Cli, Commands};
    let digest = "a1".repeat(32);
    let argv = [
        "mise",
        "nix",
        "build",
        "--go-vendor",
        "vendor.drv",
        "--go-toolchain",
        "tool",
        "--public-go-sum",
        &digest,
    ]
    .map(std::ffi::OsStr::new);
    let Some(Commands::Nix(nix)) = Cli::parse_from_argv(&argv).unwrap().command else {
        panic!("expected flake");
    };
    let super::Command::Build(args) = nix.command else {
        panic!("expected build")
    };
    assert_eq!(args.approvals.public_go_sum, [digest.as_str()]);
    let mut duplicate = argv.to_vec();
    duplicate.extend_from_slice(&argv[7..]);
    assert!(Cli::parse_from_argv(&duplicate).is_err());
    assert!(args.approvals.public_go_module.is_empty());
}
