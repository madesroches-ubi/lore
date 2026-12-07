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

A staged file is the user's marker that the file is part of the work in hand, but Lore can't stage a file that has no change, refuses to sync while anything is staged, drops a staged file that carries no change at commit, and refuses a merge, cherry-pick or revert while anything is staged. This proposal lets a user stage a file with no change (`lore stage --unchanged`), lists it in status as `M <path> (unchanged)`, carries the staged state through `lore sync` on the same branch, carries files staged as unchanged through a merge, cherry-pick and revert, and adds `lore commit --unchanged <release|keep>`, which drops the files that carry no change or leaves them staged against the new revision. It changes the C API structures of staging, of the commit, and of the status event. It's one decision, not four: a file staged as unchanged is of no use if the next sync refuses it or the next commit drops it, and the carry through a merge, cherry-pick and revert exists so that those commands don't refuse it either. No part alone keeps a file marked as being worked on. [ADR-00051](../developing/decisions/00051-staged-state-survives-a-sync-on-the-same-branch.md) records the decision.

## Motivation

A user who starts work on a file wants Lore to remember it before the first edit, and to keep remembering it while the branch moves and while parts of the work are committed. Four limits stop that:

- `lore stage` skips a file whose content and mode match the current revision: it stages a node only where it finds a change, or under `--force` (`if maybe_content_modified || force` in `lore-revision/src/stage.rs` on the base). `--force` also walks past the view and the ignore file ([ADR-00027](../developing/decisions/00027-ignore-filter-applies-to-untracked-paths-only.md), *Forcing*), so it can't be the everyday way to mark a file.
- `lore sync` refuses while a node is staged, with `Unable to sync when there is a staged state`. `--force` and `--reset` skip the refusal and discard the staged tree, keeping only the dirty paths (`lore-revision/src/revision/sync.rs` on the base). Dirty paths already survive a sync: a sync refuses an incoming change to a dirty file as a local modification, and `--forward-changes` keeps the local file.
- A commit drops a staged modification that carries no change: it hashes each staged file again (`commit_file` in `lore-revision/src/commit.rs`), and a file that hashes as the current revision's adds nothing to the tree. A commit of nothing else fails with `Nothing staged for commit`, since the staged tree equals the current one. [ADR-00027](../developing/decisions/00027-ignore-filter-applies-to-untracked-paths-only.md) records that a file staged with `--force` and unchanged content shows in status as a staged modification, and that a commit of nothing else fails.
- `lore branch merge`, `lore revision cherry-pick` and `lore revision revert` refuse any staged node, with `Cannot merge with staged state` (`check_and_capture_dirty_for_merge` in `lore-revision/src/branch/merge.rs` on the base). They carry only dirty paths.

[Modified file tracking](2026-05-03-modified-file-tracking.md) made dirty state outlive sync, branch switch and commit. The staged state still ends at the first sync, merge or commit, so a user can't keep a file marked across them.

## Goals / Non-Goals

### Goals

1. A user stages a file with no change, without putting the stage past the view and the ignore file.
2. Status shows that a staged file carries no change.
3. A staged state survives `lore sync` on the same branch, and a sync never overwrites a local change to a staged path.
4. A merge, cherry-pick and revert carry files staged as unchanged.
5. A commit either drops the files that carry no change, as today, or leaves them staged, and a commit of nothing else ends cleanly under the first.

### Non-Goals

- Carrying a staged state across a branch switch, a sync that moves to another branch, or a sync that changes the view.
- Carrying staged merge, cherry-pick or revert results through a sync.
- Carrying staged state through a layer sync.

## Proposed Design

**Staging with no change** (Goal 1). `lore stage --unchanged` stages a file path that carries no change as a modification. The view applies as for any stage, and so does the ignore file, for the paths the tree doesn't track ([ADR-00027](../developing/decisions/00027-ignore-filter-applies-to-untracked-paths-only.md)); `--force` alone puts a stage past them. A directory is never staged as a modification. A stage with `--unchanged` walks the filesystem as `--scan` does, so a directory path stages every file below it that carries no change, and also the adds and deletes a scan finds there.

**Status** (Goal 2). A staged modification whose staged node holds the hash, size and mode of the node the current revision holds is listed under the staged changes as `M <path> (unchanged)`, and the status event carries it as a flag. Status reads the nodes alone, not the files, so it costs no disk read. An edit made after staging shows as a dirty change, as any edit does.

**One rule per command for *carries no change*.** Each command decides it at the time it acts:

- Status compares the staged node with the current revision's node, as above.
- A sync, a merge, a cherry-pick and a revert compare the file on disk with the current revision's node: by size, then by the recorded modified time ([instance-local modified-time records](2026-11-03-instance-local-modified-time-records.md)), and by hash only where those don't settle it.
- A commit hashes the file at commit time, as it hashes every staged file.

So a file edited after staging, with no dirty mark yet, can be listed as unchanged by status and still carry a change for a sync or a commit.

**Sync** (Goal 3). A sync to a revision of the current branch carries the staged paths: modifications, edits included, adds, deletes and moves, of files and of directories. A copy is staged as the add it is, since a staged state records no copy source, and is carried as one. After it realizes the revision, it stages each path again on it. A sync refuses, as a branch switch does, where it changes the view, moves to another branch, or the staged state holds a merge, cherry-pick, revert or layer result, a link change, a conflict or a graft, which a stage can't re-create. `--force` and `--reset` discard the staged state, as they do today.

The sync makes these refusals before it writes anything, so a refused sync leaves the working tree and the staged state as they were. Where the incoming revision changes a staged path, the sync refuses with a `LocalModifications` error, so it never overwrites a local change. An incoming change to the content of a staged edit is the exception: it meets the check that refuses a change to a locally modified file, as a dirty edit does. The table lists each case:

| Staged | The incoming revision | Result |
| --- | --- | --- |
| Modification of a file staged as unchanged | Changes or deletes the file | Refused |
| Modification with an edit | Changes the file | Refused as a locally modified file is; `--forward-changes` keeps the edit, staged |
| Modification with an edit | Deletes the file | Refused; `--forward-changes` keeps the edit, staged |
| Add | Adds the path too | Refused; `--forward-changes` keeps the file, staged as a modification |
| Added directory | Adds a file at the path | Refused, unless `--forward-changes` |
| Delete of a file | Deletes the path too | Dropped, nothing being left to delete |
| Delete of a file | Changes the path | Refused; `--forward-changes` keeps the delete |
| Delete of a directory | Changes anything below it | Refused, unless `--forward-changes` |
| Move | Changes its source or its destination, or anything below a moved directory's source | Refused |
| Any | Changes nothing at the path | Staged again on the new revision, as it was staged |

A sync that merges diverged history carries only files staged as unchanged, and refuses any other staged path. It refuses with `LocalModifications` where the incoming side changes a file staged as unchanged. A sync keeps one promise whatever history it meets: it never overwrites a file staged as unchanged. An explicit merge, cherry-pick or revert is different on purpose. It doesn't refuse where the incoming side changes a file staged as unchanged, because the user asked for that change: the merge result takes it, and the file is staged again, as unchanged, on the result.

**Merge, cherry-pick and revert** (Goal 4). They accept files staged as unchanged, which they find with the disk rule above, and refuse any other staged change with an `InvalidArguments` error, since they would commit it with the merge. While the merge, cherry-pick or revert is in progress, it holds the files in its carry, outside the staged state, so status doesn't list them. Committing or aborting it restores them from the carry, staged as unchanged against the revision it leaves current, so the commit's `--unchanged` setting doesn't apply to them.

**Commit** (Goal 5). `lore commit --unchanged release`, the default, drops the files that carry no change, as a commit does today. A commit of nothing else makes no revision and ends with `No changes to commit; N unchanged files released`, where it failed with `Nothing staged for commit`. A commit that makes a revision reports nothing about the files it released. `--unchanged keep` stages the files again on the new revision, and a commit of nothing else fails as before.

**What holds after a failure.** A sync that fails to rebase the staged state after the working tree has moved drops the staged state, its dirty marks with it, logs a warning, and returns an error; `lore status --scan` marks the edits dirty again. Where the sync can't stage one path again, it leaves that path unstaged, marks it dirty, warns, and succeeds. Under `commit --unchanged keep`, a failure to stage the files again after the revision is made logs a warning, and the commit succeeds with the revision made.

## Compatibility

- **Wire format** — The command structures `LoreFileStageArgs` and `LoreRevisionCommitArgs`, and the event `LoreRepositoryStatusFileEventData`, each gain a field, and `LoreCommitUnchanged` is a new enumeration. A client and a running Lore service from either side of the change refuse each other's commands, as they do for any change of a wire schema, so the user stops a running service after an upgrade.
- **Client/server protocols** — N/A. Staging, status, sync and commit run on the client, and a remote sees no change to what a commit or a push sends.
- **On-disk format** — The merge carry blob, a mutable-store entry of an instance, gains version 2, which records a kind for each path. Lore writes version 1, the earlier layout, where the carry holds only dirty paths, and version 2 where it holds a file staged as unchanged. A build reads both. An earlier build reads version 2 as no carry. Revisions and the staged state's format are unchanged.
- **CLI and public API** — Breaking for scripts and C callers:
  - New `lore stage --unchanged` and `lore commit --unchanged <release|keep>`.
  - `lore sync` on the current branch no longer refuses a staged state. Where it refuses because the incoming revision changes a staged path, it fails with a `LocalModifications` error and logs `The incoming revision changes <path>, which is staged`, not `InvalidArguments` `Unable to sync when there is a staged state`. A script that matches the old message for that case has to change. The old message stays for a sync that changes the view, moves to another branch, or carries a staged state a stage can't re-create.
  - `lore branch merge`, `lore revision cherry-pick` and `lore revision revert` accept a staged state of files staged as unchanged, where they refused any staged node. They refuse any other staged change with an `InvalidArguments` error, where they returned an internal error.
  - `lore commit` of nothing but files staged as unchanged exits successfully where it failed.
  - `lore status` text output adds the suffix `(unchanged)` to a staged modification that carries no change, and its JSON output gains `flagUnchanged`.
  - In the C API, `lore_file_stage_args_t` and `lore_revision_commit_args_t` grow, and `lore_repository_status_file_event_data_t` gains `flag_unchanged` at its end, after `from_path`, so a reader built against the earlier `lore.h` keeps every offset it reads. `lore.h` is regenerated, so callers rebuild against it to build the argument structures and to read the flag.

## Non-Functional Considerations

- **Concurrency** — A sync and a commit hold the instance's write token while they stage paths again, as they do while they write any state. Status takes no new lock, since it reads nodes alone.
- **Memory** — A sync holds the staged paths in memory, one entry each, and stages them into one state, so it grows with the staged set, not with the repository. A sync with a staged delete or move of a directory also diffs the incoming revision below that directory, so its cost follows the incoming changes there.
- **Latency** — Status reads the staged and current nodes for the flag and hashes nothing. A sync on one line of history checks on disk only the staged files the incoming revision changes; a sync of diverged history, a merge, a cherry-pick and a revert check every staged file. Each check reads the file's size and recorded modified time, and hashes it only where those don't settle it.
- **Statelessness** — Unchanged: a staged file is part of the staged state. The merge carry is the same mutable-store entry as before, version 1 where it holds only dirty paths and version 2 where it holds a file staged as unchanged.
- **Determinism** — The same staged state, working tree and incoming revision give the same refusal or the same staged state.

## Migration Plan

The change needs no data migration. It's breaking for C callers, for a running Lore service, for scripts that match the old sync refusal, and for a downgrade while a merge is in progress.

**Upgrade.**

1. Stop a running Lore service with `lore service stop` before or right after installing the new client, since the two sides refuse each other's commands.
2. Rebuild C callers against the new `lore.h`. A caller that only reads the status event and isn't rebuilt keeps working, but doesn't see `flag_unchanged`.
3. Update scripts that match `Unable to sync when there is a staged state` to handle a `LocalModifications` error for a sync the incoming revision changes a staged path in.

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

No implications: nothing new is stored beyond paths in the local staged state and the local merge carry, and nothing is sent.

## Risks and Assumptions

**Assumptions**

- **Assumption:** A user stages few files with no change compared to the repository. — *invalidated if:* a user stages thousands, when a sync checks each on disk and stages each again.

**Risks**

- **Risk:** A sync that has realized the revision leaves unstaged a path it can't stage again. — *mitigation:* the sync marks it dirty and warns, since failing there would leave the working tree on a revision with no anchor.
- **Risk:** A staged directory delete or move is carried by the change to the directory alone. — *mitigation:* files below it follow the directory, the files staged below a moved directory are carried apart, and the sync refuses where the incoming revision changes anything below the directory.
- **Risk:** Status lists a file as unchanged that carries an edit no dirty mark records yet. — *accepted:* status reads no file by design, and a sync and a commit check the disk themselves.

## Drawbacks

- A sync that keeps staged files refuses in more cases, each with its own message to read.
- A sync, a merge and a commit each decide *carries no change* by their own rule, so status can list as unchanged a file a commit then takes as changed.

## Alternatives Considered

### Keep refusing a sync while anything is staged

*Rejected because:* a file staged to mark work in progress would stop every sync, which defeats the marker.

### Carry the dirty paths only

*Rejected because:* a forced sync drops the staged tree without a word, and an unforced one refuses it, so the marker still doesn't survive a sync.

### A separate list of files being worked on

*Rejected because:* a second record beside the staged state disagrees with it, and every command that changes one has to change the other. See [ADR-00051](../developing/decisions/00051-staged-state-survives-a-sync-on-the-same-branch.md).

### One proposal for each part

*Rejected because:* the parts don't stand alone. A file staged as unchanged that the next sync refuses, the next commit drops, or the next merge refuses marks nothing, and carrying a staged state through a sync without a way to stage an unchanged file leaves the user with no marker to carry.

## Prior Art

Perforce opens a file for edit (`p4 edit`) before any change, and a later `p4 sync` doesn't replace a file opened for edit (the "p4 sync" page of the [P4 command reference](https://help.perforce.com/helix-core/server-apps/cmdref/current/Content/CmdRef/p4_sync.html)). The client's `SubmitOptions` say what a submit does with an opened file that carries no change: `revertunchanged` reverts it, and `leaveunchanged` moves it to the default changelist (the "p4 client" page of the [P4 command reference](https://help.perforce.com/helix-core/server-apps/cmdref/current/Content/CmdRef/p4_client.html)). `lore commit --unchanged release` and `keep` take their meaning.

Git has no way to stage a file with no change. The nearest commands do other things: `git add --intent-to-add` records a new path with no content, and `git update-index --assume-unchanged` tells Git to skip checking a file, the opposite of marking it as being worked on.

## Unresolved Questions

None.
