use super::*;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn identity(repo: &Path) {
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "T"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
}

/// A bare origin holding `files`, in `origins/<name>.git`.
fn origin(root: &Path, name: &str, files: &[(&str, &str)]) -> PathBuf {
    let bare = root.join("origins").join(format!("{name}.git"));
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare", "-b", "main"]);
    let seed = root.join("seed").join(name);
    fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-q", "-b", "main"]);
    identity(&seed);
    for (path, text) in files {
        let file = seed.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }
    git(&seed, &["add", "-A"]);
    git(&seed, &["commit", "-q", "-m", "init"]);
    git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&seed, &["push", "-q", "-u", "origin", "main"]);
    bare
}

fn clone(bare: &Path, into: &Path) -> PathBuf {
    fs::create_dir_all(into.parent().unwrap()).unwrap();
    git(
        into.parent().unwrap(),
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            into.to_str().unwrap(),
        ],
    );
    identity(into);
    dunce::canonicalize(into).unwrap()
}

/// A machine's config folder, and the project `demo` cloned into
/// `<work>/demo/` with this machine's records of it.
struct Setup {
    machine: Machine,
    dir: PathBuf,
}

const SETTINGS: &str = "project = demo\nrepos = demo-code\n";

fn project(root: &Path, settings: &str) -> (PathBuf, PathBuf) {
    let tickets = origin(
        root,
        "demo-tickets",
        &[(".settings", settings), ("tasks/backlog/.gitkeep", "")],
    );
    let documents = origin(root, "demo-documents", &[("README.md", "# demo\n")]);
    (tickets, documents)
}

fn machine_with(root: &Path, work: &str) -> Setup {
    let dir = root.join(work).join("demo");
    let tickets = clone(
        &root.join("origins/demo-tickets.git"),
        &dir.join("demo-tickets"),
    );
    let documents = clone(
        &root.join("origins/demo-documents.git"),
        &dir.join("demo-documents"),
    );
    let dir = dunce::canonicalize(&dir).unwrap();
    let config = root.join(format!("{work}-config"));
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("repos"),
        format!(
            "# Repositories KanRite knows about, one path per line.\n{}\n{}\n",
            tickets.display(),
            documents.display()
        ),
    )
    .unwrap();
    fs::write(
        config.join("project-trust"),
        format!("{} = demo\n", tickets.join("tasks").display()),
    )
    .unwrap();
    fs::write(
        config.join("config"),
        format!(
            "ui.hidden-projects = /elsewhere/x-tickets,{}\nui.board = {}\n",
            tickets.display(),
            tickets.display()
        ),
    )
    .unwrap();
    fs::write(dir.join(".current-project"), "demo\n").unwrap();
    fs::write(dir.join("CLAUDE.md"), "@demo-documents/CLAUDE.md\n").unwrap();
    Setup {
        machine: Machine {
            config,
            temp: root.join("no-temp"),
        },
        dir,
    }
}

fn request(dir: &Path) -> Request {
    Request {
        dir: dir.to_path_buf(),
        old: "demo".to_string(),
        new: "acme".to_string(),
        local_only: false,
    }
}

fn no_gh(args: &[&str]) -> Result<String> {
    panic!("gh called for a local origin: {args:?}")
}

fn said(events: &[Event], text: &str) -> bool {
    events.iter().any(|event| match event {
        Event::Info(line) | Event::Warn(line) => line.contains(text),
    })
}

#[test]
fn renames_everything_on_a_local_origin() {
    let tmp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(tmp.path()).unwrap();
    project(&root, SETTINGS);
    let setup = machine_with(&root, "work");

    let events = rename(&request(&setup.dir), &setup.machine, &mut no_gh).unwrap();

    // The forge: both bare repositories renamed.
    assert!(root.join("origins/acme-tickets.git").is_dir());
    assert!(root.join("origins/acme-documents.git").is_dir());
    assert!(!root.join("origins/demo-tickets.git").exists());
    // The folders, the holding one included (it's named after the project).
    let dir = root.join("work/acme");
    let tickets = dir.join("acme-tickets");
    assert!(tickets.join("tasks").is_dir());
    assert!(dir.join("acme-documents/README.md").is_file());
    assert!(!root.join("work/demo").exists());
    // Each clone's origin.
    assert!(git(&tickets, &["remote", "get-url", "origin"]).ends_with("acme-tickets.git"));
    assert!(
        git(
            &dir.join("acme-documents"),
            &["remote", "get-url", "origin"]
        )
        .ends_with("acme-documents.git")
    );
    // The board, pushed for the team.
    let pushed = git(
        &root.join("origins/acme-tickets.git"),
        &["show", "main:.settings"],
    );
    assert!(pushed.contains("project = acme"), "{pushed}");
    assert!(pushed.contains("renamed-from = demo"), "{pushed}");
    assert!(
        pushed.contains("repos = demo-code"),
        "a code repository keeps its name"
    );
    // This machine's records.
    let repos = fs::read_to_string(setup.machine.repos()).unwrap();
    assert!(repos.contains(&tickets.display().to_string()), "{repos}");
    assert!(repos.contains(&dir.join("acme-documents").display().to_string()));
    assert!(!repos.contains("/demo/"), "{repos}");
    let trust = Config::load_from(&setup.machine.trust());
    assert_eq!(
        trust.get(&tickets.join("tasks").display().to_string()),
        Some("acme")
    );
    let config = Config::load_from(&setup.machine.settings());
    assert_eq!(
        config.get(HIDDEN),
        Some(format!("/elsewhere/x-tickets,{}", tickets.display()).as_str())
    );
    assert_eq!(
        config.get(LAST_BOARD),
        Some(tickets.display().to_string().as_str())
    );
    assert_eq!(current_project::read(&dir).as_deref(), Some("acme"));
    assert_eq!(
        fs::read_to_string(dir.join("CLAUDE.md")).unwrap(),
        "@acme-documents/CLAUDE.md\n"
    );
    assert!(said(
        &events,
        "code repositories keep their names: demo-code"
    ));
    // And project trust accepts the board as it is now.
    crate::project_trust::check_at(&Board::in_repo(&tickets), &setup.machine.trust()).unwrap();
}

#[test]
fn running_it_again_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(tmp.path()).unwrap();
    project(&root, SETTINGS);
    let setup = machine_with(&root, "work");
    rename(&request(&setup.dir), &setup.machine, &mut no_gh).unwrap();
    let dir = root.join("work/acme");
    let before = git(&dir.join("acme-tickets"), &["rev-parse", "HEAD"]);
    let repos = fs::read_to_string(setup.machine.repos()).unwrap();

    let events = rename(&request(&dir), &setup.machine, &mut no_gh).unwrap();

    assert!(said(&events, "the board already says acme"));
    assert_eq!(
        git(&dir.join("acme-tickets"), &["rev-parse", "HEAD"]),
        before
    );
    assert_eq!(fs::read_to_string(setup.machine.repos()).unwrap(), repos);
}

#[test]
fn a_teammate_catches_up_with_the_same_command() {
    let tmp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(tmp.path()).unwrap();
    project(&root, SETTINGS);
    let mine = machine_with(&root, "work");
    let theirs = machine_with(&root, "theirs");
    rename(&request(&mine.dir), &mine.machine, &mut no_gh).unwrap();

    rename(&request(&theirs.dir), &theirs.machine, &mut no_gh).unwrap();

    let tickets = root.join("theirs/acme/acme-tickets");
    assert!(git(&tickets, &["remote", "get-url", "origin"]).ends_with("acme-tickets.git"));
    let settings = board_settings::load(&Board::in_repo(&tickets));
    assert_eq!(
        settings.project(),
        Some("acme"),
        "pulled, not renamed twice"
    );
    assert_eq!(
        git(&tickets, &["log", "--format=%s", "-1"]),
        "settings: project \"demo -> acme\""
    );
    let trust = Config::load_from(&theirs.machine.trust());
    assert_eq!(
        trust.get(&tickets.join("tasks").display().to_string()),
        Some("acme")
    );
}

#[test]
fn a_taken_name_is_refused_before_anything_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(tmp.path()).unwrap();
    project(&root, SETTINGS);
    let setup = machine_with(&root, "work");
    // Another repository already has the documents' new name.
    fs::create_dir_all(root.join("origins/acme-documents.git")).unwrap();

    let err = rename(&request(&setup.dir), &setup.machine, &mut no_gh).unwrap_err();

    assert!(format!("{err:#}").contains("already exists"), "{err:#}");
    assert!(
        root.join("origins/demo-tickets.git").is_dir(),
        "tickets not renamed either"
    );
    assert!(setup.dir.join("demo-tickets").is_dir());
}

#[test]
fn uncommitted_edits_in_the_tickets_clone_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(tmp.path()).unwrap();
    project(&root, SETTINGS);
    let setup = machine_with(&root, "work");
    fs::write(
        setup.dir.join("demo-tickets/.settings"),
        "project = demo\nx = 1\n",
    )
    .unwrap();

    let err = rename(&request(&setup.dir), &setup.machine, &mut no_gh).unwrap_err();

    assert!(format!("{err:#}").contains("uncommitted"), "{err:#}");
    assert!(root.join("origins/demo-tickets.git").is_dir());
}

#[test]
fn a_bad_or_unchanged_name_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(tmp.path()).unwrap();
    project(&root, SETTINGS);
    let setup = machine_with(&root, "work");
    let mut same = request(&setup.dir);
    same.new = "Demo".to_string();
    assert!(rename(&same, &setup.machine, &mut no_gh).is_err());
    let mut bad = request(&setup.dir);
    bad.new = "has space".to_string();
    assert!(rename(&bad, &setup.machine, &mut no_gh).is_err());
    let mut missing = request(&setup.dir);
    missing.old = "nothing".to_string();
    let err = rename(&missing, &setup.machine, &mut no_gh).unwrap_err();
    assert!(
        format!("{err:#}").contains("no project 'nothing'"),
        "{err:#}"
    );
}

#[test]
fn a_project_groups_folder_keeps_its_name() {
    let tmp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(tmp.path()).unwrap();
    project(&root, SETTINGS);
    let setup = machine_with(&root, "work");
    let other = origin(
        &root,
        "other-tickets",
        &[
            (".settings", "project = other\n"),
            ("tasks/backlog/.gitkeep", ""),
        ],
    );
    clone(&other, &setup.dir.join("other-tickets"));

    rename(&request(&setup.dir), &setup.machine, &mut no_gh).unwrap();

    assert!(setup.dir.join("acme-tickets").is_dir(), "renamed in place");
    assert!(setup.dir.join("other-tickets").is_dir());
    assert!(!root.join("work/acme").exists());
}

/// A fake `gh`: answers from `repos` (`owner/name` → id and name), records
/// every call, and accepts a rename.
struct FakeGh {
    repos: Vec<(&'static str, &'static str, &'static str)>,
    calls: Vec<String>,
}

impl FakeGh {
    fn call(&mut self, args: &[&str]) -> Result<String> {
        self.calls.push(args.join(" "));
        if args.contains(&"PATCH") {
            return Ok(String::new());
        }
        let slug = args[1].trim_start_matches("repos/");
        match self.repos.iter().find(|(s, _, _)| *s == slug) {
            Some((_, id, name)) => Ok(format!("{id}\t{name}\n")),
            None => bail!("gh: Not Found (HTTP 404)"),
        }
    }
}

fn on_github(root: &Path) -> Setup {
    project(root, "project = demo\nsync = off\ncommit = off\n");
    let setup = machine_with(root, "work");
    for kind in ["tickets", "documents"] {
        git(
            &setup.dir.join(format!("demo-{kind}")),
            &[
                "remote",
                "set-url",
                "origin",
                &format!("git@github.com:acme-org/demo-{kind}.git"),
            ],
        );
    }
    setup
}

#[test]
fn on_github_each_repository_is_renamed_through_gh() {
    let tmp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(tmp.path()).unwrap();
    let setup = on_github(&root);
    let mut fake = FakeGh {
        repos: vec![("acme-org/demo-tickets", "1", "demo-tickets")],
        calls: Vec::new(),
    };

    let events = rename(
        &request(&setup.dir),
        &setup.machine,
        &mut |args: &[&str]| fake.call(args),
    )
    .unwrap();

    assert!(
        fake.calls
            .iter()
            .any(|c| c == "api -X PATCH repos/acme-org/demo-tickets -f name=acme-tickets --silent"),
        "{:?}",
        fake.calls
    );
    assert!(
        !fake
            .calls
            .iter()
            .any(|c| c.contains("PATCH repos/acme-org/demo-documents"))
    );
    assert!(said(&events, "isn't on GitHub"));
    let tickets = root.join("work/acme/acme-tickets");
    assert_eq!(
        git(&tickets, &["remote", "get-url", "origin"]),
        "git@github.com:acme-org/acme-tickets.git"
    );
}

#[test]
fn on_github_a_rename_already_made_is_recognised() {
    let tmp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(tmp.path()).unwrap();
    let setup = on_github(&root);
    // GitHub answers the old name with the repository under its new one.
    let mut fake = FakeGh {
        repos: vec![
            ("acme-org/demo-tickets", "1", "acme-tickets"),
            ("acme-org/acme-tickets", "1", "acme-tickets"),
        ],
        calls: Vec::new(),
    };

    let events = rename(
        &request(&setup.dir),
        &setup.machine,
        &mut |args: &[&str]| fake.call(args),
    )
    .unwrap();

    assert!(
        !fake.calls.iter().any(|c| c.contains("PATCH")),
        "{:?}",
        fake.calls
    );
    assert!(said(&events, "already renamed on GitHub"));
}

#[test]
fn on_github_a_name_someone_else_has_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(tmp.path()).unwrap();
    let setup = on_github(&root);
    let mut fake = FakeGh {
        repos: vec![
            ("acme-org/demo-tickets", "1", "demo-tickets"),
            ("acme-org/acme-tickets", "2", "acme-tickets"),
        ],
        calls: Vec::new(),
    };

    let err = rename(
        &request(&setup.dir),
        &setup.machine,
        &mut |args: &[&str]| fake.call(args),
    )
    .unwrap_err();

    assert!(
        format!("{err:#}").contains("already exists on GitHub"),
        "{err:#}"
    );
    assert!(!fake.calls.iter().any(|c| c.contains("PATCH")));
    assert!(setup.dir.join("demo-tickets").is_dir());
}

#[test]
fn map_path_takes_the_first_move_that_covers_a_path() {
    let moves = vec![
        (
            PathBuf::from("/w/demo/demo-tickets"),
            PathBuf::from("/w/acme/acme-tickets"),
        ),
        (PathBuf::from("/w/demo"), PathBuf::from("/w/acme")),
    ];
    assert_eq!(
        map_path(Path::new("/w/demo/demo-tickets/tasks"), &moves),
        Some(PathBuf::from("/w/acme/acme-tickets/tasks"))
    );
    assert_eq!(
        map_path(Path::new("/w/demo/demo-code"), &moves),
        Some(PathBuf::from("/w/acme/demo-code"))
    );
    assert_eq!(map_path(Path::new("/w/demo-other"), &moves), None);
}
