---
type: breaking
---

- `lore-capi`: `lore_global_args_t` has two new fields carrying a W3C trace context. Recompile
  hosts against the new `lore.h`.
- `lore`: the arguments of a relayed call grew, which changes the protocol's schema hash. Run
  `lore service stop` after upgrading so that the next command starts a service of the new
  version.
