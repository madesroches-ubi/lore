// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The tasks alive at once while the new files of a revision are collected, read from the
//! runtime's process-wide count. A process of its own, as any other test's tasks would move the
//! count.
#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)] // Test fixture writes; not subject to repository write-token discipline.

    use std::sync::Arc;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::runtime::runtime;
    use lore_base::types::Address;
    use lore_base::types::Context;
    use lore_base::types::Hash;
    use lore_revision::lore::RepositoryId;
    use lore_revision::node::*;
    use lore_revision::state::State;
    use lore_revision::state::collect_new_fragments;
    use lore_revision::util::request_tracker::StoreRequestTracker;
    use lore_storage::hash::hash_string;

    include!("helper.rs");

    fn file_content(hash: u64) -> Address {
        Address {
            hash: Hash::from_u64(hash),
            context: Context::default(),
        }
    }

    fn file_node(name: &str, content: Address) -> Node {
        Node {
            flags: NodeFlags::File.bits(),
            mode: 0o644,
            size: 10,
            address: content,
            name_hash: hash_string(name),
            ..Default::default()
        }
    }

    /// A tracker's lookup limit above the collection's own default of 1,000 lets that many
    /// lookup tasks of the new files be alive at once, as a server configured for more
    /// concurrency asks. The test holds every permit until the tasks have piled up, as they do
    /// behind a slow store.
    #[tokio::test]
    async fn lets_the_lookup_limit_raise_its_tasks_alive() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let fixture =
                    test_repository_create(immutable_store, mutable_store, repository_id).await;
                let repository = fixture.repository.clone();
                let write_token = &fixture.write_token;

                const ADDED: u64 = 2000;
                const LIMIT: usize = 1500;

                let state_from = State::new();
                let signature_from = state_from
                    .serialize(repository.clone(), write_token)
                    .await
                    .expect("Failed to serialize from state");
                let state_to = State::deserialize(repository.clone(), signature_from)
                    .await
                    .expect("Failed to deserialize state");
                for index in 0..ADDED {
                    let name = format!("file-{index:04}");
                    state_to
                        .node_add(
                            repository.clone(),
                            ROOT_NODE,
                            file_node(&name, file_content(50_000 + index)),
                            &name,
                        )
                        .await
                        .expect("Failed to add a file");
                }
                let signature_to = state_to
                    .serialize(repository.clone(), write_token)
                    .await
                    .expect("Failed to serialize to state");
                let state_to = State::deserialize(repository.clone(), signature_to)
                    .await
                    .expect("Failed to deserialize state");

                // Above the 1,000 tasks and the few others a cap of 1,000 would allow.
                const MIN_ALIVE: usize = 1250;

                let tracker = Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(LIMIT).unwrap(),
                ));
                let mut held = Vec::with_capacity(LIMIT);
                for _ in 0..LIMIT {
                    held.push(tracker.track_lookup().await.expect("a lookup permit"));
                }
                let (fragments, piled_up) = futures::join!(
                    collect_new_fragments(
                        repository.clone(),
                        state_from.clone(),
                        state_to,
                        true,
                        tracker.clone(),
                    ),
                    async {
                        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                        let metrics = runtime().metrics();
                        let piled_up = loop {
                            if metrics.num_alive_tasks() > MIN_ALIVE {
                                break true;
                            }
                            if std::time::Instant::now() > deadline {
                                break false;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                        };
                        held.clear();
                        piled_up
                    }
                );
                fragments.expect("Failed to collect fragments");
                assert!(
                    piled_up,
                    "no more than {MIN_ALIVE} tasks were alive at once under a lookup limit of {LIMIT}"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// Collecting the new files of a revision that adds many keeps the tasks alive at once
    /// bounded, whatever the number of files, while the fragment lookups queue behind a
    /// tracker that allows one at a time: the lookups keep no more tasks than the tracker's
    /// limit. Every added file's content is collected.
    ///
    /// No content is in the store, so every file is collected.
    #[tokio::test]
    async fn bounds_its_tasks_for_many_added_files() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let fixture =
                    test_repository_create(immutable_store, mutable_store, repository_id).await;
                let repository = fixture.repository.clone();
                let write_token = &fixture.write_token;

                const OUTER: u64 = 10;
                const INNER: u64 = 20;
                const FILES: u64 = 100;
                const ADDED: u64 = OUTER * INNER * FILES;
                // The 210 directory walks, which end before the lookups start, the other
                // steps and the sampler, with headroom. The lookups' tasks, capped at the
                // tracker's limit of one, add almost none.
                const MAX_ALIVE_TASKS: usize = 500;

                let state_from = State::new();
                let signature_from = state_from
                    .serialize(repository.clone(), write_token)
                    .await
                    .expect("Failed to serialize from state");
                let state_to = State::deserialize(repository.clone(), signature_from)
                    .await
                    .expect("Failed to deserialize state");
                for outer in 0..OUTER {
                    let outer_name = format!("outer-{outer}");
                    let outer_node = state_to
                        .node_add(
                            repository.clone(),
                            ROOT_NODE,
                            Node {
                                name_hash: hash_string(&outer_name),
                                ..Default::default()
                            },
                            &outer_name,
                        )
                        .await
                        .expect("Failed to add a directory");
                    for inner in 0..INNER {
                        let inner_name = format!("inner-{inner}");
                        let inner_node = state_to
                            .node_add(
                                repository.clone(),
                                outer_node,
                                Node {
                                    name_hash: hash_string(&inner_name),
                                    ..Default::default()
                                },
                                &inner_name,
                            )
                            .await
                            .expect("Failed to add a directory");
                        for file in 0..FILES {
                            let name = format!("file-{file:03}");
                            let content = 10_000 + (outer * INNER + inner) * FILES + file;
                            state_to
                                .node_add(
                                    repository.clone(),
                                    inner_node,
                                    file_node(&name, file_content(content)),
                                    &name,
                                )
                                .await
                                .expect("Failed to add a file");
                        }
                    }
                }
                let signature_to = state_to
                    .serialize(repository.clone(), write_token)
                    .await
                    .expect("Failed to serialize to state");
                let state_to = State::deserialize(repository.clone(), signature_to)
                    .await
                    .expect("Failed to deserialize state");

                // The lookups queue behind a limit of one, so the tasks that wait for their
                // turn pile up as they do when a store answers slowly.
                let tracker = Arc::new(StoreRequestTracker::with_lookup_limit(
                    std::num::NonZeroUsize::new(1).unwrap(),
                ));
                let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                #[allow(clippy::disallowed_methods)]
                let sampler = tokio_util::task::AbortOnDropHandle::new(runtime().spawn({
                    let peak = peak.clone();
                    async move {
                        let metrics = runtime().metrics();
                        loop {
                            peak.fetch_max(
                                metrics.num_alive_tasks(),
                                std::sync::atomic::Ordering::Relaxed,
                            );
                            tokio::task::yield_now().await;
                        }
                    }
                }));

                let fragments = collect_new_fragments(
                    repository.clone(),
                    state_from.clone(),
                    state_to.clone(),
                    true,
                    tracker,
                )
                .await
                .expect("Failed to collect fragments");
                drop(sampler);

                let peak = peak.load(std::sync::atomic::Ordering::Relaxed);
                assert!(
                    peak < MAX_ALIVE_TASKS,
                    "{peak} tasks were alive at once while collecting {ADDED} added files"
                );
                let collected: std::collections::HashSet<Address> = fragments.into_iter().collect();
                for content in 0..ADDED {
                    assert!(
                        collected.contains(&file_content(10_000 + content)),
                        "Content {content} of an added file was not collected"
                    );
                }
            }))
            .await
            .expect("Test task failed");
    }
}
