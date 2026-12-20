//! Each member reports only its own updater result. Forwarding a report never
//! refreshes its timestamp or makes the reporting device reachable.
use super::{PersonalSpace, Result, State, encode, sign};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};
use unbezel_proto::{DeviceUpdateStatus, Platform, UpdateStage, UpdateTriggerRequest};

const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const CLOCK_SKEW_MS: u64 = 5 * 60 * 1000;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub current: String,
    pub channel: String,
    pub available: Option<String>,
    pub stage: UpdateStage,
    pub installable: bool,
    pub at_ms: u64,
}

impl UpdateInfo {
    pub fn desktop(status: &DeviceUpdateStatus, channel: &str) -> Self {
        Self {
            current: status.current_version.clone(),
            channel: channel.to_owned(),
            available: status.available_version.clone(),
            stage: status.stage,
            installable: status.self_update_supported,
            at_ms: status.updated_at_ms,
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        let version = |s: &str| s.len() <= 96 && semver::Version::parse(s).is_ok();
        if !version(&self.current)
            || self.available.as_deref().is_some_and(|s| !version(s))
            || self.channel.is_empty()
            || self.channel.len() > 48
            || !self
                .channel
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
            || self.at_ms == 0
        {
            return Err("设备更新报告无效".into());
        }
        Ok(())
    }

    fn fresh(&self, now: u64) -> bool {
        self.validate().is_ok()
            && self.at_ms <= now.saturating_add(CLOCK_SKEW_MS)
            && now.saturating_sub(self.at_ms) < DAY_MS
    }

    fn available(&self, now: u64) -> Option<&str> {
        let next = self.available.as_deref()?;
        (self.stage == UpdateStage::Available
            && self.fresh(now)
            && semver::Version::parse(next)
                .ok()?
                .cmp_precedence(&semver::Version::parse(&self.current).ok()?)
                .is_gt())
        .then_some(next)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Body {
    space: String,
    fingerprint: String,
    admission: String,
    sequence: u64,
    info: UpdateInfo,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Report {
    body: Body,
    signature: String,
}

pub(super) type Reports = BTreeMap<String, Report>;

impl Report {
    pub(super) fn sequence(&self) -> u64 {
        self.body.sequence
    }

    fn bytes(body: &Body) -> Result<Vec<u8>> {
        encode(&("unbezel/device-update/v1", body))
    }
}

impl State {
    pub(super) fn apply_reports(&mut self, incoming: Vec<Report>) -> Result<()> {
        for report in incoming {
            let b = &report.body;
            let Some(member) = self.roster.members.get(&b.fingerprint) else {
                continue;
            };
            if self.roster.space.as_ref() != Some(&b.space)
                || member.admission != b.admission
                || b.sequence == 0
                || self.reports.get(&b.fingerprint).is_some_and(|prev| {
                    prev.body.admission == b.admission && prev.sequence() >= b.sequence
                })
            {
                continue;
            }
            b.info.validate()?;
            member
                .device
                .verify(&Report::bytes(b)?, &report.signature)?;
            self.reports.insert(b.fingerprint.clone(), report);
        }
        Ok(())
    }

    pub(super) fn reconcile_reports(&mut self, owner: &str) {
        let active = self.roster.members.contains_key(owner);
        self.reports.retain(|fp, r| {
            active
                && self.roster.space.as_ref() == Some(&r.body.space)
                && self
                    .roster
                    .members
                    .get(fp)
                    .is_some_and(|m| m.admission == r.body.admission)
        });
    }
}

/// The complete set of fields that must still match when a user confirms.
/// No field from this token is used as an unverified network destination.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateTarget {
    pub fingerprint: String,
    admission: String,
    pub generation: u64,
    sequence: u64,
    pub version: String,
    pub channel: String,
}

impl UpdateTarget {
    pub fn request(&self) -> UpdateTriggerRequest {
        UpdateTriggerRequest {
            request_id: self.sequence,
            target_version: Some(self.version.clone()),
            channel: self.channel.clone(),
            manifest_url: None,
            check_only: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceUpdate {
    pub fingerprint: String,
    pub name: String,
    pub platform: Platform,
    pub local: bool,
    pub online: bool,
    pub paused: bool,
    pub current: Option<String>,
    pub channel: Option<String>,
    pub available: Option<String>,
    pub stage: UpdateStage,
    pub target: Option<UpdateTarget>,
}

impl DeviceUpdate {
    pub fn version_line(&self, prefix: &str) -> String {
        use std::fmt::Write;
        let mut line = prefix.to_owned();
        if let Some(v) = &self.current {
            let _ = write!(line, " · v{v}");
        }
        if let Some(v) = &self.available {
            let _ = write!(line, " → v{v}");
        }
        if let Some(c) = &self.channel {
            let _ = write!(line, " · {c}");
        }
        line
    }

    pub fn label(&self) -> &'static str {
        if self.stage == UpdateStage::Idle {
            "待检查"
        } else if self.available.is_some() && self.online && self.target.is_none() {
            "请在设备上更新"
        } else if self.target.is_some() {
            "可更新"
        } else {
            self.stage.label()
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Updates {
    pub devices: Vec<DeviceUpdate>,
    pub found: usize,
    pub ready: usize,
}

impl Updates {
    pub fn targets(&self) -> Vec<UpdateTarget> {
        self.devices
            .iter()
            .filter_map(|r| r.target.clone())
            .collect()
    }

    pub fn confirmed<'a>(
        &'a self,
        selected: &[UpdateTarget],
    ) -> impl Iterator<Item = &'a DeviceUpdate> {
        self.devices
            .iter()
            .filter(move |row| row.target.as_ref().is_some_and(|t| selected.contains(t)))
    }

    pub fn notice(&self, skipped: Option<&str>) -> Option<&str> {
        self.devices
            .iter()
            .filter_map(|r| r.available.as_deref())
            .find(|v| Some(*v) != skipped)
    }

    pub fn local_notice(&self, skipped: Option<&str>) -> Option<&str> {
        self.devices
            .iter()
            .find(|r| r.local)
            .and_then(|r| r.available.as_deref())
            .filter(|v| Some(*v) != skipped)
    }

    pub fn summary(&self) -> String {
        format!("{} 台有更新，当前可更新 {} 台", self.found, self.ready)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add(
        &mut self,
        fingerprint: &str,
        admission: &str,
        sequence: u64,
        name: &str,
        platform: Platform,
        local: bool,
        paused: bool,
        generation: Option<u64>,
        info: Option<&UpdateInfo>,
        now: u64,
    ) {
        if self.devices.iter().any(|d| d.fingerprint == fingerprint) {
            return;
        }
        let online = generation.is_some() && !paused;
        let available = info.and_then(|i| i.available(now));
        let stage = info
            .filter(|i| i.fresh(now))
            .map_or(UpdateStage::Idle, |i| match i.stage {
                UpdateStage::Available if available.is_none() => UpdateStage::Idle,
                stage
                    if stage.is_busy()
                        && (!online || now.saturating_sub(i.at_ms) > CLOCK_SKEW_MS) =>
                {
                    UpdateStage::Idle
                }
                stage => stage,
            });
        let target = available
            .zip(info)
            .filter(|(_, i)| {
                online && i.installable && matches!(platform, Platform::Windows | Platform::MacOs)
            })
            .map(|(version, i)| UpdateTarget {
                fingerprint: fingerprint.into(),
                admission: admission.into(),
                generation: generation.unwrap_or_default(),
                sequence,
                version: version.to_owned(),
                channel: i.channel.clone(),
            });
        self.found += usize::from(available.is_some());
        self.ready += usize::from(target.is_some());
        self.devices.push(DeviceUpdate {
            fingerprint: fingerprint.into(),
            name: name.into(),
            platform,
            local,
            online,
            paused,
            current: info.map(|i| i.current.clone()),
            channel: info.map(|i| i.channel.clone()),
            available: available.map(str::to_owned),
            stage,
            target,
        });
    }
}

impl PersonalSpace {
    pub fn publish_update(&self, info: &UpdateInfo) -> Result<()> {
        if !self.joined() {
            return Ok(());
        }
        info.validate()?;
        self.commit(|s| {
            let Some(me) = s.roster.members.get(&self.owner) else {
                return Ok(());
            };
            let prev = s.reports.get(&self.owner);
            if prev.is_some_and(|r| r.body.info == *info) {
                return Ok(());
            }
            let body = Body {
                space: s.roster.space.clone().ok_or("尚未加入个人空间")?,
                fingerprint: self.owner.clone(),
                admission: me.admission.clone(),
                sequence: prev
                    .map_or(0, Report::sequence)
                    .checked_add(1)
                    .ok_or("更新报告序号超限")?,
                info: info.clone(),
            };
            let signature = sign(&self.identity, &Report::bytes(&body)?)?;
            s.reports
                .insert(self.owner.clone(), Report { body, signature });
            Ok(())
        })
    }

    pub fn updates(
        &self,
        local_name: &str,
        platform: Platform,
        local: &UpdateInfo,
        now: u64,
        online: impl Fn(&str) -> Option<u64>,
    ) -> Updates {
        let s = self.state.borrow();
        let mut view = Updates::default();
        view.add(
            &self.owner,
            "",
            local.at_ms,
            local_name,
            platform,
            true,
            false,
            Some(0),
            Some(local),
            now,
        );
        if s.active(&self.owner) {
            for (fp, member) in &s.roster.members {
                if *fp == self.owner {
                    continue;
                }
                let report = s.reports.get(fp);
                view.add(
                    fp,
                    &member.admission,
                    report.map_or(0, Report::sequence),
                    &member.device.name,
                    member.device.platform,
                    false,
                    s.paused.contains_key(fp),
                    online(fp),
                    report.map(|r| &r.body.info),
                    now,
                );
            }
        }
        view
    }

    pub fn accepts_update(&self, req: &UpdateTriggerRequest, now: u64) -> bool {
        let s = self.state.borrow();
        s.active(&self.owner)
            && req.manifest_url.is_none()
            && s.reports.get(&self.owner).is_some_and(|r| {
                let i = &r.body.info;
                r.sequence() == req.request_id
                    && req.channel == i.channel
                    && i.installable
                    && i.available(now)
                        .is_some_and(|v| req.target_version.as_deref() == Some(v))
            })
    }
}
