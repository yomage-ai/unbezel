//! Only a single explicitly recognized `MikeTheTech` target can be borrowed.
//! Never save the temporary arrangement to the system's display database.
use super::Side;
use windows::Win32::{
    Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_0, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
        DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_PIXELFORMAT_32BPP, DISPLAYCONFIG_RATIONAL,
        DISPLAYCONFIG_ROTATION_IDENTITY, DISPLAYCONFIG_SCALING_PREFERRED,
        DISPLAYCONFIG_SCANLINE_ORDERING_UNSPECIFIED, DISPLAYCONFIG_SOURCE_MODE,
        DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
        QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS, QUERY_DISPLAY_CONFIG_FLAGS, QueryDisplayConfig,
        SDC_APPLY, SDC_USE_SUPPLIED_DISPLAY_CONFIG, SDC_VALIDATE, SetDisplayConfig,
    },
    Foundation::{ERROR_INSUFFICIENT_BUFFER, POINTL, RECT},
    Graphics::Gdi::{DISPLAYCONFIG_PATH_ACTIVE, DISPLAYCONFIG_PATH_MODE_IDX_INVALID},
};

type Path = DISPLAYCONFIG_PATH_INFO;
type Mode = DISPLAYCONFIG_MODE_INFO;
const MISSING: &str = "未找到 MttVDD。请先安装 Virtual Display Driver 并配置一块虚拟屏。";
const CHANGED: &str = "显示器布局有变化，请检查系统显示设置后重试。";

struct Config {
    paths: Vec<Path>,
    modes: Vec<Mode>,
}

fn query(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<Config, String> {
    for _ in 0..3 {
        let (mut n, mut m) = (0, 0);
        // SAFETY: use the sizes supplied by Windows, retry on a concurrent hotplug.
        unsafe {
            GetDisplayConfigBufferSizes(flags, &raw mut n, &raw mut m)
                .ok()
                .map_err(|e| e.to_string())?;
            let mut paths = vec![Path::default(); n as usize];
            let mut modes = vec![Mode::default(); m as usize];
            let rc = QueryDisplayConfig(
                flags,
                &raw mut n,
                paths.as_mut_ptr(),
                &raw mut m,
                modes.as_mut_ptr(),
                None,
            );
            if rc == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            rc.ok().map_err(|e| e.to_string())?;
            paths.truncate(n as usize);
            modes.truncate(m as usize);
            return Ok(Config { paths, modes });
        }
    }
    Err(CHANGED.into())
}

fn device_path(p: &Path) -> String {
    let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: p.targetInfo.adapterId,
            id: p.targetInfo.id,
        },
        ..Default::default()
    };
    // SAFETY: header is the first field of the requested target-name packet.
    if unsafe { DisplayConfigGetDeviceInfo(&raw mut name.header) } != 0 {
        return String::new();
    }
    let len = name
        .monitorDevicePath
        .iter()
        .position(|&x| x == 0)
        .unwrap_or(name.monitorDevicePath.len());
    String::from_utf16_lossy(&name.monitorDevicePath[..len]).to_ascii_uppercase()
}

fn is_vdd(path: &str) -> bool {
    path.starts_with(r"\\?\DISPLAY#MTT1337#")
}

fn same_target(a: &Path, b: &Path) -> bool {
    a.targetInfo.id == b.targetInfo.id && a.targetInfo.adapterId == b.targetInfo.adapterId
}
fn same_source(a: &Path, b: &Path) -> bool {
    a.sourceInfo.id == b.sourceInfo.id && a.sourceInfo.adapterId == b.sourceInfo.adapterId
}

impl Config {
    fn bounds(&self, p: &Path) -> Option<RECT> {
        // SAFETY: QDC_VIRTUAL_MODE_AWARE is off. Check the discriminator before reading the union.
        let idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx };
        let m = self.modes.get(idx as usize)?;
        if m.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            return None;
        }
        let s = unsafe { m.Anonymous.sourceMode };
        let POINTL { x, y } = s.position;
        Some(RECT {
            left: x,
            top: y,
            right: x.checked_add(i32::try_from(s.width).ok()?)?,
            bottom: y.checked_add(i32::try_from(s.height).ok()?)?,
        })
    }

    fn apply(&self) -> Result<(), String> {
        for action in [SDC_VALIDATE, SDC_APPLY] {
            // SAFETY: owned CCD arrays, supplied mode indexes denote entries of this snapshot.
            let rc = unsafe {
                SetDisplayConfig(
                    Some(&self.paths),
                    Some(&self.modes),
                    SDC_USE_SUPPLIED_DISPLAY_CONFIG | action,
                )
            };
            if rc != 0 {
                return Err(format!(
                    "无法应用虚拟屏幕布局（Windows {rc}），请检查 VDD 是否支持本屏分辨率。"
                ));
            }
        }
        Ok(())
    }
}

pub(super) struct Layout {
    pub host: RECT,
    pub target: RECT,
    path: Path,
    id: String,
    original: Option<Config>,
}

fn adjacent(host: RECT, side: Side) -> RECT {
    let width = host.right - host.left;
    let left = if side == Side::Left {
        host.left - width
    } else {
        host.right
    };
    RECT {
        left,
        right: left + width,
        ..host
    }
}

impl Layout {
    fn plan(side: Side) -> Result<(Self, Config, Config), String> {
        let mut config = query(QDC_ALL_PATHS)?;
        let mut found = None;
        for p in &config.paths {
            if !p.targetInfo.targetAvailable.as_bool() {
                continue;
            }
            let id = device_path(p);
            if !is_vdd(&id) {
                continue;
            }
            if let Some((old, _)) = &found {
                if !same_target(old, p) {
                    return Err("检测到多块 VDD，请只配置一块后重试。".into());
                }
                if old.flags & DISPLAYCONFIG_PATH_ACTIVE != 0 {
                    continue;
                }
            }
            if config.paths.iter().any(|q| {
                q.flags & DISPLAYCONFIG_PATH_ACTIVE != 0 && same_source(q, p) && !same_target(q, p)
            }) {
                continue;
            }
            found = Some((*p, id));
        }
        let (mut path, id) = found.ok_or(MISSING)?;
        config
            .paths
            .retain(|p| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0);
        let original = Config {
            paths: config.paths.clone(),
            modes: config.modes.clone(),
        };
        if config.paths.iter().any(|p| {
            same_target(p, &path) && config.bounds(p).is_some_and(|r| r.left == 0 && r.top == 0)
        }) {
            return Err("请先在系统显示设置中将实体屏设为主屏。".into());
        }
        config.paths.retain(|p| !same_target(p, &path));
        let host = config
            .paths
            .iter()
            .filter_map(|p| config.bounds(p))
            .max_by_key(|r| if side == Side::Left { -r.left } else { r.right })
            .ok_or(CHANGED)?;
        let target = adjacent(host, side);
        let idx = config.modes.len() as u32;
        config.modes.push(Mode {
            infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
            id: path.sourceInfo.id,
            adapterId: path.sourceInfo.adapterId,
            Anonymous: DISPLAYCONFIG_MODE_INFO_0 {
                sourceMode: DISPLAYCONFIG_SOURCE_MODE {
                    width: (host.right - host.left) as u32,
                    height: (host.bottom - host.top) as u32,
                    pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
                    position: POINTL {
                        x: target.left,
                        y: target.top,
                    },
                },
            },
        });
        path.flags = DISPLAYCONFIG_PATH_ACTIVE;
        path.sourceInfo.Anonymous.modeInfoIdx = idx;
        path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        path.targetInfo.rotation = DISPLAYCONFIG_ROTATION_IDENTITY;
        path.targetInfo.scaling = DISPLAYCONFIG_SCALING_PREFERRED;
        path.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL::default();
        path.targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_UNSPECIFIED;
        config.paths.push(path);
        Ok((
            Self {
                host,
                target,
                path,
                id,
                original: None,
            },
            original,
            config,
        ))
    }

    // The GUI takes a disarmed snapshot before starting the worker. Only use it
    // after a confirmed attach followed by an unexpected loss of that worker.
    pub(super) fn backup(side: Side) -> Result<impl FnOnce() -> Result<(), String>, String> {
        let (mut layout, original, _) = Self::plan(side)?;
        Ok(move || {
            if layout.valid() {
                layout.original = Some(original);
                layout.restore()?;
            }
            Ok(())
        })
    }

    pub(super) fn attach(side: Side) -> Result<Self, String> {
        let (mut result, original, config) = Self::plan(side)?;
        config.apply()?;
        result.original = Some(original);
        if !result.valid() {
            return Err(CHANGED.into());
        }
        Ok(result)
    }

    pub(super) fn valid(&self) -> bool {
        query(QDC_ONLY_ACTIVE_PATHS).is_ok_and(|c| {
            c.paths.iter().any(|p| {
                same_target(p, &self.path)
                    && device_path(p) == self.id
                    && c.bounds(p) == Some(self.target)
            }) && c.paths.iter().any(|p| c.bounds(p) == Some(self.host))
        })
    }

    pub(super) fn restore(&mut self) -> Result<(), String> {
        let Some(old) = self.original.take() else {
            return Ok(());
        };
        let mut now = query(QDC_ONLY_ACTIVE_PATHS)?;
        let Some(v) = now
            .paths
            .iter()
            .find(|p| same_target(p, &self.path) && device_path(p) == self.id)
        else {
            return Ok(());
        };
        let unchanged = now.bounds(v) == Some(self.target)
            && now
                .paths
                .iter()
                .filter(|p| !same_target(p, &self.path))
                .all(|p| {
                    old.paths
                        .iter()
                        .any(|o| same_target(o, p) && old.bounds(o) == now.bounds(p))
                })
            && old
                .paths
                .iter()
                .all(|p| now.paths.iter().any(|q| same_target(q, p)));
        if unchanged {
            return old.apply();
        }
        // Never overwrite a hotplug or a user's edits with a stale global snapshot.
        if !old.paths.iter().any(|p| same_target(p, &self.path)) && now.paths.len() > 1 {
            now.paths.retain(|p| !same_target(p, &self.path));
            now.apply()?;
        }
        Ok(())
    }
}

impl Drop for Layout {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_must_be_an_exact_virtual_monitor_id() {
        assert!(is_vdd(r"\\?\DISPLAY#MTT1337#5&101"));
        assert!(!is_vdd(r"\\?\DISPLAY#MTT13370#5&101"));
        assert!(!is_vdd(r"\\?\DISPLAY#DELD180#MTT1337"));
        assert!(!is_vdd(""));
    }

    #[test]
    fn negative_origin_and_staggered_anchor_preserve_corresponding_edge() {
        let panel = RECT {
            left: -1920,
            right: 0,
            top: -210,
            bottom: 870,
        };
        let left = adjacent(panel, Side::Left);
        assert_eq!(
            (left.left, left.top, left.right, left.bottom),
            (-3840, -210, -1920, 870)
        );
        assert_eq!(adjacent(left, Side::Right), panel);
    }

    fn describe(c: &Config) -> Vec<(String, String)> {
        let mut rows: Vec<_> = c
            .paths
            .iter()
            .map(|p| (device_path(p), format!("{:?}", c.bounds(p))))
            .collect();
        rows.sort();
        rows
    }

    #[test]
    #[ignore = "requires a dedicated interactive Windows test session and built Unbezel app"]
    fn virtual_screen_worker_recovery() {
        use super::super::{Session, Status};
        use std::time::{Duration, Instant};
        let binary =
            std::env::var_os("UNBEZEL_TEST_APP").expect("path to isolated unbezel-app.exe");
        let before = describe(&query(QDC_ONLY_ACTIVE_PATHS).unwrap());
        for crash in [false, true] {
            let mut owner =
                Session::spawn(Side::Right, std::path::Path::new(&binary), |_| {}).unwrap();
            let start = Instant::now();
            loop {
                match owner.status() {
                    Status::Ready => break,
                    Status::Failed(why) => panic!("{why}"),
                    Status::Starting => assert!(start.elapsed() < Duration::from_secs(16)),
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                query(QDC_ONLY_ACTIVE_PATHS)
                    .unwrap()
                    .paths
                    .iter()
                    .any(|p| is_vdd(&device_path(p)))
            );
            eprintln!(
                "Worker received first frame after {:?}, force_exit={crash}",
                start.elapsed()
            );
            if crash {
                owner.child.kill().unwrap();
                owner.child.wait().unwrap();
            }
            owner.shutdown().unwrap();
            assert_eq!(before, describe(&query(QDC_ONLY_ACTIVE_PATHS).unwrap()));
        }
    }

    #[test]
    #[ignore = "requires a dedicated interactive Windows test session with a spare MttVDD"]
    fn virtual_screen_real_roundtrip() {
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
        };
        // SAFETY: match the mirror worker's physical pixel coordinates on this test thread.
        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let _apartment = super::super::capture::Apartment::enter().unwrap();
        let before = query(QDC_ONLY_ACTIVE_PATHS).unwrap();
        for side in [Side::Left, Side::Right] {
            let mut layout = Layout::attach(side).unwrap();
            eprintln!(
                "Attached {:?}: {:?} -> {:?}",
                side, layout.host, layout.target
            );
            {
                let mut view = super::super::capture::View::new(&layout, || false).unwrap();
                let start = std::time::Instant::now();
                while !view.refresh().unwrap() {
                    assert!(
                        start.elapsed() < std::time::Duration::from_secs(5),
                        "no WGC frame"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(8));
                }
                eprintln!("WGC/D3D11 first frame received in {:?}", start.elapsed());
                // Use synthetic positions, leaving the user's real cursor untouched.
                let edge = match side {
                    Side::Left => layout.host.left,
                    Side::Right => layout.host.right,
                };
                for x in [edge - 1, edge, edge - 1] {
                    let pointer = windows::Win32::Foundation::POINT {
                        x,
                        y: layout.host.top + 10,
                    };
                    let inside = super::super::contains(layout.target, pointer);
                    view.visible(inside).unwrap();
                    assert_eq!(
                        view.is_visible(),
                        !super::super::contains(layout.host, pointer)
                    );
                }
                view.visible(false).unwrap();
            }
            layout.restore().unwrap();
            assert_eq!(
                describe(&before),
                describe(&query(QDC_ONLY_ACTIVE_PATHS).unwrap())
            );
        }
    }
}
