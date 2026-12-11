//! `rite project rename <old> <new>` (ticket 417): renames a project, its
//! tickets and documents repositories, their folders and this machine's
//! records of them, together.
//!
//! Before this, every rename was a list of hand edits (tickets 313 and 325),
//! and project trust made it break every other machine. Now:
//!
//! 1. **Checks**, changing nothing when one fails: the names, where the
//!    project is, folders in the way, uncommitted edits in the tickets
//!    clone, and on the forge whether the new names are free.
//! 2. **The forge**: on GitHub through `gh api -X PATCH` (a closure, so
//!    tests pass a fake); a local bare origin is renamed on disk. Each
//!    clone's `origin` is pointed at the new name.
//! 3. **The board**: `project = new` and `renamed-from = old` in the tickets
//!    `.settings`, with a declared `{old}-tickets`/`-documents` renamed, in
//!    one auto-commit. Other machines' project trust follows a rename from
//!    the name they last saw ([`crate::project_trust`]), and `rite doctor`
//!    tells them to run the same command.
//! 4. **The folders**: `{old}-tickets` and `{old}-documents`, and the folder
//!    holding them when it's named `old` and holds nothing else.
//! 5. **This machine's records** ([`relocate`]): the registry, project
//!    trust, the hidden and folded lists and `ui.board` in `config`,
//!    `.current-project` and the `CLAUDE.md` stub.
//!
//! Every step looks first and does only what's left, so the command can be
//! run again after a failure, and a teammate runs the same command to catch
//! their machine up: the forge and the board are already renamed, so only
//! their folders and records change. Declared code repositories keep their
//! names. Nothing here prints; what happened comes back as events.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::board::Board;
use crate::board_settings::{self, validate_project_name};
use crate::clone::sibling_url;
use crate::current_project;
use crate::doctor::Machine;
use crate::git;
use crate::my_work::{FOLDED, HIDDEN};
use crate::names;
use crate::new_repo::Gh;
use crate::project_group;
use crate::settings::Config;
use crate::sync::{self, Purpose};
use crate::transition::{self, Event};

/// riteui's last board, in `config` (rite-ui's `LAST_BOARD`).
const LAST_BOARD: &str = "ui.board";

/// What to rename: the project in `dir` (its folder, as
/// [`current_project::project_dir`] finds it) from `old` to `new`.
#[derive(Clone, Debug)]
pub struct Request {
    pub dir: PathBuf,
    pub old: String,
    pub new: String,
    /// Leave the forge alone: the repositories were renamed some other way,
    /// or are to keep their names.
    pub local_only: bool,
}

/// Where the project's repositories live.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Forge {
    GitHub {
        owner: String,
    },
    /// A bare repository beside the tickets clone's local origin.
    Local,
    /// No origin, or `--local-only`.
    None,
}

/// What's to be done to one repository on the forge.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    Rename,
    AlreadyDone,
    /// Not on the forge under either name (a project with no documents
    /// repository there, say): nothing to rename.
    Missing,
}

/// One of the project's two repositories.
#[derive(Clone, Debug)]
struct Repo {
    kind: &'static str,
    /// Its clone here, under whichever name it has now.
    clone: Option<PathBuf>,
    /// Its `origin`, or what it would be beside the tickets origin.
    origin: Option<String>,
    action: Action,
}

impl Repo {
    fn old_name(&self, old: &str) -> String {
        format!("{old}-{}", self.kind)
    }

    fn new_name(&self, new: &str) -> String {
        format!("{new}-{}", self.kind)
    }
}

/// Renames the project as `request` says, with `gh` for GitHub
/// ([`crate::new_repo::gh`] for real) and this `machine`'s records.
pub fn rename(request: &Request, machine: &Machine, gh: Gh) -> Result<Vec<Event>> {
    let Request {
        old,
        new,
        local_only,
        ..
    } = request;
    let (old, new) = (old.as_str(), new.as_str());
    validate_project_name(new)?;
    if names::same(old, new) {
        bail!("'{old}' and '{new}' are the same name");
    }
    let dir = dunce::canonicalize(&request.dir)
        .with_context(|| format!("{} doesn't exist", request.dir.display()))?;
    let mut events = Vec::new();

    // 1. Checks: nothing is changed until all of them pass.
    let tickets = find_tickets(&dir, old, new)?;
    let documents = find_documents(&dir, old, new)?;
    if git::has_local_edits(&tickets) == Some(true) {
        bail!(
            "{} has uncommitted changes: commit or stash them, then rename",
            tickets.display()
        );
    }
    let forge = if *local_only {
        Forge::None
    } else {
        forge_of(&tickets)?
    };
    let mut repos = vec![
        Repo {
            kind: "tickets",
            origin: git::remote_url(&tickets),
            clone: Some(tickets.clone()),
            action: Action::Missing,
        },
        Repo {
            kind: "documents",
            origin: documents.as_deref().and_then(git::remote_url).or_else(|| {
                git::remote_url(&tickets).map(|url| sibling_url(&url, &format!("{old}-documents")))
            }),
            clone: documents.clone(),
            action: Action::Missing,
        },
    ];
    for repo in &mut repos {
        repo.action = match &forge {
            Forge::GitHub { owner } => {
                probe_github(gh, owner, &repo.old_name(old), &repo.new_name(new))?
            }
            Forge::Local => probe_local(repo.origin.as_deref(), &repo.new_name(new))?,
            Forge::None => Action::Missing,
        };
    }

    // 2. The forge, then each clone's origin.
    for repo in &repos {
        let (from, to) = (repo.old_name(old), repo.new_name(new));
        match (&forge, &repo.action) {
            (Forge::GitHub { owner }, Action::Rename) => {
                gh(&[
                    "api",
                    "-X",
                    "PATCH",
                    &format!("repos/{owner}/{from}"),
                    "-f",
                    &format!("name={to}"),
                    "--silent",
                ])
                .with_context(|| format!("renaming {owner}/{from} on GitHub"))?;
                events.push(info(format!(
                    "renamed {owner}/{from} to {owner}/{to} on GitHub"
                )));
            }
            (Forge::Local, Action::Rename) => {
                if let Some(origin) = &repo.origin {
                    let target = sibling_url(origin, &to);
                    fs::rename(origin, &target)
                        .with_context(|| format!("renaming {origin} to {target}"))?;
                    events.push(info(format!("renamed {origin} to {target}")));
                }
            }
            (Forge::GitHub { owner }, Action::AlreadyDone) => {
                events.push(info(format!("{owner}/{to} is already renamed on GitHub")));
            }
            (Forge::GitHub { owner }, Action::Missing) if repo.kind == "documents" => {
                events.push(info(format!(
                    "{owner}/{from} isn't on GitHub, so there was nothing to rename there"
                )));
            }
            _ => {}
        }
        if forge != Forge::None
            && repo.action != Action::Missing
            && let Some(clone) = &repo.clone
        {
            point_origin(clone, &from, &to, &mut events)?;
        }
    }
    if forge == Forge::None && !local_only && git::remote_url(&tickets).is_none() {
        events.push(info(
            "the tickets repository has no origin, so only this machine changes".to_string(),
        ));
    }

    // 3. The board: caught up first, so a teammate's rename is found, not made twice.
    let board = Board::in_repo(&tickets);
    events.extend(sync::catch_up(&board, Purpose::Write)?);
    let settings = board_settings::load(&board);
    if settings
        .project()
        .is_some_and(|project| names::same(project, new))
    {
        events.push(info(format!("the board already says {new}")));
    } else {
        let detail = format!("{old} -> {new}");
        let (changed, warning) =
            transition::with_auto_commit(&board, "settings", "project", &detail, || {
                let mut settings = board_settings::load(&board);
                let changed = settings.rename_project(old, new)?;
                settings.save(&board)?;
                Ok(changed)
            })?;
        if changed {
            events.push(info(format!("the board is now {new} (renamed from {old})")));
        }
        if let Some(warning) = warning {
            events.push(Event::Warn(warning));
        }
    }

    // 4. The folders.
    for repo in &repos {
        let to = dir.join(repo.new_name(new));
        if let Some(clone) = &repo.clone
            && clone != &to
        {
            fs::rename(clone, &to)
                .with_context(|| format!("renaming {} to {}", clone.display(), to.display()))?;
            events.push(info(format!(
                "moved {} to {}",
                clone.display(),
                to.display()
            )));
        }
    }
    let mut final_dir = dir.clone();
    if let Some(renamed) = rename_holding_folder(&dir, old, new)? {
        events.push(info(format!(
            "moved {} to {} (cd there: this shell's folder is gone)",
            dir.display(),
            renamed.display()
        )));
        final_dir = renamed;
    }
    // Every place the project's folders may have been, so the records follow
    // whether the folders moved now or in an earlier run; and a run after the
    // holding folder moved, from inside the new one.
    let mut dirs = vec![dir.clone()];
    if let Some(parent) = dir.parent()
        && dir
            .file_name()
            .is_some_and(|name| names::same(&name.to_string_lossy(), new))
    {
        dirs.push(parent.join(old));
    }
    let mut all_moves = Vec::new();
    for from_dir in &dirs {
        for repo in &repos {
            all_moves.push((
                from_dir.join(repo.old_name(old)),
                final_dir.join(repo.new_name(new)),
            ));
            all_moves.push((
                from_dir.join(repo.new_name(new)),
                final_dir.join(repo.new_name(new)),
            ));
        }
        all_moves.push((from_dir.clone(), final_dir.clone()));
    }

    // 5. This machine's records.
    for changed in relocate(machine, &all_moves, old, new)? {
        events.push(info(changed));
    }
    if current_project::read(&final_dir).is_some_and(|name| names::same(&name, old)) {
        current_project::write(&final_dir, new)?;
        events.push(info(format!("{new} is this folder's current project")));
    }
    let stub = final_dir.join("CLAUDE.md");
    if fs::read_to_string(&stub)
        .is_ok_and(|text| text.trim() == format!("@{old}-documents/CLAUDE.md"))
    {
        fs::write(&stub, format!("@{new}-documents/CLAUDE.md\n"))
            .with_context(|| format!("writing {}", stub.display()))?;
        events.push(info(format!(
            "{} imports {new}-documents/CLAUDE.md",
            stub.display()
        )));
    }

    // 6. What it didn't do.
    let code: Vec<String> =
        board_settings::load(&Board::in_repo(&final_dir.join(format!("{new}-tickets"))))
            .repos()
            .into_iter()
            .filter(|name| {
                !names::same(name, &format!("{new}-tickets"))
                    && !names::same(name, &format!("{new}-documents"))
            })
            .collect();
    if !code.is_empty() {
        events.push(info(format!(
            "code repositories keep their names: {} (rename them on the forge, then `rite register` the clone)",
            code.join(", ")
        )));
    }
    events.push(info(format!(
        "renamed {old} to {new}; an open riteui needs reopening, and teammates run `rite project rename {old} {new}` after their next pull"
    )));
    Ok(events)
}

fn info(text: String) -> Event {
    Event::Info(text)
}

/// The project's tickets clone in `dir`: `{old}-tickets`, or `{new}-tickets`
/// when an earlier run (here or a teammate's) has renamed it already.
fn find_tickets(dir: &Path, old: &str, new: &str) -> Result<PathBuf> {
    let from = names::find_folder(dir, &format!("{old}-tickets"));
    let to = names::find_folder(dir, &format!("{new}-tickets"));
    let settings = |root: &Path| board_settings::load(&Board::in_repo(root));
    match (from, to) {
        (Some(from), Some(to)) => bail!(
            "both {} and {} are here: keep one, then rename",
            from.display(),
            to.display()
        ),
        (Some(from), None) => {
            let settings = settings(&from);
            match settings.project() {
                None => {}
                Some(project) if names::same(project, old) => {}
                Some(project)
                    if names::same(project, new)
                        && settings
                            .renamed_from()
                            .is_some_and(|was| names::same(was, old)) => {}
                Some(project) => bail!(
                    "{} says its project is '{project}', not '{old}'",
                    from.display()
                ),
            }
            Ok(from)
        }
        (None, Some(to)) => {
            let settings = settings(&to);
            let renamed = settings.project().is_some_and(|p| names::same(p, new))
                && settings
                    .renamed_from()
                    .is_some_and(|was| names::same(was, old));
            if !renamed {
                bail!(
                    "a project called {new} is already in {}: choose another name",
                    dir.display()
                );
            }
            Ok(to)
        }
        (None, None) => {
            let here: Vec<String> = current_project::projects(dir)
                .into_iter()
                .map(|p| p.name)
                .collect();
            if here.is_empty() {
                bail!("no project '{old}' in {}", dir.display());
            }
            bail!(
                "no project '{old}' in {} (one of: {})",
                dir.display(),
                here.join(", ")
            )
        }
    }
}

/// The project's documents clone in `dir`, if it has one here.
fn find_documents(dir: &Path, old: &str, new: &str) -> Result<Option<PathBuf>> {
    let from = names::find_folder(dir, &format!("{old}-documents"));
    let to = names::find_folder(dir, &format!("{new}-documents"));
    match (from, to) {
        (Some(from), Some(to)) => bail!(
            "both {} and {} are here: keep one, then rename",
            from.display(),
            to.display()
        ),
        (from, to) => Ok(from.or(to)),
    }
}

/// Where the tickets clone's origin is. Another forge is refused: rename
/// there by hand, then run with `--local-only`.
fn forge_of(tickets: &Path) -> Result<Forge> {
    let Some(origin) = git::remote_url(tickets) else {
        return Ok(Forge::None);
    };
    if git::is_local_path(&origin) {
        return Ok(Forge::Local);
    }
    let identity = git::url_identity(&origin);
    let mut parts = identity.split('/');
    match (parts.next(), parts.next()) {
        (Some("github.com"), Some(owner)) if !owner.is_empty() => Ok(Forge::GitHub {
            owner: owner.to_string(),
        }),
        _ => bail!(
            "rite can only rename repositories on GitHub: rename them on {} by hand, then `rite project rename --local-only`",
            identity.split('/').next().unwrap_or("your forge")
        ),
    }
}

/// A repository on GitHub: its id and name, or `None` when there's none.
/// GitHub answers a renamed repository's old name with the repository under
/// its new one, which is how a rename already made is recognised.
fn lookup(gh: Gh, slug: &str) -> Result<Option<(String, String)>> {
    match gh(&["api", &format!("repos/{slug}"), "--jq", "[.id,.name]|@tsv"]) {
        Ok(out) => {
            let mut fields = out.trim().split('\t');
            match (fields.next(), fields.next()) {
                (Some(id), Some(name)) if !id.is_empty() => {
                    Ok(Some((id.to_string(), name.to_string())))
                }
                _ => bail!("gh gave nothing readable for {slug}: {}", out.trim()),
            }
        }
        Err(e) if is_not_found(&e) => Ok(None),
        Err(e) => Err(e.context(format!("asking GitHub about {slug}"))),
    }
}

fn is_not_found(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}");
    text.contains("Not Found") || text.contains("HTTP 404")
}

fn probe_github(gh: Gh, owner: &str, from: &str, to: &str) -> Result<Action> {
    match lookup(gh, &format!("{owner}/{from}"))? {
        Some((_, name)) if names::same(&name, to) => Ok(Action::AlreadyDone),
        Some((id, _)) => match lookup(gh, &format!("{owner}/{to}"))? {
            None => Ok(Action::Rename),
            Some((other, _)) if other == id => Ok(Action::AlreadyDone),
            Some(_) => bail!("{owner}/{to} already exists on GitHub: choose another name"),
        },
        None => match lookup(gh, &format!("{owner}/{to}"))? {
            Some(_) => Ok(Action::AlreadyDone),
            None => Ok(Action::Missing),
        },
    }
}

/// A bare repository beside a local origin: renamed on disk.
fn probe_local(origin: Option<&str>, to: &str) -> Result<Action> {
    let Some(origin) = origin else {
        return Ok(Action::Missing);
    };
    let target = sibling_url(origin, to);
    // The clone already points at the new name: an earlier run renamed it.
    if target == origin {
        return Ok(Action::AlreadyDone);
    }
    match (Path::new(origin).exists(), Path::new(&target).exists()) {
        // One repository under both names (a link left at the old one, as a
        // forge's redirect would be): renamed already.
        (true, true) if dunce::canonicalize(origin).ok() == dunce::canonicalize(&target).ok() => {
            Ok(Action::AlreadyDone)
        }
        (true, true) => bail!("{target} already exists: choose another name"),
        (true, false) => Ok(Action::Rename),
        (false, true) => Ok(Action::AlreadyDone),
        (false, false) => Ok(Action::Missing),
    }
}

/// Points `clone`'s origin at `to` when it still names `from`.
fn point_origin(clone: &Path, from: &str, to: &str, events: &mut Vec<Event>) -> Result<()> {
    let Some(url) = git::remote_url(clone) else {
        return Ok(());
    };
    let last = url
        .trim_end_matches('/')
        .rsplit(['/', ':', '\\'])
        .next()
        .unwrap_or("");
    let last = last.strip_suffix(".git").unwrap_or(last);
    if !names::same(last, from) {
        return Ok(());
    }
    let new_url = sibling_url(&url, to);
    git::checked(clone, &["remote", "set-url", "origin", &new_url])?;
    events.push(info(format!(
        "{}'s origin is now {new_url}",
        clone
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    )));
    Ok(())
}

/// Renames the folder holding the project from `old` to `new` when it's
/// named `old`, holds no other project and nothing is in the way. Returns
/// the new folder when it moved.
fn rename_holding_folder(dir: &Path, old: &str, new: &str) -> Result<Option<PathBuf>> {
    let Some(name) = dir.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return Ok(None);
    };
    if !names::same(&name, old) || project_group::name_of(dir).is_some() {
        return Ok(None);
    }
    let Some(parent) = dir.parent() else {
        return Ok(None);
    };
    let to = parent.join(new);
    if to.exists() || names::find_folder(parent, new).is_some() {
        return Ok(None);
    }
    fs::rename(dir, &to)
        .with_context(|| format!("renaming {} to {}", dir.display(), to.display()))?;
    Ok(Some(to))
}

/// Moves this machine's records of the paths in `moves` (each `from` →
/// `to`, the first match winning, a folder taking everything under it):
/// the registry, project trust (a value naming `old` becomes `new`), and
/// `config`'s hidden and folded lists and `ui.board`. Shared with `rite
/// project move` to come (ticket 412). Returns a line for each file changed.
pub fn relocate(
    machine: &Machine,
    moves: &[(PathBuf, PathBuf)],
    old: &str,
    new: &str,
) -> Result<Vec<String>> {
    let mut changed = Vec::new();

    // The registry, read as written: the moved folders are gone from where
    // its loader looks, and would be dropped.
    let repos = machine.repos();
    if let Ok(text) = crate::eol::read(&repos) {
        let mut any = false;
        let lines: Vec<String> = text
            .lines()
            .map(|line| {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    return line.to_string();
                }
                match map_path(Path::new(trimmed), moves) {
                    Some(to) => {
                        any = true;
                        to.display().to_string()
                    }
                    None => line.to_string(),
                }
            })
            .collect();
        if any {
            let mut out = lines.join("\n");
            out.push('\n');
            fs::write(&repos, out).with_context(|| format!("writing {}", repos.display()))?;
            changed.push(format!("{} follows the move", repos.display()));
        }
    }

    // Project trust: keyed by the board's folder.
    let trust_path = machine.trust();
    let mut trust = Config::load_from(&trust_path);
    let keys: Vec<String> = trust.keys().map(str::to_string).collect();
    let mut any = false;
    for key in keys {
        let Some(to) = map_path(Path::new(&key), moves) else {
            continue;
        };
        let value = trust.get(&key).unwrap_or_default().to_string();
        let value = if names::same(&value, old) {
            new.to_string()
        } else {
            value
        };
        trust.remove(&key);
        trust.set(&crate::project_trust::key_of(&to), &value);
        any = true;
    }
    if any {
        trust.save_to(&trust_path)?;
        changed.push(format!("{} follows the move", trust_path.display()));
    }

    // config: the hidden and folded lists, and riteui's last board.
    let config_path = machine.settings();
    let mut config = Config::load_from(&config_path);
    let mut any = false;
    for key in [HIDDEN, FOLDED] {
        let Some(value) = config.get(key).map(str::to_string) else {
            continue;
        };
        let mut moved = false;
        let paths: Vec<String> = value
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| match map_path(Path::new(p), moves) {
                Some(to) => {
                    moved = true;
                    to.display().to_string()
                }
                None => p.to_string(),
            })
            .collect();
        if moved {
            config.set(key, &paths.join(","));
            any = true;
        }
    }
    if let Some(to) = config
        .get(LAST_BOARD)
        .and_then(|p| map_path(Path::new(p), moves))
    {
        config.set(LAST_BOARD, &to.display().to_string());
        any = true;
    }
    if any {
        config.save_to(&config_path)?;
        changed.push(format!("{} follows the move", config_path.display()));
    }
    Ok(changed)
}

/// `path` with the first move that covers it applied, or `None`.
fn map_path(path: &Path, moves: &[(PathBuf, PathBuf)]) -> Option<PathBuf> {
    for (from, to) in moves {
        if from == to {
            continue;
        }
        if let Ok(rest) = path.strip_prefix(from) {
            return Some(if rest.as_os_str().is_empty() {
                to.clone()
            } else {
                to.join(rest)
            });
        }
    }
    None
}

#[cfg(test)]
mod tests;
