---
status: accepted
date: 2026-12-07
---

# ADR-00051: Staged files survive a sync on the same branch, and a file can be staged with no change

## Context and Problem Statement

A staged file is the user's statement that the file is part of the work in hand. A user edits a file over days, syncs to bring in other people's changes, and commits part of the work on the way. Three behaviours broke that.

- A file with no change couldn't be staged. `lore stage` skipped it, so a user couldn't mark a file as being worked on before editing it.
- `lore sync` refused while anything was staged. With `--force` or `--reset` it went ahead and discarded the staged tree, keeping only the dirty marks. A user who staged work had to commit or unstage it to sync, and a user who forced a sync lost it.
- A commit dropped a staged file that carried no change, since it hashed the file again and found the current revision's content. A commit of nothing else failed with `Nothing staged for commit` ([ADR-00027](00027-ignore-filter-applies-to-untracked-paths-only.md) records that `--force` stages such a file, that status lists it as a staged modification, and that a commit of nothing else fails).
- `lore branch merge`, `lore revision cherry-pick` and `lore revision revert` refused any staged node, with `Cannot merge with staged state`.

The question was which staged state a sync carries, what it does where the incoming revision changes a staged path, and how a file staged with no change is committed.

## Decision Drivers

- A sync never overwrites a local change or deletes work the user marked.
- What a user staged is still staged afterward, without a second command.
- A refusal comes before the working tree changes, so a refused sync writes nothing.
- A staged state belongs to the branch it's staged on.
- Status reads no file to tell whether a staged file carries a change, and a sync and a commit don't take its word for what's on disk.

## Considered Options

- Keep refusing a sync while anything is staged.
- Carry the dirty paths only, as `--force` does, and drop the staged tree.
- Carry the staged paths on the same branch, and refuse where the incoming revision changes one.
- Keep a separate list of files being worked on, beside the staged state.

## Decision Outcome

Chosen option: carry the staged paths on the same branch, and refuse where the incoming revision changes one, because it keeps the staged state as the only record of what's being worked on.

- **A file with no change can be staged**, with `lore stage --unchanged`. It's a staged modification that carries no change, and status lists it as `M <path> (unchanged)`. Each command decides *carries no change* when it acts. Status compares the staged node's hash, size and mode with the current revision's node, and reads no file. A sync, a merge, a cherry-pick and a revert compare the file on disk with the current revision's node: size first, then the recorded modified time, then the hash. A commit hashes the file at commit time, as it hashes every staged file.
- **A sync on the current branch carries the staged state.** After it realizes the new revision, it stages each staged path again on that revision: modifications, edits included, adds, deletes and moves. A copy is staged as the add it is, since a staged state records no copy source, and is carried as one. A staged delete of a path the new revision deletes too is dropped. A sync changing the view or moving to another branch refuses, as `lore branch switch` does, and so does one whose staged state holds a merge or layer result, a link change, a conflict or a graft, which a stage can't re-create. `--force` and `--reset` still discard the staged state.
- **A refusal comes first.** Before it realizes anything, a sync refuses, with a `LocalModifications` error, where the incoming revision changes a file staged as unchanged, adds a path staged as added, changes a path staged as deleted, or changes the source or the destination of a staged move. A file staged with an edit is left to the check that refuses a locally modified file, which `--forward-changes` relaxes, so a staged edit and a dirty edit behave alike.
- **A merge, cherry-pick or revert carries files staged as unchanged**, and refuses any other staged change with an `InvalidArguments` error, as it refuses any change it would commit with the merge. The files are held in the merge's carry, outside the staged state, while the merge is in progress, and staged again from the carry when the merge is committed or aborted. The carry is written in its earlier layout, version 1, where it holds only dirty paths, and in version 2 where it holds a file staged as unchanged, so an earlier client loses only a carry that holds such a file. The merge takes an incoming change to such a file, since the user asked for it. A sync that merges diverged history carries the same files, but refuses where the remote changes one, since a sync never changes a staged path.
- **`lore commit --unchanged <release|keep>`** says what a commit does with the files that carry no change. `release`, the default, drops them, as a commit did, and a commit of nothing else ends without a revision, saying how many files it released. `keep` stages them again on the new revision, so a file stays staged across commits.

This changes the consequence [ADR-00027](00027-ignore-filter-applies-to-untracked-paths-only.md) records for a file force-staged with unchanged content: a commit of nothing else no longer fails with `Nothing staged for commit`. Under `release` it ends cleanly, saying how many files it released, and under `keep` it fails as before.

### Consequences

- Good, because a user syncs with work staged, and the work is still staged afterward.
- Good, because a sync never overwrites a staged file: it refuses first, and the tree it refuses is untouched.
- Good, because status reads nodes alone, so listing a staged state costs no disk read.
- Bad, because status, sync and commit decide *carries no change* each their own way, so status can list as unchanged a file a commit then takes as changed, where an edit carries no dirty mark yet.
- Good, because a staged file can mark work in progress without editing it, and across commits.
- Bad, because a sync re-stages every staged path, a cost that grows with the staged set.
- Bad, because a path that can't be staged again after the working tree has moved is reported and left unstaged, since failing there would leave the tree on a revision with no anchor. It stays marked dirty, so the working tree still reports it. A rebase of the whole staged state that fails there drops the staged state with a warning, and the sync returns an error.
- Bad, because `commit --unchanged keep` only warns where it fails to stage the files again after it made the revision.
- Bad, because a sync across branches still refuses a staged state, and a user has to commit, reset or unstage first.
- Bad, because a merge that holds files staged as unchanged hides them from status until it's committed or aborted.

## Pros and Cons of the Options

### Keep refusing a sync while anything is staged

- Good, because it changes nothing.
- Bad, because staging stops a sync, so a file can't stay staged while its owner keeps up with the branch.

### Carry the dirty paths only

- Good, because it's what a forced sync does already.
- Bad, because the staged tree is discarded, so what the user staged is lost without a word.

### Carry the staged paths on the same branch

- Good, because the staged state is the one record of the work, and the refusals cover each way a sync could overwrite it.
- Bad, because a sync has more to check and to restore.

### Keep a separate list of files being worked on

- Good, because a sync need not touch the staged state.
- Bad, because a second record disagrees with the first, and every command that changes one has to change the other.

## More Information

- [LEP 2026-12-04-staged-unchanged-files](../../proposals/2026-12-04-staged-unchanged-files.md) proposes the change, with its compatibility and migration plan.
- This decision changes the last consequence of [ADR-00027](00027-ignore-filter-applies-to-untracked-paths-only.md), as *Decision Outcome* says. ADR-00027's body stays unchanged, and the rest of it stands, so it isn't superseded.
