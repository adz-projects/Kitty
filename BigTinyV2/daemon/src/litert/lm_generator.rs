//! LiteRT-LM text generation through the runtime's C conversation API: the
//! local summarizer's engine (`super::summarizer`).
//!
//! **The same runtime as the embedder.** This binds the LiteRT-LM release the
//! engine already ships for EmbeddingGemma 2 (`litert-lm-embed.dll` on
//! Windows, `liblitert-lm.so` on Android; `super::lm_embedder`), opened at
//! run time with `libloading`. It replaced `litert-lm-rust`, whose bundled
//! runtime was too old to run current models (LFM3's convolution layers),
//! had no thinking switch and no constrained decoding. A missing library is
//! "summarizer unavailable", like a missing model.
//!
//! What it adds over the old binding, per call ([`GenOptions`]): turning a
//! hybrid model's thinking off, and decoding constrained to a JSON schema
//! (LiteRT-LM's llguidance provider), so a small model's reply is JSON by
//! construction.
//!
//! Not thread-safe by contract: an [`Engine`] lives on one thread (the
//! summarizer's actor), and each call runs on a fresh conversation.

use std::ffi::{c_char, c_int, c_void, CStr, CString};

const STATUS_OK: c_int = 0;
/// `LiteRtLmConstraintProviderType::kLlGuidance`.
const PROVIDER_LL_GUIDANCE: c_int = 1;
/// `LiteRtLmConstraintType::kJsonSchema`.
const CONSTRAINT_JSON_SCHEMA: c_int = 2;
/// `LogSeverity::kError`: the runtime is otherwise very chatty on stderr.
const LOG_ERROR: c_int = 4;

type Handle = *mut c_void;
type FnOut = unsafe extern "C" fn(*mut Handle) -> c_int;
type FnHandleOut = unsafe extern "C" fn(Handle, *mut Handle) -> c_int;
type FnSettingsCreate = unsafe extern "C" fn(
    *const c_char,
    *const c_char,
    *const c_char,
    *const c_char,
    *mut Handle,
) -> c_int;
type FnDelete = unsafe extern "C" fn(Handle);
type FnSetInt = unsafe extern "C" fn(Handle, c_int) -> c_int;
type FnSetBool = unsafe extern "C" fn(Handle, bool) -> c_int;
type FnSetHandle = unsafe extern "C" fn(Handle, Handle) -> c_int;
type FnSetStr = unsafe extern "C" fn(Handle, *const c_char) -> c_int;
type FnConvCreate = unsafe extern "C" fn(Handle, Handle, *mut Handle) -> c_int;
type FnSetConstraint = unsafe extern "C" fn(Handle, c_int, *const c_char) -> c_int;
type FnSend =
    unsafe extern "C" fn(Handle, *const c_char, *const c_char, Handle, *mut Handle) -> c_int;
type FnGetStr = unsafe extern "C" fn(Handle, *mut *const c_char) -> c_int;
type FnTokenize = unsafe extern "C" fn(Handle, *const c_char, *mut Handle) -> c_int;
type FnGetSize = unsafe extern "C" fn(Handle, *mut usize) -> c_int;
type FnLastError = unsafe extern "C" fn() -> *const c_char;
type FnSetLogLevel = unsafe extern "C" fn(c_int) -> c_int;

/// The C entry points, resolved once and valid while `_lib` lives.
struct Api {
    _lib: libloading::Library,
    settings_create: FnSettingsCreate,
    settings_delete: FnDelete,
    settings_set_max_num_tokens: FnSetInt,
    settings_set_gpu_wait_for_weight_uploads: FnSetBool,
    settings_set_cache_dir: FnSetStr,
    engine_create: FnHandleOut,
    engine_delete: FnDelete,
    session_config_create: FnOut,
    session_config_delete: FnDelete,
    session_config_set_max_output_tokens: FnSetInt,
    conv_config_create: FnOut,
    conv_config_delete: FnDelete,
    conv_config_set_session_config: FnSetHandle,
    conv_config_set_constrained: FnSetBool,
    conv_config_set_constraint_provider: FnSetInt,
    conv_config_set_thinking_config: FnSetHandle,
    thinking_config_create: FnOut,
    thinking_config_delete: FnDelete,
    thinking_config_set_enable: FnSetBool,
    conversation_create: FnConvCreate,
    conversation_delete: FnDelete,
    optional_args_create: FnOut,
    optional_args_delete: FnDelete,
    optional_args_set_constraint: FnSetConstraint,
    send_message: FnSend,
    json_response_delete: FnDelete,
    json_response_get_string: FnGetStr,
    tokenize: FnTokenize,
    tokenize_result_delete: FnDelete,
    tokenize_result_num_tokens: FnGetSize,
    last_error: FnLastError,
    set_min_log_level: FnSetLogLevel,
}

impl Api {
    fn load(path: &str) -> Result<Self, String> {
        // SAFETY: loading a library runs its initialisers. This is the
        // LiteRT-LM runtime shipped beside the engine, on a path the host
        // resolved: the same trust as linking it.
        let lib =
            unsafe { libloading::Library::new(path) }.map_err(|e| format!("load {path}: {e}"))?;
        macro_rules! sym {
            ($name:literal) => {
                // SAFETY: each type matches its prototype in LiteRT-LM's
                // `c/engine.h` (the Python package's `_ffi.py` declares the
                // same signatures).
                *unsafe { lib.get($name) }.map_err(|e| {
                    format!(
                        "{}: {e}",
                        String::from_utf8_lossy(&$name[..$name.len() - 1])
                    )
                })?
            };
        }
        Ok(Self {
            settings_create: sym!(b"litert_lm_engine_settings_create\0"),
            settings_delete: sym!(b"litert_lm_engine_settings_delete\0"),
            settings_set_max_num_tokens: sym!(b"litert_lm_engine_settings_set_max_num_tokens\0"),
            settings_set_gpu_wait_for_weight_uploads: sym!(
                b"litert_lm_engine_settings_set_gpu_wait_for_weight_uploads\0"
            ),
            settings_set_cache_dir: sym!(b"litert_lm_engine_settings_set_cache_dir\0"),
            engine_create: sym!(b"litert_lm_engine_create\0"),
            engine_delete: sym!(b"litert_lm_engine_delete\0"),
            session_config_create: sym!(b"litert_lm_session_config_create\0"),
            session_config_delete: sym!(b"litert_lm_session_config_delete\0"),
            session_config_set_max_output_tokens: sym!(
                b"litert_lm_session_config_set_max_output_tokens\0"
            ),
            conv_config_create: sym!(b"litert_lm_conversation_config_create\0"),
            conv_config_delete: sym!(b"litert_lm_conversation_config_delete\0"),
            conv_config_set_session_config: sym!(
                b"litert_lm_conversation_config_set_session_config\0"
            ),
            conv_config_set_constrained: sym!(
                b"litert_lm_conversation_config_set_enable_constrained_decoding\0"
            ),
            conv_config_set_constraint_provider: sym!(
                b"litert_lm_conversation_config_set_constraint_provider\0"
            ),
            conv_config_set_thinking_config: sym!(
                b"litert_lm_conversation_config_set_thinking_config\0"
            ),
            thinking_config_create: sym!(b"litert_lm_thinking_config_create\0"),
            thinking_config_delete: sym!(b"litert_lm_thinking_config_delete\0"),
            thinking_config_set_enable: sym!(b"litert_lm_thinking_config_set_enable_thinking\0"),
            conversation_create: sym!(b"litert_lm_conversation_create\0"),
            conversation_delete: sym!(b"litert_lm_conversation_delete\0"),
            optional_args_create: sym!(b"litert_lm_conversation_optional_args_create\0"),
            optional_args_delete: sym!(b"litert_lm_conversation_optional_args_delete\0"),
            optional_args_set_constraint: sym!(
                b"litert_lm_conversation_optional_args_set_constraint\0"
            ),
            send_message: sym!(b"litert_lm_conversation_send_message\0"),
            json_response_delete: sym!(b"litert_lm_json_response_delete\0"),
            json_response_get_string: sym!(b"litert_lm_json_response_get_string\0"),
            tokenize: sym!(b"litert_lm_engine_tokenize\0"),
            tokenize_result_delete: sym!(b"litert_lm_tokenize_result_delete\0"),
            tokenize_result_num_tokens: sym!(b"litert_lm_tokenize_result_get_num_tokens\0"),
            last_error: sym!(b"litert_lm_get_last_error_message\0"),
            set_min_log_level: sym!(b"litert_lm_set_min_log_level\0"),
            _lib: lib,
        })
    }

    fn error(&self, what: &str, status: c_int) -> String {
        // SAFETY: a NUL-terminated string owned by the runtime, or null;
        // copied out at once.
        let msg = unsafe {
            let p = (self.last_error)();
            if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        format!("{what} failed (status {status}): {msg}")
    }

    fn check(&self, what: &str, status: c_int) -> Result<(), String> {
        if status == STATUS_OK {
            Ok(())
        } else {
            Err(self.error(what, status))
        }
    }
}

/// Frees a C handle on every exit path.
struct Owned<'a> {
    ptr: Handle,
    free: FnDelete,
    _api: std::marker::PhantomData<&'a Api>,
}

impl<'a> Owned<'a> {
    fn new(ptr: Handle, free: FnDelete) -> Self {
        Self {
            ptr,
            free,
            _api: std::marker::PhantomData,
        }
    }
}

impl Drop for Owned<'_> {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: created by this runtime, freed exactly once here.
            unsafe { (self.free)(self.ptr) };
        }
    }
}

fn cstr(s: &str) -> Result<CString, String> {
    CString::new(s).map_err(|_| "text contains a NUL byte".to_string())
}

/// What one generation call asks for.
#[derive(Debug, Clone, Default)]
pub struct GenOptions {
    /// Upper bound on the reply, in tokens.
    pub max_output_tokens: i32,
    /// `Some(false)` turns a hybrid model's thinking off; `None` leaves the
    /// model's default.
    pub thinking: Option<bool>,
    /// Constrain the reply to this JSON schema (llguidance).
    pub json_schema: Option<String>,
}

/// A loaded model.
pub struct Engine {
    api: Api,
    engine: Handle,
}

impl Engine {
    /// Load `model_path` on `backend` (`"gpu"` or `"cpu"`) with a context
    /// window of `max_num_tokens`.
    pub fn open(
        lib_path: &str,
        model_path: &str,
        backend: &str,
        max_num_tokens: Option<i32>,
        cache_dir: Option<&str>,
    ) -> Result<Self, String> {
        let api = Api::load(lib_path)?;
        // SAFETY: plain setter. Best effort: failing only means more logs.
        unsafe { (api.set_min_log_level)(LOG_ERROR) };
        let model = cstr(model_path)?;
        let backend_c = cstr(backend)?;
        let mut settings: Handle = std::ptr::null_mut();
        // SAFETY: valid strings; null vision/audio backends mean text only.
        let s = unsafe {
            (api.settings_create)(
                model.as_ptr(),
                backend_c.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                &mut settings,
            )
        };
        if s != STATUS_OK || settings.is_null() {
            return Err(api.error("engine settings", s));
        }
        let settings = Owned::new(settings, api.settings_delete);
        if let Some(n) = max_num_tokens {
            // SAFETY: setter on a live handle.
            api.check("max_num_tokens", unsafe {
                (api.settings_set_max_num_tokens)(settings.ptr, n)
            })?;
        }
        if backend == "gpu" {
            // SAFETY: setter on a live handle. Best effort.
            unsafe { (api.settings_set_gpu_wait_for_weight_uploads)(settings.ptr, true) };
        }
        if let Some(dir) = cache_dir.filter(|d| !d.is_empty()) {
            let dir = cstr(dir)?;
            // SAFETY: setter on a live handle; the runtime copies the string.
            unsafe { (api.settings_set_cache_dir)(settings.ptr, dir.as_ptr()) };
        }
        let mut engine: Handle = std::ptr::null_mut();
        // SAFETY: `settings` is live; the engine copies what it needs.
        let s = unsafe { (api.engine_create)(settings.ptr, &mut engine) };
        drop(settings);
        if s != STATUS_OK || engine.is_null() {
            return Err(api.error("engine", s));
        }
        Ok(Self { api, engine })
    }

    /// How many tokens `text` is, by the model's own tokenizer.
    pub fn count_tokens(&self, text: &str) -> Result<usize, String> {
        let api = &self.api;
        let t = cstr(text)?;
        let mut res: Handle = std::ptr::null_mut();
        // SAFETY: live engine, valid string, out-parameter.
        let s = unsafe { (api.tokenize)(self.engine, t.as_ptr(), &mut res) };
        if s != STATUS_OK || res.is_null() {
            return Err(api.error("tokenize", s));
        }
        let res = Owned::new(res, api.tokenize_result_delete);
        let mut n: usize = 0;
        // SAFETY: getter on a live handle.
        api.check("token count", unsafe {
            (api.tokenize_result_num_tokens)(res.ptr, &mut n)
        })?;
        Ok(n)
    }

    /// One user message in, the reply's text out, on a fresh conversation.
    pub fn generate(&self, prompt: &str, opts: &GenOptions) -> Result<String, String> {
        let api = &self.api;
        let mut ptr: Handle = std::ptr::null_mut();

        // SAFETY (this block): every call is a constructor with an
        // out-parameter or a setter on a handle created just above, each
        // freed by `Owned` on every path.
        let conv_config = unsafe {
            api.check("session config", (api.session_config_create)(&mut ptr))?;
            let session = Owned::new(ptr, api.session_config_delete);
            if opts.max_output_tokens > 0 {
                api.check(
                    "max_output_tokens",
                    (api.session_config_set_max_output_tokens)(session.ptr, opts.max_output_tokens),
                )?;
            }
            api.check("conversation config", (api.conv_config_create)(&mut ptr))?;
            let conv_config = Owned::new(ptr, api.conv_config_delete);
            api.check(
                "session config",
                (api.conv_config_set_session_config)(conv_config.ptr, session.ptr),
            )?;
            if opts.json_schema.is_some() {
                api.check(
                    "constrained decoding",
                    (api.conv_config_set_constrained)(conv_config.ptr, true),
                )?;
                api.check(
                    "constraint provider",
                    (api.conv_config_set_constraint_provider)(
                        conv_config.ptr,
                        PROVIDER_LL_GUIDANCE,
                    ),
                )?;
            }
            if let Some(enable) = opts.thinking {
                api.check("thinking config", (api.thinking_config_create)(&mut ptr))?;
                let thinking = Owned::new(ptr, api.thinking_config_delete);
                api.check(
                    "thinking",
                    (api.thinking_config_set_enable)(thinking.ptr, enable),
                )?;
                api.check(
                    "thinking config",
                    (api.conv_config_set_thinking_config)(conv_config.ptr, thinking.ptr),
                )?;
            }
            conv_config
        };

        let mut conv: Handle = std::ptr::null_mut();
        // SAFETY: live engine and config; out-parameter.
        let s = unsafe { (api.conversation_create)(self.engine, conv_config.ptr, &mut conv) };
        drop(conv_config);
        if s != STATUS_OK || conv.is_null() {
            return Err(api.error("conversation", s));
        }
        let conv = Owned::new(conv, api.conversation_delete);

        let mut args: Handle = std::ptr::null_mut();
        // SAFETY: constructor with an out-parameter.
        api.check("optional args", unsafe {
            (api.optional_args_create)(&mut args)
        })?;
        let args = Owned::new(args, api.optional_args_delete);
        let schema_c = opts.json_schema.as_deref().map(cstr).transpose()?;
        if let Some(schema) = &schema_c {
            // SAFETY: setter on a live handle; the runtime copies the schema.
            api.check("json schema", unsafe {
                (api.optional_args_set_constraint)(
                    args.ptr,
                    CONSTRAINT_JSON_SCHEMA,
                    schema.as_ptr(),
                )
            })?;
        }

        let message = cstr(&serde_json::json!({"role": "user", "content": prompt}).to_string())?;
        let context = cstr("{}")?;
        let mut resp: Handle = std::ptr::null_mut();
        // SAFETY: live conversation and args; valid strings; out-parameter.
        let s = unsafe {
            (api.send_message)(
                conv.ptr,
                message.as_ptr(),
                context.as_ptr(),
                args.ptr,
                &mut resp,
            )
        };
        if s != STATUS_OK || resp.is_null() {
            return Err(api.error("generate", s));
        }
        let resp = Owned::new(resp, api.json_response_delete);
        let mut text: *const c_char = std::ptr::null();
        // SAFETY: getter; the string is owned by `resp` and copied out
        // before `resp` drops.
        let json = unsafe {
            api.check(
                "response",
                (api.json_response_get_string)(resp.ptr, &mut text),
            )?;
            if text.is_null() {
                return Err("empty response".into());
            }
            CStr::from_ptr(text).to_string_lossy().into_owned()
        };
        drop(resp);
        drop(args);
        drop(conv);
        Ok(reply_text(&json))
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // SAFETY: created by this runtime, freed once, before the library.
        unsafe { (self.api.engine_delete)(self.engine) };
    }
}

/// The reply's text from a response message: `content` is a string or a
/// list of `{type, text}` parts. Thinking, when on, arrives in `channels` and
/// is left out.
pub fn reply_text(response_json: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(response_json) else {
        return String::new();
    };
    match v.get("content") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_text_reads_parts_and_skips_thinking() {
        let r = r#"{"role":"assistant","content":[{"type":"text","text":"{\"a\":"},{"type":"text","text":"1}"}],"channels":{"thought":"hmm"}}"#;
        assert_eq!(reply_text(r), r#"{"a":1}"#);
        assert_eq!(reply_text(r#"{"content":"plain"}"#), "plain");
        assert_eq!(reply_text("not json"), "");
    }

    /// Live: one constrained generation on each backend, timed. Set
    /// `KITTY_LITERT_LM_EMBED_LIB` and `KITTY_TEST_LITERTLM`; `--ignored`.
    #[test]
    #[ignore]
    fn live_constrained_generation_on_each_backend() {
        let (Ok(lib), Ok(model)) = (
            std::env::var("KITTY_LITERT_LM_EMBED_LIB"),
            std::env::var("KITTY_TEST_LITERTLM"),
        ) else {
            return;
        };
        let schema = serde_json::json!({"type":"object","properties":{
            "story":{"type":"string","maxLength":120},
            "names":{"type":"array","maxItems":3,"items":{"type":"string","maxLength":20}}},
            "required":["story","names"],"additionalProperties":false});
        let prompt = format!(
            "Write a 500-word story in `story` and list 15 character names in `names`. \
             Respond with JSON only, matching this schema:\n{schema}"
        );
        let opts = GenOptions {
            max_output_tokens: 400,
            thinking: Some(false),
            json_schema: Some(schema.to_string()),
        };
        for backend in ["gpu", "cpu"] {
            let t = std::time::Instant::now();
            match Engine::open(&lib, &model, backend, Some(32768), None) {
                Ok(e) => {
                    let load = t.elapsed();
                    let t = std::time::Instant::now();
                    let r = e.generate(&prompt, &opts);
                    eprintln!(
                        "{backend}: load {load:?}, generate {:?}: {r:?}",
                        t.elapsed()
                    );
                }
                Err(err) => eprintln!("{backend}: open failed: {err}"),
            }
        }
    }

    #[test]
    fn a_missing_library_is_an_error_not_a_panic() {
        assert!(Engine::open("no-such-litert-lm", "m.litertlm", "cpu", None, None).is_err());
    }
}
