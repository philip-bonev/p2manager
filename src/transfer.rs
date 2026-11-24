// Copyright 2026 Philip Bonev
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://apache.org
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use serde::Serialize;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::Manager;

use crate::files::{is_link_like, remove_link};
use crate::state::AppState;

fn copy_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    let meta =
        fs::symlink_metadata(src).map_err(|e| format!("Error reading {}: {}", src.display(), e))?;
    if meta.file_type().is_symlink() {
        return copy_link(src, dst);
    }
    if meta.is_dir() {
        // create_dir is exclusive: a directory that appeared at dst since
        // resolve_dest ran is never merged into.
        fs::create_dir(dst).map_err(|e| format!("Error creating {}: {}", dst.display(), e))?;
        for entry in
            fs::read_dir(src).map_err(|e| format!("Error reading {}: {}", src.display(), e))?
        {
            let entry = entry.map_err(|e| e.to_string())?;
            let child_dst = dst.join(entry.file_name());
            copy_recursive(&entry.path(), &child_dst)?;
        }
    } else {
        let mut src_file =
            fs::File::open(src).map_err(|e| format!("Error opening {}: {}", src.display(), e))?;
        let mut dst_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dst)
            .map_err(|e| format!("Error creating {}: {}", dst.display(), e))?;
        std::io::copy(&mut src_file, &mut dst_file)
            .map_err(|e| format!("Error copying {}: {}", src.display(), e))?;
    }
    Ok(())
}

/// Copies a symlink as a symlink (never following it) so recursive copies
/// cannot escape the tree or loop through link cycles.
fn copy_link(src: &Path, dst: &Path) -> Result<(), String> {
    let target =
        fs::read_link(src).map_err(|e| format!("Error reading link {}: {}", src.display(), e))?;
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(&target, dst);
    #[cfg(windows)]
    let result = {
        let meta = fs::symlink_metadata(src)
            .map_err(|e| format!("Error reading {}: {}", src.display(), e))?;
        if meta.is_dir() {
            std::os::windows::fs::symlink_dir(&target, dst)
        } else {
            std::os::windows::fs::symlink_file(&target, dst)
        }
    };
    result.map_err(|e| format!("Error copying link {}: {}", src.display(), e))
}

fn remove_source(src: &Path) -> Result<(), String> {
    let meta =
        fs::symlink_metadata(src).map_err(|e| format!("Error reading {}: {}", src.display(), e))?;
    if meta.file_type().is_symlink() {
        remove_link(src)
    } else if meta.is_dir() {
        fs::remove_dir_all(src).map_err(|e| format!("Error deleting {}: {}", src.display(), e))
    } else {
        fs::remove_file(src).map_err(|e| format!("Error deleting {}: {}", src.display(), e))
    }
}

fn is_descendant(child: &Path, parent: &Path) -> bool {
    // Resolve symlinks first so a destination reached through a link that
    // points back inside the source is still detected.
    let child = fs::canonicalize(child).unwrap_or_else(|_| child.to_path_buf());
    let parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    child.starts_with(parent)
}

fn resolve_dest(dst_dir: &Path, name: &str) -> PathBuf {
    let mut candidate = dst_dir.join(name);
    let mut n = 0;
    while candidate.exists() {
        n += 1;
        candidate = dst_dir.join(format!("{}_{}", name, n));
    }
    candidate
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CopyProgress {
    id: String,
    copied: u64,
    total: u64,
    path: String,
    target_copied: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TransferResult {
    path: String,
    copied: u64,
}

fn copy_file_progress(
    src: &Path,
    dst: &Path,
    app: &tauri::AppHandle,
    id: &str,
    cancel: &AtomicBool,
    target_copied: &mut u64,
) -> Result<(), String> {
    let total = fs::metadata(src)
        .map_err(|e| format!("Error reading {}: {}", src.display(), e))?
        .len();
    let mut src_file =
        fs::File::open(src).map_err(|e| format!("Error opening {}: {}", src.display(), e))?;
    // create_new claims the name atomically so a file that appeared at this
    // path since resolve_dest ran is never overwritten (and later deleted by
    // cleanup_partial as if we had created it).
    let mut dst_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
        .map_err(|e| format!("Error creating {}: {}", dst.display(), e))?;
    let mut buf = vec![0u8; 1 << 20];
    let mut copied: u64 = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(dst_file);
            let _ = fs::remove_file(dst);
            return Err("CANCELLED".to_string());
        }
        let n = src_file
            .read(&mut buf)
            .map_err(|e| format!("Error reading {}: {}", src.display(), e))?;
        if n == 0 {
            break;
        }
        dst_file
            .write_all(&buf[..n])
            .map_err(|e| format!("Error writing to {}: {}", dst.display(), e))?;
        copied += n as u64;
        *target_copied += n as u64;
        if let Some(state) = app.try_state::<AppState>() {
            state.progress.lock().unwrap().insert(
                id.to_string(),
                serde_json::to_value(CopyProgress {
                    id: id.to_string(),
                    copied,
                    total,
                    path: src.to_string_lossy().to_string(),
                    target_copied: *target_copied,
                })
                .unwrap_or_default(),
            );
        }
    }
    Ok(())
}

fn copy_recursive_progress(
    src: &Path,
    dst: &Path,
    app: &tauri::AppHandle,
    id: &str,
    cancel: &AtomicBool,
    target_copied: &mut u64,
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("CANCELLED".to_string());
    }
    let meta =
        fs::symlink_metadata(src).map_err(|e| format!("Error reading {}: {}", src.display(), e))?;
    if meta.file_type().is_symlink() {
        copy_link(src, dst)?;
    } else if meta.is_dir() {
        // create_dir is exclusive: a directory that appeared at dst since
        // resolve_dest ran is never merged into.
        fs::create_dir(dst).map_err(|e| format!("Error creating {}: {}", dst.display(), e))?;
        for entry in
            fs::read_dir(src).map_err(|e| format!("Error reading {}: {}", src.display(), e))?
        {
            let entry = entry.map_err(|e| e.to_string())?;
            copy_recursive_progress(
                &entry.path(),
                &dst.join(entry.file_name()),
                app,
                id,
                cancel,
                target_copied,
            )?;
        }
    } else {
        copy_file_progress(src, dst, app, id, cancel, target_copied)?;
    }
    Ok(())
}

fn register_cancel(app: &tauri::AppHandle, id: &str) -> Arc<AtomicBool> {
    if let Some(state) = app.try_state::<AppState>() {
        let mut flags = state.cancel_flags.lock().unwrap();
        // Reuse an existing flag instead of overwriting it: a cancellation that
        // arrived between two targets of the same batch stays sticky and stops
        // the next target as soon as it starts.
        if let Some(flag) = flags.get(id) {
            return flag.clone();
        }
        let flag = Arc::new(AtomicBool::new(false));
        flags.insert(id.to_string(), flag.clone());
        return flag;
    }
    Arc::new(AtomicBool::new(false))
}

fn unregister_cancel(app: &tauri::AppHandle, id: &str) {
    if let Some(state) = app.try_state::<AppState>() {
        state.cancel_flags.lock().unwrap().remove(id);
    }
}

fn unregister_progress(app: &tauri::AppHandle, id: &str) {
    if let Some(state) = app.try_state::<AppState>() {
        state.progress.lock().unwrap().remove(id);
    }
}

fn cleanup_partial(dest: &Path) {
    let Ok(meta) = fs::symlink_metadata(dest) else {
        return;
    };
    if meta.file_type().is_symlink() {
        let _ = remove_link(dest);
    } else if meta.is_dir() {
        let _ = fs::remove_dir_all(dest);
    } else {
        let _ = fs::remove_file(dest);
    }
}

#[derive(Clone, serde::Serialize)]
pub(crate) struct DeleteProgress {
    id: String,
    deleted: u64,
    total: u64,
    path: String,
}

fn count_entries(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 1;
    };
    if is_link_like(&meta) || !meta.is_dir() {
        return 1;
    }
    // Count the directory itself as well so the total matches the number of
    // entries the recursive delete actually removes.
    let mut count = 1;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            count += count_entries(&entry.path());
        }
    }
    count
}

fn report_delete_progress(app: &tauri::AppHandle, id: &str, counter: u64, total: u64, path: &str) {
    if let Some(state) = app.try_state::<AppState>() {
        if let Ok(v) = serde_json::to_value(DeleteProgress {
            id: id.to_string(),
            deleted: counter,
            total,
            path: path.to_string(),
        }) {
            state.progress.lock().unwrap().insert(id.to_string(), v);
        }
    }
}

fn delete_recursive_progress(
    path: &Path,
    app: &tauri::AppHandle,
    id: &str,
    counter: &mut u64,
    total: u64,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("CANCELLED".to_string());
    }
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("Error reading {}: {}", path.display(), e))?;
    if is_link_like(&meta) {
        remove_link(path)?;
        *counter += 1;
        report_delete_progress(app, id, *counter, total, &path.to_string_lossy());
    } else if meta.is_dir() {
        let entries: Vec<_> = fs::read_dir(path)
            .map_err(|e| format!("Error reading {}: {}", path.display(), e))?
            .flatten()
            .collect();
        for entry in entries {
            delete_recursive_progress(&entry.path(), app, id, counter, total, cancel)?;
        }
        fs::remove_dir(path).map_err(|e| format!("Error deleting {}: {}", path.display(), e))?;
        *counter += 1;
        report_delete_progress(app, id, *counter, total, &path.to_string_lossy());
    } else {
        if cancel.load(Ordering::Relaxed) {
            return Err("CANCELLED".to_string());
        }
        fs::remove_file(path).map_err(|e| format!("Error deleting {}: {}", path.display(), e))?;
        *counter += 1;
        report_delete_progress(app, id, *counter, total, &path.to_string_lossy());
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn delete_path_progress(
    app: tauri::AppHandle,
    paths: Vec<String>,
    id: String,
) -> Result<(), String> {
    let cancel = register_cancel(&app, &id);
    let app2 = app.clone();
    let id2 = id.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let total: u64 = paths.iter().map(|p| count_entries(&PathBuf::from(p))).sum();
        let mut counter = 0u64;
        for p in &paths {
            let path = PathBuf::from(p);
            delete_recursive_progress(&path, &app2, &id2, &mut counter, total, &cancel)?;
        }
        Ok(())
    })
    .await;
    unregister_cancel(&app, &id);
    unregister_progress(&app, &id);
    match result {
        Ok(r) => r,
        Err(e) => Err(format!("Error deleting: {}", e)),
    }
}

#[tauri::command]
pub(crate) async fn copy_path(src: String, dst_dir: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let src_path = PathBuf::from(&src);
        let dst_path = PathBuf::from(&dst_dir);
        if !dst_path.is_dir() {
            return Err(format!("Not a directory: {}", dst_dir));
        }
        let name = src_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| "Invalid source path.".to_string())?;
        if src_path
            .parent()
            .map(|p| p == dst_path.as_path())
            .unwrap_or(false)
        {
            return Err("File is already in this folder.".to_string());
        }
        if is_descendant(&dst_path, &src_path) {
            return Err("Cannot copy a folder into itself.".to_string());
        }
        let dest = resolve_dest(&dst_path, &name);
        copy_recursive(&src_path, &dest)?;
        Ok(dest.to_string_lossy().to_string())
    })
    .await
    .map_err(|e| format!("Error copying: {}", e))?
}

#[tauri::command]
pub(crate) async fn move_path(src: String, dst_dir: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let src_path = PathBuf::from(&src);
        let dst_path = PathBuf::from(&dst_dir);
        if !dst_path.is_dir() {
            return Err(format!("Not a directory: {}", dst_dir));
        }
        let name = src_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| "Invalid source path.".to_string())?;
        if src_path
            .parent()
            .map(|p| p == dst_path.as_path())
            .unwrap_or(false)
        {
            return Err("File is already in this folder.".to_string());
        }
        if is_descendant(&dst_path, &src_path) {
            return Err("Cannot move a folder into itself.".to_string());
        }
        let dest = resolve_dest(&dst_path, &name);
        match fs::rename(&src_path, &dest) {
            Ok(_) => Ok(dest.to_string_lossy().to_string()),
            Err(rename_err) => {
                copy_recursive(&src_path, &dest)
                    .map_err(|e| format!("Rename failed ({}); copy failed: {}", rename_err, e))?;
                remove_source(&src_path)
                    .map_err(|e| format!("Copied, but source could not be deleted: {}", e))?;
                Ok(dest.to_string_lossy().to_string())
            }
        }
    })
    .await
    .map_err(|e| format!("Error moving: {}", e))?
}

#[tauri::command]
pub(crate) async fn link_path(src: String, dst_dir: String, hard: bool) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let src_path = PathBuf::from(&src);
        let dst_path = PathBuf::from(&dst_dir);
        if !dst_path.is_dir() {
            return Err(format!("Not a directory: {}", dst_dir));
        }
        let name = src_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| "Invalid source path.".to_string())?;
        let dest = resolve_dest(&dst_path, &name);

        if hard {
            fs::hard_link(&src_path, &dest)
                .map_err(|e| format!("Error creating hardlink of {}: {}", src_path.display(), e))?;
        } else {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&src_path, &dest).map_err(|e| {
                    format!("Error creating symlink of {}: {}", src_path.display(), e)
                })?;
            }
            #[cfg(windows)]
            {
                let meta = fs::metadata(&src_path)
                    .map_err(|e| format!("Error reading {}: {}", src_path.display(), e))?;
                let result = if meta.is_dir() {
                    std::os::windows::fs::symlink_dir(&src_path, &dest)
                } else {
                    std::os::windows::fs::symlink_file(&src_path, &dest)
                };
                result.map_err(|e| {
                    format!("Error creating symlink of {}: {}", src_path.display(), e)
                })?;
            }
        }
        Ok(dest.to_string_lossy().to_string())
    })
    .await
    .map_err(|e| format!("Error creating link: {}", e))?
}

#[tauri::command]
pub(crate) async fn copy_path_progress(
    app: tauri::AppHandle,
    src: String,
    dst_dir: String,
    id: String,
) -> Result<TransferResult, String> {
    let src_path = PathBuf::from(&src);
    let dst_path = PathBuf::from(&dst_dir);
    if !dst_path.is_dir() {
        return Err(format!("Not a directory: {}", dst_dir));
    }
    let name = src_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .ok_or_else(|| "Invalid source path.".to_string())?;
    if src_path
        .parent()
        .map(|p| p == dst_path.as_path())
        .unwrap_or(false)
    {
        return Err("File is already in this folder.".to_string());
    }
    if is_descendant(&dst_path, &src_path) {
        return Err("Cannot copy a folder into itself.".to_string());
    }
    let dest = resolve_dest(&dst_path, &name);
    let cancel = register_cancel(&app, &id);
    let app2 = app.clone();
    let id2 = id.clone();
    let src2 = src_path.clone();
    let dest2 = dest.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let mut copied = 0u64;
        copy_recursive_progress(&src2, &dest2, &app2, &id2, &cancel, &mut copied)?;
        Ok(copied)
    })
    .await;
    unregister_cancel(&app, &id);
    unregister_progress(&app, &id);
    let result = match result {
        Ok(inner) => inner,
        Err(e) => return Err(format!("Error copying: {}", e)),
    };
    match result {
        Ok(copied) => Ok(TransferResult {
            path: dest.to_string_lossy().to_string(),
            copied,
        }),
        Err(e) => {
            if e == "CANCELLED" {
                cleanup_partial(&dest);
                return Err("CANCELLED".to_string());
            }
            Err(e)
        }
    }
}

#[tauri::command]
pub(crate) async fn move_path_progress(
    app: tauri::AppHandle,
    src: String,
    dst_dir: String,
    id: String,
) -> Result<TransferResult, String> {
    let src_path = PathBuf::from(&src);
    let dst_path = PathBuf::from(&dst_dir);
    if !dst_path.is_dir() {
        return Err(format!("Not a directory: {}", dst_dir));
    }
    let name = src_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .ok_or_else(|| "Invalid source path.".to_string())?;
    if src_path
        .parent()
        .map(|p| p == dst_path.as_path())
        .unwrap_or(false)
    {
        return Err("File is already in this folder.".to_string());
    }
    if is_descendant(&dst_path, &src_path) {
        return Err("Cannot move a folder into itself.".to_string());
    }
    let dest = resolve_dest(&dst_path, &name);
    let cancel = register_cancel(&app, &id);
    let app2 = app.clone();
    let id2 = id.clone();
    let src2 = src_path.clone();
    let dest2 = dest.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let mut copied = 0u64;
        if let Err(rename_err) = fs::rename(&src2, &dest2) {
            // Fallback for cross-device moves; keep the rename error in the
            // message so a failed fallback is still diagnosable.
            copy_recursive_progress(&src2, &dest2, &app2, &id2, &cancel, &mut copied).map_err(
                |e| {
                    if e == "CANCELLED" {
                        e
                    } else {
                        format!("Rename failed ({}); copy failed: {}", rename_err, e)
                    }
                },
            )?;
            remove_source(&src2)
                .map_err(|e| format!("Copied, but source could not be deleted: {}", e))?;
        } else {
            // The rename transferred the file instantly: report it as fully
            // done so the progress UI does not sit at zero until the end.
            if let Ok(meta) = fs::symlink_metadata(&dest2)
                && !meta.is_dir()
            {
                let size = meta.len();
                copied = size;
                if let Some(state) = app2.try_state::<AppState>() {
                    state.progress.lock().unwrap().insert(
                        id2.to_string(),
                        serde_json::to_value(CopyProgress {
                            id: id2.to_string(),
                            copied: size,
                            total: size,
                            path: dest2.to_string_lossy().to_string(),
                            target_copied: size,
                        })
                        .unwrap_or_default(),
                    );
                }
            }
        }
        Ok(copied)
    })
    .await;
    unregister_cancel(&app, &id);
    unregister_progress(&app, &id);
    let result = match result {
        Ok(inner) => inner,
        Err(e) => return Err(format!("Error moving: {}", e)),
    };
    match result {
        Ok(copied) => Ok(TransferResult {
            path: dest.to_string_lossy().to_string(),
            copied,
        }),
        Err(e) => {
            if e == "CANCELLED" {
                cleanup_partial(&dest);
                return Err("CANCELLED".to_string());
            }
            Err(e)
        }
    }
}

#[tauri::command]
pub(crate) fn cancel_copy(id: String, app: tauri::AppHandle) -> Result<(), String> {
    if let Some(state) = app.try_state::<AppState>() {
        let mut flags = state.cancel_flags.lock().unwrap();
        // Create the flag when no operation is running at the moment so the
        // cancellation is not lost before the next target of the batch starts.
        let flag = flags
            .entry(id)
            .or_insert_with(|| Arc::new(AtomicBool::new(false)));
        flag.store(true, Ordering::Relaxed);
    }
    Ok(())
}

#[tauri::command]
pub(crate) fn get_copy_progress(
    id: String,
    app: tauri::AppHandle,
) -> Result<Option<serde_json::Value>, String> {
    Ok(app
        .try_state::<AppState>()
        .and_then(|s| s.progress.lock().unwrap().get(&id).cloned()))
}

#[cfg(all(test, unix))]
mod transfer_tests {
    use super::count_entries;
    use crate::files::{is_link_like, remove_link};
    use std::fs;
    use std::path::PathBuf;

    fn unique_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "p2m_{}_{}_{}",
            tag,
            nanos,
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn count_entries_includes_dirs_and_does_not_follow_symlinks() {
        let outside = unique_dir("outside");
        fs::write(outside.join("a1"), b"x").unwrap();
        fs::write(outside.join("a2"), b"x").unwrap();
        let root = unique_dir("count");
        fs::write(root.join("b1"), b"x").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        // root + b1 + link (the link counts once and is never followed)
        assert_eq!(count_entries(&root), 3);
        let nested = root.join("sub");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("c1"), b"x").unwrap();
        // root + b1 + link + sub + c1
        assert_eq!(count_entries(&root), 5);
        assert_eq!(count_entries(&nested), 2);
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn remove_link_deletes_only_the_link() {
        let outside = unique_dir("outside");
        fs::write(outside.join("a1"), b"x").unwrap();
        let root = unique_dir("rm");
        let link = root.join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let meta = fs::symlink_metadata(&link).unwrap();
        assert!(is_link_like(&meta));
        remove_link(&link).unwrap();
        assert!(!link.exists());
        assert!(outside.join("a1").exists());
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn copy_recursive_replicates_symlinks_without_following() {
        use super::copy_recursive;
        let outside = unique_dir("outside");
        fs::write(outside.join("a1"), b"x").unwrap();
        let src = unique_dir("copy_src");
        fs::write(src.join("f1"), b"x").unwrap();
        std::os::unix::fs::symlink(&outside, src.join("link")).unwrap();
        let dst = unique_dir("copy_dst").join("copied");
        copy_recursive(&src, &dst).unwrap();
        let copied = dst.join("link");
        assert!(
            fs::symlink_metadata(&copied)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(&copied).unwrap(), outside);
        // Only the file and the link are materialized in the copy: a followed
        // link would have produced a real "link" directory with "a1" inside.
        let copied_entries: Vec<_> = fs::read_dir(&dst).unwrap().flatten().collect();
        assert_eq!(copied_entries.len(), 2);
        assert!(outside.join("a1").exists());
        fs::remove_dir_all(&src).unwrap();
        fs::remove_dir_all(dst.parent().unwrap()).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn is_descendant_sees_through_symlinks() {
        use super::is_descendant;
        let src = unique_dir("desc_src");
        fs::create_dir_all(src.join("sub")).unwrap();
        let holder = unique_dir("desc_holder");
        let link = holder.join("link");
        std::os::unix::fs::symlink(src.join("sub"), &link).unwrap();
        assert!(is_descendant(&link, &src));
        assert!(!is_descendant(&src, &link));
        fs::remove_dir_all(&src).unwrap();
        fs::remove_dir_all(&holder).unwrap();
    }

    #[test]
    fn copy_never_overwrites_existing_destination_entries() {
        use super::copy_recursive;
        let src = unique_dir("ovr_src");
        fs::write(src.join("f"), b"new").unwrap();
        let dst = unique_dir("ovr_dst");
        fs::write(dst.join("f"), b"precious").unwrap();
        assert!(copy_recursive(&src.join("f"), &dst.join("f")).is_err());
        assert_eq!(fs::read(dst.join("f")).unwrap(), b"precious");
        fs::remove_dir_all(&src).unwrap();
        fs::remove_dir_all(&dst).unwrap();
    }
}
