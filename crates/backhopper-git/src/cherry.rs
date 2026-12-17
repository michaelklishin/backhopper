//! Equivalent-commit detection for branches that merge their upstream periodically.
//!
//! `git cherry` compares `head` against `upstream` as a whole, so once `head` has merged
//! `upstream` a second time its answer changes. This reads each commit of `upstream..head`
//! against only the commits `upstream` gained since the point where that commit forked off.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use backhopper_core::model::names::CommitSha;

use crate::errors::{GitError, gix_err};
use crate::repo::GitRepo;
use crate::walk::{PatchId, cherry_pick_trailers, patch_id};

/// How an equivalent commit was found. Trailer origin is the stronger evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EquivalenceBy {
    Trailer,
    PatchId,
}

/// What `upstream` holds for one commit of `upstream..head`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Equivalent {
    None,
    One { sha: CommitSha, by: EquivalenceBy },
    Ambiguous(Vec<CommitSha>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CherryRow {
    pub sha: CommitSha,
    pub equivalent: Equivalent,
}

/// The commits reachable from `tip` and from none of `hidden`, in graph order.
pub fn reachable_excluding(
    repo: &GitRepo,
    tip: &CommitSha,
    hidden: &[CommitSha],
) -> Result<Vec<CommitSha>, GitError> {
    let oid = |sha: &CommitSha| gix::ObjectId::from_hex(sha.as_str().as_bytes()).map_err(gix_err);
    let hidden: Vec<gix::ObjectId> = hidden.iter().map(oid).collect::<Result<_, _>>()?;
    let walk = repo
        .gix()
        .rev_walk([oid(tip)?])
        .with_hidden(hidden)
        .all()
        .map_err(gix_err)?;
    let mut out = Vec::new();
    for info in walk {
        let info = info.map_err(gix_err)?;
        out.push(CommitSha::new(info.id.to_string()).map_err(gix_err)?);
    }
    Ok(out)
}

struct WindowCommit {
    sha: CommitSha,
    trailers: Vec<CommitSha>,
    paths: OnceCell<BTreeSet<PathBuf>>,
    patch: OnceCell<Option<PatchId>>,
}

/// Equivalents on `upstream` for every non-merge commit of `upstream..head`.
pub fn check_cherry(
    repo: &GitRepo,
    upstream: &CommitSha,
    head: &CommitSha,
) -> Result<Vec<CherryRow>, GitError> {
    let mut windows: BTreeMap<CommitSha, Vec<WindowCommit>> = BTreeMap::new();
    let mut rows = Vec::new();
    for sha in reachable_excluding(repo, head, std::slice::from_ref(upstream))? {
        let parents = repo.parents(&sha)?;
        if parents.len() > 1 {
            continue;
        }
        let base = repo.merge_base(upstream, &sha)?;
        let window = match base {
            Some(base) => {
                if !windows.contains_key(&base) {
                    let commits = window_commits(repo, upstream, &base)?;
                    windows.insert(base.clone(), commits);
                }
                windows.get(&base).expect("inserted above")
            }
            None => windows.entry(upstream.clone()).or_default(),
        };
        let equivalent = equivalent_of(repo, &sha, parents.first(), window)?;
        rows.push(CherryRow { sha, equivalent });
    }
    Ok(rows)
}

fn window_commits(
    repo: &GitRepo,
    upstream: &CommitSha,
    base: &CommitSha,
) -> Result<Vec<WindowCommit>, GitError> {
    let mut out = Vec::new();
    for sha in reachable_excluding(repo, upstream, std::slice::from_ref(base))? {
        if repo.parents(&sha)?.len() > 1 {
            continue;
        }
        let trailers = cherry_pick_trailers(&repo.commit_message(&sha)?);
        out.push(WindowCommit {
            sha,
            trailers,
            paths: OnceCell::new(),
            patch: OnceCell::new(),
        });
    }
    Ok(out)
}

fn equivalent_of(
    repo: &GitRepo,
    sha: &CommitSha,
    parent: Option<&CommitSha>,
    window: &[WindowCommit],
) -> Result<Equivalent, GitError> {
    let own_trailers = cherry_pick_trailers(&repo.commit_message(sha)?);
    let by_trailer: Vec<CommitSha> = window
        .iter()
        .filter(|w| own_trailers.contains(&w.sha) || w.trailers.contains(sha))
        .map(|w| w.sha.clone())
        .collect();
    if let Some(found) = settle(by_trailer, EquivalenceBy::Trailer) {
        return Ok(found);
    }
    let Some(parent) = parent else {
        return Ok(Equivalent::None);
    };
    let Some(own_patch) = patch_id(repo, parent, sha)? else {
        return Ok(Equivalent::None);
    };
    let own_paths = repo.changed_paths(parent, sha)?;
    let mut by_patch = Vec::new();
    for w in window.iter() {
        let Some(w_parent) = repo.parent_commit(&w.sha)? else {
            continue;
        };
        if w.paths.get().is_none() {
            let _ = w.paths.set(repo.changed_paths(&w_parent, &w.sha)?);
        }
        if w.paths.get().is_some_and(|p| p.is_disjoint(&own_paths)) {
            continue;
        }
        if w.patch.get().is_none() {
            let _ = w.patch.set(patch_id(repo, &w_parent, &w.sha)?);
        }
        if w.patch.get().and_then(Option::as_ref) == Some(&own_patch) {
            by_patch.push(w.sha.clone());
        }
    }
    Ok(settle(by_patch, EquivalenceBy::PatchId).unwrap_or(Equivalent::None))
}

fn settle(mut found: Vec<CommitSha>, by: EquivalenceBy) -> Option<Equivalent> {
    match found.len() {
        0 => None,
        1 => Some(Equivalent::One {
            sha: found.remove(0),
            by,
        }),
        _ => Some(Equivalent::Ambiguous(found)),
    }
}
