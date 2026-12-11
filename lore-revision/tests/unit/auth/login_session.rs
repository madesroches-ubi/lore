// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Which session the interactive login opens, and what a browser that fails to open does to
//! it.
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::RepositoryId;
use lore_revision::auth::login::open_session;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::relay::EventDispatcher;
use lore_transport::AuthSession;
use lore_transport::AuthSessionPoll;
use lore_transport::Authentication;
use lore_transport::AuthenticationToken;
use lore_transport::AuthorizationToken;
use lore_transport::ProtocolError;

const UNUSED: &str = "the stub only opens sessions";

/// Opens a device session from `start_auth_session` and the session `browser` names from
/// `start_browser_auth_session`, recording which was asked for.
struct Sessions {
    browser: AuthSession,
    started: Mutex<Vec<&'static str>>,
}

fn device_session() -> AuthSession {
    AuthSession {
        session_code: "device-code".into(),
        login_url: "https://idp.test.invalid/device".into(),
        user_code: "ABCD-EFGH".into(),
        interval: Duration::from_secs(5),
        expires_in: Duration::from_secs(600),
    }
}

fn browser_session() -> AuthSession {
    AuthSession {
        session_code: "authorization-code:1".into(),
        login_url: "https://idp.test.invalid/authorize?state=s".into(),
        user_code: String::new(),
        interval: Duration::from_secs(1),
        expires_in: Duration::from_secs(300),
    }
}

impl Sessions {
    fn new(browser: AuthSession) -> Self {
        Sessions {
            browser,
            started: Mutex::new(Vec::new()),
        }
    }

    fn started(&self) -> Vec<&'static str> {
        self.started.lock().unwrap().clone()
    }
}

#[async_trait]
impl Authentication for Sessions {
    async fn start_auth_session(
        &self,
        _auth_url: &str,
        _client_state: &str,
        _correlation_id: &str,
    ) -> Result<AuthSession, ProtocolError> {
        self.started.lock().unwrap().push("device");
        Ok(device_session())
    }

    async fn start_browser_auth_session(
        &self,
        _auth_url: &str,
        _client_state: &str,
        _correlation_id: &str,
    ) -> Result<AuthSession, ProtocolError> {
        self.started.lock().unwrap().push("browser");
        Ok(self.browser.clone())
    }

    async fn poll_auth_session(
        &self,
        _auth_url: &str,
        _client_state: &str,
        _session_code: &str,
        _correlation_id: &str,
    ) -> Result<AuthSessionPoll, ProtocolError> {
        Err(ProtocolError::internal(UNUSED))
    }

    async fn exchange_external_token(
        &self,
        _auth_url: &str,
        _token: &str,
        _token_type: &str,
        _correlation_id: &str,
    ) -> Result<AuthenticationToken, ProtocolError> {
        Err(ProtocolError::internal(UNUSED))
    }

    async fn authenticate_client(
        &self,
        _auth_url: &str,
        _client_id: &str,
        _client_secret: &str,
        _correlation_id: &str,
    ) -> Result<AuthenticationToken, ProtocolError> {
        Err(ProtocolError::internal(UNUSED))
    }

    async fn refresh_authentication(
        &self,
        _auth_url: &str,
        _refresh_token: &str,
        _correlation_id: &str,
    ) -> Result<AuthenticationToken, ProtocolError> {
        Err(ProtocolError::internal(UNUSED))
    }

    async fn revoke_refresh_token(
        &self,
        _auth_url: &str,
        _refresh_token: &str,
        _correlation_id: &str,
    ) -> Result<(), ProtocolError> {
        Err(ProtocolError::internal(UNUSED))
    }

    async fn exchange_for_repository(
        &self,
        _auth_url: &str,
        _authn_token: &str,
        _repository: RepositoryId,
        _correlation_id: &str,
    ) -> Result<AuthorizationToken, ProtocolError> {
        Err(ProtocolError::internal(UNUSED))
    }

    async fn exchange_for_custom_resources(
        &self,
        _auth_url: &str,
        _authn_token: &str,
        _resource_ids: &[&str],
        _correlation_id: &str,
    ) -> Result<AuthorizationToken, ProtocolError> {
        Err(ProtocolError::internal(UNUSED))
    }
}

/// Opens the session with a browser that `opens` or fails, and answers the session's code
/// with the URLs handed to the browser.
async fn open(auth: &Sessions, no_browser: bool, opens: bool) -> (String, Vec<String>) {
    let execution = Arc::new(ExecutionContext::new_client(
        LoreGlobalArgs::default(),
        EventDispatcher::new(None),
    ));
    let opened: Arc<Mutex<Vec<String>>> = Arc::default();
    let record = opened.clone();
    let session = LORE_CONTEXT
        .scope(execution, async {
            open_session(
                auth,
                "https://idp.test.invalid",
                "state",
                "corr",
                no_browser,
                |url| {
                    record.lock().unwrap().push(url.to_owned());
                    if opens {
                        Ok(())
                    } else {
                        Err(std::io::Error::other("no browser"))
                    }
                },
            )
            .await
        })
        .await
        .expect("a session opens");
    let opened = opened.lock().unwrap().clone();
    (session.session_code, opened)
}

#[tokio::test]
async fn no_browser_opens_the_usual_session_and_nothing_else() {
    let auth = Sessions::new(browser_session());

    let (session, opened) = open(&auth, true, true).await;

    assert_eq!(session, "device-code");
    assert_eq!(auth.started(), ["device"]);
    assert!(opened.is_empty(), "{opened:?}");
}

#[tokio::test]
async fn a_login_opens_the_browser_session_in_the_browser() {
    let auth = Sessions::new(browser_session());

    let (session, opened) = open(&auth, false, true).await;

    assert_eq!(session, "authorization-code:1");
    assert_eq!(auth.started(), ["browser"]);
    assert_eq!(opened, [browser_session().login_url]);
}

/// A session only a browser here completes is useless once the browser fails to open, so the
/// usual session, whose code works from another machine, replaces it.
#[tokio::test]
async fn a_browser_that_fails_to_open_falls_back_to_the_usual_session() {
    let auth = Sessions::new(browser_session());

    let (session, _) = open(&auth, false, false).await;

    assert_eq!(session, "device-code");
    assert_eq!(auth.started(), ["browser", "device"]);
}

/// A session with a code to show is kept when the browser fails to open: the user enters the
/// code from another machine.
#[tokio::test]
async fn a_session_with_a_code_is_kept_when_the_browser_fails_to_open() {
    let auth = Sessions::new(device_session());

    let (session, _) = open(&auth, false, false).await;

    assert_eq!(session, "device-code");
    assert_eq!(auth.started(), ["browser"]);
}
