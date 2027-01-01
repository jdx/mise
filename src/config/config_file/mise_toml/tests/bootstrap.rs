//! The `[bootstrap]` section: reading it and editing its packages and taps.

use super::*;
use test_log::test;

#[tokio::test]
async fn test_bootstrap_packages() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        r#"
        [bootstrap.packages]
        "apt:libssl-dev" = "latest"
        "apt:curl" = "8.5.0-2"
        "brew:postgresql@17" = "latest"
        "brew-cask:1password" = { version = "latest", os = "macos", env = "work", adopt = true }
        "brew-cask:font-example" = { os = ["linux", "macos"] }
        "future-manager:whatever" = "latest"

        [bootstrap.brew]
        adopt = true

        [bootstrap.brew.taps]
        "railwaycat/emacsmacport" = "https://github.com/railwaycat/homebrew-emacsmacport"

        [bootstrap.repos]
        "~/src/dotfiles" = { url = "https://github.com/jdx/dotfiles.git", ref = "main" }

        [bootstrap.hooks.pre-packages]
        run = "echo preparing"

        [bootstrap.hooks.post-tools]
        run = ["echo one", "echo two"]
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let system = cf.bootstrap_config().unwrap();
    assert_eq!(
        system.packages.get("apt:libssl-dev").unwrap().version(),
        "latest"
    );
    assert!(matches!(
        system.packages.get("brew-cask:1password"),
        Some(mise_config::packages::PackageTomlConfig::Options(options))
            if options.adopt == Some(true) && options.env == ["work"]
    ));
    assert_eq!(
        system.packages.get("apt:curl").unwrap().version(),
        "8.5.0-2"
    );
    assert_eq!(
        system.packages.get("brew:postgresql@17").unwrap().version(),
        "latest"
    );
    assert_eq!(
        system
            .packages
            .get("brew-cask:1password")
            .unwrap()
            .version(),
        "latest"
    );
    assert_eq!(
        system
            .packages
            .get("brew-cask:font-example")
            .unwrap()
            .version(),
        "latest"
    );
    assert_eq!(
        system.brew.taps.get("railwaycat/emacsmacport").unwrap(),
        "https://github.com/railwaycat/homebrew-emacsmacport"
    );
    assert_eq!(system.brew.adopt, Some(true));
    let repo = system.repos.get("~/src/dotfiles").unwrap();
    assert_eq!(
        repo.url.as_deref(),
        Some("https://github.com/jdx/dotfiles.git")
    );
    assert_eq!(repo.git_ref.as_deref(), Some("main"));
    assert!(system.hooks.get("pre-packages").unwrap().is_table());
    assert!(system.hooks.get("post-tools").unwrap().is_table());
    assert_eq!(system.user.login_shell, None);
    // unknown managers parse fine (forward compatibility)
    assert_eq!(
        system
            .packages
            .get("future-manager:whatever")
            .unwrap()
            .version(),
        "latest"
    );

    // no [bootstrap] section -> None
    file::write(&p, "[tools]\n").unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    assert!(cf.bootstrap_config().is_none());
    file::remove_file(&p).unwrap();
}

#[test]
fn test_bootstrap_brew_adopt_is_not_reported_as_unknown() {
    let des = toml::Deserializer::parse(
        r#"
            [bootstrap.brew]
            adopt = true
            "#,
    )
    .unwrap();
    let mut ignored = Vec::new();
    let _: MiseToml = serde_ignored::deserialize(des, |path| ignored.push(path.to_string()))
        .expect("config should deserialize");
    assert!(ignored.is_empty(), "unexpected ignored fields: {ignored:?}");
}

#[tokio::test]
async fn test_bootstrap_login_shell() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        r#"
        [bootstrap.user]
        login_shell = "/bin/zsh"
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let system = cf.bootstrap_config().unwrap();
    assert_eq!(system.user.login_shell.as_deref(), Some("/bin/zsh"));
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_bootstrap_mise_shell_activate() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        r#"
        [bootstrap.mise_shell_activate]
        zsh = true
        bash = false
        fish = {enabled = true}
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let system = cf.bootstrap_config().unwrap();
    assert_eq!(
        system.mise_shell_activate.get("zsh"),
        Some(&toml::Value::Boolean(true))
    );
    assert_eq!(
        system.mise_shell_activate.get("bash"),
        Some(&toml::Value::Boolean(false))
    );
    assert!(system.mise_shell_activate.get("fish").unwrap().is_table());
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_bootstrap_macos_defaults() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        r#"
        [bootstrap.macos.defaults]
        NSGlobalDomain = { KeyRepeat = 2, ApplePressAndHoldEnabled = false }
        "com.apple.dock" = { autohide = true, tilesize = 48, magnification-scale = 1.5, orientation = "left", future-array = [1, 2] }

        [bootstrap.macos.dock]
        show_recents = false

        [bootstrap.macos.finder]
        show_all_files = true
        preferred_view_style = "list"

        [bootstrap.macos.keyboard]
        initial_key_repeat = 15

        [bootstrap.macos.trackpad]
        tap_to_click = true
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let system = cf.bootstrap_config().unwrap();
    let global = system.macos.defaults.get("NSGlobalDomain").unwrap();
    assert_eq!(global.get("KeyRepeat").unwrap(), &toml::Value::Integer(2));
    assert_eq!(
        global.get("ApplePressAndHoldEnabled").unwrap(),
        &toml::Value::Boolean(false)
    );
    let dock = system.macos.defaults.get("com.apple.dock").unwrap();
    assert_eq!(dock.get("autohide").unwrap(), &toml::Value::Boolean(true));
    assert_eq!(dock.get("tilesize").unwrap(), &toml::Value::Integer(48));
    assert_eq!(
        dock.get("magnification-scale").unwrap(),
        &toml::Value::Float(1.5)
    );
    assert_eq!(
        dock.get("orientation").unwrap(),
        &toml::Value::String("left".into())
    );
    assert!(dock.get("future-array").unwrap().is_array());
    assert_eq!(
        system.macos.dock.get("show_recents").unwrap(),
        &toml::Value::Boolean(false)
    );
    assert_eq!(
        system.macos.finder.get("show_all_files").unwrap(),
        &toml::Value::Boolean(true)
    );
    assert_eq!(
        system.macos.finder.get("preferred_view_style").unwrap(),
        &toml::Value::String("list".into())
    );
    assert_eq!(
        system.macos.keyboard.get("initial_key_repeat").unwrap(),
        &toml::Value::Integer(15)
    );
    assert_eq!(
        system.macos.trackpad.get("tap_to_click").unwrap(),
        &toml::Value::Boolean(true)
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_bootstrap_macos_launchd_agents() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        r#"
        [bootstrap.macos.launchd.agents.my-sync]
        program = "~/.local/bin/my-sync"
        args = ["--watch"]
        run_at_load = true
        start_interval = 300
        throttle_interval = 60
        start_calendar_interval = { hour = 2, minute = 0 }
        queue_directories = ["~/Library/Queues/my-sync"]
        environment = { PATH = "/usr/bin:/bin" }
        working_directory = "~"
        stdout_path = "~/Library/Logs/my-sync.log"
        kickstart = true

        [bootstrap.macos.launchd.agents.my-backup]
        program = "~/.local/bin/my-backup"
        start_calendar_interval = [{ hour = 3 }, { hour = 12, weekday = 1 }]
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let system = cf.bootstrap_config().unwrap();
    let agent = system.macos.launchd.agents.get("my-sync").unwrap();
    assert_eq!(agent.program.as_deref(), Some("~/.local/bin/my-sync"));
    assert_eq!(agent.args, vec!["--watch"]);
    assert!(agent.run_at_load);
    assert_eq!(agent.start_interval, Some(300));
    assert_eq!(agent.throttle_interval, Some(60));
    assert_eq!(agent.queue_directories, vec!["~/Library/Queues/my-sync"]);
    let mise_config::launchd::LaunchdCalendarIntervals::Single(interval) =
        agent.start_calendar_interval.as_ref().unwrap()
    else {
        panic!("expected single calendar interval");
    };
    assert_eq!(interval.hour, Some(2));
    assert_eq!(interval.minute, Some(0));
    assert_eq!(
        agent.environment.get("PATH").map(String::as_str),
        Some("/usr/bin:/bin")
    );
    assert_eq!(agent.working_directory.as_deref(), Some("~"));
    assert_eq!(
        agent.stdout_path.as_deref(),
        Some("~/Library/Logs/my-sync.log")
    );
    assert!(agent.kickstart);
    let backup = system.macos.launchd.agents.get("my-backup").unwrap();
    let mise_config::launchd::LaunchdCalendarIntervals::Multiple(intervals) =
        backup.start_calendar_interval.as_ref().unwrap()
    else {
        panic!("expected multiple calendar intervals");
    };
    assert_eq!(intervals.len(), 2);
    assert_eq!(intervals[0].hour, Some(3));
    assert_eq!(intervals[1].hour, Some(12));
    assert_eq!(intervals[1].weekday, Some(1));
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_bootstrap_macos_launchd_daemons() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test-daemons.mise.toml");
    file::write(
        &p,
        r#"
        [bootstrap.macos.launchd.daemons."ci.actions-runner"]
        user = "mise-ci"
        group = "mise-ci"
        program = "/opt/mise-ci/actions-runner/run.sh"
        working_directory = "/opt/mise-ci/actions-runner"
        environment = { HOME = "/opt/mise-ci/home" }
        run_at_load = true
        keep_alive = true
        process_type = "Standard"
        stdout_path = "/opt/mise-ci/log/actions-runner.log"
        requires_paths = ["/opt/mise-ci/actions-runner/.runner"]
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let system = cf.bootstrap_config().unwrap();
    let daemon = system
        .macos
        .launchd
        .daemons
        .get("ci.actions-runner")
        .unwrap();
    assert_eq!(daemon.user.as_deref(), Some("mise-ci"));
    assert_eq!(daemon.group.as_deref(), Some("mise-ci"));
    assert_eq!(
        daemon.requires_paths,
        ["/opt/mise-ci/actions-runner/.runner"]
    );
    assert_eq!(
        daemon.job.program.as_deref(),
        Some("/opt/mise-ci/actions-runner/run.sh")
    );
    assert!(daemon.job.run_at_load);
    assert!(daemon.job.keep_alive);
    assert_eq!(daemon.job.process_type.as_deref(), Some("Standard"));
    assert!(system.macos.launchd.agents.is_empty());
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_update_bootstrap_package() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    // creates [bootstrap.packages] when absent, preserves other sections
    file::write(&p, "[tools]\njq = \"latest\"\n").unwrap();
    let mut cf = MiseToml::from_file(&p).unwrap();
    cf.update_bootstrap_package("apt:curl", "latest").unwrap();
    cf.update_bootstrap_package("brew:postgresql@17", "latest")
        .unwrap();
    // overrides an existing pin in place
    cf.update_bootstrap_package("apt:curl", "8.5.0-2").unwrap();
    assert_snapshot!(cf.dump().unwrap(), @r#"
        [tools]
        jq = "latest"

        [bootstrap.packages]
        "apt:curl" = "8.5.0-2"
        "brew:postgresql@17" = "latest"
        "#);
    let system = cf.bootstrap_config().unwrap();
    assert_eq!(
        system.packages.get("apt:curl").unwrap().version(),
        "8.5.0-2"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_update_bootstrap_package_preserves_options() {
    let _config = Config::get().await.unwrap();
    let p = CWD
        .as_ref()
        .unwrap()
        .join(".bootstrap-package-options.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [bootstrap.packages]
            "brew:ripgrep" = {{ version = "14.0.0", os = ["macos"], env = "work" }} # keep me
            "apt:curl" = "8.5.0"
            "pacman:libreoffice-fresh" = {{ state = "absent" }}

            [bootstrap.packages."brew:fd"]
            version = "10.0.0" # keep version comment
            os = ["macos"] # keep selector comment
            "#},
    )
    .unwrap();
    let mut cf = MiseToml::from_file(&p).unwrap();
    cf.update_bootstrap_package("brew:ripgrep", "latest")
        .unwrap();
    cf.update_bootstrap_package("brew:fd", "latest").unwrap();
    cf.update_bootstrap_package("pacman:libreoffice-fresh", "latest")
        .unwrap();
    #[cfg(unix)]
    {
        let inherited = cf
            .bootstrap_config()
            .unwrap()
            .packages
            .get("brew:ripgrep")
            .unwrap()
            .clone();
        cf.update_bootstrap_package_with_fallback("brew:bat", "latest", Some(&inherited))
            .unwrap();
        #[cfg(unix)]
        {
            let inherited_without_selector = PackageTomlConfig::Options(Box::new(
                mise_config::packages::PackageOptionsTomlConfig {
                    skip: false,
                    version: "1.0.0".to_string(),
                    options: vec![],
                    os: vec![],
                    env: vec![],
                    adopt: None,
                    appdir: None,
                    state: mise_config::packages::PackageDesiredStateTomlConfig::Present,
                    url: None,
                    sha256: None,
                    artifact: None,
                    cask: None,
                    channel: None,
                    classic: None,
                    scope: None,
                    installer_type: None,
                    override_args: None,
                    names: Default::default(),
                },
            ));
            cf.update_bootstrap_package_with_fallback(
                "brew:tree",
                "latest",
                Some(&inherited_without_selector),
            )
            .unwrap();
            let inherited_with_appdir = PackageTomlConfig::Options(Box::new(
                mise_config::packages::PackageOptionsTomlConfig {
                    skip: false,
                    version: "1.0.0".to_string(),
                    options: vec![],
                    os: vec![],
                    env: vec![],
                    adopt: None,
                    appdir: Some("/Applications".to_string()),
                    state: mise_config::packages::PackageDesiredStateTomlConfig::Present,
                    url: None,
                    sha256: None,
                    artifact: None,
                    cask: None,
                    channel: None,
                    classic: None,
                    scope: None,
                    installer_type: None,
                    override_args: None,
                    names: Default::default(),
                },
            ));
            cf.update_bootstrap_package_with_fallback(
                "brew-cask:1password",
                "latest",
                Some(&inherited_with_appdir),
            )
            .unwrap();
        }
    }

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains(
            r#""brew:ripgrep" = { version = "latest", os = ["macos"], env = "work" } # keep me"#
        ),
        "package selectors and comments should survive: {dump}"
    );
    assert!(
        dump.contains(r#"version = "latest" # keep version comment"#),
        "nested package version comments should survive: {dump}"
    );
    assert!(
        dump.contains(r#"os = ["macos"] # keep selector comment"#),
        "nested package selectors should survive: {dump}"
    );
    assert!(
        dump.contains(r#""pacman:libreoffice-fresh" = { state = "present", version = "latest" }"#),
        "using an absent package should make it present: {dump}"
    );
    #[cfg(unix)]
    assert!(
        dump.contains(r#""brew:bat" = { version = "latest", os = ["macos"], env = ["work"] }"#),
        "inherited package selectors should be written locally: {dump}"
    );
    #[cfg(unix)]
    assert!(
        dump.contains(r#""brew:tree" = "latest""#),
        "an inherited options table without selectors should use scalar form: {dump}"
    );
    #[cfg(unix)]
    assert!(
        dump.contains(
            r#""brew-cask:1password" = { version = "latest", appdir = "/Applications" }"#
        ),
        "an inherited appdir should be written locally: {dump}"
    );
    #[cfg(unix)]
    MiseToml::from_str(&dump, &p).expect("updated package config should parse");
    assert!(matches!(
        cf.bootstrap_config()
            .unwrap()
            .packages
            .get("brew:ripgrep"),
        Some(PackageTomlConfig::Options(options)) if options.version == "latest" && options.os == ["macos"]
    ));
    assert!(matches!(
        cf.bootstrap_config().unwrap().packages.get("brew:fd"),
        Some(PackageTomlConfig::Options(options)) if options.version == "latest" && options.os == ["macos"]
    ));
    #[cfg(unix)]
    assert!(matches!(
        cf.bootstrap_config().unwrap().packages.get("brew:bat"),
        Some(PackageTomlConfig::Options(options)) if options.version == "latest" && options.os == ["macos"]
    ));
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_remote_fragments_merge_bootstrap_below_the_including_file() {
    let _config = Config::get().await.unwrap();
    let cf = parse(formatdoc! {r#"
            [bootstrap.packages]
            "brew:jq" = "1.7"

            [bootstrap.brew.taps]
            "own/tap" = "https://example.com/own.git"
        "#});
    let merged = cf
        .with_remote_fragments(vec![(
            PathBuf::from("/cache/a.toml"),
            "[bootstrap.packages]\n\"brew:jq\" = \"latest\"\n\"brew:fd\" = \"latest\"\n\n[bootstrap.brew.taps]\n\"shared/tap\" = \"https://example.com/shared.git\"\n\n[bootstrap.user]\nlogin_shell = \"zsh\"\n"
                .to_string(),
        )])
        .unwrap();
    let bootstrap = merged.bootstrap_config().unwrap();
    assert_eq!(bootstrap.packages.get("brew:jq").unwrap().version(), "1.7");
    assert_eq!(
        bootstrap.packages.get("brew:fd").unwrap().version(),
        "latest"
    );
    assert_eq!(bootstrap.brew.taps.len(), 2);
    assert_eq!(bootstrap.user.login_shell.as_deref(), Some("zsh"));
    // an including file without its own [bootstrap] still gets the shared one
    let merged = parse(String::new())
        .with_remote_fragments(vec![(
            PathBuf::from("/cache/a.toml"),
            "[bootstrap.packages]\n\"brew:fd\" = \"latest\"\n".to_string(),
        )])
        .unwrap();
    assert!(
        merged
            .bootstrap_config()
            .unwrap()
            .packages
            .contains_key("brew:fd")
    );
}

#[tokio::test]
async fn test_remote_fragments_merge_bootstrap_hooks_defaults_and_copy_links() {
    let _config = Config::get().await.unwrap();
    let cf = parse(formatdoc! {r#"
            [bootstrap.hooks]
            post-tools = "echo own"

            [bootstrap.remote]
            copy_links = false

            [bootstrap.macos.defaults."com.apple.finder"]
            ShowPathbar = true
        "#});
    let merged = cf
        .with_remote_fragments(vec![(
            PathBuf::from("/cache/a.toml"),
            "[bootstrap.hooks]\npost-tools = \"echo shared\"\n\n[bootstrap.remote]\ncopy_links = true\n\n[bootstrap.macos.defaults.\"com.apple.finder\"]\nAppleShowAllFiles = true\nShowPathbar = false\n\n[[bootstrap.macos.defaults_entries]]\ndomain = \"com.apple.finder\"\nkey = \"ShowPathbar\"\nvalue = false\n"
                .to_string(),
        )])
        .unwrap();
    let bootstrap = merged.bootstrap_config().unwrap();
    assert_eq!(
        bootstrap.hooks["post-tools"],
        toml::Value::Array(vec!["echo shared".into(), "echo own".into()])
    );
    assert_eq!(bootstrap.remote.copy_links, Some(false));
    let finder = bootstrap.macos.defaults["com.apple.finder"]
        .as_table()
        .unwrap();
    assert_eq!(finder["ShowPathbar"].as_bool(), Some(true));
    assert_eq!(finder["AppleShowAllFiles"].as_bool(), Some(true));
    assert!(bootstrap.macos.defaults_entries.is_empty());
}

#[tokio::test]
async fn test_update_bootstrap_package_preserves_comments() {
    // https://github.com/jdx/mise/discussions/4797
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".bootstrap-comments.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [bootstrap.packages]
            # keep this comment
            "apt:curl" = "8.5.0" # keep me
            "#},
    )
    .unwrap();
    let mut cf = MiseToml::from_file(&p).unwrap();
    cf.update_bootstrap_package("apt:curl", "8.6.0").unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains("# keep this comment"),
        "comment above the package should survive: {dump}"
    );
    assert!(
        dump.contains(r#""apt:curl" = "8.6.0" # keep me"#),
        "comment after the package version should survive: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn test_update_bootstrap_brew_tap_preserves_comments() {
    // https://github.com/jdx/mise/discussions/4797
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".brew-tap-comments.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [bootstrap.brew.taps]
            # keep this comment
            "acme/tools" = "https://example.com/old.git" # keep me
            "#},
    )
    .unwrap();
    let mut cf = MiseToml::from_file(&p).unwrap();
    cf.update_bootstrap_brew_tap("acme/tools", "https://example.com/new.git")
        .unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains("# keep this comment"),
        "comment above the tap should survive: {dump}"
    );
    assert!(
        dump.contains(r#""acme/tools" = "https://example.com/new.git" # keep me"#),
        "comment after the tap url should survive: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_bootstrap_linux_systemd_units() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        r#"
        [bootstrap.linux.systemd.units.my-sync]
        description = "sync files"
        after = ["network-online.target"]
        wants = ["network-online.target"]
        requires = ["credentials.service"]
        exec_start = "~/.local/bin/my-sync --watch"
        type = "oneshot"
        remain_after_exit = true
        exec_stop = "~/.local/bin/my-sync --stop"
        timeout_start_sec = "120"
        timeout_stop_sec = "30"
        no_new_privileges = true
        private_tmp = true
        environment = { PATH = "/usr/bin:/bin" }
        environment_file = ["-%h/.config/my-sync.env"]
        nice = 10
        umask = "0007"
        working_directory = "~"
        restart = "on-failure"
        restart_sec = "5s"
        standard_output = "append:%h/.local/state/my-sync.log"
        wanted_by = ["default.target"]

        [bootstrap.linux.systemd.units.my-sync-timer]
        on_boot_sec = "2min"
        on_unit_active_sec = "10min"
        on_unit_inactive_sec = "5min"
        on_calendar = "hourly"
        randomized_delay_sec = "30s"
        accuracy_sec = "1s"
        persistent = true
        unit = "dev.mise.my-sync.service"
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let system = cf.bootstrap_config().unwrap();
    let unit = system.linux.systemd.units.get("my-sync").unwrap();
    assert_eq!(unit.description.as_deref(), Some("sync files"));
    assert_eq!(unit.after, vec!["network-online.target"]);
    assert_eq!(unit.wants, vec!["network-online.target"]);
    assert_eq!(unit.requires, vec!["credentials.service"]);
    assert_eq!(
        unit.exec_start.as_deref(),
        Some("~/.local/bin/my-sync --watch")
    );
    assert_eq!(unit.service_type.as_deref(), Some("oneshot"));
    assert_eq!(unit.remain_after_exit, Some(true));
    assert_eq!(
        unit.exec_stop.as_deref(),
        Some("~/.local/bin/my-sync --stop")
    );
    assert_eq!(unit.timeout_start_sec.as_deref(), Some("120"));
    assert_eq!(unit.timeout_stop_sec.as_deref(), Some("30"));
    assert_eq!(unit.no_new_privileges, Some(true));
    assert_eq!(unit.private_tmp, Some(true));
    assert_eq!(
        unit.environment.get("PATH").map(String::as_str),
        Some("/usr/bin:/bin")
    );
    assert_eq!(unit.environment_file, vec!["-%h/.config/my-sync.env"]);
    assert_eq!(unit.nice, Some(10));
    assert_eq!(unit.umask.as_deref(), Some("0007"));
    assert_eq!(unit.working_directory.as_deref(), Some("~"));
    assert_eq!(unit.restart.as_deref(), Some("on-failure"));
    assert_eq!(unit.restart_sec.as_deref(), Some("5s"));
    assert_eq!(
        unit.standard_output.as_deref(),
        Some("append:%h/.local/state/my-sync.log")
    );
    assert_eq!(
        unit.wanted_by.as_deref(),
        Some(["default.target".to_string()].as_slice())
    );
    let timer = system.linux.systemd.units.get("my-sync-timer").unwrap();
    assert_eq!(timer.on_boot_sec.as_deref(), Some("2min"));
    assert_eq!(timer.on_unit_active_sec.as_deref(), Some("10min"));
    assert_eq!(timer.on_unit_inactive_sec.as_deref(), Some("5min"));
    assert_eq!(timer.on_calendar.as_deref(), Some("hourly"));
    assert_eq!(timer.randomized_delay_sec.as_deref(), Some("30s"));
    assert_eq!(timer.accuracy_sec.as_deref(), Some("1s"));
    assert_eq!(timer.persistent, Some(true));
    assert_eq!(timer.unit.as_deref(), Some("dev.mise.my-sync.service"));
    file::remove_file(&p).unwrap();
}

// Not Linux-only: every platform parses the section, so a shared config is checked anywhere.
#[tokio::test]
async fn test_bootstrap_linux_firewall() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test-firewall.mise.toml");
    file::write(
        &p,
        r#"
        [bootstrap.linux.firewall]
        backend = "nftables"
        state = "enabled"
        default_incoming = "deny"
        default_outgoing = "allow"
        exclusive = false

        [[bootstrap.linux.firewall.rules]]
        name = "https"
        port = 443
        protocol = "tcp"
        action = "allow"

        [[bootstrap.linux.firewall.rules]]
        name = "admin"
        port = "2200-2205"
        protocol = "tcp"
        source = "203.0.113.0/24"
        interface = "eth0"
        action = "allow"
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let firewall = cf.bootstrap_config().unwrap().linux.firewall.unwrap();
    assert_eq!(
        firewall.backend,
        Some(mise_config::firewall::FirewallBackend::Nftables)
    );
    assert_eq!(firewall.rules.len(), 2);
    assert_eq!(firewall.rules[0].name, "https");
    assert!(matches!(
        firewall.rules[0].port,
        Some(mise_config::firewall::FirewallPortToml::Single(443))
    ));
    assert!(matches!(
        firewall.rules[1].port,
        Some(mise_config::firewall::FirewallPortToml::Range(ref range))
            if range == "2200-2205"
    ));
    assert_eq!(firewall.rules[1].source.as_deref(), Some("203.0.113.0/24"));
    assert_eq!(firewall.rules[1].interface.as_deref(), Some("eth0"));
    file::remove_file(&p).unwrap();
}
