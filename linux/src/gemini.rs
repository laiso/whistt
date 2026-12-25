//! Google Gemini Live API (`BidiGenerateContent`) WebSocket transport.
//!
//! Follows the same protocol as the macOS Gemini adapter: manual VAD via
//! `activityStart`/`activityEnd`, 16 kHz mono PCM16 input, interim hypotheses
//! kept internal, and one final transcript per push-to-talk turn.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::future::BoxFuture;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use crate::log;
use crate::transport::{
    TranscriptEvent, TranscriptionTransport, TransportFactory, TransportReader, TransportWriter,
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const LIVE_API_URL: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
const ACTIVITY_START: &str = r#"{"realtimeInput":{"activityStart":{}}}"#;
const ACTIVITY_END: &str = r#"{"realtimeInput":{"activityEnd":{}}}"#;
/// Grace window after a committed `turnComplete` arrives to collect any
/// unordered or multi-chunk `inputTranscription` frames before concluding the
/// turn.
const TURN_END_GRACE: Duration = Duration::from_millis(250);
/// Fallback grace window after `voiceActivity: ACTIVITY_END` when no
/// `turnComplete` arrives (for example, a silent tail after pre-commit speech),
/// giving server-side ASR time to finish before concluding the turn.
const ACTIVITY_END_GRACE: Duration = Duration::from_millis(1_500);

pub struct GeminiTransportFactory {
    pub api_key: String,
    pub model: String,
    pub language: Option<String>,
    pub sample_rate: u32,
}

impl TransportFactory for GeminiTransportFactory {
    fn create(&self) -> Box<dyn TranscriptionTransport> {
        Box::new(GeminiTransport {
            api_key: self.api_key.clone(),
            model: self.model.clone(),
            language: self.language.clone(),
            sample_rate: self.sample_rate,
            socket: None,
        })
    }
}

struct GeminiTransport {
    api_key: String,
    model: String,
    language: Option<String>,
    sample_rate: u32,
    socket: Option<Socket>,
}

impl TranscriptionTransport for GeminiTransport {
    fn connect(&mut self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let mut request = LIVE_API_URL
                .into_client_request()
                .map_err(|error| format!("invalid Gemini Live URL: {error}"))?;
            let header = HeaderValue::from_str(&self.api_key)
                .map_err(|_| "GEMINI_API_KEY cannot be sent as an HTTP header".to_string())?;
            request.headers_mut().insert("x-goog-api-key", header);

            let (socket, _response) = connect_async(request).await.map_err(|error| {
                format!("could not connect to the Gemini Live endpoint: {error}")
            })?;
            self.socket = Some(socket);

            let setup = setup_message(&self.model, self.language.as_deref());
            let socket = self
                .socket
                .as_mut()
                .ok_or_else(|| "the Gemini Live socket was lost during setup".to_string())?;
            socket
                .send(Message::text(setup))
                .await
                .map_err(|error| format!("could not configure the Gemini Live session: {error}"))?;
            Ok(())
        })
    }

    fn split(&mut self) -> Option<(Box<dyn TransportWriter>, Box<dyn TransportReader>)> {
        let socket = self.socket.take()?;
        let (sink, stream) = socket.split();
        let (committed_tx, committed_rx) = watch::channel(false);
        Some((
            Box::new(GeminiWriter {
                sink,
                sample_rate: self.sample_rate,
                activity_started: false,
                committed: committed_tx,
            }),
            Box::new(GeminiReader {
                stream,
                committed: committed_rx,
                turn: TurnState::default(),
                turn_end_deadline: None,
                turn_end_grace: TURN_END_GRACE,
                activity_end_grace: ACTIVITY_END_GRACE,
            }),
        ))
    }
}

struct GeminiWriter {
    sink: SplitSink<Socket, Message>,
    sample_rate: u32,
    activity_started: bool,
    committed: watch::Sender<bool>,
}

impl TransportWriter for GeminiWriter {
    fn send_audio(&mut self, pcm: Vec<u8>) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if !self.activity_started {
                self.sink
                    .send(Message::text(ACTIVITY_START))
                    .await
                    .map_err(|error| format!("could not start Gemini Live activity: {error}"))?;
                self.activity_started = true;
            }
            let payload = audio_message(&pcm, self.sample_rate);
            self.sink
                .send(Message::text(payload))
                .await
                .map_err(|error| format!("could not send audio to Gemini Live: {error}"))
        })
    }

    fn commit(&mut self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let _ = self.committed.send(true);
            self.sink
                .send(Message::text(ACTIVITY_END))
                .await
                .map_err(|error| format!("could not end Gemini Live activity: {error}"))
        })
    }

    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.sink.close().await;
        })
    }
}

struct GeminiReader<S = SplitStream<Socket>> {
    stream: S,
    committed: watch::Receiver<bool>,
    turn: TurnState,
    turn_end_deadline: Option<Instant>,
    turn_end_grace: Duration,
    activity_end_grace: Duration,
}

impl<S> GeminiReader<S> {
    fn flush_on_clean_close(&mut self) -> Option<TranscriptEvent> {
        if self.turn.received_post_commit_transcription
            || self.turn.post_commit_turn_ended
            || self.turn.post_commit_activity_ended
        {
            self.turn_end_deadline = None;
            return self.turn.on_grace_expired();
        }
        None
    }

    fn handle_text(&mut self, text: &str) -> Option<TranscriptEvent> {
        log::provider_event(text);
        let committed = *self.committed.borrow();
        match self.turn.on_message(text, committed) {
            TurnAction::None => None,
            TurnAction::ArmGrace => {
                let target = Instant::now() + self.turn_end_grace;
                self.turn_end_deadline = Some(match self.turn_end_deadline {
                    Some(existing) => existing.min(target),
                    None => target,
                });
                None
            }
            TurnAction::ArmActivityEndGrace => {
                let grace = self.activity_end_grace;
                self.turn_end_deadline
                    .get_or_insert_with(|| Instant::now() + grace);
                None
            }
            TurnAction::RefreshGrace => {
                if self.turn_end_deadline.is_some() {
                    self.turn_end_deadline = Some(Instant::now() + self.turn_end_grace);
                }
                None
            }
            TurnAction::Interim(interim) => {
                if self.turn_end_deadline.is_some() {
                    let grace = if self.turn.post_commit_turn_ended {
                        self.turn_end_grace
                    } else {
                        self.activity_end_grace
                    };
                    self.turn_end_deadline = Some(Instant::now() + grace);
                }
                Some(TranscriptEvent::Interim(interim))
            }
            TurnAction::Emit(event) => {
                if matches!(event, TranscriptEvent::Final(_)) {
                    self.turn_end_deadline = None;
                }
                Some(event)
            }
        }
    }
}

impl<S> TransportReader for GeminiReader<S>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin
        + Send,
{
    fn next_event(&mut self) -> BoxFuture<'_, Option<TranscriptEvent>> {
        Box::pin(async move {
            loop {
                let deadline = self.turn_end_deadline;
                let frame = tokio::select! {
                    biased;
                    frame = self.stream.next() => frame,
                    () = async {
                        match deadline {
                            Some(instant) => tokio::time::sleep_until(instant).await,
                            None => std::future::pending().await,
                        }
                    }, if deadline.is_some() => {
                        self.turn_end_deadline = None;
                        if let Some(event) = self.turn.on_grace_expired() {
                            return Some(event);
                        }
                        continue;
                    }
                };
                match frame {
                    Some(Ok(Message::Text(text))) => {
                        if let Some(event) = self.handle_text(text.as_str()) {
                            return Some(event);
                        }
                    }
                    // Gemini Live sends JSON responses as WebSocket binary frames.
                    Some(Ok(Message::Binary(bytes))) => {
                        let text = String::from_utf8_lossy(&bytes);
                        if let Some(event) = self.handle_text(text.as_ref()) {
                            return Some(event);
                        }
                    }
                    Some(Ok(Message::Close(Some(frame)))) => {
                        if frame.code != CloseCode::Normal && !frame.reason.is_empty() {
                            return Some(TranscriptEvent::Failed(format!(
                                "Gemini Live closed ({}): {}",
                                frame.code, frame.reason
                            )));
                        }
                        return self.flush_on_clean_close();
                    }
                    Some(Ok(Message::Close(None))) | None => return self.flush_on_clean_close(),
                    Some(Ok(_)) => continue,
                    Some(Err(error)) => {
                        return Some(TranscriptEvent::Failed(format!(
                            "Gemini Live socket error: {error}"
                        )));
                    }
                }
            }
        })
    }
}

fn setup_message(model: &str, language: Option<&str>) -> String {
    let trimmed = model.trim();
    let full_model = if trimmed.starts_with("models/") {
        trimmed.to_string()
    } else {
        format!("models/{trimmed}")
    };

    let mut input_audio_transcription = serde_json::json!({});
    if let Some(language) = language.map(str::trim).filter(|value| !value.is_empty()) {
        input_audio_transcription["languageCodes"] = serde_json::json!([language]);
    }

    serde_json::json!({
        "setup": {
            "model": full_model,
            "generationConfig": { "responseModalities": ["TEXT"] },
            "realtimeInputConfig": {
                "automaticActivityDetection": { "disabled": true }
            },
            "inputAudioTranscription": input_audio_transcription,
        }
    })
    .to_string()
}

fn audio_message(pcm: &[u8], sample_rate: u32) -> String {
    serde_json::json!({
        "realtimeInput": {
            "audio": {
                "data": BASE64.encode(pcm),
                "mimeType": format!("audio/pcm;rate={sample_rate}"),
            }
        }
    })
    .to_string()
}

#[derive(Debug, Default)]
struct TurnState {
    buffered_transcript: String,
    received_post_commit_transcription: bool,
    post_commit_turn_ended: bool,
    post_commit_activity_ended: bool,
    emitted_final: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum TurnAction {
    None,
    ArmGrace,
    ArmActivityEndGrace,
    RefreshGrace,
    Interim(String),
    Emit(TranscriptEvent),
}

impl TurnState {
    fn on_message(&mut self, message: &str, committed: bool) -> TurnAction {
        let value: serde_json::Value = match serde_json::from_str(message) {
            Ok(value) => value,
            Err(error) => {
                log::debug(&format!(
                    "ignoring a malformed Gemini Live message: {error}"
                ));
                return TurnAction::None;
            }
        };
        if value.get("setupComplete").is_some() {
            return TurnAction::Emit(TranscriptEvent::Ready);
        }
        if value.get("error").is_some() {
            return TurnAction::Emit(TranscriptEvent::Failed(error_message(&value)));
        }
        if self.emitted_final {
            return TurnAction::None;
        }

        let content = value.get("serverContent");

        // `generationComplete` only marks the end of model response generation and
        // races with the independent `inputTranscription` stream; never treat it
        // as turn completion. `turnComplete` marks turn completion, whereas
        // `voiceActivity: ACTIVITY_END` is only a fallback boundary signal and
        // must not immediately finalize the turn before ASR finishes.
        let turn_complete = content
            .and_then(|c| c.get("turnComplete"))
            .and_then(|flag| flag.as_bool())
            == Some(true);
        let activity_ended = value
            .get("voiceActivity")
            .and_then(|va| va.get("type"))
            .and_then(|kind| kind.as_str())
            == Some("ACTIVITY_END");
        let turn_already_ended = self.post_commit_turn_ended;
        if turn_complete && committed {
            self.post_commit_turn_ended = true;
        }
        if activity_ended && committed {
            self.post_commit_activity_ended = true;
        }

        if let Some(raw_text) = content
            .and_then(|c| c.get("inputTranscription"))
            .and_then(|node| node.get("text"))
            .and_then(|text| text.as_str())
        {
            if !raw_text.is_empty() {
                self.buffered_transcript.push_str(raw_text);
                if !committed {
                    return TurnAction::None;
                }
                self.received_post_commit_transcription = true;
                if turn_already_ended {
                    return TurnAction::RefreshGrace;
                }
                if self.post_commit_turn_ended {
                    return TurnAction::ArmGrace;
                }
                if activity_ended {
                    return TurnAction::ArmActivityEndGrace;
                }
                return TurnAction::None;
            }
            if committed {
                if turn_already_ended {
                    return TurnAction::RefreshGrace;
                }
                if self.post_commit_turn_ended {
                    if self.received_post_commit_transcription {
                        self.emitted_final = true;
                        return TurnAction::Emit(TranscriptEvent::Final(std::mem::take(
                            &mut self.buffered_transcript,
                        )));
                    }
                    return TurnAction::ArmGrace;
                }
                if activity_ended {
                    return TurnAction::ArmActivityEndGrace;
                }
            }
            return TurnAction::None;
        }

        if let Some(text) = content
            .and_then(|c| c.get("interimInputTranscription"))
            .and_then(|node| node.get("text"))
            .and_then(|text| text.as_str())
            .filter(|text| !text.is_empty())
        {
            return TurnAction::Interim(text.to_string());
        }

        if turn_complete && committed {
            if self.received_post_commit_transcription {
                self.emitted_final = true;
                return TurnAction::Emit(TranscriptEvent::Final(std::mem::take(
                    &mut self.buffered_transcript,
                )));
            }
            return TurnAction::ArmGrace;
        }

        if activity_ended && committed && !self.post_commit_turn_ended {
            return TurnAction::ArmActivityEndGrace;
        }

        TurnAction::None
    }

    fn on_grace_expired(&mut self) -> Option<TranscriptEvent> {
        if self.emitted_final {
            return None;
        }
        self.emitted_final = true;
        Some(TranscriptEvent::Final(std::mem::take(
            &mut self.buffered_transcript,
        )))
    }
}

fn error_message(value: &serde_json::Value) -> String {
    let error = value.get("error");
    let message = error
        .and_then(|err| err.get("message"))
        .and_then(|msg| msg.as_str())
        .or_else(|| value.get("message").and_then(|msg| msg.as_str()))
        .map(str::trim)
        .filter(|msg| !msg.is_empty());
    if let Some(message) = message {
        return message.to_string();
    }
    let status = error
        .and_then(|err| err.get("status"))
        .and_then(|status| status.as_str())
        .map(str::trim)
        .filter(|status| !status.is_empty());
    match status {
        Some(status) => format!("Gemini Live error ({status})"),
        None => "Gemini Live reported an error without a message".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_message_formats_model_and_optional_language() {
        let bare: serde_json::Value =
            serde_json::from_str(&setup_message("gemini-transcribe-live-1", None)).unwrap();
        assert_eq!(bare["setup"]["model"], "models/gemini-transcribe-live-1");
        assert_eq!(
            bare["setup"]["generationConfig"]["responseModalities"],
            serde_json::json!(["TEXT"])
        );
        assert_eq!(
            bare["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
            true
        );
        assert!(
            bare["setup"]["inputAudioTranscription"]
                .get("languageCodes")
                .is_none()
        );

        let with_lang: serde_json::Value = serde_json::from_str(&setup_message(
            "models/gemini-3.5-transcribe-live",
            Some("ja"),
        ))
        .unwrap();
        assert_eq!(
            with_lang["setup"]["model"],
            "models/gemini-3.5-transcribe-live"
        );
        assert_eq!(
            with_lang["setup"]["inputAudioTranscription"]["languageCodes"],
            serde_json::json!(["ja"])
        );
    }

    #[test]
    fn audio_message_encodes_base64_and_sample_rate() {
        let payload: serde_json::Value =
            serde_json::from_str(&audio_message(&[1, 2, 3], 16_000)).unwrap();
        assert_eq!(payload["realtimeInput"]["audio"]["data"], "AQID");
        assert_eq!(
            payload["realtimeInput"]["audio"]["mimeType"],
            "audio/pcm;rate=16000"
        );
    }

    #[test]
    fn decodes_setup_interim_final_and_turn_end() {
        let mut turn = TurnState::default();
        assert_eq!(
            turn.on_message(r#"{"setupComplete":{}}"#, false),
            TurnAction::Emit(TranscriptEvent::Ready)
        );
        assert_eq!(
            turn.on_message(
                r#"{"serverContent":{"interimInputTranscription":{"text":"仮"}}}"#,
                false
            ),
            TurnAction::Interim("仮".to_string())
        );
        assert!(!turn.emitted_final);
        assert_eq!(
            turn.on_message(
                r#"{"serverContent":{"inputTranscription":{"text":"確定"}}}"#,
                true
            ),
            TurnAction::None
        );
        assert_eq!(
            turn.on_message(r#"{"serverContent":{"generationComplete":true}}"#, true),
            TurnAction::None
        );
        assert_eq!(
            turn.on_message(r#"{"serverContent":{"turnComplete":true}}"#, true),
            TurnAction::Emit(TranscriptEvent::Final("確定".to_string()))
        );
        assert!(turn.emitted_final);
        assert_eq!(
            turn.on_message(
                r#"{"serverContent":{},"voiceActivity":{"type":"ACTIVITY_END"}}"#,
                true
            ),
            TurnAction::None
        );
    }

    #[test]
    fn generation_complete_before_input_transcription_never_discards_transcript() {
        let mut turn = TurnState::default();
        // `generationComplete` arrives first after commit: must not emit empty Final
        // or even arm the empty-turn deadline.
        assert_eq!(
            turn.on_message(r#"{"serverContent":{"generationComplete":true}}"#, true),
            TurnAction::None
        );
        assert!(!turn.emitted_final);

        // Even if `turnComplete` also arrives before `inputTranscription`, it arms
        // the grace window rather than immediately discarding the session.
        assert_eq!(
            turn.on_message(r#"{"serverContent":{"turnComplete":true}}"#, true),
            TurnAction::ArmGrace
        );
        assert!(!turn.emitted_final);

        // Unordered `inputTranscription` chunks buffer and refresh the grace window
        // so multiple trailing segments are collected into a single Final event.
        assert_eq!(
            turn.on_message(
                r#"{"serverContent":{"inputTranscription":{"text":"確定"}}}"#,
                true
            ),
            TurnAction::RefreshGrace
        );
        assert_eq!(
            turn.on_message(
                r#"{"serverContent":{"inputTranscription":{"text":"テキスト"}}}"#,
                true
            ),
            TurnAction::RefreshGrace
        );
        assert!(!turn.emitted_final);
        assert_eq!(
            turn.on_grace_expired(),
            Some(TranscriptEvent::Final("確定テキスト".to_string()))
        );
        assert!(turn.emitted_final);
    }

    #[test]
    fn pre_commit_input_transcriptions_buffer_and_never_poison_finalization() {
        // Subcase 1: speech finalized while recording, followed by silence until stop.
        let mut silent_tail = TurnState::default();
        assert_eq!(
            silent_tail.on_message(
                r#"{"serverContent":{"inputTranscription":{"text":"前半。"}}}"#,
                false
            ),
            TurnAction::None
        );
        assert_eq!(
            silent_tail.on_message(r#"{"serverContent":{"generationComplete":true}}"#, false),
            TurnAction::None
        );
        assert_eq!(
            silent_tail.on_message(r#"{"serverContent":{"turnComplete":true}}"#, false),
            TurnAction::None
        );
        assert!(!silent_tail.emitted_final);

        // User releases push-to-talk (`committed = true`); server finishes silent tail.
        assert_eq!(
            silent_tail.on_message(
                r#"{"serverContent":{},"voiceActivity":{"type":"ACTIVITY_END"}}"#,
                true
            ),
            TurnAction::ArmActivityEndGrace
        );
        assert_eq!(
            silent_tail.on_grace_expired(),
            Some(TranscriptEvent::Final("前半。".to_string()))
        );
        assert_eq!(silent_tail.on_grace_expired(), None);

        // Subcase 2: speech finalized while recording, plus more speech after commit.
        let mut multi_segment = TurnState::default();
        assert_eq!(
            multi_segment.on_message(
                r#"{"serverContent":{"inputTranscription":{"text":"前半。"}}}"#,
                false
            ),
            TurnAction::None
        );
        assert_eq!(
            multi_segment.on_message(
                r#"{"serverContent":{"inputTranscription":{"text":"後半。"}}}"#,
                true
            ),
            TurnAction::None
        );
        assert_eq!(
            multi_segment.on_message(r#"{"serverContent":{"turnComplete":true}}"#, true),
            TurnAction::Emit(TranscriptEvent::Final("前半。後半。".to_string()))
        );
    }

    #[tokio::test]
    async fn reader_recovers_trailing_transcription_and_handles_empty_committed_turns() {
        let (msg_tx, mut msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (committed_tx, committed_rx) = watch::channel(true);
        let stream = futures_util::stream::poll_fn(move |cx| msg_rx.poll_recv(cx));
        let mut reader = GeminiReader {
            stream,
            committed: committed_rx,
            turn: TurnState::default(),
            turn_end_deadline: None,
            turn_end_grace: Duration::from_millis(30),
            activity_end_grace: Duration::from_millis(80),
        };

        // 1. `generationComplete` and `turnComplete` arrive as binary frames before
        //    `inputTranscription`; reader waits within the grace window and delivers
        //    the real transcript instead of an empty Final.
        msg_tx
            .send(Ok(Message::Binary(
                br#"{"serverContent":{"generationComplete":true}}"#.to_vec().into(),
            )))
            .unwrap();
        msg_tx
            .send(Ok(Message::Binary(
                br#"{"serverContent":{"turnComplete":true}}"#.to_vec().into(),
            )))
            .unwrap();
        let delayed_tx = msg_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = delayed_tx.send(Ok(Message::Binary(
                r#"{"serverContent":{"inputTranscription":{"text":"遅延確定"}}}"#
                    .as_bytes()
                    .to_vec()
                    .into(),
            )));
        });
        assert_eq!(
            reader.next_event().await,
            Some(TranscriptEvent::Final("遅延確定".to_string()))
        );
        drop(committed_tx);
        drop(msg_tx);

        // 2. Genuinely silent committed turn emits empty Final once after grace.
        let (silent_tx, mut silent_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_c_tx, c_rx) = watch::channel(true);
        let silent_stream = futures_util::stream::poll_fn(move |cx| silent_rx.poll_recv(cx));
        let mut silent_reader = GeminiReader {
            stream: silent_stream,
            committed: c_rx,
            turn: TurnState::default(),
            turn_end_deadline: None,
            turn_end_grace: Duration::from_millis(20),
            activity_end_grace: Duration::from_millis(80),
        };
        silent_tx
            .send(Ok(Message::Text(
                r#"{"serverContent":{"generationComplete":true}}"#.into(),
            )))
            .unwrap();
        silent_tx
            .send(Ok(Message::Text(
                r#"{"serverContent":{"turnComplete":true}}"#.into(),
            )))
            .unwrap();
        assert_eq!(
            silent_reader.next_event().await,
            Some(TranscriptEvent::Final(String::new()))
        );
    }

    #[tokio::test]
    async fn post_commit_transcription_before_turn_complete_never_arms_grace() {
        let mut turn = TurnState::default();
        assert_eq!(
            turn.on_message(
                r#"{"serverContent":{"inputTranscription":{"text":""}}}"#,
                true
            ),
            TurnAction::None
        );
        assert_eq!(
            turn.on_message(
                r#"{"serverContent":{"inputTranscription":{"text":"前半。"}}}"#,
                true
            ),
            TurnAction::None
        );

        let mut same_frame = TurnState::default();
        assert_eq!(
            same_frame.on_message(
                r#"{"serverContent":{"inputTranscription":{"text":""},"turnComplete":true}}"#,
                true
            ),
            TurnAction::ArmGrace
        );

        let (msg_tx, mut msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_committed_tx, committed_rx) = watch::channel(true);
        let stream = futures_util::stream::poll_fn(move |cx| msg_rx.poll_recv(cx));
        let mut reader = GeminiReader {
            stream,
            committed: committed_rx,
            turn: TurnState::default(),
            turn_end_deadline: None,
            turn_end_grace: Duration::from_millis(20),
            activity_end_grace: Duration::from_millis(100),
        };

        let tx = msg_tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(Ok(Message::Text(
                r#"{"serverContent":{"inputTranscription":{"text":""}}}"#.into(),
            )));
            tokio::time::sleep(Duration::from_millis(45)).await;
            let _ = tx.send(Ok(Message::Text(
                r#"{"serverContent":{"inputTranscription":{"text":"前半。"}}}"#.into(),
            )));
            tokio::time::sleep(Duration::from_millis(45)).await;
            let _ = tx.send(Ok(Message::Text(
                r#"{"serverContent":{"inputTranscription":{"text":"後半。"}}}"#.into(),
            )));
            let _ = tx.send(Ok(Message::Text(
                r#"{"serverContent":{"turnComplete":true}}"#.into(),
            )));
        });

        assert_eq!(
            reader.next_event().await,
            Some(TranscriptEvent::Final("前半。後半。".to_string()))
        );
    }

    #[tokio::test]
    async fn post_commit_turn_end_collects_multiple_trailing_chunks_and_activity_end_never_emits_early()
     {
        // Subcase 1: multiple trailing chunks arrive after `turnComplete`.
        let (msg_tx, mut msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_committed_tx, committed_rx) = watch::channel(true);
        let stream = futures_util::stream::poll_fn(move |cx| msg_rx.poll_recv(cx));
        let mut reader = GeminiReader {
            stream,
            committed: committed_rx,
            turn: TurnState::default(),
            turn_end_deadline: None,
            turn_end_grace: Duration::from_millis(30),
            activity_end_grace: Duration::from_millis(120),
        };

        let tx = msg_tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(Ok(Message::Text(
                r#"{"serverContent":{"turnComplete":true}}"#.into(),
            )));
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = tx.send(Ok(Message::Text(
                r#"{"serverContent":{"inputTranscription":{"text":"第一"}}}"#.into(),
            )));
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = tx.send(Ok(Message::Text(
                r#"{"serverContent":{"inputTranscription":{"text":"第二"}}}"#.into(),
            )));
        });

        assert_eq!(
            reader.next_event().await,
            Some(TranscriptEvent::Final("第一第二".to_string()))
        );

        // Subcase 2: `voiceActivity: ACTIVITY_END` after in-flight transcription
        // uses `activity_end_grace` and does not emit early or cut off at `turn_end_grace`.
        let (act_tx, mut act_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_c_tx, c_rx) = watch::channel(true);
        let act_stream = futures_util::stream::poll_fn(move |cx| act_rx.poll_recv(cx));
        let mut act_reader = GeminiReader {
            stream: act_stream,
            committed: c_rx,
            turn: TurnState::default(),
            turn_end_deadline: None,
            turn_end_grace: Duration::from_millis(20),
            activity_end_grace: Duration::from_millis(120),
        };

        let tx = act_tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(Ok(Message::Text(
                r#"{"serverContent":{"inputTranscription":{"text":"前半。"}}}"#.into(),
            )));
            let _ = tx.send(Ok(Message::Text(
                r#"{"serverContent":{},"voiceActivity":{"type":"ACTIVITY_END"}}"#.into(),
            )));
            tokio::time::sleep(Duration::from_millis(45)).await;
            let _ = tx.send(Ok(Message::Text(
                r#"{"serverContent":{"inputTranscription":{"text":"後半。"}}}"#.into(),
            )));
            let _ = tx.send(Ok(Message::Text(
                r#"{"serverContent":{"turnComplete":true}}"#.into(),
            )));
        });

        assert_eq!(
            act_reader.next_event().await,
            Some(TranscriptEvent::Final("前半。後半。".to_string()))
        );
    }

    #[test]
    fn handles_errors_and_malformed_messages() {
        let mut turn = TurnState::default();
        assert_eq!(
            turn.on_message(
                r#"{"error":{"message":"API key not valid","status":"INVALID_ARGUMENT"}}"#,
                false
            ),
            TurnAction::Emit(TranscriptEvent::Failed("API key not valid".to_string()))
        );
        assert_eq!(
            turn.on_message(
                r#"{"error":{"message":" ","status":"PERMISSION_DENIED"}}"#,
                false
            ),
            TurnAction::Emit(TranscriptEvent::Failed(
                "Gemini Live error (PERMISSION_DENIED)".to_string()
            ))
        );
        assert_eq!(turn.on_message("not json", false), TurnAction::None);
        assert_eq!(
            turn.on_message(
                r#"{"serverContent":{},"voiceActivity":{"type":"ACTIVITY_START"}}"#,
                false
            ),
            TurnAction::None
        );
    }
}
