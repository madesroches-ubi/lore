// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_error_set::prelude::*;
use serde::Serialize;

use crate::attributes::AttributesError;
use crate::attributes::Decision;
use crate::attributes::Excluded;
use crate::attributes::Placement;
use crate::attributes::RulePair;
use crate::attributes::Rules;
use crate::event;
use crate::interface::LoreArray;
use crate::interface::LoreString;
use crate::repository::RepositoryContext;
use crate::state::State;
use crate::util::path::RelativePath;
use crate::util::serde::u8_as_bool;

/// One attribute of a path as the rules of one side decide it.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileAttribute {
    /// Set when the rules are those of the staged side, the working tree's `.loreattributes`,
    /// and clear when they are those of the current revision.
    #[serde(with = "u8_as_bool")]
    pub staged: u8,
    /// The attribute.
    pub key: LoreString,
    /// Set when the deciding line sets the attribute, and clear when it unsets it.
    #[serde(with = "u8_as_bool")]
    pub set: u8,
    /// The 1-based number of the deciding line in `.loreattributes`.
    pub line: u32,
    /// The pattern of the deciding line, as authored.
    pub pattern: LoreString,
}

/// Data for the event reporting the attributes of one path.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileAttributesEventData {
    /// The path, relative to the repository root.
    pub path: LoreString,
    /// Set when the staged tree holds the path as a directory. Clear for a path the tree lacks and
    /// for an excluded path.
    #[serde(with = "u8_as_bool")]
    pub directory: u8,
    /// Set when the path is inside a link or a layer, where the root `.loreattributes` does not
    /// apply and no attribute is reported.
    #[serde(with = "u8_as_bool")]
    pub excluded: u8,
    /// Set when either side sets `lockable` on the path.
    #[serde(with = "u8_as_bool")]
    pub lockable: u8,
    /// Set when the current revision commits a `.loreattributes`.
    #[serde(with = "u8_as_bool")]
    pub current_rules: u8,
    /// Set when the working tree's `.loreattributes` is staged, and read as the staged side.
    #[serde(with = "u8_as_bool")]
    pub staged_rules: u8,
    /// The attributes each side's rules decide for the path, the current side's first.
    pub attributes: LoreArray<LoreFileAttribute>,
}

/// Appends the attributes of `rules` for `path` to `out`, in the form an event carries, and
/// returns whether they set `lockable`. `scratch` holds the decisions, and is emptied first.
fn side_attributes<'rules>(
    rules: Option<&'rules Rules>,
    staged: bool,
    path: &RelativePath,
    is_directory: bool,
    scratch: &mut Vec<Decision<'rules>>,
    out: &mut Vec<LoreFileAttribute>,
) -> bool {
    let mut lockable = false;
    scratch.clear();
    if let Some(rules) = rules {
        rules.decisions(path, is_directory, scratch);
    }
    for decision in scratch.iter() {
        lockable |= decision.locks();
        out.push(LoreFileAttribute {
            staged: u8::from(staged),
            key: decision.key.into(),
            set: u8::from(decision.set),
            line: decision.line as u32,
            pattern: decision.pattern.into(),
        });
    }
    lockable
}

/// Reports, in a [`LoreFileAttributesEventData`] event for each of `paths`, the attributes the
/// rules of the current revision and those of the staged `.loreattributes` set on it, with the
/// line that decided each.
///
/// A path in a link or a layer is reported excluded, with no attribute: the root
/// `.loreattributes` of the outer repository does not apply there.
pub(crate) async fn attributes(
    repository: Arc<RepositoryContext>,
    paths: Vec<String>,
) -> Result<(), AttributesError> {
    let root = repository.require_path()?;
    let relative_paths = paths
        .iter()
        .map(|path| RelativePath::new_from_user_path(root, path))
        .collect::<Result<Vec<_>, _>>()
        .forward::<AttributesError>("resolving the paths")?;

    let (current_revision, _branch) =
        crate::instance::load_current_anchor(&repository)
            .await
            .forward_any::<AttributesError>("deserializing current anchor")?;
    let staged_revision = crate::instance::load_staged_revision(&repository)
        .await
        .ok()
        .flatten()
        .unwrap_or(current_revision);
    let current = State::deserialize(repository.clone(), current_revision)
        .await
        .forward_any::<AttributesError>("deserializing the current state")?;
    let staged = State::deserialize_staged(repository.clone(), staged_revision, current_revision)
        .await
        .forward_any::<AttributesError>("deserializing the staged state")?;

    let rules = RulePair::new(&repository, &current, &staged)
        .await
        .forward::<AttributesError>("loading .loreattributes")?;
    let excluded_paths = Excluded::load(&repository)
        .await
        .forward::<AttributesError>("loading the layers")?;

    let mut scratch = Vec::new();
    for path in relative_paths {
        let placement = excluded_paths
            .place(&repository, &staged, &path)
            .await
            .forward::<AttributesError>("checking for a link or a layer")?;
        let excluded = placement == Placement::Excluded;
        let directory = placement == Placement::Directory;
        let mut attributes = Vec::new();
        let mut lockable = false;
        if !excluded {
            lockable |= side_attributes(
                rules.current(),
                false,
                &path,
                directory,
                &mut scratch,
                &mut attributes,
            );
            lockable |= side_attributes(
                rules.staged(),
                true,
                &path,
                directory,
                &mut scratch,
                &mut attributes,
            );
        }
        event::LoreEvent::FileAttributes(LoreFileAttributesEventData {
            path: path.as_str().into(),
            directory: u8::from(directory),
            excluded: u8::from(excluded),
            lockable: u8::from(lockable),
            current_rules: u8::from(rules.current().is_some()),
            staged_rules: u8::from(rules.staged().is_some()),
            attributes: LoreArray::from_vec(attributes),
        })
        .send();
    }
    Ok(())
}

/// Boxed version of [`attributes`] for cross-crate use.
pub fn attributes_boxed(
    repository: Arc<RepositoryContext>,
    paths: Vec<String>,
) -> crate::BoxFuture<'static, Result<(), AttributesError>> {
    Box::pin(attributes(repository, paths))
}
