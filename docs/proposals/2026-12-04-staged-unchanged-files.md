---
lep: 2026-12-04-staged-unchanged-files
title: Staged unchanged files, and staged files that survive a sync
authors:
  - Marc-Antoine Desroches
status: Draft
created: 2026-12-04
updated: 2026-12-04
---

# Staged unchanged files, and staged files that survive a sync

## Summary

A staged file is the user's marker that the file is part of the work in hand, but Lore can't stage a file that has no change, refuses to sync while anything is staged, and drops a staged file that carries no change at commit. This proposal lets a user stage a file with no change (`lore stage --unchanged`), lists it in status as `M <path> (unchanged)`, carries the staged state through `lore sync` on the same branch, carries files staged as unchanged through a merge, cherry-pick and revert, and adds `lore commit --unchanged <release|keep>`, which drops the files that carry no change or leaves them staged against the new revision. It changes the C API structures of staging, of the commit, and of the status event.

## Motivation

A user who starts work on a file wants Lore to remember it before the first edit, and to keep remembering it while the branch moves and while parts of the work are committed. Three limits stop that:

- `lore stage` skips a file whose content and mode match the current revision. `--force` stages it, and also walks past the view and the ignore file, so it can't be the everyday way to mark a file.
- `lore sync` refuses while a node is staged. `--force` and `--reset` get past the refusal by discarding the staged tree and keeping only the dirty paths. Dirty paths already survive a sync: an incoming change to a dirty file is refused as a local modification, and `--forward-changes` keeps the local file.
- A commit drops a staged modification that carries no change, and a commit of nothing else fails with "Nothing staged for commit" ([ADR-00027](../developing/decisions/00027-ignore-filter-applies-to-untracked-paths-only.md) records both for a file staged with `--force`).

[Modified file tracking](2026-05-03-modified-file-tracking.md) made dirty state outlive sync, branch switch and commit. This proposal gives the staged state the same lifetime on a branch.

## Goals / Non-Goals

### Goals

1. A user stages a file with no change, with the view and the ignore file still applying.
2. Status shows that a staged file carries no change.
3. A staged state survives `lore sync` on the same branch, and a sync never overwrites a local change to a staged path.
4. A merge, cherry-pick and revert carry files staged as unchanged.
5. A commit either drops the files that carry no change, as today, or leaves them staged, and a commit of nothing else ends cleanly under the first.

### Non-Goals

- Carrying a staged state across a branch switch, a sync that moves to another branch, or a sync that changes the view.
- Carrying staged merge, cherry-pick or revert results through a sync.
- Carrying staged state through a layer sync.

## Proposed Design

**Staging with no change** (Goal 1). `lore stage --unchanged` stages a file path that carries no change as a modification. The view and the ignore file apply as for any stage, which `--force` alone puts a stage past. A directory is never staged as a modification. A directory path with `--unchanged` walks the filesystem under it, as `--scan` does, so it reaches the files that aren't marked dirty.

**Status** (Goal 2). A staged modification of a file whose mode and content match the current revision's is listed under the staged changes as `M <path> (unchanged)`, and the status event carries it as a flag. Status tells it by size, then modified time, then content, and records the modified time of a content match where it can write. A status of a repository with nothing staged reads no file. A sync and a commit decide "carries no change" the same way.

**Sync** (Goal 3). A sync to a revision of the current branch carries every staged path: modifications, edits included, adds, deletes and moves. After it realizes the revision, it stages each path again on it, so the staged state is the one the user had. A sync that changes the view, moves to another branch or carries a staged merge, cherry-pick, revert or layer refuses, as does a branch switch; `--force` and `--reset` discard the staged state, as they do today.

Before the sync changes the working tree, it refuses where the incoming revision changes a staged path, so it never overwrites a local change:

| Staged | The incoming revision | Result |
|---|---|---|
| Modification, unchanged | Changes or deletes the path | Refused |
| Modification, with an edit | Changes or deletes the path | Refused as a locally modified file is; `--forward-changes` keeps the edit, staged |
| Add | Adds the path too | Refused; `--forward-changes` keeps the file, staged as a modification |
| Delete | Deletes the path too | Dropped, nothing being left to delete |
| Delete | Changes the path | Refused; `--forward-changes` keeps the delete |
| Move | Changes its source or its destination | Refused |
| Any | Changes nothing at the path | Staged again, unchanged |

A sync that merges diverged history carries files staged as unchanged the remote doesn't change, and refuses any other staged path.

**Merge, cherry-pick and revert** (Goal 4). They accept files staged as unchanged and refuse any other staged change, since they would commit it with the merge. The files are held aside while the merge is open, so status doesn't list them, and are staged again as unchanged when the merge is committed or aborted.

**Commit** (Goal 5). `lore commit --unchanged release`, the default, drops the files that carry no change, as a commit does today, and reports them. A commit of nothing else ends with "No changes to commit; N unchanged files released" and makes no revision, where it failed with "Nothing staged for commit". `--unchanged keep` stages the files again on the new revision, and a commit of nothing else fails as before. Merge, cherry-pick and revert commit with `release`.

## Compatibility

- **Wire format** — The command structures `LoreFileStageArgs` and `LoreRevisionCommitArgs`, and the event `LoreRepositoryStatusFileEventData`, each gain a field, and `LoreCommitUnchanged` is a new enumeration. A client and a running Lore service from either side of the change refuse each other's commands, as they do for any change of a wire schema, so a service is stopped after an upgrade.
- **Client/server protocols** — N/A. Staging, status, sync and commit run on the client, and a remote sees no change to what a commit or a push sends.
- **On-disk format** — The merge carry blob, a mutable-store entry of an instance, gains a version that records a kind for each path. A build reads both versions. An earlier build reads the new one as no carry, so a merge that holds files staged as unchanged finishes or aborts before a downgrade. Revisions and the staged state's format are unchanged.
- **CLI and public API** — New `lore stage --unchanged` and `lore commit --unchanged`. `lore sync` on the current branch no longer refuses a staged state, and `lore commit` of nothing but files staged as unchanged exits successfully where it failed. In the C API, the three structures above grow, and `lore.h` is regenerated, so callers rebuild against it. Status JSON gains `flagUnchanged`.

## Non-Functional Considerations

- **Concurrency** — A sync and a commit hold the instance's write token while they stage paths again, as they do while they write any state. Status reads files through a filesystem operation, one for the run.
- **Memory** — A sync holds the staged paths in memory, one entry each, and stages them one after another into one state, so it is proportional to the staged set, not to the repository.
- **Statelessness** — Unchanged: a staged file is part of the staged state, and the merge carry is the same blob as before.
- **Determinism** — The same staged state and incoming revision give the same refusal or the same staged state.

## Migration Plan

N/A. No stored data needs migrating, and a repository with no staged unchanged files behaves as before except where a sync, a merge or a commit is newly accepted.

## Security Considerations

No new implications. The commands stage and read files the user's own tools already read, and a sync refuses rather than overwrites.

## Privacy Considerations

No implications: nothing new is stored beyond paths in the local staged state and the local merge carry, and nothing is sent.

## Risks and Assumptions

**Assumptions**

- **Assumption:** A user stages few files with no change compared to the repository. — *invalidated if:* a user stages thousands, when status reads each and a sync stages each again.

**Risks**

- **Risk:** A path that can't be staged again after a sync has realized the revision is left unstaged. — *mitigation:* the sync reports it, since failing would leave the working tree on a revision with no anchor.
- **Risk:** A staged directory delete or move is carried by the change to the directory alone. — *mitigation:* files below it follow the directory, and the sync refuses where the incoming revision changes its source or its destination.

## Drawbacks

- A status of a repository with staged files reads the working tree, where it read none.
- A sync that keeps staged files has more refusals to explain.

## Alternatives Considered

### Keep refusing a sync while anything is staged

*Rejected because:* a file staged to mark work in progress would stop every sync, which defeats the marker.

### Carry the dirty paths only

*Rejected because:* it discards the staged tree, so staged work is lost on `--force`, which is the behaviour the proposal replaces.

### A separate list of files being worked on

*Rejected because:* a second record beside the staged state disagrees with it, and every command that changes one has to change the other. See [ADR-00050](../developing/decisions/00050-staged-state-survives-a-sync-on-the-same-branch.md).

## Prior Art

Perforce's `revertunchanged` and `leaveunchanged` submit options drop or keep the files opened for edit that carry no change, and `lore commit --unchanged` takes their meaning.

## Unresolved Questions

None.
