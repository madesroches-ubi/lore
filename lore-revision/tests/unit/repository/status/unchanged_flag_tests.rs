// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What a status flags as unchanged: a staged file that carries no change.

use std::collections::BTreeMap;
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_revision::event::LoreEvent;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreEventCallback;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreString;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::status::StatusOptions;
use lore_revision::repository::status::status_boxed;
use lore_revision::stage::StageOptions;
use parking_lot::Mutex;

use crate::dirty_move_fixture::branch_metadata_recorded;
use crate::dirty_move_fixture::committed;
use crate::dirty_move_fixture::staged_moved;
use crate::dirty_move_fixture::with_instance;
use crate::helper::TestRepository;
use crate::helper::test_file_write;
use crate::helper::test_holding_context;

/// Whether each path a status of `instance`'s staged state reports is flagged unchanged, with
/// the last event of a path standing for it.
async fn unchanged_flags(instance: &TestRepository) -> BTreeMap<String, bool> {
    unchanged_flags_through(instance, instance.repository.clone()).await
}

/// [`unchanged_flags`] through `repository`, a context of `instance`'s repository.
async fn unchanged_flags_through(
    instance: &TestRepository,
    repository: Arc<RepositoryContext>,
) -> BTreeMap<String, bool> {
    branch_metadata_recorded(instance).await;
    let flags = Arc::new(Mutex::new(BTreeMap::new()));
    let seen = flags.clone();
    let callback: LoreEventCallback = Some(Box::new(move |event| {
        if let LoreEvent::RepositoryStatusFile(data) = event {
            seen.lock()
                .insert(data.path.as_str().to_string(), data.flag_unchanged != 0);
        }
    }));
    let execution = Arc::new(ExecutionContext::new_client_with_user_id(
        LoreGlobalArgs::default(),
        EventDispatcher::new(callback),
        "test-user".to_string(),
    ));
    LORE_CONTEXT
        .scope(
            execution.clone(),
            status_boxed(
                repository,
                None,
                StatusOptions {
                    staged: true,
                    scan: false,
                    check_dirty: false,
                    reset: false,
                    sync_point: false,
                    revision_only: false,
                    count: false,
                },
            ),
        )
        .await
        .expect("the status");
    execution.dispatcher.drain().await;
    std::mem::take(&mut *flags.lock())
}

/// The children of a directory staged as renamed in case alone keep their names and carry the
/// move, which covers them: a status never flags them unchanged, as a sync skips them as covered
/// by the move.
#[tokio::test]
async fn a_child_of_a_case_only_renamed_directory_is_not_flagged_unchanged() {
    with_instance(|instance| async move {
        committed(&instance, &["Dir/a.txt", "other.txt"]).await;
        staged_moved(&instance, "Dir", "dir").await;

        let flags = unchanged_flags(&instance).await;
        assert!(
            flags.get("dir/a.txt").is_some_and(|unchanged| !unchanged),
            "{flags:?}"
        );
    })
    .await;
}

/// A staged file the working tree holds as the revision does is flagged unchanged, and one the
/// working tree edited is not, through the OS provider and through one that holds its state.
#[tokio::test]
async fn a_staged_file_is_flagged_unchanged_through_either_provider() {
    with_instance(|instance| async move {
        committed(&instance, &["a.txt", "b.txt"]).await;
        stage_unchanged_and_edited(&instance).await;
        let (holding, _) = test_holding_context(&instance.repository);

        for flags in [
            unchanged_flags(&instance).await,
            unchanged_flags_through(&instance, holding).await,
        ] {
            assert_eq!(flags.get("a.txt"), Some(&true), "{flags:?}");
            assert_eq!(flags.get("b.txt"), Some(&false), "{flags:?}");
        }
    })
    .await;
}

/// A status decides the flag from the staged and the current nodes, without reading the working
/// tree: a file staged as unchanged and then edited on disk, with no dirty mark to say so, is
/// still flagged unchanged.
#[tokio::test]
async fn a_status_flags_unchanged_from_the_nodes_not_the_working_tree() {
    with_instance(|instance| async move {
        committed(&instance, &["a.txt", "b.txt"]).await;
        stage_unchanged_and_edited(&instance).await;
        test_file_write(&instance.path.join("a.txt"), b"edited after staging");

        let flags = unchanged_flags(&instance).await;
        assert_eq!(flags.get("a.txt"), Some(&true), "{flags:?}");
    })
    .await;
}

/// Stages `a.txt`, which the working tree holds as committed, as unchanged, and `b.txt`, which it
/// edits.
async fn stage_unchanged_and_edited(instance: &TestRepository) {
    test_file_write(&instance.path.join("b.txt"), b"edited");
    for path in ["a.txt", "b.txt"] {
        lore_revision::file::stage::stage(
            instance.repository.clone(),
            &instance.write_token,
            LoreArray::from_vec(vec![LoreString::from(&instance.path.join(path))]),
            StageOptions {
                scan: true,
                unchanged: true,
                ..Default::default()
            },
        )
        .await
        .expect("the stage");
    }
}
