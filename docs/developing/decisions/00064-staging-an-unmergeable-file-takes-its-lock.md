---
status: accepted
date: 2026-12-08
---

# ADR-00064: Staging an unmergeable file takes its lock, and a lock lasts until a push frees it or the file is reset or unstaged

## Context and Problem Statement

Lore knows which files are unmergeable, by a file's own decision or the repository's extension list, but nothing takes a lock for them, so two users can still edit the same unmergeable file and meet at the push. The question was when a client takes and releases the lock of an unmergeable file.

## Decision Drivers

- A user learns that a file is taken when starting to change it, not at the push.
- A lock never outlives the work it guards for long, and never leaks when a command fails halfway: an abandoned file keeps its lock until the next push of the branch.
- An offline client still works on files that aren't unmergeable.
- A user who is behind the branch on a file can't take its lock and then lose the work at the push.
- The fork keeps as few divergences from upstream as it can.

## Considered Options

- Take the lock at the commit.
- Take the lock at the push.
- Take the lock when the file is staged, and release it when the file is reset or unstaged, and at a push, which frees the caller's locks on files no longer pending in the instance (an abandoned file keeps its lock until the next push of the branch).

## Decision Outcome

Chosen option: take the lock when the file is staged.

- **Acquire.** Every command that adds an unmergeable file to the staged state takes the lock of each file it changed, as one batch: either every lock is taken or none is, and the locks the batch took are released when a later step of the command fails. A lock the caller already holds is not taken again.
- **Stale check.** After taking the locks, the client resolves the remote latest. A file the remote latest changed since the common ancestor fails the stage with `BranchAdvanced`, and the newly taken locks are released.
- **Release.** `reset` and `unstage` release the lock of a file they abandon at once. A `push` of the instance's current branch sweeps: it lists the caller's locks on the branch (an owner query, once for the caller's identity and once for locks recorded without one) and releases those whose file is no longer staged, dirty or carried by a pending merge, and not changed by a commit still unpushed. That frees the files the push published, and the files a commit that found no change, a sync, a restore or a branch switch dropped, and any lock that leaked. Those commands release nothing themselves, so an abandoned file keeps its lock until the next push of the branch from an instance on it, or `lore lock release`. An online restore pushes a revision, so its own push sweeps. A path with a commit not yet pushed keeps its lock. A failed release for the caller's identity is read again and retried once. The sweep's release of the locks recorded without an identity, which a server that trusts unsigned identities may refuse to free, sends each batch once and logs a refusal at debug level. A reset or an unstage sends those locks in batches of their own, read again and retried like the rest, so that a refusal doesn't keep the caller's other locks.
- **Carry.** A sync that carries staged files takes the locks of the ones that become unmergeable, and a merge carry counts as staged.
- **Unmergeable.** One answer per file, upstream's: the file's own decision, else the repository's `unmergeable` extension list. A file needs its lock when it is unmergeable on either side of the command's change, its current or its staged node (for a sync, also its incoming node). A decision change of a file unmergeable before or after takes the lock, which is stricter than the successor-locks proposal and never weaker than the server.
- **Every repository locks.** There is no check of whether a repository uses locking. A command reaches the lock service only when a file it acts on needs its lock, except a push of the current branch, which queries the locks the caller holds. A release that finds a candidate needing its lock reads the lock status of all its candidates.
- **Offline and unreadable list.** No offline mode is added. A command that needs the lock service fails, before anything is persisted, with an error that names the file and says to run the command without `--offline`, or that the server can't be reached. A file left to the extension list fails the command when the list is stored nowhere locally and can't be read from the server. Offline with no remote configured, no lock can exist, so nothing is refused. Offline commands that act on no unmergeable file keep working.

### Consequences

- Good, because a conflicting edit is found when it starts.
- Good, because the client and the server answer by the same rule.
- Good, because the change adds no fork-only metadata or file format.
- Bad, because a client that predates this takes no locks, so every client of a locking repository needs the version.
- Bad, because an unmergeable file can't be staged offline when a remote is configured: there is no stage-now, lock-later mode.
- Bad, because an instance cloned before the clone stored the repository metadata, or cloned with `--no-tracking`, is refused offline on a file left to the extension list until an online command caches it.
- Bad, because a lock belongs to an identity, not an instance: a push from one instance frees a lock that another instance of the same identity holds staged on the same branch.
- Bad, because a lock recorded as `<unknown>` counts as the caller's, so on a server without `[server.auth]`, which records every caller as `<unknown>`, the sweep frees other users' locks whose file isn't pending in the pushing instance.
- Bad, because a lock taken with `lore lock acquire` on a file that isn't staged is freed by the next push of the branch.
