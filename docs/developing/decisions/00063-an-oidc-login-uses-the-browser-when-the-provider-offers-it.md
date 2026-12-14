---
status: accepted
date: 2026-12-11
---

# ADR-00063: An OIDC login uses the browser whenever the provider advertises an authorization endpoint

## Context and Problem Statement

An interactive OIDC login was the device authorization grant only: the user opens a page, enters
or confirms a code, picks an account, and signs in, with a password and a second factor where the
provider asks for them, on every login. The authorization code grant with PKCE, with the response
delivered to a loopback listener (RFC 8252 §7.3), lets a browser already signed in to the provider
complete the login without a prompt. It needs the provider's client to accept a loopback redirect
URI, which the device grant does not.

The [OIDC proposal](../../proposals/2026-08-20-oidc-oauth2-authentication.md) makes the device
grant the interactive login and leaves the loopback listener to later work. This decision departs
from it.

The questions were what decides, for a login without `--no-browser`, which of the two grants the
client uses, and how a poll finds the state of a browser session, which the `Authentication` trait
passes only as a session code.

## Decision Drivers

- A user of a provider set up for the browser login signs in without a prompt, with no setting to
  find.
- `--no-browser` keeps working from a machine with no browser, such as one reached over SSH, and so
  does a login whose browser fails to open.
- No change to the protocol: a field in the advertised `Oidc` message could collide with one the
  upstream repository adds, which this fork merges regularly.
- The change stays small in the files it shares with the upstream repository.

## Considered Options

- The client uses the browser login whenever the provider's discovery document advertises an
  `authorization_endpoint`.
- The server opts in with a `[server.auth.oidc]` setting it advertises to clients.
- The user opts in with a client setting or flag.

## Decision Outcome

Chosen option: the client uses the browser login whenever the provider advertises an
`authorization_endpoint`, because it needs no setting, no protocol change and no server change, and
keeps the change to the shared files to a few hooks.

- The device grant remains for `--no-browser`, for a provider without an authorization endpoint or
  with one that is not https, when the loopback listener cannot bind, and when the browser fails to
  open.
- `Authentication::start_browser_auth_session` opens the session, and defaults to
  `start_auth_session`, so a backend without a browser flow is unchanged.
- A browser session's state, the PKCE verifier, the redirect URI and the response the listener
  receives, lives in a process-wide registry keyed by its session code, which carries a prefix of
  the grant's own. `poll_auth_session` routes a session code with that prefix to the grant. A
  session leaves the registry when a poll ends it or once its lifetime has passed, and its listener
  stops with it.

### Consequences

- Good, because a user whose browser is signed in to the provider logs in without a prompt, and a
  server needs no new release or setting.
- Good, because the protocol is unchanged, and the shared files change by a few lines: the grant is
  a module of its own, and the trait method that selects it has a default.
- Bad, because OpenID Connect Discovery requires every provider to advertise an authorization
  endpoint, so every deployment switches to the browser login. One whose provider client does not
  accept `http://localhost/` gets an error page from the provider instead of a login, and the
  client waits for the session to expire, five minutes, before it fails. Its users log in with
  `--no-browser` until the redirect URI is registered.
- Bad, because a session abandoned without a terminal poll keeps its listener until its lifetime
  passes.
- Bad, because the upstream repository would need an opt-in before taking this change.

## Pros and Cons of the Options

### The server opts in with a `[server.auth.oidc]` setting

- Good, because no deployment changes behavior until its operator registers the redirect URI and
  sets it.
- Bad, because it adds a field to the advertised `Oidc` message, a protocol change that can collide
  with the upstream repository's next field.
- Bad, because a deployment needs a new server release and configuration before any user benefits.

### The user opts in with a client setting or flag

- Good, because nothing changes for a user who does not ask for it.
- Bad, because every user has to find the setting to benefit, which defeats a login without a
  prompt.

## More Information

The grant is `lore_transport::auth::oidc::authorization_code`, and the session choice is
`lore_revision::auth::login::open_session`. If the upstream repository adds a browser login of its
own, this fork takes it in place of this one, and this ADR is superseded.
