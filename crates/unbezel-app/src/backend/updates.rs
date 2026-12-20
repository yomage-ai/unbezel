//! The UI and IPC clients see the same set that will be rechecked on dispatch.
use super::{
    BackendState, DeviceId, HubCommand, HubPeerSnapshot, PeerRelation, UpdateStage, UpdateTarget,
    UpdateTriggerRequest, now_epoch_ms, start_local_download_and_install, start_local_update_check,
};
use unbezel_runtime::personal::updates::{UpdateInfo, Updates};

#[derive(Debug, Clone)]
pub(super) struct Requester {
    pub from: DeviceId,
    pub fingerprint: String,
    pub generation: u64,
}

impl BackendState {
    fn update_info(&self) -> UpdateInfo {
        UpdateInfo::desktop(&self.local_update, &self.update_channel)
    }

    fn is_update_peer(&self, p: &HubPeerSnapshot) -> bool {
        p.connected
            && if self.personal.has_history() {
                self.personal.allows(&p.fingerprint.to_ascii_lowercase())
            } else {
                self.peer_relation_for_device(p.device.id.as_str()) == PeerRelation::Personal
            }
    }

    fn current_requester(&self, sender: &Requester) -> bool {
        self.connected_peers.iter().any(|p| {
            p.generation == sender.generation
                && p.device.id == sender.from
                && p.fingerprint.eq_ignore_ascii_case(&sender.fingerprint)
                && self.is_update_peer(p)
        })
    }

    pub(super) fn updates(&self) -> Updates {
        let now = now_epoch_ms();
        let mut view = self.personal.updates(
            self.local_device.id.as_str(),
            self.local_device.platform,
            &self.update_info(),
            now,
            |fp| {
                self.connected_peers
                    .iter()
                    .find(|p| p.connected && p.fingerprint.eq_ignore_ascii_case(fp))
                    .map(|p| p.generation)
            },
        );
        if !self.personal.has_history() {
            for p in self
                .connected_peers
                .iter()
                .filter(|p| self.is_update_peer(p))
            {
                let id = p.device.id.as_str();
                let info = self
                    .peer_updates
                    .get(id)
                    .filter(|s| s.platform == p.device.platform)
                    .map(|s| UpdateInfo::desktop(s, "stable"));
                view.add(
                    &p.fingerprint,
                    "",
                    info.as_ref().map_or(0, |s| s.at_ms),
                    id,
                    p.device.platform,
                    false,
                    false,
                    Some(p.generation),
                    info.as_ref(),
                    now,
                );
            }
        }
        view
    }

    pub(super) fn tray_update_summary(&self) -> (Option<String>, usize, bool) {
        let view = self.updates();
        let notice = view.notice(self.config.skipped_update_version.as_deref());
        (
            notice.map(str::to_owned),
            view.found,
            view.devices.iter().any(|d| d.online && d.stage.is_busy()),
        )
    }

    pub(super) fn publish_personal_update(&self) {
        let mut info = self.update_info();
        info.installable &= self.config.allow_remote_update;
        if let Err(error) = self.personal.publish_update(&info) {
            self.push_toast("warn", "设备状态未保存", &error, None);
        }
    }

    pub(super) fn broadcast_local_update_status(&self) {
        if self.personal.has_history() {
            self.publish_personal_update();
        } else if let Some(hub) = &self.hub_client {
            for peer in self
                .connected_peers
                .iter()
                .filter(|p| self.is_update_peer(p))
            {
                let _ = hub.send(HubCommand::IfCurrent {
                    device: peer.device.id.clone(),
                    generation: peer.generation,
                    command: Box::new(HubCommand::SendUpdateStatus {
                        target: peer.device.id.clone(),
                        status: self.local_update.clone(),
                    }),
                });
            }
        }
    }

    fn send_update(&self, peer: &HubPeerSnapshot, request: UpdateTriggerRequest) -> bool {
        self.hub_client.as_ref().is_some_and(|hub| {
            hub.send(HubCommand::IfCurrent {
                device: peer.device.id.clone(),
                generation: peer.generation,
                command: Box::new(HubCommand::TriggerRemoteUpdate {
                    target: peer.device.id.clone(),
                    request,
                }),
            })
            .is_ok()
        })
    }

    pub(super) fn ask_peers_to_check(&self) {
        for peer in self
            .connected_peers
            .iter()
            .filter(|p| self.is_update_peer(p))
        {
            self.send_update(
                peer,
                UpdateTriggerRequest {
                    check_only: true,
                    ..Default::default()
                },
            );
        }
    }

    pub(super) fn install_confirmed(&mut self, selected: &[UpdateTarget]) {
        let view = self.updates();
        let mut sent = 0;
        let mut local = None;
        for row in view.confirmed(selected) {
            let Some(target) = &row.target else { continue };
            if row.local {
                local = self.cached_release.clone().filter(|release| {
                    !self.update_in_flight
                        && release.version == target.version
                        && release.channel == target.channel
                });
            } else if let Some(peer) = self.connected_peers.iter().find(|p| {
                p.fingerprint.eq_ignore_ascii_case(&row.fingerprint)
                    && p.generation == target.generation
                    && self.is_update_peer(p)
            }) && self.send_update(peer, target.request())
            {
                sent += 1;
            }
        }
        if sent + usize::from(local.is_some()) < selected.len() {
            self.push_toast(
                "warn",
                "部分设备状态已变化",
                "已跳过变化的设备，请重新检查。",
                None,
            );
        }
        if sent > 0 {
            self.push_toast(
                "info",
                &format!("已向 {sent} 台设备发送更新请求"),
                "各设备会再次核对版本和更新渠道。",
                None,
            );
        }
        if let Some(release) = local {
            start_local_download_and_install(self, release);
        }
    }

    pub(super) fn remote_update(&mut self, sender: Requester, request: &UpdateTriggerRequest) {
        if !self.current_requester(&sender) || self.update_in_flight {
            return;
        }
        if request.check_only {
            start_local_update_check(self, false, None);
            return;
        }
        let now = now_epoch_ms();
        let valid = self.config.allow_remote_update
            && self.local_update.stage == UpdateStage::Available
            && request.target_version.is_some()
            && request.target_version == self.local_update.available_version
            && request.channel == self.update_channel
            && request.manifest_url.is_none()
            && if self.personal.has_history() {
                self.personal.accepts_update(request, now)
            } else {
                self.updates()
                    .devices
                    .first()
                    .is_some_and(|r| r.target.is_some())
            };
        if !valid {
            self.push_log(
                "warn",
                &format!("已拒绝来自 {} 的过期或未获准更新请求", sender.from),
            );
            self.broadcast_local_update_status();
            return;
        }
        self.push_log(
            "info",
            &format!("{} 请求本机更新，正在核对版本", sender.from),
        );
        start_local_update_check(self, false, Some(sender));
    }

    pub(super) fn can_finish_remote_check(&self, sender: &Requester) -> bool {
        self.config.allow_remote_update && self.current_requester(sender)
    }
}
