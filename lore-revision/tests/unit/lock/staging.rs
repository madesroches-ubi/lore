// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The locks staging takes and the commands that abandon a file release (reset and unstage), run
//! through the commands against an in-memory lock service.
// Test fixtures in their own temporary directories.
#![allow(clippy::disallowed_methods)]

use std::sync::Arc;

use lore_base::error::NoRemote;
use lore_revision::file::unmergeable::LoreUnmergeableDecision;
use lore_revision::file::unstage::UnstageOptions;
use lore_revision::interface::LoreString;
use lore_revision::lock::staging::NeedsLock;
use lore_revision::lock::staging::pending_files;
use lore_revision::lock::staging::pending_files_under;
use lore_revision::lock::staging::under_roots;
use lore_revision::node::Node;
use lore_revision::node::NodeFileMode;
use lore_revision::repository::CONFIG;
use lore_revision::repository::DOT_LORE;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_revision::util::path::RelativePath;
use lore_transport::ProtocolError;

use super::held::CALLER;
use super::held::FakeLocks;
use crate::helper::TempDir;
use crate::helper::committed_repository;
use crate::helper::path_arguments;
use crate::helper::relative_path;
use crate::helper::stage_paths;
use crate::helper::test_file_write;
use crate::refusal::CachedConnection;
use crate::refusal::RefusingProtocol;
use crate::refusal::RefusingRevision;
use crate::refusal::connected;
use crate::refusal::reopened;

/// A committed instance whose extension list makes `*.bin` unmergeable, opened over a remote that
/// serves `locks` and holds no branch, so that no file is stale.
pub(super) async fn locking_instance(
    locks: Arc<FakeLocks>,
) -> (Arc<RepositoryContext>, TempDir, CachedConnection) {
    let (repository, tempdir) = committed_locking_repository().await;
    let revision = RefusingRevision::holding_none();
    let (online, remote) = connect_locks(&repository, &tempdir, locks, revision).await;
    (online, tempdir, remote)
}

/// `repository`, opened over a remote that serves `locks` and answers branch queries with
/// `revision`.
pub(super) async fn connect_locks(
    repository: &Arc<RepositoryContext>,
    tempdir: &TempDir,
    locks: Arc<FakeLocks>,
    revision: RefusingRevision,
) -> (Arc<RepositoryContext>, CachedConnection) {
    let protocol = RefusingProtocol::default()
        .with_lock(locks)
        .with_admin(crate::refusal::admin_without_content())
        .with_revision(repository.id, Arc::new(revision));
    let remote = connected(Arc::new(protocol), repository.id).await;
    let online = reopened(repository, tempdir, Ok(remote.0.clone()));
    (online, remote)
}

/// Stores `list` as the repository's extension list in the local metadata copy, which a command
/// that can't reach the remote reads.
pub(super) async fn store_extension_list(repository: &Arc<RepositoryContext>, list: &str) {
    let mut metadata = lore_revision::metadata::Metadata::new();
    metadata
        .set_string("unmergeable", list)
        .expect("Failed to set the extension list");
    let hash = metadata
        .serialize(repository.clone())
        .await
        .expect("Failed to store the repository metadata");
    lore_revision::repository::metadata_store_hash(repository.clone(), hash)
        .await
        .expect("Failed to record the repository metadata");
}

/// A committed instance with no remote, whose extension list makes `*.bin` unmergeable.
pub(super) async fn committed_locking_repository() -> (Arc<RepositoryContext>, TempDir) {
    let (repository, tempdir) = committed_repository("", &[]).await;
    store_extension_list(&repository, "bin").await;
    (repository, tempdir)
}

pub(super) async fn unstage(
    repository: &Arc<RepositoryContext>,
    root: &std::path::Path,
    names: &[&str],
) -> Result<(), lore_revision::file::unstage::UnstageError> {
    lore_revision::file::unstage::unstage(
        repository.clone(),
        repository
            .try_write_token()
            .expect("The repository was opened for writing"),
        path_arguments(root, names),
        UnstageOptions::default(),
    )
    .await
}

pub(super) fn held(locks: &FakeLocks) -> Vec<String> {
    let mut paths = locks
        .holders()
        .into_iter()
        .map(|(path, _)| path)
        .collect::<Vec<_>>();
    paths.sort();
    paths
}

/// Staging an unmergeable file takes its lock, and a file that isn't unmergeable takes none.
#[tokio::test]
async fn staging_takes_the_lock_of_an_unmergeable_file_only() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.bin"), b"a");
        test_file_write(&root.join("b.txt"), b"b");

        stage_paths(&repository, &root, &["a.bin", "b.txt"], true, false).await;

        assert_eq!(
            locks.holders(),
            vec![("a.bin".to_string(), CALLER.to_string())]
        );
    })
    .await;
}

/// A stage takes the locks of the files it touched. A file staged earlier that holds no lock is not
/// looked at again by a stage of another file, and is locked where it is staged again.
#[tokio::test]
async fn a_later_stage_of_another_file_leaves_a_staged_file_without_a_lock_alone() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.bin"), b"a");
        stage_paths(&repository, &root, &["a.bin"], true, false).await;
        assert_eq!(held(&locks), vec!["a.bin".to_string()]);
        locks.clear();
        test_file_write(&root.join("b.bin"), b"b");

        stage_paths(&repository, &root, &["b.bin"], true, false).await;

        assert_eq!(held(&locks), vec!["b.bin".to_string()]);

        stage_paths(&repository, &root, &["a.bin"], true, true).await;

        assert_eq!(held(&locks), vec!["a.bin".to_string(), "b.bin".to_string()]);
    })
    .await;
}

/// Gives `name` the decision `decision`, staged, as `lore file unmergeable` does.
async fn decide(
    repository: &Arc<RepositoryContext>,
    root: &std::path::Path,
    name: &str,
    decision: LoreUnmergeableDecision,
) -> Result<(), lore_revision::file::unmergeable::UnmergeableError> {
    lore_revision::file::unmergeable::set(
        repository.clone(),
        repository
            .try_write_token()
            .expect("The repository was opened for writing"),
        &[LoreString::from(&root.join(name))],
        decision,
        false,
        |_, _, _| {},
    )
    .await
}

/// A decision that makes a committed file unmergeable takes its lock, as does one that makes an
/// unmergeable file mergeable, and one between two mergeable states takes none.
#[tokio::test]
async fn a_decision_change_takes_the_lock_by_either_side() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();

        decide(
            &repository,
            &root,
            "seed.txt",
            LoreUnmergeableDecision::Mergeable,
        )
        .await
        .expect("seed.txt is mergeable by the list and by the decision");
        assert!(held(&locks).is_empty(), "mergeable before and after");

        decide(
            &repository,
            &root,
            "seed.txt",
            LoreUnmergeableDecision::Unmergeable,
        )
        .await
        .expect("the decision stages");
        assert_eq!(held(&locks), vec!["seed.txt".to_string()]);
    })
    .await;
}

/// A case-only rename stages a move, which asks for the lock of the old spelling as well as the
/// new, so another user's lock on the old spelling refuses it.
#[allow(clippy::disallowed_methods)] // A test fixture in its own temporary directory.
#[tokio::test]
async fn a_case_only_rename_asks_for_the_lock_of_the_old_spelling() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("A.bin"), b"a");
        stage_paths(&repository, &root, &["A.bin"], true, false).await;
        lore_revision::commit::commit_boxed(
            repository.clone(),
            repository
                .try_write_token()
                .expect("The repository was opened for writing"),
            lore_revision::commit::CommitOptions::new("Add".to_string()),
        )
        .await
        .expect("Commit failed");
        let (_, branch) = lore_revision::instance::load_current_anchor_boxed(&repository)
            .await
            .expect("the current anchor");
        locks.clear();
        locks.hold(
            lore_revision::lock::util::assemble_resource_for_path("A.bin", branch),
            "other",
        );
        std::fs::rename(root.join("A.bin"), root.join("a.bin")).expect("rename");

        let staged = lore_revision::file::stage::stage_move(
            repository.clone(),
            repository
                .try_write_token()
                .expect("The repository was opened for writing"),
            root.join("A.bin").to_string_lossy().into_owned(),
            root.join("a.bin").to_string_lossy().into_owned(),
            lore_revision::stage::StageOptions {
                case_change: lore_revision::stage::StageCaseChange::Rename,
                scan: true,
                ..Default::default()
            },
        )
        .await;

        assert!(staged.is_err(), "the other user's lock on A.bin refuses it");
        assert_eq!(
            locks.holders(),
            vec![("A.bin".to_string(), "other".to_string())]
        );
    })
    .await;
}

/// A file a stage adds where the current revision holds a directory has no file there on the
/// current side: the node found at its path is the directory it replaces.
#[allow(clippy::disallowed_methods)] // A test fixture in its own temporary directory.
#[tokio::test]
async fn a_file_staged_over_a_directory_has_no_current_node() {
    crate::helper::in_execution(async {
        let (repository, tempdir) =
            committed_repository("", &["thing.bin/a.txt".to_string()]).await;
        let root = tempdir.to_path_buf();
        std::fs::remove_dir_all(root.join("thing.bin")).expect("remove the directory");
        test_file_write(&root.join("thing.bin"), b"now a file");
        stage_paths(&repository, &root, &["thing.bin"], true, false).await;
        let (revision, _) = lore_revision::instance::load_current_anchor_boxed(&repository)
            .await
            .expect("the current anchor");
        let current = lore_revision::state::State::deserialize(repository.clone(), revision)
            .await
            .expect("the current state");
        let signature = lore_revision::instance::load_staged_revision(&repository)
            .await
            .expect("the staged anchor reads")
            .expect("a staged revision");
        let staged = lore_revision::state::State::deserialize_staged(
            repository.clone(),
            signature,
            revision,
        )
        .await
        .expect("the staged state");

        let listed = lore_revision::lock::staging::staged_files(&repository, &current, &staged)
            .await
            .expect("the staged files list");

        let file = listed
            .files
            .iter()
            .find(|file| file.path.as_str() == "thing.bin")
            .expect("the file is listed");
        assert!(file.staged.as_ref().is_some_and(|node| node.is_file()));
        assert!(file.current.is_none());
    })
    .await;
}

/// A file left to the extension list is refused, and nothing is staged, where the list can't be
/// read, as for a clone without the local metadata copy, while a file a decision settles stages.
#[tokio::test]
async fn staging_a_file_left_to_an_unreadable_list_is_refused_and_stages_nothing() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = committed_repository("", &[]).await;
        let (online, _remote) = connect_locks(
            &repository,
            &tempdir,
            locks.clone(),
            RefusingRevision::holding_none(),
        )
        .await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.bin"), b"a");

        let failed = lore_revision::file::stage::stage(
            online.clone(),
            online
                .try_write_token()
                .expect("The repository was opened for writing"),
            path_arguments(&root, &["a.bin"]),
            lore_revision::stage::StageOptions {
                scan: true,
                ..Default::default()
            },
        )
        .await
        .expect_err("whether a.bin is unmergeable can't be told");

        assert!(
            failed.to_string().contains("whether a.bin is unmergeable"),
            "{failed}"
        );
        assert!(held(&locks).is_empty());
        let staged = lore_revision::instance::load_staged_revision(&online)
            .await
            .expect("the staged anchor reads");
        assert!(staged.is_none_or(|revision| revision.is_zero()));
    })
    .await;
}

/// Where the lock service can't be used, `--offline` for one, an unstage with an unmergeable
/// candidate fails with a message that names it, and leaves the file staged and its lock held.
#[tokio::test]
async fn an_offline_unstage_with_candidates_fails_and_changes_nothing() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (online, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.bin"), b"a");
        stage_paths(&online, &root, &["a.bin"], true, false).await;

        // The repository config names a remote, which the command is told not to use.
        test_file_write(
            &root.join(DOT_LORE).join(CONFIG),
            b"remote_url = \"refusal://remote.invalid\"\n",
        );
        let offline = reopened(&online, &tempdir, Err(ProtocolError::from(NoRemote)));
        let failed = unstage(&offline, &root, &["a.bin"]).await;
        let failed = failed.expect_err("the release can't read the locks");
        assert!(
            failed.to_string().contains("releasing the lock of a.bin"),
            "{failed}"
        );
        assert_eq!(held(&locks), vec!["a.bin".to_string()]);
        let staged = lore_revision::instance::load_staged_revision(&online)
            .await
            .expect("the staged anchor reads");
        assert!(staged.is_some_and(|revision| !revision.is_zero()));
    })
    .await;
}

/// Where the lock service can't be used, an unstage of a mergeable and an unmergeable file names
/// the unmergeable one, not the first candidate.
#[tokio::test]
async fn an_offline_unstage_of_a_mixed_stage_names_the_unmergeable_file() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (online, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.txt"), b"a");
        test_file_write(&root.join("b.bin"), b"b");
        stage_paths(&online, &root, &["a.txt", "b.bin"], true, false).await;

        test_file_write(
            &root.join(DOT_LORE).join(CONFIG),
            b"remote_url = \"refusal://remote.invalid\"\n",
        );
        let offline = reopened(&online, &tempdir, Err(ProtocolError::from(NoRemote)));
        let failed = unstage(&offline, &root, &["a.txt", "b.bin"]).await;
        let failed = failed.expect_err("the release can't read the locks");
        let message = failed.to_string();
        assert!(message.contains("releasing the lock of b.bin"), "{message}");
        assert!(!message.contains("a.txt"), "{message}");
    })
    .await;
}

/// An unstage where the lock service can't be used makes no lock call where no candidate is
/// unmergeable.
#[tokio::test]
async fn an_offline_unstage_of_a_mergeable_file_makes_no_lock_call() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (online, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("x.txt"), b"x");
        stage_paths(&online, &root, &["x.txt"], true, false).await;
        let calls = locks.calls().len();

        test_file_write(
            &root.join(DOT_LORE).join(CONFIG),
            b"remote_url = \"refusal://remote.invalid\"\n",
        );
        let offline = reopened(&online, &tempdir, Err(ProtocolError::from(NoRemote)));
        unstage(&offline, &root, &["x.txt"])
            .await
            .expect("no candidate is unmergeable, so no lock status is read");

        assert_eq!(locks.calls().len(), calls);
    })
    .await;
}

/// A repository with no remote holds no locks, so unstaging a file in one works.
#[tokio::test]
async fn an_unstage_in_a_repository_with_no_remote_makes_no_lock_call() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (online, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.bin"), b"a");
        stage_paths(&online, &root, &["a.bin"], true, false).await;
        let calls = locks.calls().len();

        let local = reopened(&online, &tempdir, Err(ProtocolError::from(NoRemote)));
        unstage(&local, &root, &["a.bin"])
            .await
            .expect("no remote, no release");

        assert_eq!(locks.calls().len(), calls);
    })
    .await;
}

/// A repository with no remote and no stored extension list holds no locks, so unstaging a file
/// left to the list works, where the list can't be read.
#[tokio::test]
async fn an_unstage_in_a_repository_with_no_remote_and_no_list_is_not_refused() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = committed_repository("", &[]).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.bin"), b"a");
        stage_paths(&repository, &root, &["a.bin"], true, false).await;

        let local = reopened(&repository, &tempdir, Err(ProtocolError::from(NoRemote)));
        unstage(&local, &root, &["a.bin"])
            .await
            .expect("no remote, so no list is read and no lock is looked for");
    })
    .await;
}

/// A file node whose decision is `bits`, left to the extension list for none.
fn file_deciding(bits: Option<u16>) -> Node {
    let mut node = crate::helper::in_memory::file("x");
    if let Some(bits) = bits {
        node.mode = (node.mode & !NodeFileMode::UNMERGEABLE) | bits;
    }
    node
}

/// A file's decision on either side settles whether it needs its lock without reading the list,
/// which can't be read here, so a file left to the list on either side is refused.
#[tokio::test]
async fn a_decision_on_either_side_settles_a_file_without_reading_the_list() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = committed_repository("", &[]).await;
        let repository = reopened(
            &repository,
            &tempdir,
            Err(ProtocolError::from(lore_base::error::Disconnected)),
        );
        let mut needs = NeedsLock::new(&repository);
        let unmergeable = file_deciding(Some(NodeFileMode::UNMERGEABLE));
        let mergeable = file_deciding(Some(NodeFileMode::UnmergeableSet.bits()));
        let auto = file_deciding(None);
        let path = relative_path("a.dat");

        assert!(
            needs
                .any_side(&path, &[Some(&unmergeable), None])
                .await
                .expect("the current decision answers")
        );
        assert!(
            needs
                .any_side(&path, &[None, Some(&unmergeable)])
                .await
                .expect("the staged decision answers")
        );
        assert!(
            needs
                .any_side(&path, &[Some(&auto), Some(&unmergeable)])
                .await
                .expect("a decision on the other side answers")
        );
        assert!(
            !needs
                .any_side(&path, &[Some(&mergeable), Some(&mergeable)])
                .await
                .expect("two decisions answer")
        );
        let refused = needs
            .any_side(&path, &[Some(&auto), Some(&mergeable)])
            .await
            .expect_err("the list can't be read");
        assert!(
            refused.to_string().contains("whether a.dat is unmergeable"),
            "{refused}"
        );
    })
    .await;
}

/// A file left to the list needs its lock when the list holds its extension, not otherwise, and a
/// side with no node or a directory doesn't count. A decision change takes the lock where either
/// side is unmergeable and not between two mergeable states.
#[tokio::test]
async fn a_file_on_auto_needs_its_lock_by_the_list_and_a_decision_change_by_either_side() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = committed_locking_repository().await;
        let repository = reopened(
            &repository,
            &tempdir,
            Err(ProtocolError::from(lore_base::error::Disconnected)),
        );
        let mut needs = NeedsLock::new(&repository);
        let auto = file_deciding(None);
        let unmergeable = file_deciding(Some(NodeFileMode::UNMERGEABLE));
        let mergeable = file_deciding(Some(NodeFileMode::UnmergeableSet.bits()));
        let directory = crate::helper::in_memory::directory("d");

        assert!(
            needs
                .any_side(&relative_path("a.bin"), &[Some(&auto), Some(&auto)])
                .await
                .expect("the list is read")
        );
        assert!(
            !needs
                .any_side(&relative_path("a.txt"), &[Some(&auto), Some(&auto)])
                .await
                .expect("the list is read")
        );
        assert!(
            !needs
                .any_side(&relative_path("a.bin"), &[None, Some(&directory)])
                .await
                .expect("a missing side and a directory don't count")
        );
        assert!(
            needs
                .any_side(&relative_path("a.bin"), &[Some(&auto), Some(&mergeable)])
                .await
                .expect("unmergeable before the change"),
            "a decision that makes the file mergeable takes the lock"
        );
        assert!(
            needs
                .any_side(&relative_path("a.txt"), &[Some(&auto), Some(&unmergeable)])
                .await
                .expect("unmergeable after the change"),
            "a decision that makes the file unmergeable takes the lock"
        );
        assert!(
            !needs
                .any_side(&relative_path("a.txt"), &[Some(&auto), Some(&mergeable)])
                .await
                .expect("mergeable on both sides"),
            "a decision change between two mergeable states takes none"
        );
    })
    .await;
}

/// How long a walk of a state may run before the test calls it endless.
const WALK_BOUND: std::time::Duration = std::time::Duration::from_secs(20);

/// A state holding `vendor`, a directory, with the link `vendor/lib` to the root of the revision
/// `pin` of the repository `link_repository`.
async fn state_linking_below_a_directory(
    repository: &Arc<RepositoryContext>,
    link_repository: lore_revision::lore::RepositoryId,
    pin: lore_base::types::Hash,
) -> Arc<lore_revision::state::State> {
    use lore_revision::node::ROOT_NODE;

    use crate::helper::in_memory::add;
    use crate::helper::in_memory::directory;
    use crate::helper::in_memory::link_node;

    let state = lore_revision::state::State::new();
    let vendor = add(
        &state,
        repository.clone(),
        ROOT_NODE,
        directory("vendor"),
        "vendor",
    )
    .await;
    let lib = add(
        &state,
        repository.clone(),
        vendor,
        link_node("lib", link_repository, pin),
        "lib",
    )
    .await;
    state
        .link_add(
            repository.clone(),
            link_repository,
            lore_base::types::BranchId::default(),
            pin,
            lib,
            lore_revision::link::LinkFlags::NoFlags,
        )
        .await
        .expect("registering the link");
    state
}

/// A path at or below a link answers no file, and a walk that starts at a directory of the linked
/// repository whose node ID is the link's own in the searched tree ends.
#[tokio::test]
async fn a_walk_at_or_below_a_link_answers_none_and_ends() {
    use crate::helper::in_memory::Linked;

    crate::helper::in_execution(async {
        let (immutable, mutable, _execution) = crate::fs::filesystem_provider::test_store_create()
            .await
            .expect("making test stores");
        let repository = crate::helper::in_memory::repository(immutable, mutable);
        let linked_id = lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7());
        let pin = crate::helper::in_memory::linked_revision_storing(
            &repository,
            linked_id,
            &[
                ("keep.txt", Linked::File(b"keep")),
                ("x/inner.txt", Linked::File(b"inner")),
            ],
        )
        .await;
        let state = state_linking_below_a_directory(&repository, linked_id, pin).await;
        let at = async |path: &str| {
            state
                .locate_node(repository.clone(), path)
                .await
                .expect("the path is held")
                .identity()
                .node
        };
        assert_eq!(
            at("vendor/lib/x").await,
            at("vendor/lib").await,
            "the directory of the linked tree is numbered as the link of the searched tree"
        );

        for path in [
            "vendor/lib/x",
            "vendor/lib",
            "vendor/lib/keep.txt",
            "vendor/lib/x/inner.txt",
            "vendor",
        ] {
            let files = tokio::time::timeout(
                WALK_BOUND,
                lore_revision::lock::staging::files_at_or_below(
                    &repository,
                    &state,
                    &relative_path(path),
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("the walk of {path} doesn't end"))
            .expect("the walk reads");
            assert!(
                files.is_empty(),
                "{path} answers {:?}",
                files
                    .iter()
                    .map(|(file, _)| file.as_str().to_string())
                    .collect::<Vec<_>>()
            );
        }
    })
    .await;
}

/// The files of an outer directory and of a file it holds beside a link are still answered.
#[tokio::test]
async fn a_walk_beside_a_link_answers_the_files_of_the_state() {
    use crate::helper::in_memory::Linked;
    use crate::helper::in_memory::add;
    use crate::helper::in_memory::file;

    crate::helper::in_execution(async {
        let (immutable, mutable, _execution) = crate::fs::filesystem_provider::test_store_create()
            .await
            .expect("making test stores");
        let repository = crate::helper::in_memory::repository(immutable, mutable);
        let linked_id = lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7());
        let pin = crate::helper::in_memory::linked_revision_storing(
            &repository,
            linked_id,
            &[("keep.txt", Linked::File(b"keep"))],
        )
        .await;
        let state = state_linking_below_a_directory(&repository, linked_id, pin).await;
        let vendor = state
            .locate_node(repository.clone(), "vendor")
            .await
            .expect("vendor is held")
            .identity()
            .node;
        add(
            &state,
            repository.clone(),
            vendor,
            file("own.txt"),
            "own.txt",
        )
        .await;

        let files = lore_revision::lock::staging::files_at_or_below(
            &repository,
            &state,
            &relative_path("vendor"),
        )
        .await
        .expect("the walk reads");

        assert_eq!(
            files
                .iter()
                .map(|(file, _)| file.as_str().to_string())
                .collect::<Vec<_>>(),
            ["vendor/own.txt"]
        );
    })
    .await;
}

/// Two revisions of the repository, the link `vendor/lib` pinned at `before` in the first and at
/// `after` in the second.
async fn revisions_repinning_a_link(
    repository: &Arc<RepositoryContext>,
    link_repository: lore_revision::lore::RepositoryId,
    (before, after): (lore_base::types::Hash, lore_base::types::Hash),
) -> (lore_base::types::Hash, lore_base::types::Hash) {
    let branch = crate::helper::in_memory::branch_id();
    let first = state_linking_below_a_directory(repository, link_repository, before).await;
    let first = crate::helper::in_memory::commit(
        repository,
        &first,
        lore_base::types::Hash::default(),
        branch,
    )
    .await;
    let second = state_linking_below_a_directory(repository, link_repository, after).await;
    let second = crate::helper::in_memory::commit(repository, &second, first, branch).await;
    (first, second)
}

/// A link pin bump that replaces a linked file with a directory, the push that reached 50 GB,
/// lists no path below the link, and neither does one that modifies a linked file.
#[tokio::test]
async fn the_changed_files_of_a_link_pin_bump_hold_no_path_below_the_link() {
    use crate::helper::in_memory::Linked;

    crate::helper::in_execution(async {
        let (immutable, mutable, _execution) = crate::fs::filesystem_provider::test_store_create()
            .await
            .expect("making test stores");
        let repository = crate::helper::in_memory::repository(immutable, mutable);
        let linked_id = lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7());
        let linked = async |entries: &[(&str, Linked<'_>)]| {
            crate::helper::in_memory::linked_revision_storing(&repository, linked_id, entries).await
        };
        let file_x = linked(&[("keep.txt", Linked::File(b"k")), ("x", Linked::File(b"x"))]).await;
        let directory_x = linked(&[
            ("keep.txt", Linked::File(b"k")),
            ("x/inner.txt", Linked::File(b"i")),
        ])
        .await;
        let edited = linked(&[
            ("keep.txt", Linked::File(b"edited")),
            ("x", Linked::File(b"x")),
        ])
        .await;

        for (name, pins) in [
            ("a file replaced by a directory", (file_x, directory_x)),
            ("a file modified", (file_x, edited)),
        ] {
            let (from, to) = revisions_repinning_a_link(&repository, linked_id, pins).await;
            let paths = tokio::time::timeout(
                WALK_BOUND,
                lore_revision::lock::staging::changed_files(&repository, from, to),
            )
            .await
            .unwrap_or_else(|_| panic!("listing {name} doesn't end"))
            .expect("the revisions are listed");
            assert!(
                paths.is_empty(),
                "{name} lists {:?}",
                paths.iter().map(|path| path.as_str()).collect::<Vec<_>>()
            );
        }
    })
    .await;
}

/// The pin of a revision of the repository `linked_id` holding a file at each of `names`, staged
/// with `staged`, as a linked tree holds the files staged inside a link.
async fn linked_revision_staging(
    repository: &Arc<RepositoryContext>,
    linked_id: lore_revision::lore::RepositoryId,
    names: &[&str],
    staged: lore_revision::node::NodeFlags,
) -> lore_base::types::Hash {
    let linked = repository.to_link_context(linked_id).await;
    let state = lore_revision::state::State::new();
    for name in names {
        crate::helper::in_memory::add_staged(
            &state,
            linked.clone(),
            lore_revision::node::ROOT_NODE,
            crate::helper::in_memory::file(name),
            name,
            staged,
        )
        .await;
    }
    state
        .serialize(linked, &crate::helper::in_memory::token())
        .await
        .expect("storing the linked state")
}

/// Mounts at `mount` in `repository`'s staged tree a link to the repository `linked_id` at
/// `revision`, which the store need not hold. The tree is stored as staged on the revision the
/// instance is on.
async fn mount_link_at(
    repository: &Arc<RepositoryContext>,
    mount: &str,
    linked_id: lore_revision::lore::RepositoryId,
    revision: lore_base::types::Hash,
    staged: bool,
) {
    let token = repository
        .try_write_token()
        .expect("The repository was opened for writing");
    let tree = crate::helper::next_tree(repository).await;
    let (directory, name) = mount.rsplit_once('/').unwrap_or(("", mount));
    let directory = tree
        .find_node_link(repository.clone(), directory)
        .await
        .expect("Finding the link's directory failed")
        .node;
    let node = Node {
        flags: lore_revision::node::NodeFlags::Link.bits(),
        name_hash: lore_storage::hash::hash_string(name),
        child: lore_revision::node::ROOT_NODE,
        address: lore_base::types::Address {
            hash: revision,
            context: linked_id.into(),
        },
        ..Default::default()
    };
    let link = if staged {
        tree.node_add_staged(repository.clone(), directory, node, name)
            .await
    } else {
        tree.node_add(repository.clone(), directory, node, name)
            .await
    }
    .expect("Adding the link failed");
    tree.link_add(
        repository.clone(),
        linked_id,
        lore_revision::lore::BranchId::default(),
        revision,
        link,
        lore_revision::link::LinkFlags::NoFlags,
    )
    .await
    .expect("Registering the link failed");
    let (current, _branch) = lore_revision::instance::load_current_anchor_boxed(repository)
        .await
        .expect("Failed to load current anchor");
    tree.reparent_onto(current);
    let signature = tree
        .serialize(repository.clone(), token)
        .await
        .expect("Serializing the staged tree failed");
    lore_revision::instance::store_staged_anchor(repository, signature)
        .await
        .expect("Storing the staged anchor failed");
}

/// A locking instance whose staged tree mounts `vendor`, a link to a revision that stages a
/// lockable file at each of `names` with `staged`, and the lock service.
async fn instance_staging_inside_a_link(
    names: &[&str],
    staged: lore_revision::node::NodeFlags,
) -> (
    Arc<RepositoryContext>,
    TempDir,
    Arc<FakeLocks>,
    CachedConnection,
) {
    let locks = Arc::new(FakeLocks::default());
    let (repository, tempdir, remote) = locking_instance(locks.clone()).await;
    let linked_id = lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7());
    let pin = linked_revision_staging(&repository, linked_id, names, staged).await;
    mount_link_at(&repository, "vendor", linked_id, pin, true).await;
    (repository, tempdir, locks, remote)
}

/// Staging an outer file beside a staged link takes the lock of the outer file alone, whatever the
/// link holds as unmergeable.
#[tokio::test]
async fn staging_beside_a_link_takes_no_lock_for_the_files_inside_it() {
    crate::helper::in_execution(async {
        let (repository, tempdir, locks, _remote) = instance_staging_inside_a_link(
            &["a.bin", "b.bin"],
            lore_revision::node::NodeFlags::StagedAdd,
        )
        .await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("own.bin"), b"own");

        stage_paths(&repository, &root, &["own.bin"], true, false).await;

        assert_eq!(held(&locks), vec!["own.bin".to_string()]);
    })
    .await;
}

/// A change inside a link adds no file to the staged files, whether it is an add, a merge or a
/// conflict, however many files it holds, and takes no lock call.
#[tokio::test]
async fn a_change_staged_inside_a_link_adds_no_file_and_makes_no_lock_call() {
    use lore_revision::node::NodeFlags;

    for staged in [
        NodeFlags::StagedAdd,
        NodeFlags::StagedAdd | NodeFlags::StagedMerge,
    ] {
        crate::helper::in_execution(async move {
            let (repository, _tempdir, locks, _remote) =
                instance_staging_inside_a_link(&["a.bin", "b.bin"], staged).await;
            let (revision, _) = lore_revision::instance::load_current_anchor_boxed(&repository)
                .await
                .expect("the current anchor");
            let current = lore_revision::state::State::deserialize(repository.clone(), revision)
                .await
                .expect("the current state");
            let signature = lore_revision::instance::load_staged_revision(&repository)
                .await
                .expect("the staged anchor reads")
                .expect("a staged revision");
            let state = lore_revision::state::State::deserialize_staged(
                repository.clone(),
                signature,
                revision,
            )
            .await
            .expect("the staged state");

            let listed = lore_revision::lock::staging::staged_files(&repository, &current, &state)
                .await
                .expect("the staged files list");
            assert!(listed.files.is_empty(), "{staged:?}");

            let touched = lore_revision::lock::staging::TouchedNodes::new(repository.id);
            touched.linked();
            let taken =
                lore_revision::lock::staging::take_stage_locks(&repository, signature, &touched)
                    .await
                    .expect("the stage takes its locks");
            assert!(taken.is_none(), "{staged:?}");
            assert!(held(&locks).is_empty(), "{staged:?}");
        })
        .await;
    }
}

/// A destination a sync forwards that lies inside a link takes no lock, and one of the outer
/// repository still does.
#[tokio::test]
async fn a_forwarded_destination_inside_a_link_takes_no_lock() {
    crate::helper::in_execution(async {
        let (repository, tempdir, locks, _remote) = instance_staging_inside_a_link(
            &["a.bin", "b.bin"],
            lore_revision::node::NodeFlags::StagedAdd,
        )
        .await;
        // The outer destination exists in the target, as a forwarded one does, and holds no lock.
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("c.bin"), b"c");
        stage_paths(&repository, &root, &["c.bin"], true, false).await;
        locks.clear();
        let (revision, branch) = lore_revision::instance::load_current_anchor_boxed(&repository)
            .await
            .expect("the current anchor");
        let signature = lore_revision::instance::load_staged_revision(&repository)
            .await
            .expect("the staged anchor reads")
            .expect("a staged revision");
        let staged = lore_revision::state::State::deserialize_staged(
            repository.clone(),
            signature,
            revision,
        )
        .await
        .expect("the staged state");

        let taken = lore_revision::lock::staging::acquire_incoming(
            &repository,
            branch,
            (&staged, &staged),
            &[relative_path("vendor/b.bin"), relative_path("c.bin")],
        )
        .await
        .expect("the incoming locks are taken");

        assert_eq!(
            taken.expect("a lock was taken").taken().len(),
            1,
            "the outer destination is locked"
        );
        assert_eq!(held(&locks), vec!["c.bin".to_string()]);
    })
    .await;
}

/// The files marked dirty inside a link are pending files of no outer path, and listing them ends.
#[tokio::test]
async fn the_pending_files_of_a_dirty_link_hold_no_path_below_the_mount() {
    crate::helper::in_execution(async {
        let (repository, state, _link) = crate::link::state_linking_a_tree(true).await;
        let current = lore_revision::state::State::new();

        let paths = tokio::time::timeout(
            WALK_BOUND,
            lore_revision::lock::staging::pending_files(&repository, &current, &state),
        )
        .await
        .expect("the listing ends")
        .expect("the pending files list");

        assert!(
            paths.is_empty(),
            "{:?}",
            paths.iter().map(|path| path.as_str()).collect::<Vec<_>>()
        );
    })
    .await;
}

/// Runs `body` against a committed repository holding `files`, which has no remote.
async fn committed(files: &[&str]) -> (Arc<RepositoryContext>, TempDir) {
    let files = files
        .iter()
        .map(|name| name.to_string())
        .collect::<Vec<_>>();
    committed_repository("", &files).await
}

/// The current revision and the staged state of `repository`, the current one where nothing is
/// staged.
async fn states(repository: &Arc<RepositoryContext>) -> (Arc<State>, Arc<State>) {
    let (current, staged, _) = State::deserialize_current_and_staged(repository.clone())
        .await
        .expect("the states");
    let staged = staged.unwrap_or_else(|| current.clone());
    (current, staged)
}

fn spelled(paths: &[RelativePath]) -> Vec<String> {
    paths.iter().map(|path| path.as_str().to_string()).collect()
}

/// Checks that `pending_files_under` lists, for each of `roots` alone, for each with `single_node`
/// and for the empty root, what `under_roots` keeps of `pending_files`, and answers the whole
/// listing, for the test to check it holds what it was set up to.
async fn assert_scoped_equals_whole(
    repository: &Arc<RepositoryContext>,
    roots: &[&str],
) -> Vec<String> {
    let (current, staged) = states(repository).await;
    assert_states_scoped_equals_whole(repository, (&current, &staged), roots).await
}

/// [`assert_scoped_equals_whole`] for `current` and `staged` held in memory.
async fn assert_states_scoped_equals_whole(
    repository: &Arc<RepositoryContext>,
    (current, staged): (&Arc<State>, &Arc<State>),
    roots: &[&str],
) -> Vec<String> {
    let whole = pending_files(repository, current, staged)
        .await
        .expect("the whole listing");
    for root in roots.iter().copied().chain(std::iter::once("")) {
        let root = if root.is_empty() {
            RelativePath::new()
        } else {
            relative_path(root)
        };
        for single_node in [false, true] {
            let expected = spelled(&under_roots(
                whole.clone(),
                std::slice::from_ref(&root),
                single_node,
            ));
            let listed = pending_files_under(
                repository,
                current,
                staged,
                std::slice::from_ref(&root),
                single_node,
            )
            .await
            .expect("the scoped listing");
            assert_eq!(
                spelled(&listed),
                expected,
                "root {root:?} single_node {single_node}"
            );
        }
    }
    spelled(&whole)
}

/// A root at a link, and one below it, list nothing where both states hold the link, as the whole
/// listing does.
#[tokio::test]
async fn the_scoped_listing_at_or_below_a_link_held_in_both_states_equals_the_whole_one() {
    crate::helper::in_execution(async {
        for dirty in [false, true] {
            let (repository, state, _link) = crate::link::state_linking_a_tree(dirty).await;
            let whole = assert_states_scoped_equals_whole(
                &repository,
                (&State::new(), &state),
                &["lib", "lib/d", "lib/d/f.txt"],
            )
            .await;
            assert!(whole.is_empty(), "{whole:?}");
            let whole = assert_states_scoped_equals_whole(
                &repository,
                (&state, &state),
                &["lib", "lib/d", "lib/d/f.txt"],
            )
            .await;
            assert!(whole.is_empty(), "{whole:?}");
        }
    })
    .await;
}

/// A link that a staged file replaced is a link in the current state only, and the file staged
/// over it is listed for the root at it, as the whole listing lists it.
#[tokio::test]
async fn the_scoped_listing_of_a_link_replaced_by_a_file_equals_the_whole_one() {
    use lore_revision::node::ROOT_NODE;

    use crate::helper::in_memory::add;
    use crate::helper::in_memory::file;

    crate::helper::in_execution(async {
        let (repository, current, _link) = crate::link::state_linking_a_tree(false).await;
        let staged = State::new();
        add(&staged, repository.clone(), ROOT_NODE, file("lib"), "lib").await;
        // The file is staged over the link, and the link is staged over the file.
        let whole =
            assert_states_scoped_equals_whole(&repository, (&current, &staged), &["lib", "lib/d"])
                .await;
        assert_eq!(whole, ["lib"]);
        assert_states_scoped_equals_whole(&repository, (&staged, &current), &["lib", "lib/d"])
            .await;
    })
    .await;
}

/// A link that a staged directory replaced, and a directory a staged link replaced, list what the
/// whole listing lists.
#[tokio::test]
async fn the_scoped_listing_of_a_link_replacing_a_directory_equals_the_whole_one() {
    use lore_revision::node::ROOT_NODE;

    use crate::helper::in_memory::add;
    use crate::helper::in_memory::directory;
    use crate::helper::in_memory::file;

    crate::helper::in_execution(async {
        let (repository, linked, _link) = crate::link::state_linking_a_tree(false).await;
        let directory_state = State::new();
        let lib = add(
            &directory_state,
            repository.clone(),
            ROOT_NODE,
            directory("lib"),
            "lib",
        )
        .await;
        add(
            &directory_state,
            repository.clone(),
            lib,
            file("f.txt"),
            "f.txt",
        )
        .await;

        for (current, staged) in [(&directory_state, &linked), (&linked, &directory_state)] {
            assert_states_scoped_equals_whole(
                &repository,
                (current, staged),
                &["lib", "lib/f.txt", "lib/d", "lib/d/f.txt"],
            )
            .await;
        }
    })
    .await;
}

async fn dirty_paths(repository: &Arc<RepositoryContext>, root: &std::path::Path, names: &[&str]) {
    lore_revision::file::dirty::dirty(repository.clone(), path_arguments(root, names))
        .await
        .expect("the dirty marks");
}

async fn move_in(
    repository: &Arc<RepositoryContext>,
    root: &std::path::Path,
    (from, to): (&str, &str),
    dirty: bool,
) {
    std::fs::rename(root.join(from), root.join(to)).expect("moving in the working tree");
    let (from, to) = (
        root.join(from).to_string_lossy().into_owned(),
        root.join(to).to_string_lossy().into_owned(),
    );
    if dirty {
        lore_revision::file::dirty::dirty_move(repository.clone(), from, to)
            .await
            .expect("the dirty move");
    } else {
        lore_revision::file::stage::stage_move(
            repository.clone(),
            repository.try_write_token().expect("write access"),
            from,
            to,
            lore_revision::stage::StageOptions::default(),
        )
        .await
        .expect("the staged move");
    }
}

/// Modified, added, deleted and dirty files and a dirty deleted directory are listed under a file
/// root, a directory root and the empty root as the whole listing keeps them.
#[tokio::test]
async fn the_scoped_listing_of_staged_and_dirty_files_equals_the_whole_one() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = committed(&[
            "a/x.bin",
            "a/y.txt",
            "b/z.bin",
            "c/sub/v.txt",
            "e/f.bin",
            "e/g.txt",
        ])
        .await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a/x.bin"), b"x2");
        test_file_write(&root.join("b/new.bin"), b"new");
        std::fs::remove_file(root.join("b/z.bin")).expect("delete");
        stage_paths(&repository, &root, &["a/x.bin", "b"], true, false).await;
        test_file_write(&root.join("c/sub/v.txt"), b"v2");
        std::fs::remove_dir_all(root.join("e")).expect("delete");
        dirty_paths(&repository, &root, &["c/sub/v.txt", "e"]).await;

        let whole = assert_scoped_equals_whole(
            &repository,
            &[
                "a",
                "a/x.bin",
                "a/y.txt",
                "b",
                "b/new.bin",
                "b/z.bin",
                "c",
                "c/sub",
                "c/sub/v.txt",
                "e",
                "e/f.bin",
                "e/g.txt",
                "nowhere/at/all",
            ],
        )
        .await;

        assert_eq!(
            whole,
            [
                "a/x.bin",
                "b/new.bin",
                "b/z.bin",
                "c/sub/v.txt",
                "e/f.bin",
                "e/g.txt"
            ]
        );
    })
    .await;
}

/// A directory moved, with a file deleted below it, is listed for each root at or below either end
/// and for a root that only leaves its path because an ancestor moved, a root below the moved
/// directory, and the files a move takes out of or into a root.
#[tokio::test]
async fn the_scoped_listing_across_a_directory_move_equals_the_whole_one() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = committed(&[
            "a/x.bin",
            "a/d.bin",
            "a/sub/s.bin",
            "m/p.bin",
            "m/q.txt",
            "n/r.bin",
        ])
        .await;
        let root = tempdir.to_path_buf();
        move_in(&repository, &root, ("a", "b"), false).await;
        std::fs::remove_file(root.join("b/d.bin")).expect("delete");
        stage_paths(&repository, &root, &["b/d.bin"], true, false).await;
        move_in(&repository, &root, ("m/p.bin", "n/p.bin"), false).await;

        let whole = assert_scoped_equals_whole(
            &repository,
            &[
                "a",
                "a/x.bin",
                "a/d.bin",
                "a/sub",
                "b",
                "b/x.bin",
                "b/d.bin",
                "b/sub",
                "b/sub/s.bin",
                "m",
                "m/p.bin",
                "n",
                "n/p.bin",
                "n/r.bin",
            ],
        )
        .await;

        assert!(whole.contains(&"b/d.bin".to_string()), "{whole:?}");
        assert!(whole.contains(&"a/x.bin".to_string()), "{whole:?}");
        assert!(whole.contains(&"m/p.bin".to_string()), "{whole:?}");
        assert!(whole.contains(&"n/p.bin".to_string()), "{whole:?}");
    })
    .await;
}

/// A directory moved away and back, then one child unstaged, is listed under a root at it, at the
/// unstaged child and at its sibling as the whole listing lists it: the moved-back directory is
/// no move, though its staged move marks stay.
#[tokio::test]
async fn the_scoped_listing_of_a_directory_moved_back_then_unstaged_equals_the_whole_one() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = committed(&["dir/x.bin", "dir/y.bin"]).await;
        let root = tempdir.to_path_buf();
        move_in(&repository, &root, ("dir", "tmp"), false).await;
        move_in(&repository, &root, ("tmp", "dir"), false).await;
        unstage(&repository, &root, &["dir/x.bin"])
            .await
            .expect("the unstage");

        assert_scoped_equals_whole(&repository, &["dir", "dir/x.bin", "dir/y.bin"]).await;
    })
    .await;
}

/// A root below a directory marked dirty as deleted, below one marked dirty as moved, and a dirty
/// move of a file, are listed as the whole listing lists them.
#[tokio::test]
async fn the_scoped_listing_below_a_dirty_deleted_or_moved_directory_equals_the_whole_one() {
    crate::helper::in_execution(async {
        let (repository, tempdir) =
            committed(&["d/x.bin", "d/s/y.bin", "mv/z.bin", "f/one.bin", "f/two.bin"]).await;
        let root = tempdir.to_path_buf();
        std::fs::remove_dir_all(root.join("d")).expect("delete");
        dirty_paths(&repository, &root, &["d"]).await;
        move_in(&repository, &root, ("mv", "mv2"), true).await;
        move_in(&repository, &root, ("f/one.bin", "f/uno.bin"), true).await;

        assert_scoped_equals_whole(
            &repository,
            &[
                "d",
                "d/x.bin",
                "d/s",
                "d/s/y.bin",
                "mv",
                "mv/z.bin",
                "mv2",
                "mv2/z.bin",
                "f",
                "f/one.bin",
                "f/uno.bin",
                "f/two.bin",
            ],
        )
        .await;
    })
    .await;
}

/// A dirty file below a directory staged as modified, whose ancestor is only staged, is listed as
/// the whole listing lists it, and an unmodified file next to a dirty one is not.
#[tokio::test]
async fn the_scoped_listing_with_a_staged_only_ancestor_equals_the_whole_one() {
    crate::helper::in_execution(async {
        let (repository, tempdir) =
            committed(&["dir/f1.bin", "dir/f2.bin", "dir/sub/g.txt", "other/h.bin"]).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("dir/f1.bin"), b"one");
        stage_paths(&repository, &root, &["dir/f1.bin"], true, false).await;
        test_file_write(&root.join("dir/sub/g.txt"), b"g2");
        dirty_paths(&repository, &root, &["dir/sub/g.txt"]).await;

        let whole = assert_scoped_equals_whole(
            &repository,
            &[
                "dir",
                "dir/f1.bin",
                "dir/f2.bin",
                "dir/sub",
                "dir/sub/g.txt",
                "other",
                "other/h.bin",
            ],
        )
        .await;

        assert_eq!(whole, ["dir/f1.bin", "dir/sub/g.txt"]);
    })
    .await;
}

/// A dirty ancestor or root that the ignore rules exclude is left out of the scoped listing as of
/// the whole one, which reads the same rules.
#[tokio::test]
async fn the_scoped_listing_leaves_out_what_the_ignore_rules_exclude_as_the_whole_one_does() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = committed(&["keep/a.bin", "skip/b.bin", "skip/in/c.bin"]).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("keep/a.bin"), b"a2");
        test_file_write(&root.join("skip/b.bin"), b"b2");
        test_file_write(&root.join("skip/in/c.bin"), b"c2");
        dirty_paths(
            &repository,
            &root,
            &["keep/a.bin", "skip/b.bin", "skip/in/c.bin"],
        )
        .await;
        test_file_write(
            &root.join(lore_revision::repository::DOT_LOREIGNORE),
            b"skip/\n",
        );
        let ruled =
            Arc::new(repository.to_filter_context(
                lore_revision::repository::load_filter(&root).expect("the filter"),
            ));

        assert_scoped_equals_whole(
            &ruled,
            &[
                "keep",
                "keep/a.bin",
                "skip",
                "skip/b.bin",
                "skip/in",
                "skip/in/c.bin",
            ],
        )
        .await;
    })
    .await;
}

/// A root at, and a root below, a directory staged as deleted whose children stay unmarked, as a
/// delete staged under an ignore rule that hides them leaves them.
#[tokio::test]
async fn the_scoped_listing_of_a_staged_deleted_directory_with_unmarked_children_equals_the_whole_one()
 {
    crate::helper::in_execution(async {
        let (repository, tempdir) = committed(&["gone/a.bin", "gone/in/b.bin", "stay/c.bin"]).await;
        let root = tempdir.to_path_buf();
        test_file_write(
            &root.join(lore_revision::repository::DOT_LOREIGNORE),
            b"gone/in/\n",
        );
        let ruled =
            Arc::new(repository.to_filter_context(
                lore_revision::repository::load_filter(&root).expect("the filter"),
            ));
        std::fs::remove_dir_all(root.join("gone")).expect("delete");
        stage_paths(&ruled, &root, &["gone"], true, false).await;

        assert_scoped_equals_whole(
            &ruled,
            &["gone", "gone/a.bin", "gone/in", "gone/in/b.bin", "stay"],
        )
        .await;
    })
    .await;
}

/// A root spelled in another case than the stored path, for a file and for a directory, and a
/// case-only rename of the root or of an ancestor of it, are listed as the whole listing lists
/// them, in the spelling the states hold.
#[tokio::test]
async fn the_scoped_listing_of_a_root_in_another_case_equals_the_whole_one() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = committed(&["art/x.bin", "art/y", "Dir/inner/z.bin"]).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("art/x.bin"), b"x2");
        stage_paths(&repository, &root, &["art/x.bin"], true, false).await;
        std::fs::rename(root.join("Dir"), root.join("dir")).expect("rename");
        lore_revision::file::stage::stage_move(
            repository.clone(),
            repository.try_write_token().expect("write access"),
            root.join("Dir").to_string_lossy().into_owned(),
            root.join("dir").to_string_lossy().into_owned(),
            lore_revision::stage::StageOptions {
                case_change: lore_revision::stage::StageCaseChange::Rename,
                ..Default::default()
            },
        )
        .await
        .expect("the case rename");

        assert_scoped_equals_whole(
            &repository,
            &[
                "Art",
                "Art/x.bin",
                "ART/X.BIN",
                "art",
                "art/y",
                "Dir",
                "dir",
                "DIR/inner",
                "Dir/Inner/z.bin",
                "dir/inner/z.bin",
            ],
        )
        .await;
    })
    .await;
}

/// A lock held on `Art/y` under a staged case-only rename `Art` to `art` and a staged delete of
/// `y`, reset with the root `art`, is released: the source of the case rename is listed.
#[tokio::test]
async fn a_reset_with_a_root_in_the_new_case_lists_the_files_of_the_old_case() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = committed(&["Art/y", "Art/z"]).await;
        let root = tempdir.to_path_buf();
        std::fs::rename(root.join("Art"), root.join("art")).expect("rename");
        lore_revision::file::stage::stage_move(
            repository.clone(),
            repository.try_write_token().expect("write access"),
            root.join("Art").to_string_lossy().into_owned(),
            root.join("art").to_string_lossy().into_owned(),
            lore_revision::stage::StageOptions {
                case_change: lore_revision::stage::StageCaseChange::Rename,
                ..Default::default()
            },
        )
        .await
        .expect("the case rename");
        std::fs::remove_file(root.join("art/y")).expect("delete");
        stage_paths(&repository, &root, &["art/y"], true, false).await;

        let whole =
            assert_scoped_equals_whole(&repository, &["art", "Art", "art/y", "Art/y"]).await;

        assert!(whole.contains(&"Art/y".to_string()), "{whole:?}");
    })
    .await;
}

/// A dirty-only move is not listed at its source, and a merge-flagged staged move is listed at its
/// destination only, whichever root is asked for.
#[tokio::test]
async fn the_scoped_listing_of_a_dirty_move_and_a_merge_flagged_move_equals_the_whole_one() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = committed(&["a/x.bin", "a/y.bin", "m/p.bin", "q/r.bin"]).await;
        let root = tempdir.to_path_buf();
        move_in(&repository, &root, ("a/x.bin", "a/moved.bin"), true).await;
        move_in(&repository, &root, ("m/p.bin", "q/p.bin"), false).await;
        let (_, staged) = states(&repository).await;
        let token = repository.try_write_token().expect("write access");
        let moved = staged
            .find_node_link(repository.clone(), "q/p.bin")
            .await
            .expect("the destination")
            .node;
        staged
            .node_mark(
                &repository,
                moved,
                lore_revision::state::Mark::staged(
                    lore_revision::node::NodeFlags::StagedMerge,
                    true,
                ),
            )
            .await
            .expect("the merge flag");
        let signature = staged
            .serialize(repository.clone(), token)
            .await
            .expect("the staged state");
        lore_revision::instance::store_staged_anchor(&repository, signature)
            .await
            .expect("the staged anchor");

        assert_scoped_equals_whole(
            &repository,
            &[
                "a",
                "a/x.bin",
                "a/moved.bin",
                "m",
                "m/p.bin",
                "q",
                "q/p.bin",
            ],
        )
        .await;
    })
    .await;
}
