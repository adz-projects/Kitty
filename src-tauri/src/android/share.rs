//! Open and share files or text through Android's `FileProvider` and share
//! chooser (`ACTION_VIEW` / `ACTION_SEND`).

use serde::Serialize;

use super::handle;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FileActionArgs<'a> {
    path: &'a str,
    mime_type: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ShareTextArgs<'a> {
    text: &'a str,
    title: Option<&'a str>,
}

pub fn open_file(path: &str, mime_type: Option<&str>) -> Result<(), String> {
    handle()?
        .run_mobile_plugin::<serde_json::Value>("openFile", FileActionArgs { path, mime_type })
        .map(|_| ())
        .map_err(|e| format!("could not open the file: {e}"))
}

pub fn share_file(path: &str, mime_type: Option<&str>) -> Result<(), String> {
    handle()?
        .run_mobile_plugin::<serde_json::Value>("shareFile", FileActionArgs { path, mime_type })
        .map(|_| ())
        .map_err(|e| format!("could not share the file: {e}"))
}

pub fn share_text(text: &str, title: Option<&str>) -> Result<(), String> {
    handle()?
        .run_mobile_plugin::<serde_json::Value>("shareText", ShareTextArgs { text, title })
        .map(|_| ())
        .map_err(|e| format!("could not share text: {e}"))
}
