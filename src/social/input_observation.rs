//! Minimal private telemetry, never model input or an authorization source.
use std::{
    collections::HashMap,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use anyhow::{Result, ensure};
use fs2::FileExt;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use super::config::SocialConfig;
use crate::{
    codex::app_server::{TurnObservation, TurnObserver},
    model::social::{CodexContextCheckpoint, GroupState},
};

pub(super) fn amendment(state: &GroupState, id: u64, config: &SocialConfig) -> Result<Value> {
    Ok(json!({"revision":state.requests[&id].revision,
        "conditional":config.input_policy.conditional,
        "documents_declared":config.enabled_tools.iter().any(|name| name=="group_documents"),
        "documents_relevant":super::prompt_features::detect(state,id,config)?.documents}))
}

/// Called only after final budget construction. A missing policy in a resumed
/// thread may have been supplied by an earlier tool result: classify unknown.
pub(super) fn observer(
    config: &SocialConfig,
    state: &GroupState,
    id: u64,
    receipt: &CodexContextCheckpoint,
    tools: &[String],
) -> Result<TurnObserver> {
    let mut initial = amendment(state, id, config)?;
    let declared = tools.iter().any(|tool| tool == "group_documents");
    initial["documents_declared"] = json!(declared);
    let relevant = initial["documents_relevant"] == true;
    initial["instructions"] = json!(
        if declared && (!config.input_policy.conditional || relevant) {
            if receipt.policy_input_fingerprint.is_some() {
                "retained"
            } else {
                "new"
            }
        } else if state.requests[&id].codex_thread_id.is_some() {
            "unknown"
        } else {
            "absent"
        }
    );
    Ok(build(
        config.data_dir.join("runtime/input-observation.jsonl"),
        initial,
    ))
}

#[derive(Clone)]
struct Supplied {
    instructions: &'static str,
    relevant: Option<bool>,
    revision: Option<u64>,
}
impl Default for Supplied {
    fn default() -> Self {
        Self {
            instructions: "unknown",
            relevant: None,
            revision: None,
        }
    }
}
#[derive(Default)]
struct State {
    turns: HashMap<(String, String), Supplied>,
    calls: HashMap<(String, String), Supplied>,
}

fn key(value: &str) -> String {
    format!("{:x}", Sha1::digest(value.as_bytes()))
}

fn document_action(action: Option<&str>) -> &str {
    static ACTIONS: std::sync::LazyLock<std::collections::BTreeSet<String>> =
        std::sync::LazyLock::new(|| {
            super::documents::schema()["inputSchema"]["properties"]["action"]["enum"]
                .as_array()
                .expect("fixed document actions")
                .iter()
                .map(|value| value.as_str().expect("fixed action name").to_owned())
                .collect()
        });
    action
        .filter(|action| ACTIONS.contains(*action))
        .unwrap_or("other")
}

fn build(path: PathBuf, initial: Value) -> TurnObserver {
    let state = Mutex::new(State::default());
    Arc::new(move |thread, turn, event| {
        let operation = || -> Result<()> {
            let mut state = state
                .lock()
                .map_err(|_| anyhow::anyhow!("observation_lock"))?;
            let scope = (key(thread), key(turn));
            let mut record = json!({"schema_version":1,"policy_version":1,
                "at_ms":chrono::Utc::now().timestamp_millis(),"thread_key":scope.0,"turn_key":scope.1});
            match event {
                TurnObservation::Started | TurnObservation::SteerAccepted(_) => {
                    let (metadata, source) = match event {
                        TurnObservation::SteerAccepted(metadata) => (metadata, "steer"),
                        _ => (&initial, "turn"),
                    };
                    let supplied = state.turns.entry(scope).or_default();
                    let relevant = metadata["documents_relevant"].as_bool();
                    let instructions = if source == "turn" {
                        match metadata["instructions"].as_str() {
                            Some("new") => "new",
                            Some("retained") => "retained",
                            Some("absent") => "absent",
                            _ => "unknown",
                        }
                    } else if metadata["conditional"] == true && relevant == Some(true) {
                        "new"
                    } else {
                        match supplied.instructions {
                            "absent" => "absent",
                            _ => "unknown",
                        }
                    };
                    supplied.instructions = match instructions {
                        "new" | "retained" => "present",
                        "absent" => "absent",
                        _ => "unknown",
                    };
                    supplied.relevant = relevant;
                    supplied.revision = metadata["revision"].as_u64();
                    record["event"] = json!("policy");
                    record["source"] = json!(source);
                    for field in [
                        "revision",
                        "conditional",
                        "documents_declared",
                        "documents_relevant",
                    ] {
                        record[field] = metadata[field].clone();
                    }
                    record["instructions"] = json!(instructions);
                }
                TurnObservation::ToolStarted { call_id, tool } => {
                    if tool == "group_documents" {
                        let before = state.turns.get(&scope).cloned().unwrap_or_default();
                        state
                            .calls
                            .insert((scope.0, key(&format!("{thread}:{call_id}"))), before);
                    }
                    return Ok(());
                }
                TurnObservation::ToolCompleted {
                    call_id,
                    tool,
                    action,
                    success,
                    has_operation_instructions,
                    outcome_unknown,
                    delivered,
                } => {
                    if tool != "group_documents" {
                        return Ok(());
                    }
                    let call_key = key(&format!("{thread}:{call_id}"));
                    let before = state
                        .calls
                        .remove(&(scope.0.clone(), call_key.clone()))
                        .unwrap_or_default();
                    let action = document_action(action);
                    let returned = delivered
                        && !outcome_unknown
                        && success == Some(true)
                        && has_operation_instructions;
                    if returned {
                        state.turns.entry(scope).or_default().instructions = "present";
                    }
                    record["event"] = json!("document_tool");
                    record["call_key"] = json!(call_key);
                    record["action"] = json!(action);
                    record["result"] = json!(if !delivered || outcome_unknown {
                        "unknown"
                    } else {
                        match success {
                            Some(true) => "success",
                            Some(false) => "failure",
                            None => "unknown",
                        }
                    });
                    record["instructions_before"] = json!(before.instructions);
                    record["documents_relevant"] = json!(before.relevant);
                    record["policy_revision"] = json!(before.revision);
                    record["instructions_returned"] = json!(returned);
                }
            }
            append(&path, &record)
        };
        if operation().is_err() {
            tracing::warn!("input observation unavailable; execution unchanged");
        }
    })
}

fn append(path: &std::path::Path, record: &Value) -> Result<()> {
    super::store::private_directory(path.parent().expect("runtime directory"))?;
    if path.exists() {
        let metadata = std::fs::symlink_metadata(path)?;
        ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "observation_file_invalid"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            ensure!(
                metadata.permissions().mode() & 0o777 == 0o600
                    && metadata.uid() == std::fs::metadata("/proc/self")?.uid(),
                "observation_file_private"
            );
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.try_lock_exclusive()?;
    ensure!(
        file.metadata()?.len() < 16 * 1024 * 1024,
        "observation_size_limit"
    );
    let mut bytes = serde_json::to_vec(record)?;
    bytes.push(b'\n');
    file.write_all(&bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn initial() -> Value {
        json!({"revision":1,"conditional":true,"documents_declared":true,"documents_relevant":false,"instructions":"absent"})
    }
    fn completed(
        observer: &TurnObserver,
        thread: &str,
        turn: &str,
        call_id: &str,
        delivered: bool,
    ) {
        observer(
            thread,
            turn,
            TurnObservation::ToolCompleted {
                call_id,
                tool: "group_documents",
                action: Some("status"),
                success: Some(true),
                has_operation_instructions: true,
                outcome_unknown: false,
                delivered,
            },
        );
    }
    fn records(path: &std::path::Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn action_catalogue_matches_the_declared_tool_and_omits_untrusted_values() {
        for action in
            super::super::documents::schema()["inputSchema"]["properties"]["action"]["enum"]
                .as_array()
                .unwrap()
        {
            let action = action.as_str().unwrap();
            assert_eq!(document_action(Some(action)), action);
        }
        assert_eq!(document_action(Some("not-a-real-action-secret")), "other");
        assert_eq!(document_action(None), "other");
    }

    #[test]
    fn uncertain_tool_result_and_legacy_steer_do_not_claim_instruction_delivery() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtime/events.jsonl");
        let observer = build(path.clone(), initial());
        observer("thread", "turn", TurnObservation::Started);
        observer(
            "thread",
            "turn",
            TurnObservation::ToolStarted {
                call_id: "one",
                tool: "group_documents",
            },
        );
        observer(
            "thread",
            "turn",
            TurnObservation::ToolCompleted {
                call_id: "one",
                tool: "group_documents",
                action: Some("create"),
                success: Some(false),
                has_operation_instructions: false,
                outcome_unknown: true,
                delivered: true,
            },
        );
        let amendment = json!({"revision":2,"conditional":false,"documents_declared":true,"documents_relevant":true});
        observer("thread", "turn", TurnObservation::SteerAccepted(&amendment));
        let data = records(&path);
        assert_eq!(data[1]["result"], "unknown");
        assert_eq!(data[2]["instructions"], "absent");
    }
    #[test]
    fn records_call_start_state_despite_later_steer_without_exporting_raw_ids() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtime/events.jsonl");
        let observer = build(path.clone(), initial());
        observer(
            "native-thread-secret",
            "native-turn-secret",
            TurnObservation::Started,
        );
        observer(
            "native-thread-secret",
            "native-turn-secret",
            TurnObservation::ToolStarted {
                call_id: "call-a",
                tool: "group_documents",
            },
        );
        let amendment = json!({"revision":2,"conditional":true,"documents_declared":true,"documents_relevant":true});
        observer(
            "native-thread-secret",
            "native-turn-secret",
            TurnObservation::SteerAccepted(&amendment),
        );
        completed(
            &observer,
            "native-thread-secret",
            "native-turn-secret",
            "call-a",
            true,
        );
        let data = records(&path);
        assert_eq!(data.len(), 3);
        assert_eq!(data[2]["instructions_before"], "absent");
        assert_eq!(data[2]["policy_revision"], 1);
        assert_eq!(data[2]["documents_relevant"], false);
        assert_eq!(data[2]["instructions_returned"], true);
        assert!(!std::fs::read_to_string(path).unwrap().contains("secret"));
    }
    #[test]
    fn children_and_failed_delivery_never_inherit_parent_instruction_claims() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtime/events.jsonl");
        let observer = build(path.clone(), initial());
        observer("parent", "turn", TurnObservation::Started);
        observer(
            "child",
            "turn",
            TurnObservation::ToolStarted {
                call_id: "one",
                tool: "group_documents",
            },
        );
        completed(&observer, "child", "turn", "one", false);
        observer(
            "child",
            "turn",
            TurnObservation::ToolStarted {
                call_id: "two",
                tool: "group_documents",
            },
        );
        completed(&observer, "child", "turn", "two", true);
        observer(
            "child",
            "turn",
            TurnObservation::ToolStarted {
                call_id: "three",
                tool: "group_documents",
            },
        );
        completed(&observer, "child", "turn", "three", true);
        let data = records(&path);
        assert_eq!(data[1]["instructions_before"], "unknown");
        assert_eq!(data[1]["result"], "unknown");
        assert_eq!(data[2]["instructions_before"], "unknown");
        assert!(data[2]["policy_revision"].is_null());
        assert_eq!(data[3]["instructions_before"], "present");
    }
}
