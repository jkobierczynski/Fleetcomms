//! Live updates from the org server (`GET /events`): moves, kicks and mutes
//! arrive within a second instead of on the next refresh.
//!
//! The events task also keeps end-to-end encryption going: it syncs the
//! encryption groups of every chat room when the socket opens and whenever
//! the server says a room's group changed, and it opens sealed chat messages
//! before passing them on.

use crate::api::Api;
use crate::e2ee::UNREADABLE;
use anyhow::Result;
use fleetcomms_proto::ServerEvent;
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// What the events task reports.
#[derive(Debug)]
pub enum Update {
    Event(ServerEvent),
    /// The socket closed. Events may have been missed: re-plan, then reconnect.
    Closed,
}

/// Open the socket and forward events until it closes. Returns once it is open.
pub async fn spawn(
    api: &Api,
    url: &str,
    token: &str,
    tx: mpsc::UnboundedSender<Update>,
) -> Result<tokio::task::JoinHandle<()>> {
    let mut api = api.clone();
    let mut req = url.into_client_request()?;
    req.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
        format!("Bearer {token}").parse()?,
    );
    let (mut stream, _) = tokio_tungstenite::connect_async(req).await?;
    // Changes may have been missed while the socket was closed.
    let mut syncer = api.clone();
    tokio::spawn(async move {
        let rooms = match syncer.chat_rooms().await {
            Ok(r) => r.into_iter().map(|r| r.id).collect::<Vec<_>>(),
            Err(e) => return tracing::warn!(error = %e, "listing chat rooms failed"),
        };
        if let Err(e) = syncer.e2ee_sync(&rooms).await {
            tracing::warn!(error = %e, "encryption sync failed");
        }
    });
    Ok(tokio::spawn(async move {
        while let Some(msg) = stream.next().await {
            match msg {
                Ok(Message::Text(text)) => match serde_json::from_str::<ServerEvent>(&text) {
                    Ok(mut ev) => {
                        match &mut ev {
                            ServerEvent::Chat { message } => {
                                let mut one = [message.clone()];
                                if let Err(e) = api.open_messages(&mut one).await {
                                    tracing::warn!(error = %e, "opening a message failed");
                                    if one[0].sealed.is_some() {
                                        one[0].body = UNREADABLE.into();
                                    }
                                }
                                let [opened] = one;
                                *message = opened;
                            }
                            ServerEvent::Mls { room } => {
                                let mut syncer = api.clone();
                                let room = room.clone();
                                tokio::spawn(async move {
                                    if let Err(e) = syncer.e2ee_sync(&[room]).await {
                                        tracing::warn!(error = %e, "encryption sync failed");
                                    }
                                });
                            }
                            _ => {}
                        }
                        if tx.send(Update::Event(ev)).is_err() {
                            return;
                        }
                    }
                    // A newer server may send events this client does not know.
                    Err(e) => tracing::debug!(error = %e, "unknown server event"),
                },
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let _ = tx.send(Update::Closed);
    }))
}
