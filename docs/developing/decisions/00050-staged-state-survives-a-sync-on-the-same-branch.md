---
status: accepted
date: 2026-12-04
---

# ADR-00050: Staged files survive a sync on the same branch, and a file can be staged with no change

## Context and Problem Statement

A staged file is the user's statement that the file is part of the work in hand. A user edits a file over days, syncs to bring in other people's changes, and commits part of the work on the way. Three behaviours broke that.

- A file with no change couldn't be staged. `lore stage` skipped it, so a user couldn't mark a file as being worked on before editing it.
- `lore sync` refused while anything was staged. With `--force` or `--reset` it went ahead and discarded the staged tree, keeping only the dirty marks. A user who staged work had to commit or unstage it to sync, and a user who forced a sync lost it.
- A commit dropped a staged file that carried no change ([ADR-00027](00027-ignore-filter-applies-to-untracked-paths-only.md) records that `--force` stages one and status lists it as a staged modification). A commit of nothing else failed with "Nothing staged for commit".

The question was which staged state a sync carries, what it does where the incoming revision changes a staged path, and how a file staged with no change is committed.

## Decision Drivers

- A sync never overwrites a local change or deletes work the user marked.
- What a user staged is still staged afterwards, without a second command.
- A refusal comes before the working tree changes, so a refused sync writes nothing.
- A staged state belongs to the branch it is staged on.
- One definition of "carries no change" for status, sync and commit.

## Considered Options

- Keep refusing a sync while anything is staged.
- Carry the dirty paths only, as `--force` does, and drop the staged tree.
- Carry the staged paths on the same branch, and refuse where the incoming revision changes one.
- Keep a separate list of files being worked on, beside the staged state.

## Decision Outcome

Chosen option: carry the staged paths on the same branch, and refuse where the incoming revision changes one, because it keeps the staged state as the only record of what is being worked on.

- **A file with no change can be staged**, with `lore stage --unchanged`. It is a staged modification that carries no change, and status lists it as `M <path> (unchanged)`. A file carries no change where its mode matches the current revision's and its content does: size first, then modified time, then content, so a status doesn't hash a file that a modified time settles.
- **A sync on the current branch carries the staged state.** After it realizes the new revision, it stages each staged path again on that revision: modifications, edits included, adds, deletes and moves. A staged delete of a path the new revision deletes too is dropped. A sync changing the view, moving to another branch, or carrying a staged merge or layer refuses, as `lore branch switch` does, and `--force` and `--reset` still discard the staged state.
- **A refusal comes first.** Before it realizes anything, a sync refuses where the incoming revision changes a file staged as unchanged, adds a path staged as added, changes a path staged as deleted, or changes the source or the destination of a staged move. A file staged with an edit is left to the check that refuses a locally modified file, which `--forward-changes` relaxes, so a staged edit and a dirty edit behave alike.
- **A merge, cherry-pick or revert carries files staged as unchanged**, and refuses any other staged change, as it refuses any change it would commit with the merge. The files are held in the merge's carry, outside the staged state, and staged again when the merge is committed or aborted. A sync that merges diverged history takes the same rule, and refuses where the remote changes the file.
- **`lore commit --unchanged <release|keep>`** says what a commit does with the files that carry no change. `release`, the default, drops them and reports them, as a commit did, and a commit of nothing else ends without a revision. `keep` stages them again on the new revision, so a file stays staged across commits.

This changes the consequence [ADR-00027](00027-ignore-filter-applies-to-untracked-paths-only.md) records for a file force-staged with unchanged content: a commit of nothing else no longer fails with "Nothing staged for commit". Under `release` it ends cleanly, saying how many files it released, and under `keep` it fails as before.

### Consequences

- Good, because a user syncs with work staged, and the work is still staged afterwards.
- Good, because a sync never overwrites a staged file: it refuses first, and the tree it refuses is untouched.
- Good, because status, sync and commit read "carries no change" one way, so what status shows as unchanged is what a commit releases.
- Good, because a staged file can mark work in progress without editing it, and across commits.
- Bad, because a sync re-stages every staged path, a cost that grows with the staged set, and a status reads each staged file once to tell whether it carries a change.
- Bad, because a path that can't be staged again after the working tree has moved is reported and left unstaged, since failing there would leave the tree on a revision with no anchor. It stays marked dirty, so the working tree still reports it.
- Bad, because a sync across branches still refuses a staged state, and a user has to commit, reset or unstage first.
- Bad, because a merge that holds files staged as unchanged hides them from status until it is committed or aborted.

## Pros and Cons of the Options

### Keep refusing a sync while anything is staged

- Good, because it changes nothing.
- Bad, because staging stops a sync, so a file can't stay staged while its owner keeps up with the branch.

### Carry the dirty paths only

- Good, because it is what a forced sync does already.
- Bad, because the staged tree is discarded, so what the user staged is lost without a word.

### Carry the staged paths on the same branch

- Good, because the staged state is the one record of the work, and the refusals cover each way a sync could overwrite it.
- Bad, because a sync has more to check and to restore.

### Keep a separate list of files being worked on

- Good, because a sync need not touch the staged state.
- Bad, because a second record disagrees with the first, and every command that changes one has to change the other.
