// Copyright (C) 2026 Michael S. Klishin and Contributors
// SPDX-License-Identifier: Apache-2.0 OR MIT
// See LICENSE-APACHE and LICENSE-MIT for details.

#![cfg(feature = "mock")]

use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::PathBuf;

use backhopper_driver::mock::{Fallthrough, MockBackend, MockMatcher, MockResponse};
use backhopper_driver::{
    Backhopper, EquivalenceKind, EquivalentPayload, ErrorKind, Head, PresencePayload, Upstream,
    Verb,
};
use serde_json::json;

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn repo_driver(backend: MockBackend) -> Backhopper<MockBackend> {
    let mut driver = Backhopper::with_backend(backend);
    driver.options_mut().repo_dir_path = Some(PathBuf::from("/repo"));
    driver
}

fn args_of(args: &[Cow<'_, OsStr>]) -> Vec<String> {
    args.iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn cherry_passes_both_revisions_and_parses_the_rows() {
    let backend = MockBackend::builder()
        .respond_with(MockMatcher::Verb(Verb::CheckCherry), |inv| {
            let args = args_of(&inv.args);
            assert!(
                args.windows(2)
                    .any(|w| w[0] == "--upstream" && w[1] == "main")
            );
            assert!(args.windows(2).any(|w| w[0] == "--head" && w[1] == "sec"));
            assert!(
                args.windows(2)
                    .any(|w| w[0] == "--repo-dir-path" && w[1] == "/repo")
            );
            MockResponse::json_ok(json!({
                "upstream": SHA_A,
                "head": SHA_B,
                "rows": [
                    {"sha": SHA_B, "equivalent": {"state": "one", "sha": SHA_A, "by": "trailer"}},
                    {"sha": SHA_A, "equivalent": {"state": "none"}},
                ],
            }))
        })
        .fallthrough(Fallthrough::Panic)
        .build();
    let payload = repo_driver(backend)
        .check()
        .cherry(Upstream::new("main"), Head::new("sec"))
        .run()
        .expect("rows parse");
    assert_eq!(payload.rows.len(), 2);
    assert!(matches!(
        payload.rows[0].equivalent,
        EquivalentPayload::One {
            by: EquivalenceKind::Trailer,
            ..
        }
    ));
    assert_eq!(payload.rows[1].equivalent, EquivalentPayload::None);
}

#[test]
fn present_repeats_the_tree_flag_in_order() {
    let backend = MockBackend::builder()
        .respond_with(MockMatcher::Verb(Verb::CheckPresent), |inv| {
            let args = args_of(&inv.args);
            let trees: Vec<&String> = args
                .windows(2)
                .filter(|w| w[0] == "--tree")
                .map(|w| &w[1])
                .collect();
            assert_eq!(trees, ["main", "v4.2.x"]);
            MockResponse::json_ok(json!({
                "commit": SHA_A,
                "trees": [
                    {"tree": "main", "resolved": SHA_A, "presence": {"state": "present"}},
                    {"tree": "v4.2.x", "resolved": SHA_B,
                     "presence": {"state": "partial", "paths": ["a.erl"]}},
                ],
            }))
        })
        .fallthrough(Fallthrough::Panic)
        .build();
    let payload = repo_driver(backend)
        .check()
        .present(SHA_A.parse().unwrap(), "main")
        .tree("v4.2.x")
        .run()
        .expect("answers parse");
    assert_eq!(payload.trees[0].presence, PresencePayload::Present);
    assert_eq!(
        payload.trees[1].presence,
        PresencePayload::Partial {
            paths: vec!["a.erl".to_owned()]
        }
    );
}

#[test]
fn cherry_without_a_repo_dir_is_refused_before_the_spawn() {
    let backend = MockBackend::builder()
        .fallthrough(Fallthrough::Panic)
        .build();
    let driver = Backhopper::with_backend(backend);
    let err = driver
        .check()
        .cherry(Upstream::new("main"), Head::new("sec"))
        .run()
        .expect_err("a repo dir is required");
    assert_eq!(err.kind(), ErrorKind::MissingRepoDir);
}

#[test]
fn present_without_a_repo_dir_is_refused_before_the_spawn() {
    let backend = MockBackend::builder()
        .fallthrough(Fallthrough::Panic)
        .build();
    let driver = Backhopper::with_backend(backend);
    let err = driver
        .check()
        .present(SHA_A.parse().unwrap(), "main")
        .run()
        .expect_err("a repo dir is required");
    assert_eq!(err.kind(), ErrorKind::MissingRepoDir);
}
