//! Only an explicit, two-sided pairing can create membership. Discovery is a
//! source of candidate addresses and cannot grant any access.
use super::{
    AppConfig, BackendState, DeviceId, Duration, HubCommand, InternalEvent, NodeIdentity, Path,
    PeerSession, PersonalLink, PersonalSpace, QuicNode, SocketAddr, SpaceIdentity,
    default_identity_path, default_space_path, time, timeout,
};

pub(super) struct Retry {
    next: Option<time::Instant>,
    failures: u32,
}

pub(super) fn open(
    config: &AppConfig,
) -> Result<(NodeIdentity, PersonalSpace, SpaceIdentity), String> {
    let path = AppConfig::path().with_file_name("personal-space-v1.json");
    let identity = if path.try_exists().map_err(|e| e.to_string())? {
        NodeIdentity::load_from_file(&default_identity_path())
    } else {
        if config.personal_space_migrated {
            return Err("个人空间名册缺失，已停止自动连接".into());
        }
        NodeIdentity::load_or_create(&default_identity_path(), &config.device_id)
    }
    .map_err(|e| e.to_string())?;
    let personal = PersonalSpace::open(path, identity.clone())?;
    if config.personal_space_migrated && !personal.has_history() {
        return Err("个人空间名册为空，已停止自动连接".into());
    }
    let legacy = SpaceIdentity::load_or_create(&default_space_path()).map_err(|e| e.to_string())?;
    Ok((identity, personal, legacy))
}

fn backup(path: &Path) -> std::io::Result<()> {
    let dest = path.with_file_name("before-personal-space-v1.json");
    if !path.try_exists()? || dest.try_exists()? {
        return Ok(());
    }
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().ok_or(std::io::ErrorKind::InvalidInput)?)?;
    std::io::copy(&mut std::fs::File::open(path)?, &mut tmp)?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(dest) {
        Ok(_) => Ok(()),
        Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err.error),
    }
}

async fn connect(
    node: QuicNode,
    addresses: Vec<String>,
    expected: &str,
    mode: PersonalLink,
) -> Result<PeerSession, String> {
    let mut error = "没有可用的设备地址".to_owned();
    for addr in addresses
        .iter()
        .filter_map(|s| s.parse::<SocketAddr>().ok())
        .take(6)
    {
        match timeout(Duration::from_secs(4), node.connect_personal(addr, mode)).await {
            Ok(Ok(session)) => {
                let peer = session.remote_fingerprint();
                let key = match mode {
                    PersonalLink::Pair => peer.short_code(),
                    PersonalLink::Resume => peer.full_hex(),
                };
                if !key.eq_ignore_ascii_case(expected) || session.personal_link() != Some(mode) {
                    session.close("personal identity mismatch");
                    return Err("对方身份已变化，请重新核对配对码".into());
                }
                return Ok(session);
            }
            Ok(Err(e)) => error = e.to_string(),
            Err(_) => error = "连接超时".into(),
        }
    }
    Err(format!("请确认对方已升级并允许连接。{error}"))
}

impl BackendState {
    pub(super) fn approved_codes(&self) -> Vec<String> {
        self.config
            .trusted_fingerprints
            .keys()
            .cloned()
            .chain(
                self.personal
                    .devices()
                    .into_iter()
                    .filter(|d| !d.paused)
                    .map(|d| d.fingerprint),
            )
            .collect()
    }

    pub(super) fn personal_result(&mut self, result: Result<(), String>) {
        if let Err(error) = result {
            self.push_toast("error", "个人空间操作失败", &error, None);
        }
        self.refresh_personal();
    }

    pub(super) fn refresh_personal(&mut self) {
        let revision = self.personal.revision();
        if revision == self.personal_revision {
            return;
        }
        self.personal_revision = revision;
        self.publish_personal_update();
        self.tea.engine.reconcile();
        if self.personal.has_history() {
            // Drop old grants and address retries even when an admission was
            // already revoked while this device was offline.
            let personal = self.personal.clone();
            let before = self.config.trusted_fingerprints.len() + self.config.peer_profiles.len();
            self.config
                .trusted_fingerprints
                .retain(|fp, _| !personal.has_code(fp));
            self.config
                .peer_profiles
                .retain(|fp, _| !personal.has_code(fp));
            self.reconnect_targets.retain(|_, t| {
                t.expected_fingerprint
                    .as_ref()
                    .is_none_or(|fp| !personal.has_code(fp))
            });
            if !personal.is_blocked()
                && (!self.config.personal_space_migrated
                    || before
                        != self.config.trusted_fingerprints.len() + self.config.peer_profiles.len())
            {
                self.config.personal_space_migrated = true;
                self.persist_config();
            }
            self.trust_store.sync_approved_codes(self.approved_codes());
            self.peer_fingerprints.retain(|id, fp| {
                let signed = fp.to_ascii_lowercase();
                let stop_signed = personal.has_seen(&signed)
                    && (personal.is_blocked() || (personal.joined() && !personal.allows(&signed)));
                if !stop_signed && !personal.has_code(fp) {
                    return true;
                }
                if let Some(hub) = &self.hub_client {
                    let _ = hub.send(HubCommand::RemovePeer {
                        device_id: DeviceId::new(id.as_str()),
                    });
                }
                false
            });
        }
        self.push_state();
    }

    pub(super) fn drive_personal(&mut self) {
        self.refresh_personal();
        if self.reconnect_paused || self.hub_client.is_none() || !self.personal.has_history() {
            return;
        }
        let now = time::Instant::now();
        let pending = self.personal.pending_receipts();
        let candidates = self
            .discovered
            .values()
            .filter_map(|d| {
                let fp = self.personal.reconnect_candidate(&d.fingerprint)?;
                if (!self.personal.joined() && !pending.contains(&fp))
                    || self
                        .peer_fingerprints
                        .values()
                        .any(|key| key.eq_ignore_ascii_case(&fp))
                    || self
                        .personal_attempts
                        .get(&fp)
                        .is_some_and(|attempt| attempt.next.is_none_or(|next| next > now))
                {
                    return None;
                }
                let mut addresses = vec![d.addr.clone()];
                addresses.extend(d.addrs.iter().filter(|a| **a != d.addr).cloned());
                Some((fp, addresses))
            })
            .collect::<Vec<_>>();
        for (fp, addresses) in candidates {
            self.personal_attempts
                .entry(fp.clone())
                .or_insert(Retry {
                    next: None,
                    failures: 0,
                })
                .next = None;
            self.dial_personal(addresses, fp, PersonalLink::Resume);
        }
    }

    pub(super) fn finish_personal_dial(&mut self, fp: &str, success: bool) {
        if success {
            self.personal_attempts.remove(fp);
        } else if let Some(retry) = self.personal_attempts.get_mut(fp) {
            let delay = (1_u64 << retry.failures.min(5)).min(30);
            retry.failures = retry.failures.saturating_add(1);
            retry.next = Some(time::Instant::now() + Duration::from_secs(delay));
        }
    }

    pub(super) fn dial_personal(
        &mut self,
        addresses: Vec<String>,
        key: String,
        mode: PersonalLink,
    ) {
        let node = match self.ensure_client_node() {
            Ok(node) => node,
            Err(error) => {
                self.finish_personal_dial(&key, false);
                self.push_toast("error", "无法发起连接", &error, None);
                return;
            }
        };
        let dial = (mode == PersonalLink::Resume).then(|| key.clone());
        self.admit_personal(None, mode, dial, async move {
            connect(node, addresses, &key, mode).await
        });
    }

    pub(super) fn accept_personal(&self, session: PeerSession, listener_gen: u64) {
        let Some(mode) = session.personal_link() else {
            return;
        };
        self.admit_personal(Some(listener_gen), mode, None, async move { Ok(session) });
    }

    fn admit_personal(
        &self,
        listener_gen: Option<u64>,
        mode: PersonalLink,
        dial: Option<String>,
        connection: impl Future<Output = Result<PeerSession, String>> + Send + 'static,
    ) {
        let space = self.personal.clone();
        let device = self.local_device.clone();
        let tx = self.internal_tx.clone();
        let session_gen = self.session_gen;
        let manual = mode == PersonalLink::Pair;
        tokio::spawn(async move {
            let result = async {
                if manual && !space.has_history() {
                    backup(&AppConfig::path())
                        .map_err(|e| format!("未能备份旧配置，已停止加入。{e}"))?;
                }
                let session = connection.await?;
                if session.remote_device().id == device.id {
                    session.close("duplicate device name");
                    return Err("两台设备同名，请先修改其中一台的设备名".into());
                }
                space.admit(&session, &device).await?;
                Ok(session)
            }
            .await;
            let _ = tx.send(InternalEvent::PersonalReady {
                session_gen,
                listener_gen,
                manual,
                dial,
                result,
            });
        });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn backup_preserves_the_pre_migration_config_across_retries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, b"old").unwrap();
        super::backup(&path).unwrap();
        std::fs::write(&path, b"new").unwrap();
        super::backup(&path).unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("before-personal-space-v1.json")).unwrap(),
            b"old"
        );
    }
}
