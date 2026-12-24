package com.tunante.android.ui

import android.content.Context
import android.os.Handler
import android.os.Looper
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.ui.unit.dp
import com.tunante.android.NativeBridge
import com.tunante.android.Net
import com.tunante.android.SecretStore
import org.json.JSONObject
import kotlin.concurrent.thread

/** One network source, as `nativeNetSources` hands it over. */
data class NetSource(
    val id: String,
    val name: String,
    val kind: String,
    val url: String,
    val state: String,
    /** online | busy | offline | error */
    val stateKind: String,
    val tracks: Int,
    val held: String,
    /** "No hay índice en el servidor…" with how to make one, or "". */
    val indexText: String = "",
    /** SFTP without an index: the server can build it on request. */
    val canBuildIndex: Boolean = false,
    val buildingIndex: Boolean = false,
)

/** The add dialog's fields; serialised to the shape `netops::SourceForm` reads. */
data class NetForm(
    val kind: String = "webdav",
    val name: String = "",
    /** WebDAV: the server URL; the folder goes in [folder]. */
    val url: String = "",
    /** SFTP: server and port. */
    val host: String = "",
    val port: String = "22",
    /** The remote folder, both kinds: "/music/vgm". */
    val folder: String = "",
    val username: String = "",
    val password: String = "",
    val remember: Boolean = true,
    val allowPlainHttp: Boolean = false,
    val hostKey: String = "",
    val tlsPin: String = "",
    /** SFTP: "password" or "key". No SSH agent on Android. */
    val auth: String = "password",
    val keyPath: String = "",
    val passphrase: String = "",
) {
    private val usesKey get() = kind == "sftp" && auth == "key"

    /** What goes to the Keystore: the password, or the key's passphrase. */
    val secret: String get() = if (usesKey) passphrase else password

    fun withSecret(s: String): NetForm = if (usesKey) copy(passphrase = s) else copy(password = s)

    /** Same server, user and credentials kind: an edit of only these needs no new test. */
    fun sameConnection(o: NetForm): Boolean =
        kind == o.kind && serverUrl == o.serverUrl && username == o.username && auth == o.auth &&
            keyPath == o.keyPath && hostKey == o.hostKey && tlsPin == o.tlsPin &&
            allowPlainHttp == o.allowPlainHttp && secret.isEmpty()

    /** What a test or a browse depends on: not the name, "Recordar" or the folder. */
    fun connection(): NetForm = copy(name = "", remember = true, folder = "")

    /** The server as `netops::SourceForm.url` takes it. */
    val serverUrl: String get() = if (kind == "sftp") {
        val h = host.trim().let { if (it.contains(':') && !it.startsWith("[")) "[$it]" else it }
        "sftp://$h:${port.trim().ifEmpty { "22" }}"
    } else url.trim()

    val hasServer: Boolean get() = if (kind == "sftp") host.isNotBlank() else url.isNotBlank()

    fun json(): String = JSONObject()
        .put("kind", kind).put("name", name).put("url", serverUrl).put("folder", normFolder(folder))
        .put("username", username)
        .put("password", password).put("auth", if (usesKey) "key" else "password")
        .put("keyPath", if (usesKey) keyPath else "").put("passphrase", if (usesKey) passphrase else "")
        .put("allowPlainHttp", allowPlainHttp).put("hostKey", hostKey).put("tlsPin", tlsPin)
        .toString()
}

/** The source a remote folder belongs to, for the offline banner. */
data class NetHere(val id: String, val name: String, val state: String, val stateKind: String, val retryIn: Int)

/** "/" or "/a/b"; blank stays "" (no folder chosen). */
fun normFolder(s: String): String {
    if (s.isBlank()) return ""
    return "/" + s.trim().split('/').filter { it.isNotEmpty() && it != "." }.joinToString("/")
}

/** One listing of the remote folder browser: the folders, or why not. */
data class NetBrowse(val dir: String, val folders: List<String>, val error: NetTest?)

data class NetTest(
    val ok: Boolean,
    val message: String,
    val hostKey: String = "",
    val tlsFingerprint: String = "",
    val needsTrust: Boolean = false,
    val changed: Boolean = false,
)

/**
 * The screen's view of network folders: sources, cache usage and settings.
 * State lives in Rust; this only mirrors it for Compose, refreshed by [tick].
 */
class NetModel(private val ctx: Context) {
    private val prefs = ctx.getSharedPreferences(Net.PREFS, Context.MODE_PRIVATE)
    private val main = Handler(Looper.getMainLooper())

    var sources by mutableStateOf(emptyList<NetSource>())
        private set
    var cached by mutableStateOf(0L)
        private set
    var pinned by mutableStateOf(0L)
        private set
    var capMb by mutableStateOf(prefs.getInt(Net.KEY_CAP_MB, Net.DEFAULT_CAP_MB))
        private set
    var mobileMode by mutableStateOf(prefs.getInt(Net.KEY_MOBILE, 0))
        private set
    var refreshMin by mutableStateOf(prefs.getInt(Net.KEY_REFRESH_MIN, 60))
        private set
    /** The last indexing summary, for the section's note line. */
    var notice by mutableStateOf("")
        private set
    var formOpen by mutableStateOf(false)
        private set
    /** The source being edited; "" adds a new one. */
    var editId by mutableStateOf("")
        private set
    var prefetch by mutableStateOf(prefs.getInt(Net.KEY_PREFETCH, 3))
        private set

    /** Cache state of the remote tracks and folders on screen (see nativeNetFileStatus). */
    var status by mutableStateOf(emptyMap<String, String>())
        private set
    /** The source of the remote folder on screen, or null. */
    var here by mutableStateOf<NetHere?>(null)
        private set
    private var watchedTracks = emptyList<String>()
    private var watchedDirs = emptyList<String>()
    private var watchedHere = ""
    private val statusBusy = java.util.concurrent.atomic.AtomicBoolean(false)

    /** Set by the activity: re-read whatever the library is showing. */
    var onLibraryChanged: () -> Unit = {}

    fun openAdd() { editId = ""; formOpen = true }
    fun openEdit(id: String) { editId = id; formOpen = true }
    fun closeForm() { formOpen = false }

    /** The add form, or the edit form of [editId] with its secret left empty. */
    fun formFor(id: String): NetForm {
        if (id.isEmpty()) return NetForm()
        val f = JSONObject(NativeBridge.nativeNetSourceForm(id))
        if (!f.optBoolean("ok")) return NetForm()
        val sftp = f.optString("kind") == "sftp"
        return NetForm(
            kind = f.optString("kind"), name = f.optString("name"),
            url = if (sftp) "" else f.optString("url"),
            host = if (sftp) f.optString("host") else "", port = f.optInt("port", 22).toString(),
            folder = f.optString("folder"),
            username = f.optString("username"), remember = SecretStore.has(ctx, id),
            allowPlainHttp = f.optBoolean("allowPlainHttp"), hostKey = f.optString("hostKey"),
            tlsPin = f.optString("tlsPin"), auth = if (f.optString("auth") == "key") "key" else "password",
            keyPath = f.optString("keyPath"),
        )
    }

    /** For a test while editing with the secret left empty: the stored one. */
    fun storedSecret(id: String): String = if (id.isEmpty()) "" else SecretStore.get(ctx, id) ?: ""

    /** What the library shows now; remote rows get their cache state. Main thread. */
    fun watch(dir: String, dirs: List<String>, tracks: List<String>, netRoot: String) {
        val remote = { p: String -> netRoot.isNotEmpty() && p.startsWith(netRoot) }
        watchedHere = if (remote(dir)) dir else ""
        watchedDirs = dirs.filter(remote)
        watchedTracks = tracks.filter(remote)
        if (watchedHere.isEmpty()) here = null
        if (watchedDirs.isEmpty() && watchedTracks.isEmpty()) status = emptyMap() else refreshStatus()
        refreshHere()
    }

    private fun refreshHere() {
        if (watchedHere.isEmpty()) return
        val o = JSONObject(NativeBridge.nativeNetSourceOf(watchedHere))
        here = if (o.optString("id").isEmpty()) null else NetHere(
            o.optString("id"), o.optString("name"), o.optString("state"),
            o.optString("stateKind"), o.optInt("retryIn", -1),
        )
    }

    private fun refreshStatus() {
        if (!statusBusy.compareAndSet(false, true)) return
        val dirs = watchedDirs
        val tracks = watchedTracks
        thread(name = "net-status") {
            try {
                val out = HashMap<String, String>()
                for (call in listOf(
                    { NativeBridge.nativeNetFolderStatus(org.json.JSONArray(dirs).toString()) },
                    { NativeBridge.nativeNetFileStatus(org.json.JSONArray(tracks).toString()) },
                )) {
                    val m = JSONObject(call()).optJSONObject("status") ?: continue
                    for (k in m.keys()) out[k] = m.optString(k)
                }
                main.post { status = out }
            } finally {
                statusBusy.set(false)
            }
        }
    }

    fun retry(id: String) {
        NativeBridge.nativeNetRefresh(id)
        refreshHere()
        reload()
    }

    fun cyclePrefetch() {
        prefetch = if (prefetch >= 10) 0 else prefetch + 1
        prefs.edit().putInt(Net.KEY_PREFETCH, prefetch).apply()
        NativeBridge.nativeNetSetPrefetch(prefetch)
    }

    fun reload() {
        val s = JSONObject(NativeBridge.nativeNetSources())
        val a = s.optJSONArray("sources")
        sources = (0 until (a?.length() ?: 0)).map { i ->
            val o = a!!.getJSONObject(i)
            NetSource(
                o.optString("id"), o.optString("name"), o.optString("kind"), o.optString("url"),
                o.optString("state"), o.optString("stateKind"), o.optInt("tracks"), o.optString("held"),
                o.optString("indexText"), o.optBoolean("canBuildIndex"), o.optBoolean("buildingIndex"),
            )
        }
        val u = JSONObject(NativeBridge.nativeNetUsage())
        cached = u.optLong("cached")
        pinned = u.optLong("pinned")
    }

    /** From the 500 ms poll. */
    fun tick() {
        val t = JSONObject(NativeBridge.nativeNetTick(refreshMin))
        val events = t.optJSONArray("events")
        var indexed = false
        for (i in 0 until (events?.length() ?: 0)) {
            val e = events!!.getJSONObject(i)
            when (e.optString("type")) {
                "removed", "library" -> indexed = true
                "cleared" -> notice = tr("Caché vaciada: {} liberados").replace("{}", netBytes(e.optLong("freed")))
                "indexBuilt" -> {
                    val name = sources.firstOrNull { it.id == e.optString("id") }?.name ?: ""
                    notice = if (name.isEmpty()) e.optString("message") else "$name: ${e.optString("message")}"
                }
            }
            if (e.optString("type") == "indexed") {
                indexed = true
                val name = sources.firstOrNull { it.id == e.optString("id") }?.name ?: ""
                notice = if (name.isEmpty()) e.optString("message") else "$name: ${e.optString("message")}"
            }
        }
        val dirty = t.optBoolean("dirty")
        if (dirty) reload()
        if (indexed) onLibraryChanged()
        else if (dirty && (watchedDirs.isNotEmpty() || watchedTracks.isNotEmpty())) refreshStatus()
        // Every tick, for the countdown.
        refreshHere()
    }

    fun test(form: NetForm, done: (NetTest) -> Unit) {
        thread(name = "net-test") {
            val r = JSONObject(NativeBridge.nativeNetTest(form.json()))
            val out = NetTest(
                ok = r.optBoolean("ok"),
                message = r.optString("message", r.optString("error")),
                hostKey = if (r.isNull("hostKey")) "" else r.optString("hostKey"),
                tlsFingerprint = if (r.isNull("tlsFingerprint")) "" else r.optString("tlsFingerprint"),
                needsTrust = r.optBoolean("needsTrust"),
                changed = r.optBoolean("changed"),
            )
            main.post { done(out) }
        }
    }

    /** List [dir] on the form's server, on a thread; [done] runs on the main thread. */
    fun browse(form: NetForm, dir: String, done: (NetBrowse) -> Unit) {
        thread(name = "net-browse") {
            val r = JSONObject(NativeBridge.nativeNetBrowse(form.json(), dir))
            val out = if (r.optBoolean("ok")) {
                val a = r.optJSONArray("folders")
                NetBrowse(r.optString("dir", dir), (0 until (a?.length() ?: 0)).map { a!!.getString(it) }, null)
            } else {
                NetBrowse(dir, emptyList(), NetTest(
                    ok = false,
                    message = r.optString("message", r.optString("error")),
                    hostKey = if (r.isNull("hostKey")) "" else r.optString("hostKey"),
                    tlsFingerprint = if (r.isNull("tlsFingerprint")) "" else r.optString("tlsFingerprint"),
                    needsTrust = r.optBoolean("needsTrust"),
                    changed = r.optBoolean("changed"),
                ))
            }
            main.post { done(out) }
        }
    }

    fun closeBrowser() {
        thread(name = "net-browse-close") { NativeBridge.nativeNetBrowseClose() }
    }

    /** Null on success, else the error to show. */
    fun add(form: NetForm): String? {
        val r = JSONObject(NativeBridge.nativeNetAdd(form.json()))
        if (!r.optBoolean("ok")) return r.optString("error")
        val id = r.optString("id")
        // Rust holds it in memory only; the Keystore copy is what survives.
        if (form.remember && form.secret.isNotEmpty()) SecretStore.put(ctx, id, form.secret)
        reload()
        onLibraryChanged()
        return null
    }

    /** Null on success. An empty secret keeps the current one. */
    fun update(id: String, form: NetForm): String? {
        val r = JSONObject(NativeBridge.nativeNetUpdate(id, form.json()))
        if (!r.optBoolean("ok")) return r.optString("error")
        when {
            form.secret.isNotEmpty() && form.remember -> SecretStore.put(ctx, id, form.secret)
            form.secret.isNotEmpty() || !form.remember -> SecretStore.remove(ctx, id)
        }
        reload()
        onLibraryChanged()
        return null
    }

    fun remove(id: String) {
        NativeBridge.nativeNetRemove(id)
        SecretStore.remove(ctx, id)
        reload()
        onLibraryChanged()
    }

    fun refresh(id: String) {
        NativeBridge.nativeNetRefresh(id)
        reload()
    }

    fun pinFolder(path: String, on: Boolean) {
        NativeBridge.nativeNetPinFolder(path, on)
        onLibraryChanged()
    }

    fun cycleCap() {
        val steps = listOf(1024, 2048, 5120, 10240)
        val next = steps.firstOrNull { it > capMb } ?: steps.first()
        prefs.edit().putInt(Net.KEY_CAP_MB, next).apply()
        capMb = next
        Net.applyCap(ctx)
        reload()
    }

    fun cycleMobile() {
        mobileMode = (mobileMode + 1) % 3
        prefs.edit().putInt(Net.KEY_MOBILE, mobileMode).apply()
        Net.applyMetered(ctx)
    }

    fun cycleRefresh() {
        val steps = listOf(0, 15, 60, 360)
        refreshMin = steps[(steps.indexOf(refreshMin) + 1).mod(steps.size)]
        prefs.edit().putInt(Net.KEY_REFRESH_MIN, refreshMin).apply()
    }

    /** "Crear índice en el servidor": runs on the server, ends as a tick event. */
    fun buildIndex(id: String) {
        val r = JSONObject(NativeBridge.nativeNetBuildIndex(id))
        if (!r.optBoolean("ok")) notice = r.optString("error")
        reload()
    }

    fun clearCache() {
        NativeBridge.nativeNetClearCache()
        reload()
    }
}

/** "1,3 GB", "410 MB". */
fun netBytes(n: Long): String {
    val mb = n / (1024.0 * 1024.0)
    return if (mb >= 1024) String.format(java.util.Locale("es"), "%.1f GB", mb / 1024)
    else String.format(java.util.Locale("es"), "%.0f MB", mb)
}

private fun chipColors(kind: String): Pair<Color, Color> = when (kind) {
    "online" -> T.okBg to T.okFg
    "busy" -> T.warningBg to T.warningFg
    "error" -> T.errorBg to T.errorFg
    else -> T.bgTertiary to T.textSecondary
}

/** The state chip: "conectado", "indexando 62 %", "sin conexión"… */
@Composable
fun StateChip(text: String, kind: String) {
    val (bg, fg) = chipColors(kind)
    Box(
        Modifier
            .clip(RoundedCornerShape(10.dp))
            .background(bg)
            .padding(horizontal = 8.dp, vertical = 2.dp)
    ) { Label(text, fg, T.fontSmall, maxLines = 1) }
}

/** The network library in Ajustes: its sources, then its cache. */
@Composable
fun NetSettings(net: NetModel) {
    Heading(tr("Biblioteca de red"))
    var arming by remember { mutableStateOf("") }
    for (s in net.sources) {
        Row(
            Modifier
                .fillMaxWidth()
                .heightIn(min = T.touchTarget),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            // The name opens the edit form; the chip retries or re-indexes.
            Column(
                Modifier
                    .weight(1f)
                    .heightIn(min = T.touchTarget)
                    .clickable { net.openEdit(s.id) }
                    .padding(start = T.gap, top = 6.dp, bottom = 6.dp, end = 8.dp),
                verticalArrangement = Arrangement.Center,
            ) {
                Label(s.name, T.textPrimary, T.fontBody, maxLines = 1)
                Label("${s.kind} · ${s.url.substringAfter("://")}", T.textSecondary, T.fontSmall, maxLines = 1)
                if (s.held.isNotEmpty()) Label(s.held, T.warningFg, T.fontSmall)
                if (s.indexText.isNotEmpty()) Label(s.indexText, T.textMuted, T.fontSmall)
                if (s.canBuildIndex) {
                    Box(
                        Modifier
                            .heightIn(min = T.touchTarget)
                            .clickable(enabled = !s.buildingIndex) { net.buildIndex(s.id) },
                        contentAlignment = Alignment.CenterStart,
                    ) {
                        Label(
                            if (s.buildingIndex) tr("Creando el índice…") else tr("Crear índice en el servidor"),
                            T.accent,
                            T.fontSmall,
                        )
                    }
                }
            }
            Box(
                Modifier.heightIn(min = T.touchTarget).clickable { net.refresh(s.id) },
                contentAlignment = Alignment.Center,
            ) { StateChip(s.state, s.stateKind) }
            // Two taps: the first arms, the second removes (tracks and mirror go too).
            val armed = arming == s.id
            Box(
                Modifier
                    .heightIn(min = T.touchTarget)
                    .clickable { if (armed) { arming = ""; net.remove(s.id) } else arming = s.id }
                    .padding(horizontal = T.gap),
                contentAlignment = Alignment.Center,
            ) {
                if (armed) Label(tr("¿Quitar?"), T.destructive, T.fontSmall)
                else Label("✕", T.textSecondary, T.fontBody)
            }
        }
    }
    if (net.notice.isNotEmpty()) {
        Row(Modifier.padding(horizontal = T.gap, vertical = 4.dp)) {
            Label(net.notice, T.textMuted, T.fontSmall)
        }
    }
    SettingRow(tr("＋ Añadir carpeta de red"), "", onClick = net::openAdd, accent = true)

    Rule()
    Heading(tr("Caché"))
    val capBytes = net.capMb.toLong() * 1024 * 1024
    Column(Modifier.fillMaxWidth().padding(horizontal = T.gap, vertical = 8.dp)) {
        Box(Modifier.fillMaxWidth().height(6.dp).clip(RoundedCornerShape(3.dp)).background(T.bgTertiary)) {
            val used = if (capBytes > 0) (net.cached.toFloat() / capBytes).coerceIn(0f, 1f) else 0f
            val kept = if (capBytes > 0) (net.pinned.toFloat() / capBytes).coerceIn(0f, 1f) else 0f
            Box(Modifier.fillMaxWidth(used).height(6.dp).background(T.accent))
            Box(Modifier.fillMaxWidth(kept).height(6.dp).background(T.accentHover))
        }
        Spacer(Modifier.height(6.dp))
        Label(
            tr("{} de {} · {} guardados sin conexión")
                .replaceFirst("{}", netBytes(net.cached))
                .replaceFirst("{}", netBytes(capBytes))
                .replaceFirst("{}", netBytes(net.pinned)),
            T.textSecondary,
            T.fontSmall,
        )
    }
    SettingRow(tr("Tamaño máximo"), netBytes(capBytes), onClick = net::cycleCap)
    SettingRow(
        tr("Precargar las siguientes"),
        if (net.prefetch == 0) tr("ninguna") else pistas(net.prefetch),
        onClick = net::cyclePrefetch,
    )
    SettingRow(
        tr("Con datos móviles"),
        when (net.mobileMode) {
            1 -> tr("también precargar")
            2 -> tr("nada")
            else -> tr("solo lo que reproduzco")
        },
        onClick = net::cycleMobile,
    )
    SettingRow(
        tr("Comprobar cambios"),
        when (net.refreshMin) {
            0 -> tr("solo al abrir")
            15 -> tr("cada 15 min")
            60 -> tr("cada hora")
            else -> tr("cada {} h").replace("{}", "${net.refreshMin / 60}")
        },
        onClick = net::cycleRefresh,
    )
    var clearArmed by remember { mutableStateOf(false) }
    SettingRow(
        tr("Vaciar caché (conserva lo guardado)"),
        if (clearArmed) tr("¿Seguro?") else "",
        highlighted = clearArmed,
    ) {
        if (clearArmed) { clearArmed = false; net.clearCache() } else clearArmed = true
    }
}

/** "＋ Añadir carpeta de red": full screen, over everything. */
@Composable
fun NetFormScreen(net: NetModel, onClose: () -> Unit) {
    val editId = net.editId
    val editing = editId.isNotEmpty()
    val original = remember(editId) { net.formFor(editId) }
    var form by remember(editId) { mutableStateOf(original) }
    var testing by remember { mutableStateOf(false) }
    var result by remember { mutableStateOf<NetTest?>(null) }
    // Añadir only for a server that passed a test or a browse.
    var passed by remember { mutableStateOf<NetForm?>(null) }
    var error by remember { mutableStateOf("") }
    var browsing by remember { mutableStateOf(false) }
    // The browse that asked for trust: "Confiar" goes back to it.
    var trustDir by remember { mutableStateOf<String?>(null) }
    var rootCount by remember { mutableStateOf<Int?>(null) }
    var rootOk by remember { mutableStateOf(false) }

    // Editing with the secret left empty: test and browse with the stored one.
    fun probe(f: NetForm) = if (editing && f.secret.isEmpty()) f.withSecret(net.storedSecret(editId)) else f

    fun runTest(f: NetForm) {
        testing = true
        error = ""
        trustDir = null
        net.test(probe(f)) { r ->
            testing = false
            result = r
            passed = if (r.ok) f else null
        }
    }

    if (browsing) {
        NetBrowser(
            net = net,
            form = probe(form),
            start = normFolder(form.folder).let { if (it.isEmpty() || it.contains('~')) "/" else it },
            onListed = { b ->
                passed = form
                if (b.dir == "/") rootCount = b.folders.size
            },
            onTrust = { dir, r ->
                browsing = false
                result = r
                trustDir = dir
            },
            onUse = { dir ->
                form = form.copy(folder = dir)
                rootOk = false
                browsing = false
            },
            onClose = { browsing = false },
        )
        return
    }

    val folder = normFolder(form.folder)
    val wholeServer = folder == "/" && !(editing && normFolder(original.folder) == "/")

    Column(
        Modifier
            .fillMaxSize()
            .background(T.bgPrimary)
            // Swallow taps so nothing underneath reacts.
            .pointerInput(Unit) { detectTapGestures {} }
    ) {
        Row(
            Modifier
                .fillMaxWidth()
                .background(T.bgTertiary)
                .heightIn(min = T.touchTarget)
                .clickable { net.closeBrowser(); onClose() }
                .padding(horizontal = T.gap),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Label("◂", T.accent, T.fontTitle)
            Spacer(Modifier.width(T.gap))
            Label(
                if (editing) tr("Editar carpeta de red") else tr("Añadir carpeta de red"),
                T.textPrimary, T.fontBody, weight = FontWeight.SemiBold,
            )
        }
        Rule()
        Column(
            Modifier
                .weight(1f)
                .verticalScroll(rememberScrollState())
                .padding(T.gap),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            // WebDAV / SFTP. No SSH agent on Android: password only.
            Row(Modifier.fillMaxWidth().clip(RoundedCornerShape(T.radius)).background(T.bgSecondary)) {
                for ((k, label) in listOf("webdav" to "WebDAV", "sftp" to "SFTP")) {
                    val on = form.kind == k
                    Box(
                        Modifier
                            .weight(1f)
                            .heightIn(min = T.touchTarget)
                            .background(if (on) T.bgSelected else T.bgSecondary)
                            .clickable { form = form.copy(kind = k, hostKey = "", tlsPin = ""); result = null },
                        contentAlignment = Alignment.Center,
                    ) { Label(label, if (on) T.textPrimary else T.textSecondary, T.fontBody) }
                }
            }
            Field(tr("Nombre"), form.name, tr("opcional")) { form = form.copy(name = it) }
            if (form.kind == "sftp") {
                Row(horizontalArrangement = Arrangement.spacedBy(T.gap)) {
                    Box(Modifier.weight(3f)) {
                        Field(tr("Servidor"), form.host, "casa-pi.local", keyboard = KeyboardType.Uri) {
                            form = form.copy(host = it)
                        }
                    }
                    Box(Modifier.weight(1f)) {
                        Field(tr("Puerto"), form.port, "22", keyboard = KeyboardType.Number) {
                            form = form.copy(port = it)
                        }
                    }
                }
            } else {
                Field(tr("Servidor"), form.url, "https://servidor/dav/", keyboard = KeyboardType.Uri) {
                    form = form.copy(url = it)
                }
            }
            Field(tr("Usuario"), form.username, "") { form = form.copy(username = it) }
            // SFTP: password or private key. No SSH agent on Android.
            if (form.kind == "sftp") {
                Row(Modifier.fillMaxWidth().clip(RoundedCornerShape(T.radius)).background(T.bgSecondary)) {
                    for ((a, label) in listOf("password" to tr("Contraseña"), "key" to tr("Clave privada"))) {
                        val on = form.auth == a
                        Box(
                            Modifier
                                .weight(1f)
                                .heightIn(min = T.touchTarget)
                                .background(if (on) T.bgSelected else T.bgSecondary)
                                .clickable { form = form.copy(auth = a) },
                            contentAlignment = Alignment.Center,
                        ) { Label(label, if (on) T.textPrimary else T.textSecondary, T.fontBody) }
                    }
                }
            }
            val keep = if (editing) tr("vacío: se mantiene la guardada") else ""
            if (form.kind == "sftp" && form.auth == "key") {
                Field(tr("Fichero de la clave privada"), form.keyPath, "/storage/emulated/0/…/id_ed25519") {
                    form = form.copy(keyPath = it)
                }
                Field(tr("Frase de paso"), form.passphrase, keep.ifEmpty { tr("si la clave tiene") }, password = true) {
                    form = form.copy(passphrase = it)
                }
            } else {
                Field(tr("Contraseña"), form.password, keep, password = true) { form = form.copy(password = it) }
            }
            Toggle(tr("Recordar la contraseña en este teléfono"), form.remember) { form = form.copy(remember = it) }
            if (form.kind == "webdav") {
                Toggle(tr("Permitir HTTP sin cifrar"), form.allowPlainHttp) { form = form.copy(allowPlainHttp = it) }
            }
            Row(verticalAlignment = Alignment.Bottom, horizontalArrangement = Arrangement.spacedBy(T.gap)) {
                Box(Modifier.weight(1f)) {
                    Field(
                        tr("Carpeta remota"),
                        form.folder,
                        if (form.kind == "sftp") "/srv/music" else "/music/vgm",
                        keyboard = KeyboardType.Uri,
                    ) { form = form.copy(folder = it); rootOk = false }
                }
                Box(Modifier.width(120.dp)) {
                    Button(tr("Explorar…"), enabled = form.hasServer, primary = false) {
                        error = ""
                        browsing = true
                    }
                }
            }
            if (wholeServer) {
                Label(
                    rootCount?.let {
                        tr("Vas a añadir el servidor entero: {} carpetas y todo lo que contienen. Se indexará todo.")
                            .replace("{}", "$it")
                    } ?: tr("Vas a añadir el servidor entero y todo lo que contiene. Se indexará todo."),
                    T.warningFg,
                    T.fontSmall,
                )
                Toggle(tr("Sí, el servidor entero"), rootOk) { rootOk = it }
            }

            Button(if (testing) tr("Probando…") else tr("Probar conexión"), enabled = !testing && form.hasServer) {
                runTest(form)
            }
            result?.let { r ->
                Label(r.message, if (r.ok) T.okFg else T.errorFg, T.fontSmall)
                if (r.needsTrust) {
                    val fp = r.hostKey.ifEmpty { r.tlsFingerprint }
                    Column(
                        Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(T.radius))
                            .background(if (r.changed) T.errorBg else T.warningBg)
                            .padding(T.gap),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Label(
                            if (r.changed) tr("¡La huella ha cambiado! Confía solo si sabes por qué.")
                            else if (r.hostKey.isNotEmpty()) tr("Huella de la clave del servidor:")
                            else tr("Huella del certificado:"),
                            if (r.changed) T.errorFg else T.warningFg,
                            T.fontSmall,
                        )
                        Label(fp, T.textPrimary, T.fontSmall)
                        Button(tr("Confiar y continuar")) {
                            // Trust on first use: the fingerprint goes into the form, then the
                            // test (or the browse that asked) runs again.
                            form = if (r.hostKey.isNotEmpty()) form.copy(hostKey = fp) else form.copy(tlsPin = fp)
                            if (trustDir != null) {
                                result = null
                                trustDir = null
                                browsing = true
                            } else {
                                runTest(form)
                            }
                        }
                    }
                }
            }
            if (error.isNotEmpty()) Label(error, T.errorFg, T.fontSmall)
        }
        Rule()
        Row(Modifier.fillMaxWidth().padding(T.gap), horizontalArrangement = Arrangement.spacedBy(T.gap)) {
            Box(Modifier.weight(1f)) {
                Button(tr("Cancelar"), primary = false) { net.closeBrowser(); onClose() }
            }
            Box(Modifier.weight(1f)) {
                // An edit that leaves the connection alone (name, remember, folder) needs no new test.
                val connected = (passed != null && passed!!.connection() == form.connection()) ||
                    (editing && form.sameConnection(original))
                val ok = connected && folder.isNotEmpty() && (!wholeServer || rootOk)
                Button(if (editing) tr("Guardar") else tr("Añadir"), enabled = ok) {
                    val err = if (editing) net.update(editId, form) else net.add(form)
                    if (err == null) { net.closeBrowser(); onClose() } else error = err
                }
            }
        }
    }
}

/** The remote folder browser: "Subir un nivel", the folders (tap opens), "Usar esta carpeta". */
@Composable
private fun NetBrowser(
    net: NetModel,
    form: NetForm,
    start: String,
    onListed: (NetBrowse) -> Unit,
    onTrust: (String, NetTest) -> Unit,
    onUse: (String) -> Unit,
    onClose: () -> Unit,
) {
    var dir by remember { mutableStateOf(start) }
    var folders by remember { mutableStateOf(emptyList<String>()) }
    var loading by remember { mutableStateOf(true) }
    var failure by remember { mutableStateOf("") }
    // Bumped by "Reintentar" to list the same folder again.
    var attempt by remember { mutableStateOf(0) }

    androidx.compose.runtime.LaunchedEffect(dir, attempt) {
        loading = true
        failure = ""
        val asked = dir
        net.browse(form, asked) { b ->
            if (b.dir != normFolder(dir).ifEmpty { "/" }) return@browse
            loading = false
            val e = b.error
            when {
                e == null -> { folders = b.folders; onListed(b) }
                e.needsTrust -> onTrust(asked, e)
                else -> { folders = emptyList(); failure = e.message }
            }
        }
    }
    val parent = dir.substringBeforeLast('/', "").ifEmpty { "/" }

    Column(
        Modifier
            .fillMaxSize()
            .background(T.bgPrimary)
            .pointerInput(Unit) { detectTapGestures {} }
    ) {
        Row(
            Modifier
                .fillMaxWidth()
                .background(T.bgTertiary)
                .heightIn(min = T.touchTarget)
                .clickable(onClick = onClose)
                .padding(horizontal = T.gap),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Label("◂", T.accent, T.fontTitle)
            Spacer(Modifier.width(T.gap))
            Column {
                Label(tr("Elegir carpeta remota"), T.textPrimary, T.fontBody, weight = FontWeight.SemiBold)
                Label(dir, T.textMuted, T.fontSmall, maxLines = 1)
            }
        }
        Rule()
        Row(
            Modifier
                .fillMaxWidth()
                .heightIn(min = T.touchTarget)
                .clickable(enabled = dir != "/") { dir = parent }
                .padding(horizontal = T.gap),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            val ink = if (dir == "/") T.textMuted else T.textSecondary
            Label("▴", ink, T.fontBody)
            Spacer(Modifier.width(T.gap))
            Label(tr("Subir un nivel"), ink, T.fontBody)
        }
        Rule()
        Column(Modifier.weight(1f).verticalScroll(rememberScrollState())) {
            when {
                loading -> Box(Modifier.fillMaxWidth().padding(T.gap * 2), contentAlignment = Alignment.Center) {
                    Label(tr("Cargando…"), T.textMuted, T.fontBody)
                }
                failure.isNotEmpty() -> Column(
                    Modifier.fillMaxWidth().padding(T.gap * 2),
                    verticalArrangement = Arrangement.spacedBy(T.gap),
                ) {
                    Label(failure, T.errorFg, T.fontBody)
                    Button(tr("Reintentar"), primary = false) { attempt++ }
                }
                folders.isEmpty() -> Box(Modifier.fillMaxWidth().padding(T.gap * 2), contentAlignment = Alignment.Center) {
                    Label(tr("No hay carpetas aquí"), T.textMuted, T.fontBody)
                }
                else -> for (f in folders) {
                    Row(
                        Modifier
                            .fillMaxWidth()
                            .heightIn(min = T.touchTarget)
                            .clickable { dir = if (dir == "/") "/$f" else "$dir/$f" }
                            .padding(horizontal = T.gap),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Box(Modifier.weight(1f)) { Label(f, T.textPrimary, T.fontBody, maxLines = 1) }
                        Label("›", T.textMuted, T.fontBody)
                    }
                }
            }
        }
        Rule()
        Box(Modifier.fillMaxWidth().padding(T.gap)) {
            Button(tr("Usar esta carpeta"), enabled = !loading && failure.isEmpty()) { onUse(dir) }
        }
    }
}

@Composable
private fun Field(
    label: String,
    value: String,
    hint: String,
    password: Boolean = false,
    keyboard: KeyboardType = KeyboardType.Text,
    onChange: (String) -> Unit,
) {
    Column {
        Label(label, T.textSecondary, T.fontSmall)
        Spacer(Modifier.height(4.dp))
        Box(
            Modifier
                .fillMaxWidth()
                .heightIn(min = T.touchTarget)
                .clip(RoundedCornerShape(T.radius))
                .background(T.bgSecondary)
                .padding(horizontal = T.gap),
            contentAlignment = Alignment.CenterStart,
        ) {
            if (value.isEmpty() && hint.isNotEmpty()) Label(hint, T.textMuted, T.fontBody, maxLines = 1)
            BasicTextField(
                value = value,
                onValueChange = onChange,
                singleLine = true,
                textStyle = TextStyle(color = T.textPrimary, fontSize = T.fontBody),
                cursorBrush = SolidColor(T.accent),
                visualTransformation = if (password) PasswordVisualTransformation() else VisualTransformation.None,
                keyboardOptions = KeyboardOptions(
                    keyboardType = if (password) KeyboardType.Password else keyboard,
                ),
                modifier = Modifier.fillMaxWidth(),
            )
        }
    }
}

@Composable
private fun Toggle(label: String, on: Boolean, onChange: (Boolean) -> Unit) {
    Row(
        Modifier.fillMaxWidth().heightIn(min = T.touchTarget).clickable { onChange(!on) },
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Box(Modifier.weight(1f)) { Label(label, T.textPrimary, T.fontBody) }
        Switch(
            checked = on,
            onCheckedChange = onChange,
            colors = SwitchDefaults.colors(
                checkedThumbColor = T.textPrimary,
                checkedTrackColor = T.accent,
                uncheckedThumbColor = T.textSecondary,
                uncheckedTrackColor = T.bgTertiary,
                uncheckedBorderColor = T.border,
            ),
        )
    }
}

@Composable
private fun Button(text: String, enabled: Boolean = true, primary: Boolean = true, onClick: () -> Unit) {
    Box(
        Modifier
            .fillMaxWidth()
            .heightIn(min = T.touchTarget)
            .clip(RoundedCornerShape(T.radius))
            .background(
                when {
                    !enabled -> T.bgTertiary
                    primary -> T.accent
                    else -> T.bgSecondary
                }
            )
            .clickable(enabled = enabled, onClick = onClick),
        contentAlignment = Alignment.Center,
    ) { Label(text, if (enabled) T.textPrimary else T.textMuted, T.fontBody) }
}

/** The cache state of a remote row as words and colour; null for nothing to say. */
fun cacheWord(word: String): Pair<String, Color>? = when (word) {
    "pinned" -> tr("guardado") to T.accentHover
    "cached" -> tr("en caché") to T.accentHover
    "partial" -> tr("en parte") to T.textSecondary
    "downloading" -> tr("descargando") to T.warningFg
    "queued" -> tr("en cola") to T.warningFg
    "unavailable" -> tr("no guardada") to T.textMuted
    else -> null
}

/** Inside a remote folder whose source is unreachable (plan §6.6). */
@Composable
fun OfflineBanner(h: NetHere, onRetry: () -> Unit) {
    Row(
        Modifier
            .fillMaxWidth()
            .background(T.warningBg)
            .padding(start = T.gap, top = 8.dp, bottom = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Label(
                if (h.stateKind == "offline") {
                    tr("{} sin conexión. Solo suena lo guardado en el teléfono; lo demás se salta").replace("{}", h.name)
                } else {
                    "${h.name}: ${h.state}"
                },
                T.warningFg,
                T.fontSmall,
            )
            if (h.retryIn >= 0) {
                Label(
                    tr("Siguiente intento en {}").replace("{}", "${h.retryIn / 60}:${(h.retryIn % 60).toString().padStart(2, '0')}"),
                    T.warningFg,
                    T.fontSmall,
                )
            }
        }
        Box(
            Modifier.heightIn(min = T.touchTarget).clickable(onClick = onRetry).padding(horizontal = T.gap),
            contentAlignment = Alignment.Center,
        ) { Label(tr("Reintentar"), T.warningFg, T.fontBody, weight = FontWeight.SemiBold) }
    }
    Rule()
}
