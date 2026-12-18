// Copyright (C) 2026 Michael S. Klishin and Contributors
// SPDX-License-Identifier: Apache-2.0 OR MIT
// See LICENSE-APACHE and LICENSE-MIT for details.

use std::path::PathBuf;

use clap::{Args, Subcommand};

use backhopper_core::model::names::{CommitShaPrefix, ProjectName, SeriesName, TagName};
use backhopper_core::model::pin::PinSelector;

use crate::cli::RepoDirPathArg;
use crate::errors::CliError;

#[derive(Debug, Args, Clone, Copy, Default)]
pub struct CheckFlags {
    #[arg(
        long,
        help = "Print untracked module calls in the text-mode footer (informational, not a verdict input)"
    )]
    pub show_untracked_calls: bool,
    #[arg(
        long,
        help = "Include OTP stdlib calls in the untracked-calls footer (implies --show-untracked-calls)"
    )]
    pub show_otp_calls: bool,
    #[arg(
        long,
        help = "Resolve each untracked module's `.erl` against the target checkout; absent files flip the verdict to Incompatible"
    )]
    pub resolve_untracked_modules: bool,
    #[arg(
        long,
        help = "Print each tracked call site that contributed to the per-pin `tracked symbols referenced` count"
    )]
    pub explain: bool,
    #[arg(
        long,
        help = "Group untracked calls by inferred project and emit a ready-to-paste `[[project]]` TOML stub for each candidate"
    )]
    pub suggest_projects: bool,
    #[arg(
        long,
        requires = "suggest_projects",
        help = "Append the suggested `[[project]]` stubs to the loaded backhopper.toml (each stub leaves git_url as a TODO marker)"
    )]
    pub write_suggestions: bool,
    #[arg(
        long,
        help = "Generate any missing pin snapshots before evaluating, instead of failing with `snapshots missing` (the default)"
    )]
    pub auto_generate: bool,
    /// Write one JSON line {summary, pins, scope, exit} to stdout, suppress
    /// the standard JSON envelope, then exit. For agent pipelines that only
    /// need the verdict and the exit code.
    #[arg(long)]
    pub terse: bool,
    /// For each `MissingPrereq` against a self-pin, run `git log -S <name>` to
    /// suggest a candidate prerequisite commit. Off by default: slow on large
    /// histories.
    #[arg(long)]
    pub suggest_prereqs: bool,
    /// Skip the verdict cache for this invocation, for both reads
    /// and writes.
    #[arg(long)]
    pub no_cache: bool,
}

/// Default already-present walk cap, shared with `check cascade`'s
/// synthesized per-leg target args.
pub const DEFAULT_TARGET_WALK_LIMIT: usize = 5000;
/// Default target ref, shared the same way.
pub const DEFAULT_TARGET_REF: &str = "HEAD";

/// Cross-branch target-repo flags. When `target_repo_dir_path` is set,
/// the verdict pipeline classifies every touched path against the
/// target tree and emits `PathRename` or `PathsMissingOnTarget` rows.
#[derive(Debug, Args, Clone, Default)]
pub struct TargetRepoArgs {
    /// Working clone of the branch the commit is being backported to.
    /// Triggers the cross-branch analyser. Absent: legacy behaviour.
    #[arg(long)]
    pub target_repo_dir_path: Option<PathBuf>,
    /// Ref to resolve inside the target repo. Defaults to `HEAD`.
    #[arg(long, default_value = DEFAULT_TARGET_REF, requires = "target_repo_dir_path")]
    pub target_ref: String,
    /// External `[[path_translation]]` TOML file unioned with the
    /// stanzas in `backhopper.toml`. The flag accepts a path; missing
    /// file is a hard error.
    #[arg(long)]
    pub path_translations_file_path: Option<PathBuf>,
    /// Cap the target-branch first-parent walk used by already-present
    /// detection. A backstop, not a tuning knob: real divergence
    /// windows are a few hundred commits.
    #[arg(long, default_value_t = DEFAULT_TARGET_WALK_LIMIT, requires = "target_repo_dir_path")]
    pub target_walk_limit: usize,
    /// Skip already-present detection against the target branch.
    #[arg(long, requires = "target_repo_dir_path")]
    pub skip_already_present: bool,
}

/// Optional source-side pin descriptor. When set, the analyzer diffs
/// specs and record field lists per touched MFA or record between the
/// source pin and the target pin, surfacing `SignatureChanged` and
/// `RecordFieldsChanged` reasons that snapshot-export-presence checks
/// alone would miss.
#[derive(Debug, Args, Clone, Default)]
pub struct SourcePinArgs {
    /// Source-side tag for the single-pin case (paired with the target's
    /// `--project` and `--tag`). Same project.
    #[arg(long)]
    pub source_tag: Option<TagName>,
    /// Source-side series for the series case (paired with the target's
    /// `--series`). Project names are matched between target and source.
    #[arg(long)]
    pub source_series: Option<SeriesName>,
}

/// The target pin selector shared by every non-batch check verb: either
/// a single `--project` + `--tag` or a `--series`. The arg ids `project`
/// and `series` are what the `conflicts_with` and `requires` relations
/// reference, so the field names must not change.
#[derive(Debug, Args, Clone, Default)]
pub struct PinSelectorArgs {
    #[arg(long, conflicts_with = "series")]
    pub project: Option<ProjectName>,
    #[arg(long, requires = "project")]
    pub tag: Option<TagName>,
    #[arg(long)]
    pub series: Option<SeriesName>,
}

impl TryFrom<PinSelectorArgs> for PinSelector {
    type Error = CliError;

    fn try_from(args: PinSelectorArgs) -> Result<Self, Self::Error> {
        match (args.project, args.tag, args.series) {
            (Some(project), Some(tag), None) => Ok(Self::Pin { project, tag }),
            (None, None, Some(series)) => Ok(Self::Series(series)),
            _ => Err(CliError::InvalidInput(
                "specify either --project + --tag, or --series".into(),
            )),
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum CheckCmd {
    /// Check a unified-diff patch. The patch comes from a file or stdin.
    Patch {
        #[command(flatten)]
        selector: PinSelectorArgs,
        #[arg(
            long,
            default_value = ".",
            env = "BACKHOPPER_REPO_DIR_PATH",
            help = "Target checkout for resolving untracked modules. Used when `--resolve-untracked-modules` is set"
        )]
        repo_dir_path: PathBuf,
        #[command(flatten)]
        source: SourcePinArgs,
        #[command(flatten)]
        target: TargetRepoArgs,
        #[command(flatten)]
        diagnostics: CheckFlags,
        #[arg(value_name = "PATCH_FILE_PATH")]
        patch_file_path: Option<PathBuf>,
    },
    /// Check a single commit (the diff against its parent).
    Commit {
        #[command(flatten)]
        selector: PinSelectorArgs,
        #[command(flatten)]
        repo: RepoDirPathArg,
        #[command(flatten)]
        source: SourcePinArgs,
        #[command(flatten)]
        target: TargetRepoArgs,
        #[command(flatten)]
        diagnostics: CheckFlags,
        #[arg(
            value_name = "COMMIT_SHA",
            long_help = crate::cli::COMMIT_SHA_HELP
        )]
        commit: CommitShaPrefix,
    },
    /// Check a commit range or the diff of a merge commit.
    Range {
        #[command(flatten)]
        selector: PinSelectorArgs,
        #[command(flatten)]
        repo: RepoDirPathArg,
        #[arg(long, conflicts_with = "merge_commit")]
        range: Option<String>,
        #[arg(
            long,
            long_help = crate::cli::MERGE_COMMIT_SHA_HELP
        )]
        merge_commit: Option<CommitShaPrefix>,
        #[command(flatten)]
        source: SourcePinArgs,
        #[command(flatten)]
        target: TargetRepoArgs,
        #[command(flatten)]
        diagnostics: CheckFlags,
    },
    /// Check the diff of a merge commit, equivalent to `SHA^2..SHA^1`.
    /// Use this when a single-arg `check commit <MERGE-SHA>` would silently
    /// first-parent and hide the real diff.
    Merge {
        #[command(flatten)]
        selector: PinSelectorArgs,
        #[command(flatten)]
        repo: RepoDirPathArg,
        #[command(flatten)]
        source: SourcePinArgs,
        #[command(flatten)]
        target: TargetRepoArgs,
        #[command(flatten)]
        diagnostics: CheckFlags,
        #[arg(
            value_name = "MERGE_SHA",
            long_help = crate::cli::MERGE_COMMIT_SHA_HELP
        )]
        merge_sha: CommitShaPrefix,
    },
    /// For every non-merge commit of `upstream..head`, find its equivalent
    /// among the commits `upstream` gained since the commit forked off,
    /// by `-x` trailer origin and then by patch id.
    Cherry {
        #[command(flatten)]
        repo: RepoDirPathArg,
        #[arg(long, help = "The branch the commits may already be on")]
        upstream: String,
        #[arg(long, help = "The branch whose commits are looked up")]
        head: String,
    },
    /// Say whether the change of a commit is present in each given tree.
    Present {
        #[command(flatten)]
        repo: RepoDirPathArg,
        #[arg(
            long,
            value_name = "COMMIT_SHA",
            long_help = crate::cli::COMMIT_SHA_HELP
        )]
        commit: CommitShaPrefix,
        /// A revision whose tree is searched. Repeat the flag for several trees.
        #[arg(long, required = true)]
        tree: Vec<String>,
    },
    /// Check a GitHub PR. The diff comes from `gh pr diff`.
    Pr {
        #[command(flatten)]
        selector: PinSelectorArgs,
        #[command(flatten)]
        repo: RepoDirPathArg,
        #[command(flatten)]
        source: SourcePinArgs,
        #[command(flatten)]
        target: TargetRepoArgs,
        #[command(flatten)]
        diagnostics: CheckFlags,
        /// PR URL like `https://github.com/owner/repo/pull/123`.
        #[arg(value_name = "PR_URL")]
        pr_url: String,
    },
    /// Evaluate many commits against one or more series. One row per
    /// (commit, series) pair. Blank lines and `#` comments in the
    /// commits file are skipped. Merge SHAs evaluate as the
    /// first-parent diff, like `check merge`, with `pr_commits` and
    /// `parent_count` on the row.
    Batch {
        /// Series to evaluate against. Repeat the flag or use a
        /// comma-separated list.
        #[arg(long, required = true, value_delimiter = ',')]
        series: Vec<SeriesName>,
        #[command(flatten)]
        repo: RepoDirPathArg,
        /// File of one commit SHA prefix per line (7 to 40 hex characters;
        /// trailing `# annotation` ignored); `-` reads stdin.
        #[arg(long, required = true)]
        commits_file_path: PathBuf,
        #[command(flatten)]
        source: SourcePinArgs,
        #[command(flatten)]
        target: TargetRepoArgs,
        #[command(flatten)]
        diagnostics: CheckFlags,
    },
    /// Check one commit set against every leg of a cascade: one series
    /// per leg, in the given order, each with the target checkout its
    /// series stanza names.
    Cascade {
        /// Legs in cascade order. Repeat the flag or use a
        /// comma-separated list; every named series must carry
        /// `target_repo_dir_path` in the config.
        #[arg(long, required = true, value_delimiter = ',')]
        series: Vec<SeriesName>,
        #[command(flatten)]
        repo: RepoDirPathArg,
        /// File of one commit SHA prefix per line (7 to 40 hex characters;
        /// trailing `# annotation` ignored); `-` reads stdin.
        #[arg(long, required = true)]
        commits_file_path: PathBuf,
        #[command(flatten)]
        source: SourcePinArgs,
        #[command(flatten)]
        diagnostics: CheckFlags,
    },
}
