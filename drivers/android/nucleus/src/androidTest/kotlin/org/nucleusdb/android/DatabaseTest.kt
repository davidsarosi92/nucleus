// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.android

import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.nucleusdb.NucleusException
import org.nucleusdb.NucleusTest
import java.io.File
import java.util.UUID
import java.util.function.Supplier
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import org.junit.runner.RunWith

/** On a device (or an emulator): the database inside the app's process. */
@RunWith(AndroidJUnit4::class)
class DatabaseTest {
    /** The Java driver's conformance cases, each on a session of the database in memory. */
    @Test
    fun theDriversCasesInMemory() {
        Database.open().use { db ->
            NucleusTest.connector = Supplier { db.connect() }
            assertEquals(17, NucleusTest.runCases())
        }
    }

    /** The same on a directory in the app's files. */
    @Test
    fun theDriversCasesOnADirectory() {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        val name = "cases-${UUID.randomUUID()}"
        Database.open(context, name).use { db ->
            NucleusTest.connector = Supplier { db.connect() }
            assertEquals(17, NucleusTest.runCases())
        }
        File(File(context.filesDir, "nucleus"), name).deleteRecursively()
    }

    /** A directory keeps what was committed: closed, opened again. */
    @Test
    fun aDirectoryKeepsItsData() {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        val name = "kept-${UUID.randomUUID()}"
        Database.open(context, name, "cache=16MB").use { db ->
            db.connect().use { c ->
                c.query("CREATE TABLE notes (id INT PRIMARY KEY, body TEXT)")
                c.executeMany("INSERT INTO notes VALUES ($1, $2)", (1..1000).map { arrayOf<Any>(it, "note $it") })
            }
        }
        Database.open(context, name).use { db ->
            val a = db.connect()
            val b = db.connect()
            assertEquals(listOf<Any>(1000L, "note 999"), a.query("SELECT count(*), max(body) FROM notes").rows()[0])
            // Two sessions, one database: the second sees the first's commit.
            a.query("INSERT INTO notes VALUES (1001, 'from a')")
            assertEquals("from a", b.query("SELECT body FROM notes WHERE id = 1001").rows()[0][0])
            a.close()
            b.close()
        }
        assertTrue(File(File(context.filesDir, "nucleus"), name).deleteRecursively())
    }

    /** Under a key: opened with it alone, nothing in the clear on disk. */
    @Test
    fun aDatabaseUnderAKey() {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        val dir = File(context.filesDir, "key-${UUID.randomUUID()}").also { it.mkdirs() }
        val sealed = File(dir, "sealed").path
        val key = ByteArray(32) { it.toByte() }
        val other = ByteArray(32) { 7 }

        fun refused(
            code: String?,
            what: () -> Unit,
        ) {
            try {
                what()
            } catch (e: NucleusException) {
                assertEquals(e.message, code, e.code())
                return
            }
            fail("not refused: $code")
        }
        refused(null) { Database.open(sealed, "", ByteArray(0)) }
        Database.open(sealed, "", key).use { db ->
            db.connect().use { c ->
                c.query("CREATE TABLE t AS SELECT 'SECRETWORD' AS v")
                refused("28000") { Database.open(sealed) }
                refused("28P01") { Database.open(sealed, "", other) }
                val backup = "BACKUP TO '${dir.path}/backup'"
                refused("55000") { c.query(backup) }
                refused(null) { Database.setBackupKey(ByteArray(5)) }
                Database.setBackupKey(other)
                c.query(backup)
                Database.setBackupKey(null)
            }
        }
        for (f in dir.walk().filter { it.isFile }) {
            assertFalse(f.path, String(f.readBytes(), Charsets.ISO_8859_1).contains("SECRETWORD"))
        }
        refused("28000") { Database.open(sealed) }
        refused("28P01") { Database.open(sealed, "", other) }
        Database.open(sealed, "", key).use { db ->
            db.connect().use { c -> assertEquals("SECRETWORD", c.query("SELECT v FROM t").rows()[0][0]) }
        }
        val plain = File(dir, "plain").path
        Database.open(plain).close()
        refused("55000") { Database.open(plain, "", key) }
        assertTrue(dir.deleteRecursively())
    }

    @Test
    fun aClosedDatabaseRefusesSessions() {
        val db = Database.open()
        db.close()
        try {
            db.connect()
            fail("a session on a closed database")
        } catch (e: NucleusException) {
            assertTrue(e.message!!.contains("closed"))
        }
        assertTrue(Database.engineVersion.isNotEmpty())
    }

    /** A running statement is cancelled from another thread, and that one alone. */
    @Test
    fun aStatementIsCancelled() {
        Database.open().use { db ->
            db.connect().use { c ->
                val token = c.cancelToken()
                var stopped = false
                val t = Thread { Thread.sleep(200); stopped = token.cancel() }
                t.start()
                try {
                    c.query("SELECT count(*) FROM generate_series(1, 100000) a, generate_series(1, 100000) b WHERE a.a + b.b = -1")
                    fail("not cancelled")
                } catch (e: NucleusException) {
                    assertEquals("57014", e.code())
                }
                t.join()
                assertTrue(stopped)
                assertEquals(1, c.query("SELECT 1").rows()[0][0])
                assertFalse(token.cancel())
            }
        }
    }

    /** A device in the app syncs with a server (here another database in the app). */
    @Test
    fun aDeviceSyncsWithAServer() {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        val name = "server-${UUID.randomUUID()}"
        Database.open(context, name, "history=1h").use { serverDb ->
            Database.open().use { deviceDb ->
                val server = serverDb.connect()
                val device = deviceDb.connect()
                server.query("CREATE TABLE todos (id INT PRIMARY KEY, title TEXT, done BOOLEAN)")
                server.query("INSERT INTO todos VALUES (1, 'milk', false), (2, 'eggs', false)")
                device.query("SYNC SHAPE todos AS SELECT * FROM todos")
                device.sync(server)
                assertEquals(listOf<Any>(listOf<Any>("milk"), listOf<Any>("eggs")), device.query("SELECT title FROM todos ORDER BY id").rows())
                // Offline on both sides: the server's write wins the row both changed.
                device.query("UPDATE todos SET done = true WHERE id = 1")
                device.query("UPDATE todos SET title = 'mine' WHERE id = 2")
                server.query("UPDATE todos SET title = 'theirs' WHERE id = 2")
                assertEquals(2L, device.syncPending())
                assertTrue(device.syncSettle(server, 10))
                val sql = "SELECT id, title, done FROM todos ORDER BY id"
                assertEquals(server.query(sql).rows(), device.query(sql).rows())
                assertEquals("23N01", device.query("SELECT code FROM nc_sync_refused").rows()[0][0])
                // One round takes a copy in parts (of a few rows, for tests).
                server.query("CREATE TABLE many (id INT PRIMARY KEY)")
                server.query("INSERT INTO many SELECT g FROM generate_series(1, 20) g")
                server.query("SET sync_changes = 'parts'")
                device.query("SYNC SHAPE many AS SELECT * FROM many")
                device.sync(server)
                assertEquals(20, device.query("SELECT max(id) FROM many").rows()[0][0])
                device.close()
                server.close()
            }
        }
        File(File(context.filesDir, "nucleus"), name).deleteRecursively()
    }
}
