// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The authorization code grant (RFC 6749 §4.1) with PKCE (RFC 7636), for a native client
//! that receives the authorization response on a loopback listener (RFC 8252 §7.3).
//!
//! The login runs as an interactive session, as the device grant does: [`authorize`] binds
//! the listener and returns the authorization URL for the browser, and each [`poll`] is
//! pending until the browser has delivered the response, then redeems the code.
//!
//! Sessions live in a process-wide registry keyed by a session code with this grant's prefix,
//! since the trait hands a poll only the session code. A session leaves it when a poll ends it,
//! or once its lifetime has passed, at the next [`authorize`] or [`poll`]; its listener stops
//! with it, and by its lifetime at the latest. The listener runs outside the call's context, so
//! a call that abandons its session completes without waiting for it.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;
use std::time::Instant;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use lore_base::error::NotAuthenticated;
use lore_base::lore_spawn_net_nocontext;
use lore_base::lore_warn;
use parking_lot::Mutex;
use ring::rand::SecureRandom;
use ring::rand::SystemRandom;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_util::task::AbortOnDropHandle;

use super::device;
use super::discovery::DiscoveryDocument;
use super::token;
use super::token::Outcome;
use crate::error::ProtocolError;
use crate::types::AuthSession;
use crate::types::AuthSessionPoll;
use crate::types::Oidc;

pub const GRANT_TYPE: &str = "authorization_code";

/// Prefix of the session codes this grant hands out, so a poll can tell its sessions from
/// the device grant's.
const SESSION_PREFIX: &str = "authorization-code:";

/// How long the browser has to deliver the authorization response.
const SESSION_LIFETIME: Duration = Duration::from_secs(300);

/// Polls only look at memory until the response arrives, so they can be frequent.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Caps on the connections to the listener: anything else on the machine can connect to it.
/// Connections are answered concurrently, so an idle one holds up at most one slot for
/// [`REQUEST_TIMEOUT`], and no more than [`MAX_CONNECTIONS`] are open at once.
#[lore_macro::test_pub]
const MAX_REQUEST_BYTES: usize = 16 * 1024;
#[lore_macro::test_pub]
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
#[lore_macro::test_pub]
const MAX_CONNECTIONS: usize = 8;

/// The wait before accepting again after a failed accept, such as one out of file
/// descriptors, which fails again at once.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

const RECEIVED_PAGE: &str = "<!doctype html><title>Lore</title>\
    <p>Authorization received. Return to the terminal.</p>";
const FAILED_PAGE: &str = "<!doctype html><title>Lore</title>\
    <p>Login failed. Return to the terminal for details.</p>";

/// What the browser delivered to the listener (RFC 6749 §4.1.2).
#[derive(Debug)]
enum Response {
    Code(String),
    Refused {
        error: String,
        description: Option<String>,
    },
}

/// A session waiting for its authorization response. Dropping it stops the listener.
struct Session {
    verifier: String,
    redirect_uri: String,
    deadline: Instant,
    response: Arc<Mutex<Option<Response>>>,
    _listener: AbortOnDropHandle<()>,
}

static SESSIONS: LazyLock<Mutex<HashMap<String, Session>>> = LazyLock::new(Default::default);

/// Whether `session_code` names a session this grant opened.
pub fn is_session(session_code: &str) -> bool {
    session_code.starts_with(SESSION_PREFIX)
}

/// `bytes` random bytes, base64url without padding.
fn random_string(bytes: usize) -> Result<String, ProtocolError> {
    let mut buffer = vec![0u8; bytes];
    SystemRandom::new().fill(&mut buffer).map_err(|source| {
        ProtocolError::internal_with_context(source, "generating randomness for the login")
    })?;
    Ok(URL_SAFE_NO_PAD.encode(buffer))
}

/// The S256 code challenge for `verifier` (RFC 7636 §4.2).
#[lore_macro::test_pub]
fn code_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(ring::digest::digest(
        &ring::digest::SHA256,
        verifier.as_bytes(),
    ))
}

/// Binds the loopback listener and opens a session whose `login_url` is the authorization
/// request (RFC 6749 §4.1.1) the browser follows. The session has no user code. The
/// authorization endpoint is held to the rule discovery applies to the provider's other
/// endpoints, here rather than in discovery, so a provider whose endpoint breaks it keeps the
/// device grant.
pub fn authorize(oidc: &Oidc, document: &DiscoveryDocument) -> Result<AuthSession, ProtocolError> {
    let Some(endpoint) = document.authorization_endpoint.as_deref() else {
        return Err(ProtocolError::internal(format!(
            "OIDC issuer {} advertises no authorization endpoint",
            oidc.issuer
        )));
    };
    let allow_loopback_http = oidc
        .issuer
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http:"));
    let mut login_url = url::Url::parse(endpoint)
        .ok()
        .filter(|url| super::is_permitted_url(url, allow_loopback_http))
        .ok_or_else(|| {
            ProtocolError::internal(format!(
                "OIDC issuer {} advertises an authorization endpoint that is not https",
                oidc.issuer
            ))
        })?;

    // RFC 8252 §8.3: loopback only, on a port the system picks.
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.set_nonblocking(true).map(|()| listener))
        .map_err(|source| {
            ProtocolError::internal_with_context(source, "binding the login listener")
        })?;
    let port = listener
        .local_addr()
        .map_err(|source| {
            ProtocolError::internal_with_context(source, "reading the login listener's port")
        })?
        .port();
    // `localhost` rather than the IP literal: Entra ID matches a localhost redirect URI on any
    // port, and the browser reaches the IPv4 listener through the name.
    let redirect_uri = format!("http://localhost:{port}/");

    let verifier = random_string(32)?;
    let state: Arc<str> = random_string(16)?.into();
    login_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &oidc.client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", &device::scope(oidc))
        .append_pair("state", &state)
        .append_pair("code_challenge", &code_challenge(&verifier))
        .append_pair("code_challenge_method", "S256");

    let response: Arc<Mutex<Option<Response>>> = Arc::default();
    // The library's, outside the call's context: a session the login abandons, as when the
    // browser fails to open, keeps its listener until its lifetime passes, and the call must
    // not wait for it.
    let task = AbortOnDropHandle::new(lore_spawn_net_nocontext!(serve(
        listener,
        state,
        response.clone()
    )));
    let session_code = format!("{SESSION_PREFIX}{}", random_string(16)?);

    let mut sessions = SESSIONS.lock();
    let now = Instant::now();
    sessions.retain(|_, session| session.deadline > now);
    sessions.insert(
        session_code.clone(),
        Session {
            verifier,
            redirect_uri,
            deadline: now + SESSION_LIFETIME,
            response,
            _listener: task,
        },
    );
    drop(sessions);

    Ok(AuthSession {
        session_code,
        login_url: login_url.into(),
        user_code: String::new(),
        interval: POLL_INTERVAL,
        expires_in: SESSION_LIFETIME,
    })
}

/// Pending until the browser has delivered the response, then redeems the code at the token
/// endpoint (RFC 6749 §4.1.3) with the PKCE verifier. The session ends with this answer.
pub async fn poll(
    oidc: &Oidc,
    document: &DiscoveryDocument,
    session_code: &str,
) -> Result<AuthSessionPoll, ProtocolError> {
    let (response, verifier, redirect_uri) = {
        let mut sessions = SESSIONS.lock();
        let now = Instant::now();
        sessions.retain(|_, session| session.deadline > now);
        let Some(session) = sessions.get(session_code) else {
            return Err(ProtocolError::internal(
                "Login session expired before it was approved",
            ));
        };
        if session.response.lock().is_none() {
            return Ok(AuthSessionPoll::Pending);
        }
        let Some(session) = sessions.remove(session_code) else {
            return Err(ProtocolError::internal(
                "Login session expired before it was approved",
            ));
        };
        let Some(response) = session.response.lock().take() else {
            return Err(ProtocolError::internal(
                "Login session lost its authorization response",
            ));
        };
        (response, session.verifier, session.redirect_uri)
    };

    let code = match response {
        Response::Code(code) => code,
        Response::Refused { error, description } => {
            let refusal = token::ErrorResponse {
                error,
                error_description: description,
            };
            if refusal.error == "access_denied" {
                lore_warn!("OIDC authorization refused: {}", refusal.describe());
                return Err(NotAuthenticated.into());
            }
            return Err(ProtocolError::internal(format!(
                "OIDC authorization refused: {}",
                refusal.describe()
            )));
        }
    };

    let form = vec![
        ("grant_type", GRANT_TYPE.to_owned()),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
        ("client_id", oidc.client_id.clone()),
        // Not in RFC 6749 §4.1.3. Entra ID picks the resource of a v1 token from it, and other
        // providers ignore it.
        ("scope", device::scope(oidc)),
    ];
    match token::request("token request", &document.token_endpoint, form).await? {
        Outcome::Token(response) => Ok(AuthSessionPoll::Complete(token::authentication_token(
            response,
        )?)),
        Outcome::Refused(refusal) => Err(ProtocolError::internal(format!(
            "OIDC token endpoint refused the authorization code grant: {}",
            refusal.describe()
        ))),
    }
}

/// Answers connections, up to [`MAX_CONNECTIONS`] at once, until one delivers an authorization
/// response carrying `state`, or the session's lifetime ends. A response with another state is
/// refused and the wait goes on, so another local process can neither end the login with a
/// response of its own nor hold up the browser's with an idle connection.
async fn serve(
    listener: std::net::TcpListener,
    state: Arc<str>,
    response: Arc<Mutex<Option<Response>>>,
) {
    let listener = match tokio::net::TcpListener::from_std(listener) {
        Ok(listener) => listener,
        Err(error) => {
            lore_warn!("OIDC login listener could not start: {error}");
            return;
        }
    };
    let wait = async {
        let mut answers = FuturesUnordered::new();
        loop {
            tokio::select! {
                accepted = listener.accept(), if answers.len() < MAX_CONNECTIONS => {
                    match accepted {
                        Ok((stream, _)) => answers.push(answer_within(stream, state.clone())),
                        Err(error) => {
                            lore_warn!("OIDC login listener failed to accept: {error}");
                            tokio::time::sleep(ACCEPT_RETRY).await;
                        }
                    }
                }
                Some(answered) = answers.next(), if !answers.is_empty() => {
                    if let Some(delivered) = answered {
                        *response.lock() = Some(delivered);
                        return;
                    }
                }
            }
        }
    };
    let _ = tokio::time::timeout(SESSION_LIFETIME, wait).await;
}

/// [`answer`] within [`REQUEST_TIMEOUT`].
async fn answer_within(stream: TcpStream, state: Arc<str>) -> Option<Response> {
    tokio::time::timeout(REQUEST_TIMEOUT, answer(stream, &state))
        .await
        .ok()
        .flatten()
}

/// Reads one request and answers it. Returns the authorization response it carries, if it
/// carries one for `state`.
async fn answer(mut stream: TcpStream, state: &str) -> Option<Response> {
    let target = read_request_target(&mut stream).await;
    let delivered = target
        .as_deref()
        .and_then(|target| parse_callback(target, state));
    let (status, page) = match &delivered {
        Some(Response::Code(_)) => ("200 OK", RECEIVED_PAGE),
        Some(Response::Refused { .. }) => ("200 OK", FAILED_PAGE),
        None => ("400 Bad Request", FAILED_PAGE),
    };
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
    delivered
}

/// The request target of a `GET`, read up to the end of the headers, or `None` past
/// [`MAX_REQUEST_BYTES`].
async fn read_request_target(stream: &mut TcpStream) -> Option<String> {
    let mut request = Vec::new();
    let mut chunk = [0u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 || request.len() + read > MAX_REQUEST_BYTES {
            return None;
        }
        request.extend_from_slice(&chunk[..read]);
    }
    let line = request.split(|&byte| byte == b'\r').next()?;
    let mut parts = std::str::from_utf8(line).ok()?.split(' ');
    match (parts.next(), parts.next()) {
        (Some("GET"), Some(target)) => Some(target.to_owned()),
        _ => None,
    }
}

/// The authorization response in a request target for the redirect URI's path, `/`, when its
/// `state` matches.
fn parse_callback(target: &str, state: &str) -> Option<Response> {
    let url = url::Url::parse("http://localhost")
        .ok()?
        .join(target)
        .ok()?;
    if url.path() != "/" {
        return None;
    }
    let mut code = None;
    let mut error = None;
    let mut description = None;
    let mut received_state = None;
    for (name, value) in url.query_pairs() {
        match name.as_ref() {
            "code" => code = Some(value.into_owned()),
            "error" => error = Some(value.into_owned()),
            "error_description" => description = Some(value.into_owned()),
            "state" => received_state = Some(value.into_owned()),
            _ => {}
        }
    }
    if received_state.as_deref() != Some(state) {
        return None;
    }
    match (code, error) {
        (_, Some(error)) => Some(Response::Refused { error, description }),
        (Some(code), None) => Some(Response::Code(code)),
        (None, None) => None,
    }
}
