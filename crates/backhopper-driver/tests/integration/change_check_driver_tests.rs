// Copyright (C) 2026 Michael S. Klishin and Contributors
// SPDX-License-Identifier: Apache-2.0 OR MIT
// See LICENSE-APACHE and LICENSE-MIT for details.

//! `check cherry` and `check present` through a real `SubprocessBackend` against a shell stub
//! that records its argv and answers with a canned envelope. The real binary is driven from
//! `backhopper-cli`'s `end_to_end_change_check_integration_tests`.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use backhopper_driver::{
    Backhopper, CURRENT_ENVELOPE_VERSION, EquivalentPayload, ErrorKind, Head, PresencePayload,
    Upstream,
};
use serde_json::json;
use tempfile::TempDir;

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Stub {
    dir: TempDir,
}

impl Stub {
    fn answering(command: &str, data: &serde_json::Value) -> Self {
        let dir = TempDir::new().unwrap();
        let envelope = json!({
            "schema_version": CURRENT_ENVELOPE_VERSION,
            "command": command,
            "data": data,
            "exit_code": 0,
        });
        fs::write(dir.path().join("envelope.json"), envelope.to_string()).unwrap();
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{dir}/argv.txt\"\ncat \"{dir}/envelope.json\"\n",
            dir = dir.path().display()
        );
        let path = dir.path().join("backhopper");
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    fn driver(&self) -> Backhopper {
        let mut driver = Backhopper::with_binary_path(self.dir.path().join("backhopper"));
        driver.options_mut().repo_dir_path = Some(PathBuf::from("/repo"));
        driver
    }

    fn argv(&self) -> Vec<String> {
        fs::read_to_string(self.dir.path().join("argv.txt"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn cherry_runs_the_subprocess_with_both_revisions() {
    let stub = Stub::answering(
        "check cherry",
        &json!({
            "upstream": SHA_A,
            "head": SHA_B,
            "rows": [{"sha": SHA_B, "equivalent": {"state": "none"}}],
        }),
    );
    let payload = stub
        .driver()
        .check()
        .cherry(Upstream::new("main"), Head::new("sec"))
        .run()
        .unwrap();
    assert_eq!(payload.rows[0].equivalent, EquivalentPayload::None);
    let argv = stub.argv();
    assert!(
        argv.windows(2).any(|w| w == ["--upstream", "main"]),
        "{argv:?}"
    );
    assert!(argv.windows(2).any(|w| w == ["--head", "sec"]), "{argv:?}");
    assert!(
        argv.windows(2).any(|w| w == ["--repo-dir-path", "/repo"]),
        "{argv:?}"
    );
}

#[test]
fn present_runs_the_subprocess_with_each_tree() {
    let stub = Stub::answering(
        "check present",
        &json!({
            "commit": SHA_A,
            "trees": [
                {"tree": "main", "resolved": SHA_B, "presence": {"state": "present"}},
                {"tree": "v1", "resolved": SHA_A, "presence": {"state": "unassessed", "reason": "binary_file"}},
            ],
        }),
    );
    let payload = stub
        .driver()
        .check()
        .present(SHA_A.parse().unwrap(), "main")
        .tree("v1")
        .run()
        .unwrap();
    assert_eq!(payload.trees[0].presence, PresencePayload::Present);
    assert!(matches!(
        payload.trees[1].presence,
        PresencePayload::Unassessed { .. }
    ));
    let argv = stub.argv();
    assert_eq!(
        argv.iter().filter(|a| *a == "--tree").count(),
        2,
        "{argv:?}"
    );
}

#[test]
fn present_without_a_repo_dir_is_refused() {
    let stub = Stub::answering("check present", &json!({}));
    let driver = Backhopper::with_binary_path(stub.dir.path().join("backhopper"));
    let err = driver
        .check()
        .present(SHA_A.parse().unwrap(), "main")
        .run()
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::MissingRepoDir);
    assert!(!stub.dir.path().join("argv.txt").exists());
}
