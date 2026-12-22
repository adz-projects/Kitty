//! File I/O and path-inspection commands: ChatML export writes, text/binary
//! attachment reads, and dropped-path metadata.

use std::path::{Path, PathBuf};

use serde::Serialize;
use tauri::AppHandle;

/// Write a UTF-8 text file (Phase 11 ChatML export). The path comes from the
/// user's native save dialog. Async + `spawn_blocking`: a sync command runs
/// on the main thread, and a large transcript write has no business
/// stalling the UI. On Android that is a hard requirement rather than a
/// nicety — see `android::documents`.
///
/// **`path` is not always a path.** Android's save dialog returns a
/// `content://` URI, which `std::fs::write` cannot open; it failed with an
/// unwritable-directory error that read as though the user had picked a bad
/// folder, including when they picked Drive. Those go through the
/// ContentResolver instead.
#[tauri::command]
pub async fn write_file(path: String, content: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "android")]
        if crate::android::documents::is_content_uri(&path) {
            return crate::android::documents::write_bytes(
                &path,
                None,
                Some(mime_for(&path)),
                content.as_bytes(),
            )
            .map(|_| ());
        }
        std::fs::write(&path, content).map_err(|e| format!("could not write {path}: {e}"))
    })
    .await
    .map_err(|e| format!("file write task panicked: {e}"))?
}

/// Write a file *into* a chosen directory (the Saved Chats bulk export).
///
/// Exists because a directory and a name cannot be joined into a path on
/// Android. The folder picker returns a **tree** URI, and appending
/// `"/name.jsonl"` to one — which is what the caller did, and what any
/// filesystem-shaped API invites — yields a string that is neither a valid
/// tree URI nor a valid document URI. A document has to be *created* inside
/// the tree through DocumentsContract, which is what
/// `android::documents::write_bytes` does when handed one.
///
/// Desktop keeps the plain join, so the caller stays platform-agnostic.
#[tauri::command]
pub async fn write_file_in_dir(dir: String, name: String, content: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "android")]
        if crate::android::documents::is_content_uri(&dir) {
            return crate::android::documents::write_bytes(
                &dir,
                Some(&name),
                Some(mime_for(&name)),
                content.as_bytes(),
            )
            .map(|_| ());
        }
        let dest = PathBuf::from(&dir).join(&name);
        std::fs::write(&dest, content)
            .map_err(|e| format!("could not write {}: {e}", dest.display()))
    })
    .await
    .map_err(|e| format!("file write task panicked: {e}"))?
}

/// A MIME type for a name or URI, by extension.
///
/// Android needs one to create a document, and the provider may correct the
/// extension to match it — so a wrong guess here renames the user's file.
/// `application/octet-stream` is the honest answer for anything unrecognized,
/// and providers leave the name alone for it.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn mime_for(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        // `.jsonl` maps to text/plain, not application/json, deliberately:
        // JSON Lines is not JSON (each line is its own document), and a
        // provider that trusts the MIME type rewrites the extension to
        // `.json` — which would silently rename every chat export.
        "jsonl" | "txt" | "md" | "markdown" | "log" | "chatml" => "text/plain",
        "json" => "application/json",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

/// A file attached to a chat, classified as UTF-8 text or binary (Round-2 item 13).
#[derive(Debug, Clone, Serialize)]
pub struct FileAttachment {
    pub name: String,
    /// `"text"` or `"binary"`.
    pub kind: String,
    /// Text content for `text`; a `data:<mime>;base64,…` URL for `binary`.
    pub content: String,
    pub mime: Option<String>,
}

/// Read a dropped file for attachment to ANY provider (Round-2 item 13): UTF-8
/// files come back as text; anything else as a base64 data URL. Binaries are no
/// longer rejected. Capped (default 25 MB — large enough for a typical photo)
/// so we don't inline huge payloads.
#[tauri::command]
pub async fn read_file_any(
    path: String,
    max_bytes: Option<usize>,
) -> Result<FileAttachment, String> {
    tokio::task::spawn_blocking(move || {
        let cap = max_bytes.unwrap_or(25 * 1024 * 1024);
        let name = std::path::Path::new(&path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&path)
            .to_string();
        let meta = std::fs::metadata(&path).map_err(|e| format!("could not open file: {e}"))?;
        if meta.len() as usize > cap {
            return Err(format!(
                "File is too large to attach (> {} KB).",
                cap / 1024
            ));
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("could not read file: {e}"))?;
        read_file_any_from_bytes(bytes, &name)
    })
    .await
    .map_err(|e| format!("file read task panicked: {e}"))?
}

/// Pure half of `read_file_any`'s classification (kept small and blocking-free
/// so the wrapping `spawn_blocking` closure stays obvious).
fn read_file_any_from_bytes(bytes: Vec<u8>, name: &str) -> Result<FileAttachment, String> {
    match String::from_utf8(bytes) {
        Ok(text) => Ok(FileAttachment {
            name: name.to_string(),
            kind: "text".into(),
            content: text,
            mime: Some("text/plain".into()),
        }),
        Err(e) => {
            use base64::Engine;
            let bytes = e.into_bytes();
            let ext = std::path::Path::new(name)
                .extension()
                .and_then(|x| x.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let mime = match ext.as_str() {
                "png" => "image/png",
                "jpg" | "jpeg" => "image/jpeg",
                "gif" => "image/gif",
                "webp" => "image/webp",
                "pdf" => "application/pdf",
                _ => "application/octet-stream",
            };
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            Ok(FileAttachment {
                name: name.to_string(),
                kind: "binary".into(),
                content: format!("data:{mime};base64,{b64}"),
                mime: Some(mime.to_string()),
            })
        }
    }
}

/// Upper bound for [`copy_file_into_chat_folder`]: big enough for any real
/// document/photo/recording someone attaches, small enough that a
/// pathological pick can't spend minutes duplicating gigabytes into the
/// chat folder while the user waits.
const COPY_INTO_CHAT_FOLDER_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// Copy a file into a chat session's own working directory, so the model's
/// own file tools can actually open it — real, observed bug fix: a file
/// attached in thought-partner (chat-only) mode that can't be inlined as text
/// (a `.docx`, `.pdf`, etc.) used to just get a "contents not inlined"
/// placeholder with no real path, so the model would try — and always fail —
/// to locate it on disk (outside the chat's own folder, which chat mode's
/// tool-use is scoped to). Copying the real file in means the model's own
/// document-reading tools (whatever extension provides them) can genuinely
/// open it, since it's now inside the one folder chat mode permits.
///
/// Deduplicates against an existing file of the same name in `cwd` (`report
/// (2).docx`, etc.) rather than silently overwriting — the source file is
/// untouched either way (`fs::copy`, not a move). Returns the copied file's
/// own name (not the full path — the model only ever needs the relative
/// name, since it already believes `cwd` to be "here").
///
/// Async + `spawn_blocking` (same pattern as `read_file_any`): a sync
/// command runs on the main thread, and an unbounded copy of a large
/// attachment froze the UI. Capped at [`COPY_INTO_CHAT_FOLDER_MAX_BYTES`].
#[tauri::command]
pub async fn copy_file_into_chat_folder(
    source_path: String,
    cwd: String,
) -> Result<String, String> {
    tokio::task::spawn_blocking(move || copy_file_into_chat_folder_blocking(&source_path, &cwd))
        .await
        .map_err(|e| format!("file copy task panicked: {e}"))?
}

/// Blocking half of [`copy_file_into_chat_folder`], split out so the
/// `spawn_blocking` wrapper stays trivial and the logic stays unit-testable
/// without a runtime.
fn copy_file_into_chat_folder_blocking(source_path: &str, cwd: &str) -> Result<String, String> {
    let source = PathBuf::from(source_path);
    let file_name = source
        .file_name()
        .ok_or_else(|| format!("'{source_path}' has no file name"))?;
    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = source.extension().map(|e| e.to_string_lossy().to_string());

    let meta =
        std::fs::metadata(&source).map_err(|e| format!("could not open {source_path}: {e}"))?;
    if meta.len() > COPY_INTO_CHAT_FOLDER_MAX_BYTES {
        return Err(format!(
            "File is too large to attach (> {} MB).",
            COPY_INTO_CHAT_FOLDER_MAX_BYTES / (1024 * 1024)
        ));
    }

    let dest_dir = PathBuf::from(cwd);
    std::fs::create_dir_all(&dest_dir)
        .map_err(|e| format!("could not create working directory {cwd}: {e}"))?;

    let mut dest = dest_dir.join(file_name);
    let mut n = 2;
    while dest.exists() {
        let candidate_name = match &ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        dest = dest_dir.join(candidate_name);
        n += 1;
    }

    std::fs::copy(&source, &dest)
        .map_err(|e| format!("could not copy {source_path} into the chat folder: {e}"))?;

    Ok(dest
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| file_name.to_string_lossy().to_string()))
}

/// Metadata about a dropped path (file vs. folder) for composer chips.
#[derive(Debug, Clone, Serialize)]
pub struct PathInfo {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub exists: bool,
}

/// Inspect dropped paths so the composer can show file/folder chips.
/// Async + `spawn_blocking`: each entry is a disk `metadata` call, and a
/// sync command runs on the main thread.
#[tauri::command]
pub async fn inspect_paths(paths: Vec<String>) -> Result<Vec<PathInfo>, String> {
    tokio::task::spawn_blocking(move || {
        paths
            .into_iter()
            .map(|p| {
                let path = PathBuf::from(&p);
                let meta = std::fs::metadata(&path);
                PathInfo {
                    name: path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| p.clone()),
                    is_dir: meta.as_ref().map(|m| m.is_dir()).unwrap_or(false),
                    exists: meta.is_ok(),
                    path: p,
                }
            })
            .collect::<Vec<PathInfo>>()
    })
    .await
    .map_err(|e| format!("path inspection task panicked: {e}"))
}

/// Open a file/folder with the OS default handler (artifacts "Open").
/// On Android, shares the file temporarily via FileProvider with `ACTION_VIEW`.
#[tauri::command]
pub async fn open_path(app: AppHandle, path: String) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        let _ = app;
        return tokio::task::spawn_blocking(move || {
            crate::android::share::open_file(&path, Some(mime_for(&path)))
        })
        .await
        .map_err(|e| format!("open file task panicked: {e}"))?;
    }
    #[cfg(not(target_os = "android"))]
    {
        use tauri_plugin_opener::OpenerExt;
        app.opener()
            .open_path(&path, None::<&str>)
            .map_err(|e| format!("could not open {path}: {e}"))
    }
}

/// Share a local file through the system share sheet (Android).
#[tauri::command]
pub async fn share_file(path: String) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        return tokio::task::spawn_blocking(move || {
            crate::android::share::share_file(&path, Some(mime_for(&path)))
        })
        .await
        .map_err(|e| format!("share file task panicked: {e}"))?;
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = path;
        Err("System file share sheet is available on Android.".to_string())
    }
}

/// Share plain text (e.g., an assistant reply) through the system share sheet.
#[tauri::command]
pub async fn share_text(text: String, title: Option<String>) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        return tokio::task::spawn_blocking(move || {
            crate::android::share::share_text(&text, title.as_deref())
        })
        .await
        .map_err(|e| format!("share text task panicked: {e}"))?;
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (text, title);
        Err("System share sheet is available on Android.".to_string())
    }
}

/// Capture a photo using the device camera (Android).
#[tauri::command]
pub async fn capture_photo() -> Result<Option<String>, String> {
    #[cfg(target_os = "android")]
    {
        return tokio::task::spawn_blocking(crate::android::media::capture_photo)
            .await
            .map_err(|e| format!("camera task panicked: {e}"))?;
    }
    #[cfg(not(target_os = "android"))]
    Ok(None)
}

/// Pick one or more images via the Android Photo Picker.
#[tauri::command]
pub async fn pick_media() -> Result<Vec<String>, String> {
    #[cfg(target_os = "android")]
    {
        return tokio::task::spawn_blocking(crate::android::media::pick_media)
            .await
            .map_err(|e| format!("photo picker task panicked: {e}"))?;
    }
    #[cfg(not(target_os = "android"))]
    Ok(Vec::new())
}

/// Launch system voice dictation and return recognized text (Android).
#[tauri::command]
pub async fn start_voice_input() -> Result<Option<String>, String> {
    #[cfg(target_os = "android")]
    {
        return tokio::task::spawn_blocking(crate::android::media::start_voice_input)
            .await
            .map_err(|e| format!("voice input task panicked: {e}"))?;
    }
    #[cfg(not(target_os = "android"))]
    Ok(None)
}

/// Speak text aloud using the device Text-to-Speech engine (Android).
#[tauri::command]
pub async fn speak_text(text: String) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        return tokio::task::spawn_blocking(move || crate::android::media::speak_text(&text))
            .await
            .map_err(|e| format!("speech task panicked: {e}"))?;
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = text;
        Ok(())
    }
}

/// Stop any active Text-to-Speech utterance (Android).
#[tauri::command]
pub async fn stop_speaking() -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        return tokio::task::spawn_blocking(crate::android::media::stop_speaking)
            .await
            .map_err(|e| format!("stop speech task panicked: {e}"))?;
    }
    #[cfg(not(target_os = "android"))]
    Ok(())
}

/// Pack a directory into a Stored ZIP and let the user save it out via dialog.
#[tauri::command]
pub async fn download_directory_zip(app: AppHandle, path: String) -> Result<bool, String> {
    use tauri::Manager;

    let source_dir = PathBuf::from(&path);
    let raw_name = source_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "folder".to_string());
    let safe_base: String = raw_name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let zip_name = format!("{}.zip", safe_base.trim().trim_matches('.'));
    let stage_dir = app
        .path()
        .app_cache_dir()
        .map_err(|e| format!("no cache directory to stage the ZIP in: {e}"))?
        .join("exports");
    let staged = stage_dir.join(format!("{zip_name}.{}", std::process::id()));

    {
        let staged_clone = staged.clone();
        let src_clone = source_dir.clone();
        let root_prefix = safe_base.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let mut zip = crate::zip_writer::ZipBuilder::new();
            zip.add_directory_recursive(&src_clone, &root_prefix, 256 * 1024 * 1024)?;
            zip.write_to_file(&staged_clone)?;
            Ok(())
        })
        .await
        .map_err(|e| format!("directory archive task panicked: {e}"))??;
    }

    let outcome = save_copy_via_dialog(&app, staged.clone(), zip_name).await;
    if let Err(e) = std::fs::remove_file(&staged) {
        tracing::warn!("could not remove staged ZIP {}: {e}", staged.display());
    }
    outcome
}

/// Open an `http(s)` link with the OS default browser (markdown links in chat).
///
/// Separate from `open_path`, which cannot do this on Android: the opener
/// plugin's mobile `open_path` sends its target as a bare JSON string, while
/// the Kotlin side parses an object (`{url, with}`). Every call rejected before
/// reaching an Intent, so links in chat did nothing at all. Its `open_url`
/// builds that object correctly, and is the right entry point for a URL on
/// every platform anyway.
#[tauri::command]
pub fn open_url(app: AppHandle, url: String) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    // Web links only. `open_url` hands anything with a scheme to the system,
    // and a markdown link is attacker-influenced text — a model can be talked
    // into emitting one. `file://`, `intent://` and friends are not things a
    // link in a chat message should be able to launch.
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(format!("refusing to open {url}: only http and https links"));
    }
    app.opener()
        .open_url(&url, None::<&str>)
        .map_err(|e| format!("could not open {url}: {e}"))
}

/// Reveal a file in its containing folder (artifacts "Show in Folder").
#[tauri::command]
pub fn reveal_path(app: AppHandle, path: String) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .reveal_item_in_dir(&path)
        .map_err(|e| format!("could not reveal {path}: {e}"))
}

/// Save a copy of an artifact wherever the user chooses ("Download").
///
/// This exists for Android, where the chat folder lives inside the app's
/// private data directory: `open_path` / `reveal_path` are useless there
/// because no other app — including the system Files app — can see into it,
/// so a file the model wrote would otherwise be trapped. The save dialog maps
/// to `ACTION_CREATE_DOCUMENT`, which hands back a `content://` URI the user
/// picked (typically Downloads), granting write access to that one document
/// without the app holding any storage permission.
///
/// Returns `Ok(false)` when the user dismissed the dialog — a cancel is a
/// normal outcome, not an error the UI should report.
#[tauri::command]
pub async fn download_file(app: AppHandle, path: String) -> Result<bool, String> {
    let source = PathBuf::from(&path);
    let name = source
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .ok_or_else(|| format!("{path} has no file name"))?;
    save_copy_via_dialog(&app, source, name).await
}

/// Save generated text wherever the user chooses — chat export on Android.
///
/// The same save-out path as `download_file`, so a transcript leaves the app
/// exactly the way an artifact does. Export used to go through the dialog
/// plugin plus `write_file`, a second route to the same ContentResolver that
/// had not been through the device testing `download_file` has (the Drive
/// zero-byte save above is the kind of thing that testing caught).
///
/// The text is staged in the app cache first because the copy is streamed
/// from a file, and removed afterwards whatever happened — a cancelled or
/// failed save must not leave transcripts accumulating in the cache.
#[tauri::command]
pub async fn download_text(app: AppHandle, name: String, content: String) -> Result<bool, String> {
    use tauri::Manager;

    // A bare file name only. It becomes a path under the cache directory, so a
    // separator or `..` would let the caller write somewhere else entirely.
    let plain = std::path::Path::new(&name)
        .file_name()
        .is_some_and(|n| n == name.as_str())
        && !name.contains(['/', '\\'])
        && name != "..";
    if !plain {
        return Err(format!("{name} is not a plain file name"));
    }

    let dir = app
        .path()
        .app_cache_dir()
        .map_err(|e| format!("no cache directory to stage the export in: {e}"))?
        .join("exports");
    let staged = dir.join(&name);
    {
        let (dir, staged) = (dir.clone(), staged.clone());
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&dir)
                .and_then(|_| std::fs::write(&staged, content))
                .map_err(|e| format!("could not stage the export: {e}"))
        })
        .await
        .map_err(|e| format!("export staging task panicked: {e}"))??;
    }

    let outcome = save_copy_via_dialog(&app, staged.clone(), name).await;
    if let Err(e) = std::fs::remove_file(&staged) {
        tracing::warn!("could not remove staged export {}: {e}", staged.display());
    }
    outcome
}

/// Ask where to save `name`, then copy `source` there. `Ok(false)` on cancel.
pub(crate) async fn save_copy_via_dialog(
    app: &AppHandle,
    source: PathBuf,
    name: String,
) -> Result<bool, String> {
    use tauri_plugin_dialog::DialogExt;

    // The dialog is callback-based on every platform; bridge it to async so
    // the command can await the choice and report the copy's outcome.
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_file_name(&name)
        .save_file(move |chosen| {
            let _ = tx.send(chosen);
        });
    let Some(target) = rx
        .await
        .map_err(|_| "the save dialog closed unexpectedly")?
    else {
        return Ok(false);
    };

    #[cfg(target_os = "android")]
    {
        // A `content://` URI is not a filesystem path, so it cannot be
        // `fs::copy`d — it goes through the ContentResolver.
        //
        // This used the fs plugin's `open`, which asks the provider for mode
        // `"wt"`. Several providers, Drive among them, accept that and then
        // commit nothing: the save reported success and left a zero-byte file.
        // `android::documents` opens `"w"` — truncation is meaningless on a
        // document ACTION_CREATE_DOCUMENT has just created — and returns the
        // byte count the provider actually took, so a short write becomes an
        // error the user sees rather than an empty file they find later.
        //
        // Streamed from the path rather than read into memory: an artifact can
        // be a large PDF, and the base64 bridge would hold it three times over.
        let len = std::fs::metadata(&source)
            .map_err(|e| format!("could not read {name}: {e}"))?
            .len();
        let uri = target.to_string();
        let source_path = source.to_string_lossy().into_owned();
        tokio::task::spawn_blocking(move || {
            crate::android::documents::write_from_file(
                &uri,
                None,
                Some(mime_for(&name)),
                &source_path,
                len,
            )
            .map(|_| ())
        })
        .await
        .map_err(|e| format!("file save task panicked: {e}"))??;
    }
    #[cfg(not(target_os = "android"))]
    {
        let dest = target
            .into_path()
            .map_err(|e| format!("could not resolve the chosen location: {e}"))?;
        std::fs::copy(&source, &dest).map_err(|e| format!("could not save {name}: {e}"))?;
    }

    Ok(true)
}

/// A single file (or, as of release-fixes-2, subfolder) found in a
/// `list_directory` scan (artifacts pane disk-scan).
#[derive(Debug, Clone, Serialize)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub size: u64,
    /// Unix-epoch seconds; `0` if the platform can't report `modified`.
    pub modified: u64,
    /// `true` for a direct subdirectory of the scanned folder. The Artifacts
    /// pane shows these as a distinct "open in Explorer" row, not a file
    /// card — Kitty doesn't traverse into them, just surfaces that they
    /// exist (release-fixes-2: "show subfolders in Artifacts — just a way
    /// to open them in explorer, no traversing them").
    pub is_dir: bool,
}

/// Cap on entries returned, so a huge/misused working directory can't send an
/// unbounded payload back to the frontend.
const LIST_DIRECTORY_MAX_ENTRIES: usize = 500;

/// List files and direct subdirectories in `path`, for the Artifacts pane's
/// disk-scan (Round-7 item 5; subfolders added in release-fixes-2) —
/// surfaces files (and folders) that landed in the chat folder without going
/// through a tracked tool call (e.g. dropped in via Explorer). Skips hidden
/// entries (dotfiles/dot-directories); does not recurse into
/// subdirectories — only their own name/path is reported, not their
/// contents. Returns at most `LIST_DIRECTORY_MAX_ENTRIES` combined, newest
/// files first, with subdirectories always sorted after files (`is_dir` is a
/// coarser sort key than `modified`, so subfolders don't jostle position in
/// the list as their contents change).
#[tauri::command]
pub async fn list_directory(path: String) -> Result<Vec<FileEntry>, String> {
    tokio::task::spawn_blocking(move || {
        let dir = PathBuf::from(&path);
        let entries =
            std::fs::read_dir(&dir).map_err(|e| format!("could not list directory {path}: {e}"))?;

        let mut files: Vec<FileEntry> = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    return None;
                }
                let meta = entry.metadata().ok()?;
                if !meta.is_file() && !meta.is_dir() {
                    return None; // symlinks/special files — not modeled here
                }
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                Some(FileEntry {
                    name,
                    path: entry.path().to_string_lossy().to_string(),
                    size: meta.len(),
                    modified,
                    is_dir: meta.is_dir(),
                })
            })
            .collect();

        files.sort_by_key(|f| (f.is_dir, std::cmp::Reverse(f.modified)));
        files.truncate(LIST_DIRECTORY_MAX_ENTRIES);
        Ok(files)
    })
    .await
    .map_err(|e| format!("directory list task panicked: {e}"))?
}

/// One top-level entry of an `outputs` folder, with a signature that changes
/// whenever anything inside it changes. Unlike [`FileEntry`] (the flat listing
/// the drawer shows), `size` and `modified` aggregate over the entry's whole
/// subtree: an edit to a file nested in a subfolder still moves its top-level
/// entry's signature, so the turn before/after diff sees it. `modified` is
/// Unix-epoch **milliseconds** — sub-second, so rewriting a file within the same
/// second is still a change. Only used to diff a turn's outputs, never displayed.
#[derive(Debug, Clone, Serialize)]
pub struct OutputSnapshotEntry {
    pub name: String,
    pub path: String,
    /// Total size of the entry: a file's own length, or the sum of every
    /// descendant file's length for a folder.
    pub size: u64,
    /// Latest modification among the entry and all its descendants, epoch ms.
    pub modified: u64,
    pub is_dir: bool,
}

/// Epoch milliseconds of a metadata's mtime; `0` when the platform can't report it.
fn modified_millis(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Aggregate `(total file size, latest mtime millis)` over `path` and everything
/// under it. Symlinks are skipped (no cycles, no escaping the folder) and so are
/// dotfiles and anything unreadable; a file contributes its own length and mtime.
fn aggregate_outputs(path: &Path) -> (u64, u64) {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return (0, 0),
    };
    if meta.file_type().is_symlink() {
        return (0, 0);
    }
    if meta.is_file() {
        return (meta.len(), modified_millis(&meta));
    }
    if !meta.is_dir() {
        return (0, 0);
    }
    let mut size = 0u64;
    let mut modified = modified_millis(&meta);
    let entries = match std::fs::read_dir(path) {
        Ok(e) => e,
        Err(_) => return (size, modified),
    };
    for entry in entries.filter_map(|e| e.ok()) {
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let (s, m) = aggregate_outputs(&entry.path());
        size = size.saturating_add(s);
        modified = modified.max(m);
    }
    (size, modified)
}

/// Snapshot the top-level entries of an `outputs` folder for change detection:
/// one [`OutputSnapshotEntry`] per entry, each carrying a whole-subtree signature
/// (see the struct). A turn takes one before it starts and one when it ends; the
/// diff of the two is what the turn made or changed. Reads the folder recursively
/// (unlike `list_directory`), so it is only called at turn boundaries, not on the
/// drawer's poll. A missing folder is an error the caller treats as "empty".
#[tauri::command]
pub async fn outputs_snapshot(path: String) -> Result<Vec<OutputSnapshotEntry>, String> {
    tokio::task::spawn_blocking(move || {
        let dir = PathBuf::from(&path);
        let entries =
            std::fs::read_dir(&dir).map_err(|e| format!("could not list directory {path}: {e}"))?;
        let out: Vec<OutputSnapshotEntry> = entries
            .filter_map(|e| e.ok())
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    return None;
                }
                let p = entry.path();
                let meta = std::fs::symlink_metadata(&p).ok()?;
                if meta.file_type().is_symlink() || (!meta.is_file() && !meta.is_dir()) {
                    return None;
                }
                let (size, modified) = aggregate_outputs(&p);
                Some(OutputSnapshotEntry {
                    path: p.to_string_lossy().to_string(),
                    name,
                    size,
                    modified,
                    is_dir: meta.is_dir(),
                })
            })
            .collect();
        Ok(out)
    })
    .await
    .map_err(|e| format!("outputs snapshot task panicked: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_subdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kitty_test_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copies_file_into_cwd_and_returns_its_name() {
        let src_dir = temp_subdir("copy_src");
        let cwd_dir = temp_subdir("copy_cwd");
        let src_file = src_dir.join("report.docx");
        std::fs::write(&src_file, b"fake docx bytes").unwrap();

        let name = copy_file_into_chat_folder_blocking(
            &src_file.to_string_lossy(),
            &cwd_dir.to_string_lossy(),
        )
        .unwrap();

        assert_eq!(name, "report.docx");
        assert!(cwd_dir.join("report.docx").exists());
        assert_eq!(
            std::fs::read(cwd_dir.join("report.docx")).unwrap(),
            b"fake docx bytes"
        );
        // Source untouched — a copy, not a move.
        assert!(src_file.exists());
    }

    #[test]
    fn dedupes_against_an_existing_file_of_the_same_name() {
        let src_dir = temp_subdir("dedupe_src");
        let cwd_dir = temp_subdir("dedupe_cwd");
        let src_file = src_dir.join("notes.pdf");
        std::fs::write(&src_file, b"first").unwrap();
        std::fs::write(cwd_dir.join("notes.pdf"), b"already here").unwrap();

        let name = copy_file_into_chat_folder_blocking(
            &src_file.to_string_lossy(),
            &cwd_dir.to_string_lossy(),
        )
        .unwrap();

        assert_eq!(name, "notes (2).pdf");
        // The pre-existing file is untouched, not overwritten.
        assert_eq!(
            std::fs::read(cwd_dir.join("notes.pdf")).unwrap(),
            b"already here"
        );
        assert_eq!(
            std::fs::read(cwd_dir.join("notes (2).pdf")).unwrap(),
            b"first"
        );
    }

    #[test]
    fn creates_the_working_directory_if_missing() {
        let src_dir = temp_subdir("mkdir_src");
        let cwd_dir = temp_subdir("mkdir_cwd").join("not_yet_created");
        let src_file = src_dir.join("a.txt");
        std::fs::write(&src_file, b"x").unwrap();

        let name = copy_file_into_chat_folder_blocking(
            &src_file.to_string_lossy(),
            &cwd_dir.to_string_lossy(),
        )
        .unwrap();

        assert_eq!(name, "a.txt");
        assert!(cwd_dir.join("a.txt").exists());
    }

    #[test]
    fn errors_when_the_source_file_does_not_exist() {
        let cwd_dir = temp_subdir("missing_src_cwd");
        let result = copy_file_into_chat_folder_blocking(
            "C:/definitely/does/not/exist.docx",
            &cwd_dir.to_string_lossy(),
        );
        assert!(result.is_err());
    }

    /// Regression (815bugs #8): an oversized attachment must be refused with
    /// a user-safe error *before* any copying happens — a sync command used
    /// to run an unbounded copy on the main thread.
    #[test]
    fn rejects_a_source_over_the_size_cap_without_copying() {
        let src_dir = temp_subdir("cap_src");
        let cwd_dir = temp_subdir("cap_cwd");
        let src_file = src_dir.join("huge.bin");
        {
            let f = std::fs::File::create(&src_file).unwrap();
            // Sparse extension: no real bytes are written, but metadata
            // reports the full length — exactly what the cap check reads.
            f.set_len(COPY_INTO_CHAT_FOLDER_MAX_BYTES + 1).unwrap();
        }

        let err = copy_file_into_chat_folder_blocking(
            &src_file.to_string_lossy(),
            &cwd_dir.to_string_lossy(),
        )
        .unwrap_err();

        assert!(err.contains("too large"), "unexpected error: {err}");
        assert!(
            std::fs::read_dir(&cwd_dir).unwrap().next().is_none(),
            "nothing may be copied into the chat folder"
        );
    }

    /// A folder's signature must move when a file *inside* it is edited — the
    /// flat `list_directory` mtime/size would not, which is exactly the nested
    /// edit the outputs diff used to miss.
    #[test]
    fn a_nested_edit_changes_the_top_level_folder_signature() {
        let root = temp_subdir("snap_nested");
        let folder = root.join("pdfs");
        std::fs::create_dir_all(folder.join("2024")).unwrap();
        let nested = folder.join("2024").join("a.pdf");
        std::fs::write(&nested, b"first").unwrap();

        let (size_before, mtime_before) = aggregate_outputs(&folder);
        assert_eq!(size_before, 5);

        // Rewrite the nested file with different bytes; the folder's own mtime
        // need not move, but the aggregate must.
        std::fs::write(&nested, b"second version").unwrap();
        let (size_after, mtime_after) = aggregate_outputs(&folder);
        assert_eq!(size_after, 14);
        assert!(
            size_after != size_before || mtime_after != mtime_before,
            "a nested edit must change the folder's signature"
        );
    }

    /// The signature aggregates every descendant, and a brand-new nested file
    /// counts too.
    #[test]
    fn a_new_nested_file_changes_the_folder_signature() {
        let root = temp_subdir("snap_new");
        let folder = root.join("reports");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.md"), b"one").unwrap();
        let before = aggregate_outputs(&folder);

        std::fs::write(folder.join("b.md"), b"two").unwrap();
        let after = aggregate_outputs(&folder);
        assert_eq!(after.0, before.0 + 3);
        assert!(after.1 >= before.1);
    }

    /// A top-level file's signature is just its own size and mtime, and the
    /// mtime is millisecond-resolution (not whole seconds).
    #[test]
    fn a_file_signature_is_its_own_size_and_millisecond_mtime() {
        let root = temp_subdir("snap_file");
        let file = root.join("report.docx");
        std::fs::write(&file, b"hello").unwrap();
        let (size, mtime) = aggregate_outputs(&file);
        assert_eq!(size, 5);
        let meta = std::fs::metadata(&file).unwrap();
        let expect = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert_eq!(mtime, expect);
        // Epoch millis for any recent date far exceed a whole-seconds value.
        assert!(mtime > 1_000_000_000_000);
    }
}

/// The single directory tree the bundled MCP tool plugins are able to reach.
///
/// `kitty-tools` enforces its own path boundary
/// (`plugins/kitty-doc/src/paths.rs::path_within_allowed`) independently of
/// BigTiny's per-session sandbox. This mirrors the *baseline* of that crate's
/// resolution order, so a file this function calls reachable really is:
///
/// - **Android** — `KITTY_PLUGIN_HOME`, which `lifecycle::bigtiny_env` sets to
///   the app-private data directory. Nothing outside it is readable by a tool,
///   and that is essentially everything a user can pick: the document picker
///   hands back paths under `/storage/emulated/0/…` or a content-provider
///   cache, none of which live under the app's own data directory.
/// - **Desktop** — the user's home directory (`%USERPROFILE%` / `$HOME`). Most
///   attachments already qualify; a file on another volume does not, and gets
///   staged into the chat folder instead.
///
/// **This is deliberately a lower bound, not the whole grant set.** The tools'
/// real allowed set is home *plus* temp, the daemon's data root and the
/// session's own grants (`mcp::kitty_grants`), which this process cannot see —
/// they are composed daemon-side and some of them are per-session. Erring
/// narrow is the safe direction: the cost of calling a reachable file
/// unreachable is one needless copy into the chat folder, whereas the reverse
/// hands the model a path it cannot open.
///
/// It used to err the *other* way. `kitty-tools` treated `KITTY_PLUGIN_HOME`
/// as its authorization boundary, and the daemon scopes that per app — so the
/// tools' real wall was a narrow `apps/<id>/plugin-home` while this function,
/// reading Kitty's own environment where the variable is unset, answered with
/// the entire user profile. Every attachment under the home directory was
/// therefore passed through unstaged to a tool that would refuse to open it.
fn tools_reachable_root() -> Option<PathBuf> {
    // Kept as a literal rather than importing the plugin crate's own
    // `PLUGIN_HOME_ENV`: `kitty-tools` is a bundled sidecar, not a dependency
    // of this binary. `lifecycle::bigtiny_env` writes the same literal.
    for key in ["KITTY_PLUGIN_HOME", "USERPROFILE", "HOME"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                return Some(PathBuf::from(v));
            }
        }
    }
    dirs::home_dir()
}

/// Case-insensitively (on Windows) "is `candidate` inside `base`". Deliberately
/// the same shape as `kitty-tools`' own check, including the trailing separator
/// so a sibling directory cannot alias its neighbour.
fn within_root(base: &std::path::Path, candidate: &std::path::Path) -> bool {
    let norm = |p: &std::path::Path| {
        let s = p.to_string_lossy().replace('\\', "/");
        // Strip Windows' verbatim prefix. `canonicalize` emits `//?/C:/…`, and
        // it only succeeds for a path that exists — so comparing a canonical
        // root against a not-yet-canonicalizable candidate compared `//?/c:/…`
        // with `c:/…` and answered "outside" for a path that was plainly
        // inside. Harmless in direction (it stages a needless copy) but wrong,
        // and it made the containment test unassertable.
        let s = s.strip_prefix("//?/").unwrap_or(&s).to_string();
        let s = s.trim_end_matches('/').to_string();
        if cfg!(windows) {
            s.to_lowercase()
        } else {
            s
        }
    };
    // Canonicalize where possible so a symlinked or 8.3-shortened path is
    // judged by where it actually lands, matching the plugin-side check. A
    // file that does not exist yet is judged by its folder.
    let real = |p: &std::path::Path| {
        std::fs::canonicalize(p)
            .or_else(|e| match (p.parent(), p.file_name()) {
                (Some(dir), Some(name)) => std::fs::canonicalize(dir).map(|d| d.join(name)),
                _ => Err(e),
            })
            .unwrap_or_else(|_| p.to_path_buf())
    };
    let base_s = norm(&real(base));
    let cand_s = norm(&real(candidate));
    cand_s == base_s || cand_s.starts_with(&format!("{base_s}/"))
}

/// True when a tool could open this path as-is.
fn reachable_by_tools(path: &str) -> bool {
    // A `content://` URI is not a path on any platform, so no containment test
    // applies and no tool can open it. Answering `false` here rather than only
    // inside the Android branch keeps the two in agreement: if the
    // ContentResolver hop ever fails, the fallback is "unreachable", not
    // "inside the root because the string happened not to start with C:\".
    if is_content_uri(path) {
        return false;
    }
    match tools_reachable_root() {
        // No resolvable root means no boundary to be inside of. Fail closed —
        // staging a copy is always safe, whereas handing over an unreachable
        // path is the bug this exists to fix.
        None => false,
        Some(root) => within_root(&root, std::path::Path::new(path)),
    }
}

/// True for a path that is really an Android `content://` URI rather than a
/// filesystem path.
///
/// Lives here rather than beside the Kotlin boundary in `android::attachments`
/// because that whole module is `#[cfg(target_os = "android")]` — the one
/// piece of pure logic in this fix would then be untestable in the desktop
/// build, which is the only build the test suite runs in.
///
/// Compared case-insensitively: `Uri.parse` treats the scheme that way, so a
/// provider handing back `Content://` must not silently fall through to the
/// filesystem branch, where there is no file to find.
fn is_content_uri(path: &str) -> bool {
    path.len() > "content://".len() && path[.."content://".len()].eq_ignore_ascii_case("content://")
}

/// One attached path as the model should be told about it.
#[derive(Debug, Clone, Serialize)]
pub struct StagedAttachment {
    /// Where the file was originally picked from.
    pub original_path: String,
    /// The path to hand the model — the original when a tool can already open
    /// it, otherwise the copy inside the session's working directory.
    pub path: String,
    /// Basename of `path`.
    pub name: String,
    /// True when a copy was made (the UI says so on the chip).
    pub staged: bool,
}

/// Stage one attached path. Split from the command so the per-path decision
/// is a single expression rather than a closure inside a `map` inside a
/// `spawn_blocking`.
fn stage_one(path: String, cwd: &str) -> StagedAttachment {
    let original_path = path.clone();
    let basename = |s: &str| {
        std::path::Path::new(s)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| s.to_string())
    };
    let passthrough = |p: String| StagedAttachment {
        name: basename(&p),
        path: p,
        original_path: original_path.clone(),
        staged: false,
    };

    // Android's document picker hands back a `content://` URI, which is not a
    // path at all — there is no file to stat, copy, or hand to a tool, and its
    // last segment is the provider's internal document id rather than a name.
    // Only the ContentResolver can answer either question, so this goes out to
    // Kotlin. See `android::attachments`.
    #[cfg(target_os = "android")]
    if is_content_uri(&path) {
        return match crate::android::attachments::copy_into(&path, cwd) {
            Ok(copied) => StagedAttachment {
                original_path,
                path: copied.path,
                name: copied.name,
                staged: true,
            },
            Err(e) => {
                tracing::warn!("could not stage content-uri attachment: {e}");
                passthrough(path)
            }
        };
    }

    if reachable_by_tools(&path) {
        return passthrough(path);
    }
    match copy_file_into_chat_folder_blocking(&path, cwd) {
        Ok(name) => {
            let dest = std::path::Path::new(cwd).join(&name);
            StagedAttachment {
                original_path,
                path: dest.to_string_lossy().to_string(),
                name,
                staged: true,
            }
        }
        // Best-effort: a failed copy leaves the original path in place. The
        // model may still fail to open it, but that is no worse than the
        // behaviour this replaces, and it beats dropping the attachment on the
        // floor.
        Err(e) => {
            tracing::warn!("could not stage attachment {path}: {e}");
            passthrough(path)
        }
    }
}

/// Make user-attached files actually openable by the model's file tools.
///
/// Real, observed bug: attaching a document on Android and asking about it got
/// "I can't find that file", after the model tried `lean_analyze_workspace`
/// several times looking for it. There are two separate causes, and fixing
/// either alone leaves the feature broken:
///
/// 1. **The path is not a path.** Android's document picker returns a
///    `content://` URI. Nothing in Rust can open one, and the model has no
///    tool that can either — its own reasoning trace named the problem
///    exactly: "I don't have a tool to resolve content:// URIs". The URI's
///    last segment is the provider's document id, so it is not a usable name
///    either. `android::attachments` resolves both through the
///    ContentResolver.
/// 2. **The reachable root is narrower than the daemon's sandbox.** BigTiny
///    was never the obstacle: `routes::chat` unions `attached_paths` into the
///    session metadata and `sandbox::allowed_dirs_for_session` honours them.
///    `kitty-tools` enforces its *own* home-directory boundary, which on
///    Android is the app-private data directory — so even a real path from
///    outside it stays unreadable however the daemon is configured.
///
/// Rather than widen a security boundary to fix an ergonomics problem, bring
/// the file to the model: anything unreachable is copied into the session's
/// own working directory, which is inside the boundary by construction
/// (`session::chats_base_dir` falls back to the same app data directory on
/// Android). This is the mechanism `inlineFileAsAttachment` already uses for
/// providers with no file tools; this makes it apply to the tool-using path
/// too, which is where the bug was visible.
///
/// A file already inside the root is passed through untouched — no needless
/// copy of a 2 GB video the tools could have opened where it lay.
#[tauri::command]
pub async fn stage_attachments(
    paths: Vec<String>,
    cwd: String,
) -> Result<Vec<StagedAttachment>, String> {
    // `spawn_blocking` is not just for the copy: on Android the
    // ContentResolver call blocks on the main looper, and running it *from*
    // the main thread deadlocks the app with no error (see
    // `android::secrets`' warning).
    tokio::task::spawn_blocking(move || {
        paths
            .into_iter()
            .map(|p| stage_one(p, &cwd))
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| format!("attachment staging task panicked: {e}"))
}

#[cfg(test)]
mod staging_tests {
    use super::*;

    #[test]
    fn content_uris_are_recognised_and_real_paths_are_not() {
        // The bug this guards: a picked Android attachment arrives as a URI,
        // not a path, so the filesystem branch can never stage it and the
        // model is handed something no tool can open.
        assert!(is_content_uri(
            "content://com.android.providers.downloads.documents/document/msf%3A1000000123"
        ));
        assert!(is_content_uri("CONTENT://x/y"));

        assert!(!is_content_uri("/data/user/0/com.kitty.app/files/a.pdf"));
        assert!(!is_content_uri("/storage/emulated/0/Download/report.docx"));
        assert!(!is_content_uri("file:///storage/emulated/0/a.pdf"));
        // The scheme on its own names no document.
        assert!(!is_content_uri("content://"));
        assert!(!is_content_uri(""));
    }

    #[test]
    fn a_path_inside_the_root_is_recognised() {
        let dir = std::env::temp_dir().join("kitty-stage-test");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(within_root(&dir, &dir.join("a.txt")));
        assert!(within_root(&dir, &dir));
    }

    #[test]
    fn a_sibling_directory_cannot_alias_the_root() {
        // `…/kitty2` must not count as inside `…/kitty` — the trailing
        // separator is what stops the prefix match from being a string bug.
        let base = std::env::temp_dir().join("kitty");
        let sibling = std::env::temp_dir().join("kitty2").join("f.txt");
        assert!(!within_root(&base, &sibling));
    }

    #[test]
    fn an_unrelated_location_is_outside_the_root() {
        let base = std::env::temp_dir().join("kitty-root");
        assert!(!within_root(&base, std::path::Path::new("/etc/passwd")));
    }
}
