// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The locks staging takes and releases, against an in-memory lock service.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use lore_base::types::BranchId;
use lore_base::types::Context;
use lore_base::types::LockData;
use lore_base::types::LockResource;
use lore_revision::instance::InstanceId;
use lore_revision::lock::staging::UNKNOWN_OWNER;
use lore_revision::lock::staging::acquire_paths;
use lore_revision::lock::staging::held_by_caller;
use lore_revision::lock::staging::owned_by_caller;
use lore_revision::lock::staging::release_paths;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::RemoteState;
use lore_revision::repository::RepositoryContext;
use lore_transport::Lock;
use lore_transport::ProtocolError;

use crate::helper::in_memory;
use crate::helper::relative_path;
use crate::refusal::CachedConnection;
use crate::refusal::RefusingProtocol;
use crate::refusal::connected;

/// The identity the tests' execution context runs as.
pub(super) const CALLER: &str = "test-user";

/// A lock service that holds each lock in memory, with its owner, and records the calls made.
#[derive(Default)]
pub(super) struct FakeLocks {
    held: parking_lot::Mutex<BTreeMap<LockResource, String>>,
    calls: parking_lot::Mutex<Vec<&'static str>>,
    /// The number of the `lock` call that fails, counted from one, if any.
    failing_lock_call: parking_lot::Mutex<Option<usize>>,
    /// Whether the next `unlock` call fails, which clears it.
    failing_next_unlock: std::sync::atomic::AtomicBool,
    /// Whether every `query` call fails.
    failing_query: std::sync::atomic::AtomicBool,
    /// Whether an `unlock` batch naming a lock owned by `<unknown>` is refused with
    /// `LockNotOwned`, freeing nothing in it, as a server that trusts unsigned identities does.
    refusing_unknown: std::sync::atomic::AtomicBool,
    /// Locks an owner query lists whatever `held` holds for them, as the owner index of a store
    /// that is not yet consistent does, with the owner it lists them under.
    stale: parking_lot::Mutex<Vec<(LockResource, String)>>,
}

impl FakeLocks {
    pub(super) fn hold(&self, resource: LockResource, owner: &str) {
        self.held.lock().insert(resource, owner.to_string());
    }

    pub(super) fn holders(&self) -> Vec<(String, String)> {
        self.held
            .lock()
            .iter()
            .map(|(resource, owner)| (resource.description.clone(), owner.clone()))
            .collect()
    }

    /// Drops every lock, as a release made outside the stage would.
    pub(super) fn clear(&self) {
        self.held.lock().clear();
    }

    /// Fails the `lock` call numbered `call`, counted from one, with nothing taken by it.
    pub(super) fn fail_lock_call(&self, call: usize) {
        *self.failing_lock_call.lock() = Some(call);
    }

    /// Fails the next `unlock` call, which takes nothing, and answers the later ones.
    pub(super) fn fail_next_unlock(&self) {
        self.failing_next_unlock
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fails every `query` call.
    pub(super) fn fail_query(&self) {
        self.failing_query
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Makes an `unlock` batch that names a lock owned by `<unknown>` fail with `LockNotOwned`,
    /// freeing nothing in it.
    pub(super) fn refuse_unknown_owner(&self) {
        self.refusing_unknown
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Lists `resource` under `owner` in the answer to a query for that owner, whether or not
    /// `held` holds it, or holds it for that owner.
    pub(super) fn list_stale(&self, resource: LockResource, owner: &str) {
        self.stale.lock().push((resource, owner.to_string()));
    }

    pub(super) fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().clone()
    }
}

#[async_trait]
impl Lock for FakeLocks {
    async fn lock(
        &self,
        resources: &[LockResource],
        owner: Option<&str>,
    ) -> Result<Vec<LockData>, ProtocolError> {
        let call = {
            let mut calls = self.calls.lock();
            calls.push("lock");
            calls.iter().filter(|call| **call == "lock").count()
        };
        if *self.failing_lock_call.lock() == Some(call) {
            return Err(ProtocolError::internal("lock service failure"));
        }
        let owner = owner.unwrap_or(CALLER);
        let mut held = self.held.lock();
        let mut taken = Vec::new();
        for resource in resources {
            match held.get(resource) {
                Some(holder) if holder != owner => {
                    return Err(ProtocolError::internal("resource already locked"));
                }
                Some(_) => {}
                None => {
                    held.insert(resource.clone(), owner.to_string());
                    taken.push(LockData {
                        resource: resource.clone(),
                        owner: owner.to_string(),
                        locked_at: 0,
                    });
                }
            }
        }
        Ok(taken)
    }

    async fn query(
        &self,
        branch: Option<Context>,
        owner: Option<&str>,
        description: Option<&str>,
    ) -> Result<Vec<LockData>, ProtocolError> {
        self.calls.lock().push("query");
        if self.failing_query.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ProtocolError::internal("query failure"));
        }
        let (Some(branch), Some(owner), None) = (branch, owner, description) else {
            return Ok(Vec::new());
        };
        let mut listed = self
            .held
            .lock()
            .iter()
            .filter(|(resource, holder)| resource.branch == branch && holder.as_str() == owner)
            .map(|(resource, holder)| LockData {
                resource: resource.clone(),
                owner: holder.clone(),
                locked_at: 0,
            })
            .collect::<Vec<_>>();
        for (resource, listed_owner) in self.stale.lock().iter() {
            if resource.branch == branch
                && listed_owner == owner
                && !listed.iter().any(|lock| lock.resource == *resource)
            {
                listed.push(LockData {
                    resource: resource.clone(),
                    owner: listed_owner.clone(),
                    locked_at: 0,
                });
            }
        }
        Ok(listed)
    }

    async fn status(&self, resources: &[LockResource]) -> Result<Vec<LockData>, ProtocolError> {
        self.calls.lock().push("status");
        let held = self.held.lock();
        Ok(resources
            .iter()
            .filter_map(|resource| {
                held.get(resource).map(|owner| LockData {
                    resource: resource.clone(),
                    owner: owner.clone(),
                    locked_at: 0,
                })
            })
            .collect())
    }

    async fn unlock(&self, resources: &[LockResource]) -> Result<Vec<LockResource>, ProtocolError> {
        self.calls.lock().push("unlock");
        if self
            .failing_next_unlock
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(ProtocolError::internal("unlock failure"));
        }
        let mut held = self.held.lock();
        // A batch naming a lock that is gone frees nothing, which the gRPC client answers as an
        // empty list on NotFound.
        if resources
            .iter()
            .any(|resource| !held.contains_key(resource))
        {
            return Ok(Vec::new());
        }
        if self
            .refusing_unknown
            .load(std::sync::atomic::Ordering::SeqCst)
            && resources.iter().any(|resource| {
                held.get(resource)
                    .is_some_and(|owner| owner == UNKNOWN_OWNER)
            })
        {
            return Err(ProtocolError::internal(
                lore_base::error::LockNotOwned.to_string(),
            ));
        }
        Ok(resources
            .iter()
            .filter(|resource| held.remove(*resource).is_some())
            .cloned()
            .collect())
    }
}

/// A repository whose remote answers the lock service with `locks`.
pub(super) async fn locking_repository(
    locks: Arc<FakeLocks>,
) -> (Arc<RepositoryContext>, CachedConnection) {
    let id = RepositoryId::from(uuid::Uuid::now_v7());
    let remote = connected(Arc::new(RefusingProtocol::default().with_lock(locks)), id).await;
    let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
        .await
        .expect("in-memory stores should be creatable");
    let repository = Arc::new(
        RepositoryContext::new_with_state(
            None,
            immutable,
            mutable,
            id,
            InstanceId::default(),
            RemoteState::Connected(remote.0.clone()),
            Arc::default(),
            None,
        )
        .with_write_token(in_memory::token()),
    );
    (repository, remote)
}

pub(super) fn resource(branch: BranchId, path: &str) -> LockResource {
    lore_revision::lock::util::assemble_resource_for_path(path, branch)
}

#[test]
fn a_lock_owned_by_the_caller_or_by_the_unknown_owner_counts_as_the_callers() {
    assert!(owned_by_caller("alice", "alice"));
    assert!(owned_by_caller(UNKNOWN_OWNER, "alice"));
    assert!(owned_by_caller(UNKNOWN_OWNER, UNKNOWN_OWNER));
    assert!(!owned_by_caller("bob", "alice"));
}

/// Taking locks answers the paths newly taken, and a lock the caller holds is not taken again.
#[tokio::test]
async fn acquire_paths_answers_only_the_locks_it_took() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _remote) = locking_repository(locks.clone()).await;
        let branch = BranchId::default();
        locks.hold(resource(branch, "a.bin"), CALLER);

        let taken = acquire_paths(
            &repository,
            branch,
            &[relative_path("a.bin"), relative_path("b.bin")],
        )
        .await
        .expect("the locks are free or the caller's");

        assert_eq!(
            taken.iter().map(|path| path.as_str()).collect::<Vec<_>>(),
            vec!["b.bin"]
        );
    })
    .await;
}

/// Another user's lock fails the whole batch, and the batch leaves no lock of its own behind.
#[tokio::test]
async fn acquire_paths_fails_when_another_user_holds_a_lock() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _remote) = locking_repository(locks.clone()).await;
        let branch = BranchId::default();
        locks.hold(resource(branch, "b.bin"), "other");

        let taken = acquire_paths(
            &repository,
            branch,
            &[relative_path("a.bin"), relative_path("b.bin")],
        )
        .await;

        assert!(taken.is_err());
        assert_eq!(
            locks.holders(),
            vec![("b.bin".to_string(), "other".to_string())]
        );
    })
    .await;
}

/// No path makes no call at all.
#[tokio::test]
async fn acquire_and_release_of_no_path_make_no_lock_call() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _remote) = locking_repository(locks.clone()).await;

        assert!(
            acquire_paths(&repository, BranchId::default(), &[])
                .await
                .expect("nothing to take")
                .is_empty()
        );
        assert!(
            release_paths(&repository, BranchId::default(), &[])
                .await
                .expect("nothing to release")
                .is_empty()
        );
        assert!(locks.calls().is_empty());
    })
    .await;
}

/// A release lets go of the caller's locks, and leaves another user's alone.
#[tokio::test]
async fn release_paths_releases_only_the_callers_locks() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _remote) = locking_repository(locks.clone()).await;
        let branch = BranchId::default();
        locks.hold(resource(branch, "a.bin"), CALLER);
        locks.hold(resource(branch, "b.bin"), "other");
        locks.hold(resource(branch, "c.bin"), UNKNOWN_OWNER);

        let released = release_paths(
            &repository,
            branch,
            &[
                relative_path("a.bin"),
                relative_path("b.bin"),
                relative_path("c.bin"),
                relative_path("d.bin"),
            ],
        )
        .await
        .expect("the release succeeds");

        let mut released = released;
        released.sort();
        assert_eq!(released, vec!["a.bin".to_string(), "c.bin".to_string()]);
        assert_eq!(
            locks.holders(),
            vec![("b.bin".to_string(), "other".to_string())]
        );
    })
    .await;
}

/// The held locks can be thinned before they are released, as a path with an unpushed commit is.
#[tokio::test]
async fn held_locks_keep_the_paths_the_caller_retains() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _remote) = locking_repository(locks.clone()).await;
        let branch = BranchId::default();
        locks.hold(resource(branch, "a.bin"), CALLER);
        locks.hold(resource(branch, "b.bin"), CALLER);

        let mut held = held_by_caller(
            &repository,
            branch,
            &[relative_path("a.bin"), relative_path("b.bin")],
        )
        .await
        .expect("the status read succeeds");
        assert_eq!(held.len(), 2);
        held.retain_unless(&["a.bin".to_string()].into_iter().collect());
        assert_eq!(held.paths(), vec!["b.bin".to_string()]);
        held.release(&repository)
            .await
            .expect("the release succeeds");

        assert_eq!(
            locks.holders(),
            vec![("a.bin".to_string(), CALLER.to_string())]
        );
    })
    .await;
}

/// A batch that fails leaves none of the locks the other batches took: only the lock the caller
/// held before the call is left.
#[tokio::test]
async fn acquire_paths_releases_the_locks_of_the_batches_that_succeeded() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _remote) = locking_repository(locks.clone()).await;
        let branch = BranchId::default();
        locks.hold(resource(branch, "p000.bin"), CALLER);
        // More paths than a batch holds, so that the second batch fails after the first took its.
        let paths = (0..150)
            .map(|index| relative_path(&format!("p{index:03}.bin")))
            .collect::<Vec<_>>();
        locks.fail_lock_call(2);

        let taken = acquire_paths(&repository, branch, &paths).await;

        assert!(taken.is_err());
        assert_eq!(
            locks.holders(),
            vec![("p000.bin".to_string(), CALLER.to_string())]
        );
    })
    .await;
}

/// An unlock that fails is read again and sent once more with the locks that are still held.
#[tokio::test]
async fn a_failed_unlock_is_read_again_and_retried_once() {
    crate::helper::in_execution(async {
        let locks = Arc::new(FakeLocks::default());
        let (repository, _remote) = locking_repository(locks.clone()).await;
        let branch = BranchId::default();
        locks.hold(resource(branch, "a.bin"), CALLER);
        locks.fail_next_unlock();

        let released = release_paths(&repository, branch, &[relative_path("a.bin")])
            .await
            .expect("the retry succeeds");

        assert_eq!(released, vec!["a.bin".to_string()]);
        assert!(locks.holders().is_empty());
        let calls = locks.calls();
        assert_eq!(calls.iter().filter(|call| **call == "unlock").count(), 2);
    })
    .await;
}
