# Lock unmergeable files

An unmergeable file is one two people shouldn't edit at once, such as a binary asset. Staging one takes its [lock](../glossary.md#lock-n), so another user is told when they start to change it, not at the push. Use this guide to mark which files are unmergeable and to see what staging does with the lock.

## Before you start

- A repository you can commit to, with a remote.
- To set the extension list, you must be the owner or an admin of the repository.

## Mark files unmergeable by extension

The repository's `unmergeable` metadata holds a comma-separated list of extensions. A file left to the list is unmergeable when its extension is in it:

```bash
lore repository metadata set unmergeable "uasset,umap,psd"
```

## Decide for one file

A file's own decision wins over the list. `set` makes files unmergeable, `clear` makes them mergeable, and `auto` gives the decision back to the list:

```bash
lore file unmergeable set Content/Hero.txt
lore file unmergeable clear Content/Hero.psd
lore file unmergeable auto Content/Hero.psd
lore file unmergeable show Content/Hero.txt Content/Hero.psd
```

The decision is staged like any change and commits with it. `show` reports for each file whether it is unmergeable and what decided it.

## What staging does

- Staging an unmergeable file takes its lock. If another user holds it, or the branch has a newer revision that changes the file, the whole stage fails and takes no lock: `lore sync`, then stage again.
- A file is checked on its current and its staged node, so a change of decision that makes a file mergeable or unmergeable takes the lock like an edit.
- The lock is released when the change is pushed, reset, unstaged clean, committed with no change, or discarded by a forced or reset sync or branch switch. A file left dirty, such as one with an unstaged edit, keeps its lock until it is reset, pushed or released with [`lore lock release`](../reference/lore-cli-commands.md#lore-lock-release).
- A command that acts on no unmergeable file makes no lock call, except a push, which reads the locks of
  the files the pushed revisions changed.

## Work offline

With `--offline`, a command that needs the lock service fails, naming the file, before anything is changed: run it without `--offline`. A file left to the extension list also needs the list, which `lore clone` and `lore repository create` store locally. An instance cloned without that copy can't read it offline until an online command caches it.
