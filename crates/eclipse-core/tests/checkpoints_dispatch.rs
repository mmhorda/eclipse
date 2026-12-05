//! The wiring, not the mechanism: a `write_file` call through the registry is snapshotted
//! before it lands, and the snapshot holds the content the call replaced (`#897`).
//!
//! `checkpoints.rs`'s own tests drive the store directly, which proves snapshots work. They
//! cannot prove the dispatcher takes one — and a net nobody calls is a net that catches nothing.

use eclipse_core::checkpoints::Checkpoints;
use eclipse_core::config::{CheckpointsConfig, ToolsConfig};
use eclipse_core::tools::{AllowAll, ToolRegistry};
use std::sync::Arc;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "eclipse-dispatch-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    // A marker, so the directory is its own project.
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"t\"\n").unwrap();
    dir
}

#[tokio::test]
async fn a_write_file_call_through_the_registry_is_snapshotted_before_it_lands() {
    let dir = temp_dir("write");
    let file = dir.join("config.toml");
    std::fs::write(&file, "keep = 1\n").unwrap();

    let checkpoints = Arc::new(Checkpoints::new(
        &CheckpointsConfig::default(),
        dir.join(".state/checkpoints"),
        dir.clone(),
    ));
    let registry = ToolRegistry::from_config(&ToolsConfig::default(), dir.clone())
        .with_checkpoints(checkpoints.clone());

    let outcome = registry
        .dispatch(
            "write_file",
            &serde_json::json!({"path": "config.toml", "content": "gone = 2\n"}).to_string(),
            &AllowAll,
        )
        .await;
    assert!(!outcome.is_error, "{outcome:?}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "gone = 2\n");

    let entries = checkpoints.list(&dir);
    assert_eq!(
        entries.len(),
        1,
        "one snapshot, taken before the write: {entries:?}"
    );
    assert_eq!(entries[0].reason, "before write_file");

    let report = checkpoints
        .restore(&dir, "1", None, false)
        .expect("restore");
    assert_eq!(report.restored, vec!["config.toml".to_string()]);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep = 1\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_refused_call_takes_no_snapshot() {
    let dir = temp_dir("refused");
    let file = dir.join("a.txt");
    std::fs::write(&file, "old\n").unwrap();

    let checkpoints = Arc::new(Checkpoints::new(
        &CheckpointsConfig::default(),
        dir.join(".state/checkpoints"),
        dir.clone(),
    ));
    // `ask` policy plus an approver that refuses: the call never runs, so nothing was lost and
    // there is nothing to restore.
    let tools = ToolsConfig {
        write_file: eclipse_core::config::Policy::Ask,
        ..Default::default()
    };
    let registry =
        ToolRegistry::from_config(&tools, dir.clone()).with_checkpoints(checkpoints.clone());

    let outcome = registry
        .dispatch(
            "write_file",
            &serde_json::json!({"path": "a.txt", "content": "new\n"}).to_string(),
            &DenyAll,
        )
        .await;
    assert!(outcome.is_error);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "old\n");
    assert!(
        checkpoints.list(&dir).is_empty(),
        "a refused call changes nothing"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

struct DenyAll;

#[async_trait::async_trait]
impl eclipse_core::tools::Approver for DenyAll {
    async fn decide(
        &self,
        _pending: &eclipse_core::approvals::Pending,
    ) -> eclipse_core::approvals::Decision {
        eclipse_core::approvals::Decision::Deny("not now".into())
    }
}
