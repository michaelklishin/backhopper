// Copyright (C) 2026 Michael S. Klishin and Contributors
// SPDX-License-Identifier: Apache-2.0 OR MIT
// See LICENSE-APACHE and LICENSE-MIT for details.

use crate::outcome::CommandOutcome;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::mem;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::str;
use std::sync::Arc;

use bel7_cli::{
    InteractiveReporter, NonInteractiveReporter, ProgressReporter, QuietReporter, TableStyle,
};
use serde::Serialize;

use backhopper_core::app_src::{
    AppSrcSpec, SKIP_DIRS, application_of_path, parse as app_src_parse,
};
use backhopper_core::compat::cuttlefish_features::{
    IntroducedMapping, check_schema_feature_unsupported,
};
use backhopper_core::compat::is_otp_module;
use backhopper_core::compat::patch::{
    EvaluationContext, EvaluationFiles, Hunk, HunkLine, Patch, PatchedFile, SourceKind,
};
use backhopper_core::compat::routing::{
    PathRouting, RoutedPinVerdict, classify_paths_for_pin, project_owns_path, route_pin_verdict,
};
use backhopper_core::compat::scope::PinScope;
use backhopper_core::compat::source_macros::{FileMap, build_macro_table};
use backhopper_core::config::{Config, Project};
use backhopper_core::erlang_macros::MacroTable;
use backhopper_core::erlang_mk::{DepPin, parse_components_mk};
use backhopper_core::model::apply::ApplyForecast;
use backhopper_core::model::batch::{BatchPayload, BatchQuery, BatchResult, PinPayload};
use backhopper_core::model::check_payload::{CheckPayload, QueriedAgainst};
use backhopper_core::model::clearance::{
    ApplyRollup, BumpSummary, RoundClearance, TargetFindingsRollup,
};
use backhopper_core::model::evaluation::{AggregateVerdict, SeriesEvaluationView};
use backhopper_core::model::findings::TargetFindings;
use backhopper_core::model::fingerprint::FINGERPRINT_VERSION;
use backhopper_core::model::names::{
    ApplicationName, CommitSha, CommitShaPrefix, DependencyName, ModuleName, ProjectName,
    RelativePath, SeriesName,
};
use backhopper_core::model::pin::{self, Pin, PinSelector, PinSpec};
use backhopper_core::model::pr_commit::PrCommit;
use backhopper_core::model::resolver_coverage::ResolverCoverage;
use backhopper_core::model::snapshot::{Snapshot, state};
use backhopper_core::model::summary::SummaryRow;
use backhopper_core::model::symbol::{RefOrigin, SymbolKind, SymbolRef};
use backhopper_core::model::verdict::{
    AlreadyPresentSkipped, BumpStatus, DepPinDivergence, DetectorName, Diagnostics,
    DormantDetector, IndirectCallTally, MacroValueTally, MissingInput, PinBump, PinVerdict, Reason,
    SeriesEvaluation, SeriesVerdict, ShapeCheckTally, TargetAxis, TargetAxisSlot, TargetMatch,
    TargetMatchKind, TouchedKinds, Verdict, non_self_tracked,
};
use backhopper_core::store::{ReadOnly, SnapshotStore};

use backhopper_cuttlefish::{FragmentKind, extract_references, parse_schema};
use backhopper_git::{
    CandidateIdentity, GitError, GitRepo, MergePolicy, PrCommitPolicy, ResolvedPatchInput,
    TargetWalkIndex, analyzable_diff_path, cherry_pick_trailers, load_files_at,
    normalized_patch_hash, source_content_path, trailer_origin_on_target,
};

use crate::cli::check::{DEFAULT_TARGET_REF, DEFAULT_TARGET_WALK_LIMIT, TargetRepoArgs};
use crate::cli::{CheckCmd, CheckFlags, Formatter, GlobalArgs, SourcePinArgs};
use crate::commands::auto_generate::{
    coverage_report, ensure_pin_snapshots_present, warn_on_stale_extractors,
};
use crate::commands::availability::AvailabilityProbe;
use crate::commands::batch_plan::BatchPlan;
use crate::commands::change_check;
use crate::commands::context::{
    load_config, open_project_repo, open_store_read, read_text_or_stdin,
};
use crate::commands::macro_env::macro_environment_hash;
use crate::commands::pin_bump::{BumpSnapshotGenerator, PinBumpAssessor};
use crate::commands::rabbitmq_components::{COMPONENTS_MK_PATH, detect_pin_bumps};
use crate::commands::self_snapshot::{ensure_self_snapshot_present, resolve_self_pin};
use crate::commands::sha_prefix::expand_prefix_enriched;
use crate::commands::snapshot_cache::SnapshotCache;
use crate::commands::suggest::{
    ProjectSuggestion, append_suggestions_to_config, build_suggestions, render_suggestion,
};
use crate::commands::summary::{
    SummaryFormatter, batch_result_to_summary_row, emit_rows, self_project_names, to_summary_row,
};
use crate::commands::target_repo;
use crate::commands::verdict_cache::{CacheLookupOutcome, CacheSession, MacroEnv, SessionLookup};
use crate::errors::{CliError, CliResult};
use crate::output::{OutputContext, plural, render_with_alts, render_with_exit};
use crate::tables::{reason_detail, reason_md_label, render_evaluation_table};

/// Commit identity carried into `run_check_patch` for summary rows,
/// the `pr_commits` payload, and the verdict-cache key. Absent for
/// patch, range, and PR inputs, which have no single commit identity.
#[derive(Debug)]
struct PatchProvenance {
    sha: CommitSha,
    /// The commit the diff was computed against; the macro
    /// environment is read here on a cache miss.
    diff_base: CommitSha,
    parent_count: NonZeroU32,
    pr_commits: Option<Vec<PrCommit>>,
}

/// Patch bytes plus provenance for the per-commit check arms. The
/// macro file map is deliberately not here: it is loaded only when a
/// cache miss makes the evaluation pay for it.
#[derive(Debug)]
struct ResolvedForCheck {
    bytes: Vec<u8>,
    provenance: PatchProvenance,
}

fn resolve_commit_input(
    repo_dir_path: &Path,
    prefix: &CommitShaPrefix,
    merges: MergePolicy,
    pr: PrCommitPolicy,
) -> CliResult<ResolvedForCheck> {
    let repo = GitRepo::open(repo_dir_path.to_path_buf())?;
    let sha = expand_prefix_enriched(&repo, prefix, repo_dir_path)?;
    let input = ResolvedPatchInput::for_commit(&repo, &sha, merges, pr)?;
    let parent_count = input.source.parent_count();
    let ResolvedPatchInput {
        sha,
        diff_base,
        bytes,
        pr_commits,
        ..
    } = input;
    Ok(ResolvedForCheck {
        bytes,
        provenance: PatchProvenance {
            sha,
            diff_base,
            parent_count,
            pr_commits,
        },
    })
}

/// Where `run_check_patch` gets its macro file map: an eagerly built
/// map (patch, pr, and range inputs) or the diff base it can be read
/// from when an evaluation actually runs.
#[derive(Debug)]
enum SourceFilesInput<'a> {
    Eager(FileMap),
    AtDiffBase {
        repo_dir: &'a Path,
        diff_base: CommitSha,
    },
}

impl SourceFilesInput<'_> {
    /// Materialize the map. An empty patch touches nothing, so it
    /// skips the tree read, matching
    /// `ResolvedPatchInput::load_source_files`.
    fn load(self, bytes: &[u8]) -> CliResult<FileMap> {
        match self {
            Self::Eager(map) => Ok(map),
            Self::AtDiffBase { .. } if bytes.is_empty() => Ok(FileMap::new()),
            Self::AtDiffBase {
                repo_dir,
                diff_base,
            } => {
                let repo = GitRepo::open(repo_dir.to_path_buf())?;
                Ok(load_files_at(&repo, &diff_base)?)
            }
        }
    }
}

pub fn handle(args: &GlobalArgs, cmd: CheckCmd) -> CliResult<CommandOutcome> {
    let cmd = match cmd {
        CheckCmd::Cherry {
            repo,
            upstream,
            head,
        } => return change_check::cherry(args, &repo.repo_dir_path, &upstream, &head),
        CheckCmd::Present { repo, commit, tree } => {
            return change_check::present(args, &repo.repo_dir_path, &commit, &tree);
        }
        other => other,
    };
    let cfg = load_config(args)?;
    match cmd {
        CheckCmd::Patch {
            selector,
            repo_dir_path,
            source,
            target,
            diagnostics,
            patch_file_path,
        } => {
            let selector = PinSelector::try_from(selector)?;
            let bytes = read_patch_input(patch_file_path)?;
            run_check_patch(
                args,
                &cfg,
                &bytes,
                &selector,
                &repo_dir_path,
                SourceFilesInput::Eager(FileMap::new()),
                &source,
                &target,
                diagnostics,
                None,
            )
        }
        CheckCmd::Commit {
            selector,
            repo,
            source,
            target,
            diagnostics,
            commit,
        } => {
            let selector = PinSelector::try_from(selector)?;
            let repo_dir_path = repo.repo_dir_path;
            let resolved = resolve_commit_input(
                &repo_dir_path,
                &commit,
                MergePolicy::Refuse,
                PrCommitPolicy::Skip,
            )?;
            run_check_patch(
                args,
                &cfg,
                &resolved.bytes,
                &selector,
                &repo_dir_path,
                SourceFilesInput::AtDiffBase {
                    repo_dir: &repo_dir_path,
                    diff_base: resolved.provenance.diff_base.clone(),
                },
                &source,
                &target,
                diagnostics,
                Some(resolved.provenance),
            )
        }
        CheckCmd::Range {
            selector,
            repo,
            range,
            merge_commit,
            source,
            target,
            diagnostics,
        } => {
            let selector = PinSelector::try_from(selector)?;
            let repo_dir_path = repo.repo_dir_path;
            if let Some(prefix) = merge_commit {
                let resolved = resolve_commit_input(
                    &repo_dir_path,
                    &prefix,
                    MergePolicy::RequireMerge,
                    PrCommitPolicy::Collect,
                )?;
                run_check_patch(
                    args,
                    &cfg,
                    &resolved.bytes,
                    &selector,
                    &repo_dir_path,
                    SourceFilesInput::AtDiffBase {
                        repo_dir: &repo_dir_path,
                        diff_base: resolved.provenance.diff_base.clone(),
                    },
                    &source,
                    &target,
                    diagnostics,
                    Some(resolved.provenance),
                )
            } else {
                let bytes = range_patch_bytes(&repo_dir_path, range.as_deref())?;
                let source_files = range_source_files(&repo_dir_path, range.as_deref())?;
                run_check_patch(
                    args,
                    &cfg,
                    &bytes,
                    &selector,
                    &repo_dir_path,
                    SourceFilesInput::Eager(source_files),
                    &source,
                    &target,
                    diagnostics,
                    None,
                )
            }
        }
        CheckCmd::Merge {
            selector,
            repo,
            source,
            target,
            diagnostics,
            merge_sha,
        } => {
            let selector = PinSelector::try_from(selector)?;
            let repo_dir_path = repo.repo_dir_path;
            let resolved = resolve_commit_input(
                &repo_dir_path,
                &merge_sha,
                MergePolicy::RequireMerge,
                PrCommitPolicy::Collect,
            )?;
            run_check_patch(
                args,
                &cfg,
                &resolved.bytes,
                &selector,
                &repo_dir_path,
                SourceFilesInput::AtDiffBase {
                    repo_dir: &repo_dir_path,
                    diff_base: resolved.provenance.diff_base.clone(),
                },
                &source,
                &target,
                diagnostics,
                Some(resolved.provenance),
            )
        }
        CheckCmd::Pr {
            selector,
            repo,
            source,
            target,
            diagnostics,
            pr_url,
        } => {
            let selector = PinSelector::try_from(selector)?;
            let repo_dir_path = repo.repo_dir_path;
            let bytes = pr_patch_bytes(&pr_url)?;
            run_check_patch(
                args,
                &cfg,
                &bytes,
                &selector,
                &repo_dir_path,
                SourceFilesInput::Eager(FileMap::new()),
                &source,
                &target,
                diagnostics,
                None,
            )
        }
        CheckCmd::Batch {
            series,
            repo,
            commits_file_path,
            source,
            target,
            diagnostics,
        } => run_batch(
            args,
            &cfg,
            &series,
            &repo.repo_dir_path,
            &commits_file_path,
            &source,
            &target,
            diagnostics,
        ),
        CheckCmd::Cherry { .. } | CheckCmd::Present { .. } => {
            unreachable!("answered before the config is read")
        }
        CheckCmd::Cascade {
            series,
            repo,
            commits_file_path,
            source,
            diagnostics,
        } => run_cascade(
            args,
            &cfg,
            &series,
            &repo.repo_dir_path,
            &commits_file_path,
            &source,
            diagnostics,
        ),
    }
}

/// A single-series run without `--target-repo-dir-path` picks the
/// target up from the series config; explicit flags win, and the
/// config's `target_ref` is applied only when the config's dir was
/// used. Multi-series `check batch` deliberately does not default.
fn effective_target_args(
    cfg: &Config,
    selector: &PinSelector,
    target: &TargetRepoArgs,
) -> TargetRepoArgs {
    if target.target_repo_dir_path.is_some() {
        return target.clone();
    }
    let Some(series_name) = selector.series_name() else {
        return target.clone();
    };
    let Ok(series) = cfg.series_by_name(series_name) else {
        return target.clone();
    };
    let Some(dir) = &series.target_repo_dir_path else {
        return target.clone();
    };
    let mut out = target.clone();
    out.target_repo_dir_path = Some(dir.clone());
    out.target_ref = series
        .target_ref
        .clone()
        .unwrap_or_else(|| DEFAULT_TARGET_REF.to_owned());
    out
}

/// Commit subjects looked up once per distinct SHA, over a repo opened
/// once. A missing repo or a lookup failure yields an empty subject.
struct SubjectCache {
    repo: Option<GitRepo>,
    cache: RefCell<BTreeMap<CommitSha, String>>,
}

impl SubjectCache {
    fn open(repo: Option<&Path>) -> Self {
        Self {
            repo: repo.and_then(|p| GitRepo::open(p.to_path_buf()).ok()),
            cache: RefCell::new(BTreeMap::new()),
        }
    }

    fn subject(&self, sha: &CommitSha) -> String {
        if let Some(s) = self.cache.borrow().get(sha) {
            return s.clone();
        }
        let s = self
            .repo
            .as_ref()
            .and_then(|r| r.commit_subject(sha).ok())
            .unwrap_or_default();
        self.cache.borrow_mut().insert(sha.clone(), s.clone());
        s
    }
}

#[allow(clippy::disallowed_methods)]
fn placeholder_zero_sha() -> CommitSha {
    CommitSha::new("0".repeat(40)).expect("40-char zero sha is valid")
}

#[derive(Debug, PartialEq, Eq)]
pub struct PrCoordinates {
    pub owner: String,
    pub repo: String,
    pub number: u32,
}

pub fn parse_pr_url(url: &str) -> Result<PrCoordinates, String> {
    let stripped = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("http://github.com/"))
        .ok_or_else(|| {
            format!("expected https://github.com/<owner>/<repo>/pull/<n>, got {url:?}")
        })?;
    let mut parts = stripped.split('/');
    let owner = parts
        .next()
        .ok_or_else(|| format!("missing owner in {url:?}"))?;
    let repo = parts
        .next()
        .ok_or_else(|| format!("missing repo in {url:?}"))?;
    let pull = parts
        .next()
        .ok_or_else(|| format!("missing 'pull' segment in {url:?}"))?;
    if pull != "pull" {
        return Err(format!("expected /pull/ segment in {url:?}, got {pull:?}"));
    }
    let number_str = parts
        .next()
        .ok_or_else(|| format!("missing PR number in {url:?}"))?;
    let number: u32 = number_str
        .parse()
        .map_err(|_| format!("PR number {number_str:?} is not a positive integer"))?;
    if owner.is_empty() || repo.is_empty() {
        return Err(format!("empty owner or repo in {url:?}"));
    }
    Ok(PrCoordinates {
        owner: owner.into(),
        repo: repo.into(),
        number,
    })
}

fn pr_patch_bytes(url: &str) -> CliResult<Vec<u8>> {
    let coords = parse_pr_url(url).map_err(CliError::InvalidInput)?;
    let output = Command::new("gh")
        .arg("pr")
        .arg("diff")
        .arg(coords.number.to_string())
        .arg("--repo")
        .arg(format!("{}/{}", coords.owner, coords.repo))
        .output()
        .map_err(|e| {
            CliError::InvalidInput(format!(
                "failed to invoke `gh pr diff`: {e} (is the `gh` CLI installed?)"
            ))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CliError::InvalidInput(format!(
            "`gh pr diff {}` failed: {}",
            coords.number,
            stderr.trim()
        )));
    }
    Ok(output.stdout)
}

#[allow(clippy::disallowed_methods)]
fn build_pin_files(
    project: &Project,
    pin: &Pin,
    scope: &PinScope,
    touched_paths: &[PathBuf],
    self_repo: Option<&Path>,
    pin_self_override: Option<&Path>,
) -> CliResult<EvaluationFiles> {
    let in_scope: Vec<(PathBuf, PathBuf)> = touched_paths
        .iter()
        .filter_map(|p| scope.rewrite_path(p).map(|r| (p.clone(), r.to_path_buf())))
        .collect();
    if in_scope.is_empty() {
        return Ok(EvaluationFiles::new());
    }
    let (repo, commit) = if project.is_self() {
        let repo_path = pin_self_override
            .or(self_repo)
            .ok_or_else(|| {
                CliError::InvalidInput(
                    "self-project evaluation requires `repo_dir_path` on the pin or `--repo-dir-path` on the CLI".into(),
                )
            })?
            .to_path_buf();
        // pin.tag for self-pins is the resolved commit SHA.
        let commit = CommitSha::new(pin.tag.as_str())
            .map_err(|e| CliError::Other(format!("self-pin tag is not a SHA: {e}")))?;
        let repo = GitRepo::open(repo_path)?;
        (repo, commit)
    } else {
        let repo = open_project_repo(project)?;
        let commit = repo.resolve_tag(&pin.tag)?;
        (repo, commit)
    };
    let needed: BTreeSet<String> = in_scope
        .iter()
        .map(|(_, project_path)| project_path.to_string_lossy().into_owned())
        .collect();
    let blobs = repo.read_paths_at_commit(&commit, |p| needed.contains(p))?;
    let mut present: BTreeMap<String, Vec<u8>> = blobs
        .into_iter()
        .map(|b| (b.path.to_string_lossy().into_owned(), b.bytes))
        .collect();
    let mut files = EvaluationFiles::new();
    for (original_path, project_path) in &in_scope {
        let key = project_path.to_string_lossy().into_owned();
        let contents = present.remove(&key);
        files = files.with(original_path.clone(), contents);
    }
    Ok(files)
}

pub(crate) fn build_pin_scope(
    project: &Project,
    snapshot: &Snapshot<state::Canonical>,
) -> PinScope {
    let extra: Vec<_> = project
        .public_modules
        .iter()
        .chain(project.internal_modules.iter())
        .cloned()
        .collect();
    PinScope::from_snapshot(project.name.clone(), snapshot, extra)
}

fn read_patch_input(file: Option<PathBuf>) -> CliResult<Vec<u8>> {
    match file {
        Some(p) => Ok(fs::read(&p)?),
        None => {
            let mut buf = Vec::new();
            io::stdin().read_to_end(&mut buf)?;
            if buf.is_empty() {
                return Err(CliError::InvalidInput(
                    "no patch on stdin and no --patch-file given".into(),
                ));
            }
            Ok(buf)
        }
    }
}

fn resolve_untracked_modules_against_tree(
    evaluation: &mut SeriesEvaluation,
    repo_dir: &Path,
) -> CliResult<()> {
    let modules_on_disk = scan_erl_modules(repo_dir)?;
    let missing: Vec<ModuleName> = evaluation
        .diagnostics
        .untracked_calls
        .keys()
        // OTP modules are never on disk and never missing
        .filter(|m| !is_otp_module(m) && !modules_on_disk.contains(m.as_str()))
        .cloned()
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut updated_results: Vec<PinVerdict> = Vec::with_capacity(evaluation.verdict.results.len());
    for pv in evaluation.verdict.results.drain(..) {
        let mut reasons: Vec<Reason> = pv.verdict.reasons().to_vec();
        for module in &missing {
            reasons.push(Reason::UntrackedModuleMissing {
                module: module.clone(),
            });
        }
        let new_verdict = Verdict::from_reasons(reasons);
        updated_results.push(
            PinVerdict::new(pv.pin, new_verdict)
                .with_tracked_ref_details(pv.tracked_ref_details)
                .with_source_delta_details(pv.source_delta_details),
        );
    }
    evaluation.verdict = SeriesVerdict::from_results(updated_results);
    Ok(())
}

fn scan_erl_modules(repo_dir: &Path) -> CliResult<BTreeSet<String>> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<PathBuf> = vec![repo_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if file_type.is_dir() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if SKIP_DIRS.iter().any(|s| name_str == *s) {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if let Some(stem) = name_str.strip_suffix(".erl") {
                out.insert(stem.to_owned());
            }
        }
    }
    Ok(out)
}

fn resolve_rev_with_hint(g: &GitRepo, repo: &Path, rev: &str) -> CliResult<CommitSha> {
    g.resolve_rev(rev).map_err(|e| match e {
        GitError::CommitNotFound(_) => CliError::InvalidInput(format!(
            "commit {rev} not found in repository {}: did you forget to `git fetch`?",
            repo.display()
        )),
        other => CliError::Git(other),
    })
}

fn range_source_files(repo: &Path, range: Option<&str>) -> CliResult<FileMap> {
    let g = GitRepo::open(repo.to_path_buf())?;
    let Some(r) = range else {
        return Err(CliError::InvalidInput(
            "specify either --range BASE..HEAD or --merge-commit SHA".into(),
        ));
    };
    let (a, _) = r
        .split_once("..")
        .ok_or_else(|| CliError::InvalidInput("--range expects BASE..HEAD".into()))?;
    let from = resolve_rev_with_hint(&g, repo, a)?;
    let blobs = g.read_paths_at_commit(&from, source_content_path)?;
    let mut map = FileMap::new();
    for blob in blobs {
        if let Ok(text) = String::from_utf8(blob.bytes) {
            map.insert(blob.path, text);
        }
    }
    Ok(map)
}

fn range_patch_bytes(repo: &Path, range: Option<&str>) -> CliResult<Vec<u8>> {
    let g = GitRepo::open(repo.to_path_buf())?;
    let Some(r) = range else {
        return Err(CliError::InvalidInput(
            "specify either --range BASE..HEAD or --merge-commit SHA".into(),
        ));
    };
    let (a, b) = r
        .split_once("..")
        .ok_or_else(|| CliError::InvalidInput(format!("invalid range {r:?}")))?;
    let (from, to) = (
        resolve_rev_with_hint(&g, repo, a)?,
        resolve_rev_with_hint(&g, repo, b)?,
    );
    let text = g.diff_commits_unified(&from, &to, analyzable_diff_path)?;
    Ok(text.into_bytes())
}

/// The content-key patch component. Empty diffs share one marker value:
/// they are cached uniformly, keyed by everything else.
fn patch_hash_for_key(bytes: &[u8]) -> String {
    normalized_patch_hash(bytes).unwrap_or_else(|| "empty".to_owned())
}

/// The content-key macro component for a commit-shaped input: the
/// patch-reachable slice of the touched files' macro tables, rebuilt
/// at the diff base.
fn commit_macro_env(repo_dir: &Path, diff_base: &CommitSha, bytes: &[u8]) -> CliResult<MacroEnv> {
    if bytes.is_empty() {
        return Ok(MacroEnv::Resolved("no-touched-files".to_owned()));
    }
    let patch = Patch::parse(bytes)?;
    let repo = GitRepo::open(repo_dir.to_path_buf())?;
    Ok(
        match macro_environment_hash(&repo, diff_base, patch.files()) {
            Some(hash) => MacroEnv::Resolved(hash),
            None => MacroEnv::Unresolvable,
        },
    )
}

fn apply_target_context(
    cfg: &Config,
    target_ctx: &target_repo::TargetContext,
    bytes: &[u8],
    covered_modules: &BTreeSet<ModuleName>,
    source_repo_dir: Option<&Path>,
    post_image: target_repo::PostImage<'_>,
    evaluation: &mut SeriesEvaluation,
) -> CliResult<()> {
    let parsed = Patch::parse(bytes)?;
    let touched: Vec<target_repo::TouchedPath<'_>> = parsed
        .files()
        .iter()
        .filter_map(|f| {
            let path = f.new_path.as_deref().or(f.old_path.as_deref())?;
            let is_deletion =
                f.new_path.is_none() || f.new_path.as_deref() == Some(Path::new("/dev/null"));
            Some(target_repo::TouchedPath { path, is_deletion })
        })
        .collect();
    let summary = target_repo::classify_touched_paths(&touched, target_ctx);
    target_repo::merge_into_series_verdict(&summary, &mut evaluation.verdict);
    target_repo::merge_reasons_into_evaluation(
        target_repo::partial_absence_reasons(&summary),
        evaluation,
    );
    let search_globs = target_repo::collect_search_path_globs(cfg);
    let findings =
        target_repo::collect_added_file_findings(parsed.files(), &target_ctx.index, &search_globs);
    target_repo::merge_added_file_findings_into_evaluation(findings, evaluation);
    // the row-level copy of each symbol-axis stream: the pin merge drops reasons on inapplicable pins, this field keeps them
    let mut target_findings = TargetFindings::default();
    let mut apply_forecast = ApplyForecast::default();
    // one target-repo handle drives every symbol axis and the apply pass
    if let Some(session) =
        target_repo::TargetResolveSession::open(target_ctx, source_repo_dir, post_image)
    {
        let mut merge_symbol_reasons = |reasons: Vec<Reason>, evaluation: &mut SeriesEvaluation| {
            target_findings.reasons.extend(reasons.iter().cloned());
            target_repo::merge_reasons_into_evaluation(reasons, evaluation);
        };
        // built once: both include-walking axes consult the same map
        let patch_added = target_repo::patch_added_file_map(parsed.files());
        let define_reasons = session.define_symbol_findings(parsed.files(), &patch_added);
        merge_symbol_reasons(define_reasons, evaluation);
        let exported_types = session.exported_type_findings(parsed.files(), &patch_added);
        merge_symbol_reasons(exported_types, evaluation);
        let local_calls = session.local_call_findings(parsed.files(), covered_modules);
        merge_symbol_reasons(local_calls.reasons, evaluation);
        evaluation.diagnostics.local_call_shape_checks = local_calls.shape_checks;
        let macro_values = session.macro_value_findings(parsed.files());
        merge_symbol_reasons(macro_values.reasons, evaluation);
        evaluation.diagnostics.macro_value_checks = macro_values.checks;
        let behaviour_callbacks =
            session.behaviour_callback_findings(parsed.files(), covered_modules);
        merge_symbol_reasons(behaviour_callbacks, evaluation);
        let qualified_calls = session.qualified_call_findings(parsed.files(), covered_modules);
        merge_symbol_reasons(qualified_calls.reasons, evaluation);
        evaluation.diagnostics.qualified_call_shape_checks = qualified_calls.shape_checks;
        evaluation.diagnostics.indirect_call_checks = qualified_calls.indirect_checks;
        let indirect_elixir = session.indirect_elixir_findings(parsed.files(), covered_modules);
        merge_symbol_reasons(indirect_elixir.reasons, evaluation);
        evaluation
            .diagnostics
            .indirect_call_checks
            .merge(indirect_elixir.tally);
        // C5: takes the override-Inapplicable merge arm (doc 025 §7.2a) —
        // a suite-only patch's prime case is a Makefile already promoted
        // to `OnlyTestFixturesTouched`.
        for marker in target_repo::collect_suite_registration_markers(cfg) {
            let suite_reasons = session.suite_registration_findings(parsed.files(), &marker);
            target_findings
                .reasons
                .extend(suite_reasons.iter().cloned());
            target_repo::merge_reasons_overriding_inapplicable(suite_reasons, evaluation);
        }
        // C6.3: same override arm, for the schema-only prime case.
        let mappings = collect_introduced_mappings(parsed.files(), &|p: &Path| {
            source_repo_dir.and_then(|dir| fs::read_to_string(dir.join(p)).ok())
        });
        let reader_reasons = session.schema_key_reader_findings(&mappings);
        target_findings
            .reasons
            .extend(reader_reasons.iter().cloned());
        target_repo::merge_reasons_overriding_inapplicable(reader_reasons, evaluation);
        // the apply axis has its own row-level record: not collected here
        let apply_analysis = session.target_apply_analysis(parsed.files());
        target_repo::merge_reasons_into_evaluation(apply_analysis.reasons, evaluation);
        apply_forecast = apply_analysis.forecast;
    }
    evaluation.target = TargetAxisSlot::present(TargetAxis {
        apply: apply_forecast,
        findings: target_findings,
    });
    Ok(())
}

/// Union of every pin snapshot's modules: a qualified call into one of
/// these is the snapshot axis's, so the live target-tree resolver
/// defers on it.
fn covered_module_set(cache: &SnapshotCache<'_>, pins: &[Pin]) -> CliResult<BTreeSet<ModuleName>> {
    let mut modules = BTreeSet::new();
    for pin in pins {
        let snap = cache.get(&pin.project, &pin.tag)?;
        modules.extend(snap.modules().iter().map(|m| m.name.clone()));
    }
    Ok(modules)
}

/// What tier-1 already-present detection concluded for one candidate.
enum AlreadyOnTarget {
    Match(TargetMatch),
    NoMatch,
    Skipped(AlreadyPresentSkipped),
}

/// Per-invocation already-present prober. Walk indexes are keyed by
/// merge base and shared across batch rows; candidates from one
/// source branch share a merge base in the common case.
struct AlreadyPresentProbe {
    target: GitRepo,
    tip: CommitSha,
    walk_limit: usize,
    source: GitRepo,
    indexes: RefCell<BTreeMap<CommitSha, Rc<TargetWalkIndex>>>,
}

impl AlreadyPresentProbe {
    fn maybe_open(
        target_ctx: Option<&target_repo::TargetContext>,
        source_repo: Option<&Path>,
    ) -> Option<Self> {
        let ctx = target_ctx?;
        if !ctx.already_present_enabled {
            return None;
        }
        let source = GitRepo::open(source_repo?.to_path_buf()).ok()?;
        let target = GitRepo::open(ctx.index.target_repo().to_path_buf()).ok()?;
        Some(Self {
            target,
            tip: ctx.index.resolved_commit().clone(),
            walk_limit: ctx.walk_limit,
            source,
            indexes: RefCell::new(BTreeMap::new()),
        })
    }

    /// Attach the tier-1 outcome to the evaluation's diagnostics.
    /// Detection failures degrade to a skipped-note, never an error:
    /// the advisory must not break the verdict pipeline.
    fn apply(&self, sha: &CommitSha, bytes: &[u8], evaluation: &mut SeriesEvaluation) {
        let candidate = self.candidate_identity(sha, bytes, evaluation);
        let outcome = self.detect(&candidate).unwrap_or_else(|e| {
            AlreadyOnTarget::Skipped(AlreadyPresentSkipped::TargetWalkFailed {
                detail: e.to_string(),
            })
        });
        match outcome {
            AlreadyOnTarget::Match(m) => {
                evaluation
                    .diagnostics
                    .already_present
                    .get_or_insert_default()
                    .identical = Some(m);
            }
            AlreadyOnTarget::NoMatch => {}
            AlreadyOnTarget::Skipped(s) => {
                evaluation.diagnostics.already_present_skipped = Some(s);
            }
        }
    }

    fn candidate_identity(
        &self,
        sha: &CommitSha,
        bytes: &[u8],
        evaluation: &SeriesEvaluation,
    ) -> CandidateIdentity {
        let trailer_origins = match self.source.commit_message(sha) {
            Ok(message) => cherry_pick_trailers(&message),
            Err(_) => Vec::new(),
        };
        let inner_pr_shas = evaluation
            .pr_commits
            .iter()
            .flatten()
            .map(|c| c.sha.clone())
            .collect();
        let touched_paths = evaluation
            .touched_paths
            .iter()
            .map(|p| PathBuf::from(p.as_str()))
            .collect();
        CandidateIdentity {
            sha: sha.clone(),
            trailer_origins,
            inner_pr_shas,
            patch_hash: normalized_patch_hash(bytes),
            touched_paths,
        }
    }

    fn detect(&self, candidate: &CandidateIdentity) -> Result<AlreadyOnTarget, GitError> {
        // trailer-origin ancestry first: it needs no walk and works when the candidate object is absent from the target
        if let Some(m) =
            trailer_origin_on_target(&self.target, &candidate.trailer_origins, &self.tip)?
        {
            return Ok(AlreadyOnTarget::Match(m));
        }
        if !self.target.has_commit(&candidate.sha)? {
            return Ok(AlreadyOnTarget::Skipped(
                AlreadyPresentSkipped::CandidateMissingFromTargetOdb {
                    sha: candidate.sha.clone(),
                },
            ));
        }
        let Some(since) = self.target.merge_base(&candidate.sha, &self.tip)? else {
            return Ok(AlreadyOnTarget::Skipped(AlreadyPresentSkipped::NoMergeBase));
        };
        let index = {
            let mut map = self.indexes.borrow_mut();
            match map.get(&since) {
                Some(index) => Rc::clone(index),
                None => {
                    let built = Rc::new(TargetWalkIndex::build(
                        &self.target,
                        &self.tip,
                        &since,
                        self.walk_limit,
                    )?);
                    map.insert(since, Rc::clone(&built));
                    built
                }
            }
        };
        Ok(match index.find_match(&self.target, candidate) {
            Some(m) => AlreadyOnTarget::Match(m),
            None => AlreadyOnTarget::NoMatch,
        })
    }
}

/// Per-invocation dep-pin divergence prober: target pins parsed
/// once, source pins and `.app.src` edges read per commit from git,
/// so every input the cached diagnostic depends on is keyed by the
/// commit or the target tip. The per-commit result is memoized: a
/// multi-series batch evaluates the same commit once per series.
struct DepPinProbe {
    source: GitRepo,
    target_pins: BTreeMap<DependencyName, DepPin>,
    by_commit: RefCell<BTreeMap<CommitSha, Vec<DepPinDivergence>>>,
}

impl DepPinProbe {
    fn maybe_open(
        target_ctx: Option<&target_repo::TargetContext>,
        source_repo: Option<&Path>,
    ) -> Option<Self> {
        let ctx = target_ctx?;
        let source_path = source_repo?;
        let target = GitRepo::open(ctx.index.target_repo().to_path_buf()).ok()?;
        let target_text = read_components_mk_blob(&target, ctx.index.resolved_commit())?;
        let target_pins = parse_components_mk(&target_text)
            .into_iter()
            .map(|p| (p.name.clone(), p))
            .collect();
        let source = GitRepo::open(source_path.to_path_buf()).ok()?;
        Some(Self {
            source,
            target_pins,
            by_commit: RefCell::new(BTreeMap::new()),
        })
    }

    /// Attach divergent pins reachable from the patch's touched apps.
    /// When no touched path resolves to an application the full
    /// divergent set is attached instead: a coarse answer is better
    /// than none.
    fn apply(&self, sha: &CommitSha, evaluation: &mut SeriesEvaluation) {
        if let Some(memoized) = self.by_commit.borrow().get(sha) {
            evaluation
                .diagnostics
                .dep_pin_divergence
                .clone_from(memoized);
            return;
        }
        let divergence = self.divergence_for(sha, evaluation);
        evaluation
            .diagnostics
            .dep_pin_divergence
            .clone_from(&divergence);
        self.by_commit.borrow_mut().insert(sha.clone(), divergence);
    }

    fn divergence_for(
        &self,
        sha: &CommitSha,
        evaluation: &SeriesEvaluation,
    ) -> Vec<DepPinDivergence> {
        let Some(source_text) = read_components_mk_blob(&self.source, sha) else {
            return Vec::new();
        };
        let mut divergent: Vec<DepPinDivergence> = Vec::new();
        for pin in parse_components_mk(&source_text) {
            let Some(target_pin) = self.target_pins.get(&pin.name) else {
                continue;
            };
            if pin.version == target_pin.version && pin.source == target_pin.source {
                continue;
            }
            divergent.push(DepPinDivergence {
                dep: pin.name.clone(),
                source: pin.display(),
                target: target_pin.display(),
            });
        }
        if divergent.is_empty() {
            return Vec::new();
        }
        let apps = self.apps_at_commit(sha);
        // blob paths from git are repo-relative; an empty root keeps them comparable with the touched paths
        let repo_root = Path::new("");
        let touched_apps: BTreeSet<&ApplicationName> = evaluation
            .touched_paths
            .iter()
            .filter_map(|p| application_of_path(&apps, repo_root, Path::new(p.as_str())))
            .collect();
        if touched_apps.is_empty() {
            return divergent;
        }
        let reachable = reachable_app_names(&apps, &touched_apps);
        divergent
            .into_iter()
            .filter(|d| reachable.contains(d.dep.as_str()))
            .collect()
    }

    /// `.app.src` specs read from git at the commit: deterministic
    /// per key inputs, and works against bare clones.
    fn apps_at_commit(&self, sha: &CommitSha) -> Vec<AppSrcSpec> {
        let Ok(blobs) = self
            .source
            .read_paths_at_commit(sha, |p| p.ends_with(".app.src"))
        else {
            return Vec::new();
        };
        let mut specs = Vec::with_capacity(blobs.len());
        for blob in blobs {
            let Ok(text) = str::from_utf8(&blob.bytes) else {
                continue;
            };
            if let Ok(spec) = app_src_parse(&blob.path, text) {
                specs.push(spec);
            }
        }
        specs
    }
}

/// Transitive closure over `.app.src` `applications` edges, starting
/// from the touched apps. `rabbitmq_management` reaches `cowboy`
/// only through `rabbitmq_web_dispatch`.
fn reachable_app_names(
    apps: &[AppSrcSpec],
    start: &BTreeSet<&ApplicationName>,
) -> BTreeSet<String> {
    let by_name: BTreeMap<&str, &AppSrcSpec> = apps.iter().map(|a| (a.name.as_str(), a)).collect();
    let mut reachable: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<&str> = start.iter().map(|a| a.as_str()).collect();
    while let Some(name) = queue.pop_front() {
        if !reachable.insert(name.to_owned()) {
            continue;
        }
        if let Some(spec) = by_name.get(name) {
            for dep in &spec.applications {
                if !reachable.contains(dep.as_str()) {
                    queue.push_back(dep.as_str());
                }
            }
        }
    }
    reachable
}

fn read_components_mk_blob(repo: &GitRepo, commit: &CommitSha) -> Option<String> {
    let blobs = repo
        .read_paths_at_commit(commit, |p| p == COMPONENTS_MK_PATH)
        .ok()?;
    let blob = blobs.into_iter().next()?;
    String::from_utf8(blob.bytes).ok()
}

#[allow(clippy::too_many_arguments)]
fn run_check_patch(
    args: &GlobalArgs,
    cfg: &Config,
    bytes: &[u8],
    selector: &PinSelector,
    repo_dir_path: &Path,
    source_files: SourceFilesInput<'_>,
    source: &SourcePinArgs,
    target: &TargetRepoArgs,
    diagnostics: CheckFlags,
    provenance: Option<PatchProvenance>,
) -> CliResult<CommandOutcome> {
    let store = open_store_read(args, cfg)?;
    let pin_specs: Vec<PinSpec> = match selector {
        PinSelector::Pin { project, tag } => vec![PinSpec::literal(project.clone(), tag.clone())],
        PinSelector::Series(s) => {
            let s = cfg.series_by_name_with_coverage_check(s)?;
            s.pins.clone()
        }
    };
    let pins: Vec<Pin> = resolve_all_pin_specs(args, cfg, &store, &pin_specs, Some(repo_dir_path))?;
    warn_on_stale_extractors(&coverage_report(cfg, &store, &pins));
    ensure_pin_snapshots_present(args, cfg, &store, &pins, diagnostics.auto_generate)?;
    let source_pins = resolve_source_pins(cfg, &store, &pins, selector, source)?;
    let target = effective_target_args(cfg, selector, target);
    let target_ctx =
        target_repo::build_context(&target, &cfg.path_translations, Some(repo_dir_path))?;
    // patch, pr, and range inputs have no stable content address: the two flags rescan state outside the cache key
    let cache_bypass = provenance.is_none()
        || diagnostics.resolve_untracked_modules
        || diagnostics.suggest_prereqs;
    let session = CacheSession::open(args, cfg, diagnostics.no_cache, cache_bypass);
    let key = provenance.as_ref().and_then(|p| {
        session.check_key(
            cfg,
            &store,
            &p.sha,
            selector.series_name(),
            &pins,
            &pin_specs,
            &source_pins,
            target_ctx.as_ref(),
        )
    });
    // computed before the key is consumed by lookup; cheap enough to run on every path including the cache hit
    let verdict_fingerprint = key
        .as_ref()
        .and_then(|k| k.fingerprint(&patch_hash_for_key(bytes)));
    let cache = SnapshotCache::new(&store);
    // the post-image reader needs a commit: patch, pr, and range inputs have none
    let source_repo = provenance
        .as_ref()
        .and_then(|_| GitRepo::open(repo_dir_path.to_path_buf()).ok());
    let evaluate_and_finish = |files: FileMap| -> CliResult<SeriesEvaluation> {
        let mut evaluation = evaluate_one(
            cfg,
            &cache,
            bytes,
            &pins,
            &pin_specs,
            &source_pins,
            &files,
            Some(repo_dir_path),
        )?;
        if diagnostics.resolve_untracked_modules {
            resolve_untracked_modules_against_tree(&mut evaluation, repo_dir_path)?;
        }
        if let Some(p) = &provenance {
            evaluation.pr_commits.clone_from(&p.pr_commits);
        }
        if let Some(target_ctx) = &target_ctx {
            let covered = covered_module_set(&cache, &pins)?;
            let post_image = match (&provenance, &source_repo) {
                (Some(p), Some(repo)) => target_repo::PostImage::AtCommit { repo, sha: &p.sha },
                _ => target_repo::PostImage::Unavailable,
            };
            apply_target_context(
                cfg,
                target_ctx,
                bytes,
                &covered,
                Some(repo_dir_path),
                post_image,
                &mut evaluation,
            )?;
            // Patch-shaped inputs have no commit identity to probe.
            if let Some(p) = &provenance {
                if let Some(probe) =
                    AlreadyPresentProbe::maybe_open(Some(target_ctx), Some(repo_dir_path))
                {
                    probe.apply(&p.sha, bytes, &mut evaluation);
                }
                if let Some(probe) = DepPinProbe::maybe_open(Some(target_ctx), Some(repo_dir_path))
                {
                    probe.apply(&p.sha, &mut evaluation);
                }
            }
        }
        populate_dormant_detectors(
            cfg,
            &pins,
            &source_pins,
            target_ctx.is_some(),
            &mut evaluation,
        );
        Ok(evaluation)
    };
    let mut evaluation = match session.lookup(key) {
        SessionLookup::Hit(cached) => *cached.evaluation,
        SessionLookup::Bypassed => evaluate_and_finish(source_files.load(bytes)?)?,
        SessionLookup::Miss(miss) => {
            // a key exists, so provenance and a repo path do too
            let p = provenance
                .as_ref()
                .expect("cache keys are derived from provenance");
            let macro_env = commit_macro_env(repo_dir_path, &p.diff_base, bytes)?;
            match session.consult_content(*miss, patch_hash_for_key(bytes), &macro_env) {
                CacheLookupOutcome::Hit(cached) => *cached.evaluation,
                CacheLookupOutcome::Miss(slot) => {
                    let evaluation = evaluate_and_finish(source_files.load(bytes)?)?;
                    slot.store(&evaluation);
                    evaluation
                }
            }
        }
    };
    session.report();
    // availability runs post-cache: the tag set is not a cache-key input, so cached values stay unclassified on disk
    AvailabilityProbe::new(cfg, &store, &cache).apply(&mut evaluation);
    // same contract for bump assessment: store state is not in the key
    if diagnostics.auto_generate {
        BumpSnapshotGenerator::new(args, cfg).apply(&store, &evaluation);
    }
    PinBumpAssessor::new(cfg, &store).apply(&mut evaluation);
    // prereq promotion stays out of the cached value so batch and check rows share entries; it only rewrites MissingSymbol reasons
    promote_self_missing_to_prereq(
        &mut evaluation,
        cfg,
        &pin_specs,
        Some(repo_dir_path),
        diagnostics.suggest_prereqs,
    );
    let queried = match selector {
        PinSelector::Pin { project, tag } => QueriedAgainst::Pin {
            project: project.clone(),
            tag: tag.clone(),
        },
        PinSelector::Series(name) => QueriedAgainst::Series {
            name: name.clone(),
            pins: pins.iter().map(PinPayload::from).collect(),
        },
    };
    let known_projects: Vec<ProjectName> = cfg.projects.iter().map(|p| p.name.clone()).collect();
    let project_suggestions = if diagnostics.suggest_projects {
        build_suggestions(&evaluation.diagnostics, &known_projects)
    } else {
        Vec::new()
    };
    if diagnostics.write_suggestions && !project_suggestions.is_empty() {
        apply_suggestions_to_config(&cfg.config_path, &project_suggestions)?;
    }
    let payload = CheckPayload {
        queried_against: queried,
        results: evaluation.verdict.clone(),
        diagnostics: evaluation.diagnostics.clone(),
        pr_commits: evaluation.pr_commits.clone(),
        project_suggestions: project_suggestions.clone(),
        self_projects: Some(self_project_names(cfg)),
        verdict_fingerprint,
        resolver_coverage: Some(ResolverCoverage::current()),
        fingerprint_version: Some(FINGERPRINT_VERSION),
        apply: evaluation.target.get().map(|t| t.apply.clone()),
        target_findings: evaluation.target.get().map(|t| t.findings.clone()),
    };
    let ctx = OutputContext::new(args.formatter, "check patch");
    let exit = CommandOutcome::from_success(evaluation.worst_exit_code() == 0);
    if diagnostics.terse {
        return render_terse(&evaluation, exit);
    }
    if let Some(summary_fmt) = SummaryFormatter::from_cli(args.formatter) {
        let (sha, subject) = match &provenance {
            Some(p) => (
                p.sha.clone(),
                SubjectCache::open(Some(repo_dir_path)).subject(&p.sha),
            ),
            None => (placeholder_zero_sha(), String::new()),
        };
        let row = to_summary_row(
            &evaluation,
            &self_project_names(cfg),
            sha,
            subject,
            selector.series_name().cloned(),
            provenance.as_ref().map(|p| p.parent_count),
        );
        emit_rows(summary_fmt, &[row])?;
        return Ok(exit);
    }
    let style = args.table_style;
    render_with_alts(
        &ctx,
        &payload,
        exit,
        |w| {
            render_text(w, &evaluation, &known_projects, diagnostics, style)?;
            render_suggestions_text(w, &project_suggestions, diagnostics)?;
            Ok(())
        },
        |w| {
            render_markdown_triage(w, &evaluation)?;
            Ok(())
        },
    )
}

/// The single-check apply line: conflicts are the exit-shaping fact,
/// so text output must state them even when every verdict is
/// inapplicable. Clean and absent forecasts stay silent here; the
/// batch clearance is the roll-up surface.
fn render_apply_forecast(w: &mut dyn Write, evaluation: &SeriesEvaluation) -> CliResult<()> {
    let Some(target) = evaluation.target.get() else {
        return Ok(());
    };
    for (path, kind) in target.apply.conflicts() {
        writeln!(w, "apply conflict: {} ({})", path.as_str(), kind.label())?;
    }
    Ok(())
}

/// The single-check findings lines: like the apply conflicts, these
/// shape the exit code even when every verdict is inapplicable, so
/// text output must state them.
fn render_target_findings(w: &mut dyn Write, evaluation: &SeriesEvaluation) -> CliResult<()> {
    let findings = evaluation.target.get().map(|t| t.findings);
    for reason in findings_the_pins_do_not_show(&evaluation.verdict, findings) {
        writeln!(w, "target finding: {}", reason_detail(reason))?;
    }
    Ok(())
}

/// The row-level findings a renderer should print: non-empty and every
/// pin inapplicable. On any other row the pin table already displays
/// the same reasons, and printing both would show one fact twice.
fn findings_the_pins_do_not_show<'a>(
    verdict: &SeriesVerdict,
    findings: Option<&'a TargetFindings>,
) -> &'a [Reason] {
    let all_inapplicable = verdict
        .results
        .iter()
        .all(|pv| matches!(pv.verdict, Verdict::Inapplicable { .. }));
    match findings {
        Some(f) if !f.is_empty() && all_inapplicable => &f.reasons,
        _ => &[],
    }
}

fn pin_bump_label(b: &PinBump) -> String {
    let change = match &b.from {
        Some(from) => format!("{} {} -> {}", b.dep, from, b.to),
        None => format!("{} introduced at {}", b.dep, b.to),
    };
    let status = match &b.status {
        Some(BumpStatus::Untracked) => "untracked dep".to_owned(),
        Some(BumpStatus::SnapshotMissing { note }) => format!("snapshot: absent; {note}"),
        Some(BumpStatus::SnapshotPresent) => "snapshot: present".to_owned(),
        None => "unassessed".to_owned(),
    };
    format!("{change} ({status})")
}

pub fn render_markdown_triage(w: &mut dyn Write, evaluation: &SeriesEvaluation) -> CliResult<()> {
    for b in &evaluation.diagnostics.pin_bumps {
        writeln!(w, "**Pin bump:** {}", pin_bump_label(b))?;
    }
    if !evaluation.diagnostics.pin_bumps.is_empty() {
        writeln!(w)?;
    }
    let target = evaluation.target.get();
    if let Some(target) = target {
        let mut any = false;
        for (path, kind) in target.apply.conflicts() {
            writeln!(
                w,
                "**Apply conflict:** `{}` ({})",
                path.as_str(),
                kind.label()
            )?;
            any = true;
        }
        if any {
            writeln!(w)?;
        }
    }
    let row_findings =
        findings_the_pins_do_not_show(&evaluation.verdict, target.map(|t| t.findings));
    for reason in row_findings {
        writeln!(w, "**Target finding:** {}", reason_detail(reason))?;
    }
    if !row_findings.is_empty() {
        writeln!(w)?;
    }
    writeln!(w, "| Pin | Verdict | Tracked refs | Notes |")?;
    writeln!(w, "| --- | --- | --- | --- |")?;
    for pv in &evaluation.verdict.results {
        let verdict_label = match &pv.verdict {
            Verdict::Compatible => "Compatible".to_owned(),
            Verdict::Inapplicable { reason } => {
                format!("Inapplicable ({})", reason.as_str())
            }
            Verdict::RequiresAdaptation { .. } => "RequiresAdaptation".to_owned(),
            Verdict::Incompatible { .. } => "Incompatible".to_owned(),
        };
        let notes = pv
            .verdict
            .reasons()
            .iter()
            .map(reason_md_label)
            .collect::<Vec<_>>()
            .join("; ");
        let notes = if notes.is_empty() {
            "—".to_owned()
        } else {
            notes
        };
        writeln!(
            w,
            "| {}@{} | {} | {} | {} |",
            pv.pin.project, pv.pin.tag, verdict_label, pv.tracked_refs, notes
        )?;
    }
    Ok(())
}

fn render_terse(evaluation: &SeriesEvaluation, exit: CommandOutcome) -> CliResult<CommandOutcome> {
    let summary_label = SeriesEvaluationView::new(&evaluation.verdict, &evaluation.diagnostics)
        .worst_verdict()
        .label();
    let pins = evaluation.verdict.results.len();
    let scope = dominant_scope(&evaluation.verdict.results);
    let line = serde_json::json!({
        "summary": summary_label,
        "pins": pins,
        "scope": scope,
        "exit": exit.exit_code(),
    });
    let mut out = io::stdout().lock();
    writeln!(out, "{line}").map_err(CliError::Io)?;
    Ok(exit)
}

fn dominant_scope(results: &[PinVerdict]) -> &'static str {
    // every pin shares the same TouchedKinds stamped once from the patch, so reading the first is enough
    let Some(t) = results.first().map(|r| &r.touched) else {
        return "empty";
    };
    if t.erl > 0 || t.hrl > 0 {
        return "source";
    }
    let only_schema = t.schema > 0 && t.docs == 0 && t.tests == 0 && t.other == 0;
    if only_schema {
        return "schema_only";
    }
    let only_docs = t.docs > 0 && t.schema == 0 && t.tests == 0 && t.other == 0;
    if only_docs {
        return "docs_only";
    }
    let only_tests = t.tests > 0 && t.schema == 0 && t.docs == 0 && t.other == 0;
    if only_tests {
        return "tests_only";
    }
    if t.is_empty() {
        return "empty";
    }
    "mixed_non_source"
}

fn apply_suggestions_to_config(
    config_path: &Path,
    suggestions: &[ProjectSuggestion],
) -> CliResult<()> {
    let existing = fs::read_to_string(config_path).map_err(CliError::Io)?;
    let updated =
        append_suggestions_to_config(&existing, suggestions).map_err(CliError::InvalidInput)?;
    fs::write(config_path, updated).map_err(CliError::Io)?;
    // tracing::info! obeys --quiet and --verbose levels via the global subscriber
    tracing::info!(
        appended = suggestions.len(),
        config_path = %config_path.display(),
        "appended project stubs to config",
    );
    Ok(())
}

fn render_suggestions_text(
    w: &mut dyn Write,
    suggestions: &[ProjectSuggestion],
    flags: CheckFlags,
) -> CliResult<()> {
    if !flags.suggest_projects || suggestions.is_empty() {
        return Ok(());
    }
    writeln!(w)?;
    writeln!(
        w,
        "Suggested [[project]] stubs (paste into backhopper.toml):"
    )?;
    for s in suggestions {
        writeln!(w)?;
        render_suggestion(w, s, 5).map_err(CliError::from)?;
    }
    if flags.write_suggestions {
        writeln!(w)?;
        writeln!(w, "(appended to config; set git_url and rerun)")?;
    }
    Ok(())
}

fn render_text(
    w: &mut dyn Write,
    evaluation: &SeriesEvaluation,
    known_projects: &[ProjectName],
    flags: CheckFlags,
    style: TableStyle,
) -> CliResult<()> {
    let v = &evaluation.verdict;
    writeln!(
        w,
        "compatible: {}, requires_adaptation: {}, incompatible: {}, inapplicable: {}",
        v.summary.compatible,
        v.summary.requires_adaptation,
        v.summary.incompatible,
        v.summary.inapplicable,
    )?;
    writeln!(w)?;
    writeln!(w, "{}", render_evaluation_table(evaluation, style))?;
    render_apply_forecast(w, evaluation)?;
    render_target_findings(w, evaluation)?;
    render_already_present(w, &evaluation.diagnostics)?;
    render_shape_checks(w, &evaluation.diagnostics)?;
    for d in &evaluation.diagnostics.dep_pin_divergence {
        writeln!(
            w,
            "dep pin divergence: {} {} (source) vs {} (target)",
            d.dep, d.source, d.target
        )?;
    }
    for b in &evaluation.diagnostics.pin_bumps {
        writeln!(w, "pin bump: {}", pin_bump_label(b))?;
    }
    if flags.explain {
        render_explain_section(w, &evaluation.verdict.results)?;
    }
    render_unattributed_paths(w, &evaluation.diagnostics)?;
    let show_section = flags.show_untracked_calls || flags.show_otp_calls;
    if show_section && !evaluation.diagnostics.is_empty() {
        render_untracked_section(
            w,
            &evaluation.diagnostics,
            known_projects,
            flags.show_otp_calls,
        )?;
    }
    Ok(())
}

/// Always on: this is the supporting detail behind an
/// `inapplicable { untracked }` verdict, wanted exactly when the
/// user wonders why nothing was analyzed.
fn render_unattributed_paths(w: &mut dyn Write, diagnostics: &Diagnostics) -> CliResult<()> {
    if diagnostics.unattributed_paths.is_empty() {
        return Ok(());
    }
    writeln!(w)?;
    writeln!(w, "Untracked paths (no configured project owns them):")?;
    for (prefix, count) in &diagnostics.unattributed_paths {
        let plural = plural(*count);
        writeln!(w, "  {prefix:<40} {count} path{plural}")?;
    }
    Ok(())
}

/// Always on when the live gates ran: a round where a shape check
/// withheld must read differently from one where it compared.
fn render_shape_checks(w: &mut dyn Write, diagnostics: &Diagnostics) -> CliResult<()> {
    render_shape_tally(
        w,
        "qualified calls",
        &diagnostics.qualified_call_shape_checks,
    )?;
    render_shape_tally(w, "local calls", &diagnostics.local_call_shape_checks)?;
    render_macro_value_tally(w, &diagnostics.macro_value_checks)?;
    render_indirect_tally(w, &diagnostics.indirect_call_checks)?;
    Ok(())
}

fn render_indirect_tally(w: &mut dyn Write, t: &IndirectCallTally) -> CliResult<()> {
    if t.is_empty() {
        return Ok(());
    }
    let mut parts = vec![format!("{} checked", t.checked)];
    if t.withheld_dynamic > 0 {
        parts.push(format!(
            "{} withheld (arity not readable)",
            t.withheld_dynamic
        ));
    }
    writeln!(w, "indirect calls: {}", parts.join(", "))?;
    Ok(())
}

fn render_shape_tally(w: &mut dyn Write, label: &str, t: &ShapeCheckTally) -> CliResult<()> {
    if t.is_empty() {
        return Ok(());
    }
    let mut parts = vec![format!("{} shape-compared", t.compared)];
    if t.withheld_no_spec > 0 {
        parts.push(format!("{} shape-blind (no -spec)", t.withheld_no_spec));
    }
    if t.withheld_unknown_type > 0 {
        parts.push(format!("{} unknown type", t.withheld_unknown_type));
    }
    if t.withheld_no_source > 0 {
        parts.push(format!(
            "{} unchecked (no source checkout)",
            t.withheld_no_source
        ));
    }
    if t.withheld_imported > 0 {
        parts.push(format!(
            "{} imported (spec in another module)",
            t.withheld_imported
        ));
    }
    writeln!(w, "{label}: {}", parts.join(", "))?;
    Ok(())
}

fn render_macro_value_tally(w: &mut dyn Write, t: &MacroValueTally) -> CliResult<()> {
    if t.is_empty() {
        return Ok(());
    }
    let mut parts = vec![format!("{} value-compared", t.compared)];
    if t.withheld_definition_elsewhere > 0 {
        parts.push(format!(
            "{} defined elsewhere",
            t.withheld_definition_elsewhere
        ));
    }
    if t.withheld_multiple_defines > 0 {
        parts.push(format!("{} multiply defined", t.withheld_multiple_defines));
    }
    if t.withheld_no_source > 0 {
        parts.push(format!(
            "{} unchecked (no source checkout)",
            t.withheld_no_source
        ));
    }
    writeln!(w, "macro values: {}", parts.join(", "))?;
    Ok(())
}

/// Always-on advisory lines: an already-present patch changes what
/// the user does next, so it never hides behind a flag.
fn render_already_present(w: &mut dyn Write, diagnostics: &Diagnostics) -> CliResult<()> {
    if let Some(ap) = &diagnostics.already_present {
        if let Some(m) = &ap.identical {
            let via = match m.via {
                TargetMatchKind::TrailerIntersection => "trailer intersection",
                TargetMatchKind::TrailerAncestry => "trailer ancestry",
                TargetMatchKind::PatchId => "patch id",
            };
            writeln!(
                w,
                "already present on target: identical patch {} via {via} (\"{}\")",
                m.commit, m.subject
            )?;
        }
        if let Some(c) = &ap.content {
            let strength = if c.fully_present() {
                "all hunks already present"
            } else {
                "content partially present"
            };
            writeln!(
                w,
                "{strength} on {}: {}/{} hunks applied ({} ambiguous, {} low-confidence)",
                c.pin,
                c.hunks_already_applied,
                c.hunks_considered,
                c.hunks_ambiguous,
                c.hunks_low_confidence,
            )?;
        }
    }
    if let Some(skipped) = &diagnostics.already_present_skipped {
        match skipped {
            AlreadyPresentSkipped::CandidateMissingFromTargetOdb { sha } => writeln!(
                w,
                "already-present detection skipped: candidate {sha} missing from target object store"
            )?,
            AlreadyPresentSkipped::NoMergeBase => writeln!(
                w,
                "already-present detection skipped: no merge base with the target tip"
            )?,
            AlreadyPresentSkipped::TargetWalkFailed { detail } => writeln!(
                w,
                "already-present detection skipped: target walk failed ({detail})"
            )?,
            _ => writeln!(w, "already-present detection skipped")?,
        }
    }
    Ok(())
}

fn render_explain_section(w: &mut dyn Write, results: &[PinVerdict]) -> CliResult<()> {
    let any_refs = results.iter().any(|r| !r.tracked_ref_details.is_empty());
    let any_deltas = results.iter().any(|r| !r.source_delta_details.is_empty());
    if !any_refs && !any_deltas {
        return Ok(());
    }
    if any_refs {
        writeln!(w)?;
        writeln!(w, "tracked call sites per pin:")?;
        for r in results {
            if r.tracked_ref_details.is_empty() {
                continue;
            }
            writeln!(w, "  {} @ {}", r.pin.project, r.pin.tag)?;
            for sym in &r.tracked_ref_details {
                match &sym.kind {
                    SymbolKind::Function { mfa } => writeln!(w, "    {mfa}")?,
                    other => writeln!(w, "    {other:?}")?,
                }
            }
        }
    }
    if any_deltas {
        writeln!(w)?;
        writeln!(w, "source vs target spec drift per pin:")?;
        for r in results {
            if r.source_delta_details.is_empty() {
                continue;
            }
            writeln!(w, "  {} @ {}", r.pin.project, r.pin.tag)?;
            for d in &r.source_delta_details {
                writeln!(w, "    {}:{}/{}", d.module, d.function, d.arity)?;
                writeln!(w, "      source: {}", d.source_spec)?;
                writeln!(w, "      target: {}", d.target_spec)?;
            }
        }
    }
    Ok(())
}

fn render_untracked_section(
    w: &mut dyn Write,
    diagnostics: &Diagnostics,
    known_projects: &[ProjectName],
    show_otp: bool,
) -> CliResult<()> {
    let call_rows: Vec<(&ModuleName, usize, &'static str, String)> = diagnostics
        .untracked_calls
        .iter()
        .filter_map(|(module, count)| {
            let otp = is_otp_module(module);
            if otp && !show_otp {
                return None;
            }
            let (kind, hint) = annotate(module, otp, known_projects);
            Some((module, *count, kind, hint))
        })
        .collect();
    if !call_rows.is_empty() {
        writeln!(w)?;
        writeln!(
            w,
            "Untracked module calls (informational, not a verdict input):"
        )?;
        for (module, count, kind, hint) in call_rows {
            let plural = plural(count);
            writeln!(
                w,
                "  {:<40} {} call{} {}",
                module,
                count,
                plural,
                format_annotation(kind, &hint),
            )?;
        }
    }
    if !diagnostics.untracked_records.is_empty() {
        writeln!(w)?;
        writeln!(w, "Untracked records (informational, not a verdict input):")?;
        for (record, count) in &diagnostics.untracked_records {
            let plural = plural(*count);
            writeln!(w, "  #{record:<39} {count} reference{plural}")?;
        }
    }
    if !diagnostics.context_refs_missing.is_empty() {
        writeln!(w)?;
        writeln!(
            w,
            "Unresolved context-line references (pre-existing target facts, not a verdict input):"
        )?;
        for (module, count) in &diagnostics.context_refs_missing {
            let plural = plural(*count);
            writeln!(w, "  {module:<40} {count} reference{plural}")?;
        }
    }
    if !diagnostics.unanalyzed.is_empty() {
        writeln!(w)?;
        writeln!(
            w,
            "Unanalyzed dynamic calls (informational, not a verdict input):"
        )?;
        if diagnostics.unanalyzed.apply > 0 {
            writeln!(
                w,
                "  {:<40} {} (apply, spawn, spawn_link, spawn_monitor, spawn_opt, hibernate)",
                "apply-family BIFs", diagnostics.unanalyzed.apply,
            )?;
        }
        if diagnostics.unanalyzed.variable_dispatch > 0 {
            writeln!(
                w,
                "  {:<40} {} (Mod:fun(...), mod:F(...), Mod:F(...))",
                "variable-dispatch calls", diagnostics.unanalyzed.variable_dispatch,
            )?;
        }
    }
    Ok(())
}

fn annotate(
    module: &ModuleName,
    is_otp: bool,
    known_projects: &[ProjectName],
) -> (&'static str, String) {
    if is_otp {
        return ("OTP stdlib", String::new());
    }
    let name = module.as_str();
    let candidate = name
        .split_once('_')
        .map(|(prefix, _)| prefix)
        .unwrap_or(name);
    if known_projects.iter().any(|p| p.as_str() == candidate) {
        return ("tracked project, unscoped call", candidate.to_owned());
    }
    ("untracked project?", candidate.to_owned())
}

fn format_annotation(kind: &str, hint: &str) -> String {
    if hint.is_empty() {
        format!("({kind})")
    } else {
        format!("({kind}: {hint})")
    }
}

fn read_commits_file(path: &Path) -> CliResult<Vec<(usize, CommitShaPrefix)>> {
    let raw = read_text_or_stdin(path)?;
    let raw = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let mut out = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for (idx, raw_line) in raw.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let token = match trimmed.split_once('#') {
            Some((before, _)) => before.trim(),
            None => trimmed,
        };
        if token.is_empty() {
            continue;
        }
        match token.parse::<CommitShaPrefix>() {
            Ok(prefix) => out.push((line_no, prefix)),
            Err(e) => errors.push(format!("line {line_no}: {e}")),
        }
    }
    if !errors.is_empty() {
        let detail = errors.join("\n  ");
        return Err(CliError::InvalidInput(format!(
            "invalid commits file {}:\n  {detail}",
            path.display()
        )));
    }
    Ok(out)
}

/// MFA references from the cuttlefish `.schema`, `.snippets`, and
/// `.partial` files a patch touches, scoped to the lines the patch adds
/// or keeps as context. The parser locates each `fun(...) -> ... end`
/// body in the full file, so references outside a fun body (config keys,
/// docstrings) are not picked up.
fn cuttlefish_references(files: &[PatchedFile], source_files: &FileMap) -> Vec<SymbolRef> {
    let mut out: Vec<SymbolRef> = Vec::new();
    for file in files {
        if file.language != SourceKind::CuttlefishSchema {
            continue;
        }
        let Some(path) = file.new_path.as_deref() else {
            continue;
        };
        let Some(content) = source_files.get(path) else {
            continue;
        };
        let Ok(fragments) = parse_schema(content, path) else {
            continue;
        };
        let origins = touched_line_origins(&file.hunks);
        for fragment in &fragments {
            for reference in extract_references(fragment) {
                if let Some(&origin) = origins.get(&reference.line) {
                    out.push(reference.symbol.with_origin(origin));
                }
            }
        }
    }
    out
}

/// C6 foundation: mapping fragments whose span intersects an added
/// region of the diff, reduced to the plain values
/// `backhopper_core::compat::cuttlefish_features` compares. Span
/// intersection rather than start-line membership, so adding
/// `{alias, ...}` to an existing mapping whose opening line sits in
/// context still counts as introduced.
fn collect_introduced_mappings(
    files: &[PatchedFile],
    read_source: &dyn Fn(&Path) -> Option<String>,
) -> Vec<IntroducedMapping> {
    let mut out = Vec::new();
    for file in files {
        if file.language != SourceKind::CuttlefishSchema {
            continue;
        }
        let Some(path) = file.new_path.as_deref() else {
            continue;
        };
        let Some(content) = read_source(path) else {
            continue;
        };
        let Ok(fragments) = parse_schema(&content, path) else {
            continue;
        };
        let added = added_line_numbers(&file.hunks);
        for fragment in fragments {
            if fragment.kind != FragmentKind::Mapping {
                continue;
            }
            if added
                .range(fragment.start_line..=fragment.end_line)
                .next()
                .is_none()
            {
                continue;
            }
            let Some(schema_path) = path.to_str().and_then(|s| RelativePath::new(s).ok()) else {
                continue;
            };
            out.push(IntroducedMapping {
                schema_path,
                conf_key: fragment.key,
                mapping_target: fragment.mapping_target,
                attr_names: fragment.attr_names,
            });
        }
    }
    out
}

/// Every new-file line number a hunk adds, dropping context and
/// removed lines: the added regions a fragment's span must intersect
/// to count as introduced.
fn added_line_numbers(hunks: &[Hunk]) -> BTreeSet<usize> {
    let mut set = BTreeSet::new();
    for hunk in hunks {
        let mut line = hunk.new_start;
        for hunk_line in &hunk.lines {
            match hunk_line {
                HunkLine::Added(_) => {
                    set.insert(line);
                    line += 1;
                }
                HunkLine::Context(_) => line += 1,
                HunkLine::Removed(_) => {}
            }
        }
    }
    set
}

/// Each new-file line a hunk adds or keeps as context, mapped to its
/// origin. Removed lines consume no new-file line.
fn touched_line_origins(hunks: &[Hunk]) -> BTreeMap<usize, RefOrigin> {
    let mut out = BTreeMap::new();
    for hunk in hunks {
        let mut line = hunk.new_start;
        for hunk_line in &hunk.lines {
            match hunk_line {
                HunkLine::Added(_) => {
                    out.insert(line, RefOrigin::Added);
                    line += 1;
                }
                HunkLine::Context(_) => {
                    out.insert(line, RefOrigin::Context);
                    line += 1;
                }
                HunkLine::Removed(_) => {}
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn evaluate_one(
    cfg: &Config,
    cache: &SnapshotCache<'_>,
    bytes: &[u8],
    pins: &[Pin],
    pin_specs: &[PinSpec],
    source_pins: &[Option<Pin>],
    source_files: &FileMap,
    self_repo: Option<&Path>,
) -> CliResult<SeriesEvaluation> {
    let patch = Patch::parse(bytes)?;
    // patch-pure, so it may join the cached evaluation; assessed post-cache
    let pin_bumps = detect_pin_bumps(patch.files());
    let touched_paths: Vec<PathBuf> = patch
        .files()
        .iter()
        .filter_map(|f| f.new_path.clone().or_else(|| f.old_path.clone()))
        .collect();
    let mut macros_by_path: BTreeMap<PathBuf, MacroTable> = BTreeMap::new();
    for path in &touched_paths {
        if let Some(body) = source_files.get(path) {
            macros_by_path.insert(path.clone(), build_macro_table(body, path, source_files));
        }
    }
    let schema_refs = cuttlefish_references(patch.files(), source_files);
    let mappings = collect_introduced_mappings(patch.files(), &|p: &Path| {
        source_files.get(p).map(str::to_owned)
    });
    let analyzed = patch
        .analyze_with_macros(&macros_by_path)
        .with_extra_references(schema_refs);
    let mut touched_kinds = TouchedKinds::from_paths(&touched_paths);
    touched_kinds.only_test_visibility = analyzed.is_only_test_visibility_change();
    let sibling_projects: Vec<&Project> = cfg.projects.iter().collect();
    let mut contexts = Vec::with_capacity(pins.len());
    let mut routings: Vec<PathRouting> = Vec::with_capacity(pins.len());
    for (idx, pin) in pins.iter().enumerate() {
        let project = cfg.project(&pin.project)?;
        routings.push(classify_paths_for_pin(
            &touched_paths,
            project,
            &sibling_projects,
        ));
        let snap_arc = cache.get(&pin.project, &pin.tag)?;
        let scope = build_pin_scope(project, &snap_arc);
        let pin_self_override = pin_specs
            .get(idx)
            .and_then(PinSpec::as_self_pin)
            .and_then(|p| p.repo_dir_path);
        let files = build_pin_files(
            project,
            pin,
            &scope,
            &touched_paths,
            self_repo,
            pin_self_override,
        )?;
        let mut ctx = EvaluationContext::new(pin.clone(), Arc::clone(&snap_arc), scope)
            .with_files(files)
            .with_family_defaults(project.family.defaults());
        if let Some(Some(source_pin)) = source_pins.get(idx) {
            let source_snap_arc = cache.get(&source_pin.project, &source_pin.tag)?;
            ctx = ctx.with_source_snapshot(source_snap_arc);
        }
        contexts.push(ctx);
    }
    let mut eval = analyzed.evaluate_series(&contexts);
    if touched_kinds.erl > 0 || touched_kinds.hrl > 0 {
        touched_kinds.only_self_surface = is_self_only_evaluation(cfg, &eval.verdict.results);
    }
    let routed: Vec<RoutedPinVerdict> = eval
        .verdict
        .results
        .into_iter()
        .zip(routings)
        .map(|(pv, routing)| route_pin_verdict(pv.with_touched(touched_kinds), &routing))
        .collect();
    eval.verdict = SeriesVerdict::from_routed(routed).promote_inapplicable();
    eval.diagnostics.unattributed_paths =
        tally_unattributed_paths(&touched_paths, &sibling_projects);
    eval.diagnostics.pin_bumps = pin_bumps;
    // C6.2: series-level, merges through the override-Inapplicable arm
    // (doc 025 §7.2a) so a schema-only patch's finding is never swallowed.
    let cuttlefish_pin_version = pins
        .iter()
        .find(|p| p.project.as_str() == "cuttlefish")
        .map(|p| p.tag.as_str().to_owned());
    let feature_reasons =
        check_schema_feature_unsupported(&mappings, cuttlefish_pin_version.as_deref());
    target_repo::merge_reasons_overriding_inapplicable(feature_reasons, &mut eval);
    Ok(eval)
}

/// Records which family-declared detectors this round could not run,
/// and why: silence must be distinguishable from absence of findings
/// (doc 025 §7.1b). Gated on the family actually declaring the
/// relevant vocabulary, so a generic project's runs carry an empty
/// list.
fn populate_dormant_detectors(
    cfg: &Config,
    pins: &[Pin],
    source_pins: &[Option<Pin>],
    has_target_context: bool,
    evaluation: &mut SeriesEvaluation,
) {
    let declares_option_types = pins.iter().any(|p| {
        cfg.project(&p.project)
            .is_ok_and(|proj| !proj.family.defaults().option_types.is_empty())
    });
    let declares_suite_registration = pins.iter().any(|p| {
        cfg.project(&p.project)
            .is_ok_and(|proj| proj.family.defaults().suite_registration.is_some())
    });
    let declares_schema_family = pins.iter().any(|p| {
        cfg.project(&p.project)
            .is_ok_and(|proj| proj.family == backhopper_core::config::ProjectFamily::Rabbitmq)
    });
    let has_source_pin = source_pins.iter().any(Option::is_some);
    let has_cuttlefish_pin = pins.iter().any(|p| p.project.as_str() == "cuttlefish");

    let mut dormant = Vec::new();
    if declares_option_types && !has_source_pin {
        dormant.push(DormantDetector {
            detector: DetectorName::OptionKeyDrift,
            missing_input: MissingInput::SourcePin,
        });
    }
    if !has_target_context {
        dormant.push(DormantDetector {
            detector: DetectorName::MacroUndefinedOnTarget,
            missing_input: MissingInput::TargetRepoDirPath,
        });
        if declares_suite_registration {
            dormant.push(DormantDetector {
                detector: DetectorName::SuiteNotRegisteredForCt,
                missing_input: MissingInput::TargetRepoDirPath,
            });
        }
        if declares_schema_family {
            dormant.push(DormantDetector {
                detector: DetectorName::SchemaKeyReaderMissing,
                missing_input: MissingInput::TargetRepoDirPath,
            });
        }
    }
    if declares_schema_family && !has_cuttlefish_pin {
        dormant.push(DormantDetector {
            detector: DetectorName::SchemaFeatureUnsupportedOnPin,
            missing_input: MissingInput::CuttlefishPin,
        });
    }
    evaluation.diagnostics.dormant_detectors = dormant;
}

/// Touched paths no configured project owns, keyed by their first two
/// path components. The supporting detail behind `Inapplicable { Untracked }`.
fn tally_unattributed_paths(touched: &[PathBuf], projects: &[&Project]) -> BTreeMap<String, usize> {
    let mut out: BTreeMap<String, usize> = BTreeMap::new();
    for path in touched {
        if projects.iter().any(|p| project_owns_path(p, path)) {
            continue;
        }
        let prefix: Vec<_> = path.iter().take(2).map(|c| c.to_string_lossy()).collect();
        *out.entry(prefix.join("/")).or_insert(0) += 1;
    }
    out
}

/// True when there's at least one self-pin in the series and every
/// non-self pin saw zero in-scope references. The caller already
/// gated on "Erlang surface was touched" via `TouchedKinds::erl` or
/// `TouchedKinds::hrl`.
fn is_self_only_evaluation(cfg: &Config, results: &[PinVerdict]) -> bool {
    let mut saw_self = false;
    for pv in results {
        let Ok(project) = cfg.project(&pv.pin.project) else {
            return false;
        };
        if project.is_self() {
            saw_self = true;
        } else if pv.tracked_refs > 0 {
            return false;
        }
    }
    saw_self
}

fn promote_self_missing_to_prereq(
    evaluation: &mut SeriesEvaluation,
    cfg: &Config,
    pin_specs: &[PinSpec],
    self_repo: Option<&Path>,
    suggest_prereqs: bool,
) {
    let self_project_name: Option<&ProjectName> = pin_specs
        .iter()
        .find_map(|s| if s.is_self() { Some(s.project()) } else { None });
    let Some(self_name) = self_project_name else {
        return;
    };
    let Some(self_branch_label) = pin_specs.iter().find_map(|s| match s {
        PinSpec::SelfRef { git_ref, .. } => Some(git_ref.clone()),
        _ => None,
    }) else {
        return;
    };
    let new_results: Vec<PinVerdict> = mem::take(&mut evaluation.verdict.results)
        .into_iter()
        .map(|pv| {
            if &pv.pin.project != self_name {
                return pv;
            }
            let has_missing_symbol = pv
                .verdict
                .reasons()
                .iter()
                .any(|r| matches!(r, Reason::MissingSymbol { .. }));
            if !has_missing_symbol {
                return pv;
            }
            let reasons: Vec<Reason> = pv
                .verdict
                .reasons()
                .iter()
                .map(|r| match r {
                    Reason::MissingSymbol { symbol, .. } => Reason::MissingPrereq {
                        symbol: symbol.clone(),
                        self_branch: self_branch_label.clone(),
                        suggested_source_for_prereq: if suggest_prereqs {
                            suggest_prereq_sha(symbol, cfg, self_repo)
                        } else {
                            None
                        },
                    },
                    other => other.clone(),
                })
                .collect();
            PinVerdict {
                verdict: Verdict::from_reasons(reasons),
                ..pv
            }
        })
        .collect();
    evaluation.verdict = SeriesVerdict::from_results(new_results);
}

// shells out to git log -S: gix lacks a pickaxe walker today
#[allow(clippy::disallowed_methods)]
fn suggest_prereq_sha(
    symbol: &SymbolRef,
    _cfg: &Config,
    self_repo: Option<&Path>,
) -> Option<CommitSha> {
    let repo = self_repo?;
    let name = match &symbol.kind {
        SymbolKind::Function { mfa } => mfa.function.as_str().to_owned(),
        _ => return None,
    };
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["log", "-S", &name, "--format=%H", "--max-count=1"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    if sha.is_empty() {
        return None;
    }
    CommitSha::new(sha).ok()
}

fn resolve_all_pin_specs(
    args: &GlobalArgs,
    cfg: &Config,
    store: &SnapshotStore<ReadOnly>,
    specs: &[PinSpec],
    self_repo: Option<&Path>,
) -> CliResult<Vec<Pin>> {
    let mut pins = Vec::with_capacity(specs.len());
    for spec in specs {
        if let Some(self_pin) = spec.as_self_pin() {
            let pin = resolve_self_pin(self_repo, self_pin)?;
            let project = cfg.project(spec.project())?;
            ensure_self_snapshot_present(args, cfg, store, project, self_pin, self_repo, &pin)?;
            pins.push(pin);
        } else {
            pins.push(spec.resolve(store)?);
        }
    }
    Ok(pins)
}

fn resolve_source_pins(
    cfg: &Config,
    store: &SnapshotStore<ReadOnly>,
    target_pins: &[Pin],
    target: &PinSelector,
    source: &SourcePinArgs,
) -> CliResult<Vec<Option<Pin>>> {
    if source.source_tag.is_none() && source.source_series.is_none() {
        return Ok(vec![None; target_pins.len()]);
    }
    if source.source_tag.is_some() && source.source_series.is_some() {
        return Err(CliError::InvalidInput(
            "specify either --source-tag or --source-series, not both".into(),
        ));
    }
    match (target, &source.source_tag, &source.source_series) {
        (PinSelector::Pin { project, .. }, Some(src_tag), None) => {
            Ok(vec![Some(Pin::new(project.clone(), src_tag.clone()))])
        }
        (PinSelector::Series(_), None, Some(src_series_name)) => {
            let src_series = cfg.series_by_name(src_series_name)?;
            let src_pins = pin::resolve_all(&src_series.pins, store)?;
            let mut queues: BTreeMap<ProjectName, VecDeque<Pin>> = BTreeMap::new();
            for sp in src_pins {
                queues.entry(sp.project.clone()).or_default().push_back(sp);
            }
            let mut out = Vec::with_capacity(target_pins.len());
            for target_pin in target_pins {
                let mapped = queues
                    .get_mut(&target_pin.project)
                    .and_then(|v| v.pop_front());
                out.push(mapped);
            }
            Ok(out)
        }
        _ => Err(CliError::InvalidInput(
            "--source-tag pairs with --project + --tag; --source-series pairs with --series".into(),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_batch(
    args: &GlobalArgs,
    cfg: &Config,
    series_names: &[SeriesName],
    repo: &Path,
    commits_file_path: &Path,
    source: &SourcePinArgs,
    target: &TargetRepoArgs,
    diagnostics: CheckFlags,
) -> CliResult<CommandOutcome> {
    reject_terse(diagnostics, "check batch")?;
    let store = open_store_read(args, cfg)?;
    let entries = read_commits_file(commits_file_path)?;
    if entries.is_empty() {
        return Err(CliError::InvalidInput(
            "no commits supplied (empty file or stdin)".into(),
        ));
    }
    let outcome = evaluate_batch(
        args,
        cfg,
        &store,
        series_names,
        repo,
        &entries,
        source,
        target,
        diagnostics,
    )?;
    let git_repo = GitRepo::open(repo.to_path_buf())?;
    let payload = BatchPayload {
        queried_against: outcome.queried,
        results: outcome.results,
        self_projects: Some(self_project_names(cfg)),
        resolver_coverage: Some(ResolverCoverage::current()),
        fingerprint_version: Some(FINGERPRINT_VERSION),
    };
    let worst_exit = CommandOutcome::from_success(outcome.worst_exit == 0);
    if let Some(summary_fmt) = SummaryFormatter::from_cli(args.formatter) {
        let rows = batch_summary_rows(cfg, &git_repo, &payload.results);
        emit_rows(summary_fmt, &rows)?;
        return Ok(worst_exit);
    }
    let ctx = OutputContext::new(args.formatter, "check batch");
    let self_projects = self_project_names(cfg);
    let known_projects: Vec<ProjectName> = cfg.projects.iter().map(|p| p.name.clone()).collect();
    render_with_exit(&ctx, &payload, worst_exit, |w| {
        render_batch_text(
            w,
            &payload.results,
            diagnostics,
            &self_projects,
            &known_projects,
        )
    })
}

/// What one batch evaluation produced, before any rendering.
struct BatchOutcome {
    queried: Vec<BatchQuery>,
    results: Vec<BatchResult>,
    worst_exit: i32,
}

/// The batch evaluation core, target-parameterized so `check cascade`
/// can run it once per leg.
#[allow(clippy::too_many_arguments)]
fn evaluate_batch(
    args: &GlobalArgs,
    cfg: &Config,
    store: &SnapshotStore<ReadOnly>,
    series_names: &[SeriesName],
    repo: &Path,
    entries: &[(usize, CommitShaPrefix)],
    source: &SourcePinArgs,
    target: &TargetRepoArgs,
    diagnostics: CheckFlags,
) -> CliResult<BatchOutcome> {
    let target_ctx = target_repo::build_context(target, &cfg.path_translations, Some(repo))?;
    let git_repo = GitRepo::open(repo.to_path_buf())?;
    let probe = AlreadyPresentProbe::maybe_open(target_ctx.as_ref(), Some(repo));
    let dep_pin_probe = DepPinProbe::maybe_open(target_ctx.as_ref(), Some(repo));
    let plan = BatchPlan::resolve(&git_repo, repo, entries)?;
    let resolved_series = resolve_series_set(args, cfg, store, series_names, repo, diagnostics)?;
    let queried = batch_queries(&resolved_series);
    let pair_count = plan.len() * resolved_series.len();
    let mut reporter = select_batch_reporter(args);
    reporter.start(pair_count, "evaluating commits");
    let mut results: Vec<BatchResult> = Vec::with_capacity(pair_count);
    let mut worst_exit: i32 = 0;
    let mut current: usize = 0;
    let cache = SnapshotCache::new(store);
    let mut availability = AvailabilityProbe::new(cfg, store, &cache);
    let bump_assessor = PinBumpAssessor::new(cfg, store);
    let mut bump_generator = BumpSnapshotGenerator::new(args, cfg);
    let session = CacheSession::open(args, cfg, diagnostics.no_cache, false);
    // Source pins depend only on the series, never on the commit.
    let mut source_pins_by_series = Vec::with_capacity(resolved_series.len());
    for series in &resolved_series {
        source_pins_by_series.push(resolve_source_pins(
            cfg,
            store,
            &series.pins,
            &PinSelector::Series(series.name.clone()),
            source,
        )?);
    }
    // Snapshot-covered modules also depend only on the series.
    let mut covered_modules_by_series = Vec::with_capacity(resolved_series.len());
    for series in &resolved_series {
        covered_modules_by_series.push(if target_ctx.is_some() {
            covered_module_set(&cache, &series.pins)?
        } else {
            BTreeSet::new()
        });
    }
    for planned in plan.commits() {
        // resolved lazily: only a miss pays for the diff, the macro environment, or the file map
        let mut input: Option<ResolvedPatchInput> = None;
        let mut source_files: Option<FileMap> = None;
        let mut macro_env: Option<MacroEnv> = None;
        let merge_marker = if planned.parents.len() > 1 {
            " (merge)"
        } else {
            ""
        };
        for ((series, source_pins), covered) in resolved_series
            .iter()
            .zip(&source_pins_by_series)
            .zip(&covered_modules_by_series)
        {
            let item_label = format!("{} @ {}{merge_marker}", planned.sha, series.name);
            let key = session.check_key(
                cfg,
                store,
                &planned.sha,
                Some(&series.name),
                &series.pins,
                &series.pin_specs,
                source_pins,
                target_ctx.as_ref(),
            );
            let lookup = session.lookup(key);
            if !matches!(lookup, SessionLookup::Hit(_)) && input.is_none() {
                input = Some(ResolvedPatchInput::from_parents(
                    &git_repo,
                    &planned.sha,
                    &planned.parents,
                    MergePolicy::FirstParentDiff,
                    PrCommitPolicy::Collect,
                )?);
            }
            let evaluate = |source_files: &mut Option<FileMap>| -> CliResult<SeriesEvaluation> {
                let input = input.as_ref().expect("resolved before any evaluation");
                if source_files.is_none() {
                    *source_files = Some(input.load_source_files(&git_repo)?);
                }
                let files = source_files.as_ref().expect("loaded above");
                let mut evaluation = evaluate_one(
                    cfg,
                    &cache,
                    &input.bytes,
                    &series.pins,
                    &series.pin_specs,
                    source_pins,
                    files,
                    Some(repo),
                )?;
                evaluation.pr_commits.clone_from(&input.pr_commits);
                if let Some(target_ctx) = &target_ctx {
                    apply_target_context(
                        cfg,
                        target_ctx,
                        &input.bytes,
                        covered,
                        Some(repo),
                        target_repo::PostImage::AtCommit {
                            repo: &git_repo,
                            sha: &input.sha,
                        },
                        &mut evaluation,
                    )?;
                    if let Some(probe) = &probe {
                        probe.apply(&planned.sha, &input.bytes, &mut evaluation);
                    }
                    if let Some(probe) = &dep_pin_probe {
                        probe.apply(&planned.sha, &mut evaluation);
                    }
                }
                populate_dormant_detectors(
                    cfg,
                    &series.pins,
                    source_pins,
                    target_ctx.is_some(),
                    &mut evaluation,
                );
                Ok(evaluation)
            };
            // captured per outcome: a hit reads it from the entry, a miss computes it before storing
            let (mut evaluation, verdict_fingerprint) = match lookup {
                SessionLookup::Hit(cached) => (*cached.evaluation, cached.fingerprint),
                SessionLookup::Bypassed => (evaluate(&mut source_files)?, None),
                SessionLookup::Miss(miss) => {
                    let resolved = input.as_ref().expect("resolved on the miss path");
                    if macro_env.is_none() {
                        macro_env = Some(commit_macro_env(
                            repo,
                            &resolved.diff_base,
                            &resolved.bytes,
                        )?);
                    }
                    let env = macro_env.as_ref().expect("computed above");
                    match session.consult_content(*miss, patch_hash_for_key(&resolved.bytes), env) {
                        CacheLookupOutcome::Hit(cached) => (*cached.evaluation, cached.fingerprint),
                        CacheLookupOutcome::Miss(slot) => {
                            let fingerprint = slot.fingerprint().cloned();
                            let evaluation = evaluate(&mut source_files)?;
                            slot.store(&evaluation);
                            (evaluation, fingerprint)
                        }
                    }
                }
            };
            availability.apply(&mut evaluation);
            if diagnostics.auto_generate {
                bump_generator.apply(store, &evaluation);
            }
            bump_assessor.apply(&mut evaluation);
            current += 1;
            reporter.progress(current, pair_count, &item_label);
            worst_exit = worst_exit.max(evaluation.worst_exit_code());
            let (apply, target_findings) = evaluation
                .target
                .into_axis()
                .map(|axis| (axis.apply, axis.findings))
                .unzip();
            results.push(BatchResult {
                commit: planned.sha.clone(),
                series: series.name.clone(),
                pr_commits: evaluation.pr_commits.clone(),
                verdict: evaluation.verdict,
                diagnostics: evaluation.diagnostics,
                patch_facts: evaluation.patch_facts,
                touched_paths: evaluation.touched_paths,
                parent_count: NonZeroU32::new(planned.parents.len() as u32),
                verdict_fingerprint,
                apply,
                target_findings,
            });
        }
    }
    reporter.finish(pair_count);
    session.report();
    Ok(BatchOutcome {
        queried,
        results,
        worst_exit,
    })
}

/// One evaluated cascade leg: the series, the checkout that served as
/// its target, and the leg's whole batch payload. `exit_code` is the
/// value the leg would have exited with alone; clearance itself stays
/// derive-on-read, never serialized.
#[derive(Debug, Serialize)]
struct CascadeLeg {
    series: SeriesName,
    target_repo_dir_path: PathBuf,
    target_ref: String,
    exit_code: i32,
    batch: BatchPayload,
}

#[derive(Debug, Serialize)]
struct CascadePayload {
    legs: Vec<CascadeLeg>,
}

#[allow(clippy::too_many_arguments)]
fn run_cascade(
    args: &GlobalArgs,
    cfg: &Config,
    series_names: &[SeriesName],
    repo: &Path,
    commits_file_path: &Path,
    source: &SourcePinArgs,
    diagnostics: CheckFlags,
) -> CliResult<CommandOutcome> {
    reject_terse(diagnostics, "check cascade")?;
    // Config errors surface by name before any evaluation starts.
    let mut seen: BTreeSet<&SeriesName> = BTreeSet::new();
    for name in series_names {
        if !seen.insert(name) {
            return Err(CliError::InvalidInput(format!(
                "series {name} appears more than once in --series"
            )));
        }
    }
    let mut leg_targets = Vec::with_capacity(series_names.len());
    for name in series_names {
        let series = cfg.series_by_name(name)?;
        let Some(dir) = &series.target_repo_dir_path else {
            return Err(CliError::InvalidInput(format!(
                "series {name} has no target_repo_dir_path in the config; every cascade leg needs one"
            )));
        };
        let target_ref = series
            .target_ref
            .clone()
            .unwrap_or_else(|| DEFAULT_TARGET_REF.to_owned());
        leg_targets.push((name.clone(), dir.clone(), target_ref));
    }
    let store = open_store_read(args, cfg)?;
    let entries = read_commits_file(commits_file_path)?;
    if entries.is_empty() {
        return Err(CliError::InvalidInput(
            "no commits supplied (empty file or stdin)".into(),
        ));
    }
    let mut legs = Vec::with_capacity(leg_targets.len());
    let mut worst_exit: i32 = 0;
    for (name, dir, target_ref) in leg_targets {
        let target = TargetRepoArgs {
            target_repo_dir_path: Some(dir.clone()),
            target_ref: target_ref.clone(),
            path_translations_file_path: None,
            target_walk_limit: DEFAULT_TARGET_WALK_LIMIT,
            skip_already_present: false,
        };
        let outcome = evaluate_batch(
            args,
            cfg,
            &store,
            std::slice::from_ref(&name),
            repo,
            &entries,
            source,
            &target,
            diagnostics,
        )?;
        worst_exit = worst_exit.max(outcome.worst_exit);
        legs.push(CascadeLeg {
            series: name,
            target_repo_dir_path: dir,
            target_ref,
            exit_code: outcome.worst_exit,
            batch: BatchPayload {
                queried_against: outcome.queried,
                results: outcome.results,
                self_projects: Some(self_project_names(cfg)),
                resolver_coverage: Some(ResolverCoverage::current()),
                fingerprint_version: Some(FINGERPRINT_VERSION),
            },
        });
    }
    let payload = CascadePayload { legs };
    let self_projects = self_project_names(cfg);
    let subjects = cascade_subjects(&payload, repo);
    let ctx = OutputContext::new(args.formatter, "check cascade");
    render_with_exit(
        &ctx,
        &payload,
        CommandOutcome::from_success(worst_exit == 0),
        |w| render_cascade_text(w, &payload, &self_projects, &subjects),
    )
}

/// Commit subjects for the matrix, one lookup per distinct SHA.
fn cascade_subjects(payload: &CascadePayload, repo: &Path) -> BTreeMap<CommitSha, String> {
    let cache = SubjectCache::open(Some(repo));
    let mut out = BTreeMap::new();
    for leg in &payload.legs {
        for row in &leg.batch.results {
            out.entry(row.commit.clone())
                .or_insert_with(|| cache.subject(&row.commit));
        }
    }
    out
}

/// One matrix (rows in commit order, one verdict column per leg), then
/// one block per leg: the clearance line and the leg's aggregated
/// shape and macro tallies.
fn render_cascade_text(
    w: &mut dyn Write,
    payload: &CascadePayload,
    self_projects: &BTreeSet<ProjectName>,
    subjects: &BTreeMap<CommitSha, String>,
) -> CliResult<()> {
    let Some(first) = payload.legs.first() else {
        return Ok(());
    };
    let shas: Vec<&CommitSha> = first.batch.results.iter().map(|r| &r.commit).collect();
    let mut cells: BTreeMap<(&CommitSha, &SeriesName), String> = BTreeMap::new();
    let mut any_conflict = false;
    let mut any_finding = false;
    for leg in &payload.legs {
        for row in &leg.batch.results {
            let conflicted = row.apply.as_ref().is_some_and(ApplyForecast::has_conflict);
            any_conflict |= conflicted;
            let has_findings = row.target_findings.as_ref().is_some_and(|t| !t.is_empty());
            any_finding |= has_findings;
            // trailing markers keep both target axes visible beside the verdict without widening the matrix
            let marker = match (conflicted, has_findings) {
                (true, true) => "*!",
                (true, false) => "*",
                (false, true) => "!",
                (false, false) => "",
            };
            let verdict = SeriesEvaluationView::new(&row.verdict, &row.diagnostics).worst_verdict();
            cells.insert(
                (&row.commit, &leg.series),
                format!("{}{marker}", summary_cell(verdict)),
            );
        }
    }
    let subject_width = shas
        .iter()
        .map(|sha| subjects.get(*sha).map_or(0, |s| s.len()))
        .max()
        .unwrap_or(0)
        .clamp(7, 60);
    let col_widths: Vec<usize> = payload
        .legs
        .iter()
        .map(|l| l.series.as_str().len().max("requires_adaptation*!".len()))
        .collect();
    write!(w, "{:<12} {:<subject_width$}", "sha", "subject")?;
    for (leg, width) in payload.legs.iter().zip(&col_widths) {
        write!(w, " {:<width$}", leg.series.as_str(), width = *width)?;
    }
    writeln!(w)?;
    for sha in &shas {
        let short = &sha.as_str()[..10.min(sha.as_str().len())];
        let subject = subjects.get(*sha).map(String::as_str).unwrap_or("");
        let subject: String = subject.chars().take(subject_width).collect();
        write!(w, "{short:<12} {subject:<subject_width$}")?;
        for (leg, width) in payload.legs.iter().zip(&col_widths) {
            let cell = cells
                .get(&(*sha, &leg.series))
                .map(String::as_str)
                .unwrap_or("-");
            write!(w, " {cell:<width$}", width = *width)?;
        }
        writeln!(w)?;
    }
    if any_conflict {
        writeln!(w, "* apply conflict predicted on this leg")?;
    }
    if any_finding {
        writeln!(w, "! symbol findings on this leg")?;
    }
    for leg in &payload.legs {
        writeln!(w)?;
        writeln!(
            w,
            "leg {} ({} at {}):",
            leg.series,
            leg.target_repo_dir_path.display(),
            leg.target_ref
        )?;
        let clearance = RoundClearance::from_results(&leg.batch.results, self_projects);
        render_clearance(w, &clearance)?;
        let tallies = sum_leg_tallies(&leg.batch.results);
        render_shape_tally(w, "qualified calls", &tallies.qualified)?;
        render_shape_tally(w, "local calls", &tallies.local)?;
        render_macro_value_tally(w, &tallies.macros)?;
        render_indirect_tally(w, &tallies.indirect)?;
    }
    Ok(())
}

/// The worst verdict in a row's summary, as the matrix cell label.
fn summary_cell(verdict: AggregateVerdict) -> &'static str {
    // an empty batch row reads as inapplicable in the ledger
    match verdict {
        AggregateVerdict::Empty => "inapplicable",
        other => other.label(),
    }
}

/// Per-leg sums of the diagnostics tallies, one field per rendered line.
#[derive(Default)]
struct LegTallies {
    qualified: ShapeCheckTally,
    local: ShapeCheckTally,
    macros: MacroValueTally,
    indirect: IndirectCallTally,
}

fn sum_leg_tallies(results: &[BatchResult]) -> LegTallies {
    let mut t = LegTallies::default();
    for row in results {
        t.qualified
            .merge(row.diagnostics.qualified_call_shape_checks);
        t.local.merge(row.diagnostics.local_call_shape_checks);
        t.macros.merge(row.diagnostics.macro_value_checks);
        t.indirect.merge(row.diagnostics.indirect_call_checks);
    }
    t
}

/// One requested series with its resolved pins and original specs.
struct ResolvedSeries {
    name: SeriesName,
    pins: Vec<Pin>,
    pin_specs: Vec<PinSpec>,
}

/// Resolve and snapshot-check every requested series once, up front.
fn resolve_series_set(
    args: &GlobalArgs,
    cfg: &Config,
    store: &SnapshotStore<ReadOnly>,
    series_names: &[SeriesName],
    repo: &Path,
    diagnostics: CheckFlags,
) -> CliResult<Vec<ResolvedSeries>> {
    let mut resolved = Vec::with_capacity(series_names.len());
    for name in series_names {
        let s = cfg.series_by_name_with_coverage_check(name)?;
        let pins = resolve_all_pin_specs(args, cfg, store, &s.pins, Some(repo))?;
        warn_on_stale_extractors(&coverage_report(cfg, store, &pins));
        ensure_pin_snapshots_present(args, cfg, store, &pins, diagnostics.auto_generate)?;
        resolved.push(ResolvedSeries {
            name: name.clone(),
            pins,
            pin_specs: s.pins.clone(),
        });
    }
    Ok(resolved)
}

fn batch_queries(resolved_series: &[ResolvedSeries]) -> Vec<BatchQuery> {
    resolved_series
        .iter()
        .map(|s| BatchQuery {
            series: s.name.clone(),
            pins: s.pins.iter().map(PinPayload::from).collect(),
        })
        .collect()
}

/// One summary row per `(commit, series)` pair, with the commit
/// subject looked up once per distinct commit.
fn batch_summary_rows(cfg: &Config, repo: &GitRepo, results: &[BatchResult]) -> Vec<SummaryRow> {
    let self_projects = self_project_names(cfg);
    let mut subjects: BTreeMap<&CommitSha, String> = BTreeMap::new();
    results
        .iter()
        .map(|r| {
            let subject = subjects
                .entry(&r.commit)
                .or_insert_with(|| repo.commit_subject(&r.commit).unwrap_or_default())
                .clone();
            batch_result_to_summary_row(r, &self_projects, subject)
        })
        .collect()
}

fn reject_terse(diagnostics: CheckFlags, verb: &str) -> CliResult<()> {
    if diagnostics.terse {
        return Err(CliError::InvalidInput(format!(
            "--terse is not supported on `{verb}`; use `--formatter summary` for one JSON row per (commit, series) pair"
        )));
    }
    Ok(())
}

fn select_batch_reporter(args: &GlobalArgs) -> Box<dyn ProgressReporter> {
    let stdout_is_tty = io::stdout().is_terminal();
    let stderr_is_tty = io::stderr().is_terminal();
    let any_tty = stdout_is_tty || stderr_is_tty;
    if matches!(args.formatter, Formatter::Json) || args.quiet || !any_tty {
        Box::new(QuietReporter::new())
    } else if args.non_interactive || !stderr_is_tty {
        Box::new(NonInteractiveReporter::new())
    } else {
        Box::new(InteractiveReporter::new())
    }
}

pub fn render_batch_text(
    w: &mut dyn Write,
    results: &[BatchResult],
    flags: CheckFlags,
    self_projects: &BTreeSet<ProjectName>,
    known_projects: &[ProjectName],
) -> CliResult<()> {
    let clearance = RoundClearance::from_results(results, self_projects);
    render_clearance(w, &clearance)?;
    writeln!(w)?;
    let show_untracked = flags.show_untracked_calls || flags.show_otp_calls;
    for r in results {
        writeln!(
            w,
            "{}  {:<20} compatible={} requires_adaptation={} incompatible={} inapplicable={}",
            r.commit,
            r.series,
            r.verdict.summary.compatible,
            r.verdict.summary.requires_adaptation,
            r.verdict.summary.incompatible,
            r.verdict.summary.inapplicable,
        )?;
        let reasons = row_inapplicable_reasons(&r.verdict.results);
        if !reasons.is_empty() {
            writeln!(w, "  inapplicable: {}", reasons.join(", "))?;
        }
        if let Some(forecast) = &r.apply {
            let conflicts: Vec<String> = forecast
                .conflicts()
                .map(|(path, kind)| format!("{} ({})", path.as_str(), kind.label()))
                .collect();
            if !conflicts.is_empty() {
                writeln!(w, "  apply conflicts: {}", conflicts.join(", "))?;
            }
        }
        for reason in findings_the_pins_do_not_show(&r.verdict, r.target_findings.as_ref()) {
            writeln!(w, "  target finding: {}", reason_detail(reason))?;
        }
        // shown only when non-zero so a clean round's rows stay terse; it points at the rows behind the header total
        let tracked = non_self_tracked(&r.verdict.results, self_projects);
        if tracked > 0 {
            writeln!(w, "  tracked refs: {tracked} (see --explain)")?;
        }
        for b in &r.diagnostics.pin_bumps {
            writeln!(w, "  pin bump: {}", pin_bump_label(b))?;
        }
        render_unattributed_paths(w, &r.diagnostics)?;
        if show_untracked && !r.diagnostics.is_empty() {
            render_untracked_section(w, &r.diagnostics, known_projects, flags.show_otp_calls)?;
        }
        if flags.explain {
            render_explain_section(w, &r.verdict.results)?;
        }
    }
    Ok(())
}

/// Renders the round-level roll-up. The match enforces that a clean
/// round can only be reported through the `Clean` arm, which
/// states its negatives so a vacuous round proves it was checked.
pub fn render_clearance(w: &mut dyn Write, clearance: &RoundClearance) -> CliResult<()> {
    let f = clearance.facts();
    let exit = if f.exit_code == 0 {
        "OK"
    } else {
        "NEEDS_ATTENTION"
    };
    writeln!(
        w,
        "clearance: {} candidate{} \u{d7} {} series \u{b7} exit={exit}",
        f.candidates,
        plural(f.candidates),
        f.series,
    )?;
    writeln!(
        w,
        "  tracked dep surface : {} symbol{} referenced",
        f.tracked,
        plural(f.tracked as usize),
    )?;
    writeln!(
        w,
        "  verdicts            : compatible={} requires_adaptation={} incompatible={} inapplicable={}",
        f.verdicts.compatible,
        f.verdicts.requires_adaptation,
        f.verdicts.incompatible,
        f.verdicts.inapplicable,
    )?;
    if !f.reasons.is_empty() {
        let ranked: Vec<String> = f
            .reasons
            .ranked()
            .into_iter()
            .map(|(label, n)| format!("{n} {label}"))
            .collect();
        writeln!(w, "  inapplicable reasons: {}", ranked.join(", "))?;
    }
    render_bump_summary_line(w, &f.bumps)?;
    render_apply_rollup_line(w, &f.apply)?;
    render_target_rollup_line(w, &f.target)?;
    if f.suites.is_empty() {
        writeln!(w, "  suites worth running: (none)")?;
    } else {
        writeln!(w, "  suites worth running: {}", f.suites.join(", "))?;
    }
    writeln!(w)?;
    match clearance {
        RoundClearance::Clean(f) if f.apply.rows_with_forecast > 0 => writeln!(
            w,
            "no dependency-API risk found, no apply conflicts were predicted, \
             and no symbol findings were resolved on the target; both target \
             axes cover only analyzable files, so verify other files separately"
        )?,
        RoundClearance::Clean(_) => writeln!(
            w,
            "no dependency-API risk found: backhopper analyzes only Erlang, \
             Elixir, and dep-pin changes and does not model branch divergence, \
             so verify cherry-pick conflicts and any non-analyzable files separately"
        )?,
        RoundClearance::ZeroDomain(f) if f.apply.rows_with_forecast > 0 => writeln!(
            w,
            "all candidates are outside backhopper's dep and symbol scope, no \
             apply conflicts were predicted, and no symbol findings were \
             resolved on the assessed target"
        )?,
        RoundClearance::ZeroDomain(_) => writeln!(
            w,
            "all candidates are outside backhopper's dep and symbol scope; \
             this verdict does not bound round risk"
        )?,
        RoundClearance::Findings(_) => writeln!(
            w,
            "review the rows below: tracked-dep references, blocking verdicts, \
             snapshot-missing pin bumps, predicted apply conflicts, or symbol \
             findings on the target are present"
        )?,
    }
    Ok(())
}

fn render_apply_rollup_line(w: &mut dyn Write, apply: &ApplyRollup) -> CliResult<()> {
    if apply.rows_with_forecast == 0 {
        writeln!(
            w,
            "  apply forecast      : not evaluated (no --target-repo-dir-path)"
        )?;
        return Ok(());
    }
    if apply.conflicted_rows == 0 {
        let unassessed = if apply.unassessed_paths > 0 {
            format!(
                ", {} path{} unassessed",
                apply.unassessed_paths,
                plural(apply.unassessed_paths as usize)
            )
        } else {
            String::new()
        };
        writeln!(
            w,
            "  apply forecast      : clean across {} row{}{unassessed}",
            apply.rows_with_forecast,
            plural(apply.rows_with_forecast),
        )?;
        return Ok(());
    }
    let by_kind: Vec<String> = apply
        .by_kind
        .iter()
        .map(|(kind, n)| format!("{kind}={n}"))
        .collect();
    let verb = if apply.conflicted_rows == 1 {
        "conflicts"
    } else {
        "conflict"
    };
    writeln!(
        w,
        "  apply forecast      : {} row{} of {} {verb} on {} path{} ({})",
        apply.conflicted_rows,
        plural(apply.conflicted_rows),
        apply.rows_with_forecast,
        apply.conflicted_paths.len(),
        plural(apply.conflicted_paths.len()),
        by_kind.join(", "),
    )?;
    Ok(())
}

fn render_target_rollup_line(w: &mut dyn Write, target: &TargetFindingsRollup) -> CliResult<()> {
    if target.rows_with_findings == 0 {
        writeln!(
            w,
            "  target findings     : not evaluated (no --target-repo-dir-path)"
        )?;
        return Ok(());
    }
    if target.finding_rows == 0 {
        writeln!(
            w,
            "  target findings     : none ({} row{} assessed)",
            target.rows_with_findings,
            plural(target.rows_with_findings),
        )?;
        return Ok(());
    }
    let mut by_class: Vec<String> = target
        .by_class
        .iter()
        .map(|(class, n)| format!("{}={n}", class.label()))
        .collect();
    if target.unclassified > 0 {
        by_class.push(format!("unclassified={}", target.unclassified));
    }
    writeln!(
        w,
        "  target findings     : {} row{} of {} ({})",
        target.finding_rows,
        plural(target.finding_rows),
        target.rows_with_findings,
        by_class.join(", "),
    )?;
    Ok(())
}

fn render_bump_summary_line(w: &mut dyn Write, bumps: &BumpSummary) -> CliResult<()> {
    if bumps.is_empty() {
        writeln!(w, "  dep-pin bumps       : none")?;
        return Ok(());
    }
    let mut parts = Vec::new();
    if bumps.snapshot_present > 0 {
        parts.push(format!("{} snapshot present", bumps.snapshot_present));
    }
    if bumps.snapshot_missing > 0 {
        parts.push(format!("{} snapshot MISSING", bumps.snapshot_missing));
    }
    if bumps.untracked > 0 {
        parts.push(format!("{} untracked dep", bumps.untracked));
    }
    if bumps.unassessed > 0 {
        parts.push(format!("{} unassessed", bumps.unassessed));
    }
    if bumps.introduced > 0 {
        parts.push(format!("{} introduced", bumps.introduced));
    }
    writeln!(
        w,
        "  dep-pin bumps       : {} ({})",
        bumps.total,
        parts.join(", "),
    )?;
    Ok(())
}

/// Distinct inapplicability reason labels for one row, sorted. The
/// round histogram is in the clearance header; this is the per-row
/// detail.
fn row_inapplicable_reasons(results: &[PinVerdict]) -> Vec<&'static str> {
    let mut seen = BTreeSet::new();
    for pin in results {
        if let Verdict::Inapplicable { reason } = &pin.verdict {
            seen.insert(reason.as_str());
        }
    }
    seen.into_iter().collect()
}
