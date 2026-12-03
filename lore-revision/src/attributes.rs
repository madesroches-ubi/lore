// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The attributes a repository's `.loreattributes` file sets on paths.
//!
//! Each line of the file at the repository root is a pattern in the `.loreignore` syntax, followed
//! by attributes: `name` sets one and `-name` unsets it. For each attribute, the last line that
//! matches a path or one of its ancestor directories decides it. Only `lockable` is read.

use std::collections::BTreeSet;
use std::sync::Arc;

use lore_error_set::prelude::*;

use crate::errors::*;
use crate::file::stage::is_path_under_layer_mask;
use crate::filter::FilterLine;
use crate::filter::path_prefixes;
use crate::fs::filesystem_provider::FilesystemProvider;
use crate::immutable;
use crate::immutable::read_options_from_repository;
use crate::layer;
use crate::lore_warn;
use crate::node::ROOT_NODE;
use crate::repository::DOT_LOREATTRIBUTES;
use crate::repository::RepositoryContext;
use crate::repository::VfsType;
use crate::repository::load_repository_config_from_dot_dir;
use crate::state::State;
use crate::state::Stop;
use crate::util::encoding::decode_text_for_parsing;
use crate::util::path::RelativePath;

/// The attribute that marks a path as one a lock guards.
pub const LOCKABLE: &str = "lockable";

#[error_set]
pub enum AttributesError {
    Cancelled,
    Disconnected,
    InvalidArguments,
    InvalidPath,
    Maintenance,
    NoRemote,
    NotAuthenticated,
    NotAuthorized,
    NotConnected,
    NotFound,
    PayloadNotFound,
    SlowDown,
}

/// One attribute a line sets or unsets.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Attribute {
    key: String,
    set: bool,
}

/// One line of the file: its pattern, compiled, and the attributes it sets or unsets.
#[derive(Clone, Debug)]
pub struct AttributeRule {
    line: FilterLine,
    /// The 1-based line number in the file.
    number: usize,
    /// The pattern as authored.
    pattern: String,
    attributes: Vec<Attribute>,
}

/// What decided an attribute of a path: the last line that matches it or an ancestor directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision<'rules> {
    /// The attribute.
    pub key: &'rules str,
    /// Whether the line sets the attribute, and unsets it where false.
    pub set: bool,
    /// The 1-based number of the deciding line in the file.
    pub line: usize,
    /// The pattern of the deciding line, as authored.
    pub pattern: &'rules str,
}

/// The rules of one `.loreattributes` file.
#[derive(Clone, Debug, Default)]
pub struct Rules {
    rules: Vec<AttributeRule>,
    /// The attributes the file mentions, in the order it first mentions them.
    keys: Vec<String>,
}

/// The pattern at the start of `line`, which has no leading whitespace, and the attributes after
/// it. The pattern ends at the first whitespace not preceded by a backslash.
fn split_pattern(line: &str) -> (&str, &str) {
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if character.is_whitespace() && !escaped {
            return line.split_at(index);
        }
        escaped = character == '\\' && !escaped;
    }
    (line, "")
}

/// The refusal of line `number` of the file, for the reason `reason`.
fn refusal(number: usize, reason: impl std::fmt::Display) -> InvalidArguments {
    InvalidArguments {
        reason: format!("{DOT_LOREATTRIBUTES}: line {number}: {reason}"),
    }
}

impl Decision<'_> {
    /// Whether this decision sets `lockable`.
    pub fn locks(&self) -> bool {
        self.set && self.key == LOCKABLE
    }
}

impl Rules {
    /// Parses the bytes of a `.loreattributes` file.
    ///
    /// The whole file is refused with `InvalidArguments`. A decode failure names the file and the
    /// reason; a leading unescaped `!`, a token holding `=` and an empty `-` name the line. A line
    /// with a pattern and no attribute does nothing. The keys the file sets that aren't read are
    /// kept, for [`Self::unknown_keys`], rather than reported.
    pub fn parse(bytes: &[u8]) -> Result<Self, AttributesError> {
        let text = decode_text_for_parsing(bytes).map_err(|error| InvalidArguments {
            reason: format!("{DOT_LOREATTRIBUTES}: {}", error.reason),
        })?;
        let mut parsed = Rules::default();
        for (index, line) in text.lines().enumerate() {
            let number = index + 1;
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (pattern, tokens) = split_pattern(line);
            if pattern.starts_with('!') {
                return Err(refusal(
                    number,
                    "a pattern cannot start with `!`; unset the attribute with `-name`",
                )
                .into());
            }
            let glob = pattern
                .strip_prefix('\\')
                .filter(|rest| rest.starts_with('!'));
            let mut attributes = Vec::new();
            for token in tokens.split_whitespace() {
                if token.contains('=') {
                    return Err(refusal(
                        number,
                        format!("`{token}` assigns a value, which an attribute cannot take"),
                    )
                    .into());
                }
                let (set, key) = match token.strip_prefix('-') {
                    Some(key) => (false, key),
                    None => (true, token),
                };
                if key.is_empty() {
                    return Err(refusal(number, "`-` names no attribute").into());
                }
                if !parsed.keys.iter().any(|known| known == key) {
                    parsed.keys.push(key.to_string());
                }
                attributes.push(Attribute {
                    key: key.to_string(),
                    set,
                });
            }
            if attributes.is_empty() {
                continue;
            }
            parsed.rules.push(AttributeRule {
                line: FilterLine::authored(glob.unwrap_or(pattern)),
                number,
                pattern: pattern.to_string(),
                attributes,
            });
        }
        Ok(parsed)
    }

    /// The attributes the file sets or unsets that aren't read, in order.
    pub fn unknown_keys(&self) -> impl Iterator<Item = &str> {
        self.keys
            .iter()
            .map(String::as_str)
            .filter(|key| *key != LOCKABLE)
    }

    /// The line that decides attribute `key` of `path`, a directory where `is_directory` says
    /// so, or `None` where no line sets or unsets it there.
    ///
    /// A line applies to a path where it matches the path or one of its ancestor directories.
    /// Of the lines that apply, the last one in the file decides.
    pub fn decide(
        &self,
        path: &RelativePath,
        is_directory: bool,
        key: &str,
    ) -> Option<Decision<'_>> {
        let lowercase = path.as_lowercase_str();
        if lowercase.is_empty() || lowercase == "." {
            return None;
        }
        self.rules.iter().rev().find_map(|rule| {
            let attribute = rule
                .attributes
                .iter()
                .rev()
                .find(|attribute| attribute.key == key)?;
            path_prefixes(lowercase, is_directory)
                .any(|(prefix, name, directory, depth)| {
                    rule.line.matches(prefix, name, directory, depth)
                })
                .then_some(Decision {
                    key: attribute.key.as_str(),
                    set: attribute.set,
                    line: rule.number,
                    pattern: rule.pattern.as_str(),
                })
        })
    }

    /// Appends to `out` the decision for every attribute the file mentions that decides
    /// something for `path`, in the order the file first mentions them.
    ///
    /// The rules are walked once, last to first, and each is matched against `path` once. The
    /// walk ends when every attribute the file mentions is decided.
    pub fn decisions<'rules>(
        &'rules self,
        path: &RelativePath,
        is_directory: bool,
        out: &mut Vec<Decision<'rules>>,
    ) {
        let lowercase = path.as_lowercase_str();
        if lowercase.is_empty() || lowercase == "." {
            return;
        }
        let start = out.len();
        for rule in self.rules.iter().rev() {
            let mut matched = None;
            for attribute in rule.attributes.iter().rev() {
                let decided = out[start..]
                    .iter()
                    .any(|decision| decision.key == attribute.key);
                if decided {
                    continue;
                }
                let matches = *matched.get_or_insert_with(|| {
                    path_prefixes(lowercase, is_directory).any(
                        |(prefix, name, directory, depth)| {
                            rule.line.matches(prefix, name, directory, depth)
                        },
                    )
                });
                if !matches {
                    break;
                }
                out.push(Decision {
                    key: attribute.key.as_str(),
                    set: attribute.set,
                    line: rule.number,
                    pattern: rule.pattern.as_str(),
                });
            }
            if out.len() - start == self.keys.len() {
                break;
            }
        }
        out[start..]
            .sort_unstable_by_key(|decision| self.keys.iter().position(|key| key == decision.key));
    }
}

/// The rules the revision `state` commits, or `None` where it holds no `.loreattributes` at the
/// root, which an empty file is distinct from.
///
/// What the working tree holds of a staged `.loreattributes` isn't read here: `load_staged`
/// reads it.
#[lore_macro::test_pub]
async fn load(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
) -> Result<Option<Rules>, AttributesError> {
    let Some(node) = root_node(repository, state).await? else {
        return Ok(None);
    };
    if !node.is_file() {
        return Ok(None);
    }
    // The zero-size file holds no content to fetch from the store. A staged modify keeps its
    // parent's address and changes the size alone, so only a committed state can answer so.
    if node.size == 0 {
        return Ok(Some(Rules::default()));
    }
    let content = immutable::read(
        repository.clone(),
        node.address,
        None,
        read_options_from_repository(repository).with_decompress(),
    )
    .await
    .forward_any::<AttributesError>("reading the committed .loreattributes")?;
    Rules::parse(&content).map(Some)
}

/// The node `.loreattributes` has at the root of `state`, or `None` where it holds none.
async fn root_node(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
) -> Result<Option<crate::node::Node>, AttributesError> {
    let found = match state
        .locate_node(repository.clone(), DOT_LOREATTRIBUTES)
        .await
    {
        Ok(found) if found.is_valid() => found,
        Ok(_) => return Ok(None),
        Err(error) if error.is_node_not_found() => return Ok(None),
        Err(error) => return Err(error).forward_any::<AttributesError>("finding .loreattributes"),
    };
    found
        .held((repository.clone(), state.clone()))
        .read()
        .await
        .forward_any::<AttributesError>("reading the node of .loreattributes")
        .map(Some)
}

/// The rules of the `.loreattributes` the working tree holds, or `None` where it holds none.
///
/// A FUSE instance's working tree is the service's own mount, which the service never reads
/// through, so its provider holds the content. Every other working tree is read from disk.
async fn load_working_tree(
    repository: &Arc<RepositoryContext>,
) -> Result<Option<Rules>, AttributesError> {
    let config = load_repository_config_from_dot_dir(repository.dot_dir_path()?)
        .forward_any::<AttributesError>("loading the repository config")?;
    let bytes = if config.vfs_type() == VfsType::Fuse {
        let provider: Arc<dyn FilesystemProvider> = repository.file_system();
        provider
            .read_held_file(&RelativePath::new_from_clean_parts(DOT_LOREATTRIBUTES, ""))
            .await
            .forward_any::<AttributesError>("reading the .loreattributes the mount serves")?
    } else {
        let path = repository.require_path()?.join(DOT_LOREATTRIBUTES);
        match lore_io::IoDriver::global().read_file_bytes(&path).await {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => Err(error).internal_with(|| format!("reading {}", path.display()))?,
        }
    };
    bytes.map(|bytes| Rules::parse(&bytes)).transpose()
}

/// The rules of the staged side: the working tree's `.loreattributes` where `staged` stages it,
/// and none where it stages its deletion or doesn't stage it, in which case the committed rules
/// answer for it.
async fn load_staged(
    repository: &Arc<RepositoryContext>,
    staged: &Arc<State>,
) -> Result<Option<Rules>, AttributesError> {
    match root_node(repository, staged).await? {
        Some(node) if node.is_file() && node.is_staged() && !node.is_staged_delete() => {
            load_working_tree(repository).await
        }
        _ => Ok(None),
    }
}

/// The rules of both sides a command reads: those the current revision commits and those the
/// working tree holds where it stages a `.loreattributes`. A path is lockable where either side
/// says so.
///
/// Building it warns once for each unknown key of the files it loads.
#[derive(Clone, Debug, Default)]
pub struct RulePair {
    current: Option<Rules>,
    staged: Option<Rules>,
}

impl RulePair {
    /// Loads both sides: the committed rules of `current`, and the staged rules of `staged`,
    /// which is where `.loreattributes` is looked for as staged, so a file staged in the same
    /// command is seen.
    pub async fn new(
        repository: &Arc<RepositoryContext>,
        current: &Arc<State>,
        staged: &Arc<State>,
    ) -> Result<Self, AttributesError> {
        let pair = Self {
            current: load(repository, current).await?,
            staged: load_staged(repository, staged).await?,
        };
        warn_unknown_keys(
            [pair.current.as_ref(), pair.staged.as_ref()]
                .into_iter()
                .flatten(),
        );
        Ok(pair)
    }

    /// The rules the current revision commits, `None` where it commits no file.
    pub fn current(&self) -> Option<&Rules> {
        self.current.as_ref()
    }

    /// The rules the working tree holds where `.loreattributes` is staged.
    pub fn staged(&self) -> Option<&Rules> {
        self.staged.as_ref()
    }

    /// Whether either side sets `lockable` on `path`, a directory where `is_directory` says so.
    /// The last line that decides on a side wins there.
    #[lore_macro::test_pub]
    fn lockable(&self, path: &RelativePath, is_directory: bool) -> bool {
        [&self.current, &self.staged]
            .into_iter()
            .flatten()
            .any(|rules| {
                rules
                    .decide(path, is_directory, LOCKABLE)
                    .is_some_and(|decision| decision.locks())
            })
    }
}

/// Warns once for each distinct unknown key across `sets`.
fn warn_unknown_keys<'rules>(sets: impl IntoIterator<Item = &'rules Rules>) {
    let keys: BTreeSet<&str> = sets.into_iter().flat_map(Rules::unknown_keys).collect();
    for key in keys {
        lore_warn!("{DOT_LOREATTRIBUTES}: the attribute `{key}` is not read; only `{LOCKABLE}` is");
    }
}

/// The paths a `.loreattributes` doesn't apply to: those inside a link or a layer, whose own
/// repository's rules would govern them. It also answers whether a path is a directory the tree
/// holds.
#[derive(Clone, Debug, Default)]
pub struct Excluded {
    layer_mounts: Vec<String>,
}

impl Excluded {
    /// Reads the layers the instance mounts.
    pub async fn load(repository: &Arc<RepositoryContext>) -> Result<Self, AttributesError> {
        let layers = layer::list(repository.clone())
            .await
            .forward_any::<AttributesError>("listing the layers")?;
        Ok(Self {
            layer_mounts: layer::mount_paths(&layers)
                .into_iter()
                .map(|mount| mount.to_lowercase())
                .collect(),
        })
    }

    /// Where `path` stands in `state`: in a layer, in a link or at a link's mount, which the
    /// root `.loreattributes` doesn't govern, or else a directory the tree holds or not. The walk
    /// of a link ends at it whether the path exists in `state` or not, so a path a command is
    /// about to add is answered too, and nothing past a link is read.
    pub async fn place(
        &self,
        repository: &Arc<RepositoryContext>,
        state: &Arc<State>,
        path: &RelativePath,
    ) -> Result<Placement, AttributesError> {
        if is_path_under_layer_mask(path.as_lowercase_str(), &self.layer_mounts) {
            return Ok(Placement::Excluded);
        }
        let stop = state
            .find_to_link::<true>(repository, ROOT_NODE, path.as_str(), true)
            .await
            .forward_any::<AttributesError>("looking for a link on the path")?;
        if matches!(stop.at, Stop::Link(_)) {
            return Ok(Placement::Excluded);
        }
        let found = match state
            .find_relative_from(repository.clone(), path.as_str(), stop)
            .await
        {
            Ok(found) if found.is_valid_or_root() => found,
            Ok(_) => return Ok(Placement::NotDirectory),
            Err(error) if error.is_node_not_found() => return Ok(Placement::NotDirectory),
            Err(error) => return Err(error).forward_any::<AttributesError>("finding the path"),
        };
        let node = found
            .held((repository.clone(), state.clone()))
            .read()
            .await
            .forward_any::<AttributesError>("reading the path's node")?;
        Ok(if node.is_directory() {
            Placement::Directory
        } else {
            Placement::NotDirectory
        })
    }
}

/// Where a path stands, as [`Excluded::place`] answers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// In a link or a layer, or at a link's mount.
    Excluded,
    /// A directory the tree holds.
    Directory,
    /// Anything else: a file, or a path the tree lacks.
    NotDirectory,
}
