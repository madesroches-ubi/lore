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
- A push of the branch the instance is on frees the locks you hold on that branch whose file is no longer pending in the instance: not staged, not dirty, not carried by a pending merge, and not changed by a commit that is still unpushed. A reset and an unstage free the lock of the file they abandon at once, unless the file is left dirty or changed by a commit that is still unpushed, which keeps its lock until it is reset, pushed or released with [`lore lock release`](../reference/lore-cli-commands.md#lore-lock-release).
- A file dropped by a commit with no change, a sync, a branch switch or a restore keeps its lock until the next push of the branch from an instance on it. An online restore pushes a revision, so its own push frees them.
- A lock you take by hand with `lore lock acquire` on a file that isn't staged is freed by the next push.
- A lock belongs to your identity, not to an instance. A push from one instance frees the locks of files staged only in another instance of yours on the same branch: take them again with `lore lock acquire` before you push from that one.
- A command that acts on no unmergeable file makes no lock call, except a push of the current branch, which
  queries the locks you hold on it (the owner query).

## Work offline

With `--offline`, a command that needs the lock service fails, naming the file, before anything is changed: run it without `--offline`. A file left to the extension list also needs the list, which `lore clone` and `lore repository create` store locally. An instance cloned without that copy can't read it offline until an online command caches it.
