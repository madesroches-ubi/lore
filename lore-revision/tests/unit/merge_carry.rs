// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use lore_base::types::Hash;
use lore_revision::merge_carry::CarriedPath;
use lore_revision::merge_carry::CarryKind;
use lore_revision::merge_carry::decode;
use lore_revision::merge_carry::encode;
use lore_revision::util::path::RelativePath;

fn relative(path: &str) -> RelativePath {
    RelativePath::new_from_initial_path(path).expect("relative path")
}

/// The bytes of a carry in the first layout: a header, then a length and the path for each
/// path, every one of them dirty.
fn first_layout(parent_self: Hash, parent_other: Hash, paths: &[&str]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"MDTB");
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(parent_self.as_ref());
    bytes.extend_from_slice(parent_other.as_ref());
    bytes.extend_from_slice(&(paths.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    for path in paths {
        bytes.extend_from_slice(&(path.len() as u32).to_le_bytes());
        bytes.extend_from_slice(path.as_bytes());
    }
    bytes
}

/// A carry of dirty paths alone is written in the first layout, which a client that knows no
/// staged unchanged path reads, and reads back.
#[test]
fn a_dirty_only_carry_is_written_in_the_first_layout() {
    let (parent_self, parent_other) = (Hash::from([3u8; 32]), Hash::from([7u8; 32]));
    let paths = [
        CarriedPath::dirty(relative("a.txt")),
        CarriedPath::dirty(relative("dir/b.txt")),
    ];

    let bytes = encode(parent_self, parent_other, &paths);

    assert_eq!(
        bytes,
        first_layout(parent_self, parent_other, &["a.txt", "dir/b.txt"])
    );
    let carry = decode(&bytes).expect("the carry reads");
    assert_eq!(carry.parent_self, parent_self);
    assert_eq!(carry.parent_other, parent_other);
    assert_eq!(carry.paths, paths);
}

/// A carry with a staged unchanged path is written in the second layout, a kind per path, and
/// reads back with the kind of each path.
#[test]
fn a_carry_with_a_staged_unchanged_path_is_written_in_the_second_layout() {
    let (parent_self, parent_other) = (Hash::from([3u8; 32]), Hash::from([7u8; 32]));
    let paths = [
        CarriedPath::dirty(relative("a.txt")),
        CarriedPath::staged_unchanged(relative("b.txt")),
    ];

    let bytes = encode(parent_self, parent_other, &paths);

    assert_eq!(&bytes[4..8], &2u32.to_le_bytes(), "the version");
    let carry = decode(&bytes).expect("the carry reads");
    assert_eq!(carry.paths, paths);
    assert_eq!(carry.paths[1].kind, CarryKind::StagedUnchanged);
}
