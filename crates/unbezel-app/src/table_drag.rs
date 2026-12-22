//! Shared by the main table and the floating drawer. A single native drag can
//! contain several promised roots, but the sender serves the entire card once.
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, OnceLock, mpsc},
};

use tokio::sync::mpsc::UnboundedSender;
use unbezel_platform::PrepareDroppedFile;
use unbezel_transport::{sanitize_relative_path, storage::persist};

use crate::{backend::UiCommand, state::SharedTableItemInfo};

/// Parents precede children so Windows can create each folder before its files.
/// The same manifest supplies the top-level file promises on macOS.
fn promised_entries(files: &[String]) -> Result<Vec<(PathBuf, bool)>, String> {
    let mut entries = Vec::new();
    let mut seen = HashMap::new();
    for name in files {
        let path = sanitize_relative_path(name).map_err(|_| "文件名无效，无法拖出")?;
        let mut current = PathBuf::new();
        for part in &path {
            current.push(part);
            let directory = current != path;
            match seen.insert(current.clone(), directory) {
                None => entries.push((current.clone(), directory)),
                Some(true) if directory => {}
                _ => return Err("文件名重复，无法一起拖出".into()),
            }
        }
    }
    if entries.is_empty() {
        return Err("没有可拖出的文件".into());
    }
    Ok(entries)
}

fn prepare_drop(item: &SharedTableItemInfo, tx: UnboundedSender<UiCommand>) -> PrepareDroppedFile {
    let from = item.source.clone();
    let circle_id = item.circle_id.clone();
    let payload_id = item.id;
    let created_at_ms = item.created_at_ms;
    let staged = OnceLock::new();
    Arc::new(move |root| {
        // AppKit can ask for several roots concurrently, and never calls us on cancellation.
        let result = staged.get_or_init(|| {
            let (reply, rx) = mpsc::channel();
            tx.send(UiCommand::StageTableItem {
                from: from.clone(),
                circle_id: circle_id.clone(),
                payload_id,
                created_at_ms,
                reply,
            })
            .map_err(|_| "传输服务不可用".to_owned())?;
            rx.recv().map_err(|_| "来源已断开，请重新拖出".to_owned())?
        });
        result
            .as_ref()
            .map(|dir| dir.path().join(root))
            .map_err(Clone::clone)
    })
}

// An inbox directory can also contain unrelated files. Rebuild only this card's
// entries in private storage before handing a previously received folder to Finder.
fn prepare_cached_folder(names: Vec<String>, paths: Vec<PathBuf>) -> PrepareDroppedFile {
    let staged = OnceLock::new();
    Arc::new(move |root| {
        let result: &Result<tempfile::TempDir, String> = staged.get_or_init(|| {
            let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
            for (name, source) in names.iter().zip(&paths) {
                let file = dir
                    .path()
                    .join(sanitize_relative_path(name).map_err(|e| e.to_string())?);
                if let Some(parent) = file.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                std::fs::copy(source, file).map_err(|e| e.to_string())?;
            }
            Ok(dir)
        });
        result
            .as_ref()
            .map(|dir| dir.path().join(root))
            .map_err(Clone::clone)
    })
}

pub(crate) fn start(
    item: &SharedTableItemInfo,
    tx: &UnboundedSender<UiCommand>,
) -> Result<(), String> {
    let paths: Vec<_> = item.local_paths.iter().map(PathBuf::from).collect();
    let has_copy = !paths.is_empty() && paths.iter().all(|path| path.exists());
    if item.is_local && !has_copy && !item.circle_id.starts_with("tea:") {
        return Err("源文件已移动，无法拖出".into());
    }
    if has_copy && (item.is_local || paths.len() == item.files.len()) {
        if !item.is_local && item.files.iter().any(|s| s.contains('/')) {
            let entries = promised_entries(&item.files)?;
            let prepare = prepare_cached_folder(item.files.clone(), paths);
            return unbezel_platform::start_os_promised_file_drag(&entries, &prepare)
                .map_err(|e| e.to_string());
        }
        return unbezel_platform::start_os_file_drag(&paths).map_err(|e| e.to_string());
    }
    if !item.source_online {
        return Err("来源离线，请在对方上线后重试".into());
    }
    let entries = promised_entries(&item.files)?;
    unbezel_platform::start_os_promised_file_drag(&entries, &prepare_drop(item, tx.clone()))
        .map_err(|e| e.to_string())
}

/// The picker precedes the transfer. Keep the staging directory alive until
/// the chosen copy is complete, even if the drawer closes in the meantime.
pub(crate) fn save_as(item: &SharedTableItemInfo, tx: UnboundedSender<UiCommand>) {
    let Some(relative) = item
        .files
        .first()
        .and_then(|name| sanitize_relative_path(name).ok())
    else {
        return;
    };
    let Some(name) = relative
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
    else {
        return;
    };
    let local = item
        .local_paths
        .first()
        .map(PathBuf::from)
        .map(|path| {
            if path.is_dir() {
                path.join(relative.iter().skip(1).collect::<PathBuf>())
            } else {
                path
            }
        })
        .filter(|p| p.is_file());
    let prepare = prepare_drop(item, tx.clone());
    std::thread::spawn(move || {
        let Some(dest) = rfd::FileDialog::new()
            .set_title("另存茶几文件")
            .set_file_name(name)
            .save_file()
        else {
            return;
        };
        let copy = || -> Result<PathBuf, String> {
            let source = if let Some(path) = local {
                path
            } else {
                prepare(&relative)?
            };
            if source == dest {
                return Ok(dest);
            }
            let parent = dest.parent().ok_or("保存路径无效")?;
            let tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
            std::fs::copy(&source, tmp.path()).map_err(|e| e.to_string())?;
            persist(tmp, &dest).map_err(|e| e.to_string())?;
            Ok(dest)
        };
        let _ = tx.send(UiCommand::TableSaveFinished(copy()));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn promises_keep_folders_and_individual_files_separate() {
        let names = ["相册/01.jpg", "说明.txt", "相册/周末/02.jpg"].map(String::from);
        assert_eq!(
            promised_entries(&names).unwrap(),
            vec![
                ("相册".into(), true),
                (PathBuf::from("相册").join("01.jpg"), false),
                ("说明.txt".into(), false),
                (PathBuf::from("相册").join("周末"), true),
                (PathBuf::from("相册").join("周末").join("02.jpg"), false),
            ]
        );
        for bad in ["../other", "/etc", "C:\\other", "."] {
            assert!(promised_entries(&[bad.into()]).is_err());
        }
        for pair in [["a", "a/b"], ["a/b", "a"], ["a/b", "a/b"], ["a/b", "a/b/c"]] {
            assert!(promised_entries(&pair.map(String::from)).is_err());
        }
    }

    #[test]
    fn saved_folder_contains_only_files_from_this_card() {
        let local = tempfile::tempdir().unwrap();
        let file = local.path().join("photo.png");
        std::fs::write(&file, b"photo").unwrap();
        std::fs::write(local.path().join("private.txt"), b"private").unwrap();
        let prepare = prepare_cached_folder(vec!["album/photo.png".into()], vec![file.clone()]);
        let folder = prepare("album".as_ref()).unwrap();
        assert_eq!(std::fs::read(folder.join("photo.png")).unwrap(), b"photo");
        assert!(!folder.join("private.txt").exists());
        drop(prepare);
        assert!(!folder.exists());
        assert!(file.exists());
    }

    #[test]
    fn cancelled_drag_never_fetches_and_promises_share_one_request() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let item = SharedTableItemInfo::default();
        drop(prepare_drop(&item, tx.clone()));
        assert!(rx.try_recv().is_err());
        let prepare = prepare_drop(&item, tx);
        let worker = std::thread::spawn(move || {
            for name in ["a", "b"] {
                assert_eq!(prepare(name.as_ref()).unwrap_err(), "离线");
            }
        });
        let UiCommand::StageTableItem { reply, .. } = rx.blocking_recv().unwrap() else {
            panic!()
        };
        reply.send(Err("离线".into())).unwrap();
        worker.join().unwrap();
        assert!(rx.try_recv().is_err());
    }
}
