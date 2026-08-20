use serde::{Deserialize, Serialize};
use serde_json::Value;
use winrisef_version_control::{
    ConflictPerspective, ExportFormat, ExportLayout, RevisionRef, WorkingTreeGroup,
};

use super::file_selection::FileSelection;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub(crate) enum BridgeInput {
    Hello {
        version: u16,
        #[serde(rename = "launchToken")]
        launch_token: String,
    },
    SelectRepository {
        #[serde(rename = "requestId")]
        request_id: u32,
    },
    OpenRepositoryCandidate {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "candidateId")]
        candidate_id: String,
    },
    ConnectHistory {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "repositoryId")]
        repository_id: String,
    },
    CloseRepository {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "repositoryId")]
        repository_id: String,
    },
    GetHistoryPage {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "repositoryId")]
        repository_id: String,
        query: Option<String>,
        #[serde(rename = "branchRefs")]
        branch_refs: Option<Vec<String>>,
        skip: usize,
        limit: usize,
    },
    GetBranchesPage {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "repositoryId")]
        repository_id: String,
        skip: usize,
        limit: usize,
    },
    GetDirectoryPage {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "repositoryId")]
        repository_id: String,
        path: String,
        skip: usize,
        limit: usize,
    },
    OpenRepositoryFile {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "repositoryId")]
        repository_id: String,
        path: String,
    },
    OpenRepositoryImage {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "repositoryId")]
        repository_id: String,
        path: String,
    },
    OpenDiff {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "repositoryId")]
        repository_id: String,
        #[serde(rename = "oldRevision")]
        old_revision: RevisionRef,
        #[serde(rename = "newRevision")]
        new_revision: RevisionRef,
        group: WorkingTreeGroup,
    },
    GetDiffFilesPage {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "repositoryId")]
        repository_id: String,
        #[serde(rename = "diffId")]
        diff_id: String,
        skip: usize,
        limit: usize,
    },
    OpenFilePreview {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "repositoryId")]
        repository_id: String,
        #[serde(rename = "diffId")]
        diff_id: String,
        #[serde(rename = "fileId")]
        file_id: u32,
        perspective: ConflictPerspective,
        mode: PreviewMode,
    },
    PrepareExport {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "repositoryId")]
        repository_id: String,
        #[serde(rename = "diffId")]
        diff_id: String,
        format: ExportFormat,
        layout: ExportLayout,
        #[serde(rename = "fileSelection")]
        file_selection: FileSelection,
    },
    ConfirmExport {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "exportTargetId")]
        export_target_id: String,
        #[serde(rename = "allowInsideRepository")]
        allow_inside_repository: bool,
    },
    CancelExport {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "exportTargetId")]
        export_target_id: String,
    },
    RefreshRepository {
        #[serde(rename = "requestId")]
        request_id: u32,
        #[serde(rename = "repositoryId")]
        repository_id: String,
    },
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PreviewMode {
    Full,
    Patch,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub(super) enum BridgeOutput<'a> {
    HelloAck {
        version: u16,
        accepted: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<&'a str>,
    },
    Response {
        #[serde(rename = "requestId")]
        request_id: u32,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub(super) enum ExportEvent {
    #[serde(rename = "export-complete")]
    Complete {
        #[serde(rename = "exportTargetId")]
        export_target_id: String,
        #[serde(rename = "insideRepository")]
        inside_repository: bool,
    },
    #[serde(rename = "export-failed")]
    Failed {
        #[serde(rename = "exportTargetId")]
        export_target_id: String,
        error: String,
    },
    #[serde(rename = "export-cancelled")]
    Cancelled {
        #[serde(rename = "exportTargetId")]
        export_target_id: String,
    },
}
