---
lep: 2026-12-08-stage-locks
title: Staging an unmergeable file takes its lock
authors:
  - Marc-Antoine Desroches
status: Draft
created: 2026-12-08
updated: 2026-12-15
---

# Staging an unmergeable file takes its lock

## Summary

Lore marks files unmergeable (a file's own decision, else the repository's extension list) but takes no lock for them, so two users can edit the same unmergeable file and meet at the push. This proposal makes every command that stages an unmergeable file take its lock, refuses a stage when another user holds the lock or the branch has a newer revision that changes the file, and frees the lock at a push, which sweeps the caller's locks on files no longer pending in the instance, and at once when the file is reset or unstaged clean. A file abandoned by a sync, a branch switch, a restore or a commit with no change keeps its lock until the next push of the branch. [ADR-00064](../developing/decisions/00064-staging-an-unmergeable-file-takes-its-lock.md) records the decisions.

## Motivation

A lock guards a file two people shouldn't edit at once. Without a lock taken at the start of the work, a user learns of the conflict at the push, after the work is done, and a binary file can't be merged.

## Goals / Non-Goals

### Goals

- A user is told at stage time that an unmergeable file is taken or behind the branch.
- A lock lasts as long as the change is staged or unpushed, and no longer than the next push of the branch after it is abandoned.
- A command that acts on no unmergeable file makes no lock call, offline or not, except a push of the current branch, which queries the locks the caller holds.
- A command that needs the lock service fails clearly, before it changes anything, where the service can't be used.

### Non-Goals

- Enforcing locks on the server for clients that don't take them.
- Locking at the file system, before staging.
- Locks taken when a tool opens a file for editing, which the [successor-locks proposal](2026-06-19-successor-locks-unmergeable-files.md) leaves to a follow-on design.
- A stage-now, lock-later mode for working offline.

This proposal is a client-side step that works with the existing lock service. The successor-locks proposal makes the server conclude a file's lock at the push. The push sweep here still frees the locks that no push of the file concludes: those of files a sync, a switch, a restore or a commit with no change dropped, and those that leaked.

## Proposed Design

- Staging commands take the locks of the files they changed as one batch, through the existing lock service, keyed by branch and path. A batch that fails takes none.
- After the batch, the client compares the remote latest revision with the current one. A file the newer revisions change fails the stage with `BranchAdvanced`.
- Unstage (a file left dirty, such as one with an unstaged edit, keeps its lock) and reset release the lock of the file they abandon at once. A push of the instance's current branch sweeps: it lists the caller's locks on the branch and releases those whose file is not staged, dirty, carried by a pending merge or changed by a commit still unpushed. A commit with no change, a sync, a switch and a restore release nothing themselves, so the next push of the branch frees the locks of the files they dropped; an online restore pushes a revision, so its own push sweeps. A path with a commit not yet pushed keeps its lock.
- A sync takes the locks of carried staged files that become unmergeable.
- A file needs its lock when it is unmergeable on either side of the command's change, by upstream's one answer: its own decision, else the extension list. Every repository locks by that rule: there is no check of whether a repository uses locking.
- A file left to an extension list that can't be read fails the command, naming the file. `--offline` fails a command that needs the lock service, and one that acts on no unmergeable file works.
- Clone stores the repository metadata so the extension list is readable offline.
- Files inside a link take no lock.

A lock belongs to an identity, not to an instance: the lock service records only its owner. The sweep treats a lock as abandoned when its file is not pending in the instance that pushes, so a push from one instance frees a lock that another instance of the same identity, on the same branch, still holds staged. A lock recorded as `<unknown>` counts as the caller's, so the sweep frees it too, where the server allows it. Without `[server.auth]`, the server records every caller as `<unknown>`, so no lock tells one user from another there.

## Compatibility

- **Wire format** — N/A.
- **Client/server protocols** — uses the existing lock calls; DynamoDB lock status reads become strongly consistent.
- **On-disk format** — no new format. Clone writes the repository metadata and its hash into the local store, in the records `lore repository create` already writes, and a discarding restore or switch deletes the pending merge carry. An older client reads both as before.
- **CLI and public API** — the commands that stage an unmergeable file (`stage`, `dirty` of a move or a copy, `file unmergeable set|clear|auto`, `file obliterate`, `link add|remove|update`, `dependency add`, `branch merge resolve`, a `commit` that stages promoted directory moves, and a `sync` that carries staged files) can now fail, before changing anything, when another user holds its lock, when the branch has a newer revision that changes it (`BranchAdvanced`), or when the lock service or the extension list can't be reached (`NotConnected`), offline included. `reset` and `unstage` of an unmergeable file can fail with `NotConnected` the same way. A script that stages an unmergeable file offline with a remote configured now fails. Every push of the current branch now queries the locks the caller holds, and frees those on files not pending: a lock taken with `lore lock acquire` or `lore_lock_file_acquire` on a file not staged is freed by the next push of the branch. The same applies to C API callers through `lore-revision`.

## Non-Functional Considerations

- **Concurrency** — the lock service decides between users; a failed batch releases the locks it took.
- **Latency** — a stage reads the repository's extension list from the server once per command, online, and a stage of an unmergeable file adds a lock call and a read of the remote latest revision. A push of the current branch adds one or two owner queries and, where they list a lock, a lock status read for each and a read of the unpushed changes.
- **Memory** — the changed paths of one stage are held in memory, and the sweep holds the caller's locks on the branch and the unpushed changes.
- **Statelessness** — N/A.
- **Determinism** — the same staged state and lock state give the same result.

## Migration Plan

An older client takes no locks and frees none at the push, and a newer client can't tell that another user's change came from one. While both run against a repository, the older clients' edits of unmergeable files are unprotected, as they are today. Once every client has the new version, every stage of an unmergeable file takes its lock.

A repository whose `unmergeable` extension list is already set starts locking those files when its clients upgrade, since there is no opt-in. Operators of such a repository should check the list before upgrading.

Rolling back to an older client leaves the locks held at the time held. Their owners free them with `lore lock release`.

## Security Considerations

With `[server.auth]`, the lock owner is the authenticated identity the server already records, and a caller frees only its own locks. With `server.trust_unsigned_identity`, the identity is self-asserted, so any caller can claim another's locks, as it can today with `lore lock release`. Without either, the server records every caller as `<unknown>` and lets any caller unlock: there, the push sweep frees the locks of other users on the branch whose files are not pending in the pushing instance. Locking protects nothing between users on such a server, today or with this proposal.

## Privacy Considerations

No implications: lock calls carry the paths and identity the lock service already receives.

## Risks and Assumptions

**Assumptions**

- **Assumption:** the lock service ignores a lock the caller holds — *invalidated if:* a second acquire by the owner fails.
- **Assumption:** the owner index the sweep queries can lag a lock just taken or freed — *invalidated if:* a lock is freed that its status read shows held by someone else. The sweep reads each listed lock's status again before it unlocks.

**Risks**

- **Risk:** a crash between the acquire and the stage leaves a lock — *mitigation:* the owner releases it with `lore lock release`, and the next push of the branch frees it too.
- **Risk:** a push from one instance frees a lock another instance of the same identity holds staged on the same branch — *mitigation:* none in this proposal. A user who works on one branch from several instances takes the lock again with `lore lock acquire` before pushing from the other. Lore already warns when several instances are on one branch.
- **Risk:** a failed sweep leaves locks held — *mitigation:* it is a warning that names `lore lock release`, and the next push sweeps again.
- **Risk:** a lock on a file abandoned on a branch that is never pushed again stays held — *mitigation:* `lore lock release`, and `lore lock status` shows it.

## Drawbacks

- Staging is slower online by one read of the extension list, and staging an unmergeable file by one lock call and one read of the remote latest revision.
- Every push of the current branch costs an owner query and, where the caller holds a lock, a status read and a read of the unpushed changes, even in a repository with no unmergeable file.
- An unmergeable file can't be staged offline when a remote is configured.
- A file dropped by a sync, a switch, a restore or a commit with no change keeps its lock until the next push of the branch.

## Alternatives Considered

### Take the lock at the push

*Rejected because:* the user learns of the conflict after the work is done.

### Take the lock at the commit

*Rejected because:* a user can stage and keep working for a long time before committing, and learns of the conflict only then.

### Release the lock in each command that drops a file

Each of commit, sync, restore and switch releases the locks of the files it drops. *Rejected because:* each command needs its own release, with its own unpushed-commit guard and failure handling, and a lock that leaks through any path that misses one stays held. One sweep at the push catches every case.

### Keep locking manual

Users take locks with `lore lock acquire`, as today. *Rejected because:* a lock nobody is made to take protects nothing.

## Prior Art

Perforce takes an exclusive lock when a file of an exclusive-open (`+l`) type is opened for edit, and frees it at submit or revert, much as this proposal takes the lock at stage and frees it at push or reset. Git LFS and Subversion (`svn:needs-lock`) leave the lock to the user, who takes and frees it by hand.

## Unresolved Questions

- None.
