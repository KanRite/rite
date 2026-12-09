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

/// The projects in `dir` whose board declares `repo` in its `repos` setting
/// (ticket 410). The board is the team's record of which project a clone
/// belongs to, so `rite register` reads it instead of guessing from the
/// current project, and nothing about it is stored on this machine.
pub fn declared_by(dir: &Path, repo: &str) -> Vec<current_project::ProjectEntry> {
    current_project::projects(dir)
        .into_iter()
        .filter(|project| {
            board_settings::load(&Board::in_repo(&project.tickets))
                .repos()
                .iter()
                .any(|declared| crate::names::same(declared, repo))
        })
        .collect()
}

/// Repositories that two or more boards in `dir` declare, each with the
/// projects declaring it, by repository name. Only a project group can have
/// one: a folder with a single project has nothing to clash with.
pub fn declared_twice(dir: &Path) -> Vec<(String, Vec<String>)> {
    if name_of(dir).is_none() {
        return Vec::new();
    }
    let mut by_repo: Vec<(String, Vec<String>)> = Vec::new();
    for project in current_project::projects(dir) {
        for repo in board_settings::load(&Board::in_repo(&project.tickets)).repos() {
            match by_repo
                .iter_mut()
                .find(|(seen, _)| crate::names::same(seen, &repo))
            {
                Some((_, projects)) => projects.push(project.name.clone()),
                None => by_repo.push((repo, vec![project.name.clone()])),
            }
        }
    }
    by_repo.retain(|(_, projects)| projects.len() > 1);
    by_repo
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

    fn declare(repo: &Path, name: &str) {
        let board = Board::in_repo(repo);
        let mut settings = board_settings::load(&board);
        settings.declare_repo(name).unwrap();
        settings.save(&board).unwrap();
    }

    fn names(projects: Vec<current_project::ProjectEntry>) -> Vec<String> {
        projects.into_iter().map(|p| p.name).collect()
    }

    #[test]
    fn the_board_that_declares_a_repository_is_the_project_it_belongs_to() {
        let dir = tempfile::tempdir().unwrap();
        board_in(dir.path(), "acme-tickets");
        let beta = board_in(dir.path(), "beta-tickets");
        assert!(declared_by(dir.path(), "beta-app").is_empty());
        declare(&beta, "beta-app");
        assert_eq!(names(declared_by(dir.path(), "beta-app")), ["beta"]);
        assert_eq!(names(declared_by(dir.path(), "Beta-App")), ["beta"]);
        assert!(declared_by(dir.path(), "acme-app").is_empty());
    }

    #[test]
    fn a_repository_two_boards_declare_is_reported_with_both_projects() {
        let dir = tempfile::tempdir().unwrap();
        let acme = board_in(dir.path(), "acme-tickets");
        let beta = board_in(dir.path(), "beta-tickets");
        declare(&acme, "web");
        declare(&acme, "acme-app");
        assert!(declared_twice(dir.path()).is_empty());
        declare(&beta, "Web");
        assert_eq!(
            declared_twice(dir.path()),
            vec![(
                "web".to_string(),
                vec!["acme".to_string(), "beta".to_string()]
            )]
        );
        assert_eq!(names(declared_by(dir.path(), "web")), ["acme", "beta"]);
    }

    #[test]
    fn one_project_cannot_declare_a_repository_twice() {
        let dir = tempfile::tempdir().unwrap();
        let acme = board_in(dir.path(), "acme-tickets");
        declare(&acme, "web");
        assert!(declared_twice(dir.path()).is_empty());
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
