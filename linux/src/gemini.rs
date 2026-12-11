//! Google Gemini Live API (`BidiGenerateContent`) WebSocket transport.
//!
//! Follows the same protocol as the macOS Gemini adapter: manual VAD via
//! `activityStart`/`activityEnd`, 16 kHz mono PCM16 input, interim hypotheses
//! kept internal, and one final transcript per push-to-talk turn.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::future::BoxFuture;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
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
            socket.send(Message::text(setup)).await.map_err(|error| {
                format!("could not configure the Gemini Live session: {error}")
            })?;
            Ok(())
        })
    }

    fn split(&mut self) -> Option<(Box<dyn TransportWriter>, Box<dyn TransportReader>)> {
        let socket = self.socket.take()?;
        let (sink, stream) = socket.split();
        Some((
            Box::new(GeminiWriter {
                sink,
                sample_rate: self.sample_rate,
                activity_started: false,
            }),
            Box::new(GeminiReader {
                stream,
                emitted_final: false,
            }),
        ))
    }
}

struct GeminiWriter {
    sink: SplitSink<Socket, Message>,
    sample_rate: u32,
    activity_started: bool,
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

struct GeminiReader {
    stream: SplitStream<Socket>,
    emitted_final: bool,
}

impl TransportReader for GeminiReader {
    fn next_event(&mut self) -> BoxFuture<'_, Option<TranscriptEvent>> {
        Box::pin(async move {
            loop {
                match self.stream.next().await {
                    Some(Ok(Message::Text(text))) => {
                        log::provider_event(text.as_str());
                        if let Some(event) = decode_event(text.as_str(), &mut self.emitted_final) {
                            return Some(event);
                        }
                    }
                    // Gemini Live sends JSON responses as WebSocket binary frames.
                    Some(Ok(Message::Binary(bytes))) => {
                        let text = String::from_utf8_lossy(&bytes);
                        log::provider_event(text.as_ref());
                        if let Some(event) = decode_event(text.as_ref(), &mut self.emitted_final) {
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
                        return None;
                    }
                    Some(Ok(Message::Close(None))) | None => return None,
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

fn decode_event(message: &str, emitted_final: &mut bool) -> Option<TranscriptEvent> {
    let value: serde_json::Value = match serde_json::from_str(message) {
        Ok(value) => value,
        Err(error) => {
            log::debug(&format!("ignoring a malformed Gemini Live message: {error}"));
            return None;
        }
    };
    if value.get("setupComplete").is_some() {
        return Some(TranscriptEvent::Ready);
    }
    if value.get("error").is_some() {
        return Some(TranscriptEvent::Failed(error_message(&value)));
    }
    let content = value.get("serverContent")?;

    if let Some(text) = content
        .get("inputTranscription")
        .and_then(|node| node.get("text"))
        .and_then(|text| text.as_str())
        .filter(|text| !text.is_empty())
    {
        *emitted_final = true;
        return Some(TranscriptEvent::Final(text.to_string()));
    }

    if let Some(text) = content
        .get("interimInputTranscription")
        .and_then(|node| node.get("text"))
        .and_then(|text| text.as_str())
        .filter(|text| !text.is_empty())
    {
        return Some(TranscriptEvent::Interim(text.to_string()));
    }

    let turn_ended = content
        .get("generationComplete")
        .and_then(|flag| flag.as_bool())
        == Some(true)
        || content.get("turnComplete").and_then(|flag| flag.as_bool()) == Some(true);
    if turn_ended && !*emitted_final {
        *emitted_final = true;
        return Some(TranscriptEvent::Final(String::new()));
    }

    None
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
        let mut emitted = false;
        assert_eq!(
            decode_event(r#"{"setupComplete":{}}"#, &mut emitted),
            Some(TranscriptEvent::Ready)
        );
        assert_eq!(
            decode_event(
                r#"{"serverContent":{"interimInputTranscription":{"text":"仮"}}}"#,
                &mut emitted
            ),
            Some(TranscriptEvent::Interim("仮".to_string()))
        );
        assert!(!emitted);
        assert_eq!(
            decode_event(
                r#"{"serverContent":{"inputTranscription":{"text":"確定"}}}"#,
                &mut emitted
            ),
            Some(TranscriptEvent::Final("確定".to_string()))
        );
        assert!(emitted);
        assert_eq!(
            decode_event(
                r#"{"serverContent":{"generationComplete":true}}"#,
                &mut emitted
            ),
            None
        );
        assert_eq!(
            decode_event(r#"{"serverContent":{"turnComplete":true}}"#, &mut emitted),
            None
        );
    }

    #[test]
    fn empty_turn_emits_empty_final_once() {
        let mut emitted = false;
        assert_eq!(
            decode_event(
                r#"{"serverContent":{"generationComplete":true}}"#,
                &mut emitted
            ),
            Some(TranscriptEvent::Final(String::new()))
        );
        assert!(emitted);
        assert_eq!(
            decode_event(r#"{"serverContent":{"turnComplete":true}}"#, &mut emitted),
            None
        );
    }

    #[test]
    fn handles_errors_and_malformed_messages() {
        let mut emitted = false;
        assert_eq!(
            decode_event(
                r#"{"error":{"message":"API key not valid","status":"INVALID_ARGUMENT"}}"#,
                &mut emitted
            ),
            Some(TranscriptEvent::Failed("API key not valid".to_string()))
        );
        assert_eq!(
            decode_event(
                r#"{"error":{"message":" ","status":"PERMISSION_DENIED"}}"#,
                &mut emitted
            ),
            Some(TranscriptEvent::Failed(
                "Gemini Live error (PERMISSION_DENIED)".to_string()
            ))
        );
        assert_eq!(decode_event("not json", &mut emitted), None);
        assert_eq!(
            decode_event(
                r#"{"serverContent":{},"voiceActivity":{"type":"ACTIVITY_START"}}"#,
                &mut emitted
            ),
            None
        );
    }
}
