use grammers_client::sender::UpdatesConfiguration;
use grammers_client::update::Update;
use tokio::sync::mpsc;

use crate::EventToPublish;

/// Backoff after a stream error, before retrying `next()`. Reset to this on
/// every success so a single blip doesn't cause a lingering slow-poll.
const RETRY_BACKOFF_BASE: std::time::Duration = std::time::Duration::from_secs(1);
/// Ceiling for the exponential backoff, so a sustained outage still retries
/// often enough to recover promptly once connectivity returns.
const RETRY_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// Past this many consecutive stream errors the process exits so the
/// supervisor respawns it: a connection that never recovers otherwise hangs
/// the plugin indefinitely while it still looks "up".
const MAX_CONSECUTIVE_ERRORS: u32 = 20;

pub fn spawn_live_listener(
    client: grammers_client::Client,
    updates_rx: tokio::sync::mpsc::Receiver<grammers_session::updates::UpdatesLike>,
    event_tx: mpsc::Sender<EventToPublish>,
) {
    tokio::spawn(async move {
        let config = UpdatesConfiguration { catch_up: true };

        let mut stream = match client.stream_updates(updates_rx, config).await {
            Ok(stream) => stream,
            Err(e) => {
                tracing::error!("cannot read the update state from the session file, exiting for a clean supervisor restart: {e}");
                std::process::exit(1);
            }
        };
        let mut backoff = RETRY_BACKOFF_BASE;
        let mut consecutive_errors: u32 = 0;

        // `UpdateStream::next()` takes `&mut self` and surfaces transient RPC
        // errors (flood waits, timeouts) without consuming the stream — its
        // internal message_box state survives the error. So on error we just
        // back off and retry the same stream instead of letting the task exit
        // and silently killing live updates. Bounded by MAX_CONSECUTIVE_ERRORS.
        loop {
            match stream.next().await {
                Ok(update) => {
                    backoff = RETRY_BACKOFF_BASE;
                    consecutive_errors = 0;
                    // the library no longer saves its position on drop: without
                    // this, a restart would publish the same messages again
                    if handle_update(update, &event_tx).await {
                        if let Err(e) = stream.sync_update_state().await {
                            tracing::warn!("cannot save the update state: {e}");
                        }
                    }
                }
                Err(e) => {
                    consecutive_errors += 1;
                    tracing::warn!(
                        consecutive_errors,
                        "update stream error, retrying in {backoff:?}: {e}"
                    );
                    if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                        tracing::error!(
                            consecutive_errors,
                            "update stream stuck after {MAX_CONSECUTIVE_ERRORS} consecutive errors, exiting for a clean supervisor restart"
                        );
                        std::process::exit(1);
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(RETRY_BACKOFF_MAX);
                }
            }
        }
    });
}

/// `true` when the update was a new message that went out as an event.
async fn handle_update(update: Update, event_tx: &mpsc::Sender<EventToPublish>) -> bool {
    let message = match update {
        Update::NewMessage(m) => m,
        _ => return false,
    };
    if message.outgoing() {
        return false;
    }

        let peer_str = message
            .peer()
            .map(crate::peer_to_string)
            .unwrap_or_else(|| {
                message
                    .sender()
                    .map(crate::peer_to_string)
                    .unwrap_or_default()
            });

        let sender_str = message
            .sender()
            .map(crate::peer_to_string)
            .unwrap_or_else(|| peer_str.clone());

        let media_type = message.media().map(|m| match m {
            grammers_client::media::Media::Contact(_) => "contact",
            grammers_client::media::Media::Document(_) => "document",
            grammers_client::media::Media::Geo(_) => "geo",
            grammers_client::media::Media::Photo(_) => "photo",
            grammers_client::media::Media::Poll(_) => "poll",
            grammers_client::media::Media::Sticker(_) => "sticker",
            grammers_client::media::Media::Venue(_) => "venue",
            grammers_client::media::Media::WebPage(_) => "webpage",
            _ => "unknown",
        }).unwrap_or("none");
        let has_media = message.media().is_some();
        let is_voice = matches!(message.media(), Some(grammers_client::media::Media::Document(_)));
        let payload = serde_json::json!({
            "message_id": message.id(),
            "peer": peer_str,
            "sender": sender_str,
            "text": message.text(),
            "date": crate::rfc3339(message.date().as_second()),
            "has_media": has_media,
            "media_type": media_type,
            "is_voice_guess": is_voice,
        });

        event_tx
            .send(EventToPublish {
                event_type: "new_message".into(),
                payload,
            })
            .await
            .is_ok()
}
