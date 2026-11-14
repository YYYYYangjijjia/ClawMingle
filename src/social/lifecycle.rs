//! Service notices are explicit, model-free and independent from chat delivery.
//! Every HTTP attempt is persisted first. Unknown results are never replayed.
use super::{
    config::{SocialConfig, private_read_limit},
    store::private_directory,
};
use crate::{
    qq::{GatewayHealth, GatewayPhase, GroupSendError, QqApiClient, message_content::MessageScope},
    util::fs::atomic_write,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{oneshot, watch};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub enabled: bool,
    pub groups: Vec<String>,
    pub private_users: Vec<String>,
}
impl Settings {
    pub(super) fn validate(&self, config: &SocialConfig) -> Result<()> {
        for targets in [&self.groups, &self.private_users] {
            let mut distinct = targets.clone();
            distinct.sort();
            distinct.dedup();
            ensure!(
                targets.len() <= 8
                    && distinct.len() == targets.len()
                    && targets.iter().all(|s| !s.is_empty()
                        && s.len() <= 256
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))),
                "invalid_service_notification_targets"
            );
        }
        ensure!(
            self.groups
                .iter()
                .all(|id| config.allowed_groups.contains(id)),
            "service_notification_group_not_allowed"
        );
        ensure!(
            self.private_users.is_empty()
                || (config.private_enabled
                    && self
                        .private_users
                        .iter()
                        .all(|id| config.private_allowed_users.is_empty()
                            || config.private_allowed_users.contains(id))),
            "service_notification_private_not_allowed"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Notice {
    Started,
    Recovered,
    Disconnected,
    Stopping,
}
#[derive(Serialize, Deserialize)]
struct Attempt {
    boot: String,
    kind: Notice,
    generation: u64,
    private: bool,
    target: String,
    sequence: u32,
    result: String,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Journal {
    running: bool,
    next_sequence: u32,
    attempts: Vec<Attempt>,
}
impl Journal {
    fn load(path: &Path) -> Result<Self> {
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let mut journal: Self = serde_json::from_str(&private_read_limit(path, 256 * 1024)?)?;
        // A previous process may have died after POST and before recording ACK.
        for attempt in &mut journal.attempts {
            if attempt.result == "attempting" {
                attempt.result = "unknown".into();
            }
        }
        Ok(journal)
    }
    fn save(&self, path: &Path) -> Result<()> {
        if path.try_exists()? {
            let _ = private_read_limit(path, 256 * 1024)?;
        }
        atomic_write(path, &serde_json::to_string(self)?)
    }
    fn reserve(
        &mut self,
        boot: &str,
        kind: Notice,
        generation: u64,
        private: bool,
        target: &str,
    ) -> Result<Option<u32>> {
        if self.attempts.iter().any(|a| {
            a.boot == boot
                && a.kind == kind
                && a.generation == generation
                && a.private == private
                && a.target == target
        }) {
            return Ok(None);
        }
        self.next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("service_notification_sequence_exhausted"))?;
        if self.attempts.len() >= 64 {
            self.attempts.remove(0);
        }
        self.attempts.push(Attempt {
            boot: boot.into(),
            kind,
            generation,
            private,
            target: target.into(),
            sequence: self.next_sequence,
            result: "attempting".into(),
        });
        Ok(Some(self.next_sequence))
    }
}

fn text(kind: Notice, style: &str, interrupted: bool) -> &'static str {
    match (kind, style) {
        (Notice::Stopping, "butler") => "服务即将停止，暂时无法接收消息；恢复后我会通知你。",
        (Notice::Stopping, _) => "我先下线一下，回来再报到。没说完的，等我接上线继续聊。",
        (Notice::Disconnected, "butler") => "QQ 连接中断，正在自动重连；恢复后会再次通知。",
        (Notice::Disconnected, _) => "线路有点抽风，我正在重新接线。接好了就回来喊一声。",
        (Notice::Recovered, "butler") => "QQ 连接已恢复，可以继续联系我。",
        (Notice::Recovered, "deadpan") => "线接回来了。我在。",
        (Notice::Recovered, _) => "线接回来了，我也回来了。刚才没接上的话，继续叫我就行。",
        (Notice::Started, "butler") if interrupted => {
            "服务此前发生中断，现在已恢复；QQ 连接和心跳已确认正常。"
        }
        (Notice::Started, "deadpan") if interrupted => "刚才断线了。现在回来了。",
        (Notice::Started, "cute") if interrupted => {
            "刚才掉线了，现在接回来啦。有什么话，接着说呀。"
        }
        (Notice::Started, "butler") => "服务已启动，QQ 连接和心跳已确认正常，可以继续联系我。",
        (Notice::Started, "deadpan") => "上线了。有事叫我。",
        (Notice::Started, "cute") => "接上线啦，我回来报到。有什么话，接着说呀。",
        (Notice::Started, _) if interrupted => {
            "刚才连接中断了，现在已重新上线。我回来了，咱们接着聊。"
        }
        (Notice::Started, _) => "我回来了，线路接好，继续营业。有事叫我。",
    }
}

fn current_style(config: &SocialConfig, private: bool, target: &str) -> Result<String> {
    if !config.persona_styles.enabled {
        return Ok(String::new());
    }
    let root = if private {
        config.data_dir.join("private")
    } else {
        config.data_dir.clone()
    };
    let path = root.join("groups").join(format!("{target}.json"));
    let mut scoped = config.clone();
    scoped.persona_styles.default_style_id =
        config.persona_styles.default_for_scope(private).into();
    let state = if path.try_exists()? {
        let doc: serde_json::Value =
            serde_json::from_str(&private_read_limit(&path, 64 * 1024 * 1024)?)?;
        serde_json::from_value(
            doc.get("state")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("service_notification_state_invalid"))?,
        )?
    } else {
        crate::model::social::GroupState::default()
    };
    Ok(
        super::persona_styles::selected_id(&scoped, &state, chrono::Utc::now().timestamp_millis())
            .into(),
    )
}

struct Notifier {
    config: Arc<SocialConfig>,
    qq: Arc<QqApiClient>,
    path: PathBuf,
    boot: String,
    journal: Journal,
    interrupted: bool,
}
impl Notifier {
    fn start(config: Arc<SocialConfig>, qq: Arc<QqApiClient>, path: PathBuf) -> Result<Self> {
        let mut journal = Journal::load(&path)?;
        let interrupted = journal.running;
        if config.service_notifications.enabled {
            journal.running = true;
            journal.save(&path)?;
        }
        Ok(Self {
            config,
            qq,
            path,
            boot: ulid::Ulid::new().to_string(),
            journal,
            interrupted,
        })
    }
    async fn send(
        &mut self,
        kind: Notice,
        generation: u64,
        mut stop: Option<&mut oneshot::Receiver<()>>,
    ) -> Result<bool> {
        if !self.config.service_notifications.enabled {
            return Ok(false);
        }
        let mut pending = tokio::task::JoinSet::new();
        for (private, targets) in [
            (false, &self.config.service_notifications.groups),
            (true, &self.config.service_notifications.private_users),
        ] {
            for target in targets {
                let Some(sequence) = self
                    .journal
                    .reserve(&self.boot, kind, generation, private, target)?
                else {
                    continue;
                };
                // If storage fails, no HTTP call is made. Each target is independent.
                self.journal.save(&self.path)?;
                let style = match current_style(&self.config, private, target) {
                    Ok(style) => style,
                    Err(_) => {
                        self.journal
                            .attempts
                            .last_mut()
                            .expect("attempt reserved")
                            .result = "local_state_unavailable".into();
                        self.journal.save(&self.path)?;
                        eprintln!(
                            "ClawMingle service notice: local conversation state unavailable"
                        );
                        continue;
                    }
                };
                let content = text(kind, &style, self.interrupted);
                let qq = self.qq.clone();
                let target = target.clone();
                pending.spawn(async move {
                    let scope = if private {
                        MessageScope::Private
                    } else {
                        MessageScope::Group
                    };
                    let result = tokio::time::timeout(
                        Duration::from_secs(8),
                        qq.send_proactive_text(scope, &target, sequence, content),
                    )
                    .await;
                    let outcome = match result {
                        Ok(Ok(_)) => "sent".to_owned(),
                        Ok(Err(GroupSendError::NotSent { .. })) => "not_sent".to_owned(),
                        Ok(Err(GroupSendError::Rejected { status, code })) => {
                            format!("rejected_http_{status}_code_{}", code.unwrap_or(0))
                        }
                        Ok(Err(GroupSendError::Unknown { .. })) | Err(_) => "unknown".to_owned(),
                    };
                    (sequence, outcome)
                });
            }
        }
        loop {
            let next = if let Some(stop) = stop.as_mut() {
                tokio::select! {
                    biased;
                    _ = &mut **stop => {
                        pending.shutdown().await;
                        for attempt in &mut self.journal.attempts {
                            if attempt.boot == self.boot && attempt.result == "attempting" { attempt.result = "unknown".into(); }
                        }
                        self.journal.save(&self.path)?;
                        return Ok(true);
                    }
                    next = pending.join_next() => next,
                }
            } else {
                pending.join_next().await
            };
            let Some(result) = next else {
                break;
            };
            let (sequence, outcome) = result?;
            if let Some(attempt) = self
                .journal
                .attempts
                .iter_mut()
                .find(|a| a.sequence == sequence)
            {
                attempt.result = outcome.clone();
            }
            self.journal.save(&self.path)?;
            // Intentionally excludes target IDs, content, tokens and raw errors.
            eprintln!("ClawMingle service notice: {kind:?} {outcome}");
        }
        Ok(false)
    }
}

/// Never shares an await with gateway persistence ACKs or the conversation workers.
pub(super) async fn run(
    config: Arc<SocialConfig>,
    qq: Arc<QqApiClient>,
    mut health: watch::Receiver<GatewayHealth>,
    mut stop: oneshot::Receiver<()>,
) -> Result<()> {
    let root = config.data_dir.join("runtime/connection");
    private_directory(&root)?;
    let mut notifier = Notifier::start(config, qq, root.join("notifications.json"))?;
    let mut health_open = true;
    let mut generation = 0;
    let mut outage: Option<tokio::time::Instant> = None;
    let mut warned = false;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut written_health = String::new();
    let mut stopping = false;
    loop {
        if !stopping {
            tokio::select! {
                biased;
                _ = &mut stop => stopping = true,
                changed = health.changed(), if health_open => { if changed.is_err() { health_open = false; } }
                _ = tick.tick() => {}
            }
        }
        if stopping {
            notifier.send(Notice::Stopping, generation, None).await?;
            notifier.journal.running = false;
            if notifier.config.service_notifications.enabled {
                notifier.journal.save(&notifier.path)?;
            }
            let mut final_health = health.borrow().clone();
            final_health.phase = GatewayPhase::Stopped;
            final_health.updated_at_ms = chrono::Utc::now().timestamp_millis();
            atomic_write(
                &root.join("health.json"),
                &serde_json::to_string(&final_health)?,
            )?;
            return Ok(());
        }
        let mut latest = health.borrow().clone();
        if !health_open {
            latest.phase = GatewayPhase::Stopped;
        }
        let encoded = serde_json::to_string(&latest)?;
        if encoded != written_health {
            atomic_write(&root.join("health.json"), &encoded)?;
            written_health = encoded;
        }
        if latest.phase == GatewayPhase::Healthy {
            if generation == 0 {
                stopping = notifier
                    .send(Notice::Started, latest.generation, Some(&mut stop))
                    .await?;
            } else if latest.generation != generation && warned {
                stopping = notifier
                    .send(Notice::Recovered, latest.generation, Some(&mut stop))
                    .await?;
            }
            generation = latest.generation;
            outage = None;
            warned = false;
        } else {
            let since = outage.get_or_insert_with(tokio::time::Instant::now);
            if !warned && since.elapsed() >= Duration::from_secs(60) {
                stopping = notifier
                    .send(Notice::Disconnected, latest.generation, Some(&mut stop))
                    .await?;
                warned = true;
            }
        }
    }
}

pub(super) async fn shutdown_signal() -> Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! { result = tokio::signal::ctrl_c() => result?, _ = terminate.recv() => {} }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };
    fn private_temp() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        temp
    }
    fn config(root: &Path) -> SocialConfig {
        SocialConfig {
            data_dir: root.into(),
            allowed_groups: vec!["group-1".into()],
            service_notifications: Settings {
                enabled: true,
                groups: vec!["group-1".into()],
                private_users: vec!["owner-1".into()],
            },
            ..Default::default()
        }
    }
    async fn client(server: &MockServer) -> Arc<QqApiClient> {
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"access_token":"test-token","expires_in":7200}),
                ),
            )
            .mount(server)
            .await;
        Arc::new(
            QqApiClient::new(crate::config::QqConfig {
                api_base_url: server.uri(),
                token_url: format!("{}/token", server.uri()),
                app_id: "test-app".into(),
                app_secret: "YOUR_APP_SECRET".into(),
            })
            .unwrap(),
        )
    }
    #[test]
    fn targets_are_explicit_and_cannot_broaden_contact_permissions() {
        let temp = private_temp();
        let mut c = config(temp.path());
        assert!(c.service_notifications.validate(&c).is_ok());
        c.service_notifications.groups.push("other-group".into());
        assert!(c.service_notifications.validate(&c).is_err());
        c.service_notifications.groups.pop();
        c.private_enabled = false;
        assert!(c.service_notifications.validate(&c).is_err());
        c.private_enabled = true;
        c.private_allowed_users = vec!["someone-else".into()];
        assert!(c.service_notifications.validate(&c).is_err());
        assert!(Settings::default().groups.is_empty());
        assert!(Settings::default().private_users.is_empty());
    }
    #[test]
    fn crash_marks_attempt_unknown_and_never_reuses_a_sequence() {
        let temp = private_temp();
        private_directory(temp.path()).unwrap();
        let path = temp.path().join("state.json");
        let mut journal = Journal {
            running: true,
            ..Default::default()
        };
        assert_eq!(
            journal
                .reserve("boot-1", Notice::Started, 1, false, "group-1")
                .unwrap(),
            Some(1)
        );
        journal.save(&path).unwrap();
        let mut loaded = Journal::load(&path).unwrap();
        assert!(loaded.running);
        assert_eq!(loaded.attempts[0].result, "unknown");
        assert_eq!(
            loaded
                .reserve("boot-1", Notice::Started, 1, false, "group-1")
                .unwrap(),
            None
        );
        assert_eq!(
            loaded
                .reserve("boot-2", Notice::Started, 1, false, "group-1")
                .unwrap(),
            Some(2)
        );
    }
    #[tokio::test]
    async fn rejection_in_group_does_not_suppress_private_or_retry_the_transition() {
        let server = MockServer::start().await;
        let qq = client(&server).await;
        Mock::given(method("POST"))
            .and(path("/v2/groups/group-1/messages"))
            .respond_with(
                ResponseTemplate::new(403).set_body_json(serde_json::json!({"code":11243})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v2/users/owner-1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id":"notice-private","timestamp":"2026-11-14T00:00:00Z"}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let temp = private_temp();
        private_directory(temp.path()).unwrap();
        let c = Arc::new(config(temp.path()));
        let mut notifier = Notifier::start(c, qq, temp.path().join("notices.json")).unwrap();
        notifier.send(Notice::Started, 1, None).await.unwrap();
        notifier.send(Notice::Started, 1, None).await.unwrap();
        assert_eq!(notifier.journal.attempts.len(), 2);
        assert_eq!(
            notifier
                .journal
                .attempts
                .iter()
                .find(|a| a.private)
                .unwrap()
                .result,
            "sent"
        );
        assert_eq!(
            notifier
                .journal
                .attempts
                .iter()
                .find(|a| !a.private)
                .unwrap()
                .result,
            "rejected_http_403_code_11243"
        );
    }
    #[tokio::test]
    async fn startup_waits_for_health_and_shutdown_records_not_running() {
        let server = MockServer::start().await;
        let qq = client(&server).await;
        for endpoint in ["/v2/groups/group-1/messages", "/v2/users/owner-1/messages"] {
            Mock::given(method("POST"))
                .and(path(endpoint))
                .respond_with(ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"id":"notice","timestamp":"2026-11-14T00:00:00Z"}),
                ))
                .expect(2)
                .mount(&server)
                .await;
        }
        let temp = private_temp();
        private_directory(temp.path()).unwrap();
        private_directory(&temp.path().join("runtime")).unwrap();
        let c = Arc::new(config(temp.path()));
        let h = GatewayHealth {
            phase: GatewayPhase::Connecting,
            generation: 0,
            updated_at_ms: 0,
            last_heartbeat_ack_ms: None,
            last_failure: None,
        };
        let (status, receiver) = watch::channel(h);
        let (stop, stopping) = oneshot::channel();
        let runner = tokio::spawn(run(c, qq, receiver, stopping));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(server.received_requests().await.unwrap().is_empty());
        status.send_modify(|s| {
            s.phase = GatewayPhase::Healthy;
            s.generation = 1;
            s.last_heartbeat_ack_ms = Some(1);
        });
        let file = temp.path().join("runtime/connection/notifications.json");
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if file.exists()
                    && Journal::load(&file)
                        .unwrap()
                        .attempts
                        .iter()
                        .filter(|a| a.result == "sent")
                        .count()
                        == 2
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        stop.send(()).unwrap();
        runner.await.unwrap().unwrap();
        let journal = Journal::load(&file).unwrap();
        assert!(!journal.running);
        assert_eq!(journal.attempts.len(), 4);
    }
    #[tokio::test]
    async fn shutdown_cancels_in_flight_notice_without_losing_stopping_notice() {
        use wiremock::matchers::path_regex;
        let server = MockServer::start().await;
        let qq = client(&server).await;
        let ack = serde_json::json!({"id":"notice","timestamp":"2026-11-14T00:00:00Z"});
        Mock::given(method("POST"))
            .and(path_regex("^/v2/"))
            .and(|r: &wiremock::Request| {
                serde_json::from_slice::<serde_json::Value>(&r.body)
                    .ok()
                    .and_then(|v| v["content"].as_str().map(|s| s.contains("先下线")))
                    .unwrap_or(false)
            })
            .respond_with(ResponseTemplate::new(200).set_body_json(ack.clone()))
            .with_priority(1)
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex("^/v2/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(ack)
                    .set_delay(Duration::from_secs(20)),
            )
            .with_priority(2)
            .expect(2)
            .mount(&server)
            .await;
        let temp = private_temp();
        private_directory(&temp.path().join("runtime")).unwrap();
        let health = GatewayHealth {
            phase: GatewayPhase::Healthy,
            generation: 1,
            updated_at_ms: 1,
            last_heartbeat_ack_ms: Some(1),
            last_failure: None,
        };
        let (status, receiver) = watch::channel(health);
        let (stop, stopping) = oneshot::channel();
        let runner = tokio::spawn(run(Arc::new(config(temp.path())), qq, receiver, stopping));
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .filter(|r| r.url.path().starts_with("/v2/"))
                    .count()
                    == 2
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        drop(status);
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), runner)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let journal =
            Journal::load(&temp.path().join("runtime/connection/notifications.json")).unwrap();
        assert!(!journal.running);
        assert_eq!(
            journal
                .attempts
                .iter()
                .filter(|a| a.kind == Notice::Started && a.result == "unknown")
                .count(),
            2
        );
        assert_eq!(
            journal
                .attempts
                .iter()
                .filter(|a| a.kind == Notice::Stopping && a.result == "sent")
                .count(),
            2
        );
    }
}
