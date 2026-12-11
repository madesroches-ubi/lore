// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The authorization code grant with PKCE against a stub provider. The test plays the
//! browser: it delivers the authorization response to the client's loopback listener.
use std::collections::HashMap;
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use lore_transport::Authentication;
use lore_transport::auth::oidc;
use lore_transport::auth::oidc::OidcAuthentication;
use lore_transport::auth::oidc::authorization_code;
use lore_transport::types::AuthSession;
use lore_transport::types::AuthSessionPoll;
use lore_transport::types::Oidc;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use super::provider::*;

const CLIENT_ID: &str = "lore-cli";
const CODE: &str = "authorization-code-1";
const DEVICE_CODE: &str = "device-code-1";

fn authentication(issuer: &str) -> (OidcAuthentication, String) {
    let oidc = Oidc {
        issuer: issuer.to_owned(),
        client_id: CLIENT_ID.to_owned(),
        scopes: vec!["openid".to_owned()],
        ..Default::default()
    };
    (OidcAuthentication::new(oidc), oidc::endpoint(issuer))
}

fn refusal(error: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        serde_json::json!({"error": error, "error_description": "as scripted"}).to_string(),
    )
        .into_response()
}

fn token(issuer: &str) -> Response {
    json(&serde_json::json!({
        "access_token": access_token(issuer, "user-1", "Ada"),
        "token_type": "Bearer",
        "expires_in": 3600,
        "refresh_token": "refresh-1",
    }))
}

fn device_authorization(issuer: &str) -> Response {
    json(&serde_json::json!({
        "device_code": DEVICE_CODE,
        "user_code": "WDJB-MJHT",
        "verification_uri": format!("{issuer}/activate"),
        "expires_in": 600,
    }))
}

/// A provider answering discovery with `document`, the device authorization request, and the
/// token request with `respond`.
async fn provider_with(
    document: impl Fn(&str) -> serde_json::Value + Clone + Send + Sync + 'static,
    respond: impl Fn(&str) -> Response + Clone + Send + Sync + 'static,
) -> RecordingProvider {
    spawn_recording_provider(move |issuer, request, _| match request.path.as_str() {
        "/token" => respond(issuer),
        "/device" => device_authorization(issuer),
        _ => json(&document(issuer)),
    })
    .await
}

async fn provider(
    respond: impl Fn(&str) -> Response + Clone + Send + Sync + 'static,
) -> RecordingProvider {
    provider_with(|issuer| document(issuer, issuer), respond).await
}

async fn start(provider: &RecordingProvider) -> AuthSession {
    let (auth, endpoint) = authentication(&provider.issuer);
    auth.start_browser_auth_session(&endpoint, "client-state", "corr")
        .await
        .expect("the session opens")
}

async fn poll(
    provider: &RecordingProvider,
    session: &AuthSession,
) -> Result<AuthSessionPoll, lore_transport::ProtocolError> {
    let (auth, endpoint) = authentication(&provider.issuer);
    auth.poll_auth_session(&endpoint, "client-state", &session.session_code, "corr")
        .await
}

fn query(url: &str) -> HashMap<String, String> {
    url::Url::parse(url)
        .expect("a valid URL")
        .query_pairs()
        .into_owned()
        .collect()
}

/// The redirect URI of `session`, on the IPv4 loopback the listener binds, so the test does not
/// depend on how `localhost` resolves here.
fn callback(session: &AuthSession) -> url::Url {
    let login = query(&session.login_url);
    let mut callback = url::Url::parse(&login["redirect_uri"]).expect("a redirect URI");
    callback.set_host(Some("127.0.0.1")).expect("a host");
    callback
}

/// Plays the browser: sends the authorization response to the session's redirect URI, with
/// `params` beside the session's own `state` unless `params` names one. Answers the status.
async fn deliver(session: &AuthSession, params: &[(&str, &str)]) -> StatusCode {
    let mut callback = callback(session);
    {
        let state = query(&session.login_url)["state"].clone();
        let mut pairs = callback.query_pairs_mut();
        if !params.iter().any(|(name, _)| *name == "state") {
            pairs.append_pair("state", &state);
        }
        for (name, value) in params {
            pairs.append_pair(name, value);
        }
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("a client");
    let status = client
        .get(callback)
        .send()
        .await
        .expect("the listener answers")
        .status();
    StatusCode::from_u16(status.as_u16()).expect("a status")
}

/// Sends `request` as raw bytes to the session's listener and reads the answer's status line.
async fn raw(session: &AuthSession, request: &[u8]) -> String {
    let address = callback(session).socket_addrs(|| None).expect("an address")[0];
    let mut stream = TcpStream::connect(address).await.expect("connects");
    // A request over the cap is refused before it is read whole, so the write may fail.
    let _ = stream.write_all(request).await;
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer).await;
    String::from_utf8_lossy(&answer)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// RFC 6749 §4.1.1 with RFC 7636 §4.3: the session's URL is the authorization request, for a
/// loopback redirect URI, with an S256 challenge; the session has no code to show.
#[tokio::test]
async fn a_browser_login_opens_a_session_at_the_authorization_endpoint() {
    let provider = provider(token).await;

    let session = start(&provider).await;

    assert!(
        session
            .login_url
            .starts_with(&format!("{}/authorize?", provider.issuer)),
        "{}",
        session.login_url
    );
    let login = query(&session.login_url);
    assert_eq!(login["response_type"], "code");
    assert_eq!(login["client_id"], CLIENT_ID);
    assert_eq!(login["scope"], "openid offline_access");
    assert_eq!(login["code_challenge_method"], "S256");
    assert_eq!(login["code_challenge"].len(), 43, "{login:?}");
    assert!(login["state"].len() >= 16, "{login:?}");
    let redirect = url::Url::parse(&login["redirect_uri"]).expect("a redirect URI");
    assert_eq!(redirect.scheme(), "http");
    assert_eq!(redirect.host_str(), Some("localhost"));
    assert_eq!(redirect.path(), "/");
    assert!(redirect.port().is_some());

    assert!(authorization_code::is_session(&session.session_code));
    assert!(session.user_code.is_empty());
    assert!(provider.requests_to("/device").is_empty());
}

/// RFC 6749 §4.1.3 with RFC 7636 §4.5: once the browser delivers the code, the poll redeems
/// it with the verifier of the challenge, and the session ends with the token. The redemption
/// names the login's scope, which Entra ID reads to pick the token's resource.
#[tokio::test]
async fn a_delivered_code_is_redeemed_with_the_verifier() {
    let provider = provider(token).await;
    let session = start(&provider).await;

    assert!(matches!(
        poll(&provider, &session).await,
        Ok(AuthSessionPoll::Pending)
    ));
    assert!(provider.requests_to("/token").is_empty());

    assert_eq!(deliver(&session, &[("code", CODE)]).await, StatusCode::OK);
    let Ok(AuthSessionPoll::Complete(authn)) = poll(&provider, &session).await else {
        panic!("the code is redeemed");
    };
    assert_eq!(authn.user_id, "user-1");
    assert_eq!(authn.refresh_token.as_deref(), Some("refresh-1"));

    let requests = provider.requests_to("/token");
    assert_eq!(requests.len(), 1);
    let form = requests[0].form();
    let login = query(&session.login_url);
    assert_eq!(form["grant_type"], "authorization_code");
    assert_eq!(form["code"], CODE);
    assert_eq!(form["redirect_uri"], login["redirect_uri"]);
    assert_eq!(form["client_id"], CLIENT_ID);
    assert_eq!(form["scope"], "openid offline_access");
    assert_eq!(
        authorization_code::code_challenge(&form["code_verifier"]),
        login["code_challenge"]
    );
    assert_eq!(form.len(), 6, "{form:?}");
    assert_eq!(requests[0].header("authorization"), None);

    let ended = poll(&provider, &session)
        .await
        .expect_err("the session ended with the token");
    assert!(ended.is_internal(), "{ended}");
}

/// RFC 6749 §10.12: a response carrying another state is refused, and the login still waits
/// for the browser's.
#[tokio::test]
async fn a_response_with_another_state_is_ignored() {
    let provider = provider(token).await;
    let session = start(&provider).await;

    let forged = deliver(&session, &[("code", "forged"), ("state", "not-the-state")]).await;
    assert_eq!(forged, StatusCode::BAD_REQUEST);
    assert!(matches!(
        poll(&provider, &session).await,
        Ok(AuthSessionPoll::Pending)
    ));

    assert_eq!(deliver(&session, &[("code", CODE)]).await, StatusCode::OK);
    assert!(matches!(
        poll(&provider, &session).await,
        Ok(AuthSessionPoll::Complete(_))
    ));
    assert_eq!(provider.requests_to("/token")[0].form()["code"], CODE);
}

/// The listener answers only a `GET` of the redirect URI's path, within its size cap, and
/// refuses anything else without ending the login.
#[tokio::test]
async fn requests_other_than_the_redirect_are_refused() {
    let provider = provider(token).await;
    let session = start(&provider).await;
    let state = query(&session.login_url)["state"].clone();

    let post = format!("POST /?code={CODE}&state={state} HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(raw(&session, post.as_bytes()).await.contains("400"));
    let other_path =
        format!("GET /other?code={CODE}&state={state} HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(raw(&session, other_path.as_bytes()).await.contains("400"));
    let mut oversized = b"GET /?padding=".to_vec();
    oversized.resize(authorization_code::MAX_REQUEST_BYTES + 1, b'x');
    assert!(!raw(&session, &oversized).await.contains("200"));

    assert!(matches!(
        poll(&provider, &session).await,
        Ok(AuthSessionPoll::Pending)
    ));
    assert_eq!(deliver(&session, &[("code", CODE)]).await, StatusCode::OK);
    assert!(matches!(
        poll(&provider, &session).await,
        Ok(AuthSessionPoll::Complete(_))
    ));
}

/// A connection that sends nothing does not hold up the browser's: connections are answered
/// concurrently, so the response arrives well before the idle one times out.
#[tokio::test]
async fn an_idle_connection_does_not_hold_up_the_response() {
    let provider = provider(token).await;
    let session = start(&provider).await;
    let address = callback(&session)
        .socket_addrs(|| None)
        .expect("an address")[0];
    let _idle = TcpStream::connect(address).await.expect("connects");

    let delivered = tokio::time::timeout(
        authorization_code::REQUEST_TIMEOUT / 2,
        deliver(&session, &[("code", CODE)]),
    )
    .await
    .expect("answered while the idle connection is open");
    assert_eq!(delivered, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(matches!(
        poll(&provider, &session).await,
        Ok(AuthSessionPoll::Complete(_))
    ));
}

/// RFC 6749 §4.1.2.1: `access_denied` is a declined login, any other error a failed one, and
/// neither reaches the token endpoint.
#[tokio::test]
async fn an_error_response_ends_the_login() {
    let provider = provider(token).await;

    let declined = start(&provider).await;
    deliver(&declined, &[("error", "access_denied")]).await;
    let denied = poll(&provider, &declined)
        .await
        .expect_err("the user declined");
    assert!(denied.is_not_authenticated(), "{denied}");

    let failed = start(&provider).await;
    deliver(&failed, &[("error", "invalid_scope")]).await;
    let refused = poll(&provider, &failed)
        .await
        .expect_err("the provider refused");
    assert!(refused.is_internal(), "{refused}");
    assert!(!refused.is_not_authenticated(), "{refused}");

    assert!(provider.requests_to("/token").is_empty());
}

/// A code the token endpoint refuses fails the login.
#[tokio::test]
async fn a_refused_code_fails_the_login() {
    let provider = provider(|_| refusal("invalid_grant")).await;
    let session = start(&provider).await;

    deliver(&session, &[("code", CODE)]).await;
    let refused = poll(&provider, &session)
        .await
        .expect_err("the code was refused");
    assert!(refused.is_internal(), "{refused}");
}

/// A provider without an authorization endpoint gets the device grant from a browser login, and
/// the usual session stays the device grant whatever the provider advertises.
#[tokio::test]
async fn the_device_grant_remains_without_an_authorization_endpoint() {
    let without = provider_with(
        |issuer| {
            let mut document = document(issuer, issuer);
            document
                .as_object_mut()
                .expect("an object")
                .remove("authorization_endpoint");
            document
        },
        token,
    )
    .await;
    assert_eq!(start(&without).await.session_code, DEVICE_CODE);

    let with = provider(token).await;
    let (auth, endpoint) = authentication(&with.issuer);
    let session = auth
        .start_auth_session(&endpoint, "client-state", "corr")
        .await
        .expect("the device session opens");
    assert_eq!(session.session_code, DEVICE_CODE);
}

/// An authorization endpoint that breaks the rule of the other endpoints leaves the browser
/// login out, and the provider's other grants work: discovery still accepts the document.
#[tokio::test]
async fn an_insecure_authorization_endpoint_falls_back_to_the_device_grant() {
    let provider = provider_with(
        |issuer| {
            let mut document = document(issuer, issuer);
            document["authorization_endpoint"] = "http://idp.example/authorize".into();
            document
        },
        token,
    )
    .await;

    assert_eq!(start(&provider).await.session_code, DEVICE_CODE);
}
