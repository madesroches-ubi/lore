---
status: accepted
date: 2026-12-07
---

# ADR-00062: Staged files survive a sync on the same branch, and a file can be staged with no change

## Context and Problem Statement

A staged file is the user's statement that the file is part of the work in hand. A user edits a file over days, syncs to bring in other people's changes, and commits part of the work on the way. Four behaviours broke that.

- A file with no change couldn't be staged. `lore stage` skipped it, so a user couldn't mark a file as being worked on before editing it.
- `lore sync` refused while anything was staged. With `--force` or `--reset` it went ahead and discarded the staged tree, keeping only the dirty marks. A user who staged work had to commit or unstage it to sync, and a user who forced a sync lost it.
- A commit dropped a staged file that carried no change, since it hashed the file again and found the current revision's content. A commit of nothing else failed with `Nothing staged for commit` ([ADR-00027](00027-ignore-filter-applies-to-untracked-paths-only.md) records that `--force` stages such a file, that status lists it as a staged modification, and that a commit of nothing else fails).
- `lore branch merge`, `lore revision cherry-pick` and `lore revision revert` refused any staged node, with `Cannot merge with staged state`.

The question was which staged state a sync carries, what it does where the incoming revision changes a staged path, and how a file staged with no change is committed.

## Decision Drivers

- A sync never overwrites a local change or deletes work the user marked.
- What a user staged is still staged afterward, without a second command.
- A refusal comes before the working tree changes, so a refused sync changes neither the working tree nor the staged state.
- A staged state belongs to the branch it's staged on.
- Status tells whether a staged file carries a change from what's on disk, as a sync does, and reads no file where the staged size already says it carries one.

## Considered Options

- Keep refusing a sync while anything is staged.
- Carry the dirty paths only, as `--force` does, and drop the staged tree.
- Carry the staged paths on the same branch, and refuse where the incoming revision changes one.
- Keep a separate list of files being worked on, beside the staged state.

## Decision Outcome

Chosen option: carry the staged paths on the same branch, and refuse where the incoming revision changes one, because it keeps the staged state as the only record of what's being worked on.

- **A file with no change can be staged**, with `lore stage --unchanged`. It's a staged modification that carries no change, and status lists it as `M <path> (unchanged)`. Each command decides *carries no change* when it acts. A staged file whose staged size differs from the current revision's carries a change, and status reads no file for it. Status, a sync, a merge, a cherry-pick and a revert compare any other with the current revision's node on disk: mode first, then size and the recorded modified time, then the hash. A stage of an edit that keeps the size, or of a mode change alone, leaves the staged node with the current revision's content address and mode, so the staged node alone can't tell such a file from one that carries no change. A commit hashes the file at commit time, as it hashes every staged file.
- **A sync on the current branch carries the staged state.** After it realizes the new revision, it stages each staged path again on that revision: modifications, edits included, adds, deletes and moves. A staged state records no copy source, so a copy is staged as an add, and the sync carries it as an add. A file below a staged directory move is staged as moved with it, and the move staged again covers it; a file staged with an edit, added or deleted below the moved directory is carried as such. A sync refuses, with `Unable to sync when there is a staged state`, where below a staged directory move a file or a directory was renamed or moved in from elsewhere, or a directory was deleted, since staging the move again would undo that change. A staged delete of a path the new revision deletes too is dropped. A sync changing the view or moving to another branch refuses, as `lore branch switch` does, and so does one whose staged state holds a merge, cherry-pick or revert result, a link change, a conflict or a graft, which a stage can't re-create. `--force` and `--reset` still discard the staged state.
- **A refusal comes first.** Before it realizes anything, a sync refuses, with a `LocalModifications` error, where the incoming revision changes or deletes a file staged as unchanged, adds a path staged as added, changes or moves away a path staged as deleted, edits, adds or moves a file below a directory staged as deleted, or changes the source or the destination of a staged move. `--forward-changes` keeps the local add or delete instead; for a path the revision moves away, it keeps the path off the working tree, writes nothing at the destination, and stages the delete at the destination, so the next commit deletes it. A file staged with an edit that the revision deletes is refused too, unless `--forward-changes`, and one whose content the revision changes is left to the check that refuses a locally modified file, which `--forward-changes` relaxes, so a staged edit and a dirty edit behave alike.
- **A merge, cherry-pick or revert carries files staged as unchanged**, and refuses any other staged change with an `InvalidArguments` error, as it refuses any change it would commit with the merge. The files are held in the merge's carry, outside the staged state, while the merge is in progress, and staged again from the carry when the merge is committed or aborted. The carry is written in its earlier layout, version 1, where it holds only dirty paths, and in version 2 where it holds a file staged as unchanged, so an earlier client loses only a carry that holds such a file. The merge takes an incoming change to such a file, since the user asked for it. A sync that merges diverged history carries the same files, but refuses where the remote changes one, since a sync never changes a staged path.
- **`lore commit --unchanged <release|keep>`** says what a commit does with the files that carry no change. `release`, the default, drops them, as a commit did, and a commit of nothing else ends without a revision, saying how many files it released. `keep` stages them again on the new revision, so a file stays staged across commits.

This changes the consequence [ADR-00027](00027-ignore-filter-applies-to-untracked-paths-only.md) records for a file force-staged with unchanged content: a commit of nothing else no longer fails with `Nothing staged for commit`. Under `release` it ends cleanly, saying how many files it released, and under `keep` it fails as before.

### Consequences

- Good, because a user syncs with work staged, and the work is still staged afterward.
- Good, because a sync never overwrites a staged file: it refuses first, and the tree it refuses is untouched.
- Good, because status, a sync, a merge, a cherry-pick and a revert decide *carries no change* by the same check on disk, so status never flags a file another command takes as changed, and a commit hashes the file itself.
- Bad, because status reads the working tree to set the flag: it hashes on every run each same-size staged file whose modified time isn't recorded, and a virtual instance, which records no time, compares every same-size staged file by content on every run.
- Good, because a staged file can mark work in progress without editing it, and across commits.
- Bad, because a sync re-stages every staged path, a cost that grows with the staged set.
- Bad, because a path that can't be staged again after the working tree has moved is reported and left unstaged, since failing there would leave the tree on a revision with its staged state lost. It stays marked dirty, so the working tree still reports it. Where staging the paths again fails as a whole, the sync keeps the dirty tracking, marks the staged paths dirty, a move's source with its destination, loses only the staged marks with a warning, and returns an error. A failure earlier in the rebase drops the staged state with a warning.
- Bad, because `commit --unchanged keep` only warns where it fails to stage the files again after it made the revision, and so does the commit or abort of a merge that fails to restore its carry, whose files staged as unchanged lose their staging.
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
