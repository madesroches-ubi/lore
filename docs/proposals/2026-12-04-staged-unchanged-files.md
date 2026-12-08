---
lep: 2026-12-04-staged-unchanged-files
title: Staged unchanged files, and staged files that survive a sync
authors:
  - Marc-Antoine Desroches
status: Draft
created: 2026-12-04
updated: 2026-12-07
---

# Staged unchanged files, and staged files that survive a sync

## Summary

A staged file is the user's marker that the file is part of the work in hand, but Lore can't stage a file that has no change, refuses to sync while anything is staged, drops a staged file that carries no change at commit, and refuses a merge, cherry-pick or revert while anything is staged. This proposal lets a user stage a file with no change (`lore stage --unchanged`), lists it in status as `M <path> (unchanged)`, carries the staged state through `lore sync` on the same branch, carries files staged as unchanged through a merge, cherry-pick and revert, and adds `lore commit --unchanged <release|keep>`, which drops the files that carry no change or leaves them staged against the new revision. It changes the C API structures of staging, of the commit, and of the status event. It's one decision, not four: a file staged as unchanged is of no use if the next sync refuses it or the next commit drops it, and the carry through a merge, cherry-pick and revert exists so that those commands don't refuse it either. No part alone keeps a file marked as being worked on. The sync carries every staged path, not only files staged as unchanged, for the same reason: a marked file that the user then edits and stages, or a stage with `--unchanged` that also stages the adds and deletes it finds, would otherwise stop the next sync again, and the user would have to learn which kinds of staged change a sync keeps and which it refuses. [ADR-00051](../developing/decisions/00051-staged-state-survives-a-sync-on-the-same-branch.md) records the decision.

## Motivation

A user who starts work on a file wants Lore to remember it before the first edit, and to keep remembering it while the branch moves and while parts of the work are committed. Four limits stop that:

- `lore stage` skips a file whose content and mode match the current revision: it stages a node only where it finds a change, or under `--force` (the condition at `lore-revision/src/stage.rs:5553` in revision `fe57dff3`). `--force` also walks past the view and the ignore file ([ADR-00027](../developing/decisions/00027-ignore-filter-applies-to-untracked-paths-only.md), *Forcing*), so it can't be the everyday way to mark a file.
- `lore sync` refuses while a node is staged, with `Unable to sync when there is a staged state`. `--force` and `--reset` skip the refusal and discard the staged tree, keeping only the dirty paths (`lore-revision/src/revision/sync.rs` before this change). Dirty paths already survive a sync: a sync refuses an incoming change to a dirty file as a local modification, and `--forward-changes` keeps the local file.
- A commit drops a staged modification that carries no change: it hashes each staged file again (`commit_file` in `lore-revision/src/commit.rs` before this change), and a file that hashes as the current revision's adds nothing to the tree. A commit of nothing else fails with `Nothing staged for commit`, since the staged tree equals the current one. [ADR-00027](../developing/decisions/00027-ignore-filter-applies-to-untracked-paths-only.md) records that a file staged with `--force` and unchanged content shows in status as a staged modification, and that a commit of nothing else fails.
- `lore branch merge`, `lore revision cherry-pick` and `lore revision revert` refuse any staged node, with `Cannot merge with staged state` (`check_and_capture_dirty_for_merge` in `lore-revision/src/branch/merge.rs` before this change). They carry only dirty paths.

[Modified file tracking](2026-05-03-modified-file-tracking.md) made dirty state outlive sync, branch switch and commit. The staged state still ends at the first sync, merge or commit, so a user can't keep a file marked across them.

## Goals / Non-Goals

### Goals

1. A user stages a file with no change, without putting the stage past the view and the ignore file.
2. Status shows that a staged file carries no change where, and only where, a sync takes it as carrying none, at a cost that grows with the staged set, not with the repository.
3. A staged state survives `lore sync` on the same branch, and a sync never overwrites a local change to a staged path.
4. A merge, cherry-pick and revert carry files staged as unchanged.
5. A commit either drops the files that carry no change, as today, or leaves them staged, and a commit of nothing else ends cleanly under the first. Leaving them staged applies to the instance's own tree; a layer or a link a commit commits releases its own.

### Non-Goals

- Carrying a staged state across a branch switch, a sync that moves to another branch, or a sync that changes the view.
- Carrying staged merge, cherry-pick or revert results through a sync.
- Carrying staged state through a layer sync.

## Proposed Design

**Staging with no change** (Goal 1). `lore stage --unchanged` stages a file path that carries no change as a modification. The view applies as for any stage, and so does the ignore file, for the paths the tree doesn't track ([ADR-00027](../developing/decisions/00027-ignore-filter-applies-to-untracked-paths-only.md)); `--force` alone puts a stage past them. A directory is never staged as a modification. A stage with `--unchanged` walks the filesystem as `--scan` does, so a directory path stages every file below it that the view and the ignore file take in: the files with no change, the edited files, and the adds and deletes a scan finds there.

**Status** (Goal 2). Status lists a staged modification under the staged changes as `M <path> (unchanged)` where the file on disk holds the current revision's mode and content, and the status event carries it as a flag. A staged modification whose staged size differs from the current revision's carries a change, so status doesn't flag it and reads no file for it. Status checks any other file on disk, by the disk rule below. The staged node can't decide that alone: a stage of an edit that keeps the size, or of a mode change alone, records the new size and leaves the current revision's content address and mode in the staged node (`lore-revision/src/stage.rs`). A file edited on disk after it was staged, with no dirty mark yet, isn't flagged at the next status.

**One rule per command for *carries no change*.** Each command decides it at the time it acts:

- Status, a sync, a merge, a cherry-pick and a revert compare the file on disk with the current revision's node: by mode, then by size, then by the recorded modified time ([instance-local modified-time records](2026-11-03-instance-local-modified-time-records.md)), and by hash only where those don't settle it. That's the disk rule. Status first compares the staged node's size with the current revision's node's, and applies the disk rule only where they're equal.
- A commit hashes the file at commit time, as it hashes every staged file.

So status flags a file only where a sync would take it as carrying no change, and a commit sees any change either finds.

**Sync** (Goal 3). A sync to a revision of the current branch carries the staged paths: modifications, edits included, adds, deletes and moves, of files and of directories. A staged state records no copy source, so a copy is staged as an add, and the sync carries it as an add. A file below a staged directory move is already staged as moved with it: `lore stage --unchanged` on it changes nothing, and the sync stages the move again, so the file ends as it was. A file staged with an edit, added or deleted below the moved directory is carried as such. A staged directory move is carried only with what moved with it, and those staged edits, adds and file deletes below it: the sync refuses, with `InvalidArguments` `Unable to sync when there is a staged state`, where below it a file or a directory was renamed or moved in from elsewhere, or a directory was deleted, since staging the directory move again would undo that change. After it realizes the revision, the sync stages each path again on it. A sync refuses, as a branch switch does, where it changes the view, moves to another branch, or the staged state holds something a stage can't re-create: a merge, cherry-pick or revert result, a link change, a conflict, or a graft, the out-of-view subtree a merge adopts whole ([ADR-00021](../developing/decisions/00021-view-independent-merges-and-subtree-grafting.md)). A sync of a layer that holds a staged state refuses, as it does today. `--force` and `--reset` discard the staged state, as they do today.

The sync makes these refusals before it changes the working tree, so a refused sync leaves the working tree and the staged state as they were. Where the incoming revision changes a staged path, the sync refuses with a `LocalModifications` error, so it never overwrites a local change. An incoming change to the content of a staged edit is the exception: it meets the check that refuses a change to a locally modified file, as a dirty edit does. The table lists each case:

| Staged | The incoming revision | Result |
| --- | --- | --- |
| Modification of a file staged as unchanged | Changes or deletes the file | Refused |
| Modification with an edit | Changes the file | Refused as a locally modified file is; `--forward-changes` keeps the edit, staged |
| Modification with an edit | Deletes the file | Refused; `--forward-changes` keeps the edit, staged as an add |
| Add | Adds the path too | Refused; `--forward-changes` keeps the file, staged as a modification |
| Added directory | Adds a file at the path | Refused; `--forward-changes` keeps the directory and its files, staged as added |
| Added directory | Adds a directory at the path | Merged with the incoming directory: the incoming files are written beside the staged ones, which stay staged as added, and a staged file the revision adds too meets the *Add* row |
| Delete of a file or a directory | Deletes the path too | Dropped, nothing being left to delete |
| Delete of a file | Changes the path | Refused; `--forward-changes` keeps the delete |
| Delete of a file or a directory | Moves the path away | Refused; `--forward-changes` keeps the path off the working tree, writes nothing at the destination, doesn't mark the destination dirty, and drops the delete, as the revision holds nothing at the path |
| Delete of a directory | Deletes files below it, or leaves it alone | Staged again on the new revision |
| Delete of a directory | Edits, adds or moves a file below it | Refused; `--forward-changes` keeps the delete |
| Directory move | Anything, where below the moved directory a file or a directory was renamed or moved in, or a directory deleted | Refused with `InvalidArguments` |
| Move | Changes its source or its destination, or anything below a moved directory's source | Refused |
| Any | Changes nothing at the path | Staged again on the new revision, as it was staged |

A sync that merges diverged history carries only files staged as unchanged, and refuses any other staged path with `InvalidArguments` `Unable to sync when there is a staged state`. It refuses with `LocalModifications` where the incoming side changes a file staged as unchanged. A sync keeps one promise whatever history it meets: it never overwrites a file staged as unchanged. An explicit merge, cherry-pick or revert is different on purpose. It doesn't refuse where the incoming side changes a file staged as unchanged, because the user asked for that change: the merge result takes it, and the file is staged again, as unchanged, on the result. A file the result deletes stops being staged, since nothing is left to stage.

**Merge, cherry-pick and revert** (Goal 4). They accept files staged as unchanged, which they find with the disk rule above, and refuse any other staged change with an `InvalidArguments` error, since they would commit it with the merge. While the merge, cherry-pick or revert is in progress, it holds the files in its carry, outside the staged state, so status doesn't list them. Committing or aborting it restores them from the carry, staged as unchanged against the revision it leaves current, so the commit's `--unchanged` setting doesn't apply to them. A file that revision doesn't hold stops being staged.

**Commit** (Goal 5). `lore commit --unchanged release`, the default, drops the files that carry no change, as a commit does today. A commit of nothing else makes no revision and ends with `No changes to commit; N unchanged files released`, where it failed with `Nothing staged for commit`. A commit that makes a revision reports nothing about the files it released. `--unchanged keep` stages the files again on the new revision, and a commit of nothing else fails as before. It acts on the instance's own tree only: a commit of a layer or a link, alone or beside the instance's own tree, releases the files staged as unchanged in the layer or the link.

**What holds after a failure.** A command that fails after it has moved the working tree or made a revision keeps that change and reports what it lost:

- A sync that fails to carry the dirty tracking onto the new revision, or to store the staged state it rebuilt, drops the staged state, its dirty marks with it, logs a warning, and returns an error; `lore status --scan` marks the edits dirty again.
- A sync that has carried the dirty tracking and fails to stage the staged paths again keeps the dirty tracking: it stores it and marks the staged paths dirty, a move's source with its destination. Only the staged marks are lost. It logs a warning and returns an error.
- Where the sync can't stage one path again, it leaves that path unstaged, marks it dirty, warns, and succeeds.
- Under `commit --unchanged keep`, a failure to stage the files again after the revision is made logs a warning, and the commit succeeds with the revision made.
- A failure to restore the carry after a merge, cherry-pick or revert is committed or aborted logs a warning, and the command succeeds. The files staged as unchanged lose their staging, and the dirty paths their marks until `lore status --scan` finds them.

A merge, cherry-pick or revert that fails to start, and isn't left in progress, deletes the carry it stored, so a later commit or abort doesn't stage files the user has since unstaged.

## Compatibility

- **Wire format** — This item covers the local IPC between the client and the service process. The command structures `LoreFileStageArgs` and `LoreRevisionCommitArgs`, and the event `LoreRepositoryStatusFileEventData`, each gain a field, and `LoreCommitUnchanged` is a new enumeration. A client and a running service process from either side of the change refuse each other's commands, as they do for any change of a wire schema ([ADR-00025](../developing/decisions/00025-service-version-compatibility.md)), so the user stops a running service process after an upgrade.
- **Client/server protocols** — N/A. This item covers the link to a remote. Staging, status, sync and commit run on the client, and a remote sees no change to what a commit or a push sends.
- **On-disk format** — The merge carry blob, an immutable-store object whose address an instance keeps at a mutable-store key, gains version 2, which records a kind for each path. Lore writes version 1, the earlier layout, where the carry holds only dirty paths, and version 2 where it holds a file staged as unchanged. A build reads both. An earlier build reads version 2 as no carry. Revisions and the staged state's format are unchanged.
- **CLI and public API** — Breaking for scripts and C callers:
  - New `lore stage --unchanged` and `lore commit --unchanged <release|keep>`.
  - The `lore` command exits with the code of the error it fails with: 3 for `InvalidArguments`, 44 for `LocalModifications`, and 255 for an internal error, `-1` in the C API (`lore-base/src/error.rs`).
  - `lore sync` on the current branch no longer refuses a staged state. Where it refuses because the incoming revision changes a staged path, it fails with a `LocalModifications` error, exit code 44, and logs `The incoming revision changes <path>, which is staged`, where it failed with `InvalidArguments` `Unable to sync when there is a staged state`, exit code 3. A staged edit whose content the incoming revision changes is refused instead by the check of a locally modified file that the sync makes as it realizes the revision, with the same error and exit code, which logs `File has local changes: <path>`. A script that matches the old message or exit code for that case has to change. The old error stays for a sync that changes the view, moves to another branch, or carries a staged state a stage can't re-create, a rename, a move in or a directory delete below a staged directory move included, and for a sync that merges diverged history and holds any staged path other than a file staged as unchanged.
  - `lore branch merge`, `lore revision cherry-pick` and `lore revision revert` accept a staged state of files staged as unchanged, where they refused any staged node. They refuse any other staged change with an `InvalidArguments` error, exit code 3, where they returned an internal error, exit code 255.
  - `lore commit` of nothing but files staged as unchanged exits successfully where it failed.
  - `lore status` text output adds the suffix `(unchanged)` to a staged modification whose file on disk holds the current revision's mode and content, and its JSON output gains `flagUnchanged`.
  - In the C API, `lore_file_stage_args_t` and `lore_revision_commit_args_t` grow, and `lore_repository_status_file_event_data_t` gains `flag_unchanged` at its end, after `from_path`, so a reader built against the earlier `lore.h` keeps every offset it reads. This change regenerates `lore.h`, so callers rebuild against it to build the argument structures and to read the flag.

## Non-Functional Considerations

- **Concurrency** — A sync and a commit hold the instance's write token while they stage paths again, as they do while they write any state. Status takes no new lock: it reads the staged files through the filesystem operation it opens wherever a staged state exists, as it reads dirty files for `--check-dirty`. Where it hashes a file that matches and can write, it records the file's modified time, as a scan does.
- **Memory** — To find the staged paths, a sync first collects every change between the current revision and the staged state, the dirty-only changes included, then keeps the staged paths, one entry each, and stages them into one state. Its peak memory grows with the staged and dirty set, not with the repository. Where a staged delete or move names a directory, or the incoming revision deletes or moves away a path staged as deleted, the sync also collects, once, every change the incoming revision makes against the current one, across the whole tree, and looks each change's path up by its ancestors among the staged directories. In that case its memory grows with the incoming changes of the revision, which can exceed the staged set by far; a sync with neither collects no such list.
- **Latency** — Status reads the staged and current nodes for the flag, and reads no file for a staged modification whose staged size differs from the current revision's. It checks every other staged modification on disk by the disk rule, on every run, so a same-size staged file whose modified time isn't recorded is hashed on every status: a staged edit always, and a file staged as unchanged until a run that can write records its time. A virtual instance records no time, so status compares every same-size staged file on it by content on every run; it answers a file it serves from the store from its address, and hashes one written locally. A status of a repository with no staged state reads no file for the flag. To decide whether to refuse, a sync on one line of history checks on disk only the staged files the incoming revision changes; a sync of diverged history, a merge, a cherry-pick and a revert check every staged file. After it realizes the revision, a sync stages every carried path again, so it checks each staged file on disk once more. Each check reads the file's mode, size and recorded modified time, and hashes it only where those don't settle it. The cost of a sync with staged files therefore grows with the staged set.
- **Statelessness** — Unchanged: a staged file is part of the staged state. The merge carry is kept as before, at the instance's mutable-store key, version 1 where it holds only dirty paths and version 2 where it holds a file staged as unchanged.
- **Determinism** — The same staged state, working tree and incoming revision give the same refusal or the same staged state.

## Migration Plan

The change needs no data migration. It's breaking for C callers, for a running service process, for scripts that match the old sync refusal, and for a downgrade while a merge is in progress.

**Upgrade.**

1. Stop a running service process with `lore service stop` before or right after installing the new client, since the two sides refuse each other's commands ([ADR-00025](../developing/decisions/00025-service-version-compatibility.md)).
2. Rebuild C callers against the new `lore.h`. A caller that only reads the status event and isn't rebuilt keeps working, but doesn't see `flag_unchanged`.
3. Update scripts that match `Unable to sync when there is a staged state`, or exit code 3, from `lore sync` to handle a `LocalModifications` error, exit code 44, where the incoming revision changes a staged path. Update scripts that expect exit code 255 from a merge, cherry-pick or revert refused for a staged state to expect 3.

After the upgrade, an instance's existing staged state, dirty marks and version 1 merge carry read as before.

| State an instance holds | Earlier client | Upgraded client |
| --- | --- | --- |
| Staged state with files staged as unchanged | Reads it; lists them as staged modifications, refuses a sync, drops them at commit | Reads and carries it |
| Merge carry, version 1 (dirty paths only) | Reads it | Reads and writes it |
| Merge carry, version 2 (a file staged as unchanged) | Ignores it | Reads and writes it |

**Downgrade.** First commit or abort any merge, cherry-pick or revert that holds files staged as unchanged, so no version 2 carry is left. An earlier client ignores a version 2 carry: after its merge commit or abort, the files staged as unchanged, and the dirty paths in the same carry, lose their tracking. `lore status --scan` marks the dirty ones again; the user stages the files staged as unchanged again by hand. A staged state that holds files staged as unchanged reads as before on an earlier client: it lists them as staged modifications, a sync refuses them, and a commit drops them. `lore stage --unchanged` and `lore commit --unchanged` don't exist there.

**Rollback signal.** Files that were staged as unchanged before a merge, cherry-pick or revert aren't staged after it on the earlier client, and `lore status` shows no `(unchanged)` suffix. Nothing else is lost: revisions and the staged state's format are the same on both sides.

## Security Considerations

No new implications. The commands stage and read files the user's own tools already read, and a sync refuses rather than overwrites.

## Privacy Considerations

Nothing new is stored beyond paths in the local staged state and the local merge carry, and no command sends anything new to a remote. New log lines name paths: `The incoming revision changes <path>, which is staged`, `Failed to keep <path> staged`, and `Failed to keep the move of <from> to <path> staged`. They reach the log file, and, where the user configures a `[telemetry]` table, the OTLP logger ([ADR-00050](../developing/decisions/00050-client-telemetry-uses-lore-owned-providers.md)), as the paths existing log lines name already do. The change adds no new kind of data to either, and doesn't change how logs are deleted or expire.

## Risks and Assumptions

**Assumptions**

- **Assumption:** A user stages few files with no change compared to the repository. — *invalidated if:* a user stages thousands, when a sync checks each on disk and stages each again.

**Risks**

- **Risk:** A sync that has realized the revision leaves unstaged a path it can't stage again. — *mitigation:* the sync marks it dirty and warns, since failing there would leave the working tree on a revision with its staged state lost.
- **Risk:** The sync carries a staged directory delete or move as a change to the directory alone. — *mitigation:* files below it follow the directory, the sync carries the files staged below a moved directory on their own, and it refuses where the incoming revision changes anything below the directory, and where a file or a directory below a staged directory move was renamed or moved in, or a directory below it deleted.
- **Risk:** A status with many same-size staged files hashes each one whose modified time isn't recorded, on every run, every one of them on a virtual instance. — *accepted:* the files are few by the assumption above, a staged size that differs settles the flag without a read, and a time recorded after a hash spares the next run on a local instance.

## Drawbacks

- A sync refuses a staged state in fewer cases than before, but in more kinds of case, each with its own error and message for the user to understand.
- A merge, cherry-pick or revert in progress holds the files staged as unchanged outside the staged state, so status doesn't list them until it's committed or aborted.

## Alternatives Considered

### Keep refusing a sync while anything is staged

*Rejected because:* a file staged to mark work in progress would stop every sync, which defeats the marker.

### Carry the dirty paths only

*Rejected because:* a forced sync drops the staged tree without a word, and an unforced one refuses it, so the marker still doesn't survive a sync.

### A separate list of files being worked on

*Rejected because:* a second record beside the staged state disagrees with it, and every command that changes one has to change the other. See [ADR-00051](../developing/decisions/00051-staged-state-survives-a-sync-on-the-same-branch.md).

### Carry only files staged as unchanged through a sync on the same branch

A sync on one line of history would carry files staged as unchanged, as a sync of diverged history does, and keep refusing any other staged path with `Unable to sync when there is a staged state`.

*Rejected because:* the marker would stop working at the first staged edit. A user who marks a file, edits it and stages the edit would have to commit or unstage it before the next sync, and a stage with `--unchanged` on a directory, which also stages the adds and deletes it finds, would stop the next sync by itself. The user would have to learn which kinds of staged change a sync keeps. A sync of diverged history carries only files staged as unchanged because it goes through a merge, which commits any other staged change with its result.

### Decide the flag from the staged node alone

Status would flag a staged file as unchanged where the staged node's content address, size and mode equal the current revision's node's, and read no file.

*Rejected because:* a stage of an edit that keeps the size, or of a mode change alone, leaves the current revision's content address and mode in the staged node, so status would flag the edit as unchanged. Clearing the address at stage time would break the commands that read it, such as `lore file write`, `lore file obliterate`, and the commit where it puts back a moved file or drops a staged edit the user reverted.

### One proposal for each part

*Rejected because:* the parts don't stand alone. A file staged as unchanged that the next sync refuses, the next commit drops, or the next merge refuses marks nothing, and carrying a staged state through a sync without a way to stage an unchanged file leaves the user with no marker to carry. Carrying the other staged changes through a sync belongs to the same decision, since a sync that carried some staged paths and refused others would refuse the marked file again once the user stages an edit to it.

## Prior Art

Perforce opens a file for edit (`p4 edit`) before any change, and a later `p4 sync` doesn't replace a file opened for edit: it schedules a resolve of the file against the new revision, where a Lore sync refuses (the "p4 sync" page of the [P4 command reference](https://help.perforce.com/helix-core/server-apps/cmdref/current/Content/CmdRef/p4_sync.html)). The client's `SubmitOptions` say what a submit does with an opened file that carries no change: `submitunchanged` submits it, `revertunchanged` reverts it, and `leaveunchanged` moves it to the default changelist (the "p4 client" page of the [P4 command reference](https://help.perforce.com/helix-core/server-apps/cmdref/current/Content/CmdRef/p4_client.html)). `lore commit --unchanged release` and `keep` take the meaning of the last two. This proposal doesn't borrow `submitunchanged`: a Lore revision is a tree, and a file that carries no change leaves it as it was.

Git has no way to stage a file with no change. The nearest commands do other things: `git add --intent-to-add` records a new path with no content, and `git update-index --assume-unchanged` tells Git to skip checking a file, the opposite of marking it as being worked on.

## Unresolved Questions

None.
