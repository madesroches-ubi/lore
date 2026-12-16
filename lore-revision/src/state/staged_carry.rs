// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What a staged state carries across a change of the current revision: the staged paths it
//! holds, how each stands against the revision a sync moves to, and their staging again on top of
//! that revision.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use lore_base::lore_warn;
use lore_error_set::prelude::*;

use super::Node;
use super::State;
use super::StateError;
use crate::change::FileAction;
use crate::filter::FilterMode;
use crate::fs::filesystem_provider::InstanceOperationImpl;
use crate::interface::LoreArray;
use crate::interface::LoreString;
use crate::lore::Hash;
use crate::node::NodeID;
use crate::node::ROOT_NODE;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::stage::StageOptions;
use crate::util::path::RelativePath;

/// What a staged state holds at a path.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum StagedKind {
    /// A modification of a file, of its content, its mode, or neither.
    Modify,
    /// A file added, or copied from another path.
    Add,
    /// A directory added, whose files are staged apart.
    AddDirectory,
    /// A file or a directory deleted.
    Delete,
    /// A file or a directory moved from the path `from`.
    Move { from: RelativePath },
    /// A change a carry does not re-create: a link, a merge, a conflict.
    Unsupported,
}

/// A change a staged state holds at `path`, which a carry stages again.
#[derive(Clone, Debug)]
pub(crate) struct StagedPath {
    pub path: RelativePath,
    pub kind: StagedKind,
}

/// The staged changes `staged` holds against its first parent, the revision it is staged on,
/// ordered by path so that a directory comes before what is below it.
///
/// A path below a deleted or moved directory is left out: the change to the directory carries it.
/// The files staged below a moved directory, which the diff does not report, are found apart
/// ([`staged_files_below`]).
/// A directory that only holds staged files carries nothing of its own.
///
/// With a `scope`, only the changes at or below it are read, each spelled from it, and a change
/// that has one end outside it is reported by the end inside. The files staged below a moved
/// directory are found whole, whatever the scope.
pub(crate) async fn collect_staged_paths(
    repository: &Arc<RepositoryContext>,
    staged: &Arc<State>,
    scope: Option<RelativePath>,
) -> Result<Vec<StagedPath>, StateError> {
    let current = State::deserialize(repository.clone(), staged.parent_self()).await?;
    let changes = super::diff_collect(
        repository.clone(),
        current.clone(),
        repository.clone(),
        staged.clone(),
        scope,
        FilterMode::CHANGES,
    )
    .await?;

    let mut carried: Vec<StagedPath> = Vec::new();
    let mut covered: HashSet<String> = HashSet::new();
    for change in changes.iter().filter(|change| change.flags.is_stage()) {
        let path = change.path().clone();
        if below_covered(&covered, &path) {
            continue;
        }
        let side = change.resolved_side();
        let directory = side.flags.is_directory();
        let kind = if side.is_link()
            || change.from.is_link()
            || change.flags.is_merge()
            || change.flags.is_conflict()
        {
            StagedKind::Unsupported
        } else {
            match change.action {
                FileAction::Keep if directory => continue,
                FileAction::Keep => StagedKind::Modify,
                FileAction::Add | FileAction::Copy if directory => StagedKind::AddDirectory,
                FileAction::Add | FileAction::Copy => StagedKind::Add,
                FileAction::Delete => StagedKind::Delete,
                FileAction::Move => match change.move_source() {
                    Some(from) => StagedKind::Move { from: from.clone() },
                    None => StagedKind::Unsupported,
                },
                FileAction::Graft => StagedKind::Unsupported,
            }
        };
        if directory && matches!(kind, StagedKind::Delete | StagedKind::Move { .. }) {
            covered.insert(path.as_lowercase_str().to_owned());
        }
        if directory && matches!(kind, StagedKind::Move { .. }) {
            staged_files_below(repository, &current, staged, &path, &mut carried).await?;
        }
        carried.push(StagedPath { path, kind });
    }
    Ok(carried)
}

/// Whether `path` lies below a directory of `covered`, which holds lowercase paths. Looks up each
/// ancestor of `path` rather than keeping the last covered directory: the changes are ordered by
/// their spelled path, which puts `a/b.txt` between `a/b` and `a/b/c`, and `covered` compares paths
/// ignoring case.
fn below_covered(covered: &HashSet<String>, path: &RelativePath) -> bool {
    if covered.is_empty() {
        return false;
    }
    let lowercase = path.as_lowercase_str();
    lowercase
        .match_indices('/')
        .any(|(at, _)| covered.contains(&lowercase[..at]))
}

/// Adds to `carried` the files staged below the directory `staged` holds at `directory`, which was
/// moved: a file added or copied, one staged as modified, and one whose content or mode differs
/// from what `current` holds. The diff reports the move of the directory alone. A file staged only
/// as moved with it, which a stage of it as unchanged leaves as it is, needs nothing of its own:
/// the move staged again covers it. A file staged as deleted below it is carried as a delete, which
/// [`restage_carried`] stages after the move, as nothing else marks it.
///
/// A node renamed below the directory, or moved there from another parent, keeps its node and its
/// content, so the move staged again would put it back where it stood; a directory deleted below
/// it would come back with the move. Each is added as [`StagedKind::Unsupported`], for the sync to
/// refuse, and the walk stops there.
///
/// A child that carries no staged flag holds nothing staged, below it neither, as the staged flag
/// climbs to the ancestors: it is skipped before its name is read.
async fn staged_files_below(
    repository: &Arc<RepositoryContext>,
    current: &Arc<State>,
    staged: &Arc<State>,
    directory: &RelativePath,
    carried: &mut Vec<StagedPath>,
) -> Result<(), StateError> {
    let located = staged
        .locate_node(repository.clone(), directory.as_str())
        .await?;
    let mut pending = vec![(directory.clone(), located.identity().node)];
    while let Some((parent, parent_node)) = pending.pop() {
        for (child_id, child) in staged
            .node_children_with_node(repository.clone(), parent_node)
            .await?
        {
            if child.is_link() || !child.is_staged() {
                continue;
            }
            let unsupported = if child.is_deleted() {
                !child.is_file()
            } else {
                !child.is_added()
                    && !child.is_staged_copy()
                    && child.is_staged_move()
                    && moved_apart(repository, (current, staged), child_id, parent_node).await?
            };
            if unsupported {
                let name = staged.node_name_clone(repository.clone(), child_id).await?;
                carried.push(StagedPath {
                    path: parent.join(&name),
                    kind: StagedKind::Unsupported,
                });
                return Ok(());
            }
            let kind = if child.is_deleted() {
                Some(StagedKind::Delete)
            } else if child.is_directory() {
                child.is_added().then_some(StagedKind::AddDirectory)
            } else if child.is_added() || child.is_staged_copy() {
                Some(StagedKind::Add)
            } else if child.is_staged_modify() || {
                let held = current.node(repository.clone(), child_id).await?;
                held.address != child.address || held.mode != child.mode
            } {
                Some(StagedKind::Modify)
            } else {
                continue;
            };
            let name = staged.node_name_ref(repository.clone(), child_id).await?;
            let path = parent.join(&*name);
            drop(name);
            if child.is_directory() {
                if let Some(kind) = kind {
                    carried.push(StagedPath {
                        path: path.clone(),
                        kind,
                    });
                }
                pending.push((path, child_id));
            } else if let Some(kind) = kind {
                carried.push(StagedPath { path, kind });
            }
        }
    }
    Ok(())
}

/// Whether `node`, staged as moved below the parent `parent` in `staged`, stands elsewhere in
/// `current`: below another parent, or under another name.
pub(crate) async fn moved_apart(
    repository: &Arc<RepositoryContext>,
    (current, staged): (&Arc<State>, &Arc<State>),
    node: NodeID,
    parent: NodeID,
) -> Result<bool, StateError> {
    if current.node(repository.clone(), node).await?.parent != parent {
        return Ok(true);
    }
    let name = staged.node_name_clone(repository.clone(), node).await?;
    Ok(!current
        .node_name_is(repository.clone(), node, &name)
        .await?)
}

/// How the revision a sync moves to holds a path the current revision holds, or holds not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IncomingChange {
    /// The two revisions hold the same at the path, or nothing at it.
    None,
    /// The target revision holds a node there, the current revision none.
    Added,
    /// The target revision holds no node there, the current revision one.
    Deleted,
    /// Both hold a node there, with another content or another mode.
    Modified,
}

/// How `target` holds `path` against `current`. Two directories at the path count as the same,
/// whatever they hold: the changes below a staged directory are read apart
/// ([`touched_staged_directories`]).
pub(crate) async fn incoming_change(
    repository: &Arc<RepositoryContext>,
    current: &Arc<State>,
    target: &Arc<State>,
    path: &RelativePath,
) -> Result<IncomingChange, StateError> {
    let held = node_at(repository, current, path).await?;
    let incoming = node_at(repository, target, path).await?;
    Ok(match (held, incoming) {
        (None, None) => IncomingChange::None,
        (None, Some(_)) => IncomingChange::Added,
        (Some(_), None) => IncomingChange::Deleted,
        (Some(held), Some(incoming)) => {
            if held.is_directory() && incoming.is_directory() {
                IncomingChange::None
            } else if held.is_file() != incoming.is_file()
                || held.address.hash != incoming.address.hash
                || crate::util::fs::mode_changed(held.mode, incoming.mode)
            {
                IncomingChange::Modified
            } else {
                IncomingChange::None
            }
        }
    })
}

/// The staged directory deletes and the sources of the staged directory moves whose files a sync
/// target changes, and where it moves the paths staged as deleted: what
/// [`touched_staged_directories`] answers.
#[derive(Default)]
pub(crate) struct TouchedDirectories {
    /// The lowercase paths staged as deleted, each with whether the target moves the path away or
    /// changes something below it.
    deleted: HashMap<String, bool>,
    /// The lowercase paths of the directories staged as moved from, each with whether the target
    /// changes it or something below it.
    moved: HashMap<String, bool>,
    /// Where the target moves the paths staged as deleted, and the files below them, to: each
    /// destination, with the directory a file below one stands below where it moves with it.
    deleted_moved_to: Vec<(RelativePath, Option<RelativePath>)>,
    /// The lowercase paths of the directories the target adds.
    added_directories: HashSet<String>,
}

impl TouchedDirectories {
    /// Whether the target moves `path`, staged as deleted, away, or changes something below it. A
    /// file it deletes below is no change, as the staged delete of the directory deletes it too.
    pub(crate) fn moves_or_changes_deleted(&self, path: &RelativePath) -> bool {
        self.deleted
            .get(path.as_lowercase_str())
            .is_some_and(|touched| *touched)
    }

    /// Where the target moves the paths staged as deleted to, without one below another: a file's
    /// destination, and a directory's, which the files moved with it name, where the target adds
    /// it. A file moved apart from the directory staged as deleted it stood below is answered at
    /// its own destination.
    pub(crate) fn deleted_moved_to(&self) -> Vec<RelativePath> {
        RelativePath::dedup_to_supersets(
            self.deleted_moved_to
                .iter()
                .map(|(destination, directory)| match directory {
                    Some(directory)
                        if self
                            .added_directories
                            .contains(directory.as_lowercase_str()) =>
                    {
                        directory.clone()
                    }
                    _ => destination.clone(),
                })
                .collect(),
        )
    }

    /// Whether the target moves or deletes `directory`, the source of a staged move, or changes
    /// something below it.
    pub(crate) fn at_or_below_moved(&self, directory: &RelativePath) -> bool {
        self.moved
            .get(directory.as_lowercase_str())
            .is_some_and(|touched| *touched)
    }
}

/// Which of the staged deletes and the sources of the staged directory moves of `staged_paths` the
/// changes `target` makes against `current` touch: a delete whose path the target moves away, and
/// a directory whose files no staged path of their own stands for. A move away is told from a
/// delete by the diff's pairing of the two ends of a move, which gives the destination too. The
/// source of a staged move that names a file is answered too, as touched by nothing below it, and
/// the caller asks only for directories.
///
/// Reads one diff of the whole tree, which pairs a move out of a directory with its destination as
/// a diff below the directory cannot, and looks each change's paths up among the directories by
/// their ancestors, so the cost grows with the changes and not with the directories as well. Diffs
/// nothing where `staged_paths` holds no delete and no move.
pub(crate) async fn touched_staged_directories(
    repository: &Arc<RepositoryContext>,
    current: &Arc<State>,
    target: &Arc<State>,
    staged_paths: &[StagedPath],
) -> Result<TouchedDirectories, StateError> {
    let mut touched = TouchedDirectories::default();
    for staged in staged_paths {
        match &staged.kind {
            StagedKind::Delete => {
                touched
                    .deleted
                    .insert(staged.path.as_lowercase_str().to_owned(), false);
            }
            StagedKind::Move { from } => {
                touched
                    .moved
                    .insert(from.as_lowercase_str().to_owned(), false);
            }
            _ => {}
        }
    }
    if touched.deleted.is_empty() && touched.moved.is_empty() {
        return Ok(touched);
    }
    let changes = super::diff_collect(
        repository.clone(),
        current.clone(),
        repository.clone(),
        target.clone(),
        None,
        FilterMode::CHANGES,
    )
    .await?;
    for change in &changes {
        if change.action == FileAction::Keep && change.resolved_side().flags.is_directory() {
            continue;
        }
        let deletes = change.action == FileAction::Delete;
        if change.action == FileAction::Add && change.resolved_side().flags.is_directory() {
            touched
                .added_directories
                .insert(change.path().as_lowercase_str().to_owned());
        }
        if let Some(from) = change.relocated_from() {
            let lowercase = from.as_lowercase_str();
            let directory = if let Some(deleted) = touched.deleted.get_mut(lowercase) {
                *deleted = true;
                Some(None)
            } else {
                // The diff reports a directory move as a delete and an add, with the move of each
                // file below it: the directory's destination is read from its files'.
                lowercase
                    .match_indices('/')
                    .position(|(at, _)| touched.deleted.contains_key(&lowercase[..at]))
                    .map(|depth| moved_directory(from, depth + 1, change.path()))
            };
            if let Some(directory) = directory {
                touched
                    .deleted_moved_to
                    .push((change.path().clone(), directory));
            }
        }
        for path in std::iter::once(change.path()).chain(change.relocated_from()) {
            let lowercase = path.as_lowercase_str();
            if let Some(moved) = touched.moved.get_mut(lowercase) {
                *moved = true;
            }
            for (at, _) in lowercase.match_indices('/') {
                let ancestor = &lowercase[..at];
                if let Some(moved) = touched.moved.get_mut(ancestor) {
                    *moved = true;
                }
                if !deletes && let Some(deleted) = touched.deleted.get_mut(ancestor) {
                    *deleted = true;
                }
            }
        }
    }
    Ok(touched)
}

/// Where the file `from` moves the directory of its first `depth` names to, where it moves to `to`
/// with it, keeping its names below it: the directory `to` stands below. `None` where `to` keeps
/// not those names, or where the directory would be the root.
fn moved_directory(from: &RelativePath, depth: usize, to: &RelativePath) -> Option<RelativePath> {
    let (at, _) = from.as_str().match_indices('/').nth(depth - 1)?;
    let below = &from.as_str()[at..];
    let to = to.as_str();
    let kept = to.len().checked_sub(below.len())?;
    (kept > 0 && to.ends_with(below)).then(|| RelativePath::new_from_clean_parts(&to[..kept], ""))
}

/// The node `state` holds at `path`, `None` where it holds none.
pub(crate) async fn node_at(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    path: &RelativePath,
) -> Result<Option<Node>, StateError> {
    let Some(held) = state
        .locate_held_node_below_if_present(repository.clone(), ROOT_NODE, path.as_str())
        .await?
    else {
        return Ok(None);
    };
    Ok(Some(held.read().await?))
}

/// The options [`restage_carried`] stages a batch of carried paths with.
#[derive(Clone, Copy)]
enum BatchOptions {
    /// An added directory, without its children.
    WithoutChildren,
    /// A file, unchanged or not.
    Unchanged,
    /// A path whose dirty files alone are taken.
    DirtyOnly,
    /// A path a scan finds deleted.
    Scanned,
}

impl BatchOptions {
    /// The options of the batch, from `unchanged`, the options of a carried file.
    fn of(self, unchanged: StageOptions) -> StageOptions {
        match self {
            BatchOptions::WithoutChildren => StageOptions {
                no_children: true,
                ..unchanged
            },
            BatchOptions::Unchanged => unchanged,
            BatchOptions::DirtyOnly => StageOptions {
                unchanged: false,
                ..unchanged
            },
            BatchOptions::Scanned => StageOptions {
                unchanged: false,
                scan: true,
                ..unchanged
            },
        }
    }
}

/// Stages `carried` again into `state`, the state staged on `state_current`, and answers the
/// signature of the staged state. Neither stores an anchor, which the caller does once.
///
/// A move is staged first, since a stage takes paths alone, and its destination is staged after
/// it. A file staged as unchanged stays staged as such: every path is staged with the unchanged
/// option, which leaves a file with a change as the stage of a changed file does. A staged delete
/// of a path `state_current` holds no more is dropped, nothing being left to delete.
///
/// A path that cannot be staged again is reported and skipped: the revision it stands against has
/// been realized already, and a sync that failed here would leave the working tree on it. The
/// paths skipped are answered with the signature, for the caller to mark dirty, since the dirty
/// carry leaves a staged node out and nothing else tracks them. A move that fails skips its source
/// as well as its destination, the source being held by no staged node. A state left with nothing
/// staged or dirty answers the revision of `state_current`, which no anchor is stored for.
pub(crate) async fn restage_carried(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    operation: &Arc<InstanceOperationImpl>,
    state_current: &Arc<State>,
    state: &Arc<State>,
    carried: &[StagedPath],
) -> Result<(Hash, Vec<RelativePath>), StateError> {
    let current_revision = state_current.revision();
    let options = StageOptions {
        unchanged: true,
        ..Default::default()
    };
    let mut skipped: Vec<RelativePath> = Vec::new();

    for staged in carried {
        let StagedKind::Move { from } = &staged.kind else {
            continue;
        };
        if let Err(err) = crate::file::stage::stage_move_into(
            repository,
            (current_revision, state),
            Some(operation),
            (from, &staged.path),
            options,
            None,
        )
        .await
        {
            lore_warn!(
                "Failed to keep the move of {from} to {} staged: {err}",
                staged.path
            );
            skipped.push(from.clone());
            skipped.push(staged.path.clone());
        }
    }

    // Added directories are staged first, then the rest. Paths staged with the same options are
    // staged in one call, which loads and serializes the layers once. Only a batch that fails is
    // staged again one path at a time, to skip the paths that cannot be staged and keep the
    // others.
    let mut whole: Vec<&RelativePath> = Vec::new();
    // A move's destination is staged without `unchanged`, which would scan the directory in full
    // and stage what lies there unstaged: a file on disk with no node, or a child added dirty only.
    // Without it, a stage takes the dirty files only.
    let mut dirty_only: Vec<&RelativePath> = Vec::new();
    // A delete is staged with a scan and without `unchanged`: a directory staged as deleted is
    // marked dirty nowhere, so only a scan finds it gone.
    let mut deleted: Vec<&RelativePath> = Vec::new();
    let mut without_children: Vec<&RelativePath> = Vec::new();
    for staged in carried {
        if matches!(staged.kind, StagedKind::Move { .. }) && skipped.contains(&staged.path) {
            continue;
        }
        match staged.kind {
            StagedKind::Move { .. } => dirty_only.push(&staged.path),
            StagedKind::Modify | StagedKind::Add => whole.push(&staged.path),
            StagedKind::AddDirectory => without_children.push(&staged.path),
            StagedKind::Delete => {
                // A file deleted below a moved directory is held by `state`, once the move is
                // staged, and by `state_current` at its old path alone.
                if node_at(repository, state_current, &staged.path)
                    .await?
                    .is_some()
                    || node_at(repository, state, &staged.path).await?.is_some()
                {
                    deleted.push(&staged.path);
                }
            }
            StagedKind::Unsupported => {}
        }
    }
    let root = repository.require_path().map_err(|err| {
        StateError::internal(format!("Failed to place paths in the working tree: {err}"))
    })?;
    let stage_batch = async |batch: &[&RelativePath], options: StageOptions| {
        let mut paths = Vec::with_capacity(batch.len());
        for path in batch {
            let absolute = path.to_absolute_path(root).map_err(|err| {
                StateError::internal(format!("Failed to place {path} in the working tree: {err}"))
            })?;
            paths.push(LoreString::from(absolute.to_string_lossy().as_ref()));
        }
        Ok::<_, StateError>(
            crate::file::stage::stage_carried(
                repository.clone(),
                token,
                crate::file::stage::CarriedStage {
                    operation,
                    state_current: state_current.clone(),
                    state: state.clone(),
                },
                LoreArray::from_vec(paths),
                options,
            )
            .await,
        )
    };
    // Each batch names its options rather than holding them, so the batches the loop holds across
    // its stages stay small.
    for (batch, batch_options) in [
        (without_children, BatchOptions::WithoutChildren),
        (whole, BatchOptions::Unchanged),
        (dirty_only, BatchOptions::DirtyOnly),
        (deleted, BatchOptions::Scanned),
    ] {
        let options = batch_options.of(options);
        if batch.is_empty() || stage_batch(&batch, options).await?.is_ok() {
            continue;
        }
        for path in batch {
            if let Err(err) = stage_batch(&[path], options).await? {
                lore_warn!("Failed to keep {path} staged: {err}");
                skipped.push(path.clone());
            }
        }
    }

    if !state.is_merge_or_cherry_pick_or_revert()
        && !state
            .node_has_staged_or_dirty_children(repository.clone(), ROOT_NODE)
            .await?
    {
        return Ok((current_revision, skipped));
    }
    state.reparent_onto(current_revision);
    let signature = state.serialize(repository.clone(), token).await?;
    Ok((signature, skipped))
}

/// Stages the files at `paths` again as unchanged, on top of the staged anchor the instance holds,
/// and stores the anchor. A path the current revision holds no file at is left out, there being
/// nothing to stage unchanged.
///
/// For a commit that leaves unchanged files staged, and a merge that carried them.
pub(crate) async fn restage_unchanged(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    operation: &Arc<InstanceOperationImpl>,
    paths: Vec<RelativePath>,
) -> Result<(), StateError> {
    let (state_current, state_staged, _branch) =
        State::deserialize_current_and_staged(repository.clone()).await?;
    let current_revision = state_current.revision();
    let state = match state_staged {
        Some(state) => state,
        None => State::deserialize(repository.clone(), current_revision).await?,
    };
    let mut carried = Vec::with_capacity(paths.len());
    for path in paths {
        if node_at(repository, &state_current, &path)
            .await?
            .is_some_and(|node| node.is_file())
        {
            carried.push(StagedPath {
                path,
                kind: StagedKind::Modify,
            });
        }
    }
    if carried.is_empty() {
        return Ok(());
    }
    let (signature, skipped) = restage_carried(
        repository,
        token,
        operation,
        &state_current,
        &state,
        &carried,
    )
    .await?;
    if !crate::lore::execution_context().globals().dry_run() {
        let anchor = if signature == current_revision {
            Hash::default()
        } else {
            signature
        };
        crate::instance::store_staged_anchor(repository, anchor)
            .await
            .forward::<StateError>("Failed to serialize staged anchor")?;
    }
    if !skipped.is_empty() && !crate::lore::execution_context().globals().dry_run() {
        crate::file::dirty::dirty_relative_paths_in_operation(
            operation,
            repository.clone(),
            skipped,
            None,
        )
        .await
        .forward::<StateError>("Failed to keep the paths left unstaged dirty")?;
    }
    Ok(())
}
