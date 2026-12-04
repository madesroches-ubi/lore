// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

/// The operation name of a command whose variant identifier is `identifier`, such as
/// `BranchPush`: its words in lowercase, joined by dots, as in `branch.push`.
pub fn from_identifier(identifier: &str) -> String {
    let mut name = String::with_capacity(identifier.len() + 4);
    for (index, character) in identifier.char_indices() {
        if character.is_ascii_uppercase() {
            if index > 0 {
                name.push('.');
            }
            name.push(character.to_ascii_lowercase());
        } else {
            name.push(character);
        }
    }
    name
}

/// The operation name of the command whose arguments struct is `struct_name`, such as
/// `LoreBranchPushArgs`: the name of its variant, without the `Lore` prefix and the `Args` suffix.
pub fn from_args_struct(struct_name: &str) -> String {
    let variant = struct_name
        .strip_prefix("Lore")
        .and_then(|name| name.strip_suffix("Args"))
        .unwrap_or_else(|| panic!("LoreArgs struct {struct_name} must be named Lore<Command>Args"));
    from_identifier(variant)
}
