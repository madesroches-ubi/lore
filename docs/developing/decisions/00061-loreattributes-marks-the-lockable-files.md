---
status: accepted
date: 2026-12-02
---

# ADR-00061: A committed `.loreattributes` file marks the lockable files

## Context and Problem Statement

A lock guards a file that two people shouldn't edit at once. Which files those are has to be a decision of the repository: every user, and later the server, must read the same answer, and a team changes the answer over time, so the change belongs in the history.

The [successor locks proposal](../../proposals/2026-06-19-successor-locks-unmergeable-files.md) answers it per file, with the unmergeability bits of a node's mode ([ADR-00047](00047-a-node-mode-holds-lore-flags-in-its-top-bits.md)), and per extension, with a list in the repository's metadata. Neither names files by path: a rule such as "everything under `Rawdata/` except the text files" needs one entry for each file. Both also tie locking to what a file is. Some binary files merge, and some text files, such as a lookup table two people edit, need a lock all the same.

The question was where the rules that mark a file lockable live, what they look like, and how a command reads them.

## Decision Drivers

- Rules name paths and patterns, as `.loreignore` does, and a user who knows one syntax knows both.
- The rules change by commit, review and merge like the files they describe.
- Every reader, in one process or another, reads the same rules for a revision.
- The name of what a rule sets doesn't say how a file merges, which it doesn't decide.
- A format that carries other per-path attributes later without a new file.

## Considered Options

- The per-file unmergeable bits and the extension list of the successor locks proposal.
- A committed `.loreattributes` file at the repository root, in the `.loreignore` pattern syntax.
- A `.loreattributes` file in any directory, as Git reads `.gitattributes`.

## Decision Outcome

Chosen option: a committed `.loreattributes` file at the repository root, because it names files by pattern, travels in the revision, and reads with a syntax users already know.

The format:

- **One file, at the root of the outer repository.** Links and layers are out of scope: a path inside one is excluded, and their own repositories' rules don't apply through the outer one.
- **One rule per line.** The pattern is the first whitespace-delimited token, in the `.loreignore` syntax, compiled by the same code. A space in a pattern is escaped with a backslash. The rest of the line is attributes: `name` sets one and `-name` unsets it. A pattern with no attributes does nothing.
- **The last matching line decides, for each attribute apart.** A line matches a path when it matches the path or an ancestor directory, so a rule on a directory covers what's under it.
- **The attribute is named `lockable`**, the one key read. Any other key is kept and reported once per command rather than refused, so a file written for a later version loads.
- **A refused file is refused whole.** A leading unescaped `!`, a token holding `=`, an empty `-` and bytes that don't decode fail the load, naming the line for the first three and the file and the reason for the last, because a file that loads missing a rule marks fewer files than it says. `-name` is how an exception is written.
- **Rules are read from the current revision's tree, and from the working tree where `.loreattributes` is staged.** The committed side comes from the revision the caller supplies. The staged side comes from the working tree's file where it's staged, which the staged state alone doesn't hold, since a staged modify keeps its parent's content address. A staged delete leaves that side without rules. A path is lockable where either side says so.

The proposal's per-file bits stay as they are. Once its `lore file unmergeable` commands exist, `.loreattributes` supplies the default for a file whose bits are on auto, and a file's own bits override it.

### Consequences

- Good, because one rule marks a directory, an extension or a pattern, and a change of the rules is a reviewed commit.
- Good, because the parser reuses the `.loreignore` compiler, so the two files can't disagree on what a pattern means.
- Good, because the attribute syntax carries more keys without a format change.
- Bad, because there are now two places a file's lockability can be set, the file and, later, the node's bits, with a precedence a user has to learn.
- Bad, because the staged side reads the working tree, so a command that decides lockability reads the disk once per run.
- Bad, because a path inside a link or a layer can't be marked from the outer repository.
- Bad, because a lookup checks every rule against the path and each ancestor, so its cost grows with the number of rules and the depth of the path, and the file is read whole with no size limit. A per-file consult on the push path needs an index over the rules, as the ignore filter builds, and a cap on the file's size, as a follow-up.

## Pros and Cons of the Options

### The per-file unmergeable bits and the extension list

- Good, because the decision is part of each node and merges with it.
- Bad, because it names files one at a time or by extension, not by path.
- Bad, because it ties locking to the merge behavior of a type of file.

### A `.loreattributes` file in any directory

- Good, because a directory owner holds the rules beside the files.
- Bad, because every lookup walks each ancestor's file, and a revision's rules are as many reads as it has directories.
- Bad, because rules in several files need a precedence among them, which the single file avoids.

## More Information

The format is read by `lore_revision::attributes`, and `lore file attributes` shows its decisions.
