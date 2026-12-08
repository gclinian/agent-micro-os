use agentos_core::AgentId;
use serde_json::Value;
use std::{fs, path::PathBuf, process::Command};

fn command() -> (Command, PathBuf) {
    let root = std::env::temp_dir().join(format!("agentos-run-{}", AgentId::new().0));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentos-cli"));
    cmd.arg("run").arg("--root").arg(&root);
    (cmd, root)
}

#[test]
fn offline_run_writes_the_reported_artifact_and_clean_json() {
    let (mut cmd, root) = command();
    let output = cmd
        .args(["--json", "--model", "local", "你好"])
        .env("OPENAI_API_KEY", "unused")
        .env("OPENAI_BASE_URL", "http://127.0.0.1:1")
        .env("RUST_LOG", "debug")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let path = root
        .join("agents")
        .join(report["agent_id"].as_str().unwrap())
        .join("response.txt");
    assert_eq!(report["artifact"].as_str().unwrap(), path.to_str().unwrap());
    assert_eq!(report["response"], "[mock:local] acknowledged: 你好");
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        report["response"].as_str().unwrap()
    );
    assert!(report["usage"]["tokens_used"].as_u64().unwrap() > 0);
    assert_eq!(report["usage"]["tool_calls"], 1);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn exceeded_budget_fails_before_saving_the_reply() {
    let (mut cmd, root) = command();
    let output = cmd
        .args(["--json", "--token-budget", "1", "hello"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("resource budget exceeded"));
    for entry in fs::read_dir(root.join("agents")).unwrap() {
        assert!(!entry.unwrap().path().join("response.txt").exists());
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn explicit_live_mode_requires_credentials() {
    let (mut cmd, root) = command();
    let output = cmd
        .args(["--provider", "openai", "hello"])
        .env_remove("OPENAI_API_KEY")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("OPENAI_API_KEY"));
    assert!(!root.exists());
}
