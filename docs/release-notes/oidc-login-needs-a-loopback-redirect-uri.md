---
type: breaking
---

- `lore-transport`: an OIDC login without `--no-browser` now uses the authorization code grant
  whenever the provider advertises an authorization endpoint, which OpenID Connect Discovery
  requires of every provider. The public client named by `[server.auth.oidc] client_id` must accept
  the redirect URI `http://localhost/` on any port; register it, as a public client (mobile and
  desktop) redirect URI in Entra ID. Until it is registered, the provider shows an error page and
  the login ends when its session expires, after five minutes: log in with `--no-browser`.
- `lore`: `LORE_EVENT_AUTH_URL` is emitted whenever a login session starts, browser or not, and
  `user_code` is empty for a browser session. A client that showed the event as "open this URL"
  only when it had asked for no browser should show it as the URL to open if the browser does not
  open.
