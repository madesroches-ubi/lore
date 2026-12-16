// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_methods)] // Test fixtures edit the working tree directly.

//! A sync of an instance that holds staged changes: which it refuses before writing anything,
//! and which it carries over to the revision it syncs to. Also what a commit does with the staged
//! files that carry no change.

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::change::FileAction;
use lore_revision::commit::CommitOptions;
use lore_revision::commit::CommitUnchanged;
use lore_revision::file;
use lore_revision::filter::FilterMode;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreString;
use lore_revision::node::Node;
use lore_revision::node::ROOT_NODE;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::sync;
use lore_revision::revision::sync::SyncOptions;
use lore_revision::stage::StageOptions;
use lore_revision::state::State;
use lore_revision::state::diff_collect;
use lore_transport::test_util::ScopeAnswer;
use lore_transport::test_util::ScopeService;

use super::instance::Edit;
use super::instance::Instance;
use super::instance::commit;
use super::instance::commit_edits;
use super::instance::create_branch;
use super::instance::current;
use super::instance::exclude;
use super::instance::named;
use super::instance::node_at;
use super::instance::revision_state;
use super::instance::run;
use super::instance::stage;
use super::instance::start_merge;
use super::instance::switch_to;
use super::instance::sync_to;
use super::instance::working_tree;
use super::instance::write;
use super::merge_deletions::delta_entries;
use crate::helper::RepositoryContextCreationArgsExt;
use crate::helper::default_repository_creation_args;
use crate::helper::forced_execution;
use crate::helper::test_holding_context;
use crate::paged_remote::PagedRemote;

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

/// Whether the instance's staged state holds a node staged for the commit anywhere.
async fn has_staged_nodes(instance: &Instance) -> bool {
    let (_, staged, _) = State::deserialize_current_and_staged(instance.repository.clone())
        .await
        .expect("Failed to read the states");
    match staged {
        Some(staged) => staged
            .node_has_staged_children(instance.repository.clone(), ROOT_NODE)
            .await
            .expect("Failed to read the staged nodes"),
        None => false,
    }
}

/// Whether `revision` holds a node at `path`.
async fn holds_path(instance: &Instance, revision: Hash, path: &str) -> bool {
    revision_state(instance, revision)
        .await
        .find_node_link(instance.repository.clone(), path)
        .await
        .is_ok()
}

/// Whether the instance's staged state tracks the node at `path` as dirty.
async fn is_dirty(instance: &Instance, path: &str) -> bool {
    staged_node(instance, path)
        .await
        .is_some_and(|node| node.is_dirty())
}

/// Marks the file at `path` dirty, without staging it.
async fn mark_dirty(instance: &Instance, path: &str) {
    file::dirty::dirty(
        instance.repository.clone(),
        LoreArray::from_vec(vec![LoreString::from(instance.path.join(path).as_path())]),
    )
    .await
    .expect("Failed to mark the file dirty");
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
            // Still staged as unchanged: its staged content is the current revision's.
            let held = node_at(&instance, second, "a.txt").await;
            let staged = staged_node(&instance, "a.txt")
                .await
                .expect("The staged node");
            assert_eq!(staged.address.hash, held.address.hash);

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
            assert!(is_staged(&instance, "n.txt").await);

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
            assert!(!instance.path.join("a.txt").exists());
            assert!(
                staged_node(&instance, "a.txt")
                    .await
                    .is_some_and(|node| node.is_staged_delete())
            );

            sync_forwarding(&instance, second)
                .await
                .expect("The sync keeping the local changes");
            assert_eq!(current(&instance).await, second);
            assert!(!instance.path.join("a.txt").exists());
            assert!(
                staged_node(&instance, "a.txt")
                    .await
                    .is_some_and(|node| node.is_staged_delete())
            );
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
            assert_eq!(
                std::fs::read_to_string(instance.path.join("moved.txt")).expect("moved.txt"),
                "v2"
            );
            assert!(
                staged_node(&instance, "moved.txt")
                    .await
                    .is_some_and(|node| node.is_staged_move())
            );
            let (_, staged, _) = State::deserialize_current_and_staged(instance.repository.clone())
                .await
                .expect("Failed to read the states");
            let changes = diff_collect(
                instance.repository.clone(),
                revision_state(&instance, second).await,
                instance.repository.clone(),
                staged.expect("The staged state"),
                None,
                FilterMode::CHANGES,
            )
            .await
            .expect("Failed to diff the staged state");
            assert!(changes.iter().any(|change| {
                change.path().as_str() == "moved.txt"
                    && change
                        .move_source()
                        .is_some_and(|from| from.as_str() == "a.txt")
            }));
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

/// A file edited or added below a staged directory move stays staged through a sync, with the
/// content it was staged with: the carry restages the move first, then what lies below it.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_staged_changes_below_a_staged_directory_move() {
    run(
        "a_sync_keeps_staged_changes_below_a_staged_directory_move",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("b.txt", "v2")], "Edit").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            stage_move(&instance, "dir", "moved").await;
            write(&instance, "moved/c.txt", "edited");
            write(&instance, "moved/n.txt", "added");
            stage(&instance, &instance.path.join("moved/c.txt")).await;
            stage(&instance, &instance.path.join("moved/n.txt")).await;
            let edited = staged_node(&instance, "moved/c.txt")
                .await
                .expect("The edited file is staged")
                .address
                .hash;
            let added = staged_node(&instance, "moved/n.txt")
                .await
                .expect("The added file is staged")
                .address
                .hash;

            sync_to(&instance, second).await.expect("Failed to sync");
            assert_eq!(current(&instance).await, second);
            assert!(
                staged_node(&instance, "moved")
                    .await
                    .is_some_and(|node| node.is_staged())
            );
            for (path, hash) in [("moved/c.txt", edited), ("moved/n.txt", added)] {
                let node = staged_node(&instance, path)
                    .await
                    .unwrap_or_else(|| panic!("{path} lost"));
                assert!(node.is_staged(), "{path} is not staged");
                assert_eq!(node.address.hash, hash, "{path} lost its staged content");
            }
        },
    )
    .await;
}

/// A file deleted below a staged directory move stays staged as deleted through a sync: the carry
/// stages the delete after the move, as nothing else marks it.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_a_staged_delete_below_a_staged_directory_move() {
    run(
        "a_sync_keeps_a_staged_delete_below_a_staged_directory_move",
        &["a.txt", "b.txt", "dir/c.txt", "dir/d.txt"],
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("b.txt", "v2")], "Edit").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            stage_move(&instance, "dir", "moved").await;
            std::fs::remove_file(instance.path.join("moved/c.txt")).expect("remove");
            stage(&instance, &instance.path.join("moved/c.txt")).await;
            let deleted = staged_node(&instance, "moved/c.txt")
                .await
                .expect("The deleted file is held");
            assert!(deleted.is_deleted() && deleted.is_staged());

            sync_to(&instance, second).await.expect("Failed to sync");
            assert_eq!(current(&instance).await, second);
            assert!(!instance.path.join("moved/c.txt").exists());
            let node = staged_node(&instance, "moved/c.txt")
                .await
                .expect("The deleted file lost");
            assert!(
                node.is_deleted() && node.is_staged(),
                "The delete is not staged"
            );
            let sibling = staged_node(&instance, "moved/d.txt")
                .await
                .expect("The sibling is held");
            assert!(!sibling.is_deleted());
        },
    )
    .await;
}

/// A file below a staged directory move is staged as moved with it, which a stage of it as
/// unchanged leaves as it is: such a file stays staged as its siblings are through a sync, which
/// stages the move again, and the commit of the move takes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_a_file_staged_as_unchanged_below_a_staged_directory_move() {
    run(
        "a_sync_keeps_a_file_staged_as_unchanged_below_a_staged_directory_move",
        &["a.txt", "b.txt", "dir/c.txt", "dir/d.txt"],
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("b.txt", "v2")], "Edit").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            stage_move(&instance, "dir", "moved").await;
            let moved_with = staged_node(&instance, "moved/d.txt")
                .await
                .expect("The sibling is held")
                .flags;
            stage_unchanged(&instance, "moved/c.txt").await;
            let flags = async |path: &str| {
                staged_node(&instance, path)
                    .await
                    .unwrap_or_else(|| panic!("{path} lost"))
                    .flags
            };
            assert_eq!(flags("moved/c.txt").await, moved_with);
            assert!(is_staged(&instance, "moved/c.txt").await);

            sync_to(&instance, second).await.expect("Failed to sync");
            assert_eq!(current(&instance).await, second);
            assert_eq!(flags("moved/c.txt").await, moved_with);
            assert_eq!(flags("moved/d.txt").await, moved_with);

            let mut options = CommitOptions::new("Move".to_string());
            options.unchanged = CommitUnchanged::Keep;
            let moved = lore_revision::commit::commit_boxed(
                instance.repository.clone(),
                &instance.write_token,
                options,
            )
            .await
            .expect("The commit of the move");
            assert_ne!(moved, second);
            assert!(!has_staged_nodes(&instance).await);
            let committed = node_at(&instance, moved, "moved/c.txt").await;
            assert!(committed.is_file());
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

/// A file the view keeps out, which a forced stage took from a working tree holding it as
/// committed, carries no change: a commit of it alone that releases such files ends cleanly,
/// makes no revision, and leaves it unstaged, and one that keeps them beside an edit makes the
/// revision of the edit alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_stage_out_of_view_with_no_change_is_an_unchanged_file() {
    run(
        "a_forced_stage_out_of_view_with_no_change_is_an_unchanged_file",
        &TREE,
        |mut instance| async move {
            let first = current(&instance).await;
            exclude(&mut instance, "dir");
            let commit_with = async |unchanged| {
                write(&instance, "dir/c.txt", "dir/c.txt");
                LORE_CONTEXT
                    .scope(
                        forced_execution(),
                        file::stage::stage(
                            instance.repository.clone(),
                            &instance.write_token,
                            named(&instance, "dir/c.txt"),
                            Default::default(),
                        ),
                    )
                    .await
                    .expect("Failed to stage the file past the view");
                assert!(is_staged(&instance, "dir/c.txt").await);
                let mut options = CommitOptions::new("Commit".to_string());
                options.unchanged = unchanged;
                lore_revision::commit::commit_boxed(
                    instance.repository.clone(),
                    &instance.write_token,
                    options,
                )
                .await
            };

            let released = commit_with(CommitUnchanged::Release)
                .await
                .expect("A commit of an unchanged file alone ends cleanly");
            assert_eq!(released, first);
            assert!(!is_staged(&instance, "dir/c.txt").await);

            write(&instance, "a.txt", "edited");
            stage(&instance, &instance.path.join("a.txt")).await;
            let kept = commit_with(CommitUnchanged::Keep)
                .await
                .expect("The commit of the edit succeeds");
            assert_ne!(kept, first);
            let mut files: Vec<String> = delta_entries(&instance, kept)
                .await
                .into_iter()
                .filter(|(_, _, _, is_file)| *is_file)
                .map(|(_, path, _, _)| path)
                .collect();
            files.sort();
            assert_eq!(files, vec!["a.txt"]);
        },
    )
    .await;
}

/// A file staged as added that the revision adds too is kept by a sync that keeps the local
/// changes, still staged, with its local content.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeping_the_local_changes_keeps_a_staged_add_the_revision_adds() {
    run(
        "a_sync_keeping_the_local_changes_keeps_a_staged_add_the_revision_adds",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("n.txt", "theirs")], "Add").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            write(&instance, "n.txt", "ours");
            stage(&instance, &instance.path.join("n.txt")).await;
            sync_forwarding(&instance, second)
                .await
                .expect("The sync keeping the local changes");
            assert_eq!(current(&instance).await, second);
            assert_eq!(
                std::fs::read_to_string(instance.path.join("n.txt")).expect("n.txt"),
                "ours"
            );
            // The revision holds the file now, so it is staged as modified rather than added.
            let node = staged_node(&instance, "n.txt")
                .await
                .expect("The file is held");
            assert!(
                node.is_staged_modify() && !node.is_staged_add(),
                "flags {:#x}",
                node.flags
            );
        },
    )
    .await;
}

/// A directory staged as added is refused where the revision adds a file at its path, which
/// realizing could not create the directory over. Nothing is written by the refusal.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_refuses_a_staged_added_directory_the_revision_adds_a_file_at() {
    run(
        "a_sync_refuses_a_staged_added_directory_the_revision_adds_a_file_at",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let file_at =
                commit_edits(&instance, &[Edit::Write("d", "theirs")], "Add a file").await;
            sync_to(&instance, first).await.expect("Failed to sync");
            write(&instance, "d/x.txt", "ours");
            stage(&instance, &instance.path.join("d")).await;
            let before = working_tree(&instance.path);
            let refused = sync_to(&instance, file_at).await;
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_local_modifications()),
                "{refused:?}"
            );
            assert_eq!(current(&instance).await, first);
            assert_eq!(working_tree(&instance.path), before);
            assert!(is_staged(&instance, "d/x.txt").await);
        },
    )
    .await;
}

/// A commit that releases the staged files carrying no change, with other paths tracked as dirty
/// only, leaves those paths tracked and nothing staged, so that a sync is accepted after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_of_unchanged_files_keeps_the_dirty_only_paths() {
    run(
        "a_release_of_unchanged_files_keeps_the_dirty_only_paths",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("dir/c.txt", "v2")], "Edit").await;
            write(&instance, "b.txt", "dirty");
            mark_dirty(&instance, "b.txt").await;
            stage_unchanged(&instance, "a.txt").await;
            assert!(is_staged(&instance, "a.txt").await);

            let released = lore_revision::commit::commit_boxed(
                instance.repository.clone(),
                &instance.write_token,
                {
                    let mut options = CommitOptions::new("Nothing".to_string());
                    options.unchanged = CommitUnchanged::Release;
                    options
                },
            )
            .await
            .expect("A commit of unchanged files alone ends cleanly");
            assert_eq!(released, second);
            assert_eq!(current(&instance).await, second);
            assert!(!is_staged(&instance, "a.txt").await);
            assert!(is_dirty(&instance, "b.txt").await);
            assert!(!has_staged_nodes(&instance).await);

            sync_to(&instance, first)
                .await
                .expect("A sync is accepted with only dirty paths left");
            assert_eq!(current(&instance).await, first);
        },
    )
    .await;
}

/// A staged move whose destination the working tree no longer holds cannot be staged again once
/// the sync has realized the new revision: the sync still succeeds, leaves the move unstaged and
/// tracks its source as dirty, which nothing else holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_that_cannot_stage_a_carried_move_again_leaves_it_unstaged_and_dirty() {
    run(
        "a_sync_that_cannot_stage_a_carried_move_again_leaves_it_unstaged_and_dirty",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("b.txt", "v2")], "Edit").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            stage_move(&instance, "a.txt", "moved.txt").await;
            assert!(is_staged(&instance, "moved.txt").await);
            std::fs::remove_file(instance.path.join("moved.txt")).expect("remove");

            sync_to(&instance, second)
                .await
                .expect("The sync succeeds although the move cannot be staged again");
            assert_eq!(current(&instance).await, second);
            assert!(!is_staged(&instance, "moved.txt").await);
            assert!(!has_staged_nodes(&instance).await);
            assert!(is_dirty(&instance, "a.txt").await);
        },
    )
    .await;
}

/// Stages the file at `path`, which holds what the revision holds, as unchanged through
/// `repository`.
async fn stage_unchanged_through(
    repository: Arc<RepositoryContext>,
    instance: &Instance,
    path: &str,
) {
    file::stage::stage(
        repository,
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

/// A stage of unchanged files over a provider that holds its state stages them, as one over the OS
/// provider does: the file the diff leaves out is the one the stage takes.
#[tokio::test(flavor = "multi_thread")]
async fn a_stage_of_unchanged_files_over_a_holding_provider_stages_them() {
    run(
        "a_stage_of_unchanged_files_over_a_holding_provider_stages_them",
        &TREE,
        |instance| async move {
            let (holding, _) = test_holding_context(&instance.repository);
            stage_unchanged_through(holding, &instance, "a.txt").await;

            assert!(is_staged(&instance, "a.txt").await);
            assert!(!is_staged(&instance, "b.txt").await);
        },
    )
    .await;
}

/// A commit over a provider that holds its state that keeps the staged unchanged files leaves them
/// staged against the new revision, as one over the OS provider does.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_over_a_holding_provider_keeps_the_staged_unchanged_files() {
    run(
        "a_commit_over_a_holding_provider_keeps_the_staged_unchanged_files",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let (holding, _) = test_holding_context(&instance.repository);
            write(&instance, "a.txt", "edited");
            stage(&instance, &instance.path.join("a.txt")).await;
            stage_unchanged_through(holding.clone(), &instance, "b.txt").await;
            let mut options = CommitOptions::new("Edit".to_string());
            options.unchanged = CommitUnchanged::Keep;

            let kept = lore_revision::commit::commit_boxed(holding, &instance.write_token, options)
                .await
                .expect("The commit succeeds");

            assert_ne!(kept, first);
            assert_eq!(current(&instance).await, kept);
            assert!(is_staged(&instance, "b.txt").await);
            assert!(!is_staged(&instance, "a.txt").await);
        },
    )
    .await;
}

/// A sync over a provider that holds its state refuses, before it realizes anything, a file staged
/// as unchanged that the revision changes. The realize of such a provider needs a state-holding
/// operation the test seam does not give, so the carry is covered over the OS provider alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_over_a_holding_provider_refuses_a_staged_unchanged_file_the_revision_changes() {
    run(
        "a_sync_over_a_holding_provider_refuses_a_staged_unchanged_file_the_revision_changes",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("a.txt", "v2")], "Edit").await;
            let (holding, _) = test_holding_context(&instance.repository);
            stage_unchanged_through(holding.clone(), &instance, "a.txt").await;

            let refused = sync::sync_boxed(
                holding,
                &instance.write_token,
                SyncOptions {
                    revision: Some(first.to_string()),
                    ..Default::default()
                },
            )
            .await;

            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_local_modifications()),
                "{refused:?}"
            );
            assert_eq!(current(&instance).await, second);
            assert!(is_staged(&instance, "a.txt").await);
        },
    )
    .await;
}

/// `instance`'s repository, whose main branch the remote it holds answers as at `latest`.
fn with_remote_at(instance: &Instance, latest: Hash) -> Arc<RepositoryContext> {
    let repository = &instance.repository;
    let path = repository.require_path().expect("A repository on disk");
    let connection = lore_transport::Connection::detached_revision(
        Vec::new(),
        Ok(()),
        repository.id,
        Arc::new(PagedRemote::new(instance.main, latest)),
    )
    .with_repository(ScopeService::new(ScopeAnswer::Unimplemented));
    Arc::new(
        RepositoryContext::new(
            default_repository_creation_args(
                repository.immutable_store(),
                repository.mutable_store.clone(),
            )
            .with_path(path)
            .with_id(repository.id)
            .with_instance_id(repository.instance_id)
            .with_filter(repository.filter.clone())
            .with_remote(Ok(connection)),
        )
        .with_write_token(
            repository
                .try_write_token()
                .expect("A repository opened for writing")
                .share(),
        ),
    )
}

/// Commits `remote` and then, from the first revision again, `local`, both on the main branch,
/// and answers the repository whose remote holds the first as the latest: a sync of it merges them.
async fn diverged_from(
    instance: &Instance,
    remote: &[Edit],
    local: &[Edit],
) -> Arc<RepositoryContext> {
    let first = current(instance).await;
    let latest = commit_edits(instance, remote, "Remote").await;
    sync_to(instance, first).await.expect("Failed to sync");
    branch::store_latest(
        instance.repository.clone(),
        instance.main,
        latest,
        first,
        BranchLatestStatus::Divergent,
    )
    .await
    .expect("Failed to take the latest back to the first revision");
    commit_edits(instance, local, "Local").await;
    let mut metadata = lore_revision::metadata::Metadata::new();
    metadata
        .set_string("unmergeable", "")
        .expect("Failed to set the extension list");
    let hash = metadata
        .serialize(instance.repository.clone())
        .await
        .expect("Failed to store the repository metadata");
    lore_revision::repository::metadata_store_hash(instance.repository.clone(), hash)
        .await
        .expect("Failed to record the repository metadata");
    with_remote_at(instance, latest)
}

/// Syncs `repository` with the remote's latest, as a sync given no revision does, online: the
/// merge of diverged history reads the remote's latest.
async fn sync_latest(
    repository: Arc<RepositoryContext>,
    instance: &Instance,
) -> Result<(), sync::SyncError> {
    let execution = Arc::new(ExecutionContext::new_client(
        LoreGlobalArgs::default(),
        EventDispatcher::no_dispatch(),
    ));
    execution.set_user_id("operator@example.com").await;
    LORE_CONTEXT
        .scope(
            execution,
            sync::sync_boxed(repository, &instance.write_token, SyncOptions::default()),
        )
        .await
}

/// A sync of diverged history is not refused for a file staged as unchanged that the remote leaves
/// alone: the merge it runs commits, and the commit releases the file, which carries no change.
#[tokio::test(flavor = "multi_thread")]
async fn a_diverged_sync_carries_a_staged_unchanged_file_the_remote_leaves_alone() {
    run(
        "a_diverged_sync_carries_a_staged_unchanged_file_the_remote_leaves_alone",
        &TREE,
        |instance| async move {
            let repository = diverged_from(
                &instance,
                &[Edit::Write("b.txt", "remote")],
                &[Edit::Write("dir/c.txt", "local")],
            )
            .await;
            stage_unchanged(&instance, "a.txt").await;
            let local = current(&instance).await;

            sync_latest(repository, &instance)
                .await
                .expect("The diverged sync carries the staged file");

            assert_ne!(current(&instance).await, local, "the merge committed");
            assert_eq!(
                std::fs::read_to_string(instance.path.join("b.txt")).expect("b.txt"),
                "remote"
            );
            assert!(!has_staged_nodes(&instance).await);
        },
    )
    .await;
}

/// A sync of diverged history is refused, before it merges, where the remote changes a file staged
/// as unchanged, as a local modification, as a sync that merges nothing refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn a_diverged_sync_refuses_a_staged_unchanged_file_the_remote_changes() {
    run(
        "a_diverged_sync_refuses_a_staged_unchanged_file_the_remote_changes",
        &TREE,
        |instance| async move {
            let repository = diverged_from(
                &instance,
                &[Edit::Write("a.txt", "remote")],
                &[Edit::Write("dir/c.txt", "local")],
            )
            .await;
            stage_unchanged(&instance, "a.txt").await;
            let local = current(&instance).await;
            let before = working_tree(&instance.path);

            let refused = sync_latest(repository, &instance).await;

            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_local_modifications()),
                "{refused:?}"
            );
            assert_eq!(current(&instance).await, local);
            assert_eq!(working_tree(&instance.path), before);
            assert!(is_staged(&instance, "a.txt").await);
        },
    )
    .await;
}

/// A sync of diverged history is refused where any staged node is not a file staged as unchanged,
/// as a staged modification is.
#[tokio::test(flavor = "multi_thread")]
async fn a_diverged_sync_refuses_a_staged_modification() {
    run(
        "a_diverged_sync_refuses_a_staged_modification",
        &TREE,
        |instance| async move {
            let repository = diverged_from(
                &instance,
                &[Edit::Write("b.txt", "remote")],
                &[Edit::Write("dir/c.txt", "local")],
            )
            .await;
            write(&instance, "a.txt", "edited");
            stage(&instance, &instance.path.join("a.txt")).await;
            let local = current(&instance).await;

            let refused = sync_latest(repository, &instance).await;

            assert!(
                matches!(refused, Err(sync::SyncError::InvalidArguments(_))),
                "{refused:?}"
            );
            assert_eq!(current(&instance).await, local);
            assert!(is_staged(&instance, "a.txt").await);
        },
    )
    .await;
}

/// Runs a sync of `instance` to `revision` under an execution context with `globals`.
async fn sync_under(
    instance: &Instance,
    revision: Hash,
    options: SyncOptions,
    globals: LoreGlobalArgs,
) -> Result<(), sync::SyncError> {
    let execution = Arc::new(ExecutionContext::new_client(
        globals.set_offline(),
        EventDispatcher::no_dispatch(),
    ));
    execution.set_user_id("operator@example.com").await;
    let repository = instance.repository.clone();
    let token = instance.write_token.share();
    LORE_CONTEXT
        .scope(
            execution,
            sync::sync_boxed(
                repository,
                &token,
                SyncOptions {
                    revision: Some(revision.to_string()),
                    ..options
                },
            ),
        )
        .await
}

/// A file staged as unchanged is refused where the revision deletes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_refuses_a_staged_file_the_revision_deletes() {
    run(
        "a_sync_refuses_a_staged_file_the_revision_deletes",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Delete("a.txt")], "Delete").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            stage_unchanged(&instance, "a.txt").await;
            let refused = sync_to(&instance, second).await;
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_local_modifications()),
                "{refused:?}"
            );
            assert_eq!(current(&instance).await, first);
            assert!(instance.path.join("a.txt").exists());
            assert!(is_staged(&instance, "a.txt").await);
        },
    )
    .await;
}

/// A file staged with a mode change alone holds the content of the revision, which a sync
/// comparing content would delete along with the revision's deletion. It is refused.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_refuses_a_staged_mode_change_the_revision_deletes() {
    run(
        "a_sync_refuses_a_staged_mode_change_the_revision_deletes",
        &TREE,
        |instance| async move {
            use std::os::unix::fs::PermissionsExt;

            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Delete("a.txt")], "Delete").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            std::fs::set_permissions(
                instance.path.join("a.txt"),
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod");
            stage(&instance, &instance.path.join("a.txt")).await;
            assert!(is_staged(&instance, "a.txt").await);

            let refused = sync_to(&instance, second).await;
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_local_modifications()),
                "{refused:?}"
            );
            assert_eq!(current(&instance).await, first);
            assert!(instance.path.join("a.txt").exists());
            assert!(is_staged(&instance, "a.txt").await);
        },
    )
    .await;
}

/// A sync that changes the view, or that moves to another branch, is refused while anything is
/// staged, and leaves the staged file as it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_changing_the_view_or_the_branch_is_refused_while_a_file_is_staged() {
    run(
        "a_sync_changing_the_view_or_the_branch_is_refused_while_a_file_is_staged",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            create_branch(&instance, "feature").await;
            let feature = commit_edits(&instance, &[Edit::Write("b.txt", "feature")], "F").await;
            switch_to(&instance, lore_revision::branch::DEFAULT_DEFAULT_NAME).await;
            assert_eq!(current(&instance).await, first);
            stage_unchanged(&instance, "a.txt").await;

            let views = lore_base::test_util::TempDir::new("sync-staged-view-");
            let view = views.to_path_buf().join("view");
            std::fs::write(&view, b"").expect("write the view");
            let refused = sync_under(
                &instance,
                first,
                SyncOptions {
                    view: Some(view),
                    ..Default::default()
                },
                LoreGlobalArgs::default(),
            )
            .await;
            assert!(
                matches!(refused, Err(sync::SyncError::InvalidArguments(_))),
                "{refused:?}"
            );
            assert!(is_staged(&instance, "a.txt").await);

            let refused = sync_to(&instance, feature).await;
            assert!(
                matches!(refused, Err(sync::SyncError::InvalidArguments(_))),
                "{refused:?}"
            );
            assert_eq!(current(&instance).await, first);
            assert!(is_staged(&instance, "a.txt").await);
        },
    )
    .await;
}

/// A reset sync and a forced sync discard the staged state instead of refusing it.
#[tokio::test(flavor = "multi_thread")]
async fn a_reset_or_forced_sync_discards_the_staged_state() {
    run(
        "a_reset_or_forced_sync_discards_the_staged_state",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("b.txt", "v2")], "Edit").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            stage_unchanged(&instance, "a.txt").await;
            sync_under(
                &instance,
                second,
                SyncOptions {
                    reset: true,
                    ..Default::default()
                },
                LoreGlobalArgs::default(),
            )
            .await
            .expect("A reset sync");
            assert_eq!(current(&instance).await, second);
            assert!(!has_staged_nodes(&instance).await);

            sync_to(&instance, first).await.expect("Failed to sync");
            stage_unchanged(&instance, "a.txt").await;
            sync_under(
                &instance,
                second,
                SyncOptions::default(),
                LoreGlobalArgs {
                    force: 1,
                    ..Default::default()
                },
            )
            .await
            .expect("A forced sync");
            assert_eq!(current(&instance).await, second);
            assert!(!has_staged_nodes(&instance).await);
        },
    )
    .await;
}

/// A file staged with a change stays staged, with its local content, through a sync that keeps
/// the local changes where the revision changes its content.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeping_the_local_changes_keeps_a_staged_modification_the_revision_changes() {
    run(
        "a_sync_keeping_the_local_changes_keeps_a_staged_modification_the_revision_changes",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("a.txt", "theirs")], "Edit").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            write(&instance, "a.txt", "ours");
            stage(&instance, &instance.path.join("a.txt")).await;
            sync_forwarding(&instance, second)
                .await
                .expect("The sync keeping the local changes");
            assert_eq!(current(&instance).await, second);
            assert_eq!(
                std::fs::read_to_string(instance.path.join("a.txt")).expect("a.txt"),
                "ours"
            );
            assert!(is_staged(&instance, "a.txt").await);
        },
    )
    .await;
}

/// A release that commits nothing leaves the message and the keys it was given out of the next
/// commit, which carries its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_that_commits_nothing_leaves_its_message_and_keys_out_of_the_next_commit() {
    run(
        "a_release_that_commits_nothing_leaves_its_message_and_keys_out_of_the_next_commit",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let commit_keyed = async |message: &str, key: &str| {
                lore_revision::commit::commit_with_metadata_boxed(
                    instance.repository.clone(),
                    &instance.write_token,
                    CommitOptions::new(message.to_string()),
                    LoreArray::from_vec(vec![LoreString::from(key)]),
                    LoreArray::from_vec(vec![LoreString::from("value")]),
                    LoreArray::from_vec(vec![lore_revision::interface::LoreMetadataType::String]),
                )
                .await
            };

            // Dirty-only tracking keeps the staged state through the release.
            write(&instance, "b.txt", "dirty");
            mark_dirty(&instance, "b.txt").await;
            stage_unchanged(&instance, "a.txt").await;
            let released = commit_keyed("Nothing", "first_key")
                .await
                .expect("The release");
            assert_eq!(released, first);
            assert!(is_dirty(&instance, "b.txt").await);

            write(&instance, "dir/c.txt", "edited");
            stage(&instance, &instance.path.join("dir/c.txt")).await;
            let second = commit_keyed("Real", "second_key")
                .await
                .expect("The commit");
            assert_ne!(second, first);
            let state = revision_state(&instance, second).await;
            let metadata = lore_revision::metadata::Metadata::deserialize(
                instance.repository.clone(),
                state.metadata_hash(),
            )
            .await
            .expect("The metadata");
            assert_eq!(
                state
                    .revision_metadata(instance.repository.clone())
                    .await
                    .expect("The revision metadata")
                    .message,
                "Real"
            );
            assert!(
                metadata
                    .find_typed("second_key")
                    .expect("second_key")
                    .is_some()
            );
            assert!(
                metadata
                    .find_typed("first_key")
                    .expect("first_key")
                    .is_none()
            );
        },
    )
    .await;
}

/// A merge that fails before it stages anything leaves no carry behind: a later merge, aborted,
/// does not stage again a file unstaged since.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_merge_leaves_no_carry_for_a_later_abort() {
    run(
        "a_failed_merge_leaves_no_carry_for_a_later_abort",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            commit_edits(&instance, &[Edit::Write("b.txt", "feature")], "Feature").await;
            switch_to(&instance, lore_revision::branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("dir/c.txt", "main")], "Main").await;

            stage_unchanged(&instance, "a.txt").await;
            let failed = Box::pin(lore_revision::branch::merge::merge_start(
                instance.repository.clone(),
                &instance.write_token,
                lore_base::types::BranchId::from(uuid::Uuid::now_v7()),
                lore_revision::branch::merge::MergeStartOptions {
                    message: "Merge".to_string(),
                    link_messages: std::collections::HashMap::new(),
                    no_commit: true,
                    scope: lore_revision::branch::merge::MergeScope::MainOnly,
                    inherit_metadata: Default::default(),
                },
            ))
            .await;
            assert!(failed.is_err());
            assert!(is_staged(&instance, "a.txt").await);

            lore_revision::file::unstage::unstage(
                instance.repository.clone(),
                &instance.write_token,
                LoreArray::from_vec(vec![LoreString::from(
                    instance.path.join("a.txt").as_path(),
                )]),
                Default::default(),
            )
            .await
            .expect("Failed to unstage");
            assert!(!is_staged(&instance, "a.txt").await);

            start_merge(&instance, "feature", true)
                .await
                .expect("Failed to merge");
            lore_revision::branch::merge::branch_merge_abort(
                instance.repository.clone(),
                &instance.write_token,
                None,
                false,
            )
            .await
            .expect("Failed to abort the merge");
            assert!(!is_staged(&instance, "a.txt").await);
        },
    )
    .await;
}

/// Commits the merge, cherry-pick or revert the instance holds pending.
async fn commit_pending(instance: &Instance) -> Hash {
    lore_revision::commit::commit_boxed(
        instance.repository.clone(),
        &instance.write_token,
        CommitOptions::new("Finish".to_string()),
    )
    .await
    .expect("Failed to commit the pending change")
}

/// Branches `feature` off the current revision with an edit to `b.txt` and returns to the default
/// branch with an edit to `dir/c.txt`, answering the revision the feature branch holds.
async fn diverge(instance: &Instance) -> Hash {
    create_branch(instance, "feature").await;
    let feature = commit_edits(instance, &[Edit::Write("b.txt", "feature")], "Feature").await;
    switch_to(instance, lore_revision::branch::DEFAULT_DEFAULT_NAME).await;
    commit_edits(instance, &[Edit::Write("dir/c.txt", "main")], "Main").await;
    feature
}

/// A merge that commits, a cherry-pick and a revert each keep a file staged as unchanged staged
/// through the commit they make.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_a_cherry_pick_and_a_revert_carry_a_staged_unchanged_file_through_their_commit() {
    run(
        "a_merge_a_cherry_pick_and_a_revert_carry_a_staged_unchanged_file_through_their_commit",
        &TREE,
        |instance| async move {
            diverge(&instance).await;

            stage_unchanged(&instance, "a.txt").await;
            let before = current(&instance).await;
            let merged = start_merge(&instance, "feature", false)
                .await
                .expect("Failed to merge");
            assert_ne!(merged, before);
            assert_eq!(current(&instance).await, merged);
            assert!(is_staged(&instance, "a.txt").await);
            assert_eq!(
                std::fs::read_to_string(instance.path.join("b.txt")).expect("read"),
                "feature"
            );

            // Fresh unchanged file for each next operation.
            lore_revision::file::unstage::unstage(
                instance.repository.clone(),
                &instance.write_token,
                LoreArray::from_vec(vec![LoreString::from(
                    instance.path.join("a.txt").as_path(),
                )]),
                Default::default(),
            )
            .await
            .expect("Failed to unstage");
            stage_unchanged(&instance, "a.txt").await;
            let edited =
                commit_edits(&instance, &[Edit::Write("dir/c.txt", "again")], "Edit").await;
            stage_unchanged(&instance, "a.txt").await;
            let reverted = lore_revision::revision::revert::revert_boxed(
                instance.repository.clone(),
                &instance.write_token,
                edited,
                lore_revision::revision::revert::RevertOptions {
                    message: "Revert".to_string(),
                    no_commit: false,
                },
            )
            .await
            .expect("Failed to revert");
            assert_ne!(reverted, edited);
            assert!(is_staged(&instance, "a.txt").await);

            lore_revision::file::unstage::unstage(
                instance.repository.clone(),
                &instance.write_token,
                LoreArray::from_vec(vec![LoreString::from(
                    instance.path.join("a.txt").as_path(),
                )]),
                Default::default(),
            )
            .await
            .expect("Failed to unstage");
            switch_to(&instance, "feature").await;
            let picked_from =
                commit_edits(&instance, &[Edit::Write("b.txt", "pick")], "Pick").await;
            switch_to(&instance, lore_revision::branch::DEFAULT_DEFAULT_NAME).await;
            stage_unchanged(&instance, "a.txt").await;
            let picked = super::instance::cherry_pick(&instance, picked_from, "Picked").await;
            assert_eq!(current(&instance).await, picked);
            assert!(is_staged(&instance, "a.txt").await);
        },
    )
    .await;
}

/// A merge left pending leaves a staged unchanged file out of the staged state, until its commit
/// stages it again or its abort restores it.
#[tokio::test(flavor = "multi_thread")]
async fn a_pending_merge_holds_a_staged_unchanged_file_out_until_its_commit_or_abort() {
    run(
        "a_pending_merge_holds_a_staged_unchanged_file_out_until_its_commit_or_abort",
        &TREE,
        |instance| async move {
            diverge(&instance).await;
            stage_unchanged(&instance, "a.txt").await;

            start_merge(&instance, "feature", true)
                .await
                .expect("Failed to merge");
            assert!(!is_staged(&instance, "a.txt").await);
            lore_revision::branch::merge::branch_merge_abort(
                instance.repository.clone(),
                &instance.write_token,
                None,
                false,
            )
            .await
            .expect("Failed to abort the merge");
            assert!(is_staged(&instance, "a.txt").await);

            start_merge(&instance, "feature", true)
                .await
                .expect("Failed to merge");
            assert!(!is_staged(&instance, "a.txt").await);
            commit_pending(&instance).await;
            assert!(is_staged(&instance, "a.txt").await);
        },
    )
    .await;
}

/// A merge that stops on a conflict leaves a staged unchanged file out until its abort restores it.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_stopped_on_a_conflict_holds_a_staged_unchanged_file_out_until_its_abort() {
    run(
        "a_merge_stopped_on_a_conflict_holds_a_staged_unchanged_file_out_until_its_abort",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            commit_edits(&instance, &[Edit::Write("b.txt", "feature")], "Feature").await;
            switch_to(&instance, lore_revision::branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("b.txt", "main")], "Main").await;
            stage_unchanged(&instance, "a.txt").await;

            start_merge(&instance, "feature", false)
                .await
                .expect("Failed to start the merge");
            assert!(!is_staged(&instance, "a.txt").await);
            lore_revision::branch::merge::branch_merge_abort(
                instance.repository.clone(),
                &instance.write_token,
                None,
                false,
            )
            .await
            .expect("Failed to abort the merge");
            assert!(is_staged(&instance, "a.txt").await);
        },
    )
    .await;
}

/// A merge, a cherry-pick and a revert refuse another staged change, and leave the current
/// revision and the staged file as they were.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_a_cherry_pick_and_a_revert_refuse_another_staged_change() {
    run(
        "a_merge_a_cherry_pick_and_a_revert_refuse_another_staged_change",
        &TREE,
        |instance| async move {
            let feature = diverge(&instance).await;
            let before = current(&instance).await;
            write(&instance, "dir/c.txt", "edited");
            stage(&instance, &instance.path.join("dir/c.txt")).await;

            assert!(start_merge(&instance, "feature", false).await.is_err());
            assert!(
                super::instance::try_cherry_pick(&instance, feature, "Pick")
                    .await
                    .is_err()
            );
            let reverted = lore_revision::revision::revert::revert_boxed(
                instance.repository.clone(),
                &instance.write_token,
                feature,
                lore_revision::revision::revert::RevertOptions {
                    message: "Revert".to_string(),
                    no_commit: false,
                },
            )
            .await;
            assert!(reverted.is_err());
            assert_eq!(current(&instance).await, before);
            assert!(is_staged(&instance, "dir/c.txt").await);
        },
    )
    .await;
}

/// A cherry-pick and a revert run as a dry run leave a merge carry in place: a dry run stores no
/// carry, so it has none of its own to clear.
#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_cherry_pick_or_revert_leaves_the_carry() {
    run(
        "a_dry_run_cherry_pick_or_revert_leaves_the_carry",
        &TREE,
        |instance| async move {
            let feature = diverge(&instance).await;
            let current_revision = current(&instance).await;
            lore_revision::merge_carry::store(
                instance.repository.clone(),
                current_revision,
                feature,
                &[lore_revision::merge_carry::CarriedPath::dirty(
                    lore_revision::util::path::RelativePath::new_from_initial_path("a.txt")
                        .expect("relative path"),
                )],
            )
            .await
            .expect("Failed to store the carry");
            let dry_run = || {
                Arc::new(ExecutionContext::new_client_with_user_id(
                    LoreGlobalArgs {
                        dry_run: 1,
                        ..Default::default()
                    }
                    .set_offline(),
                    EventDispatcher::no_dispatch(),
                    "operator@example.com".to_string(),
                ))
            };

            let picked = LORE_CONTEXT
                .scope(
                    dry_run(),
                    super::instance::try_cherry_pick(&instance, feature, "Pick"),
                )
                .await;
            let reverted = LORE_CONTEXT
                .scope(
                    dry_run(),
                    lore_revision::revision::revert::revert_boxed(
                        instance.repository.clone(),
                        &instance.write_token,
                        feature,
                        lore_revision::revision::revert::RevertOptions {
                            message: "Revert".to_string(),
                            no_commit: false,
                        },
                    ),
                )
                .await;

            assert!(picked.is_ok(), "{picked:?}");
            assert!(reverted.is_ok(), "{reverted:?}");
            assert_eq!(current(&instance).await, current_revision);
            let carry = lore_revision::merge_carry::load(instance.repository.clone())
                .await
                .expect("Failed to read the carry");
            assert!(carry.is_some(), "a dry run cleared the carry");
        },
    )
    .await;
}

/// A copy `lore dirty copy` marked and a stage then staged is carried through a sync as the add
/// the stage makes of it: the staged state records no copy source, so the diff reports an add.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_carries_a_staged_dirty_copy_as_the_add_it_is_staged_as() {
    run(
        "a_sync_carries_a_staged_dirty_copy_as_the_add_it_is_staged_as",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            commit_edits(&instance, &[Edit::Write("b.txt", "v2")], "Edit").await;
            write(&instance, "copy.txt", "a.txt");
            file::dirty::dirty_copy(
                instance.repository.clone(),
                instance.path.join("a.txt").to_string_lossy().into_owned(),
                instance
                    .path
                    .join("copy.txt")
                    .to_string_lossy()
                    .into_owned(),
            )
            .await
            .expect("Failed to mark the copy");
            stage(&instance, &instance.path.join("copy.txt")).await;
            let staged = staged_node(&instance, "copy.txt")
                .await
                .expect("The copy is staged")
                .address
                .hash;

            sync_to(&instance, first).await.expect("Failed to sync");

            assert_eq!(current(&instance).await, first);
            let node = staged_node(&instance, "copy.txt")
                .await
                .expect("The copy is held");
            assert!(node.is_staged() && node.is_added(), "{:#b}", node.flags);
            assert_eq!(node.address.hash, staged);
        },
    )
    .await;
}

/// Stages the deletion of the directory at `path`, which the working tree then holds no more.
async fn stage_directory_delete(instance: &Instance, path: &str) {
    std::fs::remove_dir_all(instance.path.join(path)).expect("remove the directory");
    stage(instance, &instance.path.join(path)).await;
}

/// A sync whose carried paths cannot be staged again, once it has dropped the old staged anchor,
/// fails, and keeps what it can: the dirty carry as the staged anchor, on the revision synced to,
/// and the staged paths tracked as dirty, so that nothing staged is lost without a mark. The anchor
/// of the revision the working tree left is not put back.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_failing_to_stage_the_carried_paths_again_keeps_them_dirty() {
    run(
        "a_sync_failing_to_stage_the_carried_paths_again_keeps_them_dirty",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("dir/c.txt", "v2")], "Edit").await;
            sync_to(&instance, first).await.expect("Failed to sync");
            write(&instance, "a.txt", "edited");
            stage(&instance, &instance.path.join("a.txt")).await;
            write(&instance, "b.txt", "dirty");
            mark_dirty(&instance, "b.txt").await;

            let failed = {
                let _armed = lore_revision::test_util::fail_at(
                    instance.repository.id,
                    lore_revision::test_util::FailPoint::RestageCarried,
                );
                sync_to(&instance, second).await
            };
            assert!(failed.is_err(), "{failed:?}");
            assert_eq!(current(&instance).await, second);
            let (_, staged, _) = State::deserialize_current_and_staged(instance.repository.clone())
                .await
                .expect("Failed to read the states");
            let staged = staged.expect("The dirty carry is kept as the staged anchor");
            assert_eq!(staged.parent_self(), second);
            assert!(!has_staged_nodes(&instance).await);
            assert!(is_dirty(&instance, "a.txt").await);
            assert!(is_dirty(&instance, "b.txt").await);
            assert_eq!(
                std::fs::read_to_string(instance.path.join("a.txt")).expect("a.txt"),
                "edited"
            );
        },
    )
    .await;
}

/// A merge that fails, and whose clear of the merge carry it left fails as well, answers the
/// failure of the merge, as one whose clear succeeds does.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_merge_whose_carry_clear_fails_answers_the_merge_failure() {
    run(
        "a_failed_merge_whose_carry_clear_fails_answers_the_merge_failure",
        &TREE,
        |instance| async move {
            diverge(&instance).await;
            stage_unchanged(&instance, "a.txt").await;
            let merge_unknown_branch = || {
                Box::pin(lore_revision::branch::merge::merge_start(
                    instance.repository.clone(),
                    &instance.write_token,
                    lore_base::types::BranchId::from(uuid::Uuid::now_v7()),
                    lore_revision::branch::merge::MergeStartOptions {
                        message: "Merge".to_string(),
                        link_messages: std::collections::HashMap::new(),
                        no_commit: true,
                        scope: lore_revision::branch::merge::MergeScope::MainOnly,
                        inherit_metadata: Default::default(),
                    },
                ))
            };

            let cleared = merge_unknown_branch()
                .await
                .expect_err("A merge of an unknown branch fails");
            assert!(
                lore_revision::merge_carry::load(instance.repository.clone())
                    .await
                    .expect("Failed to load the carry")
                    .is_none()
            );

            let failed = {
                let _armed = lore_revision::test_util::fail_at(
                    instance.repository.id,
                    lore_revision::test_util::FailPoint::ClearMergeCarry,
                );
                merge_unknown_branch()
                    .await
                    .expect_err("A merge of an unknown branch fails")
            };
            assert!(
                lore_revision::merge_carry::load(instance.repository.clone())
                    .await
                    .expect("Failed to load the carry")
                    .is_some(),
                "The clear of the carry did not fail"
            );
            assert_eq!(
                std::mem::discriminant(&failed),
                std::mem::discriminant(&cleared),
                "{failed:?} is not {cleared:?}"
            );
            assert_eq!(failed.to_string(), cleared.to_string());
        },
    )
    .await;
}

/// A file staged with a change is refused where the revision deletes it, since realizing would
/// delete the edit. Where the sync keeps the local changes, the file stays with its edit, staged
/// as added, the revision holding it no more.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_refuses_a_staged_edit_the_revision_deletes_unless_it_keeps_the_local_changes() {
    run(
        "a_sync_refuses_a_staged_edit_the_revision_deletes_unless_it_keeps_the_local_changes",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Delete("a.txt")], "Delete").await;
            sync_to(&instance, first).await.expect("Failed to sync");
            write(&instance, "a.txt", "edited");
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
            assert_eq!(
                std::fs::read_to_string(instance.path.join("a.txt")).expect("a.txt"),
                "edited"
            );
            assert!(
                staged_node(&instance, "a.txt")
                    .await
                    .is_some_and(|node| node.is_staged_add())
            );
        },
    )
    .await;
}

/// A directory staged as added where the revision adds a file is kept by a sync that keeps the
/// local changes: the directory stays on disk with its files, staged as added in place of the
/// revision's file, and commits so.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeping_the_local_changes_keeps_a_staged_added_directory_the_revision_adds_a_file_at()
 {
    run(
        "a_sync_keeping_the_local_changes_keeps_a_staged_added_directory_the_revision_adds_a_file_at",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let file_at =
                commit_edits(&instance, &[Edit::Write("d", "theirs")], "Add a file").await;
            sync_to(&instance, first).await.expect("Failed to sync");
            write(&instance, "d/x.txt", "ours");
            stage(&instance, &instance.path.join("d")).await;

            sync_forwarding(&instance, file_at)
                .await
                .expect("The sync keeping the local changes");
            assert_eq!(current(&instance).await, file_at);
            assert_eq!(
                std::fs::read_to_string(instance.path.join("d/x.txt")).expect("d/x.txt"),
                "ours"
            );
            assert!(
                staged_node(&instance, "d")
                    .await
                    .is_some_and(|node| node.is_directory() && node.is_staged_add())
            );
            assert!(
                staged_node(&instance, "d/x.txt")
                    .await
                    .is_some_and(|node| node.is_file() && node.is_staged_add())
            );

            let committed = commit(&instance, "Directory").await.expect("The commit");
            assert!(node_at(&instance, committed, "d").await.is_directory());
            assert!(node_at(&instance, committed, "d/x.txt").await.is_file());
            assert!(!has_staged_nodes(&instance).await);
        },
    )
    .await;
}

/// A directory staged as deleted is carried through a sync the revision leaves it alone in, and
/// through one where the revision deletes a file below it, which the staged delete deletes too.
/// One where the revision changes a file below it is refused, as realizing would restore the
/// directory, unless the sync keeps the local changes, which keeps the directory staged as deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_carries_or_refuses_a_staged_directory_delete() {
    run(
        "a_sync_carries_or_refuses_a_staged_directory_delete",
        &["a.txt", "b.txt", "dir/c.txt", "dir/d.txt"],
        |instance| async move {
            let first = current(&instance).await;
            let alone = commit_edits(&instance, &[Edit::Write("a.txt", "v2")], "Edit").await;
            let deletes_below =
                commit_edits(&instance, &[Edit::Delete("dir/c.txt")], "Delete below").await;
            let edits_below =
                commit_edits(&instance, &[Edit::Write("dir/d.txt", "v3")], "Edit below").await;
            sync_to(&instance, first).await.expect("Failed to sync");
            stage_directory_delete(&instance, "dir").await;
            let staged_as_deleted = async || {
                staged_node(&instance, "dir")
                    .await
                    .is_some_and(|node| node.is_staged_delete())
            };
            assert!(staged_as_deleted().await);

            for revision in [alone, deletes_below] {
                sync_to(&instance, revision).await.expect("Failed to sync");
                assert_eq!(current(&instance).await, revision);
                assert!(!instance.path.join("dir").exists());
                assert!(staged_as_deleted().await, "The staged delete was lost");
            }

            let refused = sync_to(&instance, edits_below).await;
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_local_modifications()),
                "{refused:?}"
            );
            assert_eq!(current(&instance).await, deletes_below);
            assert!(staged_as_deleted().await);

            sync_forwarding(&instance, edits_below)
                .await
                .expect("The sync keeping the local changes");
            assert_eq!(current(&instance).await, edits_below);
            assert!(!instance.path.join("dir").exists());
            assert!(staged_as_deleted().await);
        },
    )
    .await;
}

/// The staged changes the instance holds against its current revision, as their paths, their
/// actions and the sources of their moves.
async fn staged_changes(instance: &Instance) -> Vec<(String, FileAction, Option<String>)> {
    let (current, staged, _) = State::deserialize_current_and_staged(instance.repository.clone())
        .await
        .expect("Failed to read the states");
    let changes = diff_collect(
        instance.repository.clone(),
        current,
        instance.repository.clone(),
        staged.expect("The staged state"),
        None,
        FilterMode::CHANGES,
    )
    .await
    .expect("Failed to diff the staged state");
    changes
        .iter()
        .filter(|change| change.flags.is_stage())
        .map(|change| {
            (
                change.path().as_str().to_owned(),
                change.action,
                change.move_source().map(|from| from.as_str().to_owned()),
            )
        })
        .collect()
}

/// Asserts that a sync of `instance` to `revision` is refused as a staged state the sync cannot
/// carry, and writes nothing: the current revision, the working tree and the staged changes stay as
/// they were.
async fn assert_refused_below_a_staged_directory_move(instance: &Instance, revision: Hash) {
    let at = current(instance).await;
    let before = working_tree(&instance.path);
    let staged = staged_changes(instance).await;
    let refused = sync_to(instance, revision).await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.is_invalid_arguments()),
        "{refused:?}"
    );
    assert_eq!(current(instance).await, at);
    assert_eq!(working_tree(&instance.path), before);
    assert_eq!(staged_changes(instance).await, staged);
}

/// A file renamed below a staged directory move keeps the node it held, which a carry of the
/// directory move would take for a file moved with it, and lose the rename: the sync refuses.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_refuses_a_rename_below_a_staged_directory_move() {
    run(
        "a_sync_refuses_a_rename_below_a_staged_directory_move",
        &["a.txt", "b.txt", "dir/c.txt", "dir/d.txt"],
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("b.txt", "v2")], "Edit").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            stage_move(&instance, "dir", "moved").await;
            stage_move(&instance, "moved/c.txt", "moved/e.txt").await;
            assert_refused_below_a_staged_directory_move(&instance, second).await;
        },
    )
    .await;
}

/// A file moved from elsewhere into a staged directory move is refused, as a rename below it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_refuses_a_move_into_a_staged_directory_move() {
    run(
        "a_sync_refuses_a_move_into_a_staged_directory_move",
        &["a.txt", "b.txt", "dir/c.txt", "dir/d.txt"],
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("b.txt", "v2")], "Edit").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            stage_move(&instance, "dir", "moved").await;
            stage_move(&instance, "a.txt", "moved/a.txt").await;
            assert_refused_below_a_staged_directory_move(&instance, second).await;
        },
    )
    .await;
}

/// A directory deleted below a staged directory move is refused, since a carry of the move would
/// bring the directory back.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_refuses_a_directory_delete_below_a_staged_directory_move() {
    run(
        "a_sync_refuses_a_directory_delete_below_a_staged_directory_move",
        &["a.txt", "b.txt", "dir/c.txt", "dir/sub/x.txt"],
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Write("b.txt", "v2")], "Edit").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            stage_move(&instance, "dir", "moved").await;
            stage_directory_delete(&instance, "moved/sub").await;
            assert_refused_below_a_staged_directory_move(&instance, second).await;
        },
    )
    .await;
}

/// A file staged as deleted that the revision moves away is refused, since realizing would write
/// its content at the destination of the move. A sync that keeps the local changes keeps the file
/// off the working tree and forwards the staged delete to the destination, which the next commit
/// deletes.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_refuses_a_staged_delete_the_revision_moves_away() {
    run(
        "a_sync_refuses_a_staged_delete_the_revision_moves_away",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Move("a.txt", "moved.txt")], "Move").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            std::fs::remove_file(instance.path.join("a.txt")).expect("remove");
            stage(&instance, &instance.path.join("a.txt")).await;
            let before = working_tree(&instance.path);
            let refused = sync_to(&instance, second).await;
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_local_modifications()),
                "{refused:?}"
            );
            assert_eq!(current(&instance).await, first);
            assert_eq!(working_tree(&instance.path), before);
            assert!(
                staged_node(&instance, "a.txt")
                    .await
                    .is_some_and(|node| node.is_staged_delete())
            );

            let kept = sync_forwarding(&instance, second).await;
            assert!(kept.is_ok(), "{kept:?}");
            assert_eq!(current(&instance).await, second);
            assert!(!instance.path.join("moved.txt").exists());
            assert!(!instance.path.join("a.txt").exists());
            assert!(
                staged_node(&instance, "moved.txt")
                    .await
                    .is_some_and(|node| node.is_file() && node.is_staged_delete())
            );

            assert!(holds_path(&instance, second, "moved.txt").await);
            let committed = commit(&instance, "Delete").await.expect("The commit");
            assert!(!holds_path(&instance, committed, "moved.txt").await);
            assert!(!has_staged_nodes(&instance).await);
        },
    )
    .await;
}

/// A directory staged as deleted that the revision moves away is refused, as a file is, and a sync
/// that keeps the local changes keeps it off the working tree and forwards the staged delete to the
/// destination, as it does a file's.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_refuses_a_staged_directory_delete_the_revision_moves_away() {
    run(
        "a_sync_refuses_a_staged_directory_delete_the_revision_moves_away",
        &["a.txt", "b.txt", "dir/c.txt", "dir/d.txt"],
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Move("dir", "moved")], "Move").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            stage_directory_delete(&instance, "dir").await;
            let before = working_tree(&instance.path);
            let refused = sync_to(&instance, second).await;
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_local_modifications()),
                "{refused:?}"
            );
            assert_eq!(current(&instance).await, first);
            assert_eq!(working_tree(&instance.path), before);
            assert!(
                staged_node(&instance, "dir")
                    .await
                    .is_some_and(|node| node.is_staged_delete())
            );

            let kept = sync_forwarding(&instance, second).await;
            assert!(kept.is_ok(), "{kept:?}");
            assert_eq!(current(&instance).await, second);
            assert!(!instance.path.join("moved").exists());
            assert!(!instance.path.join("dir").exists());
            assert!(
                staged_node(&instance, "moved")
                    .await
                    .is_some_and(|node| node.is_directory() && node.is_staged_delete())
            );

            assert!(holds_path(&instance, second, "moved").await);
            let committed = commit(&instance, "Delete").await.expect("The commit");
            assert!(!holds_path(&instance, committed, "moved").await);
            assert!(!holds_path(&instance, committed, "moved/c.txt").await);
            assert!(!has_staged_nodes(&instance).await);
        },
    )
    .await;
}

/// A file staged as deleted below a directory the revision moves is refused, as one the revision
/// moves alone is, and a sync that keeps the local changes stages the delete at the file's
/// destination, which the next commit deletes.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_forwards_a_staged_delete_below_a_directory_the_revision_moves() {
    run(
        "a_sync_forwards_a_staged_delete_below_a_directory_the_revision_moves",
        &["a.txt", "b.txt", "dir/c.txt", "dir/d.txt"],
        |instance| async move {
            let first = current(&instance).await;
            let second = commit_edits(&instance, &[Edit::Move("dir", "moved")], "Move").await;
            sync_to(&instance, first).await.expect("Failed to sync");

            std::fs::remove_file(instance.path.join("dir/c.txt")).expect("remove");
            stage(&instance, &instance.path.join("dir/c.txt")).await;
            let refused = sync_to(&instance, second).await;
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_local_modifications()),
                "{refused:?}"
            );

            let kept = sync_forwarding(&instance, second).await;
            assert!(kept.is_ok(), "{kept:?}");
            assert_eq!(current(&instance).await, second);
            assert!(!instance.path.join("moved/c.txt").exists());
            assert!(
                staged_node(&instance, "moved/c.txt")
                    .await
                    .is_some_and(|node| node.is_file() && node.is_staged_delete())
            );
            assert!(!is_staged(&instance, "moved/d.txt").await);

            let committed = commit(&instance, "Delete").await.expect("The commit");
            assert!(!holds_path(&instance, committed, "moved/c.txt").await);
            assert!(holds_path(&instance, committed, "moved/d.txt").await);
        },
    )
    .await;
}

/// A directory staged as added where the revision adds a directory too is merged with the
/// revision's: the sync writes the revision's files beside the staged ones, which stay staged as
/// added. A staged file the revision adds too meets the refusal of a staged add.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_merges_a_staged_added_directory_with_one_the_revision_adds() {
    run(
        "a_sync_merges_a_staged_added_directory_with_one_the_revision_adds",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let beside = commit_edits(&instance, &[Edit::Write("d/y.txt", "theirs")], "Add").await;
            let colliding =
                commit_edits(&instance, &[Edit::Write("d/x.txt", "theirs")], "Add").await;
            sync_to(&instance, first).await.expect("Failed to sync");
            write(&instance, "d/x.txt", "ours");
            stage(&instance, &instance.path.join("d")).await;

            let before = working_tree(&instance.path);
            let refused = sync_to(&instance, colliding).await;
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_local_modifications()),
                "{refused:?}"
            );
            assert_eq!(current(&instance).await, first);
            assert_eq!(working_tree(&instance.path), before);

            sync_to(&instance, beside).await.expect("Failed to sync");
            assert_eq!(current(&instance).await, beside);
            assert_eq!(
                std::fs::read_to_string(instance.path.join("d/y.txt")).expect("d/y.txt"),
                "theirs"
            );
            assert_eq!(
                std::fs::read_to_string(instance.path.join("d/x.txt")).expect("d/x.txt"),
                "ours"
            );
            assert!(
                staged_node(&instance, "d/x.txt")
                    .await
                    .is_some_and(|node| node.is_file() && node.is_staged_add())
            );
            assert!(!is_staged(&instance, "d/y.txt").await);
        },
    )
    .await;
}
