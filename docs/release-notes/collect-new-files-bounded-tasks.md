---
type: improvement
---

- `lore-revision`: Pushing, merging or restoring a revision that adds many files takes much less memory while it collects the new fragments, and so does the server's check of a pushed revision: a process that commits and pushes one revision of 1.2 million new files peaks at about 0.8 GiB instead of 2.6 GiB. A client now keeps at most 1,000 lookups of the new files' content in flight for each list of fragments, where the new files had no limit, so a push that adds very many files may collect them more slowly. On the server, `feature.branch_push_max_fragment_lookups_in_flight` now also sets how many lookup tasks each list of fragments a push check collects keeps alive, so a higher value takes more memory as well as more store connections. Content that several new files share is looked up once.
