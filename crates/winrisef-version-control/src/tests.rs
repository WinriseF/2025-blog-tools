use std::{
    fs,
    path::{Path, PathBuf},
};

use git2::{IndexAddOption, Repository, Signature};

use crate::{
    ConflictPerspective, PREVIEW_SIDE_LIMIT, RepositoryReader, RevisionRef, WorkingTreeGroup,
};

struct TestRepository {
    path: PathBuf,
}

impl TestRepository {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "winrisef-vc-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        fs::create_dir_all(&path).expect("create temporary repository");
        Self { path }
    }

    fn repository(&self) -> Repository {
        Repository::open(&self.path).expect("open repository")
    }

    fn write(&self, relative: &str, bytes: impl AsRef<[u8]>) {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create file parent");
        }
        fs::write(path, bytes).expect("write fixture");
    }

    fn commit_all(&self, message: &str) -> String {
        let repository = self.repository();
        let mut index = repository.index().expect("index");
        index
            .add_all(["*"], IndexAddOption::DEFAULT, None)
            .expect("stage files");
        index.write().expect("write index");
        let tree_id = index.write_tree().expect("write tree");
        let tree = repository.find_tree(tree_id).expect("find tree");
        let signature =
            Signature::now("WinriseF Test", "test@winrisef.invalid").expect("signature");
        let parents = repository
            .head()
            .ok()
            .and_then(|head| head.peel_to_commit().ok())
            .into_iter()
            .collect::<Vec<_>>();
        let parent_refs = parents.iter().collect::<Vec<_>>();
        repository
            .commit(
                Some("HEAD"),
                &signature,
                &signature,
                message,
                &tree,
                &parent_refs,
            )
            .expect("commit")
            .to_string()
    }
}

impl Drop for TestRepository {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn discovers_subdirectory_and_reads_history_and_worktree_diff() {
    let fixture = TestRepository::new("normal");
    Repository::init(&fixture.path).expect("init repository");
    fixture.write("src/demo.txt", "one\n");
    let head = fixture.commit_all("initial commit");
    fixture.write("src/demo.txt", "one\ntwo\n");

    let reader = RepositoryReader::discover(&fixture.path.join("src")).expect("discover");
    let overview = reader.overview().expect("overview");
    assert_eq!(overview.head_hash.as_deref(), Some(head.as_str()));
    assert!(overview.has_unstaged_changes);
    let history = reader
        .history(Some("initial"), None, 0, 10)
        .expect("history");
    assert_eq!(history.len(), 1);

    let diff = reader
        .create_diff(
            RevisionRef::Commit { oid: head },
            RevisionRef::WorkingTree,
            WorkingTreeGroup::All,
        )
        .expect("worktree diff");
    assert_eq!(diff.len(), 1);
    let file_id = diff.files().next().expect("diff file").file_id;
    let preview = reader
        .preview(&diff, file_id, ConflictPerspective::BaseToOurs)
        .expect("preview");
    assert_eq!(preview.original, "one\n");
    assert_eq!(preview.modified, "one\ntwo\n");
}

#[test]
fn filters_history_to_selected_local_branch_heads() {
    let fixture = TestRepository::new("branches");
    Repository::init(&fixture.path).expect("init repository");
    fixture.write("demo.txt", "base\n");
    let base = fixture.commit_all("base");
    {
        let repository = fixture.repository();
        let commit = repository
            .find_commit(git2::Oid::from_str(&base).expect("base oid"))
            .expect("base commit");
        repository
            .branch("feature", &commit, false)
            .expect("feature branch");
    }
    fixture.write("demo.txt", "main\n");
    fixture.commit_all("main");

    let reader = RepositoryReader::discover(&fixture.path).expect("discover");
    let branches = reader.branches().expect("branches");
    let feature = branches
        .iter()
        .find(|branch| branch.name == "feature")
        .expect("feature");
    let refs = vec![feature.id.clone()];
    let history = reader
        .history(None, Some(&refs), 0, 10)
        .expect("filtered history");

    assert_eq!(history.len(), 1);
    assert_eq!(history[0].hash, base);
    assert!(
        history[0]
            .refs
            .iter()
            .any(|reference| reference.name == "feature")
    );
}

#[test]
fn reads_bounded_repository_images_without_text_decoding() {
    let fixture = TestRepository::new("image");
    Repository::init(&fixture.path).expect("init repository");
    let bytes = [0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46];
    fixture.write("preview.jpg", bytes);
    fixture.commit_all("image");

    let reader = RepositoryReader::discover(&fixture.path).expect("discover");
    assert_eq!(
        reader.repository_image("preview.jpg").expect("image"),
        bytes
    );
}

#[test]
fn separates_staged_unstaged_and_untracked_changes() {
    let fixture = TestRepository::new("groups");
    Repository::init(&fixture.path).expect("init repository");
    fixture.write("tracked.txt", "base\n");
    let head = fixture.commit_all("base");

    fixture.write("tracked.txt", "staged\n");
    let repository = fixture.repository();
    let mut index = repository.index().expect("index");
    index
        .add_path(Path::new("tracked.txt"))
        .expect("stage tracked");
    index.write().expect("write index");
    fixture.write("tracked.txt", "working\n");
    fixture.write("new.txt", "untracked\n");
    let reader = RepositoryReader::discover(&fixture.path).expect("discover");

    for group in [WorkingTreeGroup::Staged, WorkingTreeGroup::Unstaged] {
        let diff = reader
            .create_diff(
                RevisionRef::Commit { oid: head.clone() },
                if group == WorkingTreeGroup::Staged {
                    RevisionRef::Index
                } else {
                    RevisionRef::WorkingTree
                },
                group,
            )
            .expect("group diff");
        assert!(diff.files().any(|file| file.path == "tracked.txt"));
    }
    let untracked = reader
        .create_diff(
            RevisionRef::Empty,
            RevisionRef::WorkingTree,
            WorkingTreeGroup::Untracked,
        )
        .expect("untracked diff");
    assert!(untracked.files().any(|file| file.path == "new.txt"));
}

#[test]
fn marks_preview_limit_for_browser_export() {
    let fixture = TestRepository::new("limits-export");
    Repository::init(&fixture.path).expect("init repository");
    fixture.write("demo.txt", "before\n");
    let head = fixture.commit_all("base");
    fixture.write("demo.txt", "after\n");
    let reader = RepositoryReader::discover(&fixture.path).expect("discover");
    fixture.write("demo.txt", vec![b'x'; PREVIEW_SIDE_LIMIT + 1]);
    let large = reader
        .create_diff(
            RevisionRef::Commit { oid: head },
            RevisionRef::WorkingTree,
            WorkingTreeGroup::All,
        )
        .expect("large diff");
    let large_file = large.files().next().expect("large diff file");
    assert!(large_file.preview_too_large);
    assert!(!large_file.export_too_large);
    let body = reader.file_sides(&large, large_file.file_id, ConflictPerspective::HeadToWorking).unwrap();
    assert_eq!(body.modified.len(), PREVIEW_SIDE_LIMIT + 1);
}

#[test]
fn generates_native_rename_patch_on_request() {
    let fixture = TestRepository::new("rename-export");
    Repository::init(&fixture.path).expect("init repository");
    fixture.write("before.txt", "same content\n");
    let before = fixture.commit_all("before rename");
    fs::rename(
        fixture.path.join("before.txt"),
        fixture.path.join("after.txt"),
    )
    .expect("rename fixture");
    let after = fixture.commit_all("after rename");
    let reader = RepositoryReader::discover(&fixture.path).expect("discover");
    let diff = reader
        .create_diff(
            RevisionRef::Commit { oid: before },
            RevisionRef::Commit { oid: after },
            WorkingTreeGroup::All,
        )
        .expect("rename diff");
    assert_eq!(diff.len(), 1);
    let file = diff.files().next().expect("renamed file");
    assert_eq!(file.status, "Renamed");
    let output = reader
        .patch_preview(&diff, file.file_id, ConflictPerspective::HeadToWorking)
        .unwrap()
        .original;
    assert!(output.contains("rename from before.txt"));
    assert!(output.contains("rename to after.txt"));
}

#[test]
fn stash_patches_match_both_tracked_and_untracked_records() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = TestRepository::new("stash-patch");
    let mut repository = Repository::init(&fixture.path)?;
    fixture.write("tracked.txt", "before\n");
    let base = fixture.commit_all("base");
    fixture.write("tracked.txt", "tracked change\n");
    fixture.write("new.txt", "new content\n");
    let author = Signature::now("Fixture", "fixture@example.invalid")?;
    let oid = repository.stash_save(&author, "both", Some(git2::StashFlags::INCLUDE_UNTRACKED))?;
    let reader = RepositoryReader::discover(&fixture.path)?;
    let session = reader.create_diff(
        RevisionRef::Commit { oid: base }, RevisionRef::Stash { oid: oid.to_string() }, WorkingTreeGroup::All,
    )?;
    assert_eq!(session.len(), 2);
    for (file, (path, addition)) in session.files().zip([("new.txt", "+new content"), ("tracked.txt", "+tracked change")]) {
        assert_eq!(file.path, path);
        let patch = reader.patch_preview(&session, file.file_id, ConflictPerspective::HeadToWorking)?;
        assert!(patch.original.lines().any(|line| line == addition));
    }
    Ok(())
}

#[test]
fn handles_large_diff_as_metadata_without_preview_payload() {
    let fixture = TestRepository::new("large-diff");
    Repository::init(&fixture.path).expect("init repository");
    let before = (0..150_000)
        .map(|line| format!("before-{line:06}-payload\n"))
        .collect::<String>();
    fixture.write("large.txt", before);
    let before = fixture.commit_all("large before");
    let after = (0..150_000)
        .map(|line| format!("after-{line:06}-payload\n"))
        .collect::<String>();
    fixture.write("large.txt", after);
    let after = fixture.commit_all("large after");

    let reader = RepositoryReader::discover(&fixture.path).expect("discover");
    let diff = reader
        .create_diff(
            RevisionRef::Commit { oid: before },
            RevisionRef::Commit { oid: after },
            WorkingTreeGroup::All,
        )
        .expect("large diff");
    assert_eq!(diff.len(), 1);
    assert!(
        diff.files()
            .next()
            .expect("large diff file")
            .preview_too_large
    );
    assert_eq!(diff.summary.insertions, 150_000);
    assert_eq!(diff.summary.deletions, 150_000);
}

#[test]
fn historical_diff_does_not_inherit_worktree_groups() {
    let fixture = TestRepository::new("historical-groups");
    Repository::init(&fixture.path).expect("init repository");
    fixture.write("tracked.txt", "one\n");
    let before = fixture.commit_all("before");
    fixture.write("tracked.txt", "two\n");
    let after = fixture.commit_all("after");
    fixture.write("tracked.txt", "working\n");

    let reader = RepositoryReader::discover(&fixture.path).expect("discover");
    let diff = reader
        .create_diff(
            RevisionRef::Commit { oid: before },
            RevisionRef::Commit { oid: after },
            WorkingTreeGroup::All,
        )
        .expect("historical diff");
    assert!(diff.files().all(|file| file.groups.is_empty()));
}

#[test]
fn opens_bare_repository_without_worktree_state() {
    let fixture = TestRepository::new("bare");
    Repository::init_bare(&fixture.path).expect("init bare repository");
    let reader = RepositoryReader::discover(&fixture.path).expect("discover bare");
    let overview = reader.overview().expect("bare overview");
    assert!(overview.is_bare);
    assert!(!overview.has_staged_changes);
    assert!(!overview.has_unstaged_changes);
}
