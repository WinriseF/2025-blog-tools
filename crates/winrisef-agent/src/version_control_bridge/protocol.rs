use serde::{Deserialize, Serialize};
use serde_json::Value;
use winrisef_version_control::{ConflictPerspective, RevisionRef, WorkingTreeGroup};

#[derive(Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub(crate) enum BridgeInput {
    Hello {
        version: u16,
        launch_token: String,
    },
    SelectRepository {
        request_id: u32,
    },
    OpenRepositoryCandidate {
        request_id: u32,
        candidate_id: String,
    },
    ConnectHistory {
        request_id: u32,
        repository_id: String,
    },
    CloseRepository {
        request_id: u32,
        repository_id: String,
    },
    GetHistoryPage {
        request_id: u32,
        repository_id: String,
        query: Option<String>,
        branch_refs: Option<Vec<String>>,
        skip: usize,
        limit: usize,
    },
    GetBranchesPage {
        request_id: u32,
        repository_id: String,
        skip: usize,
        limit: usize,
    },
    GetDirectoryPage {
        request_id: u32,
        repository_id: String,
        path: String,
        skip: usize,
        limit: usize,
    },
    OpenRepositoryFile {
        request_id: u32,
        repository_id: String,
        path: String,
    },
    OpenRepositoryImage {
        request_id: u32,
        repository_id: String,
        path: String,
    },
    OpenDiff {
        request_id: u32,
        repository_id: String,
        old_revision: RevisionRef,
        new_revision: RevisionRef,
        group: WorkingTreeGroup,
    },
    GetDiffFilesPage {
        request_id: u32,
        repository_id: String,
        diff_id: String,
        skip: usize,
        limit: usize,
    },
    OpenFilePreview {
        request_id: u32,
        repository_id: String,
        diff_id: String,
        file_id: u32,
        perspective: ConflictPerspective,
        mode: PreviewMode,
    },
    RefreshRepository {
        request_id: u32,
        repository_id: String,
    },
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PreviewMode {
    Full,
    Sides,
    Patch,
}

#[derive(Serialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub(super) enum BridgeOutput<'a> {
    HelloAck {
        version: u16,
        accepted: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<&'a str>,
    },
    Response {
        request_id: u32,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}
