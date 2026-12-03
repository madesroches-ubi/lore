# Mark files lockable

A [lockable](../glossary.md#lockable) file is one a [lock](../glossary.md#lock-n) guards. Use this guide to mark the files that need a lock in a `.loreattributes` file, and to check which of your paths the file marks. A file that can't be merged, such as a binary asset, usually belongs on the list. So can a text file that two people shouldn't edit at once.

Marking a file lockable records the decision in the repository. Only `lore file attributes` reads it: `lore stage`, `lore sync` and `lore push` don't take or check a lock for it. To take a lock, see [`lore lock acquire`](../reference/lore-cli-commands.md#lore-lock-acquire).

## Before you start

- A repository you can commit to.
- Familiarity with the rule syntax of `.loreignore`, which `.loreattributes` shares. See [Write view filters and ignore files](write-view-filters-and-ignore-files.md#rule-syntax).

## Mark files lockable in `.loreattributes`

`.loreattributes` sits at the repository root. Only that file counts: one in a subdirectory, in a [linked repository](../glossary.md#link) or in a [layer](../glossary.md#layer) does nothing, and a path inside a link or a layer is never lockable here. You commit it, so the rules travel with the repository and change by commit.

Each line is a pattern followed by attributes, separated by spaces or tabs:

```text
# pattern            attributes
*.uasset             lockable
*.umap               lockable
/Rawdata/**          lockable
/Rawdata/**/*.txt    -lockable
```

| Part | Meaning |
| --- | --- |
| **`# text`, blank line** | Skipped. |
| **Pattern** | The first token of the line, in the `.loreignore` syntax: case-insensitive, `/` anchors it, a trailing `/` means directories only, and `*`, `?` and `**` work as they do there. Escape a space in a pattern with a backslash, and a leading `!` as `\!`. A pattern starting with an unescaped `!` is refused: unset an attribute with `-attribute` instead. |
| **`lockable`** | Marks the paths the pattern matches lockable. |
| **`-lockable`** | Takes the mark back from them. |

A pattern with no attributes does nothing.

The last line that matches a path decides, and a line matches a path when its pattern matches the path or any directory above it. A rule on a directory therefore covers everything under it:

```text
/Rawdata/*.txt    -lockable
/Rawdata/         lockable
```

With these two lines, `Rawdata/a.txt` is lockable, because the second line matches the directory `Rawdata`, and it comes last. Swap the lines and `Rawdata/a.txt` isn't lockable.

Lore reads one attribute, `lockable`. A name it doesn't read is kept, and each command that loads the file warns once about it. A leading `!`, a token with an `=`, such as `lockable=true`, an empty `-`, or a file Lore can't decode as text, is refused: the whole file fails to load, and no path is lockable by it. The refusal of the first three names the line, and that of a file Lore can't decode names the file and the reason.

## Check what the file decides for a path

`lore file attributes` shows, for each path you name, whether the path is lockable and the line that decided it. With this `.loreattributes` committed:

```text
/Rawdata/*.txt    -lockable
/Rawdata/         lockable
*.umap            lockable
```

the command reports:

```bash
lore file attributes Rawdata/a.txt Maps/level.umap
```

```text
Rawdata/a.txt:
  lockable: yes
  current:
    lockable (line 2: /Rawdata/)
  staged: no .loreattributes
Maps/level.umap:
  lockable: yes
  current:
    lockable (line 3: *.umap)
  staged: no .loreattributes
```

The command reads two sides:

- **`current`** is the `.loreattributes` the current revision commits.
- **`staged`** is the `.loreattributes` in your working tree, read only while a change to the file is staged. A staged edit takes effect for the commands that read it before you commit, and a staged delete leaves this side without rules.

A path is lockable when either side says so. A path inside a link or a layer is reported as excluded, with no attributes.

## Result

`lore file attributes` reports each path you checked as lockable or not, with the line that decided it, and `.loreattributes` is committed so the whole team shares the rules.

## See also

- [`lore file attributes`](../reference/lore-cli-commands.md#lore-file-attributes) in the CLI command reference
- [Write view filters and ignore files](write-view-filters-and-ignore-files.md) for the pattern syntax
- [ADR-00049: `.loreattributes` marks the lockable files](../developing/decisions/00049-loreattributes-marks-the-lockable-files.md)
