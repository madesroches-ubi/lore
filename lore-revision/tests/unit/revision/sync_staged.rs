// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_methods)] // Test fixtures edit the working tree directly.

//! A sync of an instance that holds staged changes: which it refuses before writing anything,
//! and which it carries over to the revision it syncs to. Also what a commit does with the staged
//! files that carry no change.

use lore_revision::commit::CommitOptions;
use lore_revision::commit::CommitUnchanged;
use lore_revision::file;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_revision::node::Node;
use lore_revision::revision::sync;
use lore_revision::revision::sync::SyncOptions;
use lore_revision::stage::StageOptions;
use lore_revision::state::State;

use super::instance::Edit;
use super::instance::Instance;
use super::instance::commit;
use super::instance::commit_edits;
use super::instance::current;
use super::instance::run;
use super::instance::stage;
use super::instance::sync_to;
use super::instance::working_tree;
use super::instance::write;

/// The files every fixture starts from.
const TREE: [&str; 3] = ["a.txt", "b.txt", "dir/c.txt"];

/// Stages the file at `path`, which holds what the revision holds, as unchanged.
async fn stage_unchanged(instance: &Instance, path: &str) {
    file::stage::stage(
        instance.repository.clone(),
        &instance.write_token,
        LoreArray::from_vec(vec![LoreString::from(instance.path.join(path).as_path())]),
        StageOptions {
            scan: true,
            unchanged: true,
            ..Default::default()
        },
    )
    .await
    .expect("Failed to stage the file as unchanged");
}

/// Stages the move of `from` to `to`, which the working tree then holds.
async fn stage_move(instance: &Instance, from: &str, to: &str) {
    let (from, to) = (instance.path.join(from), instance.path.join(to));
    std::fs::rename(&from, &to).expect("rename");
    file::stage::stage_move(
        instance.repository.clone(),
        &instance.write_token,
        from.to_string_lossy().into_owned(),
        to.to_string_lossy().into_owned(),
        StageOptions {
            scan: true,
            ..Default::default()
        },
    )
    .await
    .expect("Failed to stage the move");
}

/// The node the instance's staged state holds at `path`, `None` where it holds no staged state or
/// no node there.
async fn staged_node(instance: &Instance, path: &str) -> Option<Node> {
    let (_, staged, _) = State::deserialize_current_and_staged(instance.repository.clone())
        .await
        .expect("Failed to read the states");
    let staged = staged?;
    let link = staged
        .find_node_link(instance.repository.clone(), path)
        .await
        .ok()?;
    Some(
        staged
            .node(instance.repository.clone(), link.node)
            .await
            .expect("Failed to read the node"),
    )
}

/// Whether the instance's staged state holds a staged node at `path`.
async fn is_staged(instance: &Instance, path: &str) -> bool {
    staged_node(instance, path)
        .await
        .is_some_and(|node| node.is_staged())
}

/// Syncs the instance to `revision` keeping the changes it forwards.
async fn sync_forwarding(
    instance: &Instance,
    revision: lore_base::types::Hash,
) -> Result<(), sync::SyncError> {
    sync::sync_boxed(
        instance.repository.clone(),
        &instance.write_token,
        SyncOptions {
            revision: Some(revision.to_string()),
            forward_changes: true,
            ..Default::default()
        },
    )
    .await
}

/// A file staged as unchanged that the revision changes is refused, before anything is written:
/// the working tree, the current revision and the staged file stay as they were. One the revision
/// leaves alone is carried, staged against the revision synced to.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_refuses_a_staged_unchanged_file_the_revision_changes_and_carries_the_others() {
    run(
        "a_sync_refuses_a_staged_unchanged_file_the_revision_changes_and_carries_the_others",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("a.txt", "v2")], "Edit").await;
            stage_unchanged(&instance, "a.txt").await;
            stage_unchanged(&instance, "b.txt").await;
            let before = working_tree(&instance.path);

            let refused = sync_to(&instance, first).await;
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_local_modifications()),
                "{refused:?}"
            );
            assert_eq!(working_tree(&instance.path), before);
            assert_eq!(current(&instance).await, second);
            assert!(is_staged(&instance, "a.txt").await);

            // Without the file the revision changes, the sync goes through and carries the rest.
            let released = commit(&instance, "Nothing").await.expect("the release");
            assert_eq!(released, second);
            stage_unchanged(&instance, "b.txt").await;
            sync_to(&instance, first).await.expect("Failed to sync");
            assert_eq!(current(&instance).await, first);
            assert_eq!(
                std::fs::read_to_string(instance.path.join("a.txt")).expect("a.txt"),
                "a.txt"
            );
            assert!(is_staged(&instance, "b.txt").await);
            assert!(!is_staged(&instance, "a.txt").await);
        },
    )
    .await;
}

/// A file staged as added is refused where the revision adds it too, and not where it adds
/// another. Where the sync keeps the local changes, the same file is let through the refusal.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_refuses_a_staged_add_the_revision_adds() {
    run(
        "a_sync_refuses_a_staged_add_the_revision_adds",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("n.txt", "theirs")], "Add").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            write(&instance, "n.txt", "ours");
            stage(&instance, &instance.path.join("n.txt")).await;
            let refused = sync_to(&instance, second).await;
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_local_modifications()),
                "{refused:?}"
            );
            assert_eq!(current(&instance).await, first);
            assert_eq!(
                std::fs::read_to_string(instance.path.join("n.txt")).expect("n.txt"),
                "ours"
            );

            // Staged beside the addition rather than over it, the add is carried.
            std::fs::remove_file(instance.path.join("n.txt")).expect("remove");
            stage(&instance, &instance.path.join("n.txt")).await;
            write(&instance, "m.txt", "ours");
            stage(&instance, &instance.path.join("m.txt")).await;
            sync_to(&instance, second).await.expect("Failed to sync");
            assert_eq!(current(&instance).await, second);
            assert!(
                staged_node(&instance, "m.txt")
                    .await
                    .is_some_and(|node| node.is_staged_add())
            );
        },
    )
    .await;
}

/// A file staged as deleted is refused where the revision changes it, since realizing would
/// restore it, unless the sync keeps the local changes; where the revision leaves it alone the
/// delete is carried over.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_refuses_a_staged_delete_the_revision_changes() {
    run(
        "a_sync_refuses_a_staged_delete_the_revision_changes",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("a.txt", "v2")], "Edit").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            std::fs::remove_file(instance.path.join("a.txt")).expect("remove");
            stage(&instance, &instance.path.join("a.txt")).await;
            let refused = sync_to(&instance, second).await;
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_local_modifications()),
                "{refused:?}"
            );
            assert_eq!(current(&instance).await, first);

            sync_forwarding(&instance, second)
                .await
                .expect("The sync keeping the local changes");
            assert_eq!(current(&instance).await, second);
        },
    )
    .await;
}

/// A staged delete the revision leaves alone is carried over to the revision synced to.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_carries_a_staged_delete_the_revision_leaves_alone() {
    run(
        "a_sync_carries_a_staged_delete_the_revision_leaves_alone",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("a.txt", "v2")], "Edit").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            std::fs::remove_file(instance.path.join("b.txt")).expect("remove");
            stage(&instance, &instance.path.join("b.txt")).await;
            sync_to(&instance, second).await.expect("Failed to sync");
            assert_eq!(current(&instance).await, second);
            assert!(!instance.path.join("b.txt").exists());
            assert!(
                staged_node(&instance, "b.txt")
                    .await
                    .is_some_and(|node| node.is_staged_delete())
            );
        },
    )
    .await;
}

/// A staged move is refused where the revision changes its source.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_refuses_a_staged_move_the_revision_changes() {
    run(
        "a_sync_refuses_a_staged_move_the_revision_changes",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("a.txt", "v2")], "Edit").await;

            stage_move(&instance, "a.txt", "moved.txt").await;
            let refused = sync_to(&instance, first).await;
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_local_modifications()),
                "{refused:?}"
            );
            assert_eq!(current(&instance).await, second);
            assert!(instance.path.join("moved.txt").exists());
        },
    )
    .await;
}

/// A staged move of a file the revision leaves alone is carried over, staged as a move against the
/// revision synced to.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_carries_a_staged_move_the_revision_leaves_alone() {
    run(
        "a_sync_carries_a_staged_move_the_revision_leaves_alone",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            commit_edits(&instance, &[Edit::Write("a.txt", "v2")], "Edit").await;

            stage_move(&instance, "dir/c.txt", "dir/d.txt").await;
            sync_to(&instance, first).await.expect("Failed to sync");
            assert_eq!(current(&instance).await, first);
            assert!(
                staged_node(&instance, "dir/d.txt")
                    .await
                    .is_some_and(|node| node.is_staged_move())
            );
            assert!(instance.path.join("dir/d.txt").exists());
            assert!(!instance.path.join("dir/c.txt").exists());
        },
    )
    .await;
}

/// A commit that keeps the staged files that carry no change leaves them staged against the new
/// revision, beside the revision the other staged file makes; one that releases them leaves
/// nothing staged of them. A commit of nothing but such files makes no revision under either: one
/// that keeps them has nothing to commit, and one that releases them ends cleanly.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_keeps_or_releases_the_staged_unchanged_files() {
    run(
        "a_commit_keeps_or_releases_the_staged_unchanged_files",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let options = |unchanged| {
                let mut options = CommitOptions::new("Edit".to_string());
                options.unchanged = unchanged;
                options
            };
            let commit_with = async |unchanged, content| {
                write(&instance, "a.txt", content);
                stage(&instance, &instance.path.join("a.txt")).await;
                stage_unchanged(&instance, "b.txt").await;
                lore_revision::commit::commit_boxed(
                    instance.repository.clone(),
                    &instance.write_token,
                    options(unchanged),
                )
                .await
                .expect("The commit succeeds")
            };

            let kept = commit_with(CommitUnchanged::Keep, "edited").await;
            assert_ne!(kept, first);
            assert_eq!(current(&instance).await, kept);
            assert!(is_staged(&instance, "b.txt").await);
            assert!(!is_staged(&instance, "a.txt").await);

            // Nothing else is staged: a commit that keeps the file has nothing to commit, and the
            // file stays staged.
            let nothing = lore_revision::commit::commit_boxed(
                instance.repository.clone(),
                &instance.write_token,
                options(CommitUnchanged::Keep),
            )
            .await;
            assert!(
                nothing
                    .as_ref()
                    .is_err_and(|error| error.is_nothing_staged()),
                "{nothing:?}"
            );
            assert!(is_staged(&instance, "b.txt").await);

            // One that releases it ends cleanly, makes no revision, and leaves it unstaged.
            let nothing = lore_revision::commit::commit_boxed(
                instance.repository.clone(),
                &instance.write_token,
                options(CommitUnchanged::Release),
            )
            .await
            .expect("A commit of unchanged files alone ends cleanly");
            assert_eq!(nothing, kept);
            assert!(!is_staged(&instance, "b.txt").await);

            stage_unchanged(&instance, "b.txt").await;
            let released = commit_with(CommitUnchanged::Release, "edited again").await;
            assert_ne!(released, kept);
            assert!(!is_staged(&instance, "b.txt").await);
        },
    )
    .await;
}
