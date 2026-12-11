use std::path::PathBuf;
use std::process::Command;

fn resolve_agent_binary() -> PathBuf {
    let workspace_dist = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("dist")
        .join("liferaft-agent");
    if workspace_dist.is_file() {
        return workspace_dist;
    }
    PathBuf::from(env!("CARGO_BIN_EXE_liferaft-agent"))
}

#[test]
fn integration_compiled_liferaft_agent_contract_check() {
    let bin = resolve_agent_binary();
    let output = Command::new(&bin)
        .arg("--contract-check")
        .output()
        .expect("execute compiled liferaft-agent binary");
    assert!(
        output.status.success(),
        "liferaft-agent --contract-check failed: {output:?}"
    );
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("valid JSON contract payload");
    assert_eq!(parsed["project"], "liferaft");
    assert_eq!(parsed["status"], "ok");
    assert_eq!(parsed["component"], "liferaft-agent");
    assert_eq!(parsed["apiVersion"], "v1");
    assert!(parsed["version"].as_str().is_some_and(|v| !v.is_empty()));
    assert!(parsed["arch"].as_str().is_some_and(|v| !v.is_empty()));
    assert!(parsed["os"].as_str().is_some_and(|v| !v.is_empty()));
}
