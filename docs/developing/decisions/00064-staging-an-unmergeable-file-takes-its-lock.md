---
status: accepted
date: 2026-12-08
---

# ADR-00064: Staging an unmergeable file takes its lock, and a lock lasts until the change leaves the staged state

## Context and Problem Statement

Lore knows which files are unmergeable, by a file's own decision or the repository's extension list, but nothing takes a lock for them, so two users can still edit the same unmergeable file and meet at the push. The question was when a client takes and releases the lock of an unmergeable file.

## Decision Drivers

- A user learns that a file is taken when starting to change it, not at the push.
- A lock never outlives the work it guards, and never leaks when a command fails halfway.
- An offline client still works on files that aren't unmergeable.
- A user who is behind the branch on a file can't take its lock and then lose the work at the push.
- The fork keeps as few divergences from upstream as it can.

## Considered Options

- Take the lock at the commit.
- Take the lock at the push.
- Take the lock when the file is staged, and release it when the change leaves the staged state or lands on the remote.

## Decision Outcome

Chosen option: take the lock when the file is staged.

- **Acquire.** Every command that adds an unmergeable file to the staged state takes the lock of each file it changed, as one batch: either every lock is taken or none is, and the locks the batch took are released when a later step of the command fails. A lock the caller already holds is not taken again.
- **Stale check.** After taking the locks, the client resolves the remote latest. A file the remote latest changed since the common ancestor fails the stage with `BranchAdvanced`, and the newly taken locks are released.
- **Release.** A lock is released when the change leaves the staged state (`unstage`, `reset`, a commit that finds no change, a forced or reset sync, a forced or reset switch, a restore) or lands on the remote (`push`). A path with a commit not yet pushed keeps its lock. A failed release is read again and retried once.
- **Carry.** A sync that carries staged files takes the locks of the ones that become unmergeable, and a merge carry counts as staged.
- **Unmergeable.** One answer per file, upstream's: the file's own decision, else the repository's `unmergeable` extension list. A file needs its lock when it is unmergeable on either side of the command's change, its current or its staged node (for a sync, also its incoming node). A decision change of a file unmergeable before or after takes the lock, which is stricter than the successor-locks proposal and never weaker than the server.
- **Every repository locks.** There is no check of whether a repository uses locking. A command reaches the lock service only when a file it acts on needs its lock, except a push, which frees what the pushed revisions changed. A release that finds a candidate needing its lock reads the lock status of all its candidates.
- **Offline and unreadable list.** No offline mode is added. A command that needs the lock service fails, before anything is persisted, with an error that names the file and says to run the command without `--offline`, or that the server can't be reached. A file left to the extension list fails the command when the list is stored nowhere locally and can't be read from the server. Offline with no remote configured, no lock can exist, so nothing is refused. Offline commands that act on no unmergeable file keep working.

### Consequences

- Good, because a conflicting edit is found when it starts.
- Good, because the client and the server answer by the same rule.
- Good, because the change adds no fork-only metadata or file format.
- Bad, because a client that predates this takes no locks, so every client of a locking repository needs the version.
- Bad, because an unmergeable file can't be staged offline when a remote is configured: there is no stage-now, lock-later mode.
- Bad, because an instance cloned before the clone stored the repository metadata, or cloned with `--no-tracking`, is refused offline on a file left to the extension list until an online command caches it.
