// Copyright (C) 2026 Michael S. Klishin and Contributors
// SPDX-License-Identifier: Apache-2.0 OR MIT
// See LICENSE-APACHE and LICENSE-MIT for details.

use backhopper_core::model::names::CommitSha;
use backhopper_git::{EquivalenceBy, Equivalent, GitRepo, check_cherry};
use backhopper_test_support::GitRepoFixture;

const BASE: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n";

fn sha(raw: &str) -> CommitSha {
    raw.parse().unwrap()
}

fn open(fake: &GitRepoFixture) -> GitRepo {
    GitRepo::open(fake.dir.path().to_path_buf()).unwrap()
}

/// `main` is public and `sec` forks from it with one fix.
fn forked() -> (GitRepoFixture, String) {
    let fake = GitRepoFixture::new();
    fake.write_file("src/a.erl", BASE);
    fake.commit("base");
    fake.checkout_new_branch("sec");
    fake.write_file("src/a.erl", &BASE.replace("five", "FIVE"));
    fake.commit("fix five");
    let fix = fake.head_sha();
    fake.checkout("main");
    (fake, fix)
}

#[test]
fn a_fix_with_no_public_counterpart_has_no_equivalent() {
    let (fake, fix) = forked();
    fake.write_file("src/b.erl", "unrelated\n");
    fake.commit("unrelated public change");
    let repo = open(&fake);
    let rows = check_cherry(
        &repo,
        &sha(&fake.rev_parse("main")),
        &sha(&fake.rev_parse("sec")),
    )
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].sha, sha(&fix));
    assert_eq!(rows[0].equivalent, Equivalent::None);
}

#[test]
fn a_pick_with_an_x_trailer_is_found_by_trailer() {
    let (fake, fix) = forked();
    fake.cherry_pick_x(&fix);
    let picked = fake.head_sha();
    let repo = open(&fake);
    let rows = check_cherry(
        &repo,
        &sha(&fake.rev_parse("main")),
        &sha(&fake.rev_parse("sec")),
    )
    .unwrap();
    assert_eq!(
        rows[0].equivalent,
        Equivalent::One {
            sha: sha(&picked),
            by: EquivalenceBy::Trailer
        }
    );
}

#[test]
fn the_same_change_without_a_trailer_is_found_by_patch_id() {
    let (fake, _) = forked();
    fake.write_file("src/a.erl", &BASE.replace("five", "FIVE"));
    fake.commit("a differently worded commit of the same change");
    let public = fake.head_sha();
    let repo = open(&fake);
    let rows = check_cherry(
        &repo,
        &sha(&fake.rev_parse("main")),
        &sha(&fake.rev_parse("sec")),
    )
    .unwrap();
    assert_eq!(
        rows[0].equivalent,
        Equivalent::One {
            sha: sha(&public),
            by: EquivalenceBy::PatchId
        }
    );
}

#[test]
fn a_merge_of_the_upstream_does_not_hide_the_equivalent() {
    let (fake, _) = forked();
    fake.write_file("src/a.erl", &BASE.replace("five", "FIVE"));
    fake.commit("public equivalent");
    let public = fake.head_sha();
    fake.checkout("sec");
    fake.merge_no_ff("main", "Merge main into sec");
    fake.write_file("src/c.erl", "second fix\n");
    fake.commit("a second fix");
    let second = fake.head_sha();
    let repo = open(&fake);
    let rows = check_cherry(
        &repo,
        &sha(&fake.rev_parse("main")),
        &sha(&fake.rev_parse("sec")),
    )
    .unwrap();
    assert_eq!(
        rows.len(),
        2,
        "the merged-in public commit is not a row: {rows:?}"
    );
    let original = rows
        .iter()
        .find(|r| r.equivalent != Equivalent::None)
        .unwrap();
    assert_eq!(
        original.equivalent,
        Equivalent::One {
            sha: sha(&public),
            by: EquivalenceBy::PatchId
        }
    );
    let second_row = rows.iter().find(|r| r.sha == sha(&second)).unwrap();
    assert_eq!(second_row.equivalent, Equivalent::None);
}

#[test]
fn two_public_commits_with_the_same_change_are_ambiguous() {
    let (fake, _) = forked();
    fake.write_file("src/a.erl", &BASE.replace("five", "FIVE"));
    fake.commit("equivalent one");
    fake.write_file("src/a.erl", BASE);
    fake.commit("revert");
    fake.write_file("src/a.erl", &BASE.replace("five", "FIVE"));
    fake.commit("equivalent two");
    let repo = open(&fake);
    let rows = check_cherry(
        &repo,
        &sha(&fake.rev_parse("main")),
        &sha(&fake.rev_parse("sec")),
    )
    .unwrap();
    assert!(matches!(&rows[0].equivalent, Equivalent::Ambiguous(v) if v.len() == 2));
}
