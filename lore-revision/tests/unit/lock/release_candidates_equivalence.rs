// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `pending_files_under` against `under_roots` of `pending_files`, over states drawn by running
//! the commands.
//!
//! Both an under-listing and an over-listing release the wrong locks: a missed pending path loses
//! its lock after a reset or an unstage, and an extra one that was never pending is released by
//! the reset that lists it. The cases of `staging.rs` are those the reviews thought of, so this
//! draws the combinations nobody wrote down. A failure the generator finds is added there as a
//! named case, as a seed reproduces it only while the generator stays the same.
// Test fixtures in their own temporary directories.
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use lore_revision::file::unstage::UnstageOptions;
use lore_revision::lock::staging::pending_files;
use lore_revision::lock::staging::pending_files_under;
use lore_revision::lock::staging::under_roots;
use lore_revision::repository::RepositoryContext;
use lore_revision::stage::StageCaseChange;
use lore_revision::stage::StageOptions;
use lore_revision::state::State;
use lore_revision::util::path::RelativePath;
use rand::Rng;
use rand::SeedableRng;
use rand::rngs::StdRng;
use rand::seq::IndexedRandom;

use crate::helper::committed_repository;
use crate::helper::path_arguments;
use crate::helper::relative_path;
use crate::helper::test_file_write;

/// The number of seeds, sized to keep this file within the runtime of
/// `tests/view_change_exactness.rs`.
const SEEDS: u64 = 40;

const DIRECTORIES: [&str; 4] = ["Art", "src", "Docs", "lib"];
const NESTED: [&str; 3] = ["sub", "Deep", "x"];
const STEMS: [&str; 5] = ["a", "b", "C", "d", "Mixed"];
const EXTENSIONS: [&str; 2] = ["bin", "txt"];

/// The files of a drawn tree, as paths relative to its root.
fn drawn_tree(rng: &mut StdRng) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut files = Vec::new();
    let count = rng.random_range(2..=3);
    for directory in DIRECTORIES.choose_multiple(rng, count) {
        let mut places = vec![directory.to_string()];
        let count = rng.random_range(0..=2);
        for nested in NESTED.choose_multiple(rng, count) {
            places.push(format!("{directory}/{nested}"));
        }
        for place in places {
            let count = rng.random_range(1..=3);
            for stem in STEMS.choose_multiple(rng, count) {
                let extension = EXTENSIONS.choose(rng).expect("an extension");
                let file = format!("{place}/{stem}.{extension}");
                if seen.insert(file.to_lowercase()) {
                    files.push(file);
                }
            }
        }
    }
    files
}

/// The files and directories the working tree holds, as relative paths, with the directories
/// first.
fn working_tree(root: &Path) -> (Vec<String>, Vec<String>) {
    fn walk(root: &Path, directory: &Path, files: &mut Vec<String>, directories: &mut Vec<String>) {
        let mut entries = std::fs::read_dir(directory)
            .expect("listing")
            .map(|entry| entry.expect("entry").path())
            .collect::<Vec<_>>();
        entries.sort();
        for path in entries {
            let relative = path
                .strip_prefix(root)
                .expect("inside the root")
                .to_string_lossy()
                .replace('\\', "/");
            if relative == lore_revision::repository::DOT_LORE || relative.starts_with(".lore") {
                continue;
            }
            if path.is_dir() {
                directories.push(relative);
                walk(root, &path, files, directories);
            } else {
                files.push(relative);
            }
        }
    }
    let (mut files, mut directories) = (Vec::new(), Vec::new());
    walk(root, root, &mut files, &mut directories);
    (files, directories)
}

fn swapped_case(path: &str) -> String {
    path.chars()
        .map(|c| {
            if c.is_lowercase() {
                c.to_uppercase().next().unwrap_or(c)
            } else {
                c.to_lowercase().next().unwrap_or(c)
            }
        })
        .collect()
}

/// A drawn tree, committed, and the commands run on it.
struct Drawn {
    repository: Arc<RepositoryContext>,
    root: std::path::PathBuf,
    rng: StdRng,
    log: Vec<String>,
    /// The paths the operations moved from and to.
    moves: Vec<String>,
    counter: u32,
}

impl Drawn {
    fn fail(&self, seed: u64, what: &str) -> String {
        format!("seed {seed}: {what}\noperations:\n{}", self.log.join("\n"))
    }

    fn pick<'a>(&mut self, from: &'a [String]) -> Option<&'a String> {
        from.choose(&mut self.rng)
    }

    fn write(&mut self, relative: &str) {
        self.counter += 1;
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("directory");
        }
        test_file_write(&path, format!("content {}", self.counter).as_bytes());
    }

    async fn stage(&self, names: &[&str], unchanged: bool) -> Result<(), String> {
        lore_revision::file::stage::stage(
            self.repository.clone(),
            self.repository.try_write_token().expect("write access"),
            path_arguments(&self.root, names),
            StageOptions {
                scan: true,
                unchanged,
                ..Default::default()
            },
        )
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    async fn dirty(&self, names: &[&str]) -> Result<(), String> {
        lore_revision::file::dirty::dirty(
            self.repository.clone(),
            path_arguments(&self.root, names),
        )
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    async fn staged_anchor(&self) -> Option<lore_base::types::Hash> {
        lore_revision::instance::load_staged_revision(&self.repository)
            .await
            .expect("staged anchor")
    }

    /// Runs one drawn operation, logging it. An operation that errors is skipped and must leave
    /// the staged state as it was.
    async fn operation(&mut self, seed: u64) {
        let (files, directories) = working_tree(&self.root);
        let everything: Vec<String> = files.iter().chain(directories.iter()).cloned().collect();
        let before = self.staged_anchor().await;
        let kind = self.rng.random_range(0..13);
        let mut undo: Option<(String, String)> = None;
        let (description, result): (String, Result<(), String>) = match kind {
            0 | 1 => {
                let Some(file) = self.pick(&files).cloned() else {
                    return;
                };
                self.write(&file);
                if kind == 0 {
                    (
                        format!("modify and stage {file}"),
                        self.stage(&[&file], false).await,
                    )
                } else {
                    (
                        format!("modify and dirty {file}"),
                        self.dirty(&[&file]).await,
                    )
                }
            }
            2 | 3 => {
                let Some(directory) = self.pick(&directories).cloned() else {
                    return;
                };
                let stem = STEMS.choose(&mut self.rng).expect("stem");
                let extension = EXTENSIONS.choose(&mut self.rng).expect("extension");
                let file = format!("{directory}/new{stem}.{extension}");
                if working_tree_has(&files, &file) {
                    return;
                }
                self.write(&file);
                if kind == 2 {
                    (
                        format!("add and stage {file}"),
                        self.stage(&[&file], false).await,
                    )
                } else {
                    (format!("add and dirty {file}"), self.dirty(&[&file]).await)
                }
            }
            4 | 5 => {
                let Some(path) = self.pick(&everything).cloned() else {
                    return;
                };
                let full = self.root.join(&path);
                if full.is_dir() {
                    std::fs::remove_dir_all(&full).expect("remove");
                } else {
                    std::fs::remove_file(&full).expect("remove");
                }
                if kind == 4 {
                    (
                        format!("delete and stage {path}"),
                        self.stage(&[&path], false).await,
                    )
                } else {
                    (
                        format!("delete and dirty {path}"),
                        self.dirty(&[&path]).await,
                    )
                }
            }
            6..=8 => {
                let Some(from) = self.pick(&everything).cloned() else {
                    return;
                };
                let Some(into) = self.pick(&directories).cloned() else {
                    return;
                };
                let name = from.rsplit('/').next().expect("a name").to_string();
                let to = if self.rng.random_bool(0.3) {
                    format!("{into}/Renamed{name}")
                } else {
                    format!("{into}/{name}")
                };
                if to == from
                    || to
                        .to_lowercase()
                        .starts_with(&format!("{}/", from.to_lowercase()))
                    || working_tree_has(&everything, &to)
                {
                    return;
                }
                std::fs::rename(self.root.join(&from), self.root.join(&to)).expect("rename");
                undo = Some((to.clone(), from.clone()));
                self.moves.push(from.clone());
                self.moves.push(to.clone());
                if kind == 8 {
                    (
                        format!("dirty move {from} -> {to}"),
                        lore_revision::file::dirty::dirty_move(
                            self.repository.clone(),
                            self.root.join(&from).to_string_lossy().into_owned(),
                            self.root.join(&to).to_string_lossy().into_owned(),
                        )
                        .await
                        .map(|_| ())
                        .map_err(|error| error.to_string()),
                    )
                } else {
                    (
                        format!("stage move {from} -> {to}"),
                        lore_revision::file::stage::stage_move(
                            self.repository.clone(),
                            self.repository.try_write_token().expect("write access"),
                            self.root.join(&from).to_string_lossy().into_owned(),
                            self.root.join(&to).to_string_lossy().into_owned(),
                            StageOptions::default(),
                        )
                        .await
                        .map(|_| ())
                        .map_err(|error| error.to_string()),
                    )
                }
            }
            9 => {
                let Some(from) = self.pick(&everything).cloned() else {
                    return;
                };
                let (parent, name) = from.rsplit_once('/').unwrap_or(("", &from));
                let renamed = swapped_case(name);
                if renamed == name {
                    return;
                }
                let to = if parent.is_empty() {
                    renamed
                } else {
                    format!("{parent}/{renamed}")
                };
                std::fs::rename(self.root.join(&from), self.root.join(&to)).expect("rename");
                undo = Some((to.clone(), from.clone()));
                self.moves.push(from.clone());
                self.moves.push(to.clone());
                (
                    format!("case rename {from} -> {to}"),
                    lore_revision::file::stage::stage_move(
                        self.repository.clone(),
                        self.repository.try_write_token().expect("write access"),
                        self.root.join(&from).to_string_lossy().into_owned(),
                        self.root.join(&to).to_string_lossy().into_owned(),
                        StageOptions {
                            case_change: StageCaseChange::Rename,
                            ..Default::default()
                        },
                    )
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string()),
                )
            }
            10 => {
                let Some(file) = self.pick(&files).cloned() else {
                    return;
                };
                (
                    format!("stage unchanged {file}"),
                    self.stage(&[&file], true).await,
                )
            }
            _ => {
                let Some(path) = self.pick(&everything).cloned() else {
                    return;
                };
                let single_node = self.rng.random_bool(0.3);
                if kind == 11 {
                    (
                        format!("reset {path} single_node={single_node}"),
                        lore_revision::file::reset::reset(
                            self.repository.clone(),
                            self.repository.try_write_token().expect("write access"),
                            path_arguments(&self.root, &[&path]),
                            lore_revision::interface::LoreString::default(),
                            lore_revision::file::reset::ResetOptions {
                                single_node,
                                ..Default::default()
                            },
                        )
                        .await
                        .map_err(|error| error.to_string()),
                    )
                } else {
                    (
                        format!("unstage {path} single_node={single_node}"),
                        lore_revision::file::unstage::unstage(
                            self.repository.clone(),
                            self.repository.try_write_token().expect("write access"),
                            path_arguments(&self.root, &[&path]),
                            UnstageOptions {
                                single_node,
                                ..Default::default()
                            },
                        )
                        .await
                        .map_err(|error| error.to_string()),
                    )
                }
            }
        };
        match result {
            Ok(()) => self.log.push(description),
            Err(error) => {
                self.log
                    .push(format!("{description}: refused ({error}), skipped"));
                if let Some((now, was)) = undo {
                    std::fs::rename(self.root.join(now), self.root.join(was)).expect("undo");
                }
                assert_eq!(
                    self.staged_anchor().await,
                    before,
                    "{}",
                    self.fail(seed, "a refused operation changed the staged state")
                );
            }
        }
    }

    /// Every file path either state holds, and each of them case swapped.
    async fn file_roots(&self, current: &Arc<State>, staged: &Arc<State>) -> Vec<String> {
        let mut paths = BTreeSet::new();
        for state in [current, staged] {
            for (file, _) in lore_revision::lock::staging::files_at_or_below(
                &self.repository,
                state,
                &RelativePath::new(),
            )
            .await
            .expect("files")
            {
                paths.insert(swapped_case(file.as_str()));
                paths.insert(file.as_str().to_string());
            }
        }
        paths.into_iter().collect()
    }

    /// The roots drawn for the state: every path of either state, the ends of each move and the
    /// paths below them, a path in neither state, and each of them case swapped.
    async fn roots(&mut self, current: &Arc<State>, staged: &Arc<State>) -> Vec<String> {
        let mut paths = BTreeSet::new();
        for state in [current, staged] {
            for (file, _) in lore_revision::lock::staging::files_at_or_below(
                &self.repository,
                state,
                &RelativePath::new(),
            )
            .await
            .expect("files")
            {
                let mut path = file.as_str().to_string();
                loop {
                    paths.insert(path.clone());
                    match path.rsplit_once('/') {
                        Some((parent, _)) => path = parent.to_string(),
                        None => break,
                    }
                }
            }
        }
        for moved in self.moves.clone() {
            paths.insert(format!("{moved}/below.bin"));
            paths.insert(moved);
        }
        paths.insert("nowhere/at/all.bin".to_string());
        let mut roots = Vec::new();
        for path in paths {
            roots.push(swapped_case(&path));
            roots.push(path);
        }
        roots.push(String::new());
        roots
    }
}

fn working_tree_has(paths: &[String], candidate: &str) -> bool {
    paths
        .iter()
        .any(|path| path.eq_ignore_ascii_case(candidate))
}

/// `pending_files_under` of `roots` against `under_roots` of `pending_files`, as sorted spelled
/// paths.
async fn check(
    seed: u64,
    drawn: &Drawn,
    (current, staged): (&Arc<State>, &Arc<State>),
    whole: &[RelativePath],
    (roots, modes): (&[String], &[bool]),
) {
    let roots = roots
        .iter()
        .map(|root| {
            if root.is_empty() {
                RelativePath::new()
            } else {
                relative_path(root)
            }
        })
        .collect::<Vec<_>>();
    for &single_node in modes {
        let expected = under_roots(whole.to_vec(), &roots, single_node)
            .iter()
            .map(|path| path.as_str().to_string())
            .collect::<Vec<_>>();
        let listed = pending_files_under(&drawn.repository, current, staged, &roots, single_node)
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "{}",
                    drawn.fail(
                        seed,
                        &format!("listing roots {roots:?} single_node={single_node}: {error}")
                    )
                )
            })
            .iter()
            .map(|path| path.as_str().to_string())
            .collect::<Vec<_>>();
        let diff = lore_revision::state::diff_collect(
            drawn.repository.clone(),
            current.clone(),
            drawn.repository.clone(),
            staged.clone(),
            None,
            lore_revision::filter::FilterMode::CHANGES,
        )
        .await
        .expect("the diff")
        .iter()
        .map(|change| {
            format!(
                "{:?} {} from {:?} stage={}",
                change.action,
                change.path(),
                change.move_source().map(|path| path.as_str().to_string()),
                change.flags.is_stage()
            )
        })
        .collect::<Vec<_>>();
        assert_eq!(
            listed,
            expected,
            "{}\nwhole: {:?}\ndiff: {diff:#?}",
            drawn.fail(
                seed,
                &format!("roots {roots:?} single_node={single_node} differ")
            ),
            whole.iter().map(|path| path.as_str()).collect::<Vec<_>>()
        );
    }
}

async fn run_seed(seed: u64) {
    let mut rng = StdRng::seed_from_u64(seed);
    let files = drawn_tree(&mut rng);
    let (repository, tempdir) = committed_repository("", &files).await;
    let root = tempdir.to_path_buf();
    let mut drawn = Drawn {
        repository,
        root,
        rng,
        log: vec![format!("tree: {files:?}")],
        moves: Vec::new(),
        counter: 0,
    };
    for _ in 0..drawn.rng.random_range(5..=15) {
        drawn.operation(seed).await;
        let (current, staged, _) = State::deserialize_current_and_staged(drawn.repository.clone())
            .await
            .expect("the states");
        let staged = staged.unwrap_or_else(|| current.clone());
        let whole = pending_files(&drawn.repository, &current, &staged)
            .await
            .expect("the whole listing");
        let roots = drawn.roots(&current, &staged).await;
        for root in &roots {
            check(
                seed,
                &drawn,
                (&current, &staged),
                &whole,
                (std::slice::from_ref(root), &[false, true]),
            )
            .await;
        }
        for _ in 0..roots.len().min(20) {
            let count = drawn.rng.random_range(2..=3);
            let drawn_roots = (0..count)
                .map(|_| roots.choose(&mut drawn.rng).expect("a root").clone())
                .collect::<Vec<_>>();
            check(
                seed,
                &drawn,
                (&current, &staged),
                &whole,
                (&drawn_roots, &[false, true]),
            )
            .await;
        }
        // The roots of a sweep after a push: a lock on every file either state holds, each also in
        // its other case, in one call.
        let file_roots = drawn.file_roots(&current, &staged).await;
        check(
            seed,
            &drawn,
            (&current, &staged),
            &whole,
            (&file_roots, &[true]),
        )
        .await;
    }
}

/// Over states built through the commands, the listing scoped to the roots is the whole listing
/// kept to the roots, for one root and for several, with `single_node` or not.
#[tokio::test]
async fn the_scoped_listing_equals_the_whole_listing_kept_to_the_roots() {
    let mut failures = Vec::new();
    for seed in 0..SEEDS {
        let task = lore_base::runtime::runtime().spawn(
            lore_base::runtime::LORE_CONTEXT
                .scope(crate::helper::setup_test_execution(), run_seed(seed)),
        );
        if let Err(error) = task.await {
            let message = error.try_into_panic().map_or_else(
                |error| error.to_string(),
                |payload| {
                    payload
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| payload.downcast_ref::<&str>().map(|text| text.to_string()))
                        .unwrap_or_default()
                },
            );
            failures.push(message);
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {SEEDS} seeds failed:\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}
