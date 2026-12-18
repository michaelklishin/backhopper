// Copyright (C) 2026 Michael S. Klishin and Contributors
// SPDX-License-Identifier: Apache-2.0 OR MIT
// See LICENSE-APACHE and LICENSE-MIT for details.

//! Payloads of `check cherry` and `check present`.

use serde::{Deserialize, Serialize};

use crate::model::names::{CommitSha, vocabulary};

vocabulary!(
    /// The evidence an equivalent commit was found by. A trailer is stronger than a patch id.
    pub enum EquivalenceKind: "equivalence kind" {
        Trailer => "trailer",
        PatchId => "patch_id",
    }
);

vocabulary!(
    /// Why the presence of a change could not be judged.
    pub enum UnassessedChange: "unassessed change" {
        NoParent => "no_parent",
        NoFileChanged => "no_file_changed",
        BinaryFile => "binary_file",
    }
);

/// What the upstream holds for one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EquivalentPayload {
    None,
    One { sha: CommitSha, by: EquivalenceKind },
    Ambiguous { shas: Vec<CommitSha> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct CherryRowPayload {
    pub sha: CommitSha,
    pub equivalent: EquivalentPayload,
}

/// The answer of `check cherry`: one row per non-merge commit of `upstream..head`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct CherryPayload {
    pub upstream: CommitSha,
    pub head: CommitSha,
    pub rows: Vec<CherryRowPayload>,
}

/// Whether a change is in one tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PresencePayload {
    Present,
    Absent,
    /// The paths are lossy text: a path that is not UTF-8 is converted.
    Partial {
        paths: Vec<String>,
    },
    Unassessed {
        reason: UnassessedChange,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct TreePresencePayload {
    /// The revision as it was given.
    pub tree: String,
    pub resolved: CommitSha,
    pub presence: PresencePayload,
}

/// The answer of `check present`: one entry per `--tree`, in the order given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct PresentPayload {
    pub commit: CommitSha,
    pub trees: Vec<TreePresencePayload>,
}
