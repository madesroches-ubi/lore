// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What a status flags as unchanged: a staged file that carries no change.

use std::collections::BTreeMap;
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_revision::event::LoreEvent;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreEventCallback;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository::status::StatusOptions;
use lore_revision::repository::status::status_boxed;
use parking_lot::Mutex;

use crate::dirty_move_fixture::branch_metadata_recorded;
use crate::dirty_move_fixture::committed;
use crate::dirty_move_fixture::staged_moved;
use crate::dirty_move_fixture::with_instance;
use crate::helper::TestRepository;

/// Whether each path a status of `instance`'s staged state reports is flagged unchanged, with
/// the last event of a path standing for it.
async fn unchanged_flags(instance: &TestRepository) -> BTreeMap<String, bool> {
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
                instance.repository.clone(),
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
