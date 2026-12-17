// Copyright (C) 2026 Michael S. Klishin and Contributors
// SPDX-License-Identifier: Apache-2.0 OR MIT
// See LICENSE-APACHE and LICENSE-MIT for details.

use backhopper_core::model::names::CommitSha;
use backhopper_git::{GitRepo, Presence, change_present_in_tree};
use backhopper_test_support::GitRepoFixture;

const BASE: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n";

fn sha(raw: &str) -> CommitSha {
    raw.parse().unwrap()
}

fn open(fake: &GitRepoFixture) -> GitRepo {
    GitRepo::open(fake.dir.path().to_path_buf()).unwrap()
}

fn presence(fake: &GitRepoFixture, commit: &str, tree: &str) -> Presence {
    change_present_in_tree(&open(fake), &sha(commit), &sha(&fake.rev_parse(tree))).unwrap()
}

#[test]
fn a_changed_line_is_present_where_its_postimage_is() {
    let fake = GitRepoFixture::new();
    fake.write_file("a.txt", BASE);
    fake.commit("base");
    fake.checkout_new_branch("other");
    fake.checkout("main");
    fake.write_file("a.txt", &BASE.replace("five", "FIVE"));
    fake.commit("change five");
    let change = fake.head_sha();
    assert_eq!(presence(&fake, &change, "main"), Presence::Present);
    assert_eq!(presence(&fake, &change, "other"), Presence::Absent);
}

#[test]
fn a_change_with_edited_context_around_it_is_still_present() {
    let fake = GitRepoFixture::new();
    fake.write_file("a.txt", BASE);
    fake.commit("base");
    fake.write_file("a.txt", &BASE.replace("five", "FIVE"));
    fake.commit("change five");
    let change = fake.head_sha();
    fake.checkout_new_branch("later");
    fake.write_file(
        "a.txt",
        &BASE.replace("five", "FIVE").replace("one", "edited"),
    );
    fake.commit("an unrelated edit far from the change");
    assert_eq!(presence(&fake, &change, "later"), Presence::Present);
}

#[test]
fn a_removal_is_present_when_the_removed_line_is_gone() {
    let fake = GitRepoFixture::new();
    fake.write_file("a.txt", BASE);
    fake.commit("base");
    fake.checkout_new_branch("other");
    fake.checkout("main");
    fake.write_file("a.txt", &BASE.replace("five\n", ""));
    fake.commit("remove five");
    let change = fake.head_sha();
    assert_eq!(presence(&fake, &change, "main"), Presence::Present);
    assert_eq!(presence(&fake, &change, "other"), Presence::Absent);
}

#[test]
fn a_removed_file_is_present_when_the_path_is_absent() {
    let fake = GitRepoFixture::new();
    fake.write_file("a.txt", BASE);
    fake.write_file("b.txt", "keep\n");
    fake.commit("base");
    fake.checkout_new_branch("other");
    fake.checkout("main");
    std::fs::remove_file(fake.path().join("a.txt")).unwrap();
    fake.stage_all();
    fake.commit("remove a");
    let change = fake.head_sha();
    assert_eq!(presence(&fake, &change, "main"), Presence::Present);
    assert_eq!(presence(&fake, &change, "other"), Presence::Absent);
}

#[test]
fn a_commit_that_changes_two_files_is_partial_when_one_is_missing() {
    let fake = GitRepoFixture::new();
    fake.write_file("a.txt", BASE);
    fake.write_file("b.txt", BASE);
    fake.commit("base");
    fake.checkout_new_branch("half");
    fake.checkout("main");
    fake.write_file("a.txt", &BASE.replace("five", "FIVE"));
    fake.write_file("b.txt", &BASE.replace("five", "FIVE"));
    fake.commit("change both");
    let change = fake.head_sha();
    fake.checkout("half");
    fake.write_file("a.txt", &BASE.replace("five", "FIVE"));
    fake.commit("only a");
    let outcome = presence(&fake, &change, "half");
    assert_eq!(
        outcome,
        Presence::Partial {
            paths: vec!["b.txt".into()]
        }
    );
}
