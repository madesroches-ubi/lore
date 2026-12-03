---
type: feature
---

- `lore-client`: Added `.loreattributes`, a file at the repository root that marks files `lockable` with `.loreignore` patterns, such as `*.uasset lockable`. Only `lore file attributes` reads it: `lore stage`, `lore sync` and `lore push` don't take or check a lock for a lockable file. `lore file attributes <paths>` shows, for each path, whether it's lockable and the line of `.loreattributes` that decided it, for the current revision's file and for the working tree's where it's staged.
- `lore`: Added the C API functions `lore_file_attributes` and `lore_file_attributes_async`, with `lore_file_attributes_args_t` and the `LORE_EVENT_FILE_ATTRIBUTES` event carrying a `lore_file_attributes_event_data_t` for each path. The command is also a wire command, `FileAttributes`.
