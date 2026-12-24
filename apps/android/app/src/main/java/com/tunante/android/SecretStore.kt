package com.tunante.android

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import android.util.Log
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Network-folder secrets, encrypted with an AES/GCM key that never leaves
 * the Android Keystore. SharedPreferences only ever holds `iv:ciphertext`.
 * Rust keeps nothing on disk; it gets these through nativeNetSetSecret.
 */
object SecretStore {
    private const val TAG = "tunante"
    private const val ALIAS = "tunante-net"
    private const val PREFS = "tunante-secrets"

    private fun key(): SecretKey {
        val ks = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (ks.getKey(ALIAS, null) as? SecretKey)?.let { return it }
        val gen = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        gen.init(
            KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build()
        )
        return gen.generateKey()
    }

    private fun prefs(ctx: Context) = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

    fun put(ctx: Context, id: String, secret: String) {
        try {
            val c = Cipher.getInstance("AES/GCM/NoPadding")
            c.init(Cipher.ENCRYPT_MODE, key())
            val ct = c.doFinal(secret.toByteArray(Charsets.UTF_8))
            val blob = Base64.encodeToString(c.iv, Base64.NO_WRAP) + ":" +
                Base64.encodeToString(ct, Base64.NO_WRAP)
            prefs(ctx).edit().putString(id, blob).apply()
        } catch (e: Exception) {
            Log.e(TAG, "storing a secret", e)
        }
    }

    fun get(ctx: Context, id: String): String? {
        val blob = prefs(ctx).getString(id, null) ?: return null
        return try {
            val (iv, ct) = blob.split(':', limit = 2).map { Base64.decode(it, Base64.NO_WRAP) }
            val c = Cipher.getInstance("AES/GCM/NoPadding")
            c.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(128, iv))
            String(c.doFinal(ct), Charsets.UTF_8)
        } catch (e: Exception) {
            // A key lost with a restore or a reset: the user types it again.
            Log.w(TAG, "secret for $id unreadable", e)
            null
        }
    }

    fun has(ctx: Context, id: String): Boolean = prefs(ctx).contains(id)

    fun remove(ctx: Context, id: String) {
        prefs(ctx).edit().remove(id).apply()
    }

    fun ids(ctx: Context): Set<String> = prefs(ctx).all.keys
}
