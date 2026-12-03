// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `.loreattributes` rules, their loading from a revision and the working tree, and the
//! command that reports them.

use std::sync::Arc;

use lore_base::types::Hash;
use lore_base::types::RepositoryId;
use lore_revision::attributes::Decision;
use lore_revision::attributes::Excluded;
use lore_revision::attributes::LOCKABLE;
use lore_revision::attributes::Placement;
use lore_revision::attributes::RulePair;
use lore_revision::attributes::Rules;
use lore_revision::attributes::load;
use lore_revision::interface::LoreEvent;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::layer::Layer;
use lore_revision::repository::DOT_LOREATTRIBUTES;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_revision::util::path::RelativePath;
use serde::Serialize;

use crate::helper::TempDir;
use crate::helper::committed_repository;
use crate::helper::mount_intermediate;
use crate::helper::mount_link_at;
use crate::helper::recorded;
use crate::helper::stage_paths;
use crate::helper::test_file_write;
use crate::helper::warned;

fn path(name: &str) -> RelativePath {
    crate::helper::relative_path(name)
}

fn rules(text: &str) -> Rules {
    Rules::parse(text.as_bytes()).expect("the rules parse")
}

/// Whether `rules` set `lockable` on the file `name`.
fn sets_lockable(rules: &Rules, name: &str) -> bool {
    rules
        .decide(&path(name), false, LOCKABLE)
        .is_some_and(|decision| decision.set)
}

/// The decisions `rules` report for `path`.
fn decisions_of<'rules>(
    rules: &'rules Rules,
    path: &RelativePath,
    is_directory: bool,
) -> Vec<Decision<'rules>> {
    let mut out = Vec::new();
    rules.decisions(path, is_directory, &mut out);
    out
}

/// Whether the rules of `text` make the file `name` lockable.
fn lockable(text: &str, name: &str) -> bool {
    sets_lockable(&rules(text), name)
}

#[test]
fn a_line_without_attributes_and_comments_set_nothing() {
    let rules = rules("# a comment\n\n*.uasset\n   \n  # indented\n");
    assert!(decisions_of(&rules, &path("a.uasset"), false).is_empty());
    assert!(!sets_lockable(&rules, "a.uasset"));
}

#[test]
fn an_attribute_sets_and_a_dashed_one_unsets() {
    let text = "*.uasset lockable\n/Rawdata/** lockable\n/Rawdata/**/*.txt -lockable\n";
    assert!(lockable(text, "a.uasset"));
    assert!(lockable(text, "Rawdata/b.bin"));
    assert!(!lockable(text, "Rawdata/sub/c.txt"));
    assert!(!lockable(text, "other.txt"));

    let rules = rules(text);
    let decision = rules
        .decide(&path("Rawdata/sub/c.txt"), false, LOCKABLE)
        .expect("a line decides");
    assert!(!decision.set);
    assert_eq!(decision.line, 3);
    assert_eq!(decision.pattern, "/Rawdata/**/*.txt");
    assert!(rules.decide(&path("other.txt"), false, LOCKABLE).is_none());
}

#[test]
fn a_file_with_a_malformed_line_is_refused_whole() {
    for text in [
        "*.uasset lockable\n*.umap lockable=true\n",
        "*.uasset lockable\n!*.umap lockable\n",
        "*.uasset lockable\n*.umap -\n",
    ] {
        let error = Rules::parse(text.as_bytes()).expect_err("the file is refused");
        assert!(error.is_invalid_arguments(), "{text:?}: {error:?}");
    }
}

#[test]
fn a_file_that_cannot_be_decoded_is_refused() {
    let error = Rules::parse(&[b'a', b' ', 0xC3, 0x28]).expect_err("the file is refused");
    assert!(error.is_invalid_arguments(), "{error:?}");
}

#[test]
fn an_escaped_exclamation_mark_names_a_file_that_starts_with_one() {
    let text = "\\!wip.txt lockable\n";
    assert!(lockable(text, "!wip.txt"));
    assert!(!lockable(text, "wip.txt"));
}

#[test]
fn an_escaped_space_stays_in_the_pattern() {
    let text = "my\\ file.txt lockable\n";
    assert!(lockable(text, "my file.txt"));
    assert!(!lockable(text, "my"));
}

#[test]
fn tabs_and_runs_of_spaces_separate_the_attributes() {
    assert!(lockable("*.uasset\t  lockable\n", "a.uasset"));
    let rules = rules("*.uasset \t-lockable  colour\n");
    let decisions = decisions_of(&rules, &path("a.uasset"), false);
    assert_eq!(decisions.len(), 2);
    assert!(!decisions[0].set);
}

#[test]
fn the_last_token_of_a_line_decides_a_key_it_repeats() {
    let rules = rules("*.uasset lockable -lockable\n");
    let decision = rules
        .decide(&path("a.uasset"), false, LOCKABLE)
        .expect("the line decides");
    assert!(!decision.set);
    assert_eq!(decision.line, 1);
    let decisions = decisions_of(&rules, &path("a.uasset"), false);
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0], decision);
}

#[test]
fn unknown_keys_are_kept_and_decide_nothing_about_lockable() {
    let rules = rules("*.uasset colour -shape lockable\n*.umap colour\n");
    assert_eq!(
        rules.unknown_keys().collect::<Vec<_>>(),
        ["colour", "shape"]
    );
    assert!(sets_lockable(&rules, "a.uasset"));
    let decisions = decisions_of(&rules, &path("a.uasset"), false);
    let keys: Vec<_> = decisions.iter().map(|decision| decision.key).collect();
    assert_eq!(keys, ["colour", "shape", "lockable"]);
    assert!(!decisions[1].set);
}

#[test]
fn patterns_follow_the_loreignore_forms() {
    // A name without a separator matches at any depth; a leading `/` anchors it.
    assert!(lockable("a.txt lockable\n", "deep/er/a.txt"));
    assert!(lockable("/a.txt lockable\n", "a.txt"));
    assert!(!lockable("/a.txt lockable\n", "deep/a.txt"));
    // `*` stays inside a component, `**` crosses them, `?` is one character.
    assert!(lockable("/a/*.txt lockable\n", "a/b.txt"));
    assert!(!lockable("/a/*.txt lockable\n", "a/b/c.txt"));
    assert!(lockable("/a/**/c.txt lockable\n", "a/b/c.txt"));
    assert!(lockable("/a/b?.txt lockable\n", "a/bc.txt"));
    assert!(!lockable("/a/b?.txt lockable\n", "a/bcd.txt"));
}

#[test]
fn patterns_fold_case() {
    assert!(lockable("*.UAsset lockable\n", "Maps/A.uasset"));
    assert!(lockable("/rawdata/ lockable\n", "RawData/File.BIN"));
}

#[test]
fn a_directory_only_pattern_covers_what_is_under_the_directory_and_no_file_of_its_name() {
    let text = "build/ lockable\n";
    assert!(lockable(text, "build/out.bin"));
    assert!(lockable(text, "src/build/out.bin"));
    assert!(!lockable(text, "build"));
    let rules = rules(text);
    assert!(rules.decide(&path("build"), true, LOCKABLE).is_some());
}

#[test]
fn the_last_matching_line_decides_each_attribute_apart() {
    let rules = rules("* lockable colour\n*.txt -lockable\n/notes.txt lockable\n");
    let notes = rules.decide(&path("notes.txt"), false, LOCKABLE).unwrap();
    assert!(notes.set);
    assert_eq!(notes.line, 3);
    let other = rules.decide(&path("other.txt"), false, LOCKABLE).unwrap();
    assert!(!other.set);
    assert_eq!(other.line, 2);
    // A later line for another attribute doesn't disturb `colour`.
    let colour = rules.decide(&path("other.txt"), false, "colour").unwrap();
    assert!(colour.set);
    assert_eq!(colour.line, 1);
}

#[test]
fn a_rule_on_an_ancestor_directory_applies_to_what_is_below_it() {
    let text = "/Rawdata/*.txt -lockable\n/Rawdata/ lockable\n";
    let rules = rules(text);
    assert!(sets_lockable(&rules, "Rawdata/a.txt"));
    let decision = rules
        .decide(&path("Rawdata/a.txt"), false, LOCKABLE)
        .unwrap();
    assert_eq!(decision.line, 2);
    assert_eq!(decision.pattern, "/Rawdata/");
    assert!(sets_lockable(&rules, "Rawdata/deep/er/b.bin"));
}

#[test]
fn a_path_no_line_matches_has_no_attributes() {
    let rules = rules("*.uasset lockable\n");
    assert!(decisions_of(&rules, &path("a.txt"), false).is_empty());
}

/// The repository root's `.loreattributes` as `committed` text, committed, with the working tree
/// holding it.
async fn attributes_repository(committed: &str) -> (Arc<RepositoryContext>, TempDir) {
    let (repository, tempdir) = committed_repository("", &[]).await;
    let root = tempdir.to_path_buf();
    test_file_write(&root.join(DOT_LOREATTRIBUTES), committed.as_bytes());
    stage_paths(&repository, &root, &[DOT_LOREATTRIBUTES], true, false).await;
    commit(&repository, "Attributes").await;
    (repository, tempdir)
}

async fn commit(repository: &Arc<RepositoryContext>, message: &str) {
    lore_revision::commit::commit_boxed(
        repository.clone(),
        repository
            .try_write_token()
            .expect("The repository was opened for writing"),
        lore_revision::commit::CommitOptions::new(message.to_string()),
    )
    .await
    .expect("Commit failed");
}

/// The current state and the staged state of `repository`.
async fn states(repository: &Arc<RepositoryContext>) -> (Arc<State>, Arc<State>) {
    let (current, _branch) = lore_revision::instance::load_current_anchor_boxed(repository)
        .await
        .expect("Failed to load the current anchor");
    let staged = lore_revision::instance::load_staged_revision(repository)
        .await
        .expect("Failed to load the staged anchor")
        .unwrap_or(current);
    (
        State::deserialize(repository.clone(), current)
            .await
            .expect("Failed to deserialize the current state"),
        State::deserialize_staged(repository.clone(), staged, current)
            .await
            .expect("Failed to deserialize the staged state"),
    )
}

async fn pair(repository: &Arc<RepositoryContext>) -> RulePair {
    let (current, staged) = states(repository).await;
    RulePair::new(repository, &current, &staged)
        .await
        .expect("The pair loads")
}

#[tokio::test]
async fn a_revision_without_the_file_has_no_rules_and_an_empty_file_has_an_empty_set() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = committed_repository("", &[]).await;
        let root = tempdir.to_path_buf();
        let (current, _) = states(&repository).await;
        assert!(
            load(&repository, &current).await.expect("load").is_none(),
            "no file is no rules"
        );

        test_file_write(&root.join(DOT_LOREATTRIBUTES), b"");
        stage_paths(&repository, &root, &[DOT_LOREATTRIBUTES], true, false).await;
        commit(&repository, "Empty").await;
        let (current, _) = states(&repository).await;
        let empty = load(&repository, &current)
            .await
            .expect("load")
            .expect("an empty file is a rule set");
        assert!(decisions_of(&empty, &path("a.uasset"), false).is_empty());
    })
    .await;
}

#[tokio::test]
async fn the_committed_rules_make_a_file_lockable() {
    crate::helper::in_execution(async {
        let (repository, _tempdir) = attributes_repository("*.uasset lockable\n").await;
        let (current, _) = states(&repository).await;
        let loaded = load(&repository, &current)
            .await
            .expect("load")
            .expect("the file is committed");
        assert!(sets_lockable(&loaded, "Maps/a.uasset"));

        let pair = pair(&repository).await;
        assert!(pair.lockable(&path("a.uasset"), false));
        assert!(!pair.lockable(&path("a.txt"), false));
        assert!(pair.staged().is_none(), "nothing is staged");
    })
    .await;
}

#[tokio::test]
async fn a_working_tree_edit_that_is_not_staged_is_not_read() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = attributes_repository("*.uasset lockable\n").await;
        test_file_write(
            &tempdir.to_path_buf().join(DOT_LOREATTRIBUTES),
            b"*.txt lockable\n",
        );
        let pair = pair(&repository).await;
        assert!(pair.lockable(&path("a.uasset"), false));
        assert!(!pair.lockable(&path("a.txt"), false));
    })
    .await;
}

#[tokio::test]
async fn a_staged_edit_is_read_from_the_working_tree_and_either_side_makes_a_file_lockable() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = attributes_repository("*.uasset lockable\n").await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join(DOT_LOREATTRIBUTES), b"*.txt lockable\n");
        stage_paths(&repository, &root, &[DOT_LOREATTRIBUTES], true, false).await;

        let pair = pair(&repository).await;
        assert!(pair.staged().is_some());
        assert!(
            pair.lockable(&path("a.txt"), false),
            "the staged side says so"
        );
        assert!(
            pair.lockable(&path("a.uasset"), false),
            "the committed side still says so"
        );
        assert!(!pair.lockable(&path("a.bin"), false));
    })
    .await;
}

#[tokio::test]
async fn a_file_staged_for_the_first_time_is_read_from_the_working_tree() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = committed_repository("", &[]).await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join(DOT_LOREATTRIBUTES), b"*.txt lockable\n");
        stage_paths(&repository, &root, &[DOT_LOREATTRIBUTES], true, false).await;

        let pair = pair(&repository).await;
        assert!(pair.current().is_none());
        assert!(pair.lockable(&path("a.txt"), false));
    })
    .await;
}

#[tokio::test]
async fn a_staged_delete_leaves_no_staged_rules_whatever_the_working_tree_holds() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = attributes_repository("*.uasset lockable\n").await;
        let root = tempdir.to_path_buf();
        // Test fixture writes; not subject to repository write-token discipline.
        #[allow(clippy::disallowed_methods)]
        std::fs::remove_file(root.join(DOT_LOREATTRIBUTES)).expect("Delete failed");
        stage_paths(&repository, &root, &[DOT_LOREATTRIBUTES], true, false).await;
        // The working tree holds a file again, which the staged delete does not stage.
        test_file_write(&root.join(DOT_LOREATTRIBUTES), b"*.txt lockable\n");

        let pair = pair(&repository).await;
        assert!(pair.staged().is_none(), "the delete is what is staged");
        assert!(!pair.lockable(&path("a.txt"), false));
        assert!(
            pair.lockable(&path("a.uasset"), false),
            "the committed side still answers for what it commits"
        );
    })
    .await;
}

#[tokio::test]
async fn a_staged_directory_named_like_the_file_gives_no_rules() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = committed_repository("", &[]).await;
        let root = tempdir.to_path_buf();
        std::fs::create_dir_all(root.join(DOT_LOREATTRIBUTES)).expect("Create directory failed");
        test_file_write(&root.join(DOT_LOREATTRIBUTES).join("inner.txt"), b"text");
        stage_paths(&repository, &root, &[DOT_LOREATTRIBUTES], true, false).await;

        let pair = pair(&repository).await;
        assert!(pair.current().is_none());
        assert!(pair.staged().is_none(), "a directory holds no rules");
    })
    .await;
}

#[tokio::test]
async fn a_directory_only_rule_makes_a_directory_lockable_and_no_file_of_its_name() {
    crate::helper::in_execution(async {
        let (repository, _tempdir) = attributes_repository("build/ lockable\n").await;
        let pair = pair(&repository).await;
        assert!(pair.lockable(&path("build"), true));
        assert!(!pair.lockable(&path("build"), false));
        assert!(pair.lockable(&path("build/out.bin"), false));
    })
    .await;
}

#[tokio::test]
async fn a_staged_file_that_is_refused_fails_the_load() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = attributes_repository("*.uasset lockable\n").await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join(DOT_LOREATTRIBUTES), b"*.txt lockable=yes\n");
        stage_paths(&repository, &root, &[DOT_LOREATTRIBUTES], true, false).await;

        let (current, staged) = states(&repository).await;
        let error = RulePair::new(&repository, &current, &staged)
            .await
            .expect_err("the staged file is refused");
        assert!(error.is_invalid_arguments(), "{error:?}");
    })
    .await;
}

#[tokio::test]
async fn an_unknown_key_is_warned_once_however_many_sides_and_lines_set_it() {
    crate::helper::in_execution(async {
        let (repository, tempdir) =
            attributes_repository("*.uasset colour\n*.umap colour lockable\n").await;
        let root = tempdir.to_path_buf();
        test_file_write(&root.join(DOT_LOREATTRIBUTES), b"*.txt colour shape\n");
        stage_paths(&repository, &root, &[DOT_LOREATTRIBUTES], true, false).await;

        let (loaded, warnings) = warned(async {
            let (current, staged) = states(&repository).await;
            RulePair::new(&repository, &current, &staged).await
        })
        .await;
        loaded.expect("The pair loads");
        assert_eq!(
            warnings.len(),
            2,
            "one warning for `colour`, shared by both sides, and one for `shape`: {warnings:?}"
        );
        assert!(warnings.iter().any(|warning| warning.contains("colour")));
        assert!(warnings.iter().any(|warning| warning.contains("shape")));
    })
    .await;
}

#[tokio::test]
async fn parsing_returns_the_unknown_keys_and_warns_about_none() {
    crate::helper::in_execution(async {
        let (parsed, warnings) = warned(async { Rules::parse(b"*.uasset colour\n") }).await;
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(parsed.expect("parses").unknown_keys().count(), 1);
    })
    .await;
}

/// A layer mounted at `layer` in the instance, whose repository is `id`.
async fn mount_layer(repository: &Arc<RepositoryContext>, layer: &str, id: RepositoryId) {
    #[derive(Serialize)]
    struct LayerConfig {
        layers: Vec<Layer>,
    }
    lore_revision::util::config::save(
        &LayerConfig {
            layers: vec![Layer {
                target_path: layer.to_string(),
                source_path: String::new(),
                repository: id,
                metadata: None,
                current: Hash::default(),
                staged: Hash::default(),
            }],
        },
        lore_revision::layer::layer_config_path(repository).expect("layer config path"),
    )
    .await
    .expect("writing the layer set");
}

#[tokio::test]
async fn a_path_in_a_link_or_a_layer_is_excluded_and_one_beside_them_is_not() {
    crate::helper::in_execution(async {
        let (repository, _tempdir) = attributes_repository("*.uasset lockable\n").await;
        mount_intermediate(
            &repository,
            "vendor",
            RepositoryId::from(uuid::Uuid::now_v7()),
        )
        .await;
        mount_layer(
            &repository,
            "layered",
            RepositoryId::from(uuid::Uuid::now_v7()),
        )
        .await;
        let (_, staged) = states(&repository).await;
        let excluded = Excluded::load(&repository).await.expect("the layers load");

        for (name, expected) in [
            ("vendor", true),
            ("vendor/src/new.uasset", true),
            ("layered", true),
            ("layered/deep/a.uasset", true),
            ("Layered/deep/a.uasset", true),
            ("LAYERED", true),
            ("vendors/a.uasset", false),
            ("layered2/a.uasset", false),
            ("seed.txt", false),
            ("a.uasset", false),
        ] {
            assert_eq!(
                excluded
                    .place(&repository, &staged, &path(name))
                    .await
                    .expect("the check answers")
                    == Placement::Excluded,
                expected,
                "{name}"
            );
        }
    })
    .await;
}

/// The attributes events a run of the command over `names` sent.
async fn reported(
    repository: &Arc<RepositoryContext>,
    names: &[&str],
) -> Vec<lore_revision::file::attributes::LoreFileAttributesEventData> {
    let root = repository.require_path().expect("a path").to_path_buf();
    let paths = names
        .iter()
        .map(|name| root.join(name).to_string_lossy().into_owned())
        .collect();
    let (result, events) = recorded(
        LoreGlobalArgs::default(),
        lore_revision::file::attributes::attributes_boxed(repository.clone(), paths),
    )
    .await;
    result.expect("the command succeeds");
    events
        .into_iter()
        .filter_map(|event| match event {
            LoreEvent::FileAttributes(data) => Some(data),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn the_command_reports_each_side_and_the_line_that_decided_it() {
    crate::helper::in_execution(async {
        let (repository, tempdir) =
            attributes_repository("*.uasset lockable\n/Rawdata/ lockable\n").await;
        let root = tempdir.to_path_buf();
        std::fs::create_dir_all(root.join("Rawdata")).expect("Create directory failed");
        test_file_write(&root.join("Rawdata/a.txt"), b"text");
        test_file_write(&root.join(DOT_LOREATTRIBUTES), b"*.uasset -lockable\n");
        stage_paths(&repository, &root, &[DOT_LOREATTRIBUTES], true, false).await;

        let events = reported(
            &repository,
            &["Maps/a.uasset", "Rawdata/a.txt", "plain.txt"],
        )
        .await;
        assert_eq!(events.len(), 3);

        let asset = &events[0];
        assert_eq!(asset.path.as_str(), "Maps/a.uasset");
        assert_eq!(asset.current_rules, 1);
        assert_eq!(asset.staged_rules, 1);
        assert_eq!(asset.lockable, 1, "the committed side says lockable");
        let sides: Vec<(u8, u8, u32)> = asset
            .attributes
            .as_slice()
            .iter()
            .map(|attribute| (attribute.staged, attribute.set, attribute.line))
            .collect();
        assert_eq!(sides, [(0, 1, 1), (1, 0, 1)]);

        assert_eq!(events[1].lockable, 1, "a rule on the directory above it");
        assert_eq!(events[2].lockable, 0);
        assert!(events[2].attributes.as_slice().is_empty());
    })
    .await;
}

#[tokio::test]
async fn the_command_reports_a_directory_and_a_path_in_a_link() {
    crate::helper::in_execution(async {
        let (repository, tempdir) = attributes_repository("/Rawdata/ lockable\n").await;
        let root = tempdir.to_path_buf();
        std::fs::create_dir_all(root.join("Rawdata")).expect("Create directory failed");
        test_file_write(&root.join("Rawdata/a.txt"), b"text");
        stage_paths(&repository, &root, &["Rawdata"], true, false).await;
        commit(&repository, "Rawdata").await;
        mount_intermediate(
            &repository,
            "vendor",
            RepositoryId::from(uuid::Uuid::now_v7()),
        )
        .await;

        let events = reported(&repository, &["Rawdata", "vendor/a.uasset"]).await;
        assert_eq!(events[0].directory, 1);
        assert_eq!(events[0].excluded, 0);
        assert_eq!(
            events[0].lockable, 1,
            "the directory-only rule names the directory"
        );
        assert_eq!(events[1].excluded, 1);
        assert_eq!(events[1].lockable, 0);
        assert!(events[1].attributes.as_slice().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_path_in_a_link_whose_state_the_store_lacks_is_reported_excluded() {
    crate::helper::in_execution(async {
        let (repository, _tempdir) = attributes_repository("*.uasset lockable\n").await;
        mount_link_at(
            &repository,
            "vendor",
            RepositoryId::from(uuid::Uuid::now_v7()),
            Hash::from(rand::random::<[u8; 32]>()),
            false,
        )
        .await;

        let events = reported(&repository, &["vendor", "vendor/src/a.uasset"]).await;
        assert_eq!(events.len(), 2);
        for event in &events {
            assert_eq!(event.excluded, 1, "{}", event.path.as_str());
            assert_eq!(event.directory, 0);
            assert_eq!(event.lockable, 0);
        }
    })
    .await;
}
