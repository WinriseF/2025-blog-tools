pub(crate) mod diff;
mod history;

use std::{
    fs::{self, File},
    io::Read,
    path::{Component, Path, PathBuf},
};

use git2::{BranchType, ErrorCode, ObjectType, Repository, Status, StatusOptions};
use thiserror::Error;

use crate::{
    ConflictPerspective, DiffSession, GraphCommit, IMAGE_PREVIEW_LIMIT, PREVIEW_SIDE_LIMIT,
    PreviewContent, RepositoryEntryKind, RepositoryOverview, RepositoryTreeEntry, RevisionRef,
    WorkingTreeGroup,
};

#[derive(Debug, Error)]
pub enum VcsError {
    #[error("Git repository could not be opened: {0}")]
    Git(#[from] git2::Error),
    #[error("File operation failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("The selected revision is invalid")]
    InvalidRevision,
    #[error("The selected repository path is invalid")]
    InvalidRepositoryPath,
    #[error("The selected diff or file is no longer available")]
    MissingDiffFile,
    #[error("The selected file is binary")]
    BinaryFile,
    #[error("The selected file is larger than the allowed limit")]
    FileTooLarge,
    #[error("The selected file is not valid UTF-8 text")]
    InvalidText,

}

#[derive(Clone, Debug)]
pub struct RepositoryReader {
    repository_path: PathBuf,
    workdir: Option<PathBuf>,
    root_path: PathBuf,
}

impl RepositoryReader {
    pub fn discover(selected_path: &Path) -> Result<Self, VcsError> {
        let repository = Repository::discover(selected_path)?;
        let repository_path = repository.path().to_path_buf();
        let workdir = repository.workdir().map(Path::to_path_buf);
        let root_path = workdir.clone().unwrap_or_else(|| repository_path.clone());
        Ok(Self {
            repository_path,
            workdir,
            root_path,
        })
    }

    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    pub fn overview(&self) -> Result<RepositoryOverview, VcsError> {
        let repository = self.open()?;
        let head = repository.head().ok();
        let head_hash = head
            .as_ref()
            .and_then(|reference| reference.peel_to_commit().ok())
            .map(|commit| commit.id().to_string());
        let current_branch = head
            .as_ref()
            .filter(|reference| reference.is_branch())
            .and_then(|reference| reference.shorthand())
            .map(str::to_owned);
        let is_detached_head = head
            .as_ref()
            .is_some_and(|reference| !reference.is_branch());

        let mut upstream_branch = None;
        let mut ahead = 0;
        let mut behind = 0;
        if let Some(branch_name) = current_branch.as_deref()
            && let Ok(branch) = repository.find_branch(branch_name, BranchType::Local)
            && let Ok(upstream) = branch.upstream()
        {
            upstream_branch = upstream.name().ok().flatten().map(str::to_owned);
            if let (Some(local), Some(remote)) = (branch.get().target(), upstream.get().target())
                && let Ok((local_ahead, local_behind)) =
                    repository.graph_ahead_behind(local, remote)
            {
                ahead = local_ahead;
                behind = local_behind;
            }
        }

        let mut has_staged_changes = false;
        let mut has_unstaged_changes = false;
        let mut has_untracked_files = false;
        let mut conflicted_count = 0;
        if !repository.is_bare() {
            let mut options = StatusOptions::new();
            options
                .include_untracked(true)
                .recurse_untracked_dirs(false)
                .renames_head_to_index(true)
                .renames_index_to_workdir(true);
            if let Ok(statuses) = repository.statuses(Some(&mut options)) {
                for entry in statuses.iter() {
                    let status = entry.status();
                    has_staged_changes |= is_index_status(status);
                    has_unstaged_changes |= is_worktree_status(status);
                    has_untracked_files |= status.contains(Status::WT_NEW);
                    conflicted_count += usize::from(status.contains(Status::CONFLICTED));
                }
            }
        }

        let mut stash_count = 0;
        let mut stash_repository = self.open()?;
        let _ = stash_repository.stash_foreach(|_, _, _| {
            stash_count += 1;
            true
        });

        Ok(RepositoryOverview {
            display_name: self
                .root_path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("Git repository")
                .to_owned(),
            current_branch,
            is_detached_head,
            is_bare: repository.is_bare(),
            head_short_hash: head_hash.as_deref().map(short_hash),
            head_hash,
            upstream_branch,
            ahead,
            behind,
            has_staged_changes,
            has_unstaged_changes,
            has_untracked_files,
            conflicted_count,
            stash_count,
        })
    }

    pub fn branches(&self) -> Result<Vec<crate::RepositoryBranch>, VcsError> {
        let repository = self.open()?;
        let current_branch = repository
            .head()
            .ok()
            .filter(|reference| reference.is_branch())
            .and_then(|reference| reference.shorthand().map(str::to_owned));
        history::list_branches(&repository, current_branch.as_deref())
    }

    pub fn history(
        &self,
        query: Option<&str>,
        branch_refs: Option<&[String]>,
        skip: usize,
        limit: usize,
    ) -> Result<Vec<GraphCommit>, VcsError> {
        history::read_history(&self.open()?, query, branch_refs, skip, limit)
    }

    pub fn directory(&self, relative: &str) -> Result<Vec<RepositoryTreeEntry>, VcsError> {
        let parts = repository_parts(relative)?;
        match self.workdir.as_deref() {
            Some(workdir) => filesystem_directory(workdir, &parts),
            None => bare_directory(&self.open()?, &parts),
        }
    }

    pub fn repository_file(&self, relative: &str) -> Result<PreviewContent, VcsError> {
        let parts = repository_parts(relative)?;
        let modified = match self.workdir.as_deref() {
            Some(workdir) => filesystem_file(workdir, &parts)?,
            None => bare_file(&self.open()?, &parts)?,
        };
        Ok(PreviewContent {
            original: String::new(),
            modified,
            perspective: ConflictPerspective::HeadToWorking,
        })
    }

    pub fn repository_image(&self, relative: &str) -> Result<Vec<u8>, VcsError> {
        let parts = repository_parts(relative)?;
        match self.workdir.as_deref() {
            Some(workdir) => filesystem_bytes(workdir, &parts, IMAGE_PREVIEW_LIMIT),
            None => bare_bytes(&self.open()?, &parts, IMAGE_PREVIEW_LIMIT),
        }
    }

    pub fn create_diff(
        &self,
        old_revision: RevisionRef,
        new_revision: RevisionRef,
        group: WorkingTreeGroup,
    ) -> Result<DiffSession, VcsError> {
        diff::create_diff(
            &self.open()?,
            self.workdir.as_deref(),
            old_revision,
            new_revision,
            group,
        )
    }

    pub fn preview(
        &self,
        session: &DiffSession,
        file_id: u32,
        perspective: ConflictPerspective,
    ) -> Result<PreviewContent, VcsError> {
        diff::preview(
            &self.open()?,
            self.workdir.as_deref(),
            session,
            file_id,
            perspective,
            PREVIEW_SIDE_LIMIT,
        )
    }

    pub fn file_sides(
        &self,
        session: &DiffSession,
        file_id: u32,
        perspective: ConflictPerspective,
    ) -> Result<PreviewContent, VcsError> {
        diff::preview(
            &self.open()?,
            self.workdir.as_deref(),
            session,
            file_id,
            perspective,
            crate::EXPORT_SIDE_LIMIT,
        )
    }

    pub fn patch_preview(
        &self,
        session: &DiffSession,
        file_id: u32,
        perspective: ConflictPerspective,
    ) -> Result<PreviewContent, VcsError> {
        let record = session
            .records
            .get(file_id as usize)
            .ok_or(VcsError::MissingDiffFile)?;
        if record.public.is_binary {
            return Err(VcsError::BinaryFile);
        }
        if record.public.export_too_large {
            return Err(VcsError::FileTooLarge);
        }
        let repository = self.open()?;
        let native = if record.conflict.is_none() {
            diff::file_patch(&repository, session, &record.public)?
        } else {
            None
        };
        let patch = match native {
            Some(patch) => patch,
            None => {
                let sides = self.file_sides(session, file_id, perspective)?;
                let old_path = record
                    .public
                    .old_path
                    .as_ref()
                    .unwrap_or(&record.public.path);
                let mut patch = git2::Patch::from_buffers(
                    sides.original.as_bytes(),
                    Some(Path::new(old_path)),
                    sides.modified.as_bytes(),
                    Some(Path::new(&record.public.path)),
                    None,
                )?;
                String::from_utf8(patch.to_buf()?.as_ref().to_vec())
                    .map_err(|_| VcsError::InvalidText)?
            }
        };
        if patch.len() > crate::EXPORT_SIDE_LIMIT {
            return Err(VcsError::FileTooLarge);
        }
        Ok(PreviewContent {
            original: patch,
            modified: String::new(),
            perspective,
        })
    }

    fn open(&self) -> Result<Repository, VcsError> {
        Ok(Repository::open(&self.repository_path)?)
    }
}

fn repository_parts(relative: &str) -> Result<Vec<String>, VcsError> {
    let mut parts = Vec::new();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => parts.push(
                part.to_str()
                    .ok_or(VcsError::InvalidRepositoryPath)?
                    .to_owned(),
            ),
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir | Component::ParentDir => {
                return Err(VcsError::InvalidRepositoryPath);
            }
        }
    }
    Ok(parts)
}

fn checked_path(root: &Path, parts: &[String]) -> Result<PathBuf, VcsError> {
    let mut target = root.to_path_buf();
    for part in parts {
        target.push(part);
        if fs::symlink_metadata(&target)?.file_type().is_symlink() {
            return Err(VcsError::InvalidRepositoryPath);
        }
    }
    Ok(target)
}

fn filesystem_directory(
    root: &Path,
    parts: &[String],
) -> Result<Vec<RepositoryTreeEntry>, VcsError> {
    let target = checked_path(root, parts)?;
    if !target.is_dir() {
        return Err(VcsError::InvalidRepositoryPath);
    }
    let parent = parts.join("/");
    let mut entries = Vec::new();
    for item in fs::read_dir(target)? {
        let Ok(item) = item else {
            continue;
        };
        let Some(name) = item.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name == ".git" || name == ".svn" {
            continue;
        }
        let Ok(file_type) = item.file_type() else {
            continue;
        };
        let kind = if file_type.is_symlink() {
            RepositoryEntryKind::Symlink
        } else if file_type.is_dir() {
            RepositoryEntryKind::Directory
        } else {
            RepositoryEntryKind::File
        };
        let path = join_repository_path(&parent, &name);
        let size = (kind == RepositoryEntryKind::File)
            .then(|| item.metadata().ok().map(|metadata| metadata.len()))
            .flatten();
        entries.push(RepositoryTreeEntry {
            name,
            path: path.clone(),
            kind,
            size,
            is_binary: kind == RepositoryEntryKind::File && is_binary_path(&path),
        });
    }
    sort_entries(&mut entries);
    Ok(entries)
}

fn filesystem_file(root: &Path, parts: &[String]) -> Result<String, VcsError> {
    decode_file(filesystem_bytes(root, parts, PREVIEW_SIDE_LIMIT)?)
}

fn filesystem_bytes(root: &Path, parts: &[String], limit: usize) -> Result<Vec<u8>, VcsError> {
    if parts.is_empty() {
        return Err(VcsError::InvalidRepositoryPath);
    }
    let target = checked_path(root, parts)?;
    let metadata = fs::symlink_metadata(&target)?;
    if !metadata.is_file() {
        return Err(VcsError::InvalidRepositoryPath);
    }
    if metadata.len() > limit as u64 {
        return Err(VcsError::FileTooLarge);
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    File::open(target)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(VcsError::FileTooLarge);
    }
    Ok(bytes)
}

fn head_tree(repository: &Repository) -> Result<Option<git2::Tree<'_>>, VcsError> {
    match repository.head() {
        Ok(head) => Ok(Some(head.peel_to_tree()?)),
        Err(error)
            if matches!(
                error.code(),
                ErrorCode::UnbornBranch | ErrorCode::NotFound
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

fn bare_directory(
    repository: &Repository,
    parts: &[String],
) -> Result<Vec<RepositoryTreeEntry>, VcsError> {
    let Some(mut tree) = head_tree(repository)? else {
        return Ok(Vec::new());
    };
    for part in parts {
        let id = {
            let entry = tree
                .get_name(part)
                .ok_or(VcsError::InvalidRepositoryPath)?;
            if entry.kind() != Some(ObjectType::Tree) {
                return Err(VcsError::InvalidRepositoryPath);
            }
            entry.id()
        };
        tree = repository.find_tree(id)?;
    }
    let parent = parts.join("/");
    let mut entries = tree
        .iter()
        .filter_map(|entry| {
            let name = entry.name()?.to_owned();
            let kind = git_entry_kind(entry.filemode(), entry.kind());
            let path = join_repository_path(&parent, &name);
            let size = (kind == RepositoryEntryKind::File)
                .then(|| repository.find_blob(entry.id()).ok().map(|blob| blob.size() as u64))
                .flatten();
            Some(RepositoryTreeEntry {
                name,
                path: path.clone(),
                kind,
                size,
                is_binary: kind == RepositoryEntryKind::File && is_binary_path(&path),
            })
        })
        .collect::<Vec<_>>();
    sort_entries(&mut entries);
    Ok(entries)
}

fn bare_file(repository: &Repository, parts: &[String]) -> Result<String, VcsError> {
    decode_file(bare_bytes(repository, parts, PREVIEW_SIDE_LIMIT)?)
}

fn bare_bytes(
    repository: &Repository,
    parts: &[String],
    limit: usize,
) -> Result<Vec<u8>, VcsError> {
    if parts.is_empty() {
        return Err(VcsError::InvalidRepositoryPath);
    }
    let Some(mut tree) = head_tree(repository)? else {
        return Err(VcsError::InvalidRepositoryPath);
    };
    for part in &parts[..parts.len() - 1] {
        let id = {
            let entry = tree
                .get_name(part)
                .ok_or(VcsError::InvalidRepositoryPath)?;
            if entry.kind() != Some(ObjectType::Tree) {
                return Err(VcsError::InvalidRepositoryPath);
            }
            entry.id()
        };
        tree = repository.find_tree(id)?;
    }
    let entry = tree
        .get_name(parts.last().expect("non-empty repository path"))
        .ok_or(VcsError::InvalidRepositoryPath)?;
    if git_entry_kind(entry.filemode(), entry.kind()) != RepositoryEntryKind::File {
        return Err(VcsError::InvalidRepositoryPath);
    }
    let blob = repository.find_blob(entry.id())?;
    if blob.size() > limit {
        return Err(VcsError::FileTooLarge);
    }
    Ok(blob.content().to_vec())
}

fn decode_file(bytes: Vec<u8>) -> Result<String, VcsError> {
    if bytes.len() > PREVIEW_SIDE_LIMIT {
        return Err(VcsError::FileTooLarge);
    }
    if bytes.contains(&0) {
        return Err(VcsError::BinaryFile);
    }
    String::from_utf8(bytes).map_err(|_| VcsError::InvalidText)
}

fn git_entry_kind(mode: i32, object: Option<ObjectType>) -> RepositoryEntryKind {
    match mode {
        0o040000 => RepositoryEntryKind::Directory,
        0o120000 => RepositoryEntryKind::Symlink,
        0o160000 => RepositoryEntryKind::Submodule,
        _ if object == Some(ObjectType::Tree) => RepositoryEntryKind::Directory,
        _ => RepositoryEntryKind::File,
    }
}

fn join_repository_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn sort_entries(entries: &mut [RepositoryTreeEntry]) {
    entries.sort_by(|left, right| {
        entry_rank(left.kind)
            .cmp(&entry_rank(right.kind))
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.name.cmp(&right.name))
    });
}

fn entry_rank(kind: RepositoryEntryKind) -> u8 {
    match kind {
        RepositoryEntryKind::Directory => 0,
        RepositoryEntryKind::Submodule => 1,
        RepositoryEntryKind::File => 2,
        RepositoryEntryKind::Symlink => 3,
    }
}

fn is_binary_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "7z" | "avi" | "bin" | "bmp" | "class" | "dll" | "doc" | "docx"
                    | "eot" | "exe" | "gif" | "gz" | "ico" | "jpeg" | "jpg" | "mkv"
                    | "mov" | "mp3" | "mp4" | "otf" | "pdf" | "png" | "ppt" | "pptx"
                    | "rar" | "so" | "tar" | "tif" | "tiff" | "ttf" | "wav" | "webm"
                    | "webp" | "woff" | "woff2" | "xls" | "xlsx" | "zip"
            )
        })
}

pub(crate) fn short_hash(hash: &str) -> String {
    hash.chars().take(7).collect()
}

pub(crate) fn is_index_status(status: Status) -> bool {
    status.intersects(
        Status::INDEX_NEW
            | Status::INDEX_MODIFIED
            | Status::INDEX_DELETED
            | Status::INDEX_RENAMED
            | Status::INDEX_TYPECHANGE,
    )
}

pub(crate) fn is_worktree_status(status: Status) -> bool {
    status.intersects(
        Status::WT_MODIFIED | Status::WT_DELETED | Status::WT_RENAMED | Status::WT_TYPECHANGE,
    )
}
