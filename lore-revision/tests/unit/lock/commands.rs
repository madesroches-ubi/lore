// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The locks the commands take and release, run through the commands against an in-memory lock
//! service, over a repository whose commits count as pushed where a test says so.
// Test fixtures in their own temporary directories.
#![allow(clippy::disallowed_methods)]

use std::path::Path;
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::commit::CommitOptions;
use lore_revision::commit::CommitUnchanged;
use lore_revision::file::unmergeable::LoreUnmergeableDecision;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreString;
use lore_revision::lock::staging::UNKNOWN_OWNER;
use lore_revision::lock::staging::sweep_after_push;
use lore_revision::lock::staging::sweep_after_push_inner;
use lore_revision::lock::staging::sweeps_branch;
use lore_revision::repository::CONFIG;
use lore_revision::repository::DOT_LORE;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::sync::SyncOptions;
use lore_revision::stage::StageError;
use lore_transport::ProtocolError;

use super::held::CALLER;
use super::held::FakeLocks;
use super::held::locking_repository;
use super::held::resource;
use super::staging::committed_locking_repository;
use super::staging::connect_locks;
use super::staging::held;
use super::staging::locking_instance;
use super::staging::unstage;
use crate::helper::TempDir;
use crate::helper::path_arguments;
use crate::helper::relative_path;
use crate::helper::stage_paths;
use crate::helper::test_execution_with;
use crate::helper::test_file_write;
use crate::refusal::RefusingRevision;
use crate::refusal::reopened;

/// The revision the instance is on and its branch.
async fn anchor(repository: &Arc<RepositoryContext>) -> (Hash, BranchId) {
    lore_revision::instance::load_current_anchor_boxed(repository)
        .await
        .expect("the current anchor")
}

async fn commit_with(
    repository: &Arc<RepositoryContext>,
    unchanged: CommitUnchanged,
) -> Result<(), lore_revision::commit::CommitError> {
    let mut options = CommitOptions::new("Commit".to_string());
    options.unchanged = unchanged;
    lore_revision::commit::commit_boxed(
        repository.clone(),
        repository
            .try_write_token()
            .expect("The repository was opened for writing"),
        options,
    )
    .await
    .map(|_| ())
}

async fn commit(repository: &Arc<RepositoryContext>) {
    commit_with(repository, CommitUnchanged::Release)
        .await
        .expect("Commit failed");
}

/// Marks everything committed so far as pushed, which is what lets a release free a lock.
async fn mark_pushed(repository: &Arc<RepositoryContext>) {
    let (revision, branch_id) = anchor(repository).await;
    branch::store_last_sync(repository.clone(), branch_id, revision).await;
}

async fn try_stage(
    repository: &Arc<RepositoryContext>,
    root: &Path,
    names: &[&str],
) -> Result<lore_base::types::Hash, StageError> {
    lore_revision::file::stage::stage(
        repository.clone(),
        repository
            .try_write_token()
            .expect("The repository was opened for writing"),
        path_arguments(root, names),
        lore_revision::stage::StageOptions {
            scan: true,
            ..Default::default()
        },
    )
    .await
}

async fn staged_anchor(repository: &Arc<RepositoryContext>) -> Option<Hash> {
    lore_revision::instance::load_staged_revision(repository)
        .await
        .expect("the staged anchor reads")
        .filter(|revision| !revision.is_zero())
}

fn names(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|path| path.to_string()).collect()
}

/// With a remote configured but unusable, as under `--offline`, staging an unmergeable file fails
/// with a message that names it and what to do, and stages nothing, while a file that isn't
/// unmergeable stages.
#[tokio::test]
async fn an_offline_stage_of_an_unmergeable_file_fails_and_stages_nothing() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (online, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(
            &root.join(DOT_LORE).join(CONFIG),
            b"remote_url = \"refusal://remote.invalid\"\n",
        );
        let offline = reopened(
            &online,
            &tempdir,
            Err(ProtocolError::from(lore_base::error::NoRemote)),
        );
        test_file_write(&root.join("a.bin"), b"a");
        test_file_write(&root.join("b.txt"), b"b");

        let failed = try_stage(&offline, &root, &["a.bin"]).await;

        let failed = failed.expect_err("the lock of a.bin can't be taken");
        assert!(
            failed.to_string().contains(
                "a.bin is unmergeable, and taking its lock needs the server: run the command \
                 without --offline"
            ),
            "{failed}"
        );
        assert_eq!(staged_anchor(&offline).await, None);
        assert!(held(&locks).is_empty());
        try_stage(&offline, &root, &["b.txt"])
            .await
            .expect("a file that isn't unmergeable stages offline");
    })
    .await;
}

/// The sweep after a push frees the locks of the files the push published and keeps those the
/// instance still holds staged.
#[tokio::test]
async fn a_push_releases_the_published_files_and_keeps_the_staged_ones() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.bin"), b"a");
        test_file_write(&root.join("b.bin"), b"b");
        stage_paths(&repository, &root, &["a.bin", "b.bin"], true, false).await;
        commit(&repository).await;
        let (_, branch_id) = anchor(&repository).await;
        test_file_write(&root.join("a.bin"), b"a2");
        stage_paths(&repository, &root, &["a.bin"], true, false).await;
        assert_eq!(held(&locks), names(&["a.bin", "b.bin"]));
        mark_pushed(&repository).await;

        sweep_after_push(&repository, branch_id).await;

        assert_eq!(held(&locks), names(&["a.bin"]));
    })
    .await;
}

/// A case-only rename holds a lock on each spelling, and the sweep after its push frees both.
#[tokio::test]
async fn a_push_releases_both_spellings_of_a_case_only_rename() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = committed_without_locks(&locks, &[("A.bin", b"a")]).await;
        let root = tempdir.to_path_buf();
        let (_, branch_id) = anchor(&repository).await;
        std::fs::rename(root.join("A.bin"), root.join("a.bin")).expect("rename");
        stage_case_rename(&repository, &root).await;
        assert_eq!(held(&locks), names(&["A.bin", "a.bin"]));
        commit(&repository).await;
        mark_pushed(&repository).await;

        sweep_after_push(&repository, branch_id).await;

        assert!(held(&locks).is_empty());
    })
    .await;
}

/// Stages the rename of `A.bin` to `a.bin`, already made in the working tree.
async fn stage_case_rename(repository: &Arc<RepositoryContext>, root: &Path) {
    lore_revision::file::stage::stage_move(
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
    .await
    .expect("Stage move failed");
}

/// A file an unpushed commit changes keeps its lock through the sweep, which frees it once the
/// commit counts as pushed.
#[tokio::test]
async fn the_unpushed_commit_guard_keeps_the_lock_until_the_push() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.bin"), b"a");
        stage_paths(&repository, &root, &["a.bin"], true, false).await;
        commit(&repository).await;
        let (_, branch_id) = anchor(&repository).await;

        sweep_after_push(&repository, branch_id).await;
        assert_eq!(held(&locks), names(&["a.bin"]), "the commit isn't pushed");

        mark_pushed(&repository).await;
        sweep_after_push(&repository, branch_id).await;
        assert!(held(&locks).is_empty());
    })
    .await;
}

/// Holds `path`'s lock on `branch` for the caller, as `lore lock acquire` takes it.
fn hold_by_hand(locks: &FakeLocks, branch: BranchId, path: &str) {
    locks.hold(resource(branch, path), CALLER);
}

/// A staged case-only rename keeps the lock of both spellings through the sweep, and a lock taken
/// by hand on a file that isn't pending is freed.
#[tokio::test]
async fn the_sweep_keeps_the_locks_of_a_staged_case_only_rename() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) =
            committed_without_locks(&locks, &[("A.bin", b"a"), ("free.bin", b"f")]).await;
        let root = tempdir.to_path_buf();
        let (_, branch_id) = anchor(&repository).await;
        std::fs::rename(root.join("A.bin"), root.join("a.bin")).expect("rename");
        stage_case_rename(&repository, &root).await;
        hold_by_hand(&locks, branch_id, "free.bin");
        assert_eq!(held(&locks), names(&["A.bin", "a.bin", "free.bin"]));

        sweep_after_push(&repository, branch_id).await;

        assert_eq!(held(&locks), names(&["A.bin", "a.bin"]));
    })
    .await;
}

/// A staged move keeps the lock of its source and of its destination through the sweep.
#[tokio::test]
async fn the_sweep_keeps_the_locks_of_a_staged_move() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) =
            committed_without_locks(&locks, &[("m.bin", b"m"), ("free.bin", b"f")]).await;
        let root = tempdir.to_path_buf();
        let (_, branch_id) = anchor(&repository).await;
        stage_move(&repository, &root, "m.bin", "n.bin").await;
        hold_by_hand(&locks, branch_id, "free.bin");
        assert_eq!(held(&locks), names(&["free.bin", "m.bin", "n.bin"]));

        sweep_after_push(&repository, branch_id).await;

        assert_eq!(held(&locks), names(&["m.bin", "n.bin"]));
    })
    .await;
}

/// A staged delete keeps its lock through the sweep.
#[tokio::test]
async fn the_sweep_keeps_the_lock_of_a_staged_delete() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) =
            committed_without_locks(&locks, &[("d.bin", b"d"), ("free.bin", b"f")]).await;
        let root = tempdir.to_path_buf();
        let (_, branch_id) = anchor(&repository).await;
        std::fs::remove_file(root.join("d.bin")).expect("deleting the file");
        stage_paths(&repository, &root, &["d.bin"], true, false).await;
        hold_by_hand(&locks, branch_id, "free.bin");
        assert_eq!(held(&locks), names(&["d.bin", "free.bin"]));

        sweep_after_push(&repository, branch_id).await;

        assert_eq!(held(&locks), names(&["d.bin"]));
    })
    .await;
}

/// A dirty file below a directory that isn't dirty keeps its lock through the sweep, as does a
/// carried unchanged file, and a never-pending file below the same directory is freed.
#[tokio::test]
async fn the_sweep_keeps_the_locks_of_a_dirty_and_of_a_carried_file() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = committed_without_locks(
            &locks,
            &[("dir/a.bin", b"a"), ("dir/free.bin", b"f"), ("c.bin", b"c")],
        )
        .await;
        let root = tempdir.to_path_buf();
        let (revision, branch_id) = anchor(&repository).await;
        test_file_write(&root.join("dir/a.bin"), b"a2");
        lore_revision::file::dirty::dirty(
            repository.clone(),
            path_arguments(&root, &["dir/a.bin"]),
        )
        .await
        .expect("Dirty failed");
        lore_revision::merge_carry::store(
            repository.clone(),
            revision,
            Hash::default(),
            &[lore_revision::merge_carry::CarriedPath::staged_unchanged(
                relative_path("c.bin"),
            )],
        )
        .await
        .expect("storing the carry");
        hold_by_hand(&locks, branch_id, "dir/a.bin");
        hold_by_hand(&locks, branch_id, "dir/free.bin");
        hold_by_hand(&locks, branch_id, "c.bin");
        assert_eq!(held(&locks), names(&["c.bin", "dir/a.bin", "dir/free.bin"]));

        sweep_after_push(&repository, branch_id).await;

        assert_eq!(held(&locks), names(&["c.bin", "dir/a.bin"]));
    })
    .await;
}

/// The sweep sends only the caller's locks: another owner's is left alone, and a lock the owner
/// query lists but the status read finds gone is skipped without failing the batch of the others.
#[tokio::test]
async fn the_sweep_skips_a_listed_lock_that_is_gone_and_another_owners_lock() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _tempdir) =
            committed_without_locks(&locks, &[("a.bin", b"a"), ("b.bin", b"b")]).await;
        let (_, branch_id) = anchor(&repository).await;
        hold_by_hand(&locks, branch_id, "a.bin");
        hold_by_hand(&locks, branch_id, "b.bin");
        locks.hold(resource(branch_id, "other.bin"), "other");
        locks.list_stale(resource(branch_id, "gone.bin"), CALLER);

        sweep_after_push(&repository, branch_id).await;

        assert_eq!(
            locks.holders(),
            vec![("other.bin".to_string(), "other".to_string())]
        );
    })
    .await;
}

/// A sweep that fails, here for a lock service whose every query fails, is a warning: it returns,
/// and the locks stay.
#[tokio::test]
async fn a_failed_sweep_returns_and_leaves_the_locks() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _tempdir) = committed_without_locks(&locks, &[("a.bin", b"a")]).await;
        let (_, branch_id) = anchor(&repository).await;
        hold_by_hand(&locks, branch_id, "a.bin");
        locks.fail_query();

        sweep_after_push(&repository, branch_id).await;

        assert_eq!(held(&locks), names(&["a.bin"]));
        assert!(locks.calls().contains(&"query"));
    })
    .await;
}

/// The sweep after a cancelled push frees nothing and makes no lock call: the call stops, and the
/// next push sweeps.
#[tokio::test]
async fn a_cancelled_push_sweeps_nothing() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _tempdir) = committed_without_locks(&locks, &[("a.bin", b"a")]).await;
        let (_, branch_id) = anchor(&repository).await;
        hold_by_hand(&locks, branch_id, "a.bin");
        let cancellation = lore_revision::runtime::Cancellation::new();
        cancellation.cancel();
        let cancelled = Arc::new(
            lore_revision::interface::ExecutionContext::new_client_with_user_id(
                LoreGlobalArgs::default(),
                lore_revision::relay::EventDispatcher::no_dispatch(),
                CALLER.to_string(),
            )
            .with_cancellation(cancellation),
        );

        let before = locks.calls();
        LORE_CONTEXT
            .scope(cancelled, sweep_after_push(&repository, branch_id))
            .await;

        assert_eq!(held(&locks), names(&["a.bin"]));
        assert_eq!(locks.calls(), before, "no lock call");
    })
    .await;
}

/// The sweep runs for the branch the instance is on, and for no branch of a repository with no
/// working tree, which can't tell what is pending. A sweep that lists no lock reads no instance.
#[tokio::test]
async fn the_sweep_runs_only_for_the_current_branch_of_an_instance() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _tempdir) = committed_without_locks(&locks, &[("a.bin", b"a")]).await;
        let (_, branch_id) = anchor(&repository).await;
        assert!(sweeps_branch(&repository, branch_id).await);
        assert!(!sweeps_branch(&repository, BranchId::from(uuid::Uuid::now_v7())).await);

        let (without_path, _remote) = locking_repository(locks.clone()).await;
        assert!(!sweeps_branch(&without_path, branch_id).await);
        sweep_after_push_inner(&without_path, branch_id)
            .await
            .expect("no lock listed, so no instance is read");
    })
    .await;
}

/// On a server that trusts unsigned identities, the `<unknown>` locks refuse their unlock with
/// `LockNotOwned`: that doesn't keep the identity's own locks, which are a batch of their own, and
/// the refused batch isn't retried.
#[tokio::test]
async fn a_refused_unknown_owner_batch_doesnt_keep_the_callers_locks() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _tempdir) = committed_without_locks(&locks, &[("a.bin", b"a")]).await;
        let (_, branch_id) = anchor(&repository).await;
        hold_by_hand(&locks, branch_id, "a.bin");
        locks.hold(resource(branch_id, "u.bin"), UNKNOWN_OWNER);
        locks.refuse_unknown_owner();

        sweep_after_push(&repository, branch_id).await;

        assert_eq!(
            locks.holders(),
            vec![("u.bin".to_string(), UNKNOWN_OWNER.to_string())]
        );
        let unlocks = locks
            .calls()
            .iter()
            .filter(|call| **call == "unlock")
            .count();
        assert_eq!(unlocks, 2, "one unlock per release, no retry");
    })
    .await;
}

/// A path the identity's query lists but the status read finds held as `<unknown>` is left out of
/// the identity's batch, so that the refusal of the lock doesn't keep the identity's other locks.
#[tokio::test]
async fn the_identitys_sweep_leaves_out_a_lock_re_taken_as_unknown() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _tempdir) = committed_without_locks(&locks, &[("a.bin", b"a")]).await;
        let (_, branch_id) = anchor(&repository).await;
        hold_by_hand(&locks, branch_id, "a.bin");
        locks.hold(resource(branch_id, "p.bin"), UNKNOWN_OWNER);
        locks.list_stale(resource(branch_id, "p.bin"), CALLER);
        locks.refuse_unknown_owner();

        sweep_after_push(&repository, branch_id).await;

        assert_eq!(
            locks.holders(),
            vec![("p.bin".to_string(), UNKNOWN_OWNER.to_string())]
        );
    })
    .await;
}

/// A commit records exactly the decisions the user staged: a changed file left on auto keeps its
/// mode, whether or not the extension list makes it unmergeable.
#[tokio::test]
async fn a_commit_leaves_a_changed_file_on_auto() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.bin"), b"a");
        test_file_write(&root.join("b.txt"), b"b");
        stage_paths(&repository, &root, &["a.bin", "b.txt"], true, false).await;
        commit(&repository).await;

        let (revision, _) = anchor(&repository).await;
        let state = lore_revision::state::State::deserialize(repository.clone(), revision)
            .await
            .expect("the committed state");
        let mode = async |name: &str| {
            let node = state
                .find_node(repository.clone(), name)
                .await
                .expect("the file is committed");
            lore_revision::node::NodeFileMode::unmergeable(node.mode)
        };
        assert_eq!(mode("a.bin").await, None);
        assert_eq!(mode("b.txt").await, None);
    })
    .await;
}

/// Runs `body` in the execution of a command run with `--force`, as the test user.
async fn forced<F: std::future::Future>(body: F) -> F::Output {
    lore_base::runtime::LORE_CONTEXT
        .scope(
            test_execution_with(LoreGlobalArgs {
                force: 1,
                ..Default::default()
            }),
            body,
        )
        .await
}

/// A repository with `a.bin` committed and pushed, its lock held, and a new version of it staged.
async fn staged_over_a_pushed_commit(locks: &Arc<FakeLocks>) -> (Arc<RepositoryContext>, TempDir) {
    let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
    let root = tempdir.to_path_buf();
    test_file_write(&root.join("a.bin"), b"a");
    stage_paths(&repository, &root, &["a.bin"], true, false).await;
    commit(&repository).await;
    mark_pushed(&repository).await;
    test_file_write(&root.join("a.bin"), b"a2");
    stage_paths(&repository, &root, &["a.bin"], true, false).await;
    assert_eq!(held(locks), names(&["a.bin"]));
    (repository, tempdir)
}

/// A repository with `a.bin` committed and pushed, its lock held, and the file changed and marked
/// dirty.
async fn dirty_over_a_pushed_commit(locks: &Arc<FakeLocks>) -> (Arc<RepositoryContext>, TempDir) {
    let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
    let root = tempdir.to_path_buf();
    test_file_write(&root.join("a.bin"), b"a");
    stage_paths(&repository, &root, &["a.bin"], true, false).await;
    commit(&repository).await;
    mark_pushed(&repository).await;
    test_file_write(&root.join("a.bin"), b"a2");
    lore_revision::file::dirty::dirty(repository.clone(), path_arguments(&root, &["a.bin"]))
        .await
        .expect("Dirty failed");
    assert_eq!(held(locks), names(&["a.bin"]));
    (repository, tempdir)
}

/// Resets the files of `names` to the revision the instance is on.
async fn reset(repository: &Arc<RepositoryContext>, root: &Path, names: &[&str]) {
    lore_revision::file::reset::reset(
        repository.clone(),
        repository
            .try_write_token()
            .expect("The repository was opened for writing"),
        path_arguments(root, names),
        lore_revision::interface::LoreString::default(),
        lore_revision::file::reset::ResetOptions::default(),
    )
    .await
    .expect("Reset failed");
}

/// A reset releases the lock of a staged file whose commits are pushed, and keeps it where a
/// commit isn't.
#[tokio::test]
async fn a_reset_releases_the_lock_of_a_pushed_file_only() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = dirty_over_a_pushed_commit(&locks).await;
        let root = tempdir.to_path_buf();

        reset(&repository, &root, &["a.bin"]).await;

        assert!(held(&locks).is_empty());
    })
    .await;
}

/// A reset to an explicit revision releases the lock of a dirty file it resets, as a plain reset
/// does.
#[tokio::test]
async fn a_reset_to_a_revision_releases_the_lock_of_a_pushed_file() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = dirty_over_a_pushed_commit(&locks).await;
        let root = tempdir.to_path_buf();
        let (revision, _) = anchor(&repository).await;

        lore_revision::file::reset::reset(
            repository.clone(),
            repository
                .try_write_token()
                .expect("The repository was opened for writing"),
            path_arguments(&root, &["a.bin"]),
            lore_revision::interface::LoreString::from(revision.to_string()),
            lore_revision::file::reset::ResetOptions::default(),
        )
        .await
        .expect("Reset failed");

        assert!(held(&locks).is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_reset_keeps_the_lock_of_a_file_an_unpushed_commit_changes() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.bin"), b"a");
        stage_paths(&repository, &root, &["a.bin"], true, false).await;
        commit(&repository).await;
        test_file_write(&root.join("a.bin"), b"a2");
        lore_revision::file::dirty::dirty(repository.clone(), path_arguments(&root, &["a.bin"]))
            .await
            .expect("Dirty failed");

        reset(&repository, &root, &["a.bin"]).await;

        assert_eq!(held(&locks), names(&["a.bin"]));
    })
    .await;
}

/// An unstage releases the lock of a file that stays neither staged nor dirty, as one staged with
/// the content it already holds does.
#[tokio::test]
async fn an_unstage_releases_the_lock_of_a_pushed_file() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.bin"), b"a");
        stage_paths(&repository, &root, &["a.bin"], true, false).await;
        commit(&repository).await;
        mark_pushed(&repository).await;
        stage_paths(&repository, &root, &["a.bin"], true, true).await;
        assert_eq!(held(&locks), names(&["a.bin"]));

        unstage(&repository, &root, &["a.bin"])
            .await
            .expect("Unstage failed");

        assert!(held(&locks).is_empty());
    })
    .await;
}

/// A reset frees the caller's lock where the server refuses to free a lock the reset also holds
/// as `<unknown>`, which goes in a batch of its own.
#[tokio::test]
async fn a_reset_frees_the_callers_lock_beside_a_refused_unknown_owner_lock() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = dirty_over_a_pushed_commit(&locks).await;
        let root = tempdir.to_path_buf();
        let (_, branch_id) = anchor(&repository).await;
        test_file_write(&root.join("u.bin"), b"u");
        lore_revision::file::dirty::dirty(repository.clone(), path_arguments(&root, &["u.bin"]))
            .await
            .expect("Dirty failed");
        locks.hold(resource(branch_id, "u.bin"), UNKNOWN_OWNER);
        locks.refuse_unknown_owner();

        reset(&repository, &root, &["a.bin", "u.bin"]).await;

        assert_eq!(
            locks.holders(),
            vec![("u.bin".to_string(), UNKNOWN_OWNER.to_string())]
        );
    })
    .await;
}

/// A reset on a server that records every caller as `<unknown>` retries a failed unlock of the
/// caller's lock, as it does for a lock recorded under the caller's identity.
#[tokio::test]
async fn a_reset_retries_a_failed_unlock_of_a_lock_recorded_as_unknown_owner() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = dirty_over_a_pushed_commit(&locks).await;
        let root = tempdir.to_path_buf();
        let (_, branch_id) = anchor(&repository).await;
        locks.hold(resource(branch_id, "a.bin"), UNKNOWN_OWNER);
        locks.fail_next_unlock();

        reset(&repository, &root, &["a.bin"]).await;

        assert!(held(&locks).is_empty());
    })
    .await;
}

/// An unstage frees the caller's lock where the server refuses to free a lock the unstage also
/// holds as `<unknown>`.
#[tokio::test]
async fn an_unstage_frees_the_callers_lock_beside_a_refused_unknown_owner_lock() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.bin"), b"a");
        test_file_write(&root.join("u.bin"), b"u");
        stage_paths(&repository, &root, &["a.bin", "u.bin"], true, false).await;
        commit(&repository).await;
        mark_pushed(&repository).await;
        stage_paths(&repository, &root, &["a.bin", "u.bin"], true, true).await;
        let (_, branch_id) = anchor(&repository).await;
        locks.hold(resource(branch_id, "u.bin"), UNKNOWN_OWNER);
        locks.refuse_unknown_owner();

        unstage(&repository, &root, &["a.bin", "u.bin"])
            .await
            .expect("Unstage failed");

        assert_eq!(
            locks.holders(),
            vec![("u.bin".to_string(), UNKNOWN_OWNER.to_string())]
        );
    })
    .await;
}

/// A repository with `dir/a.bin` and `dir/b.bin` committed and pushed, whose locks the push has
/// released, and a lock on the unmodified `dir/b.bin` that the caller took as `lore lock acquire`
/// does.
async fn pushed_pair_with_a_lock_on_one(
    locks: &Arc<FakeLocks>,
) -> (Arc<RepositoryContext>, TempDir) {
    let (repository, tempdir) =
        committed_without_locks(locks, &[("dir/a.bin", b"a"), ("dir/b.bin", b"b")]).await;
    let (_, branch_id) = anchor(&repository).await;
    locks.hold(
        lore_revision::lock::util::assemble_resource_for_path("dir/b.bin", branch_id),
        CALLER,
    );
    (repository, tempdir)
}

/// A reset releases the lock of the file it discards and keeps the lock of a file below the same
/// directory that was never staged or dirty, whether it names the file or the directory.
#[tokio::test]
async fn a_reset_keeps_the_lock_of_a_file_that_was_never_pending() {
    for target in ["dir/a.bin", "dir"] {
        crate::helper::in_execution(async move {
            let locks = Arc::new(FakeLocks::default());
            let (repository, tempdir) = pushed_pair_with_a_lock_on_one(&locks).await;
            let root = tempdir.to_path_buf();
            let (_, branch_id) = anchor(&repository).await;
            locks.hold(
                lore_revision::lock::util::assemble_resource_for_path("dir/a.bin", branch_id),
                CALLER,
            );
            test_file_write(&root.join("dir/a.bin"), b"a2");
            lore_revision::file::dirty::dirty(
                repository.clone(),
                path_arguments(&root, &["dir/a.bin"]),
            )
            .await
            .expect("Dirty failed");
            assert_eq!(held(&locks), names(&["dir/a.bin", "dir/b.bin"]));

            reset(&repository, &root, &[target]).await;

            assert_eq!(held(&locks), names(&["dir/b.bin"]), "reset of {target}");
        })
        .await;
    }
}

/// An unstage releases the lock of the file staged unchanged that it discards and keeps the lock of a file below
/// the same directory that was never staged or dirty.
#[tokio::test]
async fn an_unstage_keeps_the_lock_of_a_file_that_was_never_pending() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = pushed_pair_with_a_lock_on_one(&locks).await;
        let root = tempdir.to_path_buf();
        lore_revision::file::stage::stage(
            repository.clone(),
            repository
                .try_write_token()
                .expect("The repository was opened for writing"),
            path_arguments(&root, &["dir/a.bin"]),
            lore_revision::stage::StageOptions {
                scan: true,
                unchanged: true,
                ..Default::default()
            },
        )
        .await
        .expect("Stage failed");
        assert_eq!(held(&locks), names(&["dir/a.bin", "dir/b.bin"]));

        unstage(&repository, &root, &["dir"])
            .await
            .expect("Unstage failed");

        assert_eq!(held(&locks), names(&["dir/b.bin"]));
    })
    .await;
}

/// Unstages the files of `names` as `lore unstage --single-node` does, which takes only the nodes
/// named.
async fn unstage_single_node(repository: &Arc<RepositoryContext>, root: &Path, names: &[&str]) {
    lore_revision::file::unstage::unstage(
        repository.clone(),
        repository
            .try_write_token()
            .expect("The repository was opened for writing"),
        path_arguments(root, names),
        lore_revision::file::unstage::UnstageOptions {
            single_node: true,
            ..Default::default()
        },
    )
    .await
    .expect("Unstage failed");
}

/// A single-node unstage that leaves its file modified in the working tree keeps the file's lock,
/// as the file is still dirty, and one that leaves a staged add as a dirty add does too.
#[tokio::test]
async fn a_single_node_unstage_keeps_the_lock_of_a_file_it_leaves_dirty() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) =
            committed_without_locks(&locks, &[("dir/a.bin", b"a"), ("dir/b.bin", b"b")]).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("dir/a.bin"), b"a2");
        test_file_write(&root.join("dir/new.bin"), b"new");
        stage_paths(
            &repository,
            &root,
            &["dir/a.bin", "dir/new.bin"],
            true,
            false,
        )
        .await;
        assert_eq!(held(&locks), names(&["dir/a.bin", "dir/new.bin"]));

        unstage_single_node(&repository, &root, &["dir/a.bin", "dir/new.bin"]).await;

        assert_eq!(held(&locks), names(&["dir/a.bin", "dir/new.bin"]));
    })
    .await;
}

/// A held file that is the destination of a move from outside the root of an unstage stays locked
/// while the unstage leaves the move dirty, though only the destination is at or below the root.
#[tokio::test]
async fn an_unstage_keeps_the_lock_of_the_destination_of_a_move_from_outside_its_root() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) =
            committed_without_locks(&locks, &[("other/m.bin", b"m"), ("dir/b.bin", b"b")]).await;
        let root = tempdir.to_path_buf();
        stage_move(&repository, &root, "other/m.bin", "dir/m.bin").await;
        assert_eq!(held(&locks), names(&["dir/m.bin", "other/m.bin"]));

        unstage(&repository, &root, &["dir"])
            .await
            .expect("Unstage failed");

        let (_, staged, _) =
            lore_revision::state::State::deserialize_current_and_staged(repository.clone())
                .await
                .expect("the states");
        let moved = staged
            .expect("a dirty move is left")
            .find_node(repository.clone(), "dir/m.bin")
            .await
            .expect("the destination");
        assert!(moved.is_dirty_move(), "the unstage left the move dirty");
        assert_eq!(held(&locks), names(&["dir/m.bin", "other/m.bin"]));
    })
    .await;
}

/// A sync that resets the working tree discards the staged state, and keeps its locks until the
/// next push of the branch, which frees them.
#[tokio::test]
async fn a_reset_sync_keeps_the_locks_of_the_staged_files_until_the_push() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _tempdir) = staged_over_a_pushed_commit(&locks).await;
        let (revision, branch_id) = anchor(&repository).await;

        lore_revision::revision::sync::sync_boxed(
            repository.clone(),
            repository
                .try_write_token()
                .expect("The repository was opened for writing"),
            SyncOptions {
                revision: Some(revision.to_string()),
                reset: true,
                ..Default::default()
            },
        )
        .await
        .expect("Sync failed");

        assert_eq!(held(&locks), names(&["a.bin"]));
        mark_pushed(&repository).await;
        sweep_after_push(&repository, branch_id).await;
        assert!(held(&locks).is_empty());
    })
    .await;
}

/// A forced sync discards the staged state too, and the next push frees its locks.
#[tokio::test]
async fn a_forced_sync_keeps_the_locks_of_the_staged_files_until_the_push() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = staged_over_a_pushed_commit(&locks).await;
        let (revision, branch_id) = anchor(&repository).await;
        let token = repository
            .try_write_token()
            .expect("The repository was opened for writing");
        // The working tree holds what the revision does, so that the sync leaves no file dirty.
        test_file_write(&tempdir.to_path_buf().join("a.bin"), b"a");

        forced(lore_revision::revision::sync::sync_boxed(
            repository.clone(),
            token,
            SyncOptions {
                revision: Some(revision.to_string()),
                ..Default::default()
            },
        ))
        .await
        .expect("Sync failed");

        assert_eq!(held(&locks), names(&["a.bin"]));
        mark_pushed(&repository).await;
        sweep_after_push(&repository, branch_id).await;
        assert!(held(&locks).is_empty());
    })
    .await;
}

/// A forced switch to another branch discards the staged state, and keeps the locks of what it
/// discards until the next push of the branch it left from an instance on it.
#[tokio::test]
async fn a_forced_switch_keeps_the_locks_of_the_staged_files_until_the_push() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = staged_over_a_pushed_commit(&locks).await;
        test_file_write(&tempdir.to_path_buf().join("a.bin"), b"a");
        crate::helper::create_branch_on_instance(&repository, "feature", None, "", false)
            .await
            .expect("creating the branch");
        // Creating the branch leaves the instance on it, where the file is locked and pushed too.
        let (_, feature) = anchor(&repository).await;
        locks.hold(resource(feature, "a.bin"), CALLER);
        mark_pushed(&repository).await;
        assert_eq!(locks.holders().len(), 2);
        let switch = async |name: &str| {
            Box::pin(lore_revision::repository::branch_switch(
                repository.clone(),
                repository
                    .try_write_token()
                    .expect("The repository was opened for writing"),
                name.to_string(),
                lore_revision::repository::BranchSwitchOptions {
                    signature: None,
                    local: true,
                    reset: false,
                    search_nearest: false,
                    bare: false,
                },
            ))
            .await
            .expect("Switch failed");
        };

        forced(switch(branch::DEFAULT_DEFAULT_NAME)).await;

        assert_eq!(locks.holders().len(), 2, "the switch releases nothing");

        // The lock is on the branch the switch left: back on it, its push sweeps it.
        switch("feature").await;
        mark_pushed(&repository).await;
        sweep_after_push(&repository, feature).await;
        assert_eq!(
            locks.holders().len(),
            1,
            "the sweep of the branch frees its own lock only"
        );
    })
    .await;
}

/// A commit that finds a staged file unchanged keeps its lock whatever it is told: told to release
/// the unchanged file it drops it from the staged state, and the next push frees the lock, while
/// told to keep it the file stays staged and keeps its lock through the sweep.
#[tokio::test]
async fn a_commit_keeps_the_lock_of_a_staged_file_it_finds_unchanged_until_the_push() {
    crate::helper::in_execution(async {
        for (unchanged, expected) in [
            (CommitUnchanged::Keep, names(&["a.bin"])),
            (CommitUnchanged::Release, Vec::new()),
        ] {
            let locks = Arc::new(FakeLocks::default());
            let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
            let root = tempdir.to_path_buf();
            test_file_write(&root.join("a.bin"), b"a");
            stage_paths(&repository, &root, &["a.bin"], true, false).await;
            commit(&repository).await;
            mark_pushed(&repository).await;
            let (_, branch_id) = anchor(&repository).await;
            // The file is staged again with the content it already holds.
            stage_paths(&repository, &root, &["a.bin"], true, true).await;

            let _ = commit_with(&repository, unchanged).await;

            assert_eq!(held(&locks), names(&["a.bin"]), "{unchanged:?}");
            sweep_after_push(&repository, branch_id).await;
            assert_eq!(held(&locks), expected, "{unchanged:?} after the sweep");
        }
    })
    .await;
}

/// A stage that fails after it took its locks, as one the remote branch has moved past does,
/// releases the locks it newly took, keeps the ones the caller held before, and leaves the staged
/// state as it was.
#[tokio::test]
async fn a_stage_that_fails_after_its_acquire_releases_only_the_new_locks() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = committed_locking_repository().await;
        let root = tempdir.to_path_buf();
        let (base, branch_id) = anchor(&repository).await;
        // The remote branch is a revision that changes a.bin, which the instance isn't on.
        test_file_write(&root.join("a.bin"), b"remote");
        stage_paths(&repository, &root, &["a.bin"], true, false).await;
        commit(&repository).await;
        let (latest, _) = anchor(&repository).await;
        lore_revision::instance::store_current_anchor(&repository, base)
            .await
            .expect("moving the anchor back");
        lore_revision::instance::delete_staged_anchor(&repository)
            .await
            .expect("dropping the staged anchor");
        let (online, _remote) = connect_locks(
            &repository,
            &tempdir,
            locks.clone(),
            RefusingRevision::holding_latest(latest),
        )
        .await;
        locks.hold(
            lore_revision::lock::util::assemble_resource_for_path("c.bin", branch_id),
            CALLER,
        );
        test_file_write(&root.join("a.bin"), b"local");
        test_file_write(&root.join("b.bin"), b"b");
        test_file_write(&root.join("c.bin"), b"c");

        let failed = try_stage(&online, &root, &["a.bin", "b.bin", "c.bin"]).await;

        assert!(failed.is_err(), "a.bin changed on the remote branch");
        assert_eq!(held(&locks), names(&["c.bin"]));
        assert_eq!(staged_anchor(&online).await, None);
    })
    .await;
}

/// A sync that carries a staged file the incoming revision makes unmergeable, by a decision it
/// gives the file, takes its lock, so that the staged work stays locked.
#[tokio::test]
async fn a_sync_takes_the_locks_of_the_staged_files_the_incoming_decision_makes_unmergeable() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = committed_locking_repository().await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.dat"), b"a");
        stage_paths(&repository, &root, &["a.dat"], true, false).await;
        commit(&repository).await;
        let (base, _) = anchor(&repository).await;
        // The next revision gives a.dat the decision unmergeable, and the instance is left on the
        // one before.
        lore_revision::file::unmergeable::set(
            repository.clone(),
            repository
                .try_write_token()
                .expect("The repository was opened for writing"),
            &[LoreString::from(&root.join("a.dat"))],
            LoreUnmergeableDecision::Unmergeable,
            false,
            |_, _, _| {},
        )
        .await
        .expect("Deciding failed");
        commit(&repository).await;
        let (target, _) = anchor(&repository).await;
        lore_revision::instance::store_current_anchor(&repository, base)
            .await
            .expect("moving the anchor back");
        lore_revision::instance::delete_staged_anchor(&repository)
            .await
            .expect("dropping the staged anchor");
        let (online, _remote) = connect_locks(
            &repository,
            &tempdir,
            locks.clone(),
            RefusingRevision::holding_none(),
        )
        .await;
        test_file_write(&root.join("a.dat"), b"edited");
        stage_paths(&online, &root, &["a.dat"], true, false).await;
        assert!(held(&locks).is_empty(), "a.dat isn't unmergeable yet");

        lore_revision::revision::sync::sync_boxed(
            online.clone(),
            online
                .try_write_token()
                .expect("The repository was opened for writing"),
            SyncOptions {
                revision: Some(target.to_string()),
                forward_changes: true,
                ..Default::default()
            },
        )
        .await
        .expect("Sync failed");

        assert_eq!(anchor(&online).await.0, target);
        assert_eq!(held(&locks), names(&["a.dat"]));
    })
    .await;
}

/// A reset that leaves a dirty-moved destination in place, because a new file stands at the path
/// the move came from, keeps the destination's lock while it is still dirty.
#[tokio::test]
async fn a_reset_keeps_the_lock_of_a_destination_it_leaves_dirty_moved() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        std::fs::create_dir(root.join("dir")).expect("creating the directory");
        test_file_write(&root.join("dir/a.bin"), b"first");
        test_file_write(&root.join("dir/kept.txt"), b"kept");
        test_file_write(&root.join("kept.txt"), b"kept");
        stage_paths(&repository, &root, &["dir", "kept.txt"], true, false).await;
        commit(&repository).await;
        mark_pushed(&repository).await;
        let (_, branch_id) = anchor(&repository).await;
        locks.hold(
            lore_revision::lock::util::assemble_resource_for_path("dir/b.bin", branch_id),
            CALLER,
        );
        std::fs::rename(root.join("dir/a.bin"), root.join("dir/b.bin")).expect("moving the file");
        lore_revision::file::dirty::dirty_move(
            repository.clone(),
            root.join("dir/a.bin").to_string_lossy().into_owned(),
            root.join("dir/b.bin").to_string_lossy().into_owned(),
        )
        .await
        .expect("Dirty move failed");
        test_file_write(&root.join("dir/a.bin"), b"new");
        test_file_write(&root.join("kept.txt"), b"edited");
        stage_paths(&repository, &root, &["kept.txt"], true, false).await;

        reset(&repository, &root, &["dir"]).await;

        let (_, staged, _) =
            lore_revision::state::State::deserialize_current_and_staged(repository.clone())
                .await
                .expect("the states");
        let staged = staged.expect("the kept file is staged");
        let moved = staged
            .find_node(repository.clone(), "dir/b.bin")
            .await
            .expect("the destination");
        assert!(moved.is_dirty_move(), "the reset left the move in place");
        // The source of the move is still marked as moved away, so it holds its lock too.
        assert_eq!(held(&locks), names(&["dir/a.bin", "dir/b.bin"]));
    })
    .await;
}

/// A repository with `files` committed, whose locks the commit's push has released, as a clone of
/// a pushed revision holds none.
async fn committed_without_locks(
    locks: &Arc<FakeLocks>,
    files: &[(&str, &[u8])],
) -> (Arc<RepositoryContext>, TempDir) {
    let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
    let root = tempdir.to_path_buf();
    let mut names = Vec::new();
    for (name, content) in files {
        if let Some(parent) = Path::new(name).parent() {
            std::fs::create_dir_all(root.join(parent)).expect("creating the directory");
        }
        test_file_write(&root.join(name), content);
        names.push(*name);
    }
    stage_paths(&repository, &root, &names, true, false).await;
    commit(&repository).await;
    mark_pushed(&repository).await;
    locks.clear();
    (repository, tempdir)
}

/// Moves `from` to `to` in the working tree and stages the move, as `lore stage move` does.
async fn stage_move(repository: &Arc<RepositoryContext>, root: &Path, from: &str, to: &str) {
    std::fs::rename(root.join(from), root.join(to)).expect("moving in the working tree");
    lore_revision::file::stage::stage_move(
        repository.clone(),
        repository
            .try_write_token()
            .expect("The repository was opened for writing"),
        root.join(from).to_string_lossy().into_owned(),
        root.join(to).to_string_lossy().into_owned(),
        lore_revision::stage::StageOptions::default(),
    )
    .await
    .expect("Stage move failed");
}

/// Marks the move of `from` to `to` dirty, after moving it in the working tree.
async fn dirty_move(repository: &Arc<RepositoryContext>, root: &Path, from: &str, to: &str) {
    std::fs::rename(root.join(from), root.join(to)).expect("moving in the working tree");
    lore_revision::file::dirty::dirty_move(
        repository.clone(),
        root.join(from).to_string_lossy().into_owned(),
        root.join(to).to_string_lossy().into_owned(),
    )
    .await
    .expect("Dirty move failed");
}

/// A staged move of a file locks the file at both paths, and one of a directory locks the files
/// below it at both paths. A move over a lockable file locks the file it replaces.
#[tokio::test]
async fn a_staged_move_locks_the_files_at_both_paths() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = committed_without_locks(
            &locks,
            &[
                ("a.bin", b"a"),
                ("dir/x.bin", b"x"),
                ("dir/y.bin", b"y"),
                ("c.bin", b"c"),
                ("d.bin", b"d"),
            ],
        )
        .await;
        let root = tempdir.to_path_buf();

        stage_move(&repository, &root, "a.bin", "b.bin").await;
        assert_eq!(held(&locks), names(&["a.bin", "b.bin"]));

        locks.clear();
        stage_move(&repository, &root, "dir", "moved").await;
        assert_eq!(
            held(&locks),
            names(&["dir/x.bin", "dir/y.bin", "moved/x.bin", "moved/y.bin"])
        );

        locks.clear();
        stage_move(&repository, &root, "c.bin", "d.bin").await;
        assert_eq!(held(&locks), names(&["c.bin", "d.bin"]));
    })
    .await;
}

/// A dirty move of a node holding staged content stages the move, and locks the files at both
/// paths, those below a moved directory included.
#[tokio::test]
async fn a_dirty_move_of_staged_content_locks_the_files_at_both_paths() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = committed_without_locks(
            &locks,
            &[("a.bin", b"a"), ("dir/x.bin", b"x"), ("dir/y.bin", b"y")],
        )
        .await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.bin"), b"a2");
        test_file_write(&root.join("dir/x.bin"), b"x2");
        stage_paths(&repository, &root, &["a.bin", "dir/x.bin"], true, false).await;
        locks.clear();

        dirty_move(&repository, &root, "a.bin", "b.bin").await;
        assert_eq!(held(&locks), names(&["a.bin", "b.bin"]));

        locks.clear();
        dirty_move(&repository, &root, "dir", "moved").await;
        assert_eq!(
            held(&locks),
            names(&["dir/x.bin", "dir/y.bin", "moved/x.bin", "moved/y.bin"])
        );
    })
    .await;
}

/// A stage inside a directory moved dirty promotes the move of the directory, which stages it
/// whole and locks the files below it at both paths.
#[tokio::test]
async fn a_promoted_move_locks_the_files_below_the_directory_at_both_paths() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) =
            committed_without_locks(&locks, &[("dir/x.bin", b"x"), ("dir/y.bin", b"y")]).await;
        let root = tempdir.to_path_buf();
        dirty_move(&repository, &root, "dir", "moved").await;
        assert!(held(&locks).is_empty());

        test_file_write(&root.join("moved/x.bin"), b"x2");
        stage_paths(&repository, &root, &["moved/x.bin"], true, false).await;

        assert_eq!(
            held(&locks),
            names(&["dir/x.bin", "dir/y.bin", "moved/x.bin", "moved/y.bin"])
        );
    })
    .await;
}

/// A command that stages no file makes no lock call: file metadata, however lockable the file.
#[tokio::test]
async fn a_metadata_command_makes_no_lock_call() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir) = committed_without_locks(&locks, &[("a.bin", b"a")]).await;
        let root = tempdir.to_path_buf();
        let calls = locks.calls().len();

        lore_revision::metadata::set::set_file(
            repository.clone(),
            repository
                .try_write_token()
                .expect("The repository was opened for writing"),
            &[root.join("a.bin").to_str().expect("A UTF-8 path")],
            &[b"owner"],
            &[b"feature"],
            &[lore_revision::metadata::MetadataType::String],
            &[1],
        )
        .await
        .expect("Failed to set the file metadata");

        assert!(staged_anchor(&repository).await.is_some());
        assert_eq!(locks.calls().len(), calls);
        assert!(held(&locks).is_empty());
    })
    .await;
}

/// An obliterate of an unmergeable file takes its lock before it destroys the content, so a file
/// whose lock was released since it was pushed holds it again afterwards.
#[tokio::test]
async fn an_obliterate_takes_the_lock_of_an_unmergeable_file() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, tempdir, _remote) = locking_instance(locks.clone()).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join("a.bin"), b"a");
        stage_paths(&repository, &root, &["a.bin"], true, false).await;
        commit(&repository).await;
        mark_pushed(&repository).await;
        let (_, branch_id) = anchor(&repository).await;
        sweep_after_push(&repository, branch_id).await;
        assert!(held(&locks).is_empty());

        lore_revision::file::obliterate::obliterate_file_boxed(
            repository.clone(),
            repository
                .try_write_token()
                .expect("The repository was opened for writing"),
            root.join("a.bin").to_string_lossy().to_string(),
        )
        .await
        .expect("Obliterate failed");

        assert_eq!(held(&locks), names(&["a.bin"]));
    })
    .await;
}

/// A bare `--reset` branch switch discards the staged state, and a pending merge's carry with it:
/// a stale carry would stage its files again at a later commit.
#[tokio::test]
async fn a_bare_reset_switch_deletes_the_merge_carry() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _tempdir) = committed_without_locks(&locks, &[("c.bin", b"c")]).await;
        let (revision, branch_id) = anchor(&repository).await;
        lore_revision::merge_carry::store(
            repository.clone(),
            revision,
            Hash::default(),
            &[lore_revision::merge_carry::CarriedPath::staged_unchanged(
                relative_path("c.bin"),
            )],
        )
        .await
        .expect("storing the carry");
        assert!(
            lore_revision::merge_carry::load(repository.clone())
                .await
                .expect("loading the carry")
                .is_some()
        );

        let token = repository
            .try_write_token()
            .expect("The repository was opened for writing");
        Box::pin(lore_revision::repository::branch_switch(
            repository.clone(),
            token,
            branch_id.to_string(),
            lore_revision::repository::BranchSwitchOptions {
                local: true,
                reset: true,
                bare: true,
                ..Default::default()
            },
        ))
        .await
        .expect("the bare reset switch");

        assert!(
            lore_revision::merge_carry::load(repository.clone())
                .await
                .expect("loading the carry")
                .is_none()
        );
    })
    .await;
}
