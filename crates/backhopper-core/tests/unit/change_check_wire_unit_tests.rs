// Copyright (C) 2026 Michael S. Klishin and Contributors
// SPDX-License-Identifier: Apache-2.0 OR MIT
// See LICENSE-APACHE and LICENSE-MIT for details.

use backhopper_core::model::change_check::{
    EquivalenceKind, EquivalentPayload, PresencePayload, UnassessedChange,
};
use backhopper_core::model::names::CommitSha;
use serde_json::json;

fn sha(c: char) -> CommitSha {
    CommitSha::new(c.to_string().repeat(40)).unwrap()
}

#[test]
fn every_equivalent_payload_round_trips() {
    for (payload, wire) in [
        (EquivalentPayload::None, json!({"state": "none"})),
        (
            EquivalentPayload::One {
                sha: sha('a'),
                by: EquivalenceKind::PatchId,
            },
            json!({"state": "one", "sha": "a".repeat(40), "by": "patch_id"}),
        ),
        (
            EquivalentPayload::Ambiguous {
                shas: vec![sha('a'), sha('b')],
            },
            json!({"state": "ambiguous", "shas": ["a".repeat(40), "b".repeat(40)]}),
        ),
    ] {
        assert_eq!(serde_json::to_value(&payload).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<EquivalentPayload>(wire).unwrap(),
            payload
        );
    }
}

#[test]
fn every_presence_payload_round_trips() {
    for (payload, wire) in [
        (PresencePayload::Present, json!({"state": "present"})),
        (PresencePayload::Absent, json!({"state": "absent"})),
        (
            PresencePayload::Partial {
                paths: vec!["a.erl".to_owned()],
            },
            json!({"state": "partial", "paths": ["a.erl"]}),
        ),
        (
            PresencePayload::Unassessed {
                reason: UnassessedChange::BinaryFile,
            },
            json!({"state": "unassessed", "reason": "binary_file"}),
        ),
    ] {
        assert_eq!(serde_json::to_value(&payload).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<PresencePayload>(wire).unwrap(),
            payload
        );
    }
}

#[test]
fn an_unknown_unassessed_reason_is_unreadable() {
    let wire = json!({"state": "unassessed", "reason": "the commit has no parent"});
    assert!(serde_json::from_value::<PresencePayload>(wire).is_err());
}
