//! Project groups (ticket 410): a folder holding several projects, each with
//! its own board.
//!
//! The group's name is the folder's name. A board records it in its
//! `.settings` as `project-group`, written for every board in the folder when
//! a second project joins, so `rite` can tell a group from two boards that
//! happen to sit side by side. A folder with one project is not a group.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::board::Board;
use crate::{board_settings, current_project, git};

/// The group a folder is: its name, when it holds more than one project.
pub fn name_of(dir: &Path) -> Option<String> {
    (current_project::projects(dir).len() > 1)
        .then(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()))
        .flatten()
}

/// What `mark` did to one board.
#[derive(Debug, PartialEq, Eq)]
pub struct Marked {
    pub project: String,
    pub tickets: PathBuf,
}

/// Records `dir` as a project group in every board in it that does not say
/// so yet, committing (and pushing, when the board has a remote) each change.
/// Does nothing for a folder with fewer than two projects. Refuses, touching
/// nothing, when a board there already names another group. Returns the
/// boards it changed.
pub fn mark(dir: &Path) -> Result<Vec<Marked>> {
    let Some(group) = name_of(dir) else {
        return Ok(Vec::new());
    };
    let projects = current_project::projects(dir);
    for project in &projects {
        let settings = board_settings::load(&Board::in_repo(&project.tickets));
        if let Some(other) = settings.project_group()
            && !crate::names::same(other, &group)
        {
            bail!(
                "{} is already in the project group '{other}', not '{group}': a board never changes group",
                project.name
            );
        }
    }
    let mut changed = Vec::new();
    for project in projects {
        let board = Board::in_repo(&project.tickets);
        let mut settings = board_settings::load(&board);
        if !settings.set_project_group(&group)? {
            continue;
        }
        settings.save(&board)?;
        let paths: BTreeSet<PathBuf> = [PathBuf::from(".settings")].into();
        let message = format!("chore: part of the project group {group} (ticket 410)");
        match git::remote_url(&project.tickets) {
            Some(_) => git::commit_paths(&project.tickets, &message, &paths)?,
            None => git::commit_paths_locally(&project.tickets, &message, &paths)?,
        }
        changed.push(Marked {
            project: project.name,
            tickets: project.tickets,
        });
    }
    Ok(changed)
}

/// Boards in `dir` whose recorded group does not match the folder: a group
/// changed by hand, or a folder that became one without being marked.
pub fn out_of_step(dir: &Path) -> Vec<(String, Option<String>)> {
    let group = name_of(dir);
    current_project::projects(dir)
        .into_iter()
        .filter_map(|project| {
            let recorded = board_settings::load(&Board::in_repo(&project.tickets))
                .project_group()
                .map(str::to_string);
            let same = match (&group, &recorded) {
                (Some(g), Some(r)) => crate::names::same(g, r),
                (None, None) => true,
                _ => false,
            };
            (!same).then_some((project.name, recorded))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn board_in(dir: &Path, name: &str) -> PathBuf {
        let repo = dir.join(name);
        crate::git::fake_repo(&repo);
        fs::create_dir_all(repo.join("tasks/backlog")).unwrap();
        repo
    }

    fn record(repo: &Path, group: &str) {
        let board = Board::in_repo(repo);
        let mut settings = board_settings::load(&board);
        settings.set_project_group(group).unwrap();
        settings.save(&board).unwrap();
    }

    #[test]
    fn a_board_keeps_its_group_and_never_changes_it() {
        let mut settings = board_settings::BoardSettings::default();
        assert_eq!(settings.project_group(), None);
        assert!(settings.set_project_group("mrdoodles").unwrap());
        assert!(!settings.set_project_group("MrDoodles").unwrap());
        assert!(settings.set_project_group("other").is_err());
        assert_eq!(settings.project_group(), Some("mrdoodles"));
        assert!(settings.set_project_group("").is_err());
    }

    #[test]
    fn one_project_is_not_a_group_and_two_are() {
        let dir = tempfile::tempdir().unwrap();
        board_in(dir.path(), "acme-tickets");
        assert_eq!(name_of(dir.path()), None);
        board_in(dir.path(), "beta-tickets");
        let folder = dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(name_of(dir.path()), Some(folder));
    }

    #[test]
    fn a_folder_that_became_a_group_without_being_marked_is_out_of_step() {
        let dir = tempfile::tempdir().unwrap();
        let acme = board_in(dir.path(), "acme-tickets");
        assert!(out_of_step(dir.path()).is_empty());
        board_in(dir.path(), "beta-tickets");
        let names: Vec<String> = out_of_step(dir.path())
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(names, ["acme", "beta"]);
        let folder = dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        record(&acme, &folder);
        record(&dir.path().join("beta-tickets"), &folder);
        assert!(out_of_step(dir.path()).is_empty());
        record(&dir.path().join("beta-tickets"), &folder);
    }

    #[test]
    fn a_board_in_a_folder_that_is_no_longer_a_group_is_out_of_step() {
        let dir = tempfile::tempdir().unwrap();
        let acme = board_in(dir.path(), "acme-tickets");
        record(&acme, "somewhere");
        assert_eq!(
            out_of_step(dir.path()),
            vec![("acme".to_string(), Some("somewhere".to_string()))]
        );
    }
}
