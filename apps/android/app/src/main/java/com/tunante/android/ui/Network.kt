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
)

/** The add dialog's fields; serialised to the shape `netops::SourceForm` reads. */
data class NetForm(
    val kind: String = "webdav",
    val name: String = "",
    val url: String = "",
    val username: String = "",
    val password: String = "",
    val remember: Boolean = true,
    val allowPlainHttp: Boolean = false,
    val hostKey: String = "",
    val tlsPin: String = "",
) {
    fun json(): String = JSONObject()
        .put("kind", kind).put("name", name).put("url", url).put("username", username)
        .put("password", password).put("auth", "password")
        .put("allowPlainHttp", allowPlainHttp).put("hostKey", hostKey).put("tlsPin", tlsPin)
        .toString()
}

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

    /** Set by the activity: re-read whatever the library is showing. */
    var onLibraryChanged: () -> Unit = {}

    fun reload() {
        val s = JSONObject(NativeBridge.nativeNetSources())
        val a = s.optJSONArray("sources")
        sources = (0 until (a?.length() ?: 0)).map { i ->
            val o = a!!.getJSONObject(i)
            NetSource(
                o.optString("id"), o.optString("name"), o.optString("kind"), o.optString("url"),
                o.optString("state"), o.optString("stateKind"), o.optInt("tracks"), o.optString("held"),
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
            if (e.optString("type") == "indexed") {
                indexed = true
                val name = sources.firstOrNull { it.id == e.optString("id") }?.name ?: ""
                notice = if (name.isEmpty()) e.optString("message") else "$name: ${e.optString("message")}"
            }
        }
        if (t.optBoolean("dirty")) reload()
        if (indexed) onLibraryChanged()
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

    /** Null on success, else the error to show. */
    fun add(form: NetForm): String? {
        val r = JSONObject(NativeBridge.nativeNetAdd(form.json()))
        if (!r.optBoolean("ok")) return r.optString("error")
        val id = r.optString("id")
        // Rust holds it in memory only; the Keystore copy is what survives.
        if (form.remember && form.password.isNotEmpty()) SecretStore.put(ctx, id, form.password)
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

/** The two Ajustes groups: "Carpetas de red" and "Caché". */
@Composable
fun NetSettings(net: NetModel) {
    Heading(tr("Carpetas de red"))
    var arming by remember { mutableStateOf("") }
    for (s in net.sources) {
        Row(
            Modifier
                .fillMaxWidth()
                .heightIn(min = T.touchTarget)
                // A tap retries an offline source or re-indexes it now.
                .clickable { net.refresh(s.id) }
                .padding(start = T.gap, top = 6.dp, bottom = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                Label(s.name, T.textPrimary, T.fontBody, maxLines = 1)
                Label("${s.kind} · ${s.url.substringAfter("://")}", T.textSecondary, T.fontSmall, maxLines = 1)
                if (s.held.isNotEmpty()) Label(s.held, T.warningFg, T.fontSmall)
            }
            Spacer(Modifier.width(8.dp))
            StateChip(s.state, s.stateKind)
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
    SettingRow(tr("＋ Añadir carpeta de red"), "", onClick = { net.formOpen = true }, accent = true)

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
    var form by remember { mutableStateOf(NetForm()) }
    var testing by remember { mutableStateOf(false) }
    var result by remember { mutableStateOf<NetTest?>(null) }
    // Añadir only for the exact form that passed the test.
    var passed by remember { mutableStateOf<NetForm?>(null) }
    var error by remember { mutableStateOf("") }

    fun runTest(f: NetForm) {
        testing = true
        error = ""
        net.test(f) { r ->
            testing = false
            result = r
            passed = if (r.ok) f else null
        }
    }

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
                .clickable(onClick = onClose)
                .padding(horizontal = T.gap),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Label("◂", T.accent, T.fontTitle)
            Spacer(Modifier.width(T.gap))
            Label(tr("Añadir carpeta de red"), T.textPrimary, T.fontBody, weight = FontWeight.SemiBold)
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
            Field(
                tr("Dirección"),
                form.url,
                if (form.kind == "sftp") "sftp://servidor[:puerto]/carpeta" else "https://servidor/carpeta",
                keyboard = KeyboardType.Uri,
            ) { form = form.copy(url = it) }
            Field(tr("Usuario"), form.username, "") { form = form.copy(username = it) }
            Field(tr("Contraseña"), form.password, "", password = true) { form = form.copy(password = it) }
            Toggle(tr("Recordar la contraseña en este teléfono"), form.remember) { form = form.copy(remember = it) }
            if (form.kind == "webdav") {
                Toggle(tr("Permitir HTTP sin cifrar"), form.allowPlainHttp) { form = form.copy(allowPlainHttp = it) }
            }

            Button(if (testing) tr("Probando…") else tr("Probar conexión"), enabled = !testing && form.url.isNotBlank()) {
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
                            // Trust on first use: the fingerprint goes into the form and is tested again.
                            form = if (r.hostKey.isNotEmpty()) form.copy(hostKey = fp) else form.copy(tlsPin = fp)
                            runTest(form)
                        }
                    }
                }
            }
            if (error.isNotEmpty()) Label(error, T.errorFg, T.fontSmall)
        }
        Rule()
        Row(Modifier.fillMaxWidth().padding(T.gap), horizontalArrangement = Arrangement.spacedBy(T.gap)) {
            Box(Modifier.weight(1f)) { Button(tr("Cancelar"), primary = false, onClick = onClose) }
            Box(Modifier.weight(1f)) {
                Button(tr("Añadir"), enabled = passed != null && passed == form) {
                    val err = net.add(form)
                    if (err == null) onClose() else error = err
                }
            }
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
