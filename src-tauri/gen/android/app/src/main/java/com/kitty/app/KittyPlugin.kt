package com.kitty.app

import android.Manifest
import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.DocumentsContract
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.speech.RecognizerIntent
import android.speech.tts.TextToSpeech
import android.util.Base64
import android.webkit.MimeTypeMap
import android.webkit.WebView
import androidx.activity.result.ActivityResult
import androidx.core.content.FileProvider
import androidx.core.view.WindowInsetsControllerCompat
import androidx.work.Constraints
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.workDataOf
import app.tauri.annotation.ActivityCallback
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.Permission
import app.tauri.annotation.PermissionCallback
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Channel
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSArray
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.io.File
import java.util.Locale
import java.util.concurrent.TimeUnit

@InvokeArg
class SecretArgs {
    lateinit var account: String
    var value: String? = null
}

@InvokeArg
class CopyContentUriArgs {
    lateinit var uri: String
    lateinit var destDir: String
    /** Longer than this is not copied. 0 for any length. */
    var maxBytes: Long = 0
}

@InvokeArg
class WriteDocumentArgs {
    /** Either a document URI (ACTION_CREATE_DOCUMENT) or a tree URI (ACTION_OPEN_DOCUMENT_TREE). */
    lateinit var uri: String
    /** Required when `uri` is a tree: the name of the document to create in it. */
    var fileName: String? = null
    var mimeType: String? = null
    /** Bytes to write, base64. Exactly one of this and `sourcePath` is set. */
    var contentBase64: String? = null
    /** A filesystem path to stream from instead, for payloads too big to base64. */
    var sourcePath: String? = null
}

@InvokeArg
class DownloadNoticeArgs {
    var title: String? = null
    var received: Long = 0
    var total: Long = 0
}

@InvokeArg
class NotifyArgs {
    var title: String? = null
    var body: String? = null
    /** `approval`, `finished`, `failed` or `degraded`: which channel (#75). */
    var channel: String? = null
    /** The chat it is about; tapping opens it. */
    var sessionId: String? = null
    /** Pending approval action id; when set on `approval`, attaches Allow/Deny buttons. */
    var actionId: String? = null
    /** Change this chat's finished notification, quietly, or do nothing if it is gone. */
    var onlyIfShown: Boolean = false
}

@InvokeArg
class TurnNoticeArgs {
    var title: String = ""
    var text: String = ""
    var stopLabel: String? = null
    /** The chat a tap opens, when there is one. */
    var sessionId: String? = null
}

@InvokeArg
class StopHandlerArgs {
    lateinit var handler: Channel
}

@InvokeArg
class SystemBarsArgs {
    var light: Boolean = false
}

@InvokeArg
class ScheduleWakeArgs {
    /** Epoch ms of the next enabled schedule, or <= 0 to cancel. */
    var nextFireEpochMs: Long = 0
    var taskName: String? = null
}

@InvokeArg
class FileActionArgs {
    lateinit var path: String
    var mimeType: String? = null
}

@InvokeArg
class ShareTextArgs {
    lateinit var text: String
    var title: String? = null
}

@InvokeArg
class SpeakArgs {
    lateinit var text: String
}

/**
 * The Android-native surface Kitty's Rust core cannot reach on its own:
 * hardware-backed secret storage, foreground services, notifications (with inline
 * approval actions), WorkManager schedule wakes, FileProvider open/share, camera
 * capture, Android Photo Picker, voice input, and Text-to-Speech.
 *
 * Every command is reachable only from Rust. `capabilities/default.json`
 * grants the webview nothing here, so no JS — including anything a model
 * might talk a tool into emitting — can read a stored API key.
 */
@TauriPlugin(
    permissions = [
        Permission(strings = [Manifest.permission.POST_NOTIFICATIONS], alias = "notifications")
    ]
)
class KittyPlugin(private val activity: Activity) : Plugin(activity) {

    private var pendingCameraPath: String? = null
    private var tts: TextToSpeech? = null
    private var ttsReady = false
    private var pendingSpeakText: String? = null

    // --- Secrets ---------------------------------------------------------

    @Command
    fun setSecret(invoke: Invoke) {
        val args = invoke.parseArgs(SecretArgs::class.java)
        val value = args.value
        if (value == null) {
            invoke.reject("setSecret requires a value")
            return
        }
        try {
            SecretStore.set(activity, args.account, value)
            invoke.resolve()
        } catch (e: Exception) {
            invoke.reject("could not store the secret: ${e.message}", e)
        }
    }

    /** Resolves `{ found: false }` for "nothing stored", rejects for "stored
     *  but unreadable". Collapsing those two into one answer is what the Rust
     *  side's `classify_read_result` exists to prevent. */
    @Command
    fun getSecret(invoke: Invoke) {
        val args = invoke.parseArgs(SecretArgs::class.java)
        try {
            val secret = SecretStore.get(activity, args.account)
            val result = JSObject()
            if (secret == null) {
                result.put("found", false)
            } else {
                result.put("found", true)
                result.put("value", secret)
            }
            invoke.resolve(result)
        } catch (e: Exception) {
            invoke.reject("could not read the secret: ${e.message}", e)
        }
    }

    @Command
    fun deleteSecret(invoke: Invoke) {
        val args = invoke.parseArgs(SecretArgs::class.java)
        try {
            SecretStore.delete(activity, args.account)
            invoke.resolve()
        } catch (e: Exception) {
            invoke.reject("could not delete the secret: ${e.message}", e)
        }
    }

    // --- Attachments -----------------------------------------------------

    @Command
    fun copyContentUri(invoke: Invoke) {
        val args = invoke.parseArgs(CopyContentUriArgs::class.java)
        Thread {
            try {
                val dest = copyUriInto(Uri.parse(args.uri), File(args.destDir), args.maxBytes) ?: run {
                    invoke.reject("could not open the attachment: ${args.uri}")
                    return@Thread
                }
                invoke.resolve(
                    JSObject()
                        .put("name", dest.name)
                        .put("path", dest.absolutePath)
                        .put("bytes", dest.length())
                )
            } catch (e: Exception) {
                invoke.reject("could not copy the attachment: ${e.message}", e)
            }
        }.start()
    }

    /** The copy itself, shared with the share intake and photo picker below.
     *  Null when the provider would not open a stream. A copy that fails, or is
     *  longer than `maxBytes` (when that is not 0), leaves nothing behind. */
    private fun copyUriInto(uri: Uri, dir: File, maxBytes: Long = 0): File? {
        val resolver = activity.contentResolver

        var displayName: String? = null
        try {
            resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
                ?.use { c ->
                    if (c.moveToFirst()) {
                        val i = c.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                        if (i >= 0 && !c.isNull(i)) displayName = c.getString(i)
                    }
                }
        } catch (_: Exception) {
            // A provider that refuses the query is not a failed copy.
        }

        var name = displayName?.trim().orEmpty()
        if (name.isEmpty()) {
            val ext = MimeTypeMap.getSingleton()
                .getExtensionFromMimeType(resolver.getType(uri))
            name = if (ext.isNullOrEmpty()) "attachment" else "attachment.$ext"
        }
        name = name.map {
            if (it.isISOControl() || it in "\\/:*?\"<>|") "_" else it
        }.joinToString("")
        if (name == "." || name == "..") name = "attachment"

        dir.mkdirs()

        val stem = name.substringBeforeLast('.', name)
        val ext = name.substringAfterLast('.', "")
        var dest = File(dir, name)
        var n = 2
        while (dest.exists()) {
            dest = File(dir, if (ext.isEmpty()) "$stem ($n)" else "$stem ($n).$ext")
            n++
        }

        val input = resolver.openInputStream(uri) ?: return null
        try {
            input.use {
                dest.outputStream().use { output ->
                    val buffer = ByteArray(DEFAULT_BUFFER_SIZE)
                    var total = 0L
                    while (true) {
                        val read = it.read(buffer)
                        if (read < 0) break
                        total += read
                        if (maxBytes > 0 && total > maxBytes) {
                            throw java.io.IOException("the file is too large")
                        }
                        output.write(buffer, 0, read)
                    }
                }
            }
        } catch (e: Exception) {
            dest.delete()
            throw e
        }
        return dest
    }

    // --- Incoming intents (A2 / Shortcuts / Quick Settings Tile) ---------

    private val pendingIntents = mutableListOf<JSObject>()
    private var copying = 0
    private var webView: WebView? = null

    override fun load(webView: WebView) {
        super.load(webView)
        this.webView = webView
        activeInstance = this
        pruneSharedCache()
        capture(activity.intent)
    }

    override fun onNewIntent(intent: Intent) {
        capture(intent)
    }

    private fun notifyWebViewIncoming() {
        val wv = webView ?: return
        wv.post {
            wv.evaluateJavascript("window.dispatchEvent(new Event('kitty:incoming'))", null)
        }
    }

    /** Delete stale incoming-share & camera staging files older than 1 hour. */
    private fun pruneSharedCache() {
        Thread {
            val cutoff = System.currentTimeMillis() - 3_600_000L
            for (folderName in listOf("shared", "camera", "google-client")) {
                try {
                    val root = File(activity.cacheDir, folderName)
                    val entries = root.listFiles() ?: continue
                    for (entry in entries) {
                        if (entry.lastModified() < cutoff) {
                            entry.deleteRecursively()
                        }
                    }
                } catch (_: Exception) {
                    // Best-effort cache cleanup.
                }
            }
        }.start()
    }

    private fun capture(intent: Intent?) {
        if (intent == null || intent.getBooleanExtra(EXTRA_CONSUMED, false)) return
        intent.putExtra(EXTRA_CONSUMED, true)
        when (intent.action) {
            Intent.ACTION_SEND, Intent.ACTION_SEND_MULTIPLE -> captureShare(intent)
            ACTION_NEW_CHAT -> {
                val item = JSObject().put("kind", "new_chat")
                synchronized(pendingIntents) { pendingIntents.add(item) }
                notifyWebViewIncoming()
            }
            ACTION_DEEP_RESEARCH -> {
                val item = JSObject()
                    .put("kind", "new_chat")
                    .put("prefill", "/deepresearch ")
                synchronized(pendingIntents) { pendingIntents.add(item) }
                notifyWebViewIncoming()
            }
            else -> {
                val sessionId = intent.getStringExtra(EXTRA_SESSION_ID) ?: return
                val item = JSObject().put("kind", "open_chat").put("sessionId", sessionId)
                synchronized(pendingIntents) { pendingIntents.add(item) }
                notifyWebViewIncoming()
            }
        }
    }

    private fun captureShare(intent: Intent) {
        val uris = sharedUris(intent)
        val text = intent.getStringExtra(Intent.EXTRA_TEXT)
        val subject = intent.getStringExtra(Intent.EXTRA_SUBJECT)
        synchronized(pendingIntents) { copying++ }
        Thread {
            val paths = JSArray()
            val failed = JSArray()
            val dir = File(activity.cacheDir, "shared/${System.currentTimeMillis()}")
            for (uri in uris) {
                try {
                    val copy = copyUriInto(uri, dir)
                    if (copy != null) paths.put(copy.absolutePath) else failed.put(uri.toString())
                } catch (_: Exception) {
                    failed.put(uri.toString())
                }
            }
            val item = JSObject()
                .put("kind", "share")
                .put("text", text ?: "")
                .put("subject", subject ?: "")
                .put("paths", paths)
                .put("failed", failed.length())
            synchronized(pendingIntents) {
                pendingIntents.add(item)
                copying--
            }
            notifyWebViewIncoming()
        }.start()
    }

    private fun sharedUris(intent: Intent): List<Uri> {
        val out = mutableListOf<Uri>()
        if (intent.action == Intent.ACTION_SEND_MULTIPLE) {
            val list = if (Build.VERSION.SDK_INT >= 33) {
                intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
            } else {
                @Suppress("DEPRECATION")
                intent.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM)
            }
            list?.let { out.addAll(it) }
        } else {
            val one = if (Build.VERSION.SDK_INT >= 33) {
                intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
            } else {
                @Suppress("DEPRECATION")
                intent.getParcelableExtra<Uri>(Intent.EXTRA_STREAM)
            }
            one?.let { out.add(it) }
        }
        return out
    }

    @Command
    fun takePendingIntents(invoke: Invoke) {
        val list = JSArray()
        val busy: Boolean
        synchronized(pendingIntents) {
            pendingIntents.forEach { list.put(it) }
            pendingIntents.clear()
            busy = copying > 0
        }
        invoke.resolve(JSObject().put("intents", list).put("copying", busy))
    }

    // --- FileProvider Open & Share ----------------------------------------

    private fun contentUriForPath(path: String): Uri {
        val file = File(path)
        if (!file.exists()) {
            throw IllegalArgumentException("file does not exist: ${file.name}")
        }
        return FileProvider.getUriForFile(activity, "${activity.packageName}.fileprovider", file)
    }

    private fun resolveMimeType(file: File, explicitMime: String?): String {
        val candidate = explicitMime?.trim().orEmpty()
        if (candidate.isNotEmpty() && candidate != "application/octet-stream") {
            return candidate
        }
        val ext = file.extension.lowercase(Locale.ROOT)
        if (ext.isNotEmpty()) {
            MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext)?.let { return it }
            when (ext) {
                "md", "markdown", "chatml", "log", "jsonl", "ts", "tsx", "rs", "py", "json" ->
                    return "text/plain"
            }
        }
        return candidate.ifEmpty { "*/*" }
    }

    @Command
    fun openFile(invoke: Invoke) {
        val args = invoke.parseArgs(FileActionArgs::class.java)
        try {
            val file = File(args.path)
            val uri = contentUriForPath(args.path)
            val mime = resolveMimeType(file, args.mimeType)
            val intent = Intent(Intent.ACTION_VIEW).apply {
                setDataAndType(uri, mime)
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            activity.startActivity(Intent.createChooser(intent, "Open with"))
            invoke.resolve()
        } catch (_: ActivityNotFoundException) {
            invoke.reject("No app on this device can open this file.")
        } catch (e: Exception) {
            invoke.reject("could not open the file: ${e.message}", e)
        }
    }

    @Command
    fun shareFile(invoke: Invoke) {
        val args = invoke.parseArgs(FileActionArgs::class.java)
        try {
            val file = File(args.path)
            val uri = contentUriForPath(args.path)
            val mime = resolveMimeType(file, args.mimeType)
            val intent = Intent(Intent.ACTION_SEND).apply {
                type = mime
                putExtra(Intent.EXTRA_STREAM, uri)
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            activity.startActivity(Intent.createChooser(intent, file.name))
            invoke.resolve()
        } catch (e: Exception) {
            invoke.reject("could not share the file: ${e.message}", e)
        }
    }

    @Command
    fun shareText(invoke: Invoke) {
        val args = invoke.parseArgs(ShareTextArgs::class.java)
        try {
            val intent = Intent(Intent.ACTION_SEND).apply {
                type = "text/plain"
                putExtra(Intent.EXTRA_TEXT, args.text)
                args.title?.takeIf { it.isNotBlank() }?.let {
                    putExtra(Intent.EXTRA_SUBJECT, it)
                }
            }
            activity.startActivity(Intent.createChooser(intent, args.title ?: "Share"))
            invoke.resolve()
        } catch (e: Exception) {
            invoke.reject("could not share text: ${e.message}", e)
        }
    }

    // --- Camera Capture & Photo Picker -----------------------------------

    @Command
    fun capturePhoto(invoke: Invoke) {
        try {
            val dir = File(activity.cacheDir, "camera").apply { mkdirs() }
            val photoFile = File(dir, "photo-${System.currentTimeMillis()}.jpg")
            val uri = FileProvider.getUriForFile(
                activity,
                "${activity.packageName}.fileprovider",
                photoFile
            )
            pendingCameraPath = photoFile.absolutePath
            val intent = Intent(MediaStore.ACTION_IMAGE_CAPTURE).apply {
                putExtra(MediaStore.EXTRA_OUTPUT, uri)
                addFlags(Intent.FLAG_GRANT_WRITE_URI_PERMISSION or Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            startActivityForResult(invoke, intent, "onCameraResult")
        } catch (_: ActivityNotFoundException) {
            pendingCameraPath = null
            invoke.reject("No camera app is available on this device.")
        } catch (e: Exception) {
            pendingCameraPath = null
            invoke.reject("could not start the camera: ${e.message}", e)
        }
    }

    @ActivityCallback
    fun onCameraResult(invoke: Invoke, result: ActivityResult) {
        val path = pendingCameraPath
        pendingCameraPath = null
        if (result.resultCode == Activity.RESULT_OK && path != null && File(path).length() > 0L) {
            invoke.resolve(JSObject().put("path", path))
        } else {
            if (path != null) {
                try {
                    File(path).delete()
                } catch (_: Exception) {
                }
            }
            invoke.resolve(JSObject().put("path", null))
        }
    }

    @Command
    fun pickMedia(invoke: Invoke) {
        try {
            val intent = if (Build.VERSION.SDK_INT >= 33) {
                Intent(MediaStore.ACTION_PICK_IMAGES).apply {
                    type = "image/*"
                    putExtra(MediaStore.EXTRA_PICK_IMAGES_MAX, 10)
                }
            } else {
                Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                    addCategory(Intent.CATEGORY_OPENABLE)
                    type = "image/*"
                    putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
                }
            }
            startActivityForResult(invoke, intent, "onMediaPicked")
        } catch (e: Exception) {
            invoke.reject("could not open photo picker: ${e.message}", e)
        }
    }

    @ActivityCallback
    fun onMediaPicked(invoke: Invoke, result: ActivityResult) {
        if (result.resultCode != Activity.RESULT_OK || result.data == null) {
            invoke.resolve(JSObject().put("paths", JSArray()))
            return
        }
        val data = result.data!!
        val uris = mutableListOf<Uri>()
        val clip = data.clipData
        if (clip != null) {
            for (i in 0 until clip.itemCount) {
                clip.getItemAt(i)?.uri?.let { uris.add(it) }
            }
        } else {
            data.data?.let { uris.add(it) }
        }
        if (uris.isEmpty()) {
            invoke.resolve(JSObject().put("paths", JSArray()))
            return
        }
        Thread {
            try {
                val paths = JSArray()
                val dir = File(activity.cacheDir, "shared/media-${System.currentTimeMillis()}")
                for (uri in uris) {
                    val copied = copyUriInto(uri, dir)
                    if (copied != null) paths.put(copied.absolutePath)
                }
                invoke.resolve(JSObject().put("paths", paths))
            } catch (e: Exception) {
                invoke.reject("could not import selected photos: ${e.message}", e)
            }
        }.start()
    }

    // --- Voice Input & Text-to-Speech ------------------------------------

    @Command
    fun startVoiceInput(invoke: Invoke) {
        try {
            val intent = Intent(RecognizerIntent.ACTION_RECOGNIZE_SPEECH).apply {
                putExtra(
                    RecognizerIntent.EXTRA_LANGUAGE_MODEL,
                    RecognizerIntent.LANGUAGE_MODEL_FREE_FORM
                )
                putExtra(RecognizerIntent.EXTRA_PROMPT, "Speak your message")
            }
            startActivityForResult(invoke, intent, "onVoiceResult")
        } catch (_: ActivityNotFoundException) {
            invoke.reject("No speech recognizer is available on this device.")
        } catch (e: Exception) {
            invoke.reject("could not start voice input: ${e.message}", e)
        }
    }

    @ActivityCallback
    fun onVoiceResult(invoke: Invoke, result: ActivityResult) {
        if (result.resultCode != Activity.RESULT_OK) {
            invoke.resolve(JSObject().put("text", null))
            return
        }
        val matches = result.data?.getStringArrayListExtra(RecognizerIntent.EXTRA_RESULTS)
        val text = matches?.firstOrNull()?.trim()?.takeIf { it.isNotEmpty() }
        invoke.resolve(JSObject().put("text", text))
    }

    @Command
    fun speakText(invoke: Invoke) {
        val args = invoke.parseArgs(SpeakArgs::class.java)
        val text = args.text.trim()
        if (text.isEmpty()) {
            invoke.resolve()
            return
        }
        if (tts == null) {
            pendingSpeakText = text
            tts = TextToSpeech(activity.applicationContext) { status ->
                if (status == TextToSpeech.SUCCESS) {
                    ttsReady = true
                    tts?.language = Locale.getDefault()
                    val queued = pendingSpeakText
                    pendingSpeakText = null
                    if (!queued.isNullOrEmpty()) {
                        speakChunked(queued)
                    }
                }
            }
            invoke.resolve()
            return
        }
        if (!ttsReady) {
            pendingSpeakText = text
            invoke.resolve()
            return
        }
        speakChunked(text)
        invoke.resolve()
    }

    @Command
    fun stopSpeaking(invoke: Invoke) {
        pendingSpeakText = null
        tts?.stop()
        invoke.resolve()
    }

    private fun speakChunked(text: String) {
        val engine = tts ?: return
        val maxLen = 3500
        var offset = 0
        var index = 0
        while (offset < text.length) {
            val end = (offset + maxLen).coerceAtMost(text.length)
            val chunk = text.substring(offset, end)
            val mode = if (index == 0) TextToSpeech.QUEUE_FLUSH else TextToSpeech.QUEUE_ADD
            engine.speak(chunk, mode, null, "kitty-tts-$index")
            offset = end
            index++
        }
    }

    // --- Saving out through the Storage Access Framework ------------------

    @Command
    fun writeDocument(invoke: Invoke) {
        val args = invoke.parseArgs(WriteDocumentArgs::class.java)
        Thread {
            try {
                val resolver = activity.contentResolver
                val picked = Uri.parse(args.uri)

                val target = if (DocumentsContract.isTreeUri(picked)) {
                    val name = args.fileName
                        ?: run {
                            invoke.reject("a folder was chosen but no file name was given")
                            return@Thread
                        }
                    val parent = DocumentsContract.buildDocumentUriUsingTree(
                        picked,
                        DocumentsContract.getTreeDocumentId(picked)
                    )
                    DocumentsContract.createDocument(
                        resolver,
                        parent,
                        args.mimeType ?: "application/octet-stream",
                        name
                    ) ?: run {
                        invoke.reject("could not create \"$name\" in the chosen folder")
                        return@Thread
                    }
                } else {
                    picked
                }

                val written = resolver.openOutputStream(target, "w")?.use { output ->
                    val src = args.sourcePath
                    if (src != null) {
                        File(src).inputStream().use { input -> input.copyTo(output) }
                    } else {
                        val bytes = Base64.decode(args.contentBase64 ?: "", Base64.DEFAULT)
                        output.write(bytes)
                        bytes.size.toLong()
                    }.also { output.flush() }
                } ?: run {
                    invoke.reject("the chosen location could not be opened for writing")
                    return@Thread
                }

                invoke.resolve(
                    JSObject()
                        .put("uri", target.toString())
                        .put("bytes", written)
                )
            } catch (e: Exception) {
                invoke.reject("could not save the file: ${e.message}", e)
            }
        }.start()
    }

    // --- WorkManager Schedule Wake ----------------------------------------

    @Command
    fun syncScheduleWake(invoke: Invoke) {
        val args = invoke.parseArgs(ScheduleWakeArgs::class.java)
        try {
            val wm = WorkManager.getInstance(activity.applicationContext)
            if (args.nextFireEpochMs <= 0L) {
                wm.cancelUniqueWork(WORK_SCHEDULE_WAKE)
                invoke.resolve()
                return
            }
            val delayMs = (args.nextFireEpochMs - System.currentTimeMillis()).coerceAtLeast(5_000L)
            val request = OneTimeWorkRequestBuilder<ScheduleWakeWorker>()
                .setInitialDelay(delayMs, TimeUnit.MILLISECONDS)
                .setConstraints(
                    Constraints.Builder()
                        .setRequiredNetworkType(NetworkType.CONNECTED)
                        .build()
                )
                .setInputData(workDataOf("taskName" to (args.taskName ?: "")))
                .build()
            wm.enqueueUniqueWork(WORK_SCHEDULE_WAKE, ExistingWorkPolicy.REPLACE, request)
            invoke.resolve()
        } catch (e: Exception) {
            invoke.reject("could not schedule background wake: ${e.message}", e)
        }
    }

    // --- System bars theme contrast --------------------------------------

    @Command
    fun setSystemBarsAppearance(invoke: Invoke) {
        val args = invoke.parseArgs(SystemBarsArgs::class.java)
        activity.runOnUiThread {
            try {
                val controller = WindowInsetsControllerCompat(activity.window, activity.window.decorView)
                controller.isAppearanceLightStatusBars = args.light
                controller.isAppearanceLightNavigationBars = args.light
                invoke.resolve()
            } catch (e: Exception) {
                invoke.reject("could not update system bars appearance: ${e.message}", e)
            }
        }
    }

    @Command
    fun getFontScale(invoke: Invoke) {
        val raw = activity.resources.configuration.fontScale
        val scale = if (raw.isFinite()) raw.coerceIn(0.75f, 2.0f) else 1.0f
        invoke.resolve(JSObject().put("scale", scale.toDouble()))
    }

    // --- Download foreground service -------------------------------------

    @Command
    fun startDownloadNotice(invoke: Invoke) {
        val args = invoke.parseArgs(DownloadNoticeArgs::class.java)
        try {
            DownloadService.start(
                activity,
                args.title ?: "Downloading model",
                args.received,
                args.total
            )
            invoke.resolve()
        } catch (e: Exception) {
            invoke.reject("could not start the download service: ${e.message}", e)
        }
    }

    @Command
    fun stopDownloadNotice(invoke: Invoke) {
        try {
            DownloadService.stop(activity)
            invoke.resolve()
        } catch (e: Exception) {
            invoke.reject("could not stop the download service: ${e.message}", e)
        }
    }

    @Command
    fun requestNotificationPermission(invoke: Invoke) {
        if (getPermissionState("notifications") == app.tauri.PermissionState.GRANTED) {
            invoke.resolve(JSObject().put("granted", true))
            return
        }
        requestPermissionForAlias("notifications", invoke, "notificationPermissionResult")
    }

    @PermissionCallback
    fun notificationPermissionResult(invoke: Invoke) {
        val granted = getPermissionState("notifications") == app.tauri.PermissionState.GRANTED
        invoke.resolve(JSObject().put("granted", granted))
    }

    // --- Turn foreground service ----------------------------------------

    @Command
    fun startTurnNotice(invoke: Invoke) {
        val args = invoke.parseArgs(TurnNoticeArgs::class.java)
        try {
            TurnService.show(activity, args.title, args.text, args.stopLabel, args.sessionId)
            invoke.resolve()
        } catch (e: Exception) {
            invoke.reject("could not start the turn service: ${e.message}", e)
        }
    }

    @Command
    fun stopTurnNotice(invoke: Invoke) {
        try {
            TurnService.stop(activity)
            invoke.resolve()
        } catch (e: Exception) {
            invoke.reject("could not stop the turn service: ${e.message}", e)
        }
    }

    /** Where a tap on the working notification's Stop goes. */
    @Command
    fun setStopHandler(invoke: Invoke) {
        stopHandler = invoke.parseArgs(StopHandlerArgs::class.java).handler
        invoke.resolve()
    }

    // --- One-shot notifications & inline approvals ----------------------

    @Command
    fun postNotification(invoke: Invoke) {
        val args = invoke.parseArgs(NotifyArgs::class.java)
        try {
            val channel = ensureChannels(args.channel)
            val manager =
                activity.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            // A chat has one finished notification: its newest reply's.
            val tag = args.sessionId?.takeIf { args.channel == "finished" }
            val id = if (tag != null) FINISHED_ID else nextAlertId()
            if (args.onlyIfShown &&
                manager.activeNotifications.none { it.id == id && it.tag == tag }
            ) {
                invoke.resolve()
                return
            }
            val open = Intent(activity, MainActivity::class.java)
                .setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
            args.sessionId?.let { open.putExtra(EXTRA_SESSION_ID, it) }
            val tapToOpen = PendingIntent.getActivity(
                activity,
                // Its own per chat, or the taps of two would open the same one.
                tag?.hashCode() ?: id,
                open,
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
            )
            val bodyText = args.body ?: ""
            val builder = Notification.Builder(activity, channel)
                .setContentTitle(args.title ?: "Kitty")
                .setContentText(bodyText)
                .setStyle(Notification.BigTextStyle().bigText(bodyText))
                .setSmallIcon(R.drawable.ic_stat_activity)
                .setContentIntent(tapToOpen)
                .setAutoCancel(true)
                .setOnlyAlertOnce(args.onlyIfShown)

            val actionId = args.actionId?.takeIf { it.isNotBlank() }
            if (args.channel == "approval" && actionId != null) {
                val allowPending = approvalActionPendingIntent(
                    id * 2,
                    id,
                    actionId,
                    args.sessionId,
                    "allow"
                )
                val denyPending = approvalActionPendingIntent(
                    id * 2 + 1,
                    id,
                    actionId,
                    args.sessionId,
                    "reject"
                )
                builder.addAction(Notification.Action.Builder(null, "Allow", allowPending).build())
                builder.addAction(Notification.Action.Builder(null, "Deny", denyPending).build())
            }

            manager.notify(tag, id, builder.build())
            invoke.resolve()
        } catch (e: Exception) {
            invoke.reject("could not post a notification: ${e.message}", e)
        }
    }

    private fun approvalActionPendingIntent(
        requestCode: Int,
        notificationId: Int,
        actionId: String,
        sessionId: String?,
        decision: String
    ): PendingIntent {
        val intent = Intent(activity, ApprovalActionReceiver::class.java).apply {
            putExtra(ApprovalActionReceiver.EXTRA_ACTION_ID, actionId)
            putExtra(ApprovalActionReceiver.EXTRA_SESSION_ID, sessionId ?: "")
            putExtra(ApprovalActionReceiver.EXTRA_DECISION, decision)
            putExtra(ApprovalActionReceiver.EXTRA_NOTIFICATION_ID, notificationId)
        }
        return PendingIntent.getBroadcast(
            activity,
            requestCode,
            intent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
    }

    @Command
    fun takePendingApprovalDecisions(invoke: Invoke) {
        val list = JSArray()
        synchronized(pendingApprovalDecisions) {
            pendingApprovalDecisions.forEach { list.put(it) }
            pendingApprovalDecisions.clear()
        }
        invoke.resolve(JSObject().put("decisions", list))
    }

    private fun ensureChannels(kind: String?): String {
        val manager =
            activity.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        if (manager.getNotificationChannel(CHANNEL_APPROVAL) == null) {
            fun make(id: String, name: String, importance: Int, what: String) =
                NotificationChannel(id, name, importance).apply { description = what }
            manager.createNotificationChannels(
                listOf(
                    make(
                        CHANNEL_APPROVAL, "Approvals needed",
                        NotificationManager.IMPORTANCE_HIGH,
                        "Kitty is waiting for you to allow or deny a tool."
                    ),
                    make(
                        CHANNEL_FINISHED, "Replies finished",
                        NotificationManager.IMPORTANCE_DEFAULT,
                        "A reply finished while you were elsewhere."
                    ),
                    make(
                        CHANNEL_FAILED, "Problems",
                        NotificationManager.IMPORTANCE_DEFAULT,
                        "A reply or a scheduled task failed."
                    ),
                    make(
                        CHANNEL_DEGRADED, "Engine status",
                        NotificationManager.IMPORTANCE_LOW,
                        "Kitty's engine stopped or came back."
                    ),
                )
            )
            manager.deleteNotificationChannel(LEGACY_CHANNEL_ID)
        }
        return when (kind) {
            "approval" -> CHANNEL_APPROVAL
            "failed" -> CHANNEL_FAILED
            "degraded" -> CHANNEL_DEGRADED
            else -> CHANNEL_FINISHED
        }
    }

    private fun nextAlertId(): Int {
        alertSeq = (alertSeq + 1) % 100
        return 4300 + alertSeq
    }

    companion object {
        const val ACTION_NEW_CHAT = "com.kitty.app.ACTION_NEW_CHAT"
        const val ACTION_DEEP_RESEARCH = "com.kitty.app.ACTION_DEEP_RESEARCH"
        private const val WORK_SCHEDULE_WAKE = "kitty_schedule_wake"
        private const val LEGACY_CHANNEL_ID = "kitty_alerts"
        private const val CHANNEL_APPROVAL = "kitty_approval"
        private const val CHANNEL_FINISHED = "kitty_finished"
        private const val CHANNEL_FAILED = "kitty_failed"
        private const val CHANNEL_DEGRADED = "kitty_degraded"
        const val EXTRA_SESSION_ID = "com.kitty.app.SESSION_ID"
        private const val EXTRA_CONSUMED = "com.kitty.app.CONSUMED"
        /** The id of every finished notification; the chat is its tag. */
        private const val FINISHED_ID = 4299
        private var alertSeq = 0

        @Volatile
        private var stopHandler: Channel? = null

        /** Ask Rust to stop what is running; false when nothing is listening. */
        fun requestStop(): Boolean {
            val handler = stopHandler ?: return false
            handler.send(JSObject())
            return true
        }

        @Volatile
        private var activeInstance: KittyPlugin? = null
        private val pendingApprovalDecisions = mutableListOf<JSObject>()

        fun isAppAlive(): Boolean = activeInstance != null

        fun enqueueApprovalDecision(actionId: String, sessionId: String?, decision: String) {
            val item = JSObject()
                .put("actionId", actionId)
                .put("sessionId", sessionId ?: "")
                .put("decision", decision)
            synchronized(pendingApprovalDecisions) {
                pendingApprovalDecisions.add(item)
            }
        }
    }
}
