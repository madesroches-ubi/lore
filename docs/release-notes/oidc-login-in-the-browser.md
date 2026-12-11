---
type: feature
---

- `lore-transport`, `lore-revision`: `lore auth login` against an OIDC provider signs in through
  the browser with the authorization code grant and PKCE, the response reaching the CLI on a
  loopback listener: a browser session already signed in to the provider completes the login
  without a prompt. `--no-browser`, a provider without an authorization endpoint, and a browser
  that fails to open keep the device code flow. The CLI prints the login URL in every case.
