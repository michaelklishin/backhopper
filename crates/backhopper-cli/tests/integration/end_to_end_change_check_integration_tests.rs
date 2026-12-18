// Copyright (C) 2026 Michael S. Klishin and Contributors
// SPDX-License-Identifier: Apache-2.0 OR MIT
// See LICENSE-APACHE and LICENSE-MIT for details.

use serde_json::Value;

use crate::helpers::cli::{run, stdout};
use backhopper_test_support::GitRepoFixture;

const BASE: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n";

/// `main` holds a cherry-picked copy of the fix that `sec` made.
fn picked() -> (GitRepoFixture, String) {
    let fake = GitRepoFixture::new();
    fake.write_file("src/a.erl", BASE);
    fake.commit("base");
    fake.checkout_new_branch("sec");
    fake.write_file("src/a.erl", &BASE.replace("five", "FIVE"));
    fake.commit("fix five");
    let fix = fake.head_sha();
    fake.checkout("main");
    fake.cherry_pick_x(&fix);
    (fake, fix)
}

fn json_of<const N: usize>(fake: &GitRepoFixture, args: [&str; N]) -> Value {
    let mut argv = vec![
        "--formatter",
        "json",
        "check",
        args[0],
        "--repo-dir-path",
        fake.dir.path().to_str().unwrap(),
    ];
    argv.extend(&args[1..]);
    let out = run(argv).success();
    serde_json::from_slice(&out.get_output().stdout).unwrap()
}

#[test]
fn cherry_names_the_commit_a_trailer_points_at() {
    let (fake, fix) = picked();
    let value = json_of(&fake, ["cherry", "--upstream", "main", "--head", "sec"]);
    assert_eq!(value["command"], "check cherry");
    assert_eq!(value["exit_code"], 0);
    let rows = value["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["sha"], fix);
    assert_eq!(rows[0]["equivalent"]["state"], "one");
    assert_eq!(rows[0]["equivalent"]["by"], "trailer");
    assert_eq!(
        rows[0]["equivalent"]["sha"],
        fake.rev_parse("main").as_str()
    );
}

#[test]
fn cherry_reports_a_commit_with_no_equivalent() {
    let (fake, _) = picked();
    fake.checkout("sec");
    fake.write_file("src/b.erl", "only here\n");
    fake.commit("only on sec");
    let value = json_of(&fake, ["cherry", "--upstream", "main", "--head", "sec"]);
    let rows = value["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["equivalent"]["state"], "none");
}

#[test]
fn cherry_text_output_has_one_line_per_commit() {
    let (fake, _) = picked();
    let out = run([
        "--formatter",
        "text",
        "check",
        "cherry",
        "--repo-dir-path",
        fake.dir.path().to_str().unwrap(),
        "--upstream",
        "main",
        "--head",
        "sec",
    ])
    .success();
    let text = stdout(&out);
    assert_eq!(text.lines().count(), 1);
    assert!(text.contains("by trailer"));
}

#[test]
fn present_answers_for_each_tree_in_the_order_given() {
    let (fake, fix) = picked();
    let value = json_of(
        &fake,
        [
            "present", "--commit", &fix, "--tree", "main", "--tree", "sec^",
        ],
    );
    assert_eq!(value["command"], "check present");
    let trees = value["data"]["trees"].as_array().unwrap();
    assert_eq!(trees.len(), 2);
    assert_eq!(trees[0]["tree"], "main");
    assert_eq!(trees[0]["presence"]["state"], "present");
    assert_eq!(trees[1]["tree"], "sec^");
    assert_eq!(trees[1]["presence"]["state"], "absent");
}

#[test]
fn present_refuses_a_tree_that_does_not_resolve() {
    let (fake, fix) = picked();
    run([
        "--formatter",
        "json",
        "check",
        "present",
        "--repo-dir-path",
        fake.dir.path().to_str().unwrap(),
        "--commit",
        &fix,
        "--tree",
        "no-such-branch",
    ])
    .failure();
}

#[test]
fn present_requires_a_tree() {
    run(["check", "present", "--commit", "abcdef1"]).failure();
}

#[test]
fn check_present_accepts_an_annotated_tag() {
    let (fake, fix) = picked();
    fake.annotated_tag("v1.0.0", "release");
    let value = json_of(&fake, ["present", "--commit", &fix, "--tree", "v1.0.0"]);
    let tree = &value["data"]["trees"][0];
    assert_eq!(tree["tree"], "v1.0.0");
    assert_eq!(tree["resolved"], fake.rev_parse("main").as_str());
    assert_eq!(tree["presence"]["state"], "present");
}

#[test]
fn check_cherry_accepts_an_annotated_tag() {
    let (fake, fix) = picked();
    fake.annotated_tag("v1.0.0", "release");
    let value = json_of(&fake, ["cherry", "--upstream", "v1.0.0", "--head", "sec"]);
    assert_eq!(value["data"]["upstream"], fake.rev_parse("main").as_str());
    assert_eq!(value["data"]["rows"][0]["sha"], fix);
    assert_eq!(value["data"]["rows"][0]["equivalent"]["by"], "trailer");
}
