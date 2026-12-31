//! These run both elevated and not: CI does both, on hosted and on self-hosted runners.

use mise_config::managed_files::AclAccess;

use super::*;
use crate::managed_files::{ManagedDirectoryRequest, ManagedFileRequest, ManagedState};
use crate::resources::{ResourceAction, ResourceOrigin};
use crate::windows_security::AccessList;

const SYSTEM: &str = "S-1-5-18";
const ADMINISTRATORS: &str = "S-1-5-32-544";
const USERS: &str = "S-1-5-32-545";

fn me() -> String {
    Sid::current_user().unwrap().name()
}

/// Full access for the user who runs the test, and reading for all users.
fn acl() -> Acl {
    Acl::from([
        (me(), AclAccess::Full),
        (USERS.to_string(), AclAccess::Read),
    ])
}

fn origin() -> ResourceOrigin {
    ResourceOrigin {
        config: PathBuf::new(),
        config_root: PathBuf::new(),
        environment: vec![],
        source: None,
    }
}

fn declared_directory(path: &Path, acl: Option<Acl>) -> ManagedDirectoryRequest {
    ManagedDirectoryRequest {
        phase: Default::default(),
        path: path.to_path_buf(),
        owner: None,
        group: None,
        mode: 0,
        acl,
        state: ManagedState::Present,
        recursive: false,
        replace: false,
        notify: vec![],
        on_change: Default::default(),
        origin: origin(),
        inspection: None,
    }
}

fn declared_file(path: &Path) -> ManagedFileRequest {
    ManagedFileRequest {
        phase: Default::default(),
        path: path.to_path_buf(),
        content: Some("content".to_string()),
        owner: None,
        group: None,
        mode: None,
        state: ManagedState::Present,
        replace: false,
        notify: vec![],
        on_change: Default::default(),
        origin: origin(),
        rendered_empty: false,
        block: None,
        inspection: None,
        acl: None,
    }
}

fn security(path: &Path) -> FileSecurity {
    Entry::open(path, 0).unwrap().unwrap().security
}

fn names(directory: &Path) -> Vec<String> {
    let mut names = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn request(path: &Path, content: Option<&str>) -> PrivilegedPathInspection {
    PrivilegedPathInspection {
        path: path.to_path_buf(),
        expected_content: content.map(str::to_string),
        block: None,
        owner: None,
        group: None,
        mode: None,
        acl: None,
        check_metadata: true,
        check_parent_symlinks: true,
        directory: false,
        recursive: false,
    }
}

fn inspection(request: PrivilegedPathInspection) -> (ManagedPathKind, bool, Option<bool>) {
    match inspect_path(request).unwrap() {
        PathInspection::Present {
            kind,
            metadata_matches,
            content_matches,
            ..
        } => (kind, metadata_matches, content_matches),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_written_file_has_exactly_the_declared_access() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file");
    write_file(&path, b"one", None, Some(&acl()), false).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "one");
    let written = security(&path);
    assert!(
        written.matches(None, Some(&acl()), false).unwrap(),
        "{}",
        written.describe()
    );

    let mut declared = request(&path, Some("one"));
    declared.acl = Some(acl());
    assert_eq!(
        inspection(declared.clone()),
        (ManagedPathKind::File, true, Some(true))
    );
    declared.acl = Some(Acl::from([(me(), AclAccess::Full)]));
    declared.expected_content = Some("two".into());
    assert_eq!(
        inspection(declared),
        (ManagedPathKind::File, false, Some(false))
    );

    // Without acl, a new version keeps the access and the owner the file has.
    write_file(&path, b"two", None, None, false).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "two");
    assert!(security(&path).matches(None, Some(&acl()), false).unwrap());
    assert_eq!(names(temp.path()), ["file"]);
}

#[test]
fn a_file_without_acl_inherits_its_access() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("directory");
    create_directory(&directory, None, Some(&acl()), false).unwrap();
    assert!(
        security(&directory)
            .matches(None, Some(&acl()), true)
            .unwrap()
    );

    let path = directory.join("file");
    write_file(&path, b"content", None, None, false).unwrap();
    let ordinary = directory.join("ordinary");
    fs::write(&ordinary, "content").unwrap();
    assert_eq!(security(&path), security(&ordinary));
    assert_eq!(security(&path).access(), AccessList::inherited());
    assert!(!security(&path).matches(None, Some(&acl()), false).unwrap());
}

#[test]
fn a_block_keeps_the_rest_of_the_file_and_its_access() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sshd_config");
    write_file(&path, b"Port 22\r\n", None, Some(&acl()), false).unwrap();
    let block = BlockEdit {
        id: "ci".into(),
        comment: "#".into(),
    };
    edit_block(&path, &block, "PasswordAuthentication no", None, None).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("Port 22\r\n# >>> mise:ci >>>"), "{text:?}");
    assert!(
        text.contains("\r\nPasswordAuthentication no\r\n"),
        "{text:?}"
    );
    assert!(security(&path).matches(None, Some(&acl()), false).unwrap());

    let new = temp.path().join("new");
    edit_block(&new, &block, "a", None, None).unwrap();
    assert!(fs::read_to_string(&new).unwrap().contains("\na\n"));
}

#[test]
fn directories_are_created_with_their_parents() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("a").join("b").join("c");
    create_directory(&path, None, Some(&acl()), false).unwrap();
    assert!(security(&path).matches(None, Some(&acl()), true).unwrap());
    assert_eq!(
        security(path.parent().unwrap()).access(),
        AccessList::inherited()
    );

    // A changed list reaches what is inside.
    let child = path.join("child");
    fs::write(&child, "").unwrap();
    let only_me = Acl::from([(me(), AclAccess::Full)]);
    create_directory(&path, None, Some(&only_me), false).unwrap();
    assert!(security(&path).matches(None, Some(&only_me), true).unwrap());
    let users = Sid::lookup(USERS).unwrap().unwrap().name();
    assert!(!format!("{:?}", security(&child)).contains(&users));
    assert!(!format!("{:?}", security(&child)).contains(USERS));
    assert_eq!(names(&path), ["child"]);
}

#[test]
fn permissions_change_in_place() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file");
    fs::write(&path, "content").unwrap();
    // An open handle still refers to the same file afterwards.
    let open = open_no_follow(&path, READ_DATA | READ_CONTROL, SHARE_ALL).unwrap();
    set_file_security(&path, Some(&me()), Some(&acl())).unwrap();
    let changed = FileSecurity::read(&open).unwrap();
    assert!(changed.matches(Some(&me()), Some(&acl()), false).unwrap());
    assert_eq!(fs::read_to_string(&path).unwrap(), "content");
    assert!(set_file_security(temp.path(), None, Some(&acl())).is_err());
    assert!(set_file_security(&temp.path().join("missing"), None, Some(&acl())).is_err());
}

#[test]
fn replaces_another_type_only_when_told() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("path");
    fs::create_dir(&path).unwrap();
    assert!(write_file(&path, b"file", None, None, false).is_err());
    write_file(&path, b"file", None, None, true).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "file");
    assert!(create_directory(&path, None, None, false).is_err());
    create_directory(&path, None, None, true).unwrap();
    assert!(path.is_dir());

    fs::write(path.join("child"), "").unwrap();
    assert!(write_file(&path, b"file", None, None, true).is_err());
    assert_eq!(names(&path), ["child"]);
    assert_eq!(names(temp.path()), ["path"]);
}

#[test]
fn replaces_a_read_only_file() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file");
    fs::write(&path, "old").unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&path, permissions).unwrap();
    write_file(&path, b"new", None, None, false).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "new");
}

#[test]
fn a_missing_parent_or_account_changes_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("missing").join("file");
    let error = write_file(&path, b"", None, None, false).unwrap_err();
    assert!(error.to_string().contains("parent does not exist"));

    let path = temp.path().join("file");
    let nobody = "mise-no-such-account-0123456789";
    assert!(write_file(&path, b"", Some(nobody), None, false).is_err());
    let acl = Acl::from([(nobody.to_string(), AclAccess::Read)]);
    assert!(write_file(&path, b"", None, Some(&acl), false).is_err());
    assert!(names(temp.path()).is_empty());
}

#[test]
fn removal_does_not_follow_links() {
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("kept"), "").unwrap();
    let tree = temp.path().join("tree");
    fs::create_dir(&tree).unwrap();
    junction::create(&outside, tree.join("link")).unwrap();
    let link = temp.path().join("link");
    junction::create(&outside, &link).unwrap();

    assert!(remove_file(&outside).is_err());
    assert!(remove_directory(&link, true).is_err());
    remove_file(&link).unwrap();
    assert!(remove_directory(&tree, false).is_err());
    remove_directory(&tree, true).unwrap();
    assert_eq!(names(temp.path()), ["outside"]);
    assert_eq!(names(&outside), ["kept"]);

    remove_file(&outside.join("kept")).unwrap();
    remove_directory(&outside, false).unwrap();
    // gone already
    remove_file(&outside.join("kept")).unwrap();
    remove_directory(&outside, true).unwrap();
}

#[test]
fn an_owner_other_than_the_user_takes_elevation() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file");
    let _privileges = BackupPrivileges::enable();
    let written = write_file(&path, b"content", Some(SYSTEM), None, false);
    if !is_elevated() {
        assert!(is_permission_denied(&written.unwrap_err()));
        assert!(names(temp.path()).is_empty());
        return;
    }
    written.unwrap();
    assert!(security(&path).matches(Some(SYSTEM), None, false).unwrap());
    // The owner stays when the entry does not declare one.
    write_file(&path, b"new", None, None, false).unwrap();
    assert!(security(&path).matches(Some(SYSTEM), None, false).unwrap());

    // An elevated run is not kept out by a list that leaves it out.
    let system_only = Acl::from([(SYSTEM.to_string(), AclAccess::Full)]);
    write_file(&path, b"secret", None, Some(&system_only), false).unwrap();
    let mut declared = request(&path, Some("secret"));
    declared.acl = Some(system_only);
    assert_eq!(
        inspection(declared),
        (ManagedPathKind::File, true, Some(true))
    );
    remove_file(&path).unwrap();
    assert!(names(temp.path()).is_empty());
}

#[test]
fn an_elevated_run_refuses_links_others_can_change() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    fs::create_dir(&real).unwrap();
    let link = temp.path().join("link");
    junction::create(&real, &link).unwrap();
    let path = link.join("file");

    // Some processes, such as those of an SSH server, may not follow a link that a user without
    // administrator rights made.
    const ERROR_UNTRUSTED_MOUNT_POINT: i32 = 448;
    if fs::read_dir(&link).is_err_and(|e| e.raw_os_error() == Some(ERROR_UNTRUSTED_MOUNT_POINT)) {
        return;
    }

    // The user's own link is followed.
    let trusted = Acl::from([(me(), AclAccess::Full)]);
    let set = |acl: &Acl| {
        let _privileges = BackupPrivileges::enable();
        let handle = open_no_follow(&link, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap();
        set_security(&handle, &resolve(None, Some(acl), false).unwrap()).unwrap();
    };
    set(&trusted);
    write_file(&path, b"content", None, None, false).unwrap();
    assert_eq!(names(&real), ["file"]);
    let seen = inspection(request(&path, Some("content")));
    assert_eq!(seen, (ManagedPathKind::File, true, Some(true)));

    if !is_elevated() {
        return;
    }
    let mut shared = trusted;
    shared.insert(USERS.to_string(), AclAccess::Modify);
    set(&shared);
    assert!(write_file(&path, b"changed", None, None, false).is_err());
    assert!(remove_file(&path).is_err());
    assert!(create_directory(&link.join("a").join("b"), None, None, false).is_err());
    assert!(matches!(
        inspect_path(request(&path, Some("content"))).unwrap(),
        PathInspection::UntrustedParent { symlink } if symlink.ends_with("link")
    ));
    assert_eq!(names(&real), ["file"]);
    assert_eq!(fs::read_to_string(real.join("file")).unwrap(), "content");
}

#[test]
fn a_held_directory_cannot_be_moved() {
    if !is_elevated() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("directory");
    fs::create_dir(&directory).unwrap();
    let parent = Parent::open(&directory).unwrap();
    assert!(fs::rename(&directory, temp.path().join("moved")).is_err());
    assert!(fs::rename(temp.path(), temp.path().with_extension("moved")).is_err());
    assert_eq!(names(&directory).len(), 1);
    drop(parent);
    assert!(names(&directory).is_empty());
    fs::rename(&directory, temp.path().join("moved")).unwrap();
}

#[test]
fn refusals_are_predicted_without_changing_anything() {
    let predicts = |request: &PrivilegedPathInspection| {
        change_needs_elevation(
            request,
            &inspect_path(request.clone()).unwrap(),
            &PlannedDirectories::default(),
        )
        .unwrap()
    };
    let temp = tempfile::tempdir().unwrap();
    let own = request(&temp.path().join("file"), Some("content"));
    assert!(!predicts(&own));
    let mut directory = request(&temp.path().join("a").join("b"), None);
    directory.directory = true;
    assert!(!predicts(&directory));

    // Everything below needs administrator rights, which an elevated run has.
    let refused = !is_elevated();
    let mut foreign = own;
    foreign.owner = Some(ADMINISTRATORS.to_string());
    assert_eq!(predicts(&foreign), refused);
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    let missing = system.join("mise-test-0123456789");
    assert_eq!(predicts(&request(&missing, Some("content"))), refused);
    directory.path = missing;
    assert_eq!(predicts(&directory), refused);
    let existing = system.join("drivers").join("etc").join("hosts");
    assert_eq!(predicts(&request(&existing, Some("mise"))), refused);
    let mut metadata = request(&existing, None);
    metadata.acl = Some(acl());
    assert_eq!(predicts(&metadata), refused);
}

#[test]
fn a_known_refusal_stops_the_run_before_its_first_change() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first");
    let write = |path: &Path| PrivilegedAction::WriteFile {
        path: path.to_path_buf(),
        content: String::new(),
        owner: None,
        group: None,
        mode: 0,
        acl: None,
        replace: false,
    };
    let plan = crate::managed_files::PrivilegedPlan {
        actions: vec![write(&first), write(&temp.path().join("second"))],
    };
    let error = plan
        .clone()
        .run_predicted(&[false, true])
        .unwrap_err()
        .to_string();
    assert!(error.contains("Run as administrator"), "{error}");
    assert!(names(temp.path()).is_empty());
    plan.run_predicted(&[false, false]).unwrap();
    assert_eq!(names(temp.path()), ["first", "second"]);
}

#[test]
fn an_applied_file_plans_as_unchanged() {
    let temp = tempfile::tempdir().unwrap();
    let mut file = ManagedFileRequest::generated(
        temp.path().join("file"),
        "content".into(),
        Some(me()),
        None,
        None,
        None,
        origin(),
    );
    file.acl = Some(acl());
    for expected in [ResourceAction::Create, ResourceAction::Noop] {
        crate::managed_files::inspect_requests(std::slice::from_mut(&mut file), &mut []).unwrap();
        let plan = file.plan().unwrap();
        assert_eq!(plan.action, expected, "{plan:?}");
        assert!(!plan.desired.contains("mode"), "{}", plan.desired);
        crate::managed_files::apply_labeled(
            std::slice::from_ref(&file),
            &[],
            "test",
            &[],
            false,
            true,
            true,
        )
        .unwrap();
    }
}

#[test]
fn a_batch_is_judged_by_the_lists_it_sets() {
    let temp = tempfile::tempdir().unwrap();
    let top = temp.path().join("top");
    fs::create_dir(&top).unwrap();
    fs::write(top.join("old"), "old").unwrap();
    let refused_after = |acl: &Acl, created: bool, later: &PrivilegedPathInspection| {
        let mut change = request(&top, None);
        change.directory = true;
        change.acl = Some(acl.clone());
        let before = if created {
            PathInspection::Missing
        } else {
            inspect_path(change.clone()).unwrap()
        };
        let mut planned = PlannedDirectories::default();
        planned.add(&change, &before);
        let now = inspect_path(later.clone()).unwrap();
        change_needs_elevation(later, &now, &planned).unwrap()
    };
    let read_only = Acl::from([(me(), AclAccess::Read)]);
    let mut nested = request(&top.join("a").join("b"), None);
    nested.directory = true;
    let mut removal = request(&top.join("old"), None);
    removal.check_metadata = false;
    let refused = !is_elevated();
    for later in [
        request(&top.join("new"), Some("new")),
        request(&top.join("old"), Some("new")),
        nested,
        removal,
    ] {
        assert!(!refused_after(&acl(), false, &later), "{later:?}");
        assert_eq!(
            refused_after(&read_only, false, &later),
            refused,
            "{later:?}"
        );
    }
    let new = request(&top.join("new"), Some("new"));
    assert!(!refused_after(&acl(), true, &new));
    assert_eq!(refused_after(&read_only, true, &new), refused);

    // The other way around: a list that the batch replaces no longer counts.
    create_directory(&top, None, Some(&read_only), false).unwrap();
    assert_eq!(
        change_needs_elevation(
            &new,
            &inspect_path(new.clone()).unwrap(),
            &PlannedDirectories::default()
        )
        .unwrap(),
        refused
    );
    assert!(!refused_after(&acl(), false, &new));
    create_directory(&top, None, Some(&acl()), false).unwrap();
}

#[test]
fn a_refused_run_leaves_an_existing_directory_as_it_was() {
    let temp = tempfile::tempdir().unwrap();
    let top = temp.path().join("top");
    create_directory(&top, None, Some(&acl()), false).unwrap();
    let access = || security(&top);
    let before = access();
    let mut directory = declared_directory(&top, Some(Acl::from([(me(), AclAccess::Read)])));
    let mut file = ManagedFileRequest::generated(
        top.join("file"),
        "content".into(),
        None,
        None,
        None,
        None,
        origin(),
    );
    let (files, directories) = (
        std::slice::from_mut(&mut file),
        std::slice::from_mut(&mut directory),
    );
    crate::managed_files::inspect_requests(files, directories).unwrap();
    let result =
        crate::managed_files::apply_labeled(files, directories, "test", &[], false, true, true);
    if is_elevated() {
        result.unwrap();
        assert_ne!(access(), before);
        assert_eq!(names(&top), ["file"]);
    } else {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("Run as administrator"), "{error}");
        assert_eq!(access(), before);
        assert!(names(&top).is_empty());
    }
    create_directory(&top, None, Some(&acl()), false).unwrap();
}

#[test]
fn a_tree_is_removed_whole_or_not_at_all() {
    let temp = tempfile::tempdir().unwrap();
    let tree = temp.path().join("tree");
    let closed = tree.join("sub").join("closed");
    fs::create_dir_all(&closed).unwrap();
    for file in [tree.join("first"), closed.join("file")] {
        fs::write(&file, "").unwrap();
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&file, permissions).unwrap();
    }
    let mut removal = request(&tree, None);
    removal.directory = true;
    removal.check_metadata = false;
    removal.recursive = true;
    let refused = || {
        let now = inspect_path(removal.clone()).unwrap();
        change_needs_elevation(&removal, &now, &PlannedDirectories::default()).unwrap()
    };
    assert!(!refused());
    // A run that is refused leaves the tree whole.
    let assert_apply_removes_nothing = || {
        let mut directory = declared_directory(&tree, None);
        directory.state = ManagedState::Absent;
        directory.recursive = true;
        let directories = std::slice::from_mut(&mut directory);
        crate::managed_files::inspect_requests(&mut [], directories).unwrap();
        let error =
            crate::managed_files::apply_labeled(&[], directories, "test", &[], false, true, true)
                .unwrap_err()
                .to_string();
        assert!(error.contains("Run as administrator"), "{error}");
        assert_eq!(names(&tree), ["first", "sub"]);
    };

    // Rights to the directory are not enough to remove a file that only SYSTEM may open.
    let file = open_no_follow(&tree.join("first"), READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap();
    let set = |acl: &Acl| set_security(&file, &resolve(None, Some(acl), false).unwrap());
    set(&Acl::from([(SYSTEM.to_string(), AclAccess::Full)])).unwrap();
    assert_eq!(refused(), !is_elevated());
    if !is_elevated() {
        assert!(fs::remove_file(tree.join("first")).is_err());
        assert_apply_removes_nothing();
        set(&acl()).unwrap();
        assert!(!refused());
    }
    drop(file);

    // Nobody but SYSTEM may list it, which stops a run that is not elevated.
    let system_only = Acl::from([(SYSTEM.to_string(), AclAccess::Full)]);
    // Once it applies, its owner cannot open the directory again to take it back.
    let handle = open_no_follow(&closed, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap();
    let set = |acl: &Acl| set_security(&handle, &resolve(None, Some(acl), true).unwrap());
    set(&system_only).unwrap();
    assert_eq!(refused(), !is_elevated());
    if !is_elevated() {
        assert_apply_removes_nothing();
        set(&acl()).unwrap();
        assert!(closed.join("file").exists());
        assert!(!refused());
    }
    drop(handle);
    let _privileges = BackupPrivileges::enable();
    remove_directory(&tree, true).unwrap();
    assert!(names(temp.path()).is_empty());
}

#[test]
fn a_removal_stays_in_the_directory_it_opened() {
    let temp = tempfile::tempdir().unwrap();
    let (tree, outside) = (temp.path().join("tree"), temp.path().join("outside"));
    for directory in [&tree, &outside] {
        fs::create_dir(directory).unwrap();
        fs::write(directory.join("file"), "").unwrap();
    }
    let opened = open_to_remove(&tree).unwrap();
    assert!(open_child(&opened, &tree.join("file")).unwrap().is_some());
    assert!(open_child(&opened, &tree.join("gone")).unwrap().is_none());
    // Where a path in the tree leads once a directory of it has become a link
    assert!(open_child(&opened, &outside.join("file")).is_err());
    assert!(fs::rename(&tree, temp.path().join("moved")).is_err());
}

#[test]
fn names_stay_apart_where_case_matters() {
    let temp = tempfile::tempdir().unwrap();
    let insensitive = temp.path().join("Insensitive");
    let sensitive = temp.path().join("Sensitive");
    fs::create_dir(&insensitive).unwrap();
    // Setting the attribute takes full access, which the temporary directory may not give.
    create_directory(&sensitive, None, Some(&acl()), false).unwrap();
    let handle = open_no_follow(&sensitive, 0x100 | READ_ATTRIBUTES, SHARE_ALL).unwrap();
    let information = FILE_CASE_SENSITIVE_INFO {
        Flags: FILE_CS_FLAG_CASE_SENSITIVE_DIR,
    };
    // SAFETY: the handle is open and the structure is the one this class takes
    let set = check(unsafe {
        SetFileInformationByHandle(
            handle.as_raw_handle(),
            FileCaseSensitiveInfo,
            (&raw const information).cast(),
            size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
        )
    });
    let same = |a: PathBuf, b: PathBuf| one_spelling(&a) == one_spelling(&b);
    assert!(same(
        insensitive.join("Foo").join("a"),
        temp.path().join("INSENSITIVE/foo/A")
    ));
    if set.as_ref().is_err_and(is_unsupported) {
        return;
    }
    set.unwrap();
    // The directory's own name is in one that ignores case.
    assert!(same(
        sensitive.join("Foo"),
        temp.path().join("SENSITIVE/Foo")
    ));
    // Whether the directories exist or not
    for _ in 0..2 {
        assert!(!same(sensitive.join("Foo"), sensitive.join("foo")));
        assert!(!same(
            sensitive.join("Foo").join("a"),
            sensitive.join("foo").join("a")
        ));
        assert!(!same(
            sensitive.join("Foo").join("a"),
            sensitive.join("Foo").join("A")
        ));
        fs::create_dir_all(sensitive.join("Foo")).unwrap();
        fs::create_dir_all(sensitive.join("foo")).unwrap();
    }
    assert_eq!(
        one_spelling(&sensitive.join("foo")).file_name().unwrap(),
        "foo"
    );
}

#[test]
fn case_is_known_below_directories_that_shut_the_user_out() {
    let temp = tempfile::tempdir().unwrap();
    let closed = temp.path().join("closed");
    let inner = closed.join("inner");
    let open = inner.join("open");
    for directory in [&closed, &inner, &open] {
        create_directory(directory, None, Some(&acl()), false).unwrap();
    }
    // Opened before access is lost, to give it back afterwards
    let [closed, inner] = [&closed, &inner]
        .map(|path| open_no_follow(path, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap());
    let set = |directory: &File, acl: &Acl| {
        set_security(directory, &resolve(None, Some(acl), false).unwrap()).unwrap();
    };
    let system = Acl::from([(SYSTEM.to_string(), AclAccess::Full)]);
    set(&inner, &system);
    set(&closed, &system);
    let same = |directory: &Path| {
        one_spelling(&directory.join("name")) == one_spelling(&directory.join("NAME"))
    };
    let (below_closed, below_open) = (same(open.parent().unwrap()), same(&open));
    set(&closed, &acl());
    set(&inner, &acl());
    assert_eq!(below_closed, is_elevated());
    assert!(below_open);
}

#[test]
fn privileges_stay_on_until_nothing_needs_them() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("directory");
    create_directory(&directory, None, Some(&acl()), false).unwrap();
    let handle = open_no_follow(&directory, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap();
    let set = |acl: &Acl| {
        set_security(&handle, &resolve(None, Some(acl), false).unwrap()).unwrap();
    };
    let _needed = BackupPrivileges::enable();
    drop(BackupPrivileges::enable());
    set(&Acl::from([(SYSTEM.to_string(), AclAccess::Full)]));
    let listed = fs::read_dir(&directory).is_ok();
    set(&acl());
    assert_eq!(listed, is_elevated());
}

#[test]
fn a_linked_parent_is_judged_by_where_it_leads() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    let link = temp.path().join("link");
    create_directory(&real, None, Some(&acl()), false).unwrap();
    // Not every user may make a symbolic link, and not every process may follow a link that a
    // user without administrator rights made.
    if std::os::windows::fs::symlink_dir(&real, &link).is_err() {
        junction::create(&real, &link).unwrap();
    }
    if fs::read_dir(&link).is_err() {
        return;
    }
    let mut planned = PlannedDirectories::default();
    assert_eq!(
        planned.locate(&link.join("Name"), false),
        planned.locate(&real.join("Name"), false)
    );
    assert_ne!(planned.locate(&link, false), planned.locate(&real, false));

    let read_only = Acl::from([(me(), AclAccess::Read)]);
    let new = request(&link.join("new"), Some("new"));
    let refused = |planned: &PlannedDirectories| {
        change_needs_elevation(&new, &inspect_path(new.clone()).unwrap(), planned).unwrap()
    };
    let [link_handle, real_handle] = [&link, &real]
        .map(|path| open_no_follow(path, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap());
    let set = |handle: &File, acl: &Acl| {
        set_security(handle, &resolve(None, Some(acl), false).unwrap()).unwrap();
    };
    set(&link_handle, &read_only);
    assert!(!refused(&planned));
    set(&real_handle, &read_only);
    assert_eq!(refused(&planned), !is_elevated());
    set(&real_handle, &acl());

    // The run changes where the link leads, or puts a directory in its place.
    let mut change = request(&real, None);
    change.directory = true;
    change.acl = Some(read_only.clone());
    planned.add(&change, &inspect_path(change.clone()).unwrap());
    assert_eq!(refused(&planned), !is_elevated());
    change.path = link.clone();
    change.acl = Some(acl());
    planned.add(&change, &PathInspection::Missing);
    assert!(!refused(&planned));
    // What is behind the link that it replaces does not count.
    fs::write(real.join("new"), "old").unwrap();
    fs::create_dir(real.join("sub")).unwrap();
    set(&real_handle, &read_only);
    assert!(!refused(&planned));
    for path in [link.join("new"), link.join("sub").join("file")] {
        assert_eq!(
            planned.locate(&path, false),
            planned
                .locate(&link, false)
                .join(path.strip_prefix(&link).unwrap())
        );
    }
    set(&real_handle, &acl());
}

#[test]
fn a_directory_that_would_shut_its_creator_out_is_not_created() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let handle = open_no_follow(&parent, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap();
    let passes_on = |entries: &str| {
        let security = DesiredSecurity {
            owner: None,
            access: Some(AccessList::of_user_and("FA", entries)),
        };
        set_security(&handle, &security).unwrap();
    };
    let refused = |path: &[&str], acl: Option<Acl>| {
        let mut directory = request(&parent.join(path.iter().collect::<PathBuf>()), None);
        directory.directory = true;
        directory.acl = acl;
        let now = inspect_path(directory.clone()).unwrap();
        change_needs_elevation(&directory, &now, &PlannedDirectories::default()).unwrap()
    };

    // Where the parent passes nothing on, Windows gives the user's default list. What that allows
    // depends on how the user logged on, so what happens is what is expected.
    passes_on("");
    for path in [&["child"][..], &["a", "b"]] {
        let predicted = refused(path, None);
        let target = parent.join(path.iter().collect::<PathBuf>());
        let created = create_directory(&target, None, None, false);
        assert_eq!(predicted, created.is_err(), "{path:?} {created:?}");
        for directory in target.ancestors().take(path.len()) {
            let _ = fs::remove_dir(directory);
        }
        assert!(names(&parent).is_empty());
    }

    passes_on("(A;OICIIO;FA;;;SY)");
    assert_eq!(refused(&["child"], None), !is_elevated());
    assert_eq!(refused(&["a", "b"], None), !is_elevated());
    // Its own list does not depend on the parent, but that of a directory on the way does.
    assert!(!refused(&["child"], Some(acl())));
    assert_eq!(refused(&["a", "b"], Some(acl())), !is_elevated());
    assert!(names(&parent).is_empty());

    let child = parent.join("child");
    let mut directory = declared_directory(&child, None);
    let directories = std::slice::from_mut(&mut directory);
    crate::managed_files::inspect_requests(&mut [], directories).unwrap();
    let result =
        crate::managed_files::apply_labeled(&[], directories, "test", &[], false, true, true);
    if is_elevated() {
        result.unwrap();
        assert_eq!(names(&parent), ["child"]);
    } else {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("Run as administrator"), "{error}");
        assert!(names(&parent).is_empty());
        // Without the prediction, it would have been created and then have failed.
        assert!(create_directory(&parent.join("child"), None, None, false).is_err());
    }
}

#[test]
fn what_a_new_directory_replaces_is_not_judged() {
    let temp = tempfile::tempdir().unwrap();
    let top = temp.path().join("top");
    let mut change = request(&top, None);
    change.directory = true;
    change.acl = Some(acl());
    let mut planned = PlannedDirectories::default();
    let file = request(&top.join("file"), Some("content"));
    let mut removal = request(&top.join("directory"), None);
    removal.directory = true;
    removal.check_metadata = false;
    removal.recursive = true;
    // Seen through a link that was at `top`
    let refused = |request: &PrivilegedPathInspection, planned: &PlannedDirectories| {
        change_needs_elevation(request, &PathInspection::NeedsElevation, planned).unwrap()
    };
    for request in [&file, &removal] {
        assert_eq!(refused(request, &planned), !is_elevated());
    }
    planned.add(&change, &PathInspection::Missing);
    for request in [&file, &removal] {
        assert!(!refused(request, &planned));
    }
}

#[test]
fn an_owner_that_is_right_already_takes_no_right_to_change_it() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("directory");
    let modify = Acl::from([(me(), AclAccess::Modify)]);
    create_directory(&directory, None, Some(&modify), false).unwrap();
    let file = directory.join("file");
    let child = directory.join("child");
    fs::write(&file, "content").unwrap();
    fs::create_dir(&child).unwrap();
    let _privileges = BackupPrivileges::enable();
    for path in [&file, &child] {
        let mut change = request(path, None);
        change.directory = path == &child;
        change.owner = Some(me());
        change.acl = Some(acl());
        let inspection = inspect_path(change.clone()).unwrap();
        assert!(!change_needs_elevation(&change, &inspection, &Default::default()).unwrap());
    }
    set_file_security(&file, Some(&me()), Some(&acl())).unwrap();
    create_directory(&child, Some(&me()), Some(&acl()), false).unwrap();
    for path in [&file, &child] {
        let security = security(path);
        assert!(
            security
                .matches(Some(&me()), Some(&acl()), path == &child)
                .unwrap()
        );
    }
}

#[test]
fn nothing_is_below_a_file() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("file");
    fs::write(&file, "content").unwrap();
    for path in [file.join("child"), file.join("sub").join("child")] {
        let mut below = request(&path, Some("content"));
        let error = inspect_path(below.clone()).unwrap_err();
        assert!(is_not_a_directory(&error), "{error:?}");
        // There is nothing to remove.
        below.expected_content = None;
        below.check_metadata = false;
        let inspection = inspect_path(below).unwrap();
        assert!(matches!(inspection, PathInspection::Missing));
    }
}

#[test]
fn a_block_edit_keeps_the_owner() {
    let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
    let entry = Entry::open(&windows, 0).unwrap().unwrap();
    assert_eq!(
        foreign_owner(&entry).unwrap().as_ref(),
        entry.security.owner()
    );

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file");
    let block = BlockEdit {
        comment: "#".to_string(),
        id: "test".to_string(),
    };
    let _privileges = BackupPrivileges::enable();
    write_file(
        &path,
        b"before\n",
        is_elevated().then_some(SYSTEM),
        None,
        false,
    )
    .unwrap();
    let owner = security(&path).owner().cloned();
    edit_block(&path, &block, "a", None, None).unwrap();
    assert_eq!(security(&path).owner(), owner.as_ref());
    assert!(fs::read_to_string(&path).unwrap().starts_with("before"));
}

#[test]
fn a_directory_whose_permissions_cannot_be_read_takes_elevation() {
    if is_elevated() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let handle = open_no_follow(&parent, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap();
    let mut child = request(&parent.join("child"), None);
    child.directory = true;
    let refused = |rights: &str| {
        // S-1-3-4 stands for the owner, who could otherwise always read the permissions.
        let entries = format!("(A;;{rights};;;S-1-3-4)(A;OICIIO;FA;;;WD)");
        let security = DesiredSecurity {
            owner: None,
            access: Some(AccessList::of_user_and(rights, &entries)),
        };
        set_security(&handle, &security).unwrap();
        let planned = PlannedDirectories::default();
        change_needs_elevation(&child, &PathInspection::Missing, &planned).unwrap()
    };
    let with_read_control = refused("0x1f01ff");
    let without = refused("0x1d01ff");
    set_security(&handle, &resolve(None, Some(&acl()), true).unwrap()).unwrap();
    assert_eq!((with_read_control, without), (false, true));
}

#[test]
fn one_run_fills_the_directory_that_replaces_a_link() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    let top = temp.path().join("top");
    fs::create_dir(&real).unwrap();
    fs::write(real.join("file"), "content").unwrap();
    junction::create(&real, &top).unwrap();
    if fs::read_dir(&top).is_err() {
        // Some logons do not follow links that a standard user made.
        assert!(!is_elevated());
        return;
    }
    let mut directory = declared_directory(&top, None);
    directory.replace = true;
    let mut file = declared_file(&top.join("file"));
    let (files, directories) = (
        std::slice::from_mut(&mut file),
        std::slice::from_mut(&mut directory),
    );
    crate::managed_files::inspect_requests(files, directories).unwrap();
    crate::managed_files::apply_labeled(files, directories, "test", &[], false, true, true)
        .unwrap();
    assert!(!fs::symlink_metadata(&top).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(top.join("file")).unwrap(), "content");
    assert_eq!(names(&real), ["file"]);
}

#[test]
fn every_open_asks_for_synchronize() {
    if is_elevated() {
        // Other tests turn on privileges that open everything.
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file");
    fs::write(&path, "").unwrap();
    let file = open_no_follow(&path, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap();
    let may_open_with = |rights: &str, access| {
        let security = DesiredSecurity {
            owner: None,
            access: Some(AccessList::of_user_and(rights, "")),
        };
        set_security(&file, &security).unwrap();
        may_open(&path, access)
    };
    // Full access, and the same without `SYNCHRONIZE`
    for access in [0, DELETE] {
        assert!(may_open_with("0x1f01ff", access));
        assert!(!may_open_with("0x0f01ff", access));
    }
}

#[test]
fn another_owner_that_is_right_already_takes_no_elevation() {
    // Windows itself owns this one, and every user may read who does.
    let path = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
    let owner = security(&path).owner().unwrap().name();
    let mut security = resolve(Some(&owner), None, true).unwrap();
    let left_out = leave_out_current_owner(&path, &mut security).unwrap();
    // An elevated run sets it all the same.
    assert_eq!(left_out.is_some(), !is_elevated());
    assert_eq!(security.owner.is_some(), is_elevated());

    let mut change = request(&path, None);
    change.directory = true;
    let differs = PathInspection::Present {
        kind: ManagedPathKind::Directory,
        current: String::new(),
        metadata_matches: false,
        content_matches: None,
    };
    let refused = |change: &PrivilegedPathInspection| {
        change_needs_elevation(change, &differs, &Default::default()).unwrap()
    };
    change.owner = Some(owner);
    assert!(!refused(&change));
    change.owner = Some(SYSTEM.to_string());
    assert_eq!(refused(&change), !is_elevated());
}

#[test]
fn a_file_put_in_the_place_of_the_checked_one_is_noticed() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file");
    fs::write(&path, "content").unwrap();
    let file = open_no_follow(&path, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap();
    let list = resolve(None, Some(&acl()), false).unwrap();
    let owner = security(&path).owner().cloned();
    set_checked_security(&file, &list, owner.as_ref()).unwrap();
    set_checked_security(&file, &list, None).unwrap();
    // The owner that was read belonged to another file.
    let other = Sid::lookup(SYSTEM).unwrap();
    assert!(set_checked_security(&file, &list, other.as_ref()).is_err());
}

#[test]
fn a_new_directory_is_predicted_to_open_as_windows_opens_it() {
    if is_elevated() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("parent");
    let child = parent.join("child");
    fs::create_dir(&parent).unwrap();
    let handle = open_no_follow(&parent, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap();
    let user = Sid::current_user().unwrap();
    let set = |own: &str, passed_on: &str| {
        let entries = format!("(A;OICIIO;{passed_on};;;{})", user.as_str());
        let security = DesiredSecurity {
            owner: None,
            access: Some(AccessList::of_user_and(own, &entries)),
        };
        set_security(&handle, &security).unwrap();
    };
    let mut request = request(&child, None);
    request.directory = true;
    let mut outcomes = vec![];
    // Full access, and the same without the right to list the directory
    for own in ["0x1f01ff", "0x1f01fe"] {
        // `SYNCHRONIZE`, also with `READ_ATTRIBUTES`, and the latter alone
        for passed_on in ["0x100000", "0x100080", "0x80"] {
            set(own, passed_on);
            let predicted = change_needs_elevation(
                &request,
                &PathInspection::Missing,
                &PlannedDirectories::default(),
            )
            .unwrap();
            let refused = create_directory(&child, None, None, false).is_err();
            outcomes.push((own, passed_on, predicted, refused));
            set("FA", "FA");
            fs::remove_dir(&child).unwrap();
        }
    }
    // The same through a directory that the run creates on the way
    set("0x1f01fe", "0x100000");
    let mut below = request.clone();
    below.path = child.join("below");
    let planned = PlannedDirectories::default();
    assert!(change_needs_elevation(&below, &PathInspection::Missing, &planned).unwrap());
    set("FA", "FA");
    assert!(!change_needs_elevation(&below, &PathInspection::Missing, &planned).unwrap());

    for (own, passed_on, predicted, refused) in &outcomes {
        assert_eq!(predicted, refused, "{own} {passed_on}: {outcomes:?}");
    }
    assert!(outcomes.iter().any(|outcome| outcome.3));
    assert!(outcomes.iter().any(|outcome| !outcome.3));
}

#[test]
fn a_replaced_file_that_cannot_be_opened_does_not_stop_the_plan() {
    let temp = tempfile::tempdir().unwrap();
    let top = temp.path().join("top");
    fs::write(&top, "").unwrap();
    let handle = open_no_follow(&top, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap();
    let system_only = Acl::from([(SYSTEM.to_string(), AclAccess::Full)]);
    set_security(&handle, &resolve(None, Some(&system_only), false).unwrap()).unwrap();
    drop(handle);

    let mut directory = declared_directory(&top, None);
    directory.replace = true;
    let mut file = declared_file(&top.join("file"));
    let (files, directories) = (
        std::slice::from_mut(&mut file),
        std::slice::from_mut(&mut directory),
    );
    crate::managed_files::inspect_requests(files, directories).unwrap();
    assert_eq!(files[0].plan().unwrap().action, ResourceAction::Create);
    let result =
        crate::managed_files::apply_labeled(files, directories, "test", &[], false, true, true);
    if is_elevated() {
        result.unwrap();
        assert_eq!(fs::read_to_string(top.join("file")).unwrap(), "content");
    } else {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("Run as administrator"), "{error}");
        assert!(fs::symlink_metadata(&top).unwrap().is_file());
    }
}

#[test]
fn a_directory_that_became_a_link_is_not_walked_through() {
    let temp = tempfile::tempdir().unwrap();
    let (real, other) = (temp.path().join("real"), temp.path().join("other"));
    fs::create_dir_all(real.join("sub")).unwrap();
    fs::create_dir_all(other.join("sub")).unwrap();
    let held = hold(&real).unwrap();
    assert!(hold_in(&held, &real.join("sub")).unwrap().is_some());
    assert!(hold_in(&held, &real.join("missing")).unwrap().is_none());
    // As if `real` led to `other` since it was held
    let error = hold_in(&held, &other.join("sub")).unwrap_err();
    assert!(error.downcast_ref::<UntrustedLink>().is_some(), "{error:?}");
}

#[test]
fn a_new_file_is_protected_like_any_other() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let handle = open_no_follow(&parent, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap();
    // The parent passes nothing on, or full access for everyone.
    for entries in ["", "(A;OICIIO;FA;;;WD)"] {
        let list = DesiredSecurity {
            owner: None,
            access: Some(AccessList::of_user_and("FA", entries)),
        };
        set_security(&handle, &list).unwrap();
        let (ours, plain) = (parent.join("ours"), parent.join("plain"));
        write_file(&ours, b"content", None, None, false).unwrap();
        fs::write(&plain, "content").unwrap();
        // Writing it again keeps the list.
        for content in ["content", "new"] {
            write_file(&ours, content.as_bytes(), None, None, false).unwrap();
            assert_eq!(
                format!("{:?}", security(&ours)),
                format!("{:?}", security(&plain))
            );
            assert_eq!(fs::read_to_string(&ours).unwrap(), content);
        }
        fs::remove_file(&ours).unwrap();
        fs::remove_file(&plain).unwrap();
    }
}

#[test]
fn a_tree_that_an_earlier_change_hides_is_not_removable() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("parent");
    let tree = parent.join("tree");
    fs::create_dir_all(&tree).unwrap();
    let user = Sid::current_user().unwrap();
    let everything = DesiredSecurity {
        owner: None,
        access: Some(AccessList::of_user_and(
            "FA",
            &format!("(A;OICIIO;FA;;;{})", user.as_str()),
        )),
    };
    let handle = open_no_follow(&parent, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap();
    set_security(&handle, &everything).unwrap();
    // Its own entry allows removing it, but not listing it. The rest it inherits.
    let own = DesiredSecurity {
        owner: None,
        access: Some(AccessList::inherited_and("0x130080")),
    };
    let tree_handle = open_no_follow(&tree, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap();
    set_security(&tree_handle, &own).unwrap();
    drop(tree_handle);
    assert!(fs::read_dir(&tree).is_ok());

    let mut removal = request(&tree, None);
    removal.directory = true;
    removal.check_metadata = false;
    removal.recursive = true;
    let now = inspect_path(removal.clone()).unwrap();
    let mut planned = PlannedDirectories::default();
    assert!(!change_needs_elevation(&removal, &now, &planned).unwrap());

    let system_only = Acl::from([(SYSTEM.to_string(), AclAccess::Full)]);
    let mut above = request(&parent, None);
    above.directory = true;
    above.acl = Some(system_only.clone());
    planned.add(&above, &inspect_path(above.clone()).unwrap());
    assert_eq!(
        change_needs_elevation(&removal, &now, &planned).unwrap(),
        !is_elevated()
    );
    if is_elevated() {
        return;
    }

    let before = format!("{:?}", security(&parent));
    let mut remove = declared_directory(&tree, None);
    remove.state = ManagedState::Absent;
    remove.recursive = true;
    let mut directories = [declared_directory(&parent, Some(system_only)), remove];
    crate::managed_files::inspect_requests(&mut [], &mut directories).unwrap();
    let error =
        crate::managed_files::apply_labeled(&[], &directories, "test", &[], false, true, true)
            .unwrap_err()
            .to_string();
    assert!(error.contains("Run as administrator"), "{error}");
    assert_eq!(format!("{:?}", security(&parent)), before);
    assert!(tree.exists());
}

#[test]
fn a_new_file_can_be_written_without_the_rights_it_inherits() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let user = Sid::current_user().unwrap();
    // Files in it may be read, and not deleted or given another owner. The directory itself does
    // not allow deleting them either.
    let entries = format!("(D;OICIIO;SDWO;;;{0})(A;OICIIO;FR;;;{0})", user.as_str());
    let list = |rights| DesiredSecurity {
        owner: None,
        access: Some(AccessList::of_user_and(rights, &entries)),
    };
    let handle = open_no_follow(&parent, READ_CONTROL | WRITE_DAC, SHARE_ALL).unwrap();
    set_security(&handle, &list("0x1301bf")).unwrap();
    for (name, owner) in [("file", None), ("owned", Some(me()))] {
        let path = parent.join(name);
        write_file(&path, b"content", owner.as_deref(), None, false).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "content");
        if !is_elevated() {
            // The rights really are missing once the file is there.
            for right in [WRITE_DATA, WRITE_OWNER, DELETE] {
                assert!(
                    open_no_follow(&path, right, SHARE_ALL).is_err(),
                    "{right:x}"
                );
            }
        }
    }
    // So that the temporary directory can go
    set_security(&handle, &list("FA")).unwrap();
}
