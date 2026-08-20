use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use serde_json::Value;
use tokio::sync::broadcast;
use web_transport_quinn::Session;
use winrisef_version_control::{
    ConflictPerspective, DiffSession, ExportFormat, ExportLayout, ExportOptions, RepositoryBranch,
    RepositoryReader, RevisionRef, WorkingTreeGroup,
};

use crate::auth::{TicketAuthority, parse_hex};
use crate::svn_repository::{SvnDiffSession, SvnRepository};
use crate::version_control_helpers::{
    backend_overview, candidate_json, diff_files_json, diff_len, diff_summary,
};
use crate::version_control_io::{
    ImagePreview, PreviewStream, read_frame, write_frame, write_preview_stream,
};

mod file_selection;
mod pagination;
mod protocol;

use file_selection::FileSelection;
use pagination::bounded_page;
pub(crate) use protocol::BridgeInput;
use protocol::{BridgeOutput, ExportEvent, PreviewMode};

const VERSION: u16 = 2;
const AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HISTORY_PAGE: usize = 64;
const MAX_BRANCH_PAGE: usize = 128;
const MAX_FILE_PAGE: usize = 128;
const MAX_DIFF_SESSIONS: usize = 3;

struct RepositoryState {
    id: String,
    backend: RepositoryBackend,
    branch_cache: Option<Vec<RepositoryBranch>>,
    diffs: HashMap<String, DiffState>,
    diff_order: VecDeque<String>,
}

pub(crate) enum RepositoryBackend {
    Git(RepositoryReader),
    Svn(SvnRepository),
}

pub(crate) enum DiffState {
    Git(Arc<DiffSession>),
    Svn(Arc<SvnDiffSession>),
}

struct PendingExport {
    id: String,
    repository_id: String,
    diff: Arc<DiffSession>,
    path: PathBuf,
    inside_repository: bool,
    options: ExportOptions,
}

struct ActiveExport {
    id: String,
    cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct ManagerState {
    repository: Option<RepositoryState>,
    candidates: HashMap<String, RepositoryBackend>,
    pending_exports: HashMap<String, PendingExport>,
    active_export: Option<ActiveExport>,
}

pub struct VersionControlManager {
    state: Mutex<ManagerState>,
    events: broadcast::Sender<ExportEvent>,
}

impl VersionControlManager {
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(16);
        Self {
            state: Mutex::new(ManagerState::default()),
            events,
        }
    }

    fn subscribe(&self) -> broadcast::Receiver<ExportEvent> {
        self.events.subscribe()
    }

    fn select_repository(&self) -> anyhow::Result<Value> {
        let selected = crate::native_dialog::pick_folder(
            rfd::FileDialog::new().set_title("选择 Git 或 SVN 项目"),
        );
        let Some(selected) = selected else {
            return Ok(serde_json::json!({ "cancelled": true }));
        };
        let mut detected = Vec::new();
        if let Ok(reader) = RepositoryReader::discover(&selected) {
            detected.push(RepositoryBackend::Git(reader));
        }
        if let Some(repository) = SvnRepository::discover(&selected)? {
            detected.push(RepositoryBackend::Svn(repository));
        }
        anyhow::ensure!(!detected.is_empty(), "所选目录不是 Git 或 SVN 工作副本");
        let mut state = self.lock()?;
        state.candidates.clear();
        if detected.len() > 1 {
            let mut candidates = Vec::new();
            for backend in detected {
                let candidate_id = random_id()?;
                candidates.push(candidate_json(&candidate_id, &backend));
                state.candidates.insert(candidate_id, backend);
            }
            return Ok(serde_json::json!({ "cancelled": false, "candidates": candidates }));
        }
        self.open_backend_locked(&mut state, detected.into_iter().next().expect("candidate"))
    }

    fn open_repository_candidate(&self, candidate_id: &str) -> anyhow::Result<Value> {
        let mut state = self.lock()?;
        let backend = state
            .candidates
            .remove(candidate_id)
            .context("repository candidate is no longer available")?;
        self.open_backend_locked(&mut state, backend)
    }

    fn open_backend_locked(
        &self,
        state: &mut ManagerState,
        backend: RepositoryBackend,
    ) -> anyhow::Result<Value> {
        let overview = backend_overview(&backend)?;
        let id = random_id()?;
        cancel_active_export(state);
        state.candidates.clear();
        state.repository = Some(RepositoryState {
            id: id.clone(),
            backend,
            branch_cache: None,
            diffs: HashMap::new(),
            diff_order: VecDeque::new(),
        });
        state.pending_exports.clear();
        Ok(serde_json::json!({ "cancelled": false, "repositoryId": id, "overview": overview }))
    }

    fn close_repository(&self, repository_id: &str) -> anyhow::Result<Value> {
        let mut state = self.lock()?;
        self.ensure_repository(&state, repository_id)?;
        cancel_active_export(&mut state);
        state.repository = None;
        state.candidates.clear();
        state.pending_exports.clear();
        Ok(serde_json::json!({ "closed": true }))
    }

    fn refresh(&self, repository_id: &str) -> anyhow::Result<Value> {
        let mut state = self.lock()?;
        let repository = self.ensure_repository_mut(&mut state, repository_id)?;
        repository.branch_cache = None;
        if let RepositoryBackend::Svn(repository) = &repository.backend {
            repository.invalidate_status_cache();
        }
        backend_overview(&repository.backend)
    }

    fn connect_history(&self, repository_id: &str) -> anyhow::Result<Value> {
        let mut state = self.lock()?;
        let repository = self.ensure_repository_mut(&mut state, repository_id)?;
        match &mut repository.backend {
            RepositoryBackend::Git(_) => Ok(serde_json::json!({ "connected": true })),
            RepositoryBackend::Svn(repository) => repository.connect_history(),
        }
    }

    fn history(
        &self,
        repository_id: &str,
        query: Option<&str>,
        branch_refs: Option<&[String]>,
        skip: usize,
        limit: usize,
    ) -> anyhow::Result<Value> {
        let state = self.lock()?;
        let repository = self.ensure_repository(&state, repository_id)?;
        let limit = limit.clamp(1, MAX_HISTORY_PAGE);
        if let RepositoryBackend::Svn(repository) = &repository.backend {
            return repository.history(query, skip, limit);
        }
        let mut commits = match &repository.backend {
            RepositoryBackend::Git(reader) => {
                reader.history(query, branch_refs, skip, limit + 1)?
            }
            RepositoryBackend::Svn(_) => unreachable!(),
        };
        let upstream_has_more = commits.len() > limit;
        commits.truncate(limit);
        let full_len = commits.len();
        bounded_page(
            commits,
            |len| (skip + len, upstream_has_more || len < full_len),
            "history item exceeds the control frame budget",
            "failed to encode the history page",
        )
    }

    fn branches(&self, repository_id: &str, skip: usize, limit: usize) -> anyhow::Result<Value> {
        let mut state = self.lock()?;
        let repository = self.ensure_repository_mut(&mut state, repository_id)?;
        if repository.branch_cache.is_none() {
            let RepositoryBackend::Git(reader) = &repository.backend else {
                anyhow::bail!("SVN 不支持分支筛选");
            };
            repository.branch_cache = Some(reader.branches()?);
        }
        let branches = repository.branch_cache.as_deref().unwrap_or_default();
        let limit = limit.clamp(1, MAX_BRANCH_PAGE);
        let total = branches.len();
        let page = branches
            .iter()
            .skip(skip)
            .take(limit)
            .cloned()
            .collect::<Vec<_>>();
        bounded_page(
            page,
            |len| (skip + len, skip + len < total),
            "repository branch exceeds the control frame budget",
            "failed to encode the branch page",
        )
    }

    fn directory(
        &self,
        repository_id: &str,
        path: &str,
        skip: usize,
        limit: usize,
    ) -> anyhow::Result<Value> {
        let state = self.lock()?;
        let repository = self.ensure_repository(&state, repository_id)?;
        let entries = match &repository.backend {
            RepositoryBackend::Git(reader) => reader.directory(path)?,
            RepositoryBackend::Svn(repository) => repository.directory(path)?,
        };
        let total = entries.len();
        let page = entries
            .into_iter()
            .skip(skip)
            .take(limit.clamp(1, MAX_FILE_PAGE))
            .collect::<Vec<_>>();
        bounded_page(
            page,
            |len| (skip + len, skip + len < total),
            "repository entry exceeds the control frame budget",
            "failed to encode the repository directory page",
        )
    }

    fn repository_file(
        &self,
        repository_id: &str,
        path: &str,
    ) -> anyhow::Result<Arc<winrisef_version_control::PreviewContent>> {
        let state = self.lock()?;
        let repository = self.ensure_repository(&state, repository_id)?;
        match &repository.backend {
            RepositoryBackend::Git(reader) => Ok(Arc::new(reader.repository_file(path)?)),
            RepositoryBackend::Svn(repository) => repository.repository_file(path),
        }
    }

    fn repository_image(&self, repository_id: &str, path: &str) -> anyhow::Result<ImagePreview> {
        let content_type = mime_guess::from_path(path)
            .first_raw()
            .filter(|value| value.starts_with("image/"))
            .context("selected repository file is not a supported image")?;
        let state = self.lock()?;
        let repository = self.ensure_repository(&state, repository_id)?;
        let bytes = match &repository.backend {
            RepositoryBackend::Git(reader) => reader.repository_image(path)?,
            RepositoryBackend::Svn(repository) => repository.repository_image(path)?,
        };
        Ok(ImagePreview {
            bytes,
            content_type,
        })
    }

    fn open_diff(
        &self,
        repository_id: &str,
        old: RevisionRef,
        new: RevisionRef,
        group: WorkingTreeGroup,
    ) -> anyhow::Result<Value> {
        let mut state = self.lock()?;
        let repository = self.ensure_repository_mut(&mut state, repository_id)?;
        let diff = match &repository.backend {
            RepositoryBackend::Git(reader) => {
                DiffState::Git(Arc::new(reader.create_diff(old, new, group)?))
            }
            RepositoryBackend::Svn(svn) => {
                DiffState::Svn(Arc::new(svn.open_diff(&old, &new, group)?))
            }
        };
        let id = random_id()?;
        let (summary, total_files) = diff_summary(&diff);
        repository.diffs.insert(id.clone(), diff);
        repository.diff_order.push_back(id.clone());
        while repository.diff_order.len() > MAX_DIFF_SESSIONS {
            if let Some(expired) = repository.diff_order.pop_front() {
                repository.diffs.remove(&expired);
            }
        }
        Ok(serde_json::json!({ "diffId": id, "summary": summary, "totalFiles": total_files }))
    }

    fn diff_files(
        &self,
        repository_id: &str,
        diff_id: &str,
        skip: usize,
        limit: usize,
    ) -> anyhow::Result<Value> {
        let state = self.lock()?;
        let repository = self.ensure_repository(&state, repository_id)?;
        let diff = repository
            .diffs
            .get(diff_id)
            .context("diff session is no longer available")?;
        let limit = limit.clamp(1, MAX_FILE_PAGE);
        let total = diff_len(diff);
        let end = skip.saturating_add(limit).min(total);
        let items = if skip < end {
            diff_files_json(diff, skip, end - skip)
        } else {
            Vec::new()
        };
        bounded_page(
            items,
            |len| (skip + len, skip + len < total),
            "diff file item exceeds the control frame budget",
            "failed to encode the diff file page",
        )
    }

    fn preview(
        &self,
        repository_id: &str,
        diff_id: &str,
        file_id: u32,
        perspective: ConflictPerspective,
        mode: PreviewMode,
    ) -> anyhow::Result<Arc<winrisef_version_control::PreviewContent>> {
        let state = self.lock()?;
        let repository = self.ensure_repository(&state, repository_id)?;
        let diff = repository
            .diffs
            .get(diff_id)
            .context("diff session is no longer available")?;
        match (&repository.backend, diff) {
            (RepositoryBackend::Git(reader), DiffState::Git(diff)) => {
                Ok(Arc::new(reader.preview(diff, file_id, perspective)?))
            }
            (RepositoryBackend::Svn(repository), DiffState::Svn(diff)) => match mode {
                PreviewMode::Full => Ok(repository.preview(diff, file_id, perspective)?),
                PreviewMode::Patch => Ok(repository.patch_preview(diff, file_id)?),
            },
            _ => anyhow::bail!("repository backend and diff do not match"),
        }
    }

    fn prepare_export(
        &self,
        repository_id: &str,
        diff_id: &str,
        format: ExportFormat,
        layout: ExportLayout,
        file_selection: FileSelection,
    ) -> anyhow::Result<Value> {
        let mut state = self.lock()?;
        let repository = self.ensure_repository(&state, repository_id)?;
        let RepositoryBackend::Git(reader) = &repository.backend else {
            anyhow::bail!("SVN 导出将在下一阶段开放；当前可查看和预览 SVN 差异");
        };
        let DiffState::Git(diff) = repository
            .diffs
            .get(diff_id)
            .context("diff session is no longer available")?
        else {
            anyhow::bail!("repository backend and diff do not match");
        };
        let diff = Arc::clone(diff);
        let options = ExportOptions {
            format,
            layout,
            selected_file_ids: file_selection.resolve(diff.len())?,
        };
        anyhow::ensure!(!options.selected_file_ids.is_empty(), "no files selected");
        let selected_ids = options
            .selected_file_ids
            .iter()
            .copied()
            .collect::<HashSet<_>>();
        anyhow::ensure!(
            selected_ids.len() == options.selected_file_ids.len(),
            "selection contains duplicate file ids"
        );
        let selectable = diff
            .files()
            .filter(|file| selected_ids.contains(&file.file_id))
            .collect::<Vec<_>>();
        anyhow::ensure!(
            selectable.len() == selected_ids.len()
                && selectable
                    .iter()
                    .all(|file| !file.is_binary && !file.export_too_large),
            "selection contains an unsupported file"
        );
        let extension = options.format.extension();
        let path = crate::native_dialog::save_file(
            rfd::FileDialog::new()
                .set_title("导出 Git 对比")
                .set_file_name(format!("git-diff.{extension}"))
                .add_filter(extension.to_uppercase(), &[extension]),
        );
        let Some(path) = path else {
            return Ok(serde_json::json!({ "cancelled": true }));
        };
        let inside_repository = is_inside(path.as_path(), reader.root_path());
        let id = random_id()?;
        state.pending_exports.clear();
        state.pending_exports.insert(
            id.clone(),
            PendingExport {
                id: id.clone(),
                repository_id: repository_id.to_owned(),
                diff,
                path: path.clone(),
                inside_repository,
                options,
            },
        );
        Ok(
            serde_json::json!({ "cancelled": false, "exportTargetId": id, "insideRepository": inside_repository }),
        )
    }

    fn begin_export(&self, target_id: &str, allow_inside: bool) -> anyhow::Result<ExportJob> {
        let mut state = self.lock()?;
        anyhow::ensure!(
            state.active_export.is_none(),
            "another export is already running"
        );
        let pending = state
            .pending_exports
            .remove(target_id)
            .context("export target is no longer available")?;
        anyhow::ensure!(
            !pending.inside_repository || allow_inside,
            "export inside the repository requires confirmation"
        );
        let reader = {
            let repository = self.ensure_repository(&state, &pending.repository_id)?;
            match &repository.backend {
                RepositoryBackend::Git(reader) => reader.clone(),
                RepositoryBackend::Svn(_) => anyhow::bail!("SVN 导出不可用"),
            }
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        state.active_export = Some(ActiveExport {
            id: pending.id.clone(),
            cancelled: Arc::clone(&cancelled),
        });
        Ok(ExportJob {
            target_id: pending.id,
            reader,
            diff: pending.diff,
            path: pending.path,
            inside_repository: pending.inside_repository,
            options: pending.options,
            cancelled,
        })
    }

    fn cancel_export(&self, target_id: &str) -> anyhow::Result<Value> {
        let mut state = self.lock()?;
        if state.pending_exports.remove(target_id).is_some() {
            return Ok(serde_json::json!({ "cancelled": true }));
        }
        if let Some(active) = &state.active_export
            && active.id == target_id
        {
            active.cancelled.store(true, Ordering::Release);
            return Ok(serde_json::json!({ "cancelled": true }));
        }
        Ok(serde_json::json!({ "cancelled": false }))
    }

    fn finish_export(&self, target_id: &str) {
        if let Ok(mut state) = self.state.lock()
            && state
                .active_export
                .as_ref()
                .is_some_and(|active| active.id == target_id)
        {
            state.active_export = None;
        }
    }

    fn shutdown(&self) {
        if let Ok(mut state) = self.state.lock() {
            cancel_active_export(&mut state);
            state.repository = None;
            state.candidates.clear();
            state.pending_exports.clear();
        }
    }

    fn ensure_repository<'a>(
        &self,
        state: &'a ManagerState,
        id: &str,
    ) -> anyhow::Result<&'a RepositoryState> {
        let repository = state.repository.as_ref().context("no repository is open")?;
        anyhow::ensure!(repository.id == id, "repository authorization is invalid");
        Ok(repository)
    }

    fn ensure_repository_mut<'a>(
        &self,
        state: &'a mut ManagerState,
        id: &str,
    ) -> anyhow::Result<&'a mut RepositoryState> {
        let repository = state.repository.as_mut().context("no repository is open")?;
        anyhow::ensure!(repository.id == id, "repository authorization is invalid");
        Ok(repository)
    }

    fn lock(&self) -> anyhow::Result<std::sync::MutexGuard<'_, ManagerState>> {
        self.state
            .lock()
            .map_err(|_| anyhow::anyhow!("version-control state is unavailable"))
    }
}

fn cancel_active_export(state: &mut ManagerState) {
    if let Some(active) = &state.active_export {
        active.cancelled.store(true, Ordering::Release);
    }
}

struct SessionGuard(Arc<VersionControlManager>);

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

struct ExportJob {
    target_id: String,
    reader: RepositoryReader,
    diff: Arc<DiffSession>,
    path: PathBuf,
    inside_repository: bool,
    options: ExportOptions,
    cancelled: Arc<AtomicBool>,
}

pub async fn run_session(
    session: Session,
    authority: TicketAuthority,
    manager: Arc<VersionControlManager>,
) -> anyhow::Result<()> {
    let _guard = SessionGuard(Arc::clone(&manager));
    let (mut send, mut recv) = tokio::time::timeout(AUTH_TIMEOUT, session.accept_bi())
        .await
        .context("timed out waiting for version-control stream")?
        .context("failed to accept version-control stream")?;
    let hello = tokio::time::timeout(AUTH_TIMEOUT, read_frame(&mut recv))
        .await
        .context("timed out waiting for version-control authentication")??
        .context("version-control stream ended before hello")?;
    let BridgeInput::Hello {
        version,
        launch_token,
    } = hello
    else {
        anyhow::bail!("version-control hello is required");
    };
    let token = parse_hex::<16>(&launch_token, "version-control launch token")?;
    let accepted = version == VERSION && authority.consume_launch_token(&token)?;
    write_frame(
        &mut send,
        &BridgeOutput::HelloAck {
            version: VERSION,
            accepted,
            error: (!accepted).then_some("Version or launch token was rejected"),
        },
    )
    .await?;
    anyhow::ensure!(accepted, "version-control authentication was rejected");

    let mut events = manager.subscribe();
    loop {
        tokio::select! {
            input = read_frame(&mut recv) => {
                let Some(input) = input? else { break };
                let (request_id, result, preview) = handle_input(input, Arc::clone(&manager)).await?;
                let output = match result {
                    Ok(value) => BridgeOutput::Response { request_id, ok: true, result: Some(value), error: None },
                    Err(error) => BridgeOutput::Response { request_id, ok: false, result: None, error: Some(error.to_string()) },
                };
                write_frame(&mut send, &output).await?;
                if let Some(content) = preview { write_preview_stream(&session, request_id, content).await?; }
            }
            event = events.recv() => match event {
                Ok(event) => write_frame(&mut send, &event).await?,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }
    session.close(0, b"version-control bridge closed");
    Ok(())
}

async fn handle_input(
    input: BridgeInput,
    manager: Arc<VersionControlManager>,
) -> anyhow::Result<(u32, anyhow::Result<Value>, Option<PreviewStream>)> {
    let (request_id, task) = match input {
        BridgeInput::Hello { .. } => anyhow::bail!("hello cannot be repeated"),
        BridgeInput::SelectRepository { request_id } => (request_id, BlockingTask::Select),
        BridgeInput::OpenRepositoryCandidate {
            request_id,
            candidate_id,
        } => (request_id, BlockingTask::OpenCandidate(candidate_id)),
        BridgeInput::ConnectHistory {
            request_id,
            repository_id,
        } => (request_id, BlockingTask::ConnectHistory(repository_id)),
        BridgeInput::CloseRepository {
            request_id,
            repository_id,
        } => (request_id, BlockingTask::Close(repository_id)),
        BridgeInput::RefreshRepository {
            request_id,
            repository_id,
        } => (request_id, BlockingTask::Refresh(repository_id)),
        BridgeInput::GetHistoryPage {
            request_id,
            repository_id,
            query,
            branch_refs,
            skip,
            limit,
        } => (
            request_id,
            BlockingTask::History(repository_id, query, branch_refs, skip, limit),
        ),
        BridgeInput::GetBranchesPage {
            request_id,
            repository_id,
            skip,
            limit,
        } => (
            request_id,
            BlockingTask::Branches(repository_id, skip, limit),
        ),
        BridgeInput::GetDirectoryPage {
            request_id,
            repository_id,
            path,
            skip,
            limit,
        } => (
            request_id,
            BlockingTask::Directory(repository_id, path, skip, limit),
        ),
        BridgeInput::OpenRepositoryFile {
            request_id,
            repository_id,
            path,
        } => (
            request_id,
            BlockingTask::RepositoryFile(repository_id, path),
        ),
        BridgeInput::OpenRepositoryImage {
            request_id,
            repository_id,
            path,
        } => (
            request_id,
            BlockingTask::RepositoryImage(repository_id, path),
        ),
        BridgeInput::OpenDiff {
            request_id,
            repository_id,
            old_revision,
            new_revision,
            group,
        } => (
            request_id,
            BlockingTask::OpenDiff(repository_id, old_revision, new_revision, group),
        ),
        BridgeInput::GetDiffFilesPage {
            request_id,
            repository_id,
            diff_id,
            skip,
            limit,
        } => (
            request_id,
            BlockingTask::Files(repository_id, diff_id, skip, limit),
        ),
        BridgeInput::OpenFilePreview {
            request_id,
            repository_id,
            diff_id,
            file_id,
            perspective,
            mode,
        } => (
            request_id,
            BlockingTask::Preview(repository_id, diff_id, file_id, perspective, mode),
        ),
        BridgeInput::PrepareExport {
            request_id,
            repository_id,
            diff_id,
            format,
            layout,
            file_selection,
        } => (
            request_id,
            BlockingTask::PrepareExport(repository_id, diff_id, format, layout, file_selection),
        ),
        BridgeInput::ConfirmExport {
            request_id,
            export_target_id,
            allow_inside_repository,
        } => {
            let job = manager.begin_export(&export_target_id, allow_inside_repository);
            match job {
                Ok(job) => {
                    spawn_export(Arc::clone(&manager), job);
                    return Ok((request_id, Ok(serde_json::json!({ "started": true })), None));
                }
                Err(error) => return Ok((request_id, Err(error), None)),
            }
        }
        BridgeInput::CancelExport {
            request_id,
            export_target_id,
        } => (request_id, BlockingTask::CancelExport(export_target_id)),
    };
    let result = tokio::task::spawn_blocking(move || run_task(&manager, task))
        .await
        .context("version-control worker panicked")?;
    match result {
        Ok(TaskResult::Value(value)) => Ok((request_id, Ok(value), None)),
        Ok(TaskResult::Stream(content)) => Ok((
            request_id,
            Ok(serde_json::json!({ "stream": true })),
            Some(content),
        )),
        Err(error) => Ok((request_id, Err(error), None)),
    }
}

enum BlockingTask {
    Select,
    OpenCandidate(String),
    ConnectHistory(String),
    Close(String),
    Refresh(String),
    History(String, Option<String>, Option<Vec<String>>, usize, usize),
    Branches(String, usize, usize),
    Directory(String, String, usize, usize),
    RepositoryFile(String, String),
    RepositoryImage(String, String),
    OpenDiff(String, RevisionRef, RevisionRef, WorkingTreeGroup),
    Files(String, String, usize, usize),
    Preview(String, String, u32, ConflictPerspective, PreviewMode),
    PrepareExport(String, String, ExportFormat, ExportLayout, FileSelection),
    CancelExport(String),
}
enum TaskResult {
    Value(Value),
    Stream(PreviewStream),
}

fn run_task(manager: &VersionControlManager, task: BlockingTask) -> anyhow::Result<TaskResult> {
    let value = match task {
        BlockingTask::Select => manager.select_repository()?,
        BlockingTask::OpenCandidate(id) => manager.open_repository_candidate(&id)?,
        BlockingTask::ConnectHistory(id) => manager.connect_history(&id)?,
        BlockingTask::Close(id) => manager.close_repository(&id)?,
        BlockingTask::Refresh(id) => manager.refresh(&id)?,
        BlockingTask::History(id, query, branch_refs, skip, limit) => {
            manager.history(&id, query.as_deref(), branch_refs.as_deref(), skip, limit)?
        }
        BlockingTask::Branches(id, skip, limit) => manager.branches(&id, skip, limit)?,
        BlockingTask::Directory(id, path, skip, limit) => {
            manager.directory(&id, &path, skip, limit)?
        }
        BlockingTask::RepositoryFile(id, path) => {
            return Ok(TaskResult::Stream(PreviewStream::Text(
                manager.repository_file(&id, &path)?,
            )));
        }
        BlockingTask::RepositoryImage(id, path) => {
            return Ok(TaskResult::Stream(PreviewStream::Image(
                manager.repository_image(&id, &path)?,
            )));
        }
        BlockingTask::OpenDiff(id, old, new, group) => manager.open_diff(&id, old, new, group)?,
        BlockingTask::Files(id, diff, skip, limit) => {
            manager.diff_files(&id, &diff, skip, limit)?
        }
        BlockingTask::Preview(id, diff, file, perspective, mode) => {
            return Ok(TaskResult::Stream(PreviewStream::Text(manager.preview(
                &id,
                &diff,
                file,
                perspective,
                mode,
            )?)));
        }
        BlockingTask::PrepareExport(id, diff, format, layout, selection) => {
            manager.prepare_export(&id, &diff, format, layout, selection)?
        }
        BlockingTask::CancelExport(id) => manager.cancel_export(&id)?,
    };
    Ok(TaskResult::Value(value))
}

fn spawn_export(manager: Arc<VersionControlManager>, job: ExportJob) {
    tokio::spawn(async move {
        let target_id = job.target_id.clone();
        let event = tokio::task::spawn_blocking(move || run_export(job)).await;
        manager.finish_export(&target_id);
        let event = match event {
            Ok(Ok(event)) => event,
            Ok(Err(error)) => ExportEvent::Failed {
                export_target_id: target_id,
                error: error.to_string(),
            },
            Err(error) => ExportEvent::Failed {
                export_target_id: target_id,
                error: error.to_string(),
            },
        };
        let _ = manager.events.send(event);
    });
}

fn run_export(job: ExportJob) -> anyhow::Result<ExportEvent> {
    let file_name = job
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("git-diff");
    let temp = job
        .path
        .with_file_name(format!(".{file_name}.{}.tmp", job.target_id));
    let result = (|| -> anyhow::Result<()> {
        let file = File::create(&temp)?;
        let mut writer = CancellableWriter {
            inner: BufWriter::new(file),
            cancelled: Arc::clone(&job.cancelled),
        };
        job.reader
            .write_export(&job.diff, &job.options, &mut writer)?;
        writer.flush()?;
        writer.inner.get_ref().sync_all()?;
        anyhow::ensure!(!job.cancelled.load(Ordering::Acquire), "export cancelled");
        winrisef_platform::atomic_replace(&temp, &job.path)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        if job.cancelled.load(Ordering::Acquire) {
            return Ok(ExportEvent::Cancelled {
                export_target_id: job.target_id,
            });
        }
        return Err(error);
    }
    Ok(ExportEvent::Complete {
        export_target_id: job.target_id,
        inside_repository: job.inside_repository,
    })
}

struct CancellableWriter<W> {
    inner: W,
    cancelled: Arc<AtomicBool>,
}
impl<W: Write> Write for CancellableWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "export cancelled",
            ));
        }
        self.inner.write(buffer)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn random_id() -> anyhow::Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|error| anyhow::anyhow!("failed to create opaque id: {error}"))?;
    Ok(crate::certificate::format_hex(&bytes))
}

fn is_inside(path: &Path, root: &Path) -> bool {
    let parent = path.parent().unwrap_or(path);
    let normalized_parent = parent
        .canonicalize()
        .unwrap_or_else(|_| parent.to_path_buf());
    let normalized_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    normalized_parent.starts_with(normalized_root)
}
