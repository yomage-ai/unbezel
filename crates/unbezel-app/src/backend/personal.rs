//! Only an explicit, two-sided pairing can create membership. Discovery is a
//! source of candidate addresses and cannot grant any access.
use super::{
    AppConfig, BackendState, DeviceId, Duration, HubCommand, InternalEvent, NodeIdentity,
    PeerSession, PersonalLink, PersonalSpace, QuicNode, SocketAddr, default_identity_path, time,
    timeout,
};

pub(super) struct Retry {
    next: Option<time::Instant>,
    failures: u32,
}

pub(super) fn open(config: &AppConfig) -> Result<(NodeIdentity, PersonalSpace), String> {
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
    Ok((identity, personal))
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
        self.personal
            .devices()
            .into_iter()
            .filter(|d| !d.paused)
            .map(|d| d.fingerprint)
            .collect()
    }

    pub(super) fn personal_result(&mut self, result: Result<(), String>) {
        if let Err(error) = result {
            self.push_toast("error", "个人空间操作失败", &error, None);
        }
        self.refresh_personal();
    }

    pub(super) fn refresh_personal(&mut self) {
        let is_joined = self.personal.joined() && !self.personal.is_blocked();
        if self.personal_was_joined && !is_joined {
            self.purge_local_bootstrap_relay();
        }
        self.personal_was_joined = is_joined;

        let revision = (self.personal.revision(), self.personal.relay_revision());
        if revision == self.personal_revision {
            return;
        }
        self.personal_revision = revision;
        self.publish_personal_update();
        self.tea.engine.reconcile();
        if self.personal.has_history() {
            let personal = self.personal.clone();
            if !personal.is_blocked() && !self.config.personal_space_migrated {
                self.config.personal_space_migrated = true;
                self.persist_config();
            }
            self.trust_store.sync_approved_codes(self.approved_codes());
            self.peer_fingerprints.retain(|id, fp| {
                let signed = fp.to_ascii_lowercase();
                let stop_signed = personal.has_seen(&signed)
                    && (personal.is_blocked() || (personal.joined() && !personal.allows(&signed)));
                if !stop_signed {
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
        self.recompute_relay_discovered_peers_from_cache();
        self.recompute_wan_peers();
        if self.in_flight_personal_admissions == 0 {
            self.reconcile_relay_if_effective_changed();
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
            self.relay
                .lan_upgrade_attempts
                .remove(&fp.to_ascii_lowercase());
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
        self.admit_personal(None, mode, dial, None, async move {
            connect(node, addresses, &key, mode).await
        });
    }

    pub(super) fn accept_personal(
        &mut self,
        session: PeerSession,
        listener_gen: Option<u64>,
        relay_lease: Option<(u64, u32, unbezel_transport::RelayControlEndpoint)>,
    ) {
        let Some(mode) = session.personal_link() else {
            return;
        };
        self.admit_personal(
            listener_gen,
            mode,
            None,
            relay_lease,
            async move { Ok(session) },
        );
    }

    fn admit_personal(
        &mut self,
        listener_gen: Option<u64>,
        mode: PersonalLink,
        dial: Option<String>,
        relay_lease: Option<(u64, u32, unbezel_transport::RelayControlEndpoint)>,
        connection: impl Future<Output = Result<PeerSession, String>> + Send + 'static,
    ) {
        self.in_flight_personal_admissions = self.in_flight_personal_admissions.saturating_add(1);
        let space = self.personal.clone();
        let device = self.local_device.clone();
        let tx = self.internal_tx.clone();
        let session_gen = self.session_gen;
        let manual = mode == PersonalLink::Pair;
        tokio::spawn(async move {
            let result = async {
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
                counted_admission: true,
                dial,
                relay_lease,
                result,
            });
        });
    }
}
