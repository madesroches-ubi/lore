// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The locks staging takes and the locks releasing frees on the client.
//!
//! Staging a lockable file takes its lock: [`store_staged_anchor_locked`] stores a staged anchor
//! after taking the locks of what the staged state holds, so no file is staged without its lock.
//! The lock is released when the work is pushed or abandoned: a [`Release`] reads which of the
//! candidate paths the caller holds, before the change is persisted, and frees them after it.

use std::collections::HashMap;
use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use lore_base::lore_spawn;
use lore_base::types::LockData;
use lore_error_set::prelude::*;
use lore_transport::error::ProtocolError;
use tokio::task::JoinSet;

use crate::errors::*;
use crate::file::unmergeable::ExtensionList;
use crate::file::unmergeable::LoreUnmergeableSource;
use crate::file::unmergeable::unmergeability;
use crate::lock;
use crate::lock::file::acquire::AcquireError;
use crate::lock::file::release::ReleaseError;
use crate::lock::util::assemble_resource_for_path;
use crate::lock::util::fold_batch_results;
use crate::lock::util::lock_batch_size;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_error;
use crate::lore_info;
use crate::lore_warn;
use crate::node::Node;
use crate::node::NodeFlags;
use crate::node::NodeID;
use crate::node::NodeIDExt;
use crate::node::ROOT_NODE;
use crate::repository::RepositoryContext;
use crate::state::State;
use crate::state::StateError;
use crate::state::staged_carry::IncomingChange;
use crate::state::staged_carry::StagedKind;
use crate::state::staged_carry::StagedPath;
use crate::state::staged_carry::collect_staged_paths;
use crate::state::staged_carry::incoming_change;
use crate::state::staged_carry::moved_apart;
use crate::state::staged_carry::node_at;
use crate::util::path::RelativePath;

/// A file a command changes, with the node it has on each side.
#[derive(Clone, Debug)]
pub struct ChangedFile {
    /// The path, relative to the repository root.
    pub path: RelativePath,
    /// The file in the current revision.
    pub current: Option<Node>,
    /// The file in the staged state.
    pub staged: Option<Node>,
}

/// Where a path stands in a state.
enum Located {
    /// The state holds nothing at the path.
    Absent,
    /// The path is a link, or lies below one: its files belong to another repository.
    InLink,
    /// The files at or below the path, a single entry for a file.
    Files(Vec<(RelativePath, Node)>),
}

/// Where `path` stands in `state`, with the files at or below it the state itself holds.
///
/// A lookup that crosses a link finds a node the linked repository numbers, which names an
/// unrelated node of `state`, so the walk starts only from a node `state` numbers.
async fn locate_files(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    path: &RelativePath,
) -> Result<Located, StateError> {
    let found = match state.locate_node(repository.clone(), path.as_str()).await {
        Ok(found) => found,
        Err(error) if error.is_node_not_found() => return Ok(Located::Absent),
        Err(error) => return Err(error),
    };
    if found.crossed_link() {
        return Ok(Located::InLink);
    }
    let Some(id) = found.own_node().filter(NodeIDExt::is_valid_node_id) else {
        return Ok(Located::Absent);
    };
    let node = state.node(repository.clone(), id).await?;
    if node.is_link() {
        return Ok(Located::InLink);
    }
    if !node.is_directory() {
        return Ok(Located::Files(vec![(path.clone(), node)]));
    }
    let mut files = Vec::new();
    let mut pending = vec![(path.clone(), id)];
    while let Some((parent, parent_node)) = pending.pop() {
        for (child_id, child) in state
            .node_children_with_node(repository.clone(), parent_node)
            .await?
        {
            if child.is_link() {
                continue;
            }
            let name = state.node_name_ref(repository.clone(), child_id).await?;
            let child_path = parent.join(&*name);
            drop(name);
            if child.is_directory() {
                pending.push((child_path, child_id));
            } else {
                files.push((child_path, child));
            }
        }
    }
    Ok(Located::Files(files))
}

/// The files at or below `path` in `state`, a single entry for a file, none for a path the state
/// doesn't hold. A path at or below a link answers none, since a link's files belong to another
/// repository.
pub async fn files_at_or_below(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    path: &RelativePath,
) -> Result<Vec<(RelativePath, Node)>, StateError> {
    match locate_files(repository, state, path).await? {
        Located::Files(files) => Ok(files),
        Located::Absent | Located::InLink => Ok(Vec::new()),
    }
}

/// The state a lookup of the staged files reads, and how the files it finds are taken.
#[derive(Clone, Copy)]
enum Side {
    /// The files are those of the revision the stage is on.
    Current,
    /// The files are those of the staged state.
    Staged,
    /// Only the file at the path itself, of the staged state.
    StagedFile,
}

/// The files a staged state changes.
#[lore_macro::test_pub]
struct StagedFiles {
    files: Vec<ChangedFile>,
}

/// The files the staged state `staged` changes against the revision `current` it is staged on: a
/// file modified, added, deleted, or moved, both paths of a move included, and the files below a
/// directory added, deleted or moved. A file replaced by a move over a directory is included. A
/// change at or below a link adds no file.
#[lore_macro::test_pub]
async fn staged_files(
    repository: &Arc<RepositoryContext>,
    current: &Arc<State>,
    staged: &Arc<State>,
) -> Result<StagedFiles, StateError> {
    let staged_paths = collect_staged_paths(repository, staged, None).await?;
    pair_staged_files(
        repository,
        (current, staged),
        staged_paths,
        None,
        Vec::new(),
    )
    .await
}

/// A lookup of the files at or below a path, in a state.
type Lookup<'a> = (&'a Arc<State>, RelativePath, Side);

/// The files `staged_paths`, the changes `staged` holds against `current`, name, found in the
/// state each change reads them from and paired by path ([`staged_files`]).
///
/// With a `scope`, a lookup of a path outside it is skipped, which is the source of a move into
/// it, and `extra` lookups are made beside those of the changes.
async fn pair_staged_files(
    repository: &Arc<RepositoryContext>,
    (current, staged): (&Arc<State>, &Arc<State>),
    staged_paths: Vec<StagedPath>,
    scope: Option<&RelativePath>,
    extra: Vec<Lookup<'_>>,
) -> Result<StagedFiles, StateError> {
    let mut files: HashMap<String, ChangedFile> = HashMap::new();
    let mut add = |path: RelativePath, current: Option<Node>, staged: Option<Node>| {
        let entry = files
            .entry(path.as_str().to_string())
            .or_insert_with(|| ChangedFile {
                path,
                current: None,
                staged: None,
            });
        entry.current = entry.current.or(current);
        entry.staged = entry.staged.or(staged);
    };
    let mut lookups: Vec<Lookup<'_>> = Vec::new();
    for staged_path in staged_paths {
        let path = staged_path.path;
        match staged_path.kind {
            StagedKind::AddDirectory => {}
            StagedKind::Modify | StagedKind::Add => lookups.push((staged, path, Side::Staged)),
            StagedKind::Delete => lookups.push((current, path, Side::Current)),
            StagedKind::Move { from } => lookups.extend([
                (current, from, Side::Current),
                (staged, path.clone(), Side::Staged),
                (current, path, Side::Current),
            ]),
            StagedKind::Unsupported => lookups.push((staged, path, Side::StagedFile)),
        }
    }
    lookups.extend(extra);
    for (state, path, side) in lookups {
        if scope.is_some_and(|root| !root.covers_ignore_case(&path)) {
            continue;
        }
        match locate_files(repository, state, &path).await? {
            Located::Files(found) => {
                for (file, node) in found {
                    match side {
                        Side::Current => add(file, Some(node), None),
                        Side::Staged => add(file, None, Some(node)),
                        Side::StagedFile => {
                            if node.is_file() && file.as_lowercase_str() == path.as_lowercase_str()
                            {
                                add(file, None, Some(node));
                            }
                        }
                    }
                }
            }
            Located::InLink | Located::Absent => {}
        }
    }
    let mut files = files.into_values().collect::<Vec<_>>();
    for file in &mut files {
        // A node a stage adds or copies stands where `current` holds nothing: a node it replaced
        // there is a delete the diff reports, whose lookup has filled that side already.
        let new_at_path = file
            .staged
            .as_ref()
            .is_some_and(|node| node.is_staged_add() || node.is_staged_copy());
        if file.current.is_none() && !new_at_path {
            file.current = node_at(repository, current, &file.path).await?;
        }
        if file.staged.is_none() {
            file.staged = node_at(repository, staged, &file.path).await?;
        }
    }
    files.sort_by(|left, right| left.path.as_str().cmp(right.path.as_str()));
    Ok(StagedFiles { files })
}

/// A node of the root repository's staged state that a command changed, as the lock step reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Touched {
    /// A file, or a node changed alone, staged, deleted or moved.
    Node(NodeID),
    /// A directory moved, or deleted alone, with everything below it, which the command marked by
    /// ID.
    Subtree(NodeID),
}

/// The nodes of the root repository's staged state that a command changed, for the lock step to
/// read in place of listing the staged state.
///
/// A staging path records each node it stages, deletes or moves as it does so, from any task it
/// spawns. Only the nodes of the repository the record is for are kept: a change inside a link is
/// noted by [`Self::linked`] alone, since a link's files belong to another repository and take no
/// lock, and one inside a layer is not noted. The memory held is that of the nodes the command
/// touched.
#[derive(Debug)]
pub struct TouchedNodes {
    repository: RepositoryId,
    nodes: parking_lot::Mutex<Vec<Touched>>,
    linked: AtomicBool,
}

impl TouchedNodes {
    /// An empty record for the staged state of `repository`.
    pub fn new(repository: RepositoryId) -> Self {
        Self {
            repository,
            nodes: parking_lot::Mutex::new(Vec::new()),
            linked: AtomicBool::new(false),
        }
    }

    /// Records that the command changed the node `id` alone, of the state `repository` reads.
    pub fn node(&self, repository: &RepositoryContext, id: NodeID) {
        self.record(repository, Touched::Node(id));
    }

    /// Records that the command changed the directory `id` and everything below it, of the state
    /// of the state `repository` reads.
    pub fn subtree(&self, repository: &RepositoryContext, id: NodeID) {
        self.record(repository, Touched::Subtree(id));
    }

    /// Records that the command changed something inside a link.
    pub fn linked(&self) {
        self.linked.store(true, Ordering::Relaxed);
    }

    /// Keeps `touched` where it is a node of the state of the repository the record is for. A
    /// layer's nodes are numbered by the layer's own state, whose staged state takes no lock.
    fn record(&self, repository: &RepositoryContext, touched: Touched) {
        if repository.is_layer() {
            return;
        }
        if repository.id == self.repository {
            self.nodes.lock().push(touched);
        } else {
            self.linked();
        }
    }

    /// Whether the command changed something inside a link.
    pub fn is_linked(&self) -> bool {
        self.linked.load(Ordering::Relaxed)
    }

    /// Whether nothing was recorded.
    pub fn is_empty(&self) -> bool {
        !self.is_linked() && self.nodes.lock().is_empty()
    }

    /// The nodes recorded so far, each once.
    fn recorded(&self) -> Vec<Touched> {
        let mut seen = HashSet::new();
        self.nodes
            .lock()
            .iter()
            .copied()
            .filter(|touched| seen.insert(*touched))
            .collect()
    }
}

/// Adds the file at `path` to `files`, merged by path as spelled, as a lock resource is keyed: a
/// case-only rename keeps both spellings, so a lock on the old one is asked for. Where two records
/// name a path, each side keeps the first node a record gives it, but for a staged node that
/// deletes the file, which a node staged there in its place replaces.
fn merge_file(
    files: &mut HashMap<String, ChangedFile>,
    path: RelativePath,
    current: Option<Node>,
    staged: Option<Node>,
) {
    let entry = files
        .entry(path.as_str().to_string())
        .or_insert_with(|| ChangedFile {
            path,
            current: None,
            staged: None,
        });
    entry.current = entry.current.or(current);
    entry.staged = match (entry.staged, staged) {
        (Some(held), Some(new)) if held.is_staged_delete() && !new.is_staged_delete() => Some(new),
        (held, new) => held.or(new),
    };
}

/// Adds the file `node`, which the staged state `staged` numbers `id` and holds at `path`, to
/// `files`: on its staged path, and on the path the revision `current` holds it at where that
/// differs, as a move leaves it. A node staged as added or copied has none there: its slot may be
/// one a node of `current` held before.
async fn add_touched_file(
    repository: &Arc<RepositoryContext>,
    (current, staged): (&Arc<State>, &Arc<State>),
    files: &mut HashMap<String, ChangedFile>,
    (id, node): (NodeID, Node),
    path: RelativePath,
) -> Result<(), StateError> {
    let mut before = None;
    if !node.is_added() && !node.is_staged_copy() {
        let mut name = String::new();
        let place = staged
            .base_place_below(
                repository,
                (staged.committed_revision(), id, ROOT_NODE),
                (
                    NodeFlags::from_bits_retain(node.flags),
                    node.address.context,
                ),
                &mut name,
            )
            .await?;
        if let Some((_, current_path)) = place {
            before = Some((current_path, current.node(repository.clone(), id).await?));
        }
    }
    match before {
        Some((current_path, held)) if current_path.as_str() != path.as_str() => {
            merge_file(files, current_path, Some(held), None);
            merge_file(files, path, None, Some(node));
        }
        before => merge_file(files, path, before.map(|(_, held)| held), Some(node)),
    }
    Ok(())
}

/// The files the nodes `touched` name, which the staged state `staged` holds, on each side of
/// their change against `current`: a file staged, deleted or moved, both paths of a move included,
/// and the files below a directory moved with all of it.
///
/// A [`Touched::Node`] that carries no staged change names nothing, as does a directory, a link
/// and a node discarded. The files below a [`Touched::Subtree`] are all named, whatever their own
/// flags: a child of a moved directory keeps its own flags and still changes path.
async fn touched_files(
    repository: &Arc<RepositoryContext>,
    states: (&Arc<State>, &Arc<State>),
    touched: &[Touched],
) -> Result<Vec<ChangedFile>, StateError> {
    let (_, staged) = states;
    let mut files = HashMap::new();
    for record in touched {
        match *record {
            Touched::Node(id) => {
                let node = staged.node(repository.clone(), id).await?;
                if !node.is_file() || node.is_discarded() || !node.is_staged() {
                    continue;
                }
                if let Some(path) = staged
                    .node_path_below(repository.clone(), id, ROOT_NODE)
                    .await?
                {
                    add_touched_file(repository, states, &mut files, (id, node), path).await?;
                }
            }
            Touched::Subtree(id) => {
                let Some(path) = staged
                    .node_path_below(repository.clone(), id, ROOT_NODE)
                    .await?
                else {
                    continue;
                };
                let mut pending = vec![(path, id)];
                while let Some((parent, parent_id)) = pending.pop() {
                    for (child_id, child) in staged
                        .node_children_with_node(repository.clone(), parent_id)
                        .await?
                    {
                        if child.is_link() || child.is_discarded() {
                            continue;
                        }
                        let name = staged.node_name_ref(repository.clone(), child_id).await?;
                        let child_path = parent.join(&*name);
                        drop(name);
                        if child.is_directory() {
                            pending.push((child_path, child_id));
                        } else {
                            add_touched_file(
                                repository,
                                states,
                                &mut files,
                                (child_id, child),
                                child_path,
                            )
                            .await?;
                        }
                    }
                }
            }
        }
    }
    let mut files = files.into_values().collect::<Vec<_>>();
    files.sort_by(|left, right| left.path.as_str().cmp(right.path.as_str()));
    Ok(files)
}

/// The files the command that records `touched` changed, which the staged state `staged` holds,
/// on each side of their change against `current` ([`touched_files`]).
async fn changed_files_of(
    repository: &Arc<RepositoryContext>,
    states: (&Arc<State>, &Arc<State>),
    touched: &TouchedNodes,
) -> Result<Vec<ChangedFile>, StateError> {
    touched_files(repository, states, &touched.recorded()).await
}

/// Whether the repository config names a remote, which a context that is offline anyway
/// (`--offline`) still does, unlike a repository that has none.
fn remote_configured(repository: &RepositoryContext) -> bool {
    repository
        .require_path()
        .ok()
        .and_then(|path| crate::repository::repository_remote(path.to_string_lossy()).ok())
        .is_some_and(|url| !url.is_empty())
}

/// Whether the repository can hold no lock: it is offline with no remote configured, so no lock
/// service exists to ask. `--offline` with a remote configured is not that case.
pub fn holds_no_locks(repository: &RepositoryContext) -> bool {
    repository.is_offline() && !remote_configured(repository)
}

/// The error for a lock service that `error` says can't be used, where `what` is what needed it:
/// a refusal that names the path and the way out where the command is offline, and the cause where
/// the server can't be reached. Any other failure keeps its own kind, with `context`.
fn unusable_remote<Target>(error: ProtocolError, what: &str, context: &str) -> Target
where
    Target: ErrorSet + From<NotConnected>,
{
    if error.is_no_remote() {
        return NotConnected {
            reason: format!("{what} needs the server: run the command without --offline"),
        }
        .into();
    }
    if error.is_disconnected() {
        return NotConnected {
            reason: format!("{what} needs the server, which can't be reached: {error}"),
        }
        .into();
    }
    let Err(error) = Err::<Infallible, _>(error).forward_any::<Target>(context);
    error
}

/// What the batches of one acquire answered.
struct Batches {
    /// The locks the successful batches took. The server omits a lock the caller already owns.
    locks: Vec<LockData>,
    /// How many batches failed.
    failed: usize,
    /// How many batches were sent.
    total: usize,
    /// The error of one failing batch.
    first_error: Option<AcquireError>,
}

/// Sends `resources` to the lock service of the remote in batches of the size the server allows,
/// in parallel, and collects what each batch answered.
async fn lock_resources(
    repository: &Arc<RepositoryContext>,
    remote: &Arc<lore_transport::connection::Connection>,
    resources: Vec<lock::LockResource>,
) -> Result<Batches, AcquireError> {
    let batch_iterator = resources.chunks(lock_batch_size(&remote.environment));
    let total = batch_iterator.len();

    let mut batches: JoinSet<Result<Vec<LockData>, AcquireError>> = JoinSet::new();
    let mut batches_results = Vec::with_capacity(total);
    for batch_resources in batch_iterator {
        let batch_resources = batch_resources.to_vec();
        let remote = remote.clone();
        let repository_id = repository.id;
        lore_spawn!(batches, async move {
            let response = remote
                .lock(repository_id)
                .await
                .forward_with::<AcquireError, _>(|| {
                    format!("Failed to connect to remote {}", remote.remote_url())
                })?
                .lock(&batch_resources, None)
                .await
                .forward::<AcquireError>("Failed to acquire the lock")?;

            Ok(response)
        });
    }

    let mut task_error: Result<(), AcquireError> = Ok(());
    while let Some(task_result) = batches.join_next().await {
        if let Ok(result) = task_result {
            batches_results.push(result);
        } else {
            task_error = Err(AcquireError::internal("Failed executing batch task"));
        }
    }
    task_error?;

    let (locks, num_batch_success, first_error) =
        fold_batch_results(batches_results, resources.len());
    Ok(Batches {
        locks,
        failed: total - num_batch_success,
        total,
        first_error,
    })
}

/// Releases the `locks` an acquire took before one of its batches failed, which are the locks the
/// caller did not hold already. A failure to release them is logged beside the failure that caused
/// it.
async fn release_taken(repository: &Arc<RepositoryContext>, locks: &[LockData]) {
    if locks.is_empty() {
        return;
    }
    let remote = match repository.remote().await {
        Ok(remote) => remote,
        Err(error) => {
            lore_warn!("Failed to release the locks taken before the failure: {error}");
            return;
        }
    };
    let resources = locks
        .iter()
        .map(|lock| lock.resource.clone())
        .collect::<Vec<_>>();
    for batch in resources.chunks(lock_batch_size(&remote.environment)) {
        let result = match remote.lock(repository.id).await {
            Ok(service) => service.unlock(batch).await,
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            lore_warn!("Failed to release the locks taken before the failure: {error}");
        }
    }
}

/// Acquires the locks on `paths`, relative to the repository root, on `branch`, without looking
/// the paths up in a tree, so a path the tree doesn't hold yet, such as a file being added, is
/// locked too.
///
/// Answers the paths whose lock the call took, which leaves out those the caller already held.
/// Where a batch fails, the locks the other batches took are released again, and the error of the
/// failing batch is returned. Takes no lock under a dry run.
pub async fn acquire_paths(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    paths: &[RelativePath],
) -> Result<Vec<RelativePath>, AcquireError> {
    let resources = paths
        .iter()
        .map(|path| assemble_resource_for_path(path.as_str(), branch))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if resources.is_empty() || execution_context().globals().dry_run() {
        return Ok(Vec::new());
    }
    let remote = match repository.remote().await {
        Ok(remote) => remote,
        Err(error) => {
            let what = format!("{} is unmergeable, and taking its lock", paths[0].as_str());
            return Err(unusable_remote(error, &what, "Unable to acquire lock"));
        }
    };
    let Batches {
        locks,
        failed,
        total,
        first_error,
    } = lock_resources(repository, &remote, resources).await?;
    if failed > 0 {
        lore_error!("Failed to lock-acquire {failed} batch(es) out of {total}");
        release_taken(repository, &locks).await;
        return Err(
            first_error.unwrap_or_else(|| AcquireError::internal("Failed to acquire the lock"))
        );
    }
    locks
        .iter()
        .map(|lock| RelativePath::new_from_initial_path(lock.resource.description.as_str()))
        .collect::<Result<Vec<_>, _>>()
        .forward_with::<AcquireError, _>(|| "Invalid path in a taken lock".to_string())
}

/// The owner a server with no authentication records for every caller.
pub const UNKNOWN_OWNER: &str = "<unknown>";

/// The identity the caller's locks are recorded under: the execution context's user, else the
/// connection's identity, else [`UNKNOWN_OWNER`].
pub async fn caller_identity(remote: &lore_transport::connection::Connection) -> String {
    let user_id = execution_context().user_id().await;
    if !user_id.is_empty() {
        return user_id;
    }
    match remote.identity() {
        "" => UNKNOWN_OWNER.to_string(),
        identity => identity.to_string(),
    }
}

/// Whether a lock owned by `owner` counts as the caller's, whose identity is `identity`. A server
/// with no authentication records [`UNKNOWN_OWNER`] for every caller and lets anyone unlock, so
/// that owner counts as the caller's whatever the caller's identity is.
pub fn owned_by_caller(owner: &str, identity: &str) -> bool {
    owner == identity || owner == UNKNOWN_OWNER
}

/// The locks the caller holds on a set of paths, read from the lock service and not yet released.
#[derive(Debug, Default)]
pub struct HeldLocks {
    resources: Vec<lock::LockResource>,
}

impl HeldLocks {
    /// Whether the caller holds none of the paths' locks.
    pub fn is_empty(&self) -> bool {
        self.resources.is_empty()
    }

    /// How many locks the caller holds.
    pub fn len(&self) -> usize {
        self.resources.len()
    }

    /// Drops the locks on the paths `keep` names, which are compared ignoring case.
    pub fn retain_unless(&mut self, keep: &std::collections::HashSet<String>) {
        self.resources
            .retain(|resource| !keep.contains(&resource.description.to_lowercase()));
    }

    /// The paths whose lock the caller holds, sorted.
    pub fn paths(&self) -> Vec<String> {
        let mut paths = self
            .resources
            .iter()
            .map(|resource| resource.description.clone())
            .collect::<Vec<_>>();
        paths.sort();
        paths
    }

    /// Releases the locks. A batch whose unlock fails, which on some stores happens where one of
    /// its locks vanished or changed owner since it was read, is read again and sent once more with
    /// the locks the caller still holds. Answers the paths released. Releases nothing under a dry
    /// run.
    pub async fn release(
        self,
        repository: &Arc<RepositoryContext>,
    ) -> Result<Vec<String>, ReleaseError> {
        if self.resources.is_empty() || execution_context().globals().dry_run() {
            return Ok(Vec::new());
        }
        let remote = repository
            .remote()
            .await
            .forward::<ReleaseError>("Unable to release lock while offline")?;
        let identity = caller_identity(&remote).await;
        let size = lock_batch_size(&remote.environment);
        let total = self.resources.len().div_ceil(size);

        let mut batches: JoinSet<Result<Vec<lock::LockResource>, ReleaseError>> = JoinSet::new();
        for batch in self.resources.chunks(size) {
            let batch = batch.to_vec();
            let remote = remote.clone();
            let identity = identity.clone();
            let repository_id = repository.id;
            lore_spawn!(batches, async move {
                let service = remote
                    .lock(repository_id)
                    .await
                    .forward_with::<ReleaseError, _>(|| {
                        format!("Failed to connect to remote {}", remote.remote_url())
                    })?;
                match service.unlock(&batch).await {
                    Ok(released) => Ok(released),
                    Err(error) => {
                        lore_debug!("Unlocking a batch failed, reading it again: {error}");
                        let still_held = service
                            .status(&batch)
                            .await
                            .forward::<ReleaseError>("Failed to fetch lock status")?
                            .into_iter()
                            .filter(|lock| owned_by_caller(&lock.owner, &identity))
                            .map(|lock| lock.resource)
                            .collect::<Vec<_>>();
                        if still_held.is_empty() {
                            return Ok(Vec::new());
                        }
                        service
                            .unlock(&still_held)
                            .await
                            .forward::<ReleaseError>("Failed to release the lock")
                    }
                }
            });
        }

        let mut results = Vec::with_capacity(total);
        let mut task_error: Result<(), ReleaseError> = Ok(());
        while let Some(task_result) = batches.join_next().await {
            if let Ok(result) = task_result {
                results.push(result);
            } else {
                task_error = Err(ReleaseError::internal("Failed executing batch task"));
            }
        }
        task_error?;
        let (released, succeeded, first_error) = fold_batch_results(results, self.resources.len());
        if succeeded < total {
            lore_error!(
                "Failed to lock-release {} batch(es) out of {total}",
                total - succeeded
            );
            return Err(
                first_error.unwrap_or_else(|| ReleaseError::internal("Failed to release the lock"))
            );
        }
        let mut paths = released
            .into_iter()
            .map(|resource| resource.description)
            .collect::<Vec<_>>();
        paths.sort();
        Ok(paths)
    }
}

/// Reads which of the locks on `paths`, relative to the repository root, on `branch`, the caller
/// holds, without looking the paths up in a tree and without a lockability filter. A path with no
/// lock, or with another owner's, is left out, so releasing the result never fails on a lock that
/// is not the caller's. Reads nothing for no path.
///
/// The read is made against the lock service, so it fails where the remote can't be reached,
/// `--offline` included, with a message that names the first path ([`unusable_remote`]).
pub async fn held_by_caller(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    paths: &[RelativePath],
) -> Result<HeldLocks, ReleaseError> {
    held_by_caller_naming(repository, branch, paths, paths.first()).await
}

/// [`held_by_caller`], where an unusable remote is reported against `named`, the path that needs
/// its lock, rather than the first of `paths`.
async fn held_by_caller_naming(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    paths: &[RelativePath],
    named: Option<&RelativePath>,
) -> Result<HeldLocks, ReleaseError> {
    let resources = paths
        .iter()
        .map(|path| assemble_resource_for_path(path.as_str(), branch))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    // A repository with no remote holds no locks. One whose remote can't be used, as under
    // `--offline`, fails below, since it may hold some.
    if resources.is_empty() || holds_no_locks(repository) {
        return Ok(HeldLocks::default());
    }
    let remote = match repository.remote().await {
        Ok(remote) => remote,
        Err(error) => {
            let what = format!(
                "releasing the lock of {}",
                named.map_or("", |path| path.as_str())
            );
            return Err(unusable_remote(
                error,
                &what,
                "Unable to read the lock status",
            ));
        }
    };
    let identity = caller_identity(&remote).await;

    let mut batches: JoinSet<Result<Vec<LockData>, ReleaseError>> = JoinSet::new();
    let total = resources
        .len()
        .div_ceil(lock_batch_size(&remote.environment));
    for batch in resources.chunks(lock_batch_size(&remote.environment)) {
        let batch = batch.to_vec();
        let remote = remote.clone();
        let repository_id = repository.id;
        lore_spawn!(batches, async move {
            remote
                .lock(repository_id)
                .await
                .forward_with::<ReleaseError, _>(|| {
                    format!("Failed to connect to remote {}", remote.remote_url())
                })?
                .status(&batch)
                .await
                .forward::<ReleaseError>("Failed to fetch lock status")
        });
    }
    let mut results = Vec::with_capacity(total);
    let mut task_error: Result<(), ReleaseError> = Ok(());
    while let Some(task_result) = batches.join_next().await {
        if let Ok(result) = task_result {
            results.push(result);
        } else {
            task_error = Err(ReleaseError::internal("Failed executing batch task"));
        }
    }
    task_error?;
    let (locks, succeeded, first_error) = fold_batch_results(results, resources.len());
    if succeeded < total {
        return Err(
            first_error.unwrap_or_else(|| ReleaseError::internal("Failed to fetch lock status"))
        );
    }
    Ok(HeldLocks {
        resources: locks
            .into_iter()
            .filter(|lock| owned_by_caller(&lock.owner, &identity))
            .map(|lock| lock.resource)
            .collect(),
    })
}

/// Releases the locks the caller holds on `paths`, relative to the repository root, on `branch`:
/// [`held_by_caller`], then [`HeldLocks::release`]. Answers the paths released.
pub async fn release_paths(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    paths: &[RelativePath],
) -> Result<Vec<String>, ReleaseError> {
    held_by_caller(repository, branch, paths)
        .await?
        .release(repository)
        .await
}

/// Locks held for a staged state, which are released again where the stage that took them fails.
#[derive(Debug)]
pub struct StageLocks {
    branch: BranchId,
    taken: Vec<RelativePath>,
}

impl StageLocks {
    /// The paths whose lock the stage took, which excludes those the caller held already.
    pub fn taken(&self) -> &[RelativePath] {
        &self.taken
    }

    /// Releases the locks the stage took. A failure is a warning beside the error that caused the
    /// release.
    pub async fn release(self, repository: &Arc<RepositoryContext>) {
        if self.taken.is_empty() {
            return;
        }
        if let Err(error) = release_paths(repository, self.branch, &self.taken).await {
            lore_warn!(
                "Failed to release the {} lock(s) the failed stage took, `lore lock release` frees \
                 them: {error}",
                self.taken.len()
            );
        }
    }
}

/// Whether files need their lock, by upstream's resolution, with the extension list read once.
#[lore_macro::test_pub]
struct NeedsLock {
    repository: Arc<RepositoryContext>,
    extensions: ExtensionList,
    local: bool,
}

impl NeedsLock {
    /// A resolution for `repository`, whose extension list is not read yet.
    #[lore_macro::test_pub]
    fn new(repository: &Arc<RepositoryContext>) -> Self {
        Self {
            repository: repository.clone(),
            extensions: ExtensionList::Unread,
            local: execution_context().globals().offline_or_local(),
        }
    }

    /// Whether the file at `path` is unmergeable on any of `sides`, its node in each state the
    /// command changes it between. A side with no node, and a side that isn't a file, don't count.
    ///
    /// A side whose node carries a decision answers from it, and the extension list is read only
    /// where a file left to the list needs it. Answers no, and reads no list, for a repository that
    /// can hold no lock ([`holds_no_locks`]). Fails where only the list can tell and it can't be
    /// read.
    #[lore_macro::test_pub]
    async fn any_side(
        &mut self,
        path: &RelativePath,
        sides: &[Option<&Node>],
    ) -> Result<bool, StateError> {
        if holds_no_locks(&self.repository) {
            return Ok(false);
        }
        let mut unavailable = false;
        for node in sides.iter().flatten().filter(|node| node.is_file()) {
            let (unmergeable, source) = unmergeability(
                &self.repository,
                self.local,
                &mut self.extensions,
                node,
                path.name(),
            )
            .await;
            if unmergeable {
                return Ok(true);
            }
            unavailable |= matches!(source, LoreUnmergeableSource::ListUnavailable);
        }
        if unavailable {
            return Err(list_unavailable(path));
        }
        Ok(false)
    }
}

/// The paths of the files of `files` that are unmergeable on either side of their change, so need
/// their lock.
async fn files_needing_lock(
    needs: &mut NeedsLock,
    files: &[ChangedFile],
) -> Result<Vec<RelativePath>, AcquireError> {
    let mut paths = Vec::new();
    for file in files {
        if needs
            .any_side(&file.path, &[file.current.as_ref(), file.staged.as_ref()])
            .await
            .forward_any::<AcquireError>("reading whether a file is unmergeable")?
        {
            paths.push(file.path.clone());
        }
    }
    Ok(paths)
}

/// The refusal for a file whose unmergeability only the extension list can tell, which can't be
/// read.
fn list_unavailable(path: &RelativePath) -> StateError {
    NotConnected {
        reason: format!(
            "whether {} is unmergeable depends on the repository's extension list, which isn't \
             stored locally and can't be read from the server",
            path.as_str()
        ),
    }
    .into()
}

/// Whether the remote latest revision of the branch changed any of `paths` since the revision the
/// workspace is on, so that the content staged for them is stale. Skipped for a remote latest the
/// workspace is ahead of, or one that a pending merge brings in already.
async fn stale_paths(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    current_revision: Hash,
    staged: &Arc<State>,
    paths: &[RelativePath],
) -> Result<Option<RelativePath>, AcquireError> {
    let remote = crate::branch::resolve_remote_latest(repository, branch).await;
    let latest = match remote.latest {
        None if remote.connected && remote.authorized => return Ok(None),
        None => {
            return Err(NotConnected {
                reason: "the latest revision of the branch can't be read from the remote"
                    .to_string(),
            }
            .into());
        }
        Some(latest) if latest.is_zero() => return Ok(None),
        Some(latest) => latest,
    };
    let mut sources = vec![current_revision];
    if !staged.parent_other().is_zero() {
        sources.push(staged.parent_other());
    }
    if let Ok(Some(carry)) = crate::merge_carry::load(repository.clone()).await
        && !carry.parent_other.is_zero()
    {
        sources.push(carry.parent_other);
    }
    for source in &sources {
        if source.is_zero() {
            continue;
        }
        let (_, remote_history, _) =
            crate::history::find_branch_point(repository.clone(), latest, *source)
                .await
                .forward_any::<AcquireError>(
                    "comparing the remote latest revision with the workspace",
                )?;
        if remote_history.is_empty() {
            return Ok(None);
        }
    }
    let (ancestor, _, _) = if current_revision.is_zero() {
        (Hash::default(), Vec::new(), Vec::new())
    } else {
        crate::history::find_branch_point(repository.clone(), latest, current_revision)
            .await
            .forward_any::<AcquireError>(
                "comparing the remote latest revision with the workspace",
            )?
    };
    let ancestor = State::deserialize(repository.clone(), ancestor)
        .await
        .forward_any::<AcquireError>("reading the common revision")?;
    let remote_state = State::deserialize(repository.clone(), latest)
        .await
        .forward_any::<AcquireError>("reading the remote latest revision")?;
    for path in paths {
        let change = incoming_change(repository, &ancestor, &remote_state, path)
            .await
            .forward_any::<AcquireError>("comparing a file with the remote latest revision")?;
        if change != IncomingChange::None {
            return Ok(Some(path.clone()));
        }
    }
    Ok(None)
}

/// Takes the locks of the files a command changed, which the staged revision `signature` stages,
/// and refuses the stage where a file's content is stale.
///
/// The files are those the command records in `touched`, which it does as it stages, deletes or
/// moves them: the cost is that of the files it touched, not of what the staged state holds. A
/// command that records nothing takes no lock. Every one of them that is unmergeable on either side
/// of its change ([`NeedsLock`]) is locked on the current branch, by path, which includes a file
/// added, deleted or moved, both paths of a move included. The locks the caller held are kept as
/// they are, and a file it holds is asked for again without effect. The stage fails where another
/// owner holds a lock, where the lock service can't be reached, where a file left to the extension
/// list can't be told because the list can't be read, and where the remote branch changed a locked
/// file after the revision the workspace is on, which is `BranchAdvanced`; the locks it newly took
/// are released again then. A dry run takes none. Answers `None` where nothing is locked.
pub async fn take_stage_locks(
    repository: &Arc<RepositoryContext>,
    signature: Hash,
    touched: &TouchedNodes,
) -> Result<Option<StageLocks>, AcquireError> {
    let dry_run = execution_context().globals().dry_run();
    #[cfg(feature = "test-util")]
    if !dry_run {
        oracle::assert_covers(repository, signature, touched).await;
    }
    if dry_run || holds_no_locks(repository) {
        return Ok(None);
    }
    if touched.is_empty() {
        return Ok(None);
    }
    let (current_revision, branch) =
        crate::instance::load_current_anchor(repository)
            .await
            .forward_any::<AcquireError>("reading the current revision anchor")?;
    let current = State::deserialize(repository.clone(), current_revision)
        .await
        .forward_any::<AcquireError>("reading the current revision")?;
    let staged = State::deserialize_staged(repository.clone(), signature, current_revision)
        .await
        .forward_any::<AcquireError>("reading the staged revision")?;
    let changed = changed_files_of(repository, (&current, &staged), touched)
        .await
        .forward_any::<AcquireError>("reading the touched files")?;
    lock_files(repository, &staged, (current_revision, branch), &changed).await
}

/// Locks the unmergeable files of `files`, which change from the revision the workspace is on to
/// `staged`, as [`take_stage_locks`] describes.
async fn lock_files(
    repository: &Arc<RepositoryContext>,
    staged: &Arc<State>,
    (current_revision, branch): (Hash, BranchId),
    files: &[ChangedFile],
) -> Result<Option<StageLocks>, AcquireError> {
    if files.is_empty() {
        return Ok(None);
    }
    let paths = files_needing_lock(&mut NeedsLock::new(repository), files).await?;
    if paths.is_empty() {
        return Ok(None);
    }
    lore_debug!("Taking {} lock(s) for the staged files", paths.len());
    let taken = acquire_paths(repository, branch, &paths).await?;
    let locks = StageLocks { branch, taken };
    match stale_paths(repository, branch, current_revision, staged, &paths).await {
        Ok(None) => Ok(Some(locks)),
        Ok(Some(path)) => {
            locks.release(repository).await;
            lore_info!(
                "{} changed on the remote branch after the revision the workspace is on",
                path.as_str()
            );
            Err(BranchAdvanced.into())
        }
        Err(error) => {
            locks.release(repository).await;
            Err(error)
        }
    }
}

/// Stores the staged anchor `signature` after taking the locks of the files it stages
/// ([`take_stage_locks`]). A failure to store it releases the locks the stage took and returns the
/// original error.
///
/// The anchor is the last fallible step of a stage, so no file is ever staged without its lock. A
/// lock can still be left on an unstaged file where the process is killed between the acquire and
/// the anchor write: staging again succeeds on the lock the caller holds, and `lore lock release`
/// frees it.
pub async fn store_staged_anchor_locked(
    repository: &Arc<RepositoryContext>,
    signature: Hash,
    touched: &TouchedNodes,
) -> Result<(), AcquireError> {
    let locks = take_stage_locks(repository, signature, touched).await?;
    match crate::instance::store_staged_anchor(repository, signature).await {
        Ok(()) => Ok(()),
        Err(error) => {
            if let Some(locks) = locks {
                locks.release(repository).await;
            }
            Err(error).forward_any::<AcquireError>("Failed to store the staged anchor")
        }
    }
}

/// What a test build checks of every stage that takes its locks: that the files the command
/// recorded in its [`TouchedNodes`] are all those it changed.
///
/// The record is spread over the staging paths, so a path that forgets a file stages a lockable
/// file without its lock, silently. A test build lists the files the old way as well, against the
/// whole staged state, and fails where a file it finds changed isn't recorded.
#[cfg(feature = "test-util")]
mod oracle {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    /// The [`SkipStageOracle`] guards alive.
    static SKIPS: AtomicUsize = AtomicUsize::new(0);

    /// Switches the check off process-wide while it lives, for a test that measures what the
    /// production path reads, which the check's own listing would add to. Not tied to the step
    /// counting a test turns on and leaves on, which would switch the check off for every test
    /// of the binary.
    #[must_use = "the check is back on when the guard is dropped"]
    pub struct SkipStageOracle;

    impl Drop for SkipStageOracle {
        fn drop(&mut self) {
            SKIPS.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Switches the check off until the guard is dropped.
    pub fn skip_stage_oracle() -> SkipStageOracle {
        SKIPS.fetch_add(1, Ordering::Relaxed);
        SkipStageOracle
    }

    /// Whether two staged nodes of a file stage the same change.
    fn same_staged(left: &Option<Node>, right: &Option<Node>) -> bool {
        match (left, right) {
            (None, None) => true,
            (Some(left), Some(right)) => {
                left.flags == right.flags
                    && left.mode == right.mode
                    && left.size == right.size
                    && left.address.hash == right.address.hash
            }
            _ => false,
        }
    }

    /// The staged revision the anchor holds, which `signature` is about to replace, read as the
    /// state staged on `current_revision`. `None` where there is none, or where it is `signature`
    /// itself.
    async fn previous_staged(
        repository: &Arc<RepositoryContext>,
        current_revision: Hash,
        signature: Hash,
    ) -> Result<Option<Arc<State>>, AcquireError> {
        let previous = crate::instance::load_staged_revision(repository)
            .await
            .ok()
            .flatten()
            .filter(|previous| !previous.is_zero() && *previous != signature);
        match previous {
            None => Ok(None),
            Some(previous) => {
                State::deserialize_staged(repository.clone(), previous, current_revision)
                    .await
                    .map(Some)
                    .forward_any::<AcquireError>("reading the staged revision")
            }
        }
    }

    /// Whether the file `file`, whose staged node differs between the staged revisions, takes no
    /// lock by design, which the check lets pass. This is the one list of them:
    ///
    /// - Its staged node, as a lookup by name finds it, carries no staged change now: nothing is
    ///   staged at the path to lock, as where a dirty mark alone stands in the place of a deletion.
    /// - A state holds its name twice, a deletion staged beside a live node, which a lookup by
    ///   name can't tell apart: the node it finds changes without any staged change of its own.
    async fn takes_no_lock(
        repository: &Arc<RepositoryContext>,
        states: [Option<&Arc<State>>; 2],
        file: &ChangedFile,
    ) -> bool {
        if !file.staged.as_ref().is_some_and(Node::is_staged) {
            return true;
        }
        for state in states.into_iter().flatten() {
            if name_held_twice(repository, state, &file.path).await {
                return true;
            }
        }
        false
    }

    /// Whether `state` holds two nodes at `path`, ignoring case.
    async fn name_held_twice(
        repository: &Arc<RepositoryContext>,
        state: &Arc<State>,
        path: &RelativePath,
    ) -> bool {
        let Ok(found) = state
            .locate_node(repository.clone(), path.parent_path().as_str())
            .await
        else {
            return false;
        };
        let Some(parent) = found.own_node() else {
            return false;
        };
        let Ok(children) = state.node_children(repository.clone(), parent).await else {
            return false;
        };
        let mut held = 0;
        for child in children {
            let Ok(name) = state.node_name_ref(repository.clone(), child).await else {
                continue;
            };
            held += usize::from(name.eq_ignore_ascii_case(path.name()));
        }
        held > 1
    }

    /// Panics, naming the path, where the staged revision `signature` changes a file that
    /// `touched` doesn't name, against the staged revision the anchor holds. Skipped where the
    /// anchor holds `signature` already, which changes nothing, and while a panic unwinds.
    pub(super) async fn assert_covers(
        repository: &Arc<RepositoryContext>,
        signature: Hash,
        touched: &TouchedNodes,
    ) {
        if SKIPS.load(Ordering::Relaxed) > 0 || std::thread::panicking() {
            return;
        }
        let Some(missing) = missing_file(repository, signature, touched).await else {
            return;
        };
        panic!(
            "the stage changed {missing}, which the command didn't record as touched: record the \
             node where the staging path changes it"
        );
    }

    /// A description of a file the staged revision `signature` changes that `touched` doesn't
    /// name: its path, and the flags its staged node had and has.
    async fn missing_file(
        repository: &Arc<RepositoryContext>,
        signature: Hash,
        touched: &TouchedNodes,
    ) -> Option<String> {
        let held = crate::instance::load_staged_revision(repository)
            .await
            .ok()
            .flatten();
        if held == Some(signature) {
            return None;
        }
        let (current_revision, _) = crate::instance::load_current_anchor(repository)
            .await
            .ok()?;
        let current = State::deserialize(repository.clone(), current_revision)
            .await
            .ok()?;
        let staged = State::deserialize_staged(repository.clone(), signature, current_revision)
            .await
            .ok()?;
        let recorded = changed_files_of(repository, (&current, &staged), touched)
            .await
            .ok()?;
        let recorded = recorded
            .iter()
            .map(|file| file.path.as_lowercase_str())
            .collect::<HashSet<_>>();
        let all = staged_files(repository, &current, &staged).await.ok()?;
        let previous = previous_staged(repository, current_revision, signature)
            .await
            .ok()?;
        let before = match &previous {
            Some(previous) => staged_files(repository, &current, previous)
                .await
                .ok()?
                .files
                .into_iter()
                .map(|file| (file.path.as_lowercase_str().to_string(), file))
                .collect::<HashMap<_, _>>(),
            None => HashMap::new(),
        };
        for file in &all.files {
            let held = before
                .get(file.path.as_lowercase_str())
                .and_then(|held| held.staged.as_ref());
            let changed = before
                .get(file.path.as_lowercase_str())
                .is_none_or(|held| !same_staged(&held.staged, &file.staged));
            if changed
                && !recorded.contains(file.path.as_lowercase_str())
                && !takes_no_lock(repository, [Some(&staged), previous.as_ref()], file).await
            {
                return Some(format!(
                    "{} (staged flags {:#x?} before, {:#x?} now)",
                    file.path,
                    held.map(|node| node.flags),
                    file.staged.as_ref().map(|node| node.flags)
                ));
            }
        }
        None
    }
}

#[cfg(feature = "test-util")]
pub use oracle::SkipStageOracle;
#[cfg(feature = "test-util")]
pub use oracle::skip_stage_oracle;

/// The paths a release leaves alone because an unpushed local commit changes them.
#[derive(Debug, Default)]
pub struct UnpushedChanges {
    paths: HashSet<String>,
}

impl UnpushedChanges {
    /// The files the local commits of `branch` that aren't pushed change: those between the last
    /// synchronized revision and the local latest revision. A branch with no stored synchronized
    /// revision and no branch point diffs from the empty tree, which keeps every file the local
    /// latest revision holds. The guard lags where the last synchronized revision does, which
    /// keeps extra locks.
    pub async fn load(
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
    ) -> Result<Self, StateError> {
        let latest = crate::branch::load_latest(repository.clone(), branch)
            .await
            .unwrap_or_default();
        if latest.is_zero() {
            return Ok(Self::default());
        }
        let synced = crate::branch::load_last_sync(repository.clone(), branch)
            .await
            .unwrap_or_default();
        if synced == latest {
            return Ok(Self::default());
        }
        let files = changed_files(repository, synced, latest).await?;
        Ok(Self {
            paths: files
                .into_iter()
                .map(|path| path.as_lowercase_str().to_string())
                .collect(),
        })
    }

    /// Whether an unpushed commit changes `path`.
    pub fn keeps(&self, path: &RelativePath) -> bool {
        self.paths.contains(path.as_lowercase_str())
    }
}

/// The files the revision `to` changes against the revision `from`: modified, added, deleted or
/// moved, both paths of a move included, and the files below a directory added, deleted or moved.
/// A change at or below a link is left out.
pub async fn changed_files(
    repository: &Arc<RepositoryContext>,
    from: Hash,
    to: Hash,
) -> Result<Vec<RelativePath>, StateError> {
    let source = State::deserialize(repository.clone(), from).await?;
    let target = State::deserialize(repository.clone(), to).await?;
    let changes = crate::state::diff_collect(
        repository.clone(),
        source.clone(),
        repository.clone(),
        target.clone(),
        None,
        crate::filter::FilterMode::TRACKED,
    )
    .await?;
    let mut paths: HashMap<String, RelativePath> = HashMap::new();
    let mut add = |path: RelativePath| {
        paths.entry(path.as_str().to_string()).or_insert(path);
    };
    for change in &changes {
        use crate::change::FileAction;
        let side = change.resolved_side();
        let directory = side.flags.is_directory();
        let path = change.path().clone();
        if side.is_link() || change.from.is_link() || change.crosses_link(repository.id) {
            continue;
        }
        match change.action {
            FileAction::Keep if directory => {}
            FileAction::Keep => add(path),
            FileAction::Add | FileAction::Copy | FileAction::Graft => {
                for (file, _) in files_at_or_below(repository, &target, &path).await? {
                    add(file);
                }
            }
            FileAction::Delete => {
                for (file, _) in files_at_or_below(repository, &source, &path).await? {
                    add(file);
                }
            }
            FileAction::Move => {
                if let Some(origin) = change.move_source() {
                    for (file, _) in files_at_or_below(repository, &source, origin).await? {
                        add(file);
                    }
                }
                for (file, _) in files_at_or_below(repository, &target, &path).await? {
                    add(file);
                }
            }
        }
    }
    let mut paths = paths.into_values().collect::<Vec<_>>();
    paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    Ok(paths)
}

/// The locks a command releases once its change is persisted: those the caller holds on its
/// candidate paths, read before the change, so that a lock service that can't be reached fails the
/// command before it changes anything.
#[derive(Debug, Default)]
pub struct Release {
    held: HeldLocks,
}

impl Release {
    /// Whether the caller holds no lock on a candidate.
    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    /// Drops the locks on the files the repository still holds as staged, dirty or carried by a
    /// pending merge once the change has landed, which the release leaves alone. Reads the
    /// repository's anchors as they stand.
    pub async fn retain_unpending(
        &mut self,
        repository: &Arc<RepositoryContext>,
    ) -> Result<(), StateError> {
        self.retain_unpending_in(repository, None).await
    }

    /// [`Self::retain_unpending`] for a release whose every held path is at or below `roots`, or is
    /// one where `single_node` is set, which lists only what is at or below them
    /// ([`pending_files_under`]).
    pub async fn retain_unpending_under(
        &mut self,
        repository: &Arc<RepositoryContext>,
        roots: &[RelativePath],
        single_node: bool,
    ) -> Result<(), StateError> {
        self.retain_unpending_in(repository, Some((roots, single_node)))
            .await
    }

    async fn retain_unpending_in(
        &mut self,
        repository: &Arc<RepositoryContext>,
        scope: Option<(&[RelativePath], bool)>,
    ) -> Result<(), StateError> {
        if self.held.is_empty() {
            return Ok(());
        }
        let (current, staged, _) =
            State::deserialize_current_and_staged(repository.clone()).await?;
        let staged = staged.unwrap_or_else(|| current.clone());
        let pending = match scope {
            None => {
                let mut pending = pending_files(repository, &current, &staged).await?;
                pending.extend(carried_unchanged(repository).await);
                pending
            }
            Some((roots, single_node)) => {
                let mut pending =
                    pending_files_under(repository, &current, &staged, roots, single_node).await?;
                pending.extend(under_roots(
                    carried_unchanged(repository).await,
                    roots,
                    single_node,
                ));
                pending
            }
        };
        let mut pending = pending
            .into_iter()
            .map(|path| path.as_lowercase_str().to_string())
            .collect::<HashSet<_>>();
        // A node marked dirty below a directory that isn't, which a reset can leave, is not found
        // by the walk from the root, so each held path is looked at for itself.
        for held in self.held.paths() {
            let Ok(path) = RelativePath::new_from_initial_path(&held) else {
                continue;
            };
            if node_at(repository, &staged, &path)
                .await?
                .is_some_and(|node| node.is_dirty())
            {
                pending.insert(path.as_lowercase_str().to_string());
            }
        }
        self.held.retain_unless(&pending);
        Ok(())
    }

    /// The paths the release frees.
    pub fn paths(&self) -> Vec<String> {
        self.held.paths()
    }

    /// Reads which of `candidates` the caller holds on `branch`, as the first step of a release.
    /// Does nothing, and reaches no server, for no candidate or where no candidate is unmergeable
    /// on either side ([`NeedsLock`]), which works offline.
    pub async fn prepare(
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
        candidates: Vec<RelativePath>,
    ) -> Result<Self, ReleaseError> {
        let candidates = dedup(candidates);
        if candidates.is_empty() || execution_context().globals().dry_run() {
            return Ok(Self::default());
        }
        let Some(needing) = first_needing_lock(repository, &candidates).await? else {
            return Ok(Self::default());
        };
        let held = held_by_caller_naming(repository, branch, &candidates, Some(&needing)).await?;
        Ok(Self { held })
    }

    /// [`Self::prepare`] for candidates an unpushed local commit may keep, which stay unlocked: the
    /// unpushed changes are read only once a candidate needs its lock.
    pub async fn prepare_keeping_unpushed(
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
        candidates: Vec<RelativePath>,
    ) -> Result<Self, ReleaseError> {
        let candidates = dedup(candidates);
        if candidates.is_empty() || execution_context().globals().dry_run() {
            return Ok(Self::default());
        }
        // An error here is no answer yet, such as a list that can't be read for a file an unpushed
        // commit keeps: the gate is applied again once those files are out, and reports it then.
        if matches!(first_needing_lock(repository, &candidates).await, Ok(None)) {
            return Ok(Self::default());
        }
        // The unpushed files go before the gate is applied again, so that one that keeps its lock
        // neither forces a lock read nor is the file named.
        let candidates = without_unpushed(repository, branch, candidates)
            .await
            .forward_any::<ReleaseError>("reading the unpushed changes of the branch")?;
        let Some(needing) = first_needing_lock(repository, &candidates).await? else {
            return Ok(Self::default());
        };
        let held = held_by_caller_naming(repository, branch, &candidates, Some(&needing)).await?;
        Ok(Self { held })
    }

    /// Reads which of the locks on every file the workspace holds as staged, dirty or carried by a
    /// pending merge on `branch` the caller holds, for a command that discards the staged state:
    /// a forced or reset sync, a restore, a forced or reset branch switch. A file an unpushed
    /// local commit changes keeps its lock.
    pub async fn prepare_discarded(
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
    ) -> Result<Self, ReleaseError> {
        if execution_context().globals().dry_run() {
            return Ok(Self::default());
        }
        let (current, staged, _) = State::deserialize_current_and_staged(repository.clone())
            .await
            .forward_any::<ReleaseError>("reading the revisions")?;
        let staged = staged.unwrap_or_else(|| current.clone());
        let mut pending = pending_files(repository, &current, &staged)
            .await
            .forward_any::<ReleaseError>("listing the staged files")?;
        pending.extend(carried_unchanged(repository).await);
        Self::prepare_keeping_unpushed(repository, branch, pending).await
    }

    /// Frees the locks. A failure is a warning, since the change it follows has landed.
    pub async fn apply(self, repository: &Arc<RepositoryContext>) {
        if self.held.is_empty() {
            return;
        }
        let count = self.held.len();
        match self.held.release(repository).await {
            Ok(_) => lore_info!("Released {count} lock(s)"),
            Err(error) => lore_warn!(
                "The change landed, but releasing its {count} lock(s) failed; `lore lock release` \
                 frees them: {error}"
            ),
        }
    }
}

/// `paths` without a repeat, as spelled: a case-only rename holds a lock on each spelling.
fn dedup(paths: Vec<RelativePath>) -> Vec<RelativePath> {
    let mut seen = HashSet::new();
    paths
        .into_iter()
        .filter(|path| seen.insert(path.as_str().to_string()))
        .collect()
}

/// The first of the release's `candidates` that is unmergeable on either side of its change, so
/// needs its lock: its node in the current revision, or in the staged state. A repository that can
/// hold no lock answers none without reading anything.
async fn first_needing_lock(
    repository: &Arc<RepositoryContext>,
    candidates: &[RelativePath],
) -> Result<Option<RelativePath>, ReleaseError> {
    if holds_no_locks(repository) {
        return Ok(None);
    }
    let (current, staged, _) = State::deserialize_current_and_staged(repository.clone())
        .await
        .forward_any::<ReleaseError>("reading the revisions")?;
    let staged = staged.unwrap_or_else(|| current.clone());
    let mut needs = NeedsLock::new(repository);
    for path in candidates {
        let nodes = [
            node_at(repository, &current, path)
                .await
                .forward_any::<ReleaseError>("reading a candidate")?,
            node_at(repository, &staged, path)
                .await
                .forward_any::<ReleaseError>("reading a candidate")?,
        ];
        if needs
            .any_side(path, &[nodes[0].as_ref(), nodes[1].as_ref()])
            .await
            .forward_any::<ReleaseError>("reading whether a candidate is unmergeable")?
        {
            return Ok(Some(path.clone()));
        }
    }
    Ok(None)
}

/// The candidates of a release that an unpushed local commit leaves alone, removed from `paths`.
pub async fn without_unpushed(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    paths: Vec<RelativePath>,
) -> Result<Vec<RelativePath>, StateError> {
    if paths.is_empty() {
        return Ok(paths);
    }
    let unpushed = UnpushedChanges::load(repository, branch).await?;
    Ok(paths
        .into_iter()
        .filter(|path| !unpushed.keeps(path))
        .collect())
}

/// The files a state holds as staged or dirty against the revision `current`: the files `staged`
/// stages ([`staged_files`]), both paths of a move included, and the files marked dirty, those
/// below a directory marked dirty as deleted or moved included. Sorted, without a repeat.
pub async fn pending_files(
    repository: &Arc<RepositoryContext>,
    current: &Arc<State>,
    staged: &Arc<State>,
) -> Result<Vec<RelativePath>, StateError> {
    let mut paths: HashMap<String, RelativePath> = HashMap::new();
    if !Arc::ptr_eq(current, staged) {
        for file in staged_files(repository, current, staged).await?.files {
            paths.insert(file.path.as_str().to_string(), file.path);
        }
    }
    let mut dirty = Vec::new();
    crate::state::collect_dirty_paths(
        staged.clone(),
        repository.clone(),
        crate::node::ROOT_NODE,
        crate::util::path::RelativePathBuf::new(),
        &mut dirty,
    )
    .await?;
    for path in dirty {
        for state in [current, staged] {
            for (file, _) in files_at_or_below(repository, state, &path).await? {
                paths.insert(file.as_str().to_string(), file);
            }
        }
    }
    let mut paths = paths.into_values().collect::<Vec<_>>();
    paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    Ok(paths)
}

/// What [`locate_root`] finds at a root in a state.
enum RootIn {
    /// The path is a link, or lies below one: its files belong to another repository.
    Link,
    /// The state holds the node at the path, or none.
    At(Option<HeldRoot>),
}

/// The node a state holds at a root, with the path as the state spells it.
struct HeldRoot {
    path: RelativePath,
    id: NodeID,
}

/// Where `root` stands in `state`.
async fn locate_root(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    root: &RelativePath,
) -> Result<RootIn, StateError> {
    let found = match state.locate_node(repository.clone(), root.as_str()).await {
        Ok(found) => found,
        Err(error) if error.is_node_not_found() => return Ok(RootIn::At(None)),
        Err(error) => return Err(error),
    };
    if found.crossed_link() {
        return Ok(RootIn::Link);
    }
    let Some(id) = found.own_node().filter(NodeIDExt::is_valid_node_id) else {
        return Ok(RootIn::At(None));
    };
    let node = state.node(repository.clone(), id).await?;
    if node.is_link() {
        return Ok(RootIn::Link);
    }
    let path = state
        .node_path_below(repository.clone(), id, ROOT_NODE)
        .await?
        .unwrap_or_else(|| root.clone());
    Ok(RootIn::At(Some(HeldRoot { path, id })))
}

/// The proper prefixes of `path` and then `path` itself, shortest first, each as `path` spells it.
fn prefixes_of(path: &RelativePath) -> Vec<RelativePath> {
    let text = path.as_str();
    text.match_indices('/')
        .map(|(at, _)| RelativePath::new_from_clean_parts(&text[..at], ""))
        .chain(std::iter::once(path.clone()))
        .collect()
}

/// `path` with its first `prefix`-many components spelled as `prefix` spells them.
fn respelled_from(path: &RelativePath, prefix: &RelativePath) -> RelativePath {
    let depth = prefix.as_str().matches('/').count() + 1;
    let rest = path
        .as_str()
        .split('/')
        .skip(depth)
        .collect::<Vec<_>>()
        .join("/");
    if rest.is_empty() {
        prefix.clone()
    } else {
        prefix.join(rest)
    }
}

/// `path` below the root `scope` as `scope` spells it, spelled from `other` instead.
fn respelled_below(
    path: &RelativePath,
    scope: &RelativePath,
    other: &RelativePath,
) -> RelativePath {
    match path.below_ignore_case(scope) {
        Some(rest) if !rest.is_empty() => other.join(rest),
        _ => other.clone(),
    }
}

/// The files `staged` holds as staged or dirty against `current` that are at or below one of
/// `roots`, or are one where `single_node` is set: what [`under_roots`] keeps of
/// [`pending_files`], found without visiting anything outside the roots. An empty root names the
/// whole state, which is listed whole, and with `single_node` names no file.
///
/// A root is looked up in both states, so that what it names where the states spell it
/// differently, or where a change moved or deleted it or an ancestor of it, is found where each
/// state holds it. A root at or below a link has no file. The files of a staged move, delete or
/// dirty node are those of [`staged_files`] and [`pending_files`]: a move into the root is listed
/// at its destination by the scoped diff, a delete or a move out of the root at the paths the
/// states hold below it, found from the root's own nodes ([`moved_out_lookups`]).
pub async fn pending_files_under(
    repository: &Arc<RepositoryContext>,
    current: &Arc<State>,
    staged: &Arc<State>,
    roots: &[RelativePath],
    single_node: bool,
) -> Result<Vec<RelativePath>, StateError> {
    if !single_node && roots.iter().any(RelativePath::is_empty) {
        return pending_files(repository, current, staged).await;
    }
    let mut paths: HashMap<String, RelativePath> = HashMap::new();
    for root in roots.iter().filter(|root| !root.is_empty()) {
        let mut found = HashMap::new();
        pending_under_root(repository, (current, staged), root, &mut found).await?;
        for (_, path) in found {
            if !single_node || path.as_lowercase_str() == root.as_lowercase_str() {
                paths.insert(path.as_str().to_string(), path);
            }
        }
    }
    let mut paths = paths.into_values().collect::<Vec<_>>();
    paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    Ok(paths)
}

/// Adds to `found` the files of both states `root` names that are staged or dirty.
async fn pending_under_root(
    repository: &Arc<RepositoryContext>,
    (current, staged): (&Arc<State>, &Arc<State>),
    root: &RelativePath,
    found: &mut HashMap<String, RelativePath>,
) -> Result<(), StateError> {
    // A side where the root is a link, or lies below one, holds no file of this repository there,
    // as the whole listing finds it: it is a side that holds no node at the root.
    let held = async |state: &Arc<State>| match locate_root(repository, state, root).await? {
        RootIn::At(held) => Ok::<_, StateError>(held),
        RootIn::Link => Ok(None),
    };
    let (in_current, in_staged) = (held(current).await?, held(staged).await?);
    if in_current.is_none() && in_staged.is_none() {
        return Ok(());
    }
    if !Arc::ptr_eq(current, staged) {
        let files = staged_files_under(
            repository,
            (current, staged),
            (in_current.as_ref(), in_staged.as_ref()),
        )
        .await?;
        for file in files.files {
            if root.covers_ignore_case(&file.path) {
                found.insert(file.path.as_str().to_string(), file.path);
            }
        }
    }
    for path in dirty_files_under(
        repository,
        (current, staged),
        (in_current.as_ref(), in_staged.as_ref()),
    )
    .await?
    {
        if root.covers_ignore_case(&path) {
            found.insert(path.as_str().to_string(), path);
        }
    }
    Ok(())
}

/// The files the staged state changes at or below the root, which `in_current` and `in_staged`
/// hold. At least one of them is held.
async fn staged_files_under(
    repository: &Arc<RepositoryContext>,
    (current, staged): (&Arc<State>, &Arc<State>),
    (in_current, in_staged): (Option<&HeldRoot>, Option<&HeldRoot>),
) -> Result<StagedFiles, StateError> {
    let scope = in_staged
        .or(in_current)
        .map_or_default(|held| held.path.clone());
    let mut staged_paths = collect_staged_paths(repository, staged, Some(scope.clone())).await?;
    if let Some(held) = in_current {
        for staged_path in &mut staged_paths {
            if staged_path.kind == StagedKind::Delete {
                staged_path.path = respelled_below(&staged_path.path, &scope, &held.path);
            }
        }
    }
    let mut extra: Vec<Lookup<'_>> = Vec::new();
    let (mut moved_into, mut deleted) = (false, false);
    for prefix in prefixes_of(&scope) {
        if let Some((id, node)) = staged
            .own_node_at(repository.clone(), prefix.as_str())
            .await?
        {
            moved_into |= is_reported_move(repository, (current, staged), id, &node).await?;
            deleted |= node.is_staged_delete();
        }
    }
    if let Some(held) = in_staged
        && moved_into
    {
        extra.push((staged, held.path.clone(), Side::Staged));
    }
    if let Some(held) = in_current {
        if deleted {
            extra.push((current, held.path.clone(), Side::Current));
        }
        extra.extend(
            moved_out_lookups(repository, (current, staged), held)
                .await?
                .into_iter()
                .map(|path| (current, path, Side::Current)),
        );
    }
    pair_staged_files(
        repository,
        (current, staged),
        staged_paths,
        Some(&scope),
        extra,
    )
    .await
}

/// Whether the diff of `staged` against `current` reports the node `id`, which `staged` holds as
/// `node`, as moved from where `current` holds it: a node staged as moved and not as a merge,
/// that stands under another parent or name, where `current` holds no other node of that name that `staged`
/// leaves in place, which the diff would pair with it.
async fn is_reported_move(
    repository: &Arc<RepositoryContext>,
    (current, staged): (&Arc<State>, &Arc<State>),
    id: NodeID,
    node: &Node,
) -> Result<bool, StateError> {
    if !node.is_staged_move()
        || node.is_added()
        || node.is_staged_copy()
        || node.is_staged_merge()
        || node.is_staged_merge_conflict()
        || !moved_apart(repository, (current, staged), id, node.parent).await?
    {
        return Ok(false);
    }
    let Some(path) = staged
        .node_path_below(repository.clone(), id, ROOT_NODE)
        .await?
    else {
        return Ok(false);
    };
    let Some((occupant, _)) = current
        .own_node_at(repository.clone(), path.as_str())
        .await?
    else {
        return Ok(true);
    };
    Ok(occupant == id
        || staged
            .try_node(repository.clone(), occupant)
            .await
            .is_some_and(|node| node.is_staged_delete()))
}

/// Whether the diff of `staged` against `current` reports the node `id` as moved, and leaves its
/// source to the move: a node a move out of a root is found by ([`moved_out_lookups`]), which the
/// whole listing looks up at its source. The diff leaves a node below a directory it reports as
/// moved or deleted to that change.
async fn moved_in_staged(
    repository: &Arc<RepositoryContext>,
    (current, staged): (&Arc<State>, &Arc<State>),
    id: NodeID,
) -> Result<bool, StateError> {
    let Some(node) = staged.try_node(repository.clone(), id).await else {
        return Ok(false);
    };
    if !is_reported_move(repository, (current, staged), id, &node).await? {
        return Ok(false);
    }
    let mut parent = node.parent;
    while parent != ROOT_NODE {
        let above = staged.node(repository.clone(), parent).await?;
        if above.is_staged_delete()
            || is_reported_move(repository, (current, staged), parent, &above).await?
        {
            return Ok(false);
        }
        parent = above.parent;
    }
    Ok(true)
}

/// The paths in `current`, at or below the root `held` is in `current`, whose files a staged move
/// away from them lists at their source: the root itself or what is below it that the staged
/// state moved, or the root where an ancestor of it moved. The diff reports a move at its
/// destination alone, which lies outside the root.
async fn moved_out_lookups(
    repository: &Arc<RepositoryContext>,
    (current, staged): (&Arc<State>, &Arc<State>),
    held: &HeldRoot,
) -> Result<Vec<RelativePath>, StateError> {
    let mut ancestors = prefixes_of(&held.path);
    ancestors.pop();
    for ancestor in ancestors {
        let Some((id, _)) = current
            .own_node_at(repository.clone(), ancestor.as_str())
            .await?
        else {
            continue;
        };
        if moved_in_staged(repository, (current, staged), id).await? {
            return Ok(vec![held.path.clone()]);
        }
    }
    let mut moved = Vec::new();
    let mut pending = vec![(held.path.clone(), held.id)];
    while let Some((path, id)) = pending.pop() {
        if moved_in_staged(repository, (current, staged), id).await? {
            moved.push(path);
            continue;
        }
        let node = current.node(repository.clone(), id).await?;
        if !node.is_directory() || node.is_link() {
            continue;
        }
        // A move out of a directory marks it staged, or dirty where it carries a change of its
        // own (`stages_when_left`), and `staged` holds it so: a directory `staged` holds with the
        // same address and neither flag lost no node, nor holds one below it that did. An
        // address of zero is no hash to compare, as `stages_when_left` leaves such a directory
        // unmarked.
        if !node.address.is_zero()
            && staged
                .try_node(repository.clone(), id)
                .await
                .is_some_and(|held| {
                    held.address == node.address && !held.is_staged() && !held.is_dirty()
                })
        {
            continue;
        }
        for (child_id, child) in current
            .node_children_with_node(repository.clone(), id)
            .await?
        {
            if child.is_link() {
                continue;
            }
            let name = current.node_name_ref(repository.clone(), child_id).await?;
            let child_path = path.join(&*name);
            drop(name);
            pending.push((child_path, child_id));
        }
    }
    Ok(moved)
}

/// The files marked dirty at or below the root, which `in_current` and `in_staged` hold, as the
/// walk of the whole staged state from its root finds them ([`pending_files`]): the walk goes down
/// from the root of the repository to the root, and stops at an ancestor it records.
async fn dirty_files_under(
    repository: &Arc<RepositoryContext>,
    (current, staged): (&Arc<State>, &Arc<State>),
    (in_current, in_staged): (Option<&HeldRoot>, Option<&HeldRoot>),
) -> Result<Vec<RelativePath>, StateError> {
    let Some(walked) = in_staged.or(in_current).map(|held| held.path.clone()) else {
        return Ok(Vec::new());
    };
    let force = execution_context().globals().force();
    let prefixes = prefixes_of(&walked);
    let last = prefixes.len() - 1;
    let mut states = repository.filter.exclusion_states(&RelativePath::new());
    let mut recorded: Vec<(Option<RelativePath>, Option<RelativePath>)> = Vec::new();
    let mut below = None;
    for (depth, prefix) in prefixes.iter().enumerate() {
        let Some((id, node)) = staged
            .own_node_at(repository.clone(), prefix.as_str())
            .await?
        else {
            return Ok(Vec::new());
        };
        if !node.is_dirty() {
            return Ok(Vec::new());
        }
        let contributes = crate::state::dirty_path_contributes(&node, false);
        let descends = crate::state::dirty_path_descends(&node, contributes, false);
        if !contributes && !descends {
            return Ok(Vec::new());
        }
        let spelled = staged
            .node_path_below(repository.clone(), id, ROOT_NODE)
            .await?
            .unwrap_or_else(|| prefix.clone());
        let (child_states, reason) = if force {
            (crate::filter::FilterStates::ROOT, None)
        } else {
            repository
                .filter
                .child_tracked_reason(
                    states,
                    &spelled,
                    !node.is_file(),
                    crate::filter::FilterMode::TRACKED,
                    async || {
                        staged
                            .tracks(repository, id, NodeFlags::from_bits_retain(node.flags))
                            .await
                    },
                )
                .await?
        };
        if reason.is_some() {
            return Ok(Vec::new());
        }
        if contributes {
            recorded.push((
                in_current.map(|held| respelled_from(&held.path, &spelled)),
                in_staged.map(|held| respelled_from(&held.path, &spelled)),
            ));
            if depth < last {
                break;
            }
        }
        if depth == last && descends {
            below = Some((id, spelled));
        }
        states = child_states;
    }
    let mut paths = Vec::new();
    for (in_current, in_staged) in recorded {
        for (state, path) in [(current, in_current), (staged, in_staged)] {
            if let Some(path) = path {
                paths.extend(files_at_or_below(repository, state, &path).await?);
            }
        }
    }
    let mut paths = paths.into_iter().map(|(path, _)| path).collect::<Vec<_>>();
    if let Some((id, base)) = below {
        let mut dirty = Vec::new();
        crate::state::collect_dirty_paths(
            staged.clone(),
            repository.clone(),
            id,
            base.into_buf(),
            &mut dirty,
        )
        .await?;
        for path in dirty {
            for state in [current, staged] {
                paths.extend(
                    files_at_or_below(repository, state, &path)
                        .await?
                        .into_iter()
                        .map(|(path, _)| path),
                );
            }
        }
    }
    Ok(paths)
}

/// The paths the pending merge carry stages again as unchanged files, which are neither staged nor
/// dirty until the merge is committed or aborted yet still hold their locks.
pub async fn carried_unchanged(repository: &Arc<RepositoryContext>) -> Vec<RelativePath> {
    match crate::merge_carry::load(repository.clone()).await {
        Ok(Some(carry)) => crate::merge_carry::staged_unchanged_paths(&carry),
        _ => Vec::new(),
    }
}

/// The paths of `paths` at or below one of `roots`, or equal to one where `single_node` is set.
pub fn under_roots(
    paths: Vec<RelativePath>,
    roots: &[RelativePath],
    single_node: bool,
) -> Vec<RelativePath> {
    paths
        .into_iter()
        .filter(|path| {
            roots.iter().any(|root| {
                root.is_empty() && !single_node
                    || path.as_lowercase_str() == root.as_lowercase_str()
                    || (!single_node && path.is_below_ignore_case(root))
            })
        })
        .collect()
}

/// Takes the locks of the carried staged files, and of the destinations of the staged deletes a
/// sync forwards that don't lie inside a link, that the revision `target` a sync moves to makes
/// unmergeable and that weren't unmergeable before it, so that the staged work it carries stays
/// locked. A file that was unmergeable already holds its lock and is left alone.
///
/// `staged` is the staged state the sync carries and `forwarded` the paths the staged deletes are
/// forwarded to. The sync does nothing to the files before this call, so a refusal, or a lock
/// service that can't be reached, fails it before anything changes.
pub async fn acquire_incoming(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    (target, staged): (&Arc<State>, &Arc<State>),
    forwarded: &[RelativePath],
) -> Result<Option<StageLocks>, AcquireError> {
    if execution_context().globals().dry_run() || holds_no_locks(repository) {
        return Ok(None);
    }
    let current = State::deserialize(repository.clone(), staged.parent_self())
        .await
        .forward_any::<AcquireError>("reading the current revision")?;
    let files = staged_files(repository, &current, staged)
        .await
        .forward_any::<AcquireError>("listing the staged files")?
        .files;
    let mut needs = NeedsLock::new(repository);
    let mut paths = Vec::new();
    for file in &files {
        let was = needs
            .any_side(&file.path, &[file.current.as_ref(), file.staged.as_ref()])
            .await
            .forward_any::<AcquireError>("reading whether a file is unmergeable")?;
        if was {
            continue;
        }
        let incoming = node_at(repository, target, &file.path)
            .await
            .forward_any::<AcquireError>("reading a file of the target revision")?;
        let becomes = needs
            .any_side(&file.path, &[incoming.as_ref(), file.staged.as_ref()])
            .await
            .forward_any::<AcquireError>("reading whether a file is unmergeable")?;
        if becomes {
            paths.push(file.path.clone());
        }
    }
    for destination in forwarded {
        let located = locate_files(repository, target, destination)
            .await
            .forward_any::<AcquireError>("reading a file of the target revision")?;
        if matches!(located, Located::InLink) {
            continue;
        }
        let incoming = node_at(repository, target, destination)
            .await
            .forward_any::<AcquireError>("reading a file of the target revision")?;
        if needs
            .any_side(destination, &[incoming.as_ref()])
            .await
            .forward_any::<AcquireError>("reading whether a file is unmergeable")?
        {
            paths.push(destination.clone());
        }
    }
    if paths.is_empty() {
        return Ok(None);
    }
    let taken = acquire_paths(repository, branch, &paths).await?;
    Ok(Some(StageLocks { branch, taken }))
}

/// The files `staged` removes from their place against `current`: those a staged path deletes or
/// moves away, the files below a directory included.
pub(crate) async fn removed_files(
    repository: &Arc<RepositoryContext>,
    current: &Arc<State>,
    staged: &[crate::state::staged_carry::StagedPath],
) -> Result<Vec<RelativePath>, StateError> {
    let mut paths = Vec::new();
    for staged_path in staged {
        let source = match &staged_path.kind {
            StagedKind::Delete => &staged_path.path,
            StagedKind::Move { from } => from,
            _ => continue,
        };
        for (file, _) in files_at_or_below(repository, current, source).await? {
            paths.push(file);
        }
    }
    Ok(paths)
}

/// Releases, after a push, the locks the caller holds on the files the revisions `accepted` the
/// remote took on `branch` change, each against its first parent, and on `extra`, the files other
/// work made abandoned or published. A file that is still staged, dirty or carried by a pending
/// merge in the workspace, which is checked only where the workspace is on `branch`, keeps its
/// lock.
///
/// The files are the union over the revisions, so a file changed in one and changed back in a
/// later one is released. A failure is a warning: the push has landed, and `lore lock release`
/// frees what is left.
pub async fn release_pushed(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    accepted: &[Hash],
    extra: Vec<RelativePath>,
) {
    if (accepted.is_empty() && extra.is_empty()) || execution_context().globals().dry_run() {
        return;
    }
    if let Err(error) = release_pushed_inner(repository, branch, accepted, extra).await {
        lore_warn!(
            "The push landed, but releasing the locks of the files it published failed; `lore lock \
             release` frees them: {error}"
        );
    }
}

async fn release_pushed_inner(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    accepted: &[Hash],
    extra: Vec<RelativePath>,
) -> Result<(), ReleaseError> {
    let mut paths: HashMap<String, RelativePath> = HashMap::new();
    for revision in accepted {
        let state = State::deserialize(repository.clone(), *revision)
            .await
            .forward_any::<ReleaseError>("reading a pushed revision")?;
        for path in changed_files(repository, state.parent_self(), *revision)
            .await
            .forward_any::<ReleaseError>("listing the files a pushed revision changes")?
        {
            paths.insert(path.as_str().to_string(), path);
        }
    }
    for path in extra {
        paths.insert(path.as_str().to_string(), path);
    }
    if paths.is_empty() {
        return Ok(());
    }
    // A workspace on the pushed branch keeps the locks of what it still has staged, dirty or
    // carried.
    if repository.require_path().is_ok()
        && let Ok((_, workspace_branch)) = crate::instance::load_current_anchor(repository).await
        && workspace_branch == branch
    {
        let (current, staged, _) = State::deserialize_current_and_staged(repository.clone())
            .await
            .forward_any::<ReleaseError>("reading the workspace")?;
        let staged = staged.unwrap_or_else(|| current.clone());
        let mut pending = pending_files(repository, &current, &staged)
            .await
            .forward_any::<ReleaseError>("listing the staged files")?;
        pending.extend(carried_unchanged(repository).await);
        for path in pending {
            paths.remove(path.as_str());
        }
    }
    let paths = paths.into_values().collect::<Vec<_>>();
    if paths.is_empty() {
        return Ok(());
    }
    let held = held_by_caller(repository, branch, &paths).await?;
    if held.is_empty() {
        return Ok(());
    }
    let count = held.len();
    held.release(repository).await?;
    lore_info!("Released {count} lock(s)");
    Ok(())
}
