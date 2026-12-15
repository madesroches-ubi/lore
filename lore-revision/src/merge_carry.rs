// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//
//! Carry blob for forwarding dirty-only tracking and staged unchanged files across a `branch
//! merge`.
//!
//! `merge start` refuses to run when the staged state holds staged nodes that
//! carry a change, but tolerates dirty-only tracking and files staged as
//! unchanged. To preserve them the caller snapshots their paths and stashes
//! them — together with the two revisions about to be merged — under a
//! dedicated mutable-store key, each path with the [`CarryKind`] that says how
//! it is restored. The merge then proceeds with a pruned staged state (so its
//! merkle tree is clean, same invariant as `commit`).
//!
//! Whenever a commit completes, [`take_matching`] consults the carry. If the
//! revisions stored in the blob match the committed state's parents, the
//! paths are returned to be replayed against the freshly committed revision:
//! dirty ones via `file::dirty::dirty_relative_paths`, staged unchanged ones
//! staged again as unchanged — rebuilding the tracking on top of the merge.
//! The carry is always cleared on commit; `merge abort` restores the same
//! tracking and also clears it. `merge restart` does nothing — the carry
//! persists across restarts because the merge parents haven't changed.

use std::sync::Arc;

use bytes::Bytes;
use lore_base::types::Hash;
use lore_error_set::prelude::*;
use lore_storage::store_types::KeyType;
use zerocopy::FromBytes;
use zerocopy::Immutable;
use zerocopy::IntoBytes;

use crate::errors::UnhandledError;
use crate::hash::hash_function;
use crate::immutable;
use crate::lore::Address;
use crate::lore::Context;
use crate::lore_debug;
use crate::repository::RepositoryContext;
use crate::util::path::RelativePath;

/// Mutable-store key tag for the carry. The repository id is already the
/// partition the mutable store reads/writes against, so it does not need
/// to be part of the key derivation — the carry is per-repository.
const MERGE_DIRTY_TRACKING: &str = "merge-dirty-tracking";

/// Magic + version on the immutable blob.
const BLOB_MAGIC: u32 = u32::from_le_bytes(*b"MDTB");
const BLOB_VERSION: u32 = 2;

/// The version of a blob that holds paths alone, every one of them dirty.
const BLOB_VERSION_DIRTY_ONLY: u32 = 1;

/// How a carried path is restored once the merge is committed or aborted.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CarryKind {
    /// Marked dirty again.
    Dirty,
    /// Staged again as a file that carries no change.
    StagedUnchanged,
}

impl CarryKind {
    fn to_byte(self) -> u8 {
        match self {
            CarryKind::Dirty => 0,
            CarryKind::StagedUnchanged => 1,
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(CarryKind::Dirty),
            1 => Some(CarryKind::StagedUnchanged),
            _ => None,
        }
    }
}

/// A path a merge carries, and how it is restored.
#[derive(Clone, Debug, PartialEq)]
pub struct CarriedPath {
    pub path: RelativePath,
    pub kind: CarryKind,
}

impl CarriedPath {
    pub fn dirty(path: RelativePath) -> Self {
        Self {
            path,
            kind: CarryKind::Dirty,
        }
    }

    pub fn staged_unchanged(path: RelativePath) -> Self {
        Self {
            path,
            kind: CarryKind::StagedUnchanged,
        }
    }
}

/// The paths of `carried` to mark dirty, and those to stage again as unchanged.
pub fn split_by_kind(carried: Vec<CarriedPath>) -> (Vec<RelativePath>, Vec<RelativePath>) {
    let mut dirty = Vec::new();
    let mut staged = Vec::new();
    for CarriedPath { path, kind } in carried {
        match kind {
            CarryKind::Dirty => dirty.push(path),
            CarryKind::StagedUnchanged => staged.push(path),
        }
    }
    (dirty, staged)
}

#[repr(C)]
#[derive(Copy, Clone, Default, IntoBytes, FromBytes, Immutable)]
struct BlobHeader {
    magic: u32,
    version: u32,
    parent_self: Hash,
    parent_other: Hash,
    path_count: u32,
    reserved: u32,
}

/// In-memory representation of the carry blob.
#[derive(Clone, Debug)]
pub struct MergeCarry {
    pub parent_self: Hash,
    pub parent_other: Hash,
    pub paths: Vec<CarriedPath>,
}

fn carry_key(repository: &RepositoryContext) -> (Hash, KeyType) {
    let key = hash_function(repository.salt(), MERGE_DIRTY_TRACKING);
    (key, KeyType::Untyped)
}

/// The bytes of the carry blob. A carry whose paths are all dirty is written in the layout of
/// [`BLOB_VERSION_DIRTY_ONLY`], which a client that knows no [`CarryKind`] still reads; a carry
/// with a staged unchanged path is written in that of [`BLOB_VERSION`], a kind byte per path.
#[lore_macro::test_pub]
fn encode(parent_self: Hash, parent_other: Hash, paths: &[CarriedPath]) -> Vec<u8> {
    let has_kinds = paths.iter().any(|p| p.kind != CarryKind::Dirty);
    let header = BlobHeader {
        magic: BLOB_MAGIC,
        version: if has_kinds {
            BLOB_VERSION
        } else {
            BLOB_VERSION_DIRTY_ONLY
        },
        parent_self,
        parent_other,
        path_count: paths.len() as u32,
        reserved: 0,
    };

    let per_path = if has_kinds { 5 } else { 4 };
    let path_bytes_total: usize = paths.iter().map(|p| per_path + p.path.as_str().len()).sum();
    let mut bytes = Vec::with_capacity(size_of::<BlobHeader>() + path_bytes_total);
    bytes.extend_from_slice(header.as_bytes());
    for carried in paths {
        let s = carried.path.as_str();
        let len = s.len() as u32;
        bytes.extend_from_slice(len.as_bytes());
        if has_kinds {
            bytes.push(carried.kind.to_byte());
        }
        bytes.extend_from_slice(s.as_bytes());
    }
    bytes
}

/// Serialize and write the carry blob; store its content hash at the
/// per-instance carry key in the mutable store.
pub async fn store(
    repository: Arc<RepositoryContext>,
    parent_self: Hash,
    parent_other: Hash,
    paths: &[CarriedPath],
) -> Result<(), UnhandledError> {
    let bytes = encode(parent_self, parent_other, paths);

    let address = immutable::write(
        repository.clone(),
        Context::default(),
        Bytes::from(bytes),
        immutable::write_options_from_repository(repository.clone())
            .with_local_cache_priority()
            .with_max_size_chunk(),
    )
    .await
    .forward_any::<UnhandledError>("Failed to write merge dirty-tracking blob")?;

    let (key, key_type) = carry_key(&repository);
    let handle = repository
        .try_write_mutable_store()
        .ok_or_else(|| UnhandledError::internal("Write token required to store merge carry"))?;
    handle
        .store(repository.id, key, address.hash, key_type)
        .await
        .forward_any::<UnhandledError>("Failed to store merge dirty-tracking key")?;

    lore_debug!(
        "Stored merge tracking carry: {} paths, parents {} / {}",
        paths.len(),
        parent_self,
        parent_other,
    );
    Ok(())
}

/// Load the carry blob, if any. Returns `Ok(None)` when no carry exists or
/// the blob is unreadable / malformed (so a corrupt carry never blocks
/// commits — worst case the dirty tracking is dropped, same outcome as a
/// `merge abort` would produce).
pub async fn load(
    repository: Arc<RepositoryContext>,
) -> Result<Option<MergeCarry>, UnhandledError> {
    let (key, key_type) = carry_key(&repository);
    let blob_hash = repository
        .read_mutable_store()
        .load(repository.id, key, key_type)
        .await
        .ok()
        .unwrap_or_default();
    if blob_hash.is_zero() {
        return Ok(None);
    }

    let options = immutable::read_options_from_repository(&repository);
    let Ok(data) = immutable::read(
        repository.clone(),
        Address::zero_context_hash(blob_hash),
        None,
        options,
    )
    .await
    else {
        lore_debug!("Merge dirty-tracking blob {blob_hash} not readable, ignoring");
        return Ok(None);
    };

    Ok(decode(data.as_ref()))
}

/// The carry a blob holds, or `None` when the blob is malformed.
#[lore_macro::test_pub]
fn decode(raw: &[u8]) -> Option<MergeCarry> {
    let header_size = size_of::<BlobHeader>();
    if raw.len() < header_size {
        return None;
    }
    let Ok(header) = BlobHeader::read_from_bytes(&raw[..header_size]) else {
        return None;
    };
    let has_kinds = match header.version {
        BLOB_VERSION => true,
        BLOB_VERSION_DIRTY_ONLY => false,
        _ => return None,
    };
    if header.magic != BLOB_MAGIC {
        return None;
    }

    let mut cursor = header_size;
    let mut paths: Vec<CarriedPath> = Vec::with_capacity(header.path_count as usize);
    for _ in 0..header.path_count {
        if cursor + 4 > raw.len() {
            return None;
        }
        let mut len_bytes = [0u8; 4];
        len_bytes.copy_from_slice(&raw[cursor..cursor + 4]);
        let len = u32::from_le_bytes(len_bytes) as usize;
        cursor += 4;
        let kind = if has_kinds {
            let kind = raw.get(cursor).copied().and_then(CarryKind::from_byte)?;
            cursor += 1;
            kind
        } else {
            CarryKind::Dirty
        };
        if cursor + len > raw.len() {
            return None;
        }
        let Ok(s) = std::str::from_utf8(&raw[cursor..cursor + len]) else {
            return None;
        };
        if let Ok(path) = RelativePath::new_from_initial_path(s) {
            paths.push(CarriedPath { path, kind });
        }
        cursor += len;
    }

    Some(MergeCarry {
        parent_self: header.parent_self,
        parent_other: header.parent_other,
        paths,
    })
}

/// Clear the carry blob's mutable-store key.
pub async fn delete(repository: Arc<RepositoryContext>) -> Result<(), UnhandledError> {
    let (key, key_type) = carry_key(&repository);
    let handle = repository
        .try_write_mutable_store()
        .ok_or_else(|| UnhandledError::internal("Write token required to delete merge carry"))?;
    handle
        .store(repository.id, key, Hash::default(), key_type)
        .await
        .forward_any::<UnhandledError>("Failed to clear merge dirty-tracking key")?;
    Ok(())
}

/// Whether `carry` records the merge of the two revisions `parent_self` and `parent_other`, in
/// either order.
pub fn matches_parents(carry: &MergeCarry, parent_self: Hash, parent_other: Hash) -> bool {
    (carry.parent_self == parent_self && carry.parent_other == parent_other)
        || (carry.parent_self == parent_other && carry.parent_other == parent_self)
}

/// The paths `carry` stages again as unchanged files once the merge is committed or aborted.
pub fn staged_unchanged_paths(carry: &MergeCarry) -> Vec<RelativePath> {
    carry
        .paths
        .iter()
        .filter(|carried| carried.kind == CarryKind::StagedUnchanged)
        .map(|carried| carried.path.clone())
        .collect()
}

/// Takes `paths` out of the carry the repository holds, so that the commit or the abort of the
/// merge doesn't stage them again. Rewrites the carry, and leaves it alone where it holds none of
/// them.
pub async fn remove_paths(
    repository: Arc<RepositoryContext>,
    paths: &[RelativePath],
) -> Result<(), UnhandledError> {
    let Some(carry) = load(repository.clone()).await? else {
        return Ok(());
    };
    let kept: Vec<CarriedPath> = carry
        .paths
        .iter()
        .filter(|carried| {
            !paths
                .iter()
                .any(|path| path.as_lowercase_str() == carried.path.as_lowercase_str())
        })
        .cloned()
        .collect();
    if kept.len() == carry.paths.len() {
        return Ok(());
    }
    store(repository, carry.parent_self, carry.parent_other, &kept).await
}

/// Returns the carry paths if and only if the blob's two parent revisions
/// match the given pair (order-insensitive — the merge state may have
/// recorded them in either slot). Always clears the carry afterwards so a
/// stale blob doesn't outlive the commit that completed.
pub async fn take_matching(
    repository: Arc<RepositoryContext>,
    new_parent_self: Hash,
    new_parent_other: Hash,
) -> Result<Option<Vec<CarriedPath>>, UnhandledError> {
    let Some(carry) = load(repository.clone()).await? else {
        return Ok(None);
    };
    delete(repository).await?;

    let want = [new_parent_self, new_parent_other];
    let have = [carry.parent_self, carry.parent_other];
    let matches =
        (want[0] == have[0] && want[1] == have[1]) || (want[0] == have[1] && want[1] == have[0]);
    if !matches {
        lore_debug!(
            "Merge tracking carry parents {} / {} do not match commit parents {} / {} — discarding",
            carry.parent_self,
            carry.parent_other,
            new_parent_self,
            new_parent_other,
        );
        return Ok(None);
    }
    Ok(Some(carry.paths))
}
