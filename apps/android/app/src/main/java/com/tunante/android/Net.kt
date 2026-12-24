package com.tunante.android

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.util.Log

/**
 * The process-wide half of network folders: secrets handed to Rust at start,
 * and the metered state kept current. Called from whichever of MainActivity
 * and PlaybackService starts first; every call is idempotent.
 */
object Net {
    private const val TAG = "tunante"
    const val PREFS = "tunante"

    /** "Con datos móviles": 0 solo lo que reproduzco, 1 también precargar, 2 nada. */
    const val KEY_MOBILE = "net_mobile"
    const val KEY_CAP_MB = "net_cap_mb"
    const val KEY_REFRESH_MIN = "net_refresh_min"
    const val DEFAULT_CAP_MB = 2048
    /** "Precargar las siguientes", 0–10. */
    const val KEY_PREFETCH = "net_prefetch"

    private var secretsHanded = false
    private var watching = false
    @Volatile private var metered = false

    /** Every stored secret to Rust's memory. Before nativeRestoreSession. */
    @Synchronized
    fun handOverSecrets(ctx: Context) {
        if (secretsHanded) return
        secretsHanded = true
        for (id in SecretStore.ids(ctx)) {
            SecretStore.get(ctx, id)?.let { NativeBridge.nativeNetSetSecret(id, it) }
        }
    }

    /** Start following the network, and apply cap and metered now. After nativeOpenDb. */
    @Synchronized
    fun start(ctx: Context) {
        val app = ctx.applicationContext
        handOverSecrets(app)
        applyCap(app)
        NativeBridge.nativeNetSetPrefetch(app.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getInt(KEY_PREFETCH, 3))
        if (!watching) {
            watching = true
            val cm = app.getSystemService(ConnectivityManager::class.java)
            metered = cm.isActiveNetworkMetered
            try {
                cm.registerDefaultNetworkCallback(object : ConnectivityManager.NetworkCallback() {
                    override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                        metered = !caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
                        applyMetered(app)
                    }

                    override fun onLost(network: Network) {
                        metered = cm.isActiveNetworkMetered
                        applyMetered(app)
                    }
                })
            } catch (e: Exception) {
                Log.w(TAG, "no network callback", e)
            }
        }
        applyMetered(app)
    }

    fun isMetered(): Boolean = metered

    fun applyMetered(ctx: Context) {
        val mode = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getInt(KEY_MOBILE, 0)
        NativeBridge.nativeSetMetered(metered && mode != 1, metered && mode == 2)
    }

    /** The cap the user chose, clamped to half the free space. */
    fun applyCap(ctx: Context): Int {
        val wanted = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getInt(KEY_CAP_MB, DEFAULT_CAP_MB)
        val halfFree = (ctx.filesDir.usableSpace / 2 / (1024 * 1024)).toInt().coerceAtLeast(256)
        val mb = wanted.coerceAtMost(halfFree)
        NativeBridge.nativeNetSetCap(mb)
        return mb
    }
}
