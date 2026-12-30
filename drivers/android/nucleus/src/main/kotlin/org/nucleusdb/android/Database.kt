// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.android

import android.content.Context
import org.nucleusdb.Config
import org.nucleusdb.NucleusClient
import org.nucleusdb.NucleusException
import java.io.Closeable
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.util.concurrent.atomic.AtomicBoolean

/**
 * A database inside the app (PLAN.md §M14.23): the embedded edition — the
 * engine in the app's process — with the Java driver's API.  Each
 * [connect] is a session with the API a server's connection has.
 *
 * ```
 * val db = Database.open(context, "notes")           // files/nucleus/notes: kept
 * db.connect().use { c ->
 *     c.query("CREATE TABLE IF NOT EXISTS notes (id INT PRIMARY KEY, body TEXT)")
 *     c.query("INSERT INTO notes VALUES ($1, $2)", 1, "hello")
 * }
 * ```
 */
class Database private constructor(private var handle: Long, val path: String) : AutoCloseable {
    companion object {
        /**
         * Opens the database in directory [path] (made if missing), or a new
         * one in memory for `":memory:"`.  [options]: `"cache=64MB;
         * checkpoint=16MB; sync=ordered|full; wal=minimal|full"`
         * (`checkpoint`: the log kept before it is let go of; 16MB on
         * Android unless given).  A directory this process
         * has open already is shared.
         *
         * [encryptionKey] (32 bytes) keeps everything written to the
         * directory encrypted: a new database is made under it, an existing
         * one opens with its own alone.  The exception's `code()` says what
         * is wrong with it: `28000` (one is needed), `28P01` (another is),
         * `55000` (the database is not encrypted).  Keep the key, sealed by
         * the Android Keystore for one: without it the data is lost.
         */
        @JvmStatic
        @JvmOverloads
        fun open(path: String = ":memory:", options: String = "", encryptionKey: ByteArray? = null): Database {
            val problem = IntArray(1)
            try {
                return Database(Native.open(path, options, encryptionKey, problem), path)
            } catch (e: IOException) {
                val code =
                    when (problem[0]) {
                        1 -> "28000"
                        2 -> "28P01"
                        3 -> "55000"
                        else -> null
                    }
                throw NucleusException(e.message ?: "cannot open $path", code)
            }
        }

        /**
         * The key (32 bytes) `BACKUP` seals what it writes under, for the
         * databases in this process; null: none any more.  An encrypted
         * database is not backed up without one (`55000`).  `nucleus restore`
         * takes it as `--backup-key`, a file of its 64 hexadecimal digits.
         */
        @JvmStatic
        fun setBackupKey(key: ByteArray?) =
            try {
                Native.setBackupKey(key)
            } catch (e: IOException) {
                throw NucleusException(e.message ?: "the key was not taken", null as String?)
            }

        /** Opens (or makes) the database [name] in the app's files: `files/nucleus/<name>`. */
        @JvmStatic
        @JvmOverloads
        fun open(context: Context, name: String, options: String = "", encryptionKey: ByteArray? = null): Database =
            open(File(File(context.filesDir, "nucleus"), name).also { it.parentFile?.mkdirs() }.path, options, encryptionKey)

        /** The engine's version. */
        @JvmStatic
        val engineVersion: String
            get() = Native.version()
    }

    /** A new session, as [user] (who it runs as: there is no login). */
    @JvmOverloads
    fun connect(user: String = "nucleus", database: String = "nucleus"): NucleusClient {
        val config = Config().user(user).database(database).clientName("nucleus-android")
        return NucleusClient.connect(::session, config)
    }

    /** A session's bytes: a client's, or a cancellation's from another thread (not while it closes). */
    @Synchronized
    private fun session(): NucleusClient.Transport {
        val h = handle
        if (h == 0L) throw IOException("the database is closed")
        val pipe = Session(Native.connect(h))
        return NucleusClient.Transport(pipe.input, pipe.output, pipe)
    }

    /** Closes it: its sessions end, a directory is checkpointed.  Close its clients first. */
    override fun close() {
        val h = synchronized(this) { handle.also { handle = 0 } }
        if (h != 0L) {
            try {
                Native.close(h)
            } catch (e: IOException) {
                throw NucleusException(e.message ?: "cannot close $path", null as String?)
            }
        }
    }
}

/** A session's bytes as streams: what the Java driver reads and writes. */
private class Session(private val conn: Long) : Closeable {
    private val closed = AtomicBoolean()

    val input: InputStream =
        object : InputStream() {
            override fun read(): Int {
                val one = ByteArray(1)
                return if (read(one, 0, 1) < 0) -1 else one[0].toInt() and 0xff
            }

            override fun read(b: ByteArray, off: Int, len: Int): Int {
                if (len == 0) return 0
                if (closed.get()) return -1
                return Native.recv(conn, b, off, len)
            }
        }

    val output: OutputStream =
        object : OutputStream() {
            override fun write(b: Int) = write(byteArrayOf(b.toByte()), 0, 1)

            override fun write(b: ByteArray, off: Int, len: Int) {
                if (closed.get() || Native.send(conn, b, off, len) != 0) throw IOException("the session has ended")
            }
        }

    override fun close() {
        if (closed.compareAndSet(false, true)) Native.disconnect(conn)
    }
}
