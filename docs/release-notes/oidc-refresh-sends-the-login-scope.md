---
type: fix
---

- `lore-transport`: Fixed an OIDC login against Entra ID that could not renew its access token,
  so the CLI answered "Not authenticated" an hour after the login: Entra refused the refresh
  (AADSTS90009) when the public client is also the API. When the server advertises default
  `scopes`, the refresh asks for the scope of the interactive login. A provider refusing that scope (`invalid_scope`) asks for a new login rather than failing the command.
