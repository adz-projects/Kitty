//! Camera capture, Android Photo Picker, voice input, and Text-to-Speech.

use serde::{Deserialize, Serialize};

use super::handle;

#[derive(Deserialize)]
struct CapturePhotoReply {
    path: Option<String>,
}

#[derive(Deserialize)]
struct PickMediaReply {
    #[serde(default)]
    paths: Vec<String>,
}

#[derive(Deserialize)]
struct VoiceInputReply {
    text: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SpeakArgs<'a> {
    text: &'a str,
}

pub fn capture_photo() -> Result<Option<String>, String> {
    handle()?
        .run_mobile_plugin::<CapturePhotoReply>("capturePhoto", ())
        .map(|r| r.path)
        .map_err(|e| format!("could not capture photo: {e}"))
}

pub fn pick_media() -> Result<Vec<String>, String> {
    handle()?
        .run_mobile_plugin::<PickMediaReply>("pickMedia", ())
        .map(|r| r.paths)
        .map_err(|e| format!("could not pick photos: {e}"))
}

pub fn start_voice_input() -> Result<Option<String>, String> {
    handle()?
        .run_mobile_plugin::<VoiceInputReply>("startVoiceInput", ())
        .map(|r| r.text)
        .map_err(|e| format!("could not transcribe voice input: {e}"))
}

pub fn speak_text(text: &str) -> Result<(), String> {
    handle()?
        .run_mobile_plugin::<serde_json::Value>("speakText", SpeakArgs { text })
        .map(|_| ())
        .map_err(|e| format!("could not speak text: {e}"))
}

pub fn stop_speaking() -> Result<(), String> {
    handle()?
        .run_mobile_plugin::<serde_json::Value>("stopSpeaking", ())
        .map(|_| ())
        .map_err(|e| format!("could not stop speech: {e}"))
}
