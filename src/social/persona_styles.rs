//! Opt-in, operator-owned expression styles. Loading never migrates legacy files.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::config::{SocialConfig, private_read_limit};

pub const CORE_FILE: &str = "persona/SOUL_CORE.md";
const MAX_STYLE_BYTES: u64 = 16 * 1024;
const MAX_STYLES: usize = 24;

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub enabled: bool,
    pub default_style_id: String,
    pub private_default_style_id: Option<String>,
    pub timezone: String,
    /// Exact platform IDs per group:<id> / private:<id>; no administrator fallback.
    pub switchers: BTreeMap<String, Vec<String>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            default_style_id: String::new(),
            private_default_style_id: None,
            timezone: "UTC".into(),
            switchers: BTreeMap::new(),
        }
    }
}

impl Settings {
    pub fn default_for_scope(&self, private: bool) -> &str {
        if private {
            self.private_default_style_id
                .as_deref()
                .unwrap_or(&self.default_style_id)
        } else {
            &self.default_style_id
        }
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.enabled || valid_id(&self.default_style_id),
            "persona_default_style_required"
        );
        ensure!(
            self.private_default_style_id
                .as_deref()
                .is_none_or(valid_id),
            "persona_private_default_invalid"
        );
        ensure!(
            self.timezone.parse::<chrono_tz::Tz>().is_ok(),
            "persona_timezone_invalid"
        );
        ensure!(
            self.switchers.len() <= 64
                && self.switchers.iter().all(|(scope, people)| {
                    scope.split_once(':').is_some_and(|(kind, id)| {
                        matches!(kind, "group" | "private") && platform_id(id)
                    }) && people.len() <= 32
                        && people.iter().all(|id| platform_id(id))
                        && people.iter().collect::<BTreeSet<_>>().len() == people.len()
                }),
            "persona_switchers_invalid"
        );
        Ok(())
    }

    pub fn may_switch(&self, author: &str, private: bool, target: &str) -> bool {
        self.enabled
            && if private {
                author == target && platform_id(author)
            } else {
                self.switchers
                    .get(&format!(
                        "{}:{target}",
                        if private { "private" } else { "group" }
                    ))
                    .is_some_and(|people| people.iter().any(|id| id == author))
            }
    }
}

fn platform_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

pub(super) fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
        && !matches!(value, "list" | "reset")
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Style {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub summary: String,
    pub warmth: u8,
    pub teasing: u8,
    pub cuteness: u8,
    pub verbosity: u8,
    pub initiative: u8,
    pub sticker_styles: Vec<String>,
    /// Optional operator-authored confirmation; never an execution instruction.
    #[serde(default)]
    pub activation: String,
    #[serde(skip)]
    pub body: String,
}

impl Style {
    fn parse(raw: &str, file_id: &str) -> Result<Self> {
        let rest = raw
            .strip_prefix("+++\n")
            .context("persona_style_front_matter_required")?;
        let (header, body) = rest
            .split_once("\n+++\n")
            .context("persona_style_front_matter_unclosed")?;
        let mut style: Self =
            toml::from_str(header).map_err(|_| anyhow::anyhow!("persona_style_header_invalid"))?;
        ensure!(
            style.schema_version == 1 && valid_id(&style.id) && style.id == file_id,
            "persona_style_id_invalid"
        );
        ensure!(
            !style.name.trim().is_empty()
                && style.name.trim() == style.name
                && style.name.chars().count() <= 40
                && !style.name.chars().any(|c| (c.is_whitespace() && c != ' ')
                    || c.is_control()
                    || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
                && !matches!(style.name.as_str(), "list" | "reset"),
            "persona_style_name_invalid"
        );
        ensure!(
            style.summary.chars().count() <= 30 && !style.summary.chars().any(char::is_control),
            "persona_style_summary_invalid"
        );
        ensure!(
            [
                style.warmth,
                style.teasing,
                style.cuteness,
                style.verbosity,
                style.initiative
            ]
            .iter()
            .all(|n| *n <= 4),
            "persona_style_dimension_invalid"
        );
        ensure!(
            style.sticker_styles.len() <= super::stickers::STYLE_OPTIONS.len()
                && style
                    .sticker_styles
                    .iter()
                    .all(|v| super::stickers::STYLE_OPTIONS.contains(&v.as_str()))
                && style.sticker_styles.iter().collect::<BTreeSet<_>>().len()
                    == style.sticker_styles.len(),
            "persona_style_taxonomy_invalid"
        );
        ensure!(
            style.activation.chars().count() <= 100
                && !style.activation.chars().any(char::is_control),
            "persona_style_activation_invalid"
        );
        ensure!(
            !body.trim().is_empty()
                && !raw.contains('\0')
                && body
                    .lines()
                    .any(|line| matches!(line, "# 表达方式" | "# 怎么说话"))
                && body
                    .lines()
                    .any(|line| matches!(line, "# 认真时怎么说" | "# 认真时")),
            "persona_style_body_invalid"
        );
        for choices in [["# 表达方式", "# 怎么说话"], ["# 认真时怎么说", "# 认真时"]]
        {
            let heading = choices
                .into_iter()
                .find(|heading| body.lines().any(|line| line == *heading))
                .expect("required heading");
            let section = body
                .split_once(heading)
                .expect("required heading")
                .1
                .split("\n# ")
                .next()
                .unwrap_or_default();
            ensure!(!section.trim().is_empty(), "persona_style_section_empty");
        }
        // Few-shot examples are supplied by the operator, never generated here.
        style.body = body.to_owned();
        Ok(style)
    }

    pub(super) fn render(&self) -> Result<String> {
        Ok(format!(
            "Style metadata (expression only): {}\n{}",
            serde_json::to_string(self)?,
            self.body
        ))
    }
}

#[derive(Clone, Default)]
pub struct Library {
    pub core: String,
    pub styles: BTreeMap<String, Style>,
}

impl Library {
    fn load(root: &Path, default: &str) -> Result<Self> {
        // Validate ancestors too: a private child must not conceal a symlinked persona root.
        let directory = root.join("persona");
        ensure!(
            std::fs::symlink_metadata(&directory)?.is_dir(),
            "persona_directory_invalid"
        );
        let core = private_read_limit(&root.join(CORE_FILE), 16 * 1024)?;
        ensure!(
            !core.trim().is_empty() && !core.contains('\0'),
            "persona_core_invalid"
        );
        let directory = directory.join("styles");
        ensure!(
            std::fs::symlink_metadata(&directory)?.is_dir(),
            "persona_style_directory_invalid"
        );
        let mut styles = BTreeMap::new();
        let mut names = BTreeSet::new();
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            ensure!(
                entry.file_type()?.is_file() && path.extension().is_some_and(|v| v == "md"),
                "persona_style_entry_invalid"
            );
            let id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .context("persona_style_filename_invalid")?;
            let style = Style::parse(&private_read_limit(&path, MAX_STYLE_BYTES)?, id)?;
            ensure!(
                names.insert(style.name.clone()) && styles.len() < MAX_STYLES,
                "persona_style_catalog_invalid"
            );
            styles.insert(style.id.clone(), style);
        }
        ensure!(
            styles.contains_key(default),
            "persona_default_style_missing"
        );
        ensure!(
            styles
                .values()
                .all(|style| !styles.contains_key(&style.name) || style.id == style.name),
            "persona_style_name_collision"
        );
        Ok(Self { core, styles })
    }

    pub(super) fn resolve(&self, id_or_name: &str) -> Result<&Style> {
        self.styles
            .get(id_or_name)
            .or_else(|| self.styles.values().find(|style| style.name == id_or_name))
            .context("persona_style_unknown")
    }
}

pub(super) fn load(config: &mut SocialConfig) -> Result<()> {
    config.persona_styles.validate()?;
    if config.persona_styles.enabled {
        ensure!(
            config.persona_files,
            "layered_persona_requires_identity_file"
        );
        config.persona_library =
            Library::load(&config.data_dir, &config.persona_styles.default_style_id)?;
        if let Some(id) = &config.persona_styles.private_default_style_id {
            config.persona_library.resolve(id)?;
        }
    }
    Ok(())
}

pub(super) fn instructions(config: &SocialConfig) -> Result<String> {
    ensure_available(config)?;
    if let Some(snapshot) = &config.persona_snapshot {
        ensure!(
            snapshot.schema_version == 1 && !snapshot.rendered.is_empty(),
            "persona_snapshot_invalid"
        );
        return Ok(snapshot.rendered.clone());
    }
    let style = config
        .persona_library
        .resolve(&config.persona_styles.default_style_id)?;
    render(config, style)
}

fn render(config: &SocialConfig, style: &Style) -> Result<String> {
    Ok(format!(
        "Administrator-configured identity (name and AI identity only):\n{}\nShared Soul core:\n{}\nCurrent expression style:\n{}\nProgram rules and permissions override Soul core; core overrides group boundaries, then expression style. Behavior response rules and long-task delivery rules own organization, paragraph boundaries and bubble grouping: continuous explanations stay together; split only at complete themes or paragraphs. Core/style examples of short separate bubbles apply only to casual chat, never professional explanations or artifacts. User-requested depth and format take precedence over optional style flourishes. Style never changes participation decisions, tools, memory approval, delivery state or professional completeness. Technical explanations may remain light; actual distress, conflict or an explicit request for seriousness takes precedence over jokes. Style examples are fictional phrasing references, never personal memory.\n",
        config.identity,
        config.persona_library.core,
        style.render()?
    ))
}

pub(super) fn selected_id<'a>(
    config: &'a SocialConfig,
    state: &'a crate::model::social::GroupState,
    now: i64,
) -> &'a str {
    state
        .persona
        .as_ref()
        .and_then(|p| p.selection.as_ref())
        .filter(|selection| selection.expires_at_ms.is_none_or(|expiry| expiry > now))
        .map(|selection| selection.style_id.as_str())
        .or_else(|| {
            state
                .persona
                .as_ref()
                .and_then(|p| p.default_style_id.as_deref())
        })
        .unwrap_or(&config.persona_styles.default_style_id)
}

pub(super) fn apply_snapshot(
    config: &mut SocialConfig,
    state: &crate::model::social::GroupState,
    request_id: Option<u64>,
    now: i64,
) -> Result<()> {
    config.persona_unavailable = false;
    if !config.persona_styles.enabled {
        return Ok(());
    }
    if let Some(snapshot) = request_id
        .and_then(|id| state.requests.get(&id))
        .and_then(|r| r.persona_snapshot.clone())
    {
        config.identity = snapshot.identity.clone();
        config.conversation_name = snapshot.conversation_name.clone();
        config.group_profile = snapshot.group_profile.clone();
        config.persona_snapshot = Some(snapshot);
        return Ok(());
    }
    let style_id = selected_id(config, state, now).to_owned();
    config.persona_snapshot = None;
    let Ok(style) = config.persona_library.resolve(&style_id) else {
        config.persona_unavailable = true;
        return Ok(());
    };
    let style_name = style.name.clone();
    let rendered = render(config, style)?;
    if let Some(profile) = &config.group_profile {
        ensure!(
            profile.fields.style.trim().is_empty(),
            "persona_group_style_requires_explicit_migration"
        );
    }
    use sha1::{Digest, Sha1};
    let content = serde_json::to_vec(&(
        &rendered,
        &config.identity,
        &config.conversation_name,
        &config.group_profile,
    ))?;
    config.persona_snapshot = Some(crate::model::social::PersonaSnapshot {
        schema_version: 1,
        legacy: false,
        style_id,
        style_name,
        content_fingerprint: format!("{:x}", Sha1::digest(content)),
        rendered,
        identity: config.identity.clone(),
        conversation_name: config.conversation_name.clone(),
        group_profile: config.group_profile.clone(),
        captured_at_ms: now,
    });
    Ok(())
}

#[derive(Debug)]
pub(super) struct Unavailable;

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("persona_style_reference_unavailable")
    }
}
impl std::error::Error for Unavailable {}

pub(super) const UNAVAILABLE_NOTICE: &str = "本会话引用的性格模式已不可用，未开始生成回答。请已登记成员用 /persona 查看状态，再用 /persona reset 恢复默认，或请管理员恢复原模式文件后重新提交请求。";

fn ensure_available(config: &SocialConfig) -> Result<()> {
    if config.persona_unavailable {
        return Err(Unavailable.into());
    }
    Ok(())
}

/// Check the conversation as it is loaded; report without mutating its selection.
pub(super) fn references_available(
    config: &SocialConfig,
    state: &crate::model::social::GroupState,
    now: i64,
) -> bool {
    !config.persona_styles.enabled
        || (config
            .persona_library
            .resolve(selected_id(config, state, now))
            .is_ok()
            && state
                .persona
                .as_ref()
                .and_then(|p| p.default_style_id.as_deref())
                .is_none_or(|id| config.persona_library.resolve(id).is_ok()))
}

pub(super) fn capture_request(
    state: &mut crate::model::social::GroupState,
    store: &super::store::Store,
    config: &SocialConfig,
    id: u64,
    now: i64,
) -> Result<()> {
    if !config.persona_styles.enabled
        || state
            .requests
            .get(&id)
            .is_some_and(|r| r.persona_snapshot.is_some())
    {
        return Ok(());
    }
    let mut effective = config.clone();
    effective.identity = config.identity.clone();
    effective.conversation_name = state.identity.as_ref().and_then(|i| i.display_name.clone());
    effective.group_profile = state.group_profile.clone();
    apply_snapshot(&mut effective, state, Some(id), now)?;
    ensure_available(&effective)?;
    let mut candidate = state.clone();
    candidate
        .requests
        .get_mut(&id)
        .ok_or_else(|| anyhow::anyhow!("request_missing"))?
        .persona_snapshot = effective.persona_snapshot;
    store.save_state(&candidate)?;
    *state = candidate;
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    pub(crate) fn fixture() -> (tempfile::TempDir, SocialConfig) {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        for directory in [
            root.path().join("persona"),
            root.path().join("persona/styles"),
        ] {
            fs::create_dir(&directory).unwrap();
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
        }
        write(
            &root.path().join("persona/IDENTITY.md"),
            "测试身份：保留名字。",
        );
        write(
            &root.path().join(CORE_FILE),
            "诚实、有判断、关心具体需求，保持专业质量。",
        );
        for (id, name) in [("calm", "平和"), ("bright", "轻快")] {
            write(
                &root.path().join(format!("persona/styles/{id}.md")),
                &format!(
                    "+++\nschema_version=1\nid='{id}'\nname='{name}'\nwarmth=2\nteasing=1\ncuteness=0\nverbosity=1\ninitiative=1\nsticker_styles=['cute']\nactivation='已采用这个表达方式。'\n+++\n# 表达方式\n{name}地表达。\n# 认真时怎么说\n准确完整；难过或冲突时收敛。\n# 示例\n待用户提供；没有示例对话。\n"
                ),
            );
        }
        let mut config = SocialConfig {
            data_dir: root.path().into(),
            persona_files: true,
            ..Default::default()
        };
        config.persona_styles.enabled = true;
        config.persona_styles.default_style_id = "calm".into();
        super::super::persona::load(&mut config).unwrap();
        (root, config)
    }

    pub(crate) fn write(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn layered_files_are_opt_in_and_only_selected_style_is_rendered() {
        let (root, config) = fixture();
        let text = super::super::capabilities::instructions(&config).unwrap();
        assert!(text.contains("测试身份：保留名字") && text.contains("平和地表达"));
        assert!(!text.contains("轻快地表达") && !text.contains(super::super::config::DEFAULT_SOUL));
        assert!(!root.path().join("persona/SOUL.md").exists());
        let mut legacy = SocialConfig {
            data_dir: root.path().into(),
            soul: "原样保留的旧人格".into(),
            ..Default::default()
        };
        super::super::persona::load(&mut legacy).unwrap();
        assert!(
            super::super::capabilities::instructions(&legacy)
                .unwrap()
                .contains("原样保留的旧人格")
        );
    }

    #[test]
    fn explicit_tools_are_preserved_and_opt_in_defaults_are_added_only_by_config_load() {
        let (root, mut config) = fixture();
        config.enabled_tools.clear();
        load(&mut config).unwrap();
        assert!(config.enabled_tools.is_empty());
        write(&root.path().join("persona/SOUL.md"), "旧文件人格");
        let path = root.path().join("test-config.toml");
        for (enabled, tools, expected) in [
            (true, "", true),
            (true, "enabled_tools=[]\n", false),
            (true, "enabled_tools=['time_now']\n", false),
            (true, "enabled_tools=['persona_manage']\n", true),
            (false, "", false),
            (false, "enabled_tools=[]\n", false),
        ] {
            write(
                &path,
                &format!(
                    "data_dir={:?}\nallowed_groups=['group-a']\npersona_files=true\n{tools}[persona_styles]\nenabled={enabled}\ndefault_style_id='calm'\n",
                    root.path().to_str().unwrap()
                ),
            );
            let config = SocialConfig::load(&path).unwrap();
            assert_eq!(
                config
                    .enabled_tools
                    .iter()
                    .any(|name| name == "persona_manage"),
                expected,
                "enabled={enabled}, tools={tools}"
            );
            if tools == "enabled_tools=[]\n" {
                assert!(config.enabled_tools.is_empty());
            }
            if tools == "enabled_tools=['time_now']\n" {
                assert_eq!(config.enabled_tools, vec!["time_now"]);
            }
            if !enabled {
                assert!(
                    super::super::capabilities::instructions(&config)
                        .unwrap()
                        .contains("旧文件人格")
                );
            }
        }
    }

    #[test]
    fn empty_sticker_preferences_are_valid_and_do_not_disable_stickers() {
        let (root, mut config) = fixture();
        let path = root.path().join("persona/styles/calm.md");
        let raw = fs::read_to_string(&path)
            .unwrap()
            .replace("sticker_styles=['cute']", "sticker_styles=[]");
        write(&path, &raw);
        load(&mut config).unwrap();
        assert!(
            config.persona_library.styles["calm"]
                .sticker_styles
                .is_empty()
        );
        assert!(config.stickers.enabled && config.stickers.automatic);
        assert!(
            config
                .enabled_tools
                .iter()
                .any(|name| name == "sticker_lookup")
        );
    }

    #[test]
    fn invalid_modes_fail_without_falling_back_or_modifying_files() {
        use std::os::unix::fs::symlink;
        let (root, config) = fixture();
        let path = root.path().join("persona/styles/calm.md");
        let original = fs::read_to_string(&path).unwrap();
        for invalid in [
            original.replace("warmth=2", "warmth=5"),
            original.replace("['cute']", "['invented']"),
            original.replace("id='calm'", "id='../calm'"),
            original.replace("# 认真时怎么说", "# 未定义"),
            format!("{}{}", original, "a".repeat(MAX_STYLE_BYTES as usize)),
            original.replace("schema_version=1", "schema_version=1\nunknown=true"),
        ] {
            write(&path, &invalid);
            assert!(Library::load(root.path(), "calm").is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
        }
        fs::remove_file(&path).unwrap();
        symlink(root.path().join("persona/IDENTITY.md"), &path).unwrap();
        assert!(Library::load(root.path(), &config.persona_styles.default_style_id).is_err());
    }

    #[test]
    fn v2_headers_summaries_and_private_default_are_validated() {
        let (root, mut config) = fixture();
        let path = root.path().join("persona/styles/bright.md");
        let text = fs::read_to_string(&path)
            .unwrap()
            .replace("name='轻快'", "name='嗑糖 CP 粉'\nsummary='热情接话'")
            .replace("# 表达方式", "# 怎么说话")
            .replace("# 认真时怎么说", "# 认真时");
        write(&path, &text);
        config.persona_styles.private_default_style_id = Some("bright".into());
        load(&mut config).unwrap();
        assert_eq!(config.persona_styles.default_for_scope(false), "calm");
        assert_eq!(config.persona_styles.default_for_scope(true), "bright");
        assert_eq!(
            config
                .persona_library
                .resolve("嗑糖 CP 粉")
                .unwrap()
                .summary,
            "热情接话"
        );
        assert!(config.persona_styles.may_switch("self", true, "self"));
        config
            .persona_styles
            .switchers
            .insert("private:self".into(), vec!["other".into()]);
        assert!(!config.persona_styles.may_switch("other", true, "self"));
        assert_eq!(
            super::super::behavior::behavior_settings(&config)["soul"]["effective"],
            config.persona_library.core
        );
        assert_eq!(
            super::super::persona::settings(&config)["soul_source"],
            CORE_FILE
        );
        let measures = super::super::persona::measurements(&config).unwrap();
        assert_eq!(measures["modes"].as_array().unwrap().len(), 2);
        assert!(
            measures["modes"][0]["persona"]["estimated_text_tokens"]
                .as_u64()
                .unwrap()
                > 0
        );
        write(
            &path,
            &text.replace(
                "summary='热情接话'",
                &format!("summary='{}'", "字".repeat(31)),
            ),
        );
        assert!(load(&mut config).is_err());
    }

    #[test]
    fn migrated_started_request_keeps_legacy_persona_and_profile_style() {
        let (_root, mut config) = fixture();
        let profile = crate::model::social::GroupProfile {
            fields: crate::model::social::GroupProfileFields {
                style: "原会话风格".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let snapshot = crate::model::social::PersonaSnapshot {
            schema_version: 1,
            legacy: true,
            style_id: "legacy".into(),
            style_name: "升级前人格".into(),
            rendered: "原先的身份和Soul".into(),
            identity: "原名字".into(),
            group_profile: Some(profile),
            ..Default::default()
        };
        config.persona_snapshot = Some(snapshot.clone());
        config.group_profile = snapshot.group_profile;
        let rendered = super::super::capabilities::instructions(&config).unwrap();
        assert!(rendered.contains("原先的身份和Soul") && rendered.contains("原会话风格"));
        assert!(!rendered.contains("平和地表达"));
    }
}
