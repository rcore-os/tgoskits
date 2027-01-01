//! High-level filesystem operations relative to the current directory.

use alloc::string::{String, ToString};

use axfs_ng_vfs::{AllowAllPolicy, NodePermission, RenameOptions, VfsError, VfsResult, path::Path};

use crate::{
    fops::{DirHandle, FileAttr},
    fs_core::FsContext,
    highlevel::current_fs_context,
};

fn context_for_at(base: &FsContext, dir: Option<&DirHandle>, path: &str) -> VfsResult<FsContext> {
    if path.is_empty() {
        return Err(VfsError::NotFound);
    }
    match dir {
        Some(handle) if !Path::new(path).is_absolute() => {
            base.with_current_dir(handle.location().clone())
        }
        _ => Ok(base.clone()),
    }
}

pub(crate) fn with_at_context<R>(
    dir: Option<&DirHandle>,
    path: &str,
    f: impl FnOnce(&FsContext) -> VfsResult<R>,
) -> VfsResult<R> {
    let base = current_fs_context().lock().clone();
    let ctx = context_for_at(&base, dir, path)?;
    f(&ctx)
}

/// Creates a new, empty directory relative to `dir` (or cwd when `None`).
pub fn create_dir_at(dir: Option<&DirHandle>, path: &str) -> VfsResult {
    with_at_context(dir, path, |ctx| {
        ctx.create_dir(path, NodePermission::default(), 0, 0, &AllowAllPolicy)?;
        Ok(())
    })
}

/// Creates an empty directory at `path` relative to the current directory.
///
/// Parent directories are not created implicitly.
pub fn create_dir(path: &str) -> VfsResult {
    create_dir_at(None, path)
}

/// Removes an empty directory relative to `dir` (or cwd when `None`).
pub fn remove_dir_at(dir: Option<&DirHandle>, path: &str) -> VfsResult {
    with_at_context(dir, path, |ctx| ctx.remove_dir(path, &AllowAllPolicy))
}

/// Removes the empty directory at `path` relative to the current directory.
pub fn remove_dir(path: &str) -> VfsResult {
    remove_dir_at(None, path)
}

/// Removes a file relative to `dir` (or cwd when `None`).
pub fn remove_file_at(dir: Option<&DirHandle>, path: &str) -> VfsResult {
    with_at_context(dir, path, |ctx| ctx.remove_file(path, &AllowAllPolicy))
}

/// Removes the file at `path` relative to the current directory.
pub fn remove_file(path: &str) -> VfsResult {
    remove_file_at(None, path)
}

/// Renames a file or directory using independent directory handles for source
/// and destination relative paths.
pub fn rename_at(
    old_dir: Option<&DirHandle>,
    old_path: &str,
    new_dir: Option<&DirHandle>,
    new_path: &str,
) -> VfsResult {
    let base = current_fs_context().lock().clone();
    let source = context_for_at(&base, old_dir, old_path)?;
    let target = context_for_at(&base, new_dir, new_path)?;
    source
        .rename_paths_with_effect(
            Path::new(old_path),
            (&target, Path::new(new_path)),
            RenameOptions::REPLACE,
            &AllowAllPolicy,
        )?
        .status
}

/// Renames `old` to `new` within the current filesystem context.
///
/// Both paths are resolved relative to the current directory, and an existing
/// destination is replaced when the filesystem permits it.
pub fn rename(old: &str, new: &str) -> VfsResult {
    rename_at(None, old, None, new)
}

/// Returns the absolute path of the current working directory.
pub fn current_dir() -> VfsResult<String> {
    current_fs_context()
        .lock()
        .current_dir()
        .absolute_path()
        .map(|path| path.to_string())
}

/// Changes the current working directory to the resolved directory `path`.
///
/// Relative paths are resolved against the previous current directory.
pub fn set_current_dir(path: &str) -> VfsResult {
    let fs_context = current_fs_context();
    let mut ctx = fs_context.lock();
    let dir = ctx.resolve(path)?;
    ctx.set_current_dir(dir)?;
    Ok(())
}

/// Returns metadata for the current working directory.
pub fn current_dir_metadata() -> VfsResult<FileAttr> {
    current_fs_context().lock().current_dir().metadata()
}

/// Returns metadata for a path resolved relative to `dir` (or cwd when `None`).
pub fn metadata_at(
    dir: Option<&DirHandle>,
    path: &str,
    follow_symlinks: bool,
) -> VfsResult<FileAttr> {
    with_at_context(dir, path, |ctx| {
        if follow_symlinks {
            ctx.metadata(path)
        } else {
            ctx.resolve_no_follow(path)?.metadata()
        }
    })
}

/// Returns metadata for a path after resolving its final symbolic link.
pub fn metadata(path: &str) -> VfsResult<FileAttr> {
    metadata_at(None, path, true)
}

/// Returns metadata for a path without resolving its final symbolic link.
pub fn symlink_metadata(path: &str) -> VfsResult<FileAttr> {
    metadata_at(None, path, false)
}

/// Returns the attributes of the object reached after following links.
pub async fn metadata_async(path: &str) -> VfsResult<FileAttr> {
    let context = current_fs_context().lock().clone();
    if path.is_empty() {
        return Err(VfsError::NotFound);
    }
    context.metadata_async(path).await
}

/// Reads an entire file using one snapshot of the current paths.
pub async fn read_async(path: &str) -> VfsResult<alloc::vec::Vec<u8>> {
    let context = current_fs_context().lock().clone();
    context.read_async(path).await
}

/// Replaces a file's contents using one snapshot of the current paths.
pub async fn write_async(path: &str, data: &[u8]) -> VfsResult {
    let context = current_fs_context().lock().clone();
    context.write_async(path, data).await
}

/// Creates an empty directory without creating its parents.
pub async fn create_dir_async(path: &str) -> VfsResult {
    let context = current_fs_context().lock().clone();
    context
        .create_dir_async(path, NodePermission::default(), 0, 0, &AllowAllPolicy)
        .await?;
    Ok(())
}

/// Removes one empty directory.
pub async fn remove_dir_async(path: &str) -> VfsResult {
    let context = current_fs_context().lock().clone();
    context.remove_dir_async(path, &AllowAllPolicy).await
}

/// Removes one non-directory binding.
pub async fn remove_file_async(path: &str) -> VfsResult {
    let context = current_fs_context().lock().clone();
    context.remove_file_async(path, &AllowAllPolicy).await
}

/// Renames an object relative to one shared snapshot of the current paths.
pub async fn rename_async(old: &str, new: &str) -> VfsResult {
    let context = current_fs_context().lock().clone();
    context.rename_async(old, new, &AllowAllPolicy).await
}
