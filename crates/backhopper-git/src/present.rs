//! Whether the change of a commit is present in a tree, hunk by hunk.
//!
//! A hunk is present when its postimage (the context and added lines, in order) appears
//! as one run of lines in the file. A hunk that only removes lines is present when the
//! context around the removal is adjacent with none of the removed lines between.

use std::path::{Path, PathBuf};

use backhopper_core::compat::patch::{Hunk, HunkLine, Patch};
use backhopper_core::model::change_check::UnassessedChange;
use backhopper_core::model::names::CommitSha;

use crate::errors::GitError;
use crate::repo::GitRepo;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Presence {
    Present,
    Absent,
    Partial { paths: Vec<PathBuf> },
    Unassessed { reason: UnassessedChange },
}

/// The presence of one commit's change in the tree of `tree`.
pub fn change_present_in_tree(
    repo: &GitRepo,
    commit: &CommitSha,
    tree: &CommitSha,
) -> Result<Presence, GitError> {
    let parent = repo.parent_commit(commit)?;
    let diff = match &parent {
        Some(parent) => repo.diff_commits_unified(parent, commit, |_| true)?,
        None => {
            return Ok(Presence::Unassessed {
                reason: UnassessedChange::NoParent,
            });
        }
    };
    let patch = Patch::parse(diff.as_bytes()).map_err(|e| GitError::Gix(e.to_string()))?;
    if patch.files().is_empty() {
        return Ok(Presence::Unassessed {
            reason: UnassessedChange::NoFileChanged,
        });
    }
    let mut present = 0usize;
    let mut absent = Vec::new();
    for file in patch.files() {
        if file.binary {
            return Ok(Presence::Unassessed {
                reason: UnassessedChange::BinaryFile,
            });
        }
        let Some(path) = file.primary_path() else {
            continue;
        };
        let state = match (&file.old_path, &file.new_path) {
            (Some(_), None) => removed_file_present(repo, tree, path)?,
            _ => hunks_present(repo, tree, path, &file.hunks)?,
        };
        if state {
            present += 1;
        } else {
            absent.push(path.to_path_buf());
        }
    }
    Ok(match (present, absent.is_empty()) {
        (_, true) => Presence::Present,
        (0, false) => Presence::Absent,
        _ => Presence::Partial { paths: absent },
    })
}

fn removed_file_present(repo: &GitRepo, tree: &CommitSha, path: &Path) -> Result<bool, GitError> {
    Ok(repo.read_blob_at(tree, path)?.is_none())
}

fn hunks_present(
    repo: &GitRepo,
    tree: &CommitSha,
    path: &Path,
    hunks: &[Hunk],
) -> Result<bool, GitError> {
    let Some(bytes) = repo.read_blob_at(tree, path)? else {
        return Ok(false);
    };
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    Ok(hunks.iter().all(|h| hunk_present(&lines, h)))
}

fn hunk_present(file: &[&str], hunk: &Hunk) -> bool {
    let post: Vec<&str> = hunk
        .lines
        .iter()
        .filter(|l| !matches!(l, HunkLine::Removed(_)))
        .map(HunkLine::text)
        .collect();
    let removed: Vec<&str> = hunk
        .lines
        .iter()
        .filter_map(|l| match l {
            HunkLine::Removed(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    if post.is_empty() {
        return removed.is_empty() || !contains_run(file, &removed);
    }
    contains_run(file, &post)
}

fn contains_run(file: &[&str], run: &[&str]) -> bool {
    !run.is_empty() && file.windows(run.len()).any(|w| w == run)
}
