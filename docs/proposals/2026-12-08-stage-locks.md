---
lep: 2026-12-08-stage-locks
title: Staging an unmergeable file takes its lock
authors:
  - Marc-Antoine Desroches
status: Draft
created: 2026-12-08
updated: 2026-12-08
---

# Staging an unmergeable file takes its lock

## Summary

Lore marks files unmergeable (a file's own decision, else the repository's extension list) but takes no lock for them, so two users can edit the same unmergeable file and meet at the push. This proposal makes every command that stages an unmergeable file take its lock, refuses a stage when another user holds the lock or the branch has a newer revision that changes the file, and releases the lock when the change is pushed, reset, unstaged clean, committed with no change or discarded by a sync or branch switch. [ADR-00064](../developing/decisions/00064-staging-an-unmergeable-file-takes-its-lock.md) records the decisions.

## Motivation

A lock guards a file two people shouldn't edit at once. Without a lock taken at the start of the work, a user learns of the conflict at the push, after the work is done, and a binary file can't be merged.

## Goals / Non-Goals

### Goals

- A user is told at stage time that an unmergeable file is taken or behind the branch.
- A lock lasts as long as the change is staged or unpushed, and no longer.
- A command that acts on no unmergeable file makes no lock call, offline or not, except a push, which
  reads the locks of the files the pushed revisions changed, and one that needs the lock service fails clearly, before it changes anything, where the service can't be used.

### Non-Goals

- Enforcing locks on the server for clients that don't take them.
- Locking at the file system, before staging.

## Proposed Design

- Staging commands take the locks of the files they changed as one batch, through the existing lock service, keyed by branch and path. A batch that fails takes none.
- After the batch, the client compares the remote latest revision with the current one. A file the newer revisions change fails the stage with `BranchAdvanced`.
- Unstage (a file left dirty, such as one with an unstaged edit, keeps its lock), reset, a commit with no change, a forced or reset sync, a forced or reset switch, a restore and an accepted push release locks. A path with a commit not yet pushed keeps its lock.
- A sync takes the locks of carried staged files that become unmergeable.
- A file needs its lock when it is unmergeable on either side of the command's change, by upstream's one answer: its own decision, else the extension list. Every repository locks by that rule: there is no check of whether a repository uses locking.
- A file left to an extension list that can't be read fails the command, naming the file. `--offline` fails a command that needs the lock service, and one that acts on no unmergeable file works.
- Clone stores the repository metadata so the extension list is readable offline.

## Compatibility

- **Wire format** — N/A.
- **Client/server protocols** — uses the existing lock calls; DynamoDB lock status reads become strongly consistent.
- **On-disk format** — N/A.
- **CLI and public API** — N/A.

## Non-Functional Considerations

- **Concurrency** — the lock service decides between users; a failed batch releases the locks it took.
- **Memory** — the changed paths of one stage are held in memory.
- **Statelessness** — N/A.
- **Determinism** — the same staged state and lock state give the same result.

## Migration Plan

N/A. Every client of a repository that uses locking needs the new version, since an older client takes no locks.

## Security Considerations

No implications: the lock owner is the authenticated identity the server already records.

## Privacy Considerations

No implications: lock calls carry the paths and identity the lock service already receives.

## Risks and Assumptions

**Assumptions**

- **Assumption:** the lock service ignores a lock the caller holds — *invalidated if:* a second acquire by the owner fails.

**Risks**

- **Risk:** a crash between the acquire and the stage leaves a lock — *mitigation:* the owner releases it with `lore lock release`.

## Drawbacks

- Staging an unmergeable file is slower, by one lock call and one remote read.

## Alternatives Considered

### Take the lock at the push

*Rejected because:* the user learns of the conflict after the work is done.

## Prior Art

Perforce takes the lock when a file is opened for edit.

## Unresolved Questions

- None.
