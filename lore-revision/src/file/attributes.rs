// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_error_set::prelude::*;
use serde::Serialize;

use crate::attributes::AttributesError;
use crate::attributes::Excluded;
use crate::attributes::LOCKABLE;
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
    /// Set when the path is a directory.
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

/// The attributes of `rules` for `path`, in the form an event carries.
fn side_attributes(
    rules: Option<&Rules>,
    staged: bool,
    path: &RelativePath,
    is_directory: bool,
) -> Vec<LoreFileAttribute> {
    rules
        .into_iter()
        .flat_map(|rules| rules.decisions(path, is_directory))
        .map(|decision| LoreFileAttribute {
            staged: u8::from(staged),
            key: decision.key.into(),
            set: u8::from(decision.set),
            line: decision.line as u32,
            pattern: decision.pattern.into(),
        })
        .collect()
}

/// Whether `path` is a directory in `state`, where it holds one there.
async fn is_directory(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    path: &RelativePath,
) -> Result<bool, AttributesError> {
    let found = match state.locate_node(repository.clone(), path.as_str()).await {
        Ok(found) if found.is_valid_or_root() => found,
        Ok(_) => return Ok(false),
        Err(error) if error.is_node_not_found() => return Ok(false),
        Err(error) => {
            return Err(AttributesError::internal_with_context(
                error,
                "finding the path",
            ));
        }
    };
    let node = found
        .held((repository.clone(), state.clone()))
        .read()
        .await
        .forward_any::<AttributesError>("reading the path's node")?;
    Ok(node.is_directory())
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
        .forward::<AttributesError>("invalid path")?;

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

    for path in relative_paths {
        let excluded = excluded_paths
            .contains(&repository, &staged, &path)
            .await
            .forward::<AttributesError>("checking for a link or a layer")?;
        let directory = is_directory(&repository, &staged, &path).await?;
        let mut attributes = Vec::new();
        if !excluded {
            attributes.extend(side_attributes(rules.current(), false, &path, directory));
            attributes.extend(side_attributes(rules.staged(), true, &path, directory));
        }
        let lockable = attributes
            .iter()
            .any(|attribute| attribute.set != 0 && attribute.key.as_str() == LOCKABLE);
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
