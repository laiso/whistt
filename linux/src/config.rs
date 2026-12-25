//! Process configuration.
//!
//! Credentials come from the environment and are deliberately separate from
//! model and device settings, which are ordinary values.

use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

/// Default OpenAI transcription model; matches the macOS application default.
pub const DEFAULT_MODEL: &str = "gpt-transcribe";

/// Default Google Gemini transcription model.
pub const DEFAULT_GEMINI_MODEL: &str = "gemini-transcribe-live-1";

/// Transcription models supported on Linux. Both OpenAI and Gemini Live models
/// deliver one final transcript per push-to-talk turn through the same output
/// path.
pub const SUPPORTED_MODELS: [&str; 4] = [
    "gpt-transcribe",
    "gpt-live-transcribe",
    "gemini-3.5-transcribe-live",
    "gemini-transcribe-live-1",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    OpenAi,
    Gemini,
}

impl FromStr for Provider {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "openai" => Ok(Self::OpenAi),
            "gemini" => Ok(Self::Gemini),
            _ => Err("WHISTT_PROVIDER must be 'openai' or 'gemini'".to_string()),
        }
    }
}

impl Provider {
    pub fn from_model(model: &str) -> Self {
        match model.trim() {
            "gemini-3.5-transcribe-live" | "gemini-transcribe-live-1" => Self::Gemini,
            _ => Self::OpenAi,
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::OpenAi => DEFAULT_MODEL,
            Self::Gemini => DEFAULT_GEMINI_MODEL,
        }
    }

    pub fn api_key_env_var(self) -> &'static str {
        match self {
            Self::OpenAi => "OPENAI_API_KEY",
            Self::Gemini => "GEMINI_API_KEY",
        }
    }

    pub fn sample_rate(self) -> u32 {
        match self {
            Self::OpenAi => SAMPLE_RATE,
            Self::Gemini => GEMINI_SAMPLE_RATE,
        }
    }

    pub fn bytes_per_second(self) -> usize {
        self.sample_rate() as usize * CHANNELS as usize * BYTES_PER_SAMPLE
    }

    pub fn chunk_bytes(self) -> usize {
        self.bytes_per_second() / 10
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Gemini => "gemini",
        }
    }
}

/// Resolves an environment-provided model the way the macOS catalog resolves
/// a saved one: a supported model is kept, and anything else — including a
/// stale value such as `gpt-realtime-whisper` — falls back to the default.
pub fn resolve_model(preferred: Option<String>) -> String {
    match preferred.as_deref().map(str::trim) {
        Some(model) if SUPPORTED_MODELS.contains(&model) => model.to_string(),
        _ => DEFAULT_MODEL.to_string(),
    }
}

/// Resolves `(Provider, model)` from optional `WHISTT_PROVIDER` and
/// `WHISTT_MODEL` environment values.
pub fn resolve_provider_and_model(
    provider: Option<String>,
    model: Option<String>,
) -> Result<(Provider, String), String> {
    let provider = non_empty(provider);
    let model = non_empty(model);
    match provider {
        None => {
            let resolved = resolve_model(model);
            Ok((Provider::from_model(&resolved), resolved))
        }
        Some(raw_provider) => {
            let parsed: Provider = raw_provider.parse()?;
            match model {
                None => Ok((parsed, parsed.default_model().to_string())),
                Some(m) => {
                    if SUPPORTED_MODELS.contains(&m.as_str()) && Provider::from_model(&m) == parsed
                    {
                        Ok((parsed, m))
                    } else {
                        Err(format!(
                            "WHISTT_MODEL '{m}' is not supported for WHISTT_PROVIDER '{}'",
                            parsed.name()
                        ))
                    }
                }
            }
        }
    }
}

/// Capture format the OpenAI transcription session expects.
pub const SAMPLE_RATE: u32 = 24_000;
/// Capture format the Gemini Live transcription session expects.
pub const GEMINI_SAMPLE_RATE: u32 = 16_000;
pub const CHANNELS: u16 = 1;
pub const BYTES_PER_SAMPLE: usize = 2;

/// Bytes produced by one second of capture (48,000 at 24 kHz mono s16).
pub const BYTES_PER_SECOND: usize = SAMPLE_RATE as usize * CHANNELS as usize * BYTES_PER_SAMPLE;

/// Roughly 100 ms of audio: the unit appended to the provider session.
pub const CHUNK_BYTES: usize = BYTES_PER_SECOND / 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    Type,
    Paste,
}

impl FromStr for OutputMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "type" => Ok(Self::Type),
            "paste" => Ok(Self::Paste),
            _ => Err("WHISTT_OUTPUT must be 'type' or 'paste'".to_string()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// `OPENAI_API_KEY`. Required before any recording session can start.
    pub api_key: Option<String>,
    /// `WHISTT_MODEL`, defaulting to [`DEFAULT_MODEL`].
    pub model: String,
    /// Optional ISO-639-1 transcription hint from `WHISTT_LANGUAGE`.
    pub language: Option<String>,
    /// `WHISTT_OUTPUT`, defaulting to lossless clipboard-backed paste.
    pub output_mode: OutputMode,
    /// `WHISTT_PASTE_CHORD`, defaulting to `shift+insert`.
    pub paste_chord: String,
    /// `WHISTT_DEVICE`, forwarded to `pw-record --target`.
    pub device: Option<String>,
    /// Unix socket the daemon listens on.
    pub socket_path: PathBuf,
    /// Hard limit on one recording session.
    pub recording_limit: Duration,
    /// Limit on connecting and configuring the provider session.
    pub setup_timeout: Duration,
    /// Limit on waiting for the final transcript after committing.
    pub finalization_timeout: Duration,
    /// Maximum audio that may be captured but not yet handed to the provider.
    pub max_unsent_audio: Duration,
}

impl Config {
    /// Reads configuration from the process environment.
    ///
    /// A missing API key is not an error here: `whistt status` and
    /// `whistt record stop` must work against a running daemon regardless,
    /// and the daemon reports the missing key when a session starts.
    pub fn from_env() -> Result<Self, String> {
        let (provider, model) = resolve_provider_and_model(
            std::env::var("WHISTT_PROVIDER").ok(),
            std::env::var("WHISTT_MODEL").ok(),
        )?;
        Ok(Self {
            api_key: non_empty(std::env::var(provider.api_key_env_var()).ok()),
            model,
            language: normalize_language(std::env::var("WHISTT_LANGUAGE").ok()),
            output_mode: std::env::var("WHISTT_OUTPUT")
                .unwrap_or_else(|_| "paste".to_string())
                .parse()?,
            paste_chord: non_empty(std::env::var("WHISTT_PASTE_CHORD").ok())
                .unwrap_or_else(|| "shift+insert".to_string()),
            device: non_empty(std::env::var("WHISTT_DEVICE").ok()),
            socket_path: default_socket_path()?,
            recording_limit: Duration::from_secs(60),
            setup_timeout: Duration::from_secs(10),
            finalization_timeout: Duration::from_secs(30),
            max_unsent_audio: Duration::from_secs(5),
        })
    }

    pub fn provider(&self) -> Provider {
        Provider::from_model(&self.model)
    }

    pub fn sample_rate(&self) -> u32 {
        self.provider().sample_rate()
    }

    pub fn chunk_bytes(&self) -> usize {
        self.provider().chunk_bytes()
    }

    pub fn api_key_env_var(&self) -> &'static str {
        self.provider().api_key_env_var()
    }

    /// The unsent-audio bound expressed in bytes.
    pub fn max_unsent_bytes(&self) -> usize {
        (self.max_unsent_audio.as_millis() as usize * self.provider().bytes_per_second()) / 1000
    }
}

/// `$XDG_RUNTIME_DIR/whistt/daemon.sock`.
pub fn default_socket_path() -> Result<PathBuf, String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| {
        "XDG_RUNTIME_DIR is not set; Whistt needs a private runtime directory".to_string()
    })?;
    Ok(PathBuf::from(runtime).join("whistt").join("daemon.sock"))
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn normalize_language(value: Option<String>) -> Option<String> {
    non_empty(value).map(|language| language.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_is_one_tenth_of_a_second() {
        assert_eq!(BYTES_PER_SECOND, 48_000);
        assert_eq!(CHUNK_BYTES, 4_800);
    }

    #[test]
    fn unsent_bound_is_five_seconds_of_audio() {
        let config = Config {
            api_key: None,
            model: DEFAULT_MODEL.to_string(),
            language: None,
            output_mode: OutputMode::Paste,
            paste_chord: "shift+insert".to_string(),
            device: None,
            socket_path: PathBuf::from("/tmp/x.sock"),
            recording_limit: Duration::from_secs(60),
            setup_timeout: Duration::from_secs(10),
            finalization_timeout: Duration::from_secs(30),
            max_unsent_audio: Duration::from_secs(5),
        };
        assert_eq!(config.max_unsent_bytes(), 240_000);
    }

    #[test]
    fn supported_models_resolve_to_themselves() {
        assert_eq!(
            resolve_model(Some("gpt-transcribe".to_string())),
            "gpt-transcribe"
        );
        assert_eq!(
            resolve_model(Some("gpt-live-transcribe".to_string())),
            "gpt-live-transcribe"
        );
        assert_eq!(
            resolve_model(Some("gemini-3.5-transcribe-live".to_string())),
            "gemini-3.5-transcribe-live"
        );
        assert_eq!(
            resolve_model(Some("gemini-transcribe-live-1".to_string())),
            "gemini-transcribe-live-1"
        );
    }

    #[test]
    fn provider_and_model_resolution_supports_openai_and_gemini() {
        assert_eq!(
            resolve_provider_and_model(Some("gemini".to_string()), None),
            Ok((Provider::Gemini, "gemini-transcribe-live-1".to_string()))
        );
        assert_eq!(
            resolve_provider_and_model(Some("OPENAI".to_string()), None),
            Ok((Provider::OpenAi, "gpt-transcribe".to_string()))
        );
        assert_eq!(
            resolve_provider_and_model(
                Some("gemini".to_string()),
                Some("gemini-3.5-transcribe-live".to_string())
            ),
            Ok((Provider::Gemini, "gemini-3.5-transcribe-live".to_string()))
        );
        assert_eq!(
            resolve_provider_and_model(None, Some("gemini-transcribe-live-1".to_string())),
            Ok((Provider::Gemini, "gemini-transcribe-live-1".to_string()))
        );
        assert!(
            resolve_provider_and_model(
                Some("gemini".to_string()),
                Some("gpt-transcribe".to_string())
            )
            .is_err()
        );
        assert!(resolve_provider_and_model(Some("unknown".to_string()), None).is_err());
    }

    #[test]
    fn config_audio_format_and_env_var_follow_provider() {
        let mut config = Config {
            api_key: None,
            model: DEFAULT_MODEL.to_string(),
            language: None,
            output_mode: OutputMode::Paste,
            paste_chord: "shift+insert".to_string(),
            device: None,
            socket_path: PathBuf::from("/tmp/x.sock"),
            recording_limit: Duration::from_secs(60),
            setup_timeout: Duration::from_secs(10),
            finalization_timeout: Duration::from_secs(30),
            max_unsent_audio: Duration::from_secs(5),
        };
        assert_eq!(config.provider(), Provider::OpenAi);
        assert_eq!(config.sample_rate(), 24_000);
        assert_eq!(config.chunk_bytes(), 4_800);
        assert_eq!(config.max_unsent_bytes(), 240_000);
        assert_eq!(config.api_key_env_var(), "OPENAI_API_KEY");

        config.model = DEFAULT_GEMINI_MODEL.to_string();
        assert_eq!(config.provider(), Provider::Gemini);
        assert_eq!(config.sample_rate(), 16_000);
        assert_eq!(config.chunk_bytes(), 3_200);
        assert_eq!(config.max_unsent_bytes(), 160_000);
        assert_eq!(config.api_key_env_var(), "GEMINI_API_KEY");
    }

    #[test]
    fn unsupported_models_fall_back_to_the_default() {
        assert_eq!(resolve_model(None), DEFAULT_MODEL);
        assert_eq!(
            resolve_model(Some("gpt-realtime-whisper".to_string())),
            DEFAULT_MODEL
        );
        assert_eq!(resolve_model(Some("whisper-1".to_string())), DEFAULT_MODEL);
    }

    #[test]
    fn output_modes_are_strict() {
        assert_eq!("type".parse(), Ok(OutputMode::Type));
        assert_eq!("PASTE".parse(), Ok(OutputMode::Paste));
        assert!("clipboard".parse::<OutputMode>().is_err());
    }

    #[test]
    fn env_helpers_trim_whitespace_and_normalize_language() {
        assert_eq!(
            non_empty(Some("  sk-test \r\n".to_string())),
            Some("sk-test".to_string())
        );
        assert_eq!(non_empty(Some("   \n".to_string())), None);
        assert_eq!(
            resolve_model(Some("  gpt-live-transcribe \n".to_string())),
            "gpt-live-transcribe"
        );
        assert_eq!(
            normalize_language(Some("  JA \n".to_string())),
            Some("ja".to_string())
        );
        assert_eq!(normalize_language(Some("   ".to_string())), None);
    }
}
