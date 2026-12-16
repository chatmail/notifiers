use anyhow::{bail, Error, Result};
use apns_h2::{
    CollapseId, DefaultNotificationBuilder, Error::ResponseError, ErrorReason, NotificationBuilder,
    NotificationOptions, Priority, PushType,
};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use chrono::{Local, TimeDelta};
use log::*;
use serde::Deserialize;
use std::str::FromStr;
use std::time::Instant;
use web_push_native::jwt_simple::prelude::ES256KeyPair;
use web_push_native::{p256, Auth, WebPushBuilder};

use crate::metrics::{FailureLabels, Metrics, NotificationProvider};
use crate::state::State;

pub async fn start(state: State, server: String, port: u16) -> Result<()> {
    let app = axum::Router::new()
        .route("/", get(|| async { "Hello, world!" }))
        .route("/register", post(register_device))
        .route("/notify", post(notify_device))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind((server, port)).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
struct DeviceQuery {
    token: String,
}

struct AppError(anyhow::Error);

impl<E> From<E> for AppError
where
    E: Into<anyhow::Error>,
{
    fn from(err: E) -> Self {
        Self(err.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Something went wrong: {}", self.0),
        )
            .into_response()
    }
}

fn strip_openpgp_prefix(token: &str) -> Option<&str> {
    if !token.starts_with("openpgp:") {
        return None;
    }
    token
        .rsplit_once(":")
        .map(|(_, openpgp_token)| openpgp_token)
}

/// Registers a device for heartbeat notifications.
async fn register_device(
    axum::extract::State(state): axum::extract::State<State>,
    body: String,
) -> Result<(), AppError> {
    let query: DeviceQuery = serde_json::from_str(&body)?;

    let mut device_token = query.token;
    if let Some(openpgp_device_token) = strip_openpgp_prefix(&device_token) {
        device_token = state.openpgp_decryptor().decrypt(openpgp_device_token)?;
    }

    info!("Registering device {:?}.", device_token);

    let schedule = state.schedule();
    schedule.insert_token_now(&device_token)?;

    // Flush database to ensure we don't lose this token in case of restart.
    schedule.flush().await?;

    state.metrics().heartbeat_registrations_total.inc();

    Ok(())
}

pub(crate) enum NotificationToken {
    /// Ubuntu touch app
    UBports(String),

    /// Web Push - for UnifiedPush
    WebPush {
        /// Push endpoint to send to
        endpoint: String,
        /// UA Public key in the uncompressed form, URL-safe Base64 encoded without padding
        ua_public_key: String,
        /// Authentication secret from the UA, URL-safe Base64 encoded without padding
        ua_auth: String,
    },

    /// Android App.
    Fcm {
        /// Package name such as `chat.delta`.
        package_name: String,

        /// Token.
        token: String,
    },

    /// APNS sandbox token.
    ApnsSandbox(String),

    /// APNS production token.
    ApnsProduction(String),
}

impl FromStr for NotificationToken {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        if let Some(s) = s.strip_prefix("fcm-") {
            if let Some((package_name, token)) = s.split_once(':') {
                Ok(Self::Fcm {
                    package_name: package_name.to_string(),
                    token: token.to_string(),
                })
            } else {
                bail!("Invalid FCM token");
            }
        } else if let Some(s) = s.strip_prefix("ubports-") {
            Ok(Self::UBports(s.to_string()))
        } else if let Some(s) = s.strip_prefix("webpush:") {
            let mut iter = s.splitn(3, '|');
            if let (Some(endpoint), Some(ua_public_key), Some(ua_auth)) = (
                iter.next().map(|x| x.to_string()),
                iter.next().map(|x| x.to_string()),
                iter.next().map(|x| x.to_string()),
            ) {
                Ok(Self::WebPush {
                    endpoint,
                    ua_public_key,
                    ua_auth,
                })
            } else {
                bail!("Invalid web push token");
            }
        } else if let Some(token) = s.strip_prefix("sandbox:") {
            Ok(Self::ApnsSandbox(token.to_string()))
        } else {
            Ok(Self::ApnsProduction(s.to_string()))
        }
    }
}

/// Notify Web Push endpoint
///
/// chatmail/relays can handle only 2 status code for the moment: 200 and 410
///
/// If the server returns an error that indicates a temporary outage, we return
/// 200. The user will miss the notification because we won't retry for that notif.
///
/// If any other error occurs, we return 410 to avoid zombies subscriptions.
///
/// Defined by 3 RFC:
/// - Server to Server API in [RFC8030](https://www.rfc-editor.org/rfc/rfc8030)
/// - Encryption in [RFC8291](https://www.rfc-editor.org/rfc/rfc8291)
/// - Authorization in [RFC8292](https://www.rfc-editor.org/rfc/rfc8292) (VAPID)
async fn notify_webpush(
    client: &reqwest::Client,
    vapid_key: &Option<ES256KeyPair>,
    endpoint: &str,
    ua_public: &str,
    ua_auth: &str,
    metrics: &Metrics,
) -> Result<StatusCode> {
    let Some(vapid_key) = vapid_key else {
        warn!("Cannot notify Web Push because VAPID key is not set");
        metrics
            .failures_total
            .get_or_create(&FailureLabels {
                provider: NotificationProvider::WebPush,
                reason: "no_vapid_key".to_string(),
                details: String::new(),
            })
            .inc();
        // Return OK status so notification is not queued.
        return Ok(StatusCode::OK);
    };

    let request = WebPushBuilder::new(
        endpoint.parse()?,
        p256::PublicKey::from_sec1_bytes(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(ua_public)?,
        )?,
        Auth::clone_from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(ua_auth)?),
    )
    .with_vapid(vapid_key, "https://github.com/chatmail/notifiers/issues")
    .build("ping")?;

    let res = client
        .post(endpoint)
        .headers(request.headers().clone())
        .body(request.into_body())
        .send()
        .await
        .map_err(|e| {
            warn!("Failed to send web push notification to {endpoint}: {e}");
            metrics
                .failures_total
                .get_or_create(&FailureLabels {
                    provider: NotificationProvider::WebPush,
                    reason: "send".to_string(),
                    details: String::new(),
                })
                .inc();
            e
        });

    if let Err(e) = res {
        if e.is_connect() || e.is_timeout() {
            return Ok(StatusCode::OK);
        } else {
            return Ok(StatusCode::GONE);
        }
    }

    let status = res?.status();
    // Map web push responses to chatmail/relay notifier values

    // For the moment, we always return 410 if we don't receive 200
    // until chatmail/relay can handle other status codes
    match status.as_u16() {
        200 | 201 => {
            metrics.webpush_notifications_total.inc();
            Ok(StatusCode::OK)
        }
        429 => {
            // the relay won't retry to send the notif, but at least keep the token
            Ok(StatusCode::OK)
        }
        _ if status.is_client_error() => {
            metrics
                .failures_total
                .get_or_create(&FailureLabels {
                    provider: NotificationProvider::WebPush,
                    reason: status.as_u16().to_string(),
                    details: String::new(),
                })
                .inc();
            Ok(StatusCode::GONE)
        }
        _ if status.is_server_error() => {
            metrics
                .failures_total
                .get_or_create(&FailureLabels {
                    provider: NotificationProvider::WebPush,
                    reason: status.as_u16().to_string(),
                    details: String::new(),
                })
                .inc();
            // The server is likely in a temporary outage
            Ok(StatusCode::OK)
        }
        // When chatmail/relay can handle more status codes: return the upstream status
        _ => Ok(StatusCode::GONE),
    }
}

/// Notify the UBports push server
///
/// API documentation is available at
/// <https://docs.ubports.com/en/latest/appdev/guides/pushnotifications.html>
async fn notify_ubports(
    client: &reqwest::Client,
    token: &str,
    metrics: &Metrics,
) -> Result<StatusCode> {
    if !token
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':' || c == '-')
    {
        return Ok(StatusCode::GONE);
    }

    let url = "https://push.ubports.com/notify";
    let expire_on = (Local::now() + TimeDelta::weeks(1)).to_rfc3339();
    let body = format!(
        r#"{{"expire_on":"{expire_on}","appid":"deltatouch.lotharketterer_deltatouch","token":"{token}","data":{{"notification":{{"tag":"sent_by_chatmail_server","card":{{"popup":true,"persist":true,"summary":"New message","body":"You have a new message"}},"sound":true,"vibrate":{{"pattern":[200],"duration":200,"repeat":1}} }},"sent-by":"Chatmail Server"}} }}"#
    );
    let res = client
        .post(url)
        .body(body.clone())
        .header("Content-Type", "application/json")
        .send()
        .await
        .map_err(|e| {
            warn!("Failed to send UBports notification to {token}: {e}");
            metrics
                .failures_total
                .get_or_create(&FailureLabels {
                    provider: NotificationProvider::UBports,
                    reason: "send".to_string(),
                    details: String::new(),
                })
                .inc();
            e
        })?;
    let status = res.status();
    if status.is_client_error() {
        warn!("Failed to deliver UBports notification to {token}");
        warn!("BODY: {body:?}");
        warn!("RES: {res:?}");
        metrics
            .failures_total
            .get_or_create(&FailureLabels {
                provider: NotificationProvider::UBports,
                reason: status.as_u16().to_string(),
                details: String::new(),
            })
            .inc();
        return Ok(StatusCode::GONE);
    }
    if status.is_server_error() {
        warn!("Internal server error while attempting to deliver UBports notification to {token}");
        metrics
            .failures_total
            .get_or_create(&FailureLabels {
                provider: NotificationProvider::UBports,
                reason: status.as_u16().to_string(),
                details: String::new(),
            })
            .inc();
        return Ok(StatusCode::INTERNAL_SERVER_ERROR);
    }
    debug!("Delivered notification to UBports token {token}");
    metrics.ubports_notifications_total.inc();
    Ok(StatusCode::OK)
}

/// Notifies a single FCM token.
///
/// API documentation is available at
/// <https://firebase.google.com/docs/cloud-messaging/send-message#rest>
async fn notify_fcm(
    client: &reqwest::Client,
    fcm_api_key: Option<&str>,
    _package_name: &str,
    token: &str,
    metrics: &Metrics,
) -> Result<StatusCode> {
    let Some(fcm_api_key) = fcm_api_key else {
        warn!("Cannot notify FCM because key is not set");
        metrics
            .failures_total
            .get_or_create(&FailureLabels {
                provider: NotificationProvider::FCM,
                reason: "no_api_key".to_string(),
                details: String::new(),
            })
            .inc();
        return Ok(StatusCode::INTERNAL_SERVER_ERROR);
    };

    if !token
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':' || c == '-')
    {
        return Ok(StatusCode::GONE);
    }

    let url = "https://fcm.googleapis.com/v1/projects/delta-chat-fcm/messages:send";
    let body =
        format!("{{\"message\":{{\"token\":\"{token}\",\"data\":{{\"level\":\"awesome\"}},\"android\":{{\"priority\":\"high\"}} }} }}");
    let res = client
        .post(url)
        .body(body.clone())
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {fcm_api_key}"))
        .send()
        .await
        .map_err(|e| {
            warn!("Failed to send FCM notification to {token}: {e}");
            metrics
                .failures_total
                .get_or_create(&FailureLabels {
                    provider: NotificationProvider::FCM,
                    reason: "send".to_string(),
                    details: String::new(),
                })
                .inc();
            e
        })?;
    let status = res.status();
    if status.is_client_error() {
        warn!("Failed to deliver FCM notification to {token}");
        warn!("BODY: {body:?}");
        warn!("RES: {res:?}");
        metrics
            .failures_total
            .get_or_create(&FailureLabels {
                provider: NotificationProvider::FCM,
                reason: status.as_u16().to_string(),
                details: String::new(),
            })
            .inc();
        return Ok(StatusCode::GONE);
    }
    if status.is_server_error() {
        warn!("Internal server error while attempting to deliver FCM notification to {token}");
        metrics
            .failures_total
            .get_or_create(&FailureLabels {
                provider: NotificationProvider::FCM,
                reason: status.as_u16().to_string(),
                details: String::new(),
            })
            .inc();
        return Ok(StatusCode::INTERNAL_SERVER_ERROR);
    }
    debug!("Delivered notification to FCM token {token}");
    metrics.fcm_notifications_total.inc();
    Ok(StatusCode::OK)
}

async fn notify_apns(
    state: State,
    client: Option<apns_h2::Client>,
    device_token: String,
) -> Result<StatusCode> {
    let Some(client) = client else {
        warn!(
            "Cannot notify APNS because client is not configured (missing or invalid certificate)"
        );
        state
            .metrics()
            .failures_total
            .get_or_create(&FailureLabels {
                provider: NotificationProvider::APNS,
                reason: "no_certificate".to_string(),
                details: String::new(),
            })
            .inc();
        return Ok(StatusCode::INTERNAL_SERVER_ERROR);
    };

    let schedule = state.schedule();
    let payload = DefaultNotificationBuilder::new()
        .title("New messages")
        .title_loc_key("new_messages") // Localization key for the title.
        .body("You have new messages")
        .loc_key("new_messages_body") // Localization key for the body.
        .sound("default")
        .mutable_content()
        .build(
            &device_token,
            NotificationOptions {
                // High priority (10).
                // <https://developer.apple.com/documentation/usernotifications/sending-notification-requests-to-apns>
                apns_priority: Some(Priority::High),
                apns_topic: state.topic(),
                apns_push_type: Some(PushType::Alert),
                apns_collapse_id: CollapseId::new("new_messages").ok(),
                ..Default::default()
            },
        );

    match client.send(payload).await {
        Ok(_) => {
            debug!("delivered notification for {}", device_token);
            state.metrics().direct_notifications_total.inc();
            Ok(StatusCode::OK)
        }
        Err(ResponseError(res)) => {
            info!("Removing token {} due to error {:?}.", device_token, res);

            state
                .metrics()
                .failures_total
                .get_or_create(&FailureLabels {
                    provider: NotificationProvider::APNS,
                    reason: res.code.to_string(),
                    details: res
                        .error
                        .as_ref()
                        .map(|e| e.reason.to_string())
                        .unwrap_or_default(),
                })
                .inc();

            let bad_token = if let Some(err) = res.error {
                err.reason == ErrorReason::BadDeviceToken
            } else {
                false
            };

            if res.code == 410 || bad_token {
                // 410 means that "The device token is no longer active for the topic."
                // <https://developer.apple.com/documentation/usernotifications/handling-notification-responses-from-apns>
                //
                // Unsubscribe invalid token from heartbeat notification if it is subscribed.
                if let Err(err) = schedule.remove_token(&device_token) {
                    error!("failed to remove {}: {:?}", device_token, err);
                }
                // Return 410 Gone response so email server can remove the token.
                Ok(StatusCode::GONE)
            } else {
                Ok(StatusCode::INTERNAL_SERVER_ERROR)
            }
        }
        Err(err) => {
            error!("failed to send notification: {}, {:?}", device_token, err);
            state
                .metrics()
                .failures_total
                .get_or_create(&FailureLabels {
                    provider: NotificationProvider::APNS,
                    reason: "send".to_string(),
                    details: String::new(),
                })
                .inc();
            Ok(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Notifies a single device with a visible notification.
async fn notify_device(
    axum::extract::State(state): axum::extract::State<State>,
    mut device_token: String,
) -> Result<StatusCode, AppError> {
    // Decrypt the token if it is OpenPGP-encrypted.
    if let Some(openpgp_device_token) = strip_openpgp_prefix(&device_token) {
        match state.openpgp_decryptor().decrypt(openpgp_device_token) {
            Ok(decrypted_device_token) => {
                device_token = decrypted_device_token;
            }
            Err(err) => {
                error!("Failed to decrypt device token: {:#}.", err);

                let metrics = state.metrics();
                metrics.openpgp_decryption_failures_total.inc();

                // Return 410 Gone response so email server can remove the token.
                return Ok(StatusCode::GONE);
            }
        }
    }

    debug!("Got direct notification for {device_token}.");
    let now = Instant::now();
    if !state.debouncer().notify(now, device_token.clone()) {
        // Token is debounced.
        let metrics = state.metrics();
        metrics.debounced_notifications_total.inc();
        metrics
            .debounced_set_size
            .set(state.debouncer().count() as i64);
        return Ok(StatusCode::OK);
    }
    state
        .metrics()
        .debounced_set_size
        .set(state.debouncer().count() as i64);
    let device_token: NotificationToken = device_token.as_str().parse()?;

    let status_code = match device_token {
        NotificationToken::WebPush {
            endpoint,
            ua_public_key,
            ua_auth,
        } => {
            let client = state.http_client().clone();
            let metrics = state.metrics();
            notify_webpush(
                &client,
                state.vapid_key(),
                &endpoint,
                &ua_public_key,
                &ua_auth,
                metrics,
            )
            .await
            .unwrap_or(StatusCode::GONE)
        }
        NotificationToken::UBports(token) => {
            let client = state.http_client().clone();
            let metrics = state.metrics();
            notify_ubports(&client, &token, metrics).await?
        }
        NotificationToken::Fcm {
            package_name,
            token,
        } => {
            let client = state.http_client().clone();
            let metrics = state.metrics();
            let Ok(fcm_token) = state.fcm_token().await else {
                metrics
                    .failures_total
                    .get_or_create(&FailureLabels {
                        provider: NotificationProvider::FCM,
                        reason: "api_key_fetch".to_string(),
                        details: String::new(),
                    })
                    .inc();
                return Ok(StatusCode::INTERNAL_SERVER_ERROR);
            };
            notify_fcm(
                &client,
                fcm_token.as_deref(),
                &package_name,
                &token,
                metrics,
            )
            .await?
        }
        NotificationToken::ApnsSandbox(token) => {
            let client = state.sandbox_client().clone();
            notify_apns(state, client, token).await?
        }
        NotificationToken::ApnsProduction(token) => {
            let client = state.production_client().clone();
            notify_apns(state, client, token).await?
        }
    };
    Ok(status_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_openpgp_v1() -> Result<()> {
        let token = "openpgp:azAZ+/09";
        let openpgp_token = strip_openpgp_prefix(token);
        assert_eq!(Some("azAZ+/09"), openpgp_token);
        Ok(())
    }

    #[test]
    fn test_strip_openpgp_v2() -> Result<()> {
        let token = "openpgp:v2:daff8702-116d-4cdb-9d57-a94e8ef8ddc4:azAZ+/09";
        let openpgp_token = strip_openpgp_prefix(token);
        assert_eq!(Some("azAZ+/09"), openpgp_token);
        Ok(())
    }
}
