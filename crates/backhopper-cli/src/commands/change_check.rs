// Copyright (C) 2026 Michael S. Klishin and Contributors
// SPDX-License-Identifier: Apache-2.0 OR MIT
// See LICENSE-APACHE and LICENSE-MIT for details.

//! `check cherry` and `check present`: git-only questions about commits that
//! need neither a config nor a snapshot store.

use std::path::Path;

use backhopper_core::model::change_check::{
    CherryPayload, CherryRowPayload, EquivalenceKind, EquivalentPayload, PresencePayload,
    PresentPayload, TreePresencePayload,
};
use backhopper_core::model::names::CommitShaPrefix;
use backhopper_git::{
    CherryRow, EquivalenceBy, Equivalent, GitRepo, Presence, change_present_in_tree, check_cherry,
};

use crate::cli::GlobalArgs;
use crate::commands::sha_prefix::expand_prefix_enriched;
use crate::errors::CliResult;
use crate::outcome::CommandOutcome;
use crate::output::{OutputContext, render};

fn equivalent_payload(equivalent: Equivalent) -> EquivalentPayload {
    match equivalent {
        Equivalent::None => EquivalentPayload::None,
        Equivalent::One { sha, by } => EquivalentPayload::One {
            sha,
            by: match by {
                EquivalenceBy::Trailer => EquivalenceKind::Trailer,
                EquivalenceBy::PatchId => EquivalenceKind::PatchId,
            },
        },
        Equivalent::Ambiguous(shas) => EquivalentPayload::Ambiguous { shas },
    }
}

fn presence_payload(presence: Presence) -> PresencePayload {
    match presence {
        Presence::Present => PresencePayload::Present,
        Presence::Absent => PresencePayload::Absent,
        Presence::Partial { paths } => PresencePayload::Partial {
            paths: paths
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
        },
        Presence::Unassessed { reason } => PresencePayload::Unassessed { reason },
    }
}

pub fn cherry(
    args: &GlobalArgs,
    repo_dir_path: &Path,
    upstream: &str,
    head: &str,
) -> CliResult<CommandOutcome> {
    let repo = GitRepo::open(repo_dir_path.to_path_buf())?;
    let upstream = repo.resolve_rev(upstream)?;
    let head = repo.resolve_rev(head)?;
    let rows = check_cherry(&repo, &upstream, &head)?
        .into_iter()
        .map(|CherryRow { sha, equivalent }| CherryRowPayload {
            sha,
            equivalent: equivalent_payload(equivalent),
        })
        .collect();
    let payload = CherryPayload {
        upstream,
        head,
        rows,
    };
    let ctx = OutputContext::new(args.formatter, "check cherry");
    render(&ctx, &payload, |w| {
        for row in &payload.rows {
            match &row.equivalent {
                EquivalentPayload::None => writeln!(w, "{} none", row.sha)?,
                EquivalentPayload::One { sha, by } => {
                    writeln!(w, "{} {sha} by {by}", row.sha)?;
                }
                EquivalentPayload::Ambiguous { shas } => {
                    let shas: Vec<String> = shas.iter().map(ToString::to_string).collect();
                    writeln!(w, "{} ambiguous {}", row.sha, shas.join(" "))?;
                }
            }
        }
        Ok(())
    })?;
    Ok(CommandOutcome::Success)
}

pub fn present(
    args: &GlobalArgs,
    repo_dir_path: &Path,
    commit: &CommitShaPrefix,
    trees: &[String],
) -> CliResult<CommandOutcome> {
    let repo = GitRepo::open(repo_dir_path.to_path_buf())?;
    let commit = expand_prefix_enriched(&repo, commit, repo_dir_path)?;
    let mut entries = Vec::with_capacity(trees.len());
    for tree in trees {
        let resolved = repo.resolve_rev(tree)?;
        let presence = change_present_in_tree(&repo, &commit, &resolved)?;
        entries.push(TreePresencePayload {
            tree: tree.clone(),
            resolved,
            presence: presence_payload(presence),
        });
    }
    let payload = PresentPayload {
        commit,
        trees: entries,
    };
    let ctx = OutputContext::new(args.formatter, "check present");
    render(&ctx, &payload, |w| {
        for entry in &payload.trees {
            match &entry.presence {
                PresencePayload::Present => writeln!(w, "{} present", entry.tree)?,
                PresencePayload::Absent => writeln!(w, "{} absent", entry.tree)?,
                PresencePayload::Partial { paths } => {
                    writeln!(w, "{} partial {}", entry.tree, paths.join(" "))?;
                }
                PresencePayload::Unassessed { reason } => {
                    writeln!(w, "{} unassessed: {reason}", entry.tree)?;
                }
            }
        }
        Ok(())
    })?;
    Ok(CommandOutcome::Success)
}
