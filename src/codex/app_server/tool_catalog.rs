//! Immutable host-owned declarations. Registration supplies schemas, never grants.
use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Result, ensure};
use serde_json::Value;

pub type StickerActionPolicy = fn(&str, &str) -> bool;

const HOST_NAMES: [&str; 6] = [
    "identity_manage",
    "persona_manage",
    "group_profile_manage",
    "group_documents",
    "sticker_lookup",
    "sticker_manage",
];
const BUILTIN_DESCRIPTION_NAMES: [&str; 2] = ["memory_manage", "task_update"];

/// A frozen set of application schemas and the synchronous sticker action policy.
/// An empty catalog supports turns without host tools. It cannot declare them.
#[derive(Clone, Default)]
pub struct ToolCatalog {
    schemas: Arc<BTreeMap<String, Value>>,
    builtin_descriptions: Arc<BTreeMap<String, String>>,
    sticker_action_policy: Option<StickerActionPolicy>,
}

impl ToolCatalog {
    pub fn new(schemas: Vec<Value>, sticker_action_policy: StickerActionPolicy) -> Result<Self> {
        ensure!(
            schemas.len() == HOST_NAMES.len(),
            "invalid_host_tool_catalog"
        );
        let mut registered = BTreeMap::new();
        for schema in schemas {
            let name = schema["name"]
                .as_str()
                .filter(|name| HOST_NAMES.contains(name))
                .ok_or_else(|| anyhow::anyhow!("invalid_host_tool_catalog"))?
                .to_owned();
            ensure!(
                schema["type"] == "function"
                    && schema["deferLoading"] == false
                    && schema["inputSchema"]["type"] == "object"
                    && schema["inputSchema"]["additionalProperties"] == false
                    && !registered.contains_key(&name),
                "invalid_host_tool_catalog"
            );
            registered.insert(name, schema);
        }
        Ok(Self {
            schemas: Arc::new(registered),
            builtin_descriptions: Arc::default(),
            sticker_action_policy: Some(sticker_action_policy),
        })
    }

    /// Application instructions for two existing builtins. Only description text
    /// can change; names, argument schemas, selection and authorization stay fixed.
    pub fn with_builtin_descriptions(mut self, descriptions: &[(&str, &str)]) -> Result<Self> {
        let mut registered = BTreeMap::new();
        for &(name, description) in descriptions {
            ensure!(
                BUILTIN_DESCRIPTION_NAMES.contains(&name)
                    && !description.trim().is_empty()
                    && !registered.contains_key(name),
                "invalid_builtin_tool_description"
            );
            registered.insert(name.to_owned(), description.to_owned());
        }
        self.builtin_descriptions = Arc::new(registered);
        Ok(self)
    }

    pub(crate) fn builtin_description(&self, name: &str) -> Option<&str> {
        self.builtin_descriptions.get(name).map(String::as_str)
    }

    pub(crate) fn validate_for(&self, enabled: &[String]) -> Result<()> {
        ensure!(
            enabled
                .iter()
                .filter(|name| HOST_NAMES.contains(&name.as_str()))
                .all(|name| self.schemas.contains_key(name)),
            "host_tool_registration_missing"
        );
        Ok(())
    }

    pub(crate) fn definition(&self, name: &str) -> Option<&Value> {
        self.schemas.get(name)
    }

    pub(crate) fn sticker_action_policy(&self) -> Result<StickerActionPolicy> {
        self.sticker_action_policy
            .ok_or_else(|| anyhow::anyhow!("host_tool_registration_missing"))
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self::new(
            HOST_NAMES
                .iter()
                .map(|name| {
                    serde_json::json!({
                        "type":"function", "name":name, "deferLoading":false,
                        "inputSchema":{"type":"object", "properties":{"action":{"type":"string"}},
                            "required":["action"], "additionalProperties":false}
                    })
                })
                .collect(),
            |_, _| true,
        )
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::app_server::social_tool_policy;

    #[test]
    fn missing_registration_fails_closed_without_disabling_builtin_or_empty_turns() {
        let empty = ToolCatalog::default();
        assert!(empty.validate_for(&[]).is_ok());
        let builtin = vec!["time_now".into()];
        assert!(empty.validate_for(&builtin).is_ok());
        assert!(!social_tool_policy::definitions(&builtin, &empty).is_empty());
        for name in HOST_NAMES {
            let enabled = vec![name.into()];
            assert!(empty.validate_for(&enabled).is_err());
            assert!(social_tool_policy::definitions(&enabled, &empty).is_empty());
        }
        assert!(empty.sticker_action_policy().is_err());
    }

    #[test]
    fn registration_cannot_replace_builtin_names_duplicate_tools_or_bad_schemas() {
        let originals: Vec<_> = ToolCatalog::fixture().schemas.values().cloned().collect();
        let mut missing = originals.clone();
        missing.pop();
        assert!(ToolCatalog::new(missing, |_, _| true).is_err());
        let mut duplicate = originals.clone();
        duplicate[1] = duplicate[0].clone();
        assert!(ToolCatalog::new(duplicate, |_, _| true).is_err());
        for (field, value) in [
            ("name", serde_json::json!("workspace_exec")),
            ("name", serde_json::json!("unregistered_tool")),
            ("type", serde_json::json!("namespace")),
            ("deferLoading", serde_json::json!(true)),
            ("inputSchema", serde_json::json!({"type":"string"})),
        ] {
            let mut schemas = originals.clone();
            schemas[0][field] = value;
            assert!(ToolCatalog::new(schemas, |_, _| true).is_err());
        }
    }

    #[test]
    fn builtin_descriptions_reject_other_names_empty_text_and_duplicates() {
        for descriptions in [
            vec![("workspace_exec", "changed")],
            vec![("group_documents", "changed")],
            vec![("unregistered_tool", "changed")],
            vec![("memory_manage", "  ")],
            vec![("task_update", "first"), ("task_update", "second")],
        ] {
            assert!(
                ToolCatalog::default()
                    .with_builtin_descriptions(&descriptions)
                    .is_err()
            );
        }
    }

    #[test]
    fn builtin_descriptions_change_only_selected_text_and_never_grant_tools() {
        let names = vec!["memory_manage".into(), "task_update".into()];
        let original = social_tool_policy::definitions(&names, &ToolCatalog::default());
        let catalog = ToolCatalog::default()
            .with_builtin_descriptions(&[
                ("memory_manage", "Scoped memory instructions"),
                ("task_update", "Task feedback instructions"),
            ])
            .unwrap();
        let mut changed = social_tool_policy::definitions(&names, &catalog);
        for (tool, original) in changed[0]["tools"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .zip(original[0]["tools"].as_array().unwrap())
        {
            assert_ne!(tool["description"], original["description"]);
            tool["description"] = original["description"].clone();
            assert_eq!(&*tool, original);
        }
        assert!(social_tool_policy::definitions(&[], &catalog).is_empty());
        assert!(catalog.validate_for(&["group_documents".into()]).is_err());
        let registry = social_tool_policy::Registry::new();
        let guard = registry.activate("task", &["time_now".into()]).unwrap();
        guard.bind_turn("turn").unwrap();
        for name in names {
            assert!(
                registry
                    .authorize(
                        "task",
                        "turn",
                        Some(social_tool_policy::NAMESPACE),
                        &name,
                        "call"
                    )
                    .is_none()
            );
        }
    }
}
