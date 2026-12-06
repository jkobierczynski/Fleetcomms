//! Live updates from the org server (`GET /events`): moves, kicks and mutes
//! arrive within a second instead of on the next refresh.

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
    url: &str,
    token: &str,
    tx: mpsc::UnboundedSender<Update>,
) -> Result<tokio::task::JoinHandle<()>> {
    let mut req = url.into_client_request()?;
    req.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
        format!("Bearer {token}").parse()?,
    );
    let (mut stream, _) = tokio_tungstenite::connect_async(req).await?;
    Ok(tokio::spawn(async move {
        while let Some(msg) = stream.next().await {
            match msg {
                Ok(Message::Text(text)) => match serde_json::from_str::<ServerEvent>(&text) {
                    Ok(ev) => {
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
