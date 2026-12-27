// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Data;
using System.Data.Common;
using System.Diagnostics;
using System.Net;
using System.Net.Sockets;

namespace Nucleus.Data.Tests;

/// <summary>What is this driver's own: ADO.NET, the pool, cancellation, lost connections.</summary>
internal static partial class Tests
{
    // -------------------------------------------------------- cancellation

    private static async Task Cancels(NucleusConnection c)
    {
        NeedCancel();
        // By a token.
        using (var stop = new CancellationTokenSource(200))
        {
            await using var command = c.CreateCommand(LongQuery);
            var e = await ThrowsAsync<OperationCanceledException>(() => command.ExecuteScalarAsync(stop.Token));
            Equal(stop.Token, e.CancellationToken);
        }
        Equal(1, Scalar(c, "SELECT 1"));
        // By DbCommand.Cancel, from another thread; again, it does nothing.
        using (var command = c.CreateCommand(LongQuery))
        {
            using var timer = new Timer(_ => command.Cancel(), null, 200, Timeout.Infinite);
            Fails("57014", () => command.ExecuteScalar());
            command.Cancel();
            Equal(2, Scalar(c, "SELECT 2"));
        }
        // By its time running out, waiting synchronously and not.
        foreach (bool async in new[] { false, true })
        {
            using var command = c.CreateCommand(LongQuery);
            command.CommandTimeout = 1;
            var clock = Stopwatch.StartNew();
            var e = async
                ? await ThrowsAsync<NucleusException>(() => command.ExecuteScalarAsync(), "57014")
                : Fails("57014", () => command.ExecuteScalar());
            True(e.InnerException is TimeoutException && clock.ElapsedMilliseconds is > 900 and < 8000);
            Equal(3, Scalar(c, "SELECT 3"));
        }
        // The session went on: it is the same one, and in no block.
        Equal(ConnectionState.Open, c.State);
        // In a block, the block has failed.
        using (var t = c.BeginTransaction())
        {
            using var stop = new CancellationTokenSource(100);
            using var command = c.CreateCommand(LongQuery);
            await ThrowsAsync<OperationCanceledException>(() => command.ExecuteScalarAsync(stop.Token));
            Fails("25P02", () => Scalar(c, "SELECT 1"));
        }
        Equal(4, Scalar(c, "SELECT 4"));
    }

    [Test]
    private static async Task Cancellation()
    {
        using var c = Connect();
        await Cancels(c);
    }

    [Test]
    private static async Task Cancellation_over_tls()
    {
        using var c = ConnectTls();
        await Cancels(c);
    }

    [Test]
    private static async Task Cancellation_over_a_unix_socket()
    {
        string path = Need("NUCLEUS_SOCKET");
        using var c = Connect(b => b.Host = path);
        await Cancels(c);
    }

    [Test]
    private static async Task A_late_cancellation_stops_nothing()
    {
        NeedCancel();
        using var c = Connect();
        var session = c.Session!;
        // The protocol's own: a request answered already is not stopped, nor the one after it.
        Equal(1, Scalar(c, "SELECT 1"));
        long first = session.Requests;
        True(!await session.Cancel(first, default));
        var next = c.CreateCommand("SELECT count(*) FROM generate_series(1, 3000000)");
        var running = next.ExecuteScalarAsync();
        for (int i = 0; i < 20 && !running.IsCompleted; i++) True(!await session.Cancel(first, default));
        Equal(3000000L, await running);
        // The driver's: tokens and Cancel that come about when the statement ends, each followed at
        // once by a statement that none of them may stop.
        int stopped = 0;
        for (int i = 0; i < 300; i++)
        {
            using var stop = new CancellationTokenSource();
            using var command = c.CreateCommand("SELECT $1::int", i);
            Task cancel = i % 2 == 0 ? Task.Run(command.Cancel) : Task.Run(stop.Cancel);
            if (i % 3 == 0) await Task.Yield();
            try
            {
                Equal(i, await command.ExecuteScalarAsync(stop.Token));
            }
            catch (Exception e) when (e is OperationCanceledException or NucleusException { SqlState: "57014" })
            {
                stopped++;
            }
            Equal(-i, Scalar(c, "SELECT $1::int", -i));
            await cancel;
            Equal(i, Scalar(c, "SELECT $1::int", i));
        }
        True(c.Session == session, "it is still the same session");
        Console.WriteLine($"        ({stopped} of 300 stopped in time, no statement after them)");
    }

    [Test]
    private static async Task A_reader_is_cancelled_between_rows()
    {
        NeedCancel();
        using var c = Connect();
        using var stop = new CancellationTokenSource();
        await using (var command = c.CreateCommand("SELECT * FROM generate_series(1, 100000000)"))
        await using (var r = await command.ExecuteReaderAsync(stop.Token))
        {
            for (int i = 0; i < 1500; i++) True(await r.ReadAsync(stop.Token));
            stop.Cancel();
            await ThrowsAsync<OperationCanceledException>(async () =>
            {
                while (await r.ReadAsync(stop.Token))
                {
                }
            });
        }
        Equal(1, Scalar(c, "SELECT 1"));
        // While a COPY's data is sent.
        string t = Table();
        Run(c, $"CREATE TABLE {t} (id INT)");
        using var early = new CancellationTokenSource(200);
        static IEnumerable<object?[]> Endless()
        {
            for (int i = 0; ; i++) yield return [i];
        }
        await ThrowsAsync<OperationCanceledException>(() => c.LoadAsync(t, Endless(), null, early.Token));
        Equal(0L, Scalar(c, $"SELECT count(*) FROM {t}"));
        Throws<OperationCanceledException>(() => c.CreateCommand("SELECT 1").ExecuteScalarAsync(new CancellationToken(true)).GetAwaiter().GetResult());
    }

    [Test]
    private static async Task A_server_that_does_not_answer()
    {
        using var silent = new TcpListener(IPAddress.Loopback, 0);
        silent.Start();
        int port = ((IPEndPoint)silent.LocalEndpoint).Port;
        void At(NucleusConnectionStringBuilder b) => (b.Host, b.Port, b.ConnectTimeout) = ("127.0.0.1", port, 1);
        var clock = Stopwatch.StartNew();
        Fails("08001", () => Connect(At));
        await using var c = new NucleusConnection(Settings(At).ConnectionString);
        await ThrowsAsync<NucleusException>(() => c.OpenAsync(), "08001");
        using var stop = new CancellationTokenSource(200);
        await ThrowsAsync<OperationCanceledException>(() => c.OpenAsync(stop.Token));
        True(clock.ElapsedMilliseconds < 6000);
        silent.Stop();
        Fails("08001", () => Connect(At));
    }

    // ----------------------------------------------------- lost connections

    [Test]
    private static void A_result_is_never_cut_short()
    {
        using var proxy = new Proxy();
        foreach (int left in new[] { 100, 20_000, 300_000 })
        {
            proxy.Left = long.MaxValue;
            using var c = Connect(b => (b.Host, b.Port) = ("127.0.0.1", proxy.Port));
            using var command = c.CreateCommand("SELECT g, 'some text' FROM generate_series(1, 100000) g");
            proxy.Left = left;
            int rows = 0;
            Fails("08006", () =>
            {
                using var r = command.ExecuteReader();
                while (r.Read()) rows++;
            });
            True(rows < 100000);
            Equal(ConnectionState.Broken, c.State);
            Fails("08006", () => Scalar(c, "SELECT 1"));
            proxy.Left = long.MaxValue;
            c.Close();
            c.Open();
            Equal(1, Scalar(c, "SELECT 1"));
        }
        // An error after the first rows.
        using var d = Connect();
        int before = 0;
        Fails("22012", () =>
        {
            using var command = d.CreateCommand("SELECT 1 / (5000 - g) FROM generate_series(1, 6000) g");
            using var r = command.ExecuteReader();
            while (r.Read()) before++;
        });
        True(before is > 0 and < 5000);
        Equal(1, Scalar(d, "SELECT 1"));
    }

    [Test]
    private static void A_transaction_lost_with_its_connection()
    {
        using var proxy = new Proxy();
        string t = Table();
        using var watch = Connect();
        Run(watch, $"CREATE TABLE {t} (id INT)");
        // A cluster's connection finds a server again, and no statement of the lost block runs there.
        using var c = Connect(b => (b.Host, b.Port) = ($"127.0.0.1:{proxy.Port},127.0.0.1:{proxy.Port}", proxy.Port));
        var tx = c.BeginTransaction();
        Run(c, $"INSERT INTO {t} VALUES (1)");
        proxy.Cut();
        Fails("08006", () => Run(c, $"INSERT INTO {t} VALUES (2)"));
        Fails("08007", () => Run(c, $"INSERT INTO {t} VALUES (3)"));
        Fails("08007", tx.Commit);
        tx.Dispose();
        Run(c, $"INSERT INTO {t} VALUES (4)");
        Equal(new object[] { new object[] { 4 } }, Rows(watch, $"SELECT id FROM {t}"));
        // By SQL's own BEGIN: said once.
        Run(c, "BEGIN");
        proxy.Cut();
        Fails("08006", () => Run(c, $"INSERT INTO {t} VALUES (5)"));
        Fails("08007", () => Run(c, $"INSERT INTO {t} VALUES (6)"));
        Run(c, $"INSERT INTO {t} VALUES (7)");
        Equal(2L, Scalar(watch, $"SELECT count(*) FROM {t}"));
    }

    // ------------------------------------------------------------- results

    [Test]
    private static void Reading_a_result()
    {
        using var c = Connect(b => b.FetchSize = 10);
        // Fewer than a batch, a batch, more: all of them, and the memory of a batch.
        foreach (int n in new[] { 0, 1, 9, 10, 11, 20, 1005 }) Equal(n, Rows(c, $"SELECT * FROM generate_series(1, {n})").Count);
        using (var command = c.CreateCommand("SELECT * FROM generate_series(1, 1000000000)"))
        using (var r = command.ExecuteReader())
        {
            for (int i = 1; i <= 25; i++) True(r.Read() && r.GetInt64(0) == i);
            // One at a time.
            Throws<InvalidOperationException>(() => Scalar(c, "SELECT 1"));
            Equal(ConnectionState.Open | ConnectionState.Fetching, c.State);
        }
        Equal(1, Scalar(c, "SELECT 1"));
        using (var command = c.CreateCommand("SELECT 1 AS a, NULL::int AS b"))
        using (var r = command.ExecuteReader(CommandBehavior.CloseConnection))
        {
            Throws<InvalidOperationException>(() => r.GetValue(0));
            r.Read();
            True(r.IsDBNull(1) && r.GetFieldValue<int?>(1) is null);
            Throws<InvalidCastException>(() => r.GetInt32(1));
            Equal(1, r.GetOrdinal("B"));
            Throws<IndexOutOfRangeException>(() => r.GetOrdinal("c"));
            Equal(-1, r.RecordsAffected);
            Equal("b", r.GetColumnSchema()[1].ColumnName);
            Equal(typeof(int), r.GetSchemaTable()!.Rows[0]["DataType"]);
        }
        Equal(ConnectionState.Closed, c.State);
        c.Open();
        using var table = new DataTable();
        using (var command = c.CreateCommand("SELECT g AS id, 'x' AS name FROM generate_series(1, 25) g"))
        using (var r = command.ExecuteReader()) table.Load(r);
        Equal(25, table.Rows.Count);
        True(c.GetSchema("Tables").Columns.Count == 2 && c.GetSchema().Rows.Count == 7);
        string view = Table();
        try { Run(c, $"CREATE VIEW {view} AS SELECT 1 AS id, 'x' AS name"); }
        catch (NucleusException e) when (e.SqlState == "42601") { return; } // from before 0.5.0
        Equal(1, c.GetSchema("Views", [view]).Rows.Count);
        Equal(2, c.GetSchema("ViewColumns", [view]).Rows.Count);
        Run(c, $"DROP VIEW {view}");
        // Another database of the server: listed, entered by its name, its own tables.
        string shop = Table(), sold = Table();
        Run(c, $"CREATE DATABASE {shop}");
        try
        {
            Equal(1, c.GetSchema("Databases", [shop]).Rows.Count);
            using (var there = Connect(b => { b.Database = shop; b.Pooling = false; }))
            {
                Equal(shop, there.Database);
                Equal(shop, Scalar(there, "SELECT current_database()"));
                Run(there, $"CREATE TABLE {sold} (id int); INSERT INTO {sold} VALUES (1), (2)");
                Equal(2L, Scalar(there, $"SELECT count(*) FROM {sold}"));
                Equal(1, there.GetSchema("Tables", [sold]).Rows.Count);
            }
            Equal(0, c.GetSchema("Tables", [sold]).Rows.Count);
            Equal(2L, Scalar(c, $"SELECT count(*) FROM {shop}.public.{sold}"));
        }
        finally { Run(c, $"DROP DATABASE {shop} WITH (FORCE)"); }
    }

    [Test]
    private static void Statements_after_a_result_run()
    {
        string t = Table();
        using var c = Connect();
        Run(c, $"CREATE TABLE {t} (id INT PRIMARY KEY)");
        using (var command = c.CreateCommand($"SELECT 1; INSERT INTO {t} VALUES (1), (2); INSERT INTO {t} VALUES (3)"))
        {
            var r = command.ExecuteReader();
            r.Close();
            Equal(3, r.RecordsAffected);
        }
        Equal(3L, Scalar(c, $"SELECT count(*) FROM {t}"));
        // Their error is not lost with the reader.
        Fails("23505", () =>
        {
            using var command = c.CreateCommand($"SELECT 1; INSERT INTO {t} VALUES (1)");
            using var r = command.ExecuteReader();
        });
        // With parameters, each statement takes its own.
        using (var command = c.CreateCommand($"INSERT INTO {t} VALUES ($2); INSERT INTO {t} VALUES ($1), ($2 + 1); SELECT $1 + $2", 10, 20))
        using (var r = command.ExecuteReader())
        {
            True(r.Read());
            Equal(30, r.GetInt32(0));
            Equal(3, r.RecordsAffected);
        }
        Equal(6L, Scalar(c, $"SELECT count(*) FROM {t}"));
    }

    [Test]
    private static void Named_parameters()
    {
        using var c = Connect();
        using (var command = new NucleusCommand("SELECT @a + @b, @A, '@a', \"@b\" /* @a /* @c */ FROM (SELECT 1 AS \"@b\") x -- @a", c))
        {
            command.Parameters.AddWithValue("@b", 2);
            command.Parameters.AddWithValue("a", 40);
            command.Parameters.AddWithValue("unused", "x");
            using var r = command.ExecuteReader();
            r.Read();
            Equal(new object[] { 42L, 40L, "@a", 1 }, Enumerable.Range(0, 4).Select(r.GetValue).ToArray());
        }
        using var missing = new NucleusCommand("SELECT @a, @c", c);
        missing.Parameters.AddWithValue("a", 1);
        Throws<InvalidOperationException>(() => missing.ExecuteScalar());

        static string[] Parsed(string sql, params string[] names)
        {
            var p = new NucleusParameterCollection();
            foreach (string n in names) p.AddWithValue(n, null);
            return SqlText.Parse(sql, p, null, out _).Select(r => $"{r.Sql} | {r.Parameters.Count}").ToArray();
        }
        Equal(new[] { "a = $1 AND b = $2 OR a = $1 | 2" }, Parsed("a = @x AND b = @y OR a = @x", "y", "x"));
        Equal(new[] { "SELECT $1 | 1", " SELECT ';', $1 | 1" }, Parsed("SELECT @x; SELECT ';', @y;", "x", "y"));
        Equal(new[] { @"SELECT E'\'@x', 'a''@x', $t$ $$ @x $t$, $1 | 1" }, Parsed(@"SELECT E'\'@x', 'a''@x', $t$ $$ @x $t$, @x", "x"));
        Equal(new[] { "SELECT doc @> $1, a <@ $1, @@x, abs(@ v) | 1" }, Parsed("SELECT doc @> @x, a <@ @x, @@x, abs(@ v)", "x"));
        Equal(new[] { "SELECT a$1, $1::text | 1" }, Parsed("SELECT a$1, @p1::text", "p1"));
        Equal(new[] { "SELECT @x | 0" }, Parsed("SELECT @x"));
        Equal(new[] { "SELECT $2, $1 | 2" }, Parsed("SELECT $2, $1", "", ""));
        Equal(new[] { "SELECT 1 | 0", " SELECT $1 | 1" }, Parsed("SELECT 1; SELECT $2; -- end", "", ""));
        foreach (string yes in new[] { "ROLLBACK", "  rollback;", "Abort", "\nROLLBACK WORK" }) True(SqlText.IsRollback(yes));
        foreach (string no in new[] { "INSERT INTO t VALUES (1)", "rollbacks", "COMMIT", "", "SELECT 'rollback'" }) True(!SqlText.IsRollback(no));
    }

    // -------------------------------------------------- transactions, batches

    [Test]
    private static async Task Transactions()
    {
        string t = Table();
        using NucleusConnection c = Connect(), other = Connect();
        Run(c, $"CREATE TABLE {t} (id INT PRIMARY KEY)");
        long Count() => (long)Scalar(c, $"SELECT count(*) FROM {t}")!;
        using (var tx = c.BeginTransaction())
        {
            Run(c, $"INSERT INTO {t} VALUES (1)");
            True(c.InTransaction);
            Throws<InvalidOperationException>(() => c.BeginTransaction());
            tx.Commit();
            Equal(null, tx.Connection);
            Throws<InvalidOperationException>(tx.Commit);
        }
        await using (await c.BeginTransactionAsync()) Run(c, $"INSERT INTO {t} VALUES (2)");
        Equal(1L, Count());
        // Savepoints; a failure after one is taken back with it.
        await using (var tx = await c.BeginTransactionAsync(IsolationLevel.Serializable))
        {
            Equal(IsolationLevel.Serializable, tx.IsolationLevel);
            Equal("serializable", Scalar(c, "SHOW transaction_isolation"));
            Run(c, $"INSERT INTO {t} VALUES (2)");
            await tx.SaveAsync("a \"point\"");
            Fails("23505", () => Run(c, $"INSERT INTO {t} VALUES (2)"));
            Fails("25P02", () => Scalar(c, "SELECT 1"));
            await tx.RollbackAsync("a \"point\"");
            Run(c, $"INSERT INTO {t} VALUES (3)");
            await tx.ReleaseAsync("a \"point\"");
            await tx.CommitAsync();
        }
        Equal(3L, Count());
        // A failed block's commit is no commit.
        using (var tx = c.BeginTransaction())
        {
            Run(c, $"INSERT INTO {t} VALUES (4)");
            Throws<NucleusException>(() => Run(c, "SELECT 1 / 0"));
            Fails("25P02", tx.Commit);
        }
        Equal(3L, Count());
        using (c.BeginTransaction(IsolationLevel.Unspecified, readOnly: true)) Fails("25006", () => Run(c, $"INSERT INTO {t} VALUES (5)"));
        Throws<NotSupportedException>(() => c.BeginTransaction(IsolationLevel.Chaos));
        // A conflict says so, and may be tried again.
        using (var tx = c.BeginTransaction())
        {
            Count();
            Run(other, $"UPDATE {t} SET id = 30 WHERE id = 3");
            var e = Fails("40001", () =>
            {
                Run(c, $"UPDATE {t} SET id = 31 WHERE id = 3");
                tx.Commit();
            });
            True(e.IsTransient);
        }
        // Disposed with a reader open.
        var open = c.BeginTransaction();
        var reader = c.CreateCommand("SELECT * FROM generate_series(1, 100000)").ExecuteReader();
        reader.Read();
        open.Dispose();
        True(reader.IsClosed && !c.InTransaction);
        using (new System.Transactions.TransactionScope())
        {
            Throws<NotSupportedException>(() => Connect());
            Connect(b => b.Enlist = false).Dispose();
        }
    }

    [Test]
    private static async Task Batches()
    {
        string t = Table();
        using var c = Connect();
        Run(c, $"CREATE TABLE {t} (id INT PRIMARY KEY, s TEXT)");
        await using (var b = c.CreateBatch())
        {
            b.Add($"INSERT INTO {t} VALUES ($1, 'a'), ($2, 'b')", 1, 2);
            b.Add($"SELECT s FROM {t} ORDER BY id");
            var named = b.Add($"UPDATE {t} SET s = @s");
            named.Parameters.AddWithValue("s", "c");
            b.Add("SELECT 7");
            await using var r = await b.ExecuteReaderAsync();
            True(await r.ReadAsync() && r.GetString(0) == "a" && await r.ReadAsync() && !await r.ReadAsync());
            True(await r.NextResultAsync() && await r.ReadAsync() && r.GetInt32(0) == 7);
            True(!await r.NextResultAsync());
            Equal(4, r.RecordsAffected);
            Equal(new[] { 2, -1, 2, -1 }, b.BatchCommands.Items.Select(x => x.RecordsAffected).ToArray());
        }
        // All or none, and which one failed.
        using (var b = c.CreateBatch())
        {
            b.Add($"INSERT INTO {t} VALUES (3, 'x')");
            var bad = b.Add($"INSERT INTO {t} VALUES (1, 'x')");
            b.Add($"INSERT INTO {t} VALUES (4, 'x')");
            True(Fails("23505", () => b.ExecuteNonQuery()).BatchCommand == bad);
        }
        Equal(2L, Scalar(c, $"SELECT count(*) FROM {t}"));
        True(!c.InTransaction);
        // More than the sockets' buffers hold, both ways: the pipeline does not lock up.
        using (var b = c.CreateBatch())
        {
            string text = new('y', 5000);
            for (int i = 0; i < 2000; i++) b.Add("SELECT $1::int, $2", i, text);
            using var r = b.ExecuteReader();
            int n = 0;
            do
            {
                True(r.Read() && r.GetInt32(0) == n && r.GetString(1).Length == 5000);
                n++;
            }
            while (r.NextResult());
            Equal(2000, n);
        }
    }

    [Test]
    private static async Task Execute_many()
    {
        string t = Table();
        using var c = Connect();
        Run(c, $"CREATE TABLE {t} (id INT PRIMARY KEY)");
        string insert = $"INSERT INTO {t} VALUES ($1)";
        Equal(5000L, await c.ExecuteManyAsync(insert, Enumerable.Range(1, 5000).Select(i => new object?[] { i })));
        // All or none: an error of the server's, one of the rows', a value that cannot be sent.
        Fails("23505", () => c.ExecuteMany(insert, Enumerable.Range(4990, 5000).Reverse().Select(i => new object?[] { i })));
        static IEnumerable<object?[]> Failing()
        {
            for (int i = 6000; i < 9000; i++) yield return [i];
            throw new InvalidDataException("mine");
        }
        Throws<InvalidDataException>(() => c.ExecuteMany(insert, Failing()));
        Throws<Exception>(() => c.ExecuteMany(insert, [[7000], [new Version(1, 2)]]));
        Equal(0L, c.ExecuteMany(insert, []));
        True(!c.InTransaction);
        Equal(5000L, Scalar(c, $"SELECT count(*) FROM {t}"));
        // In the caller's transaction: that one's to end.
        using (c.BeginTransaction()) Equal(2L, c.ExecuteMany(insert, [[6000], [6001]]));
        Equal(5000L, Scalar(c, $"SELECT count(*) FROM {t}"));
        if (Env("NUCLEUS_NO_CANCEL") is not null) return;
        // Cancelled on its way: none.
        using var stop = new CancellationTokenSource(50);
        static IEnumerable<object?[]> Endless()
        {
            for (int i = 10000; ; i++) yield return [i];
        }
        await ThrowsAsync<OperationCanceledException>(() => c.ExecuteManyAsync(insert, Endless(), stop.Token));
        True(!c.InTransaction);
        Equal(5000L, Scalar(c, $"SELECT count(*) FROM {t}"));
    }

    // ------------------------------------------------------------ the pool

    [Test]
    private static async Task A_pooled_connection_comes_back_clean()
    {
        string t = Table();
        await using var source = new NucleusDataSource(Settings(b => (b.Pooling, b.MaxPoolSize, b.ConnectTimeout) = (true, 1, 1)));
        long id;
        await using (var c = await source.OpenConnectionAsync())
        {
            id = c.SessionId;
            Run(c, $"CREATE TABLE {t} (id INT)");
            Run(c, "SET timezone = 'Asia/Tokyo'");
            await c.SubscribeAsync($"SELECT count(*) FROM {t}");
            // Left open: a transaction, and a reader in it.
            await c.BeginTransactionAsync();
            Run(c, $"INSERT INTO {t} VALUES (1)");
            var r = c.CreateCommand("SELECT * FROM generate_series(1, 1000000)").ExecuteReader();
            r.Read();
            // All lent: another waits, and is told.
            await ThrowsAsync<NucleusException>(async () => await source.OpenConnectionAsync(), "53300");
        }
        Equal((1, 0), source.Statistics);
        await using (var c = await source.OpenConnectionAsync())
        {
            Equal(id, c.SessionId);
            True(!c.InTransaction);
            if (!Older) True((string?)Scalar(c, "SHOW timezone") != "Asia/Tokyo");
            Equal(0L, Scalar(c, $"SELECT count(*) FROM {t}"));
            Fails("42704", () => Run(c, "CHANGES nc_live_net_1"));
            // Broken: not lent again.
            c.Session!.Abort();
        }
        Equal((0, 0), source.Statistics);
        // A command of the source's own.
        await using (var command = source.CreateCommand("SELECT $1::int + 1", 1)) Equal(2, await command.ExecuteScalarAsync());
        await using (var command = source.CreateCommand("SELECT 1"))
        {
            await using (var r = await command.ExecuteReaderAsync())
            {
                Equal((0, 1), source.Statistics);
                True(await r.ReadAsync());
            }
            Equal((1, 0), source.Statistics);
        }
        await using (var batch = source.CreateBatch())
        {
            batch.Add("SELECT 5");
            Equal(5, await batch.ExecuteScalarAsync());
        }
        Equal((1, 0), source.Statistics);
        source.Dispose();
        await ThrowsAsync<ObjectDisposedException>(async () => await source.OpenConnectionAsync());
    }

    [Test]
    private static async Task The_pool_under_load()
    {
        using var proxy = new Proxy();
        await using var source = new NucleusDataSource(Settings(b => (b.Port, b.Pooling, b.MaxPoolSize) = (proxy.Port, true, 4)));
        async Task Work(int n)
        {
            for (int i = 0; i < 25; i++)
            {
                await using var command = source.CreateCommand("SELECT $1::int", n * 100 + i);
                Equal(n * 100 + i, await command.ExecuteScalarAsync());
            }
        }
        await Task.WhenAll(Enumerable.Range(0, 20).Select(Work));
        True(source.Statistics is { Lent: 0, Idle: > 0 and <= 4 });
        // The server hangs up on the idle ones: seen before they are lent.
        proxy.Cut();
        await Task.Delay(50);
        await Work(1);
        // By lifetime, and by hand.
        await using var brief = new NucleusDataSource(Settings(b => (b.Pooling, b.ConnectionLifetime, b.MinPoolSize) = (true, 1, 2)));
        long id;
        await using (var c = await brief.OpenConnectionAsync()) id = c.SessionId;
        await Task.Delay(1100);
        await using (var c = await brief.OpenConnectionAsync()) True(c.SessionId != id);
        for (int i = 0; i < 100 && brief.Statistics.Idle < 2; i++) await Task.Delay(20);
        Equal(2, brief.Statistics.Idle);
        brief.Clear();
        Equal(0, brief.Statistics.Idle);
        // By connection string.
        string settings = Settings(b => (b.Pooling, b.ApplicationName) = (true, "shared")).ConnectionString;
        NucleusConnection one = new(settings), two = new(settings);
        one.Open();
        id = one.SessionId;
        one.Close();
        two.Open();
        Equal(id, two.SessionId);
        two.Close();
        NucleusConnection.ClearPool(one);
        two.Open();
        True(id != two.SessionId);
        two.Dispose();
        NucleusConnection.ClearAllPools();
    }

    // ----------------------------------------------------------- settings

    [Test]
    private static void Connection_strings()
    {
        var b = new NucleusConnectionStringBuilder("nucleus://u:p%40@a:1,b:2,[::1]:3/db?target=replica&load_balance=random");
        Equal(("u", "p@", "db", NucleusTarget.Replica, true, true), (b.Username, b.Password, b.Database, b.Target, b.LoadBalance, b.IsCluster));
        Equal(3, b.Servers().Count);
        b = new NucleusConnectionStringBuilder("Server=h;User Id=u;Password='a;b';Pooling=false;Command Timeout=7");
        Equal(("h", "u", "a;b", false, 7), (b.Host, b.Username, b.Password, b.Pooling, b.CommandTimeout));
        Equal(b.ConnectionString, new NucleusConnectionStringBuilder(b.ConnectionString).ConnectionString);
        Throws<ArgumentException>(() => new NucleusConnectionStringBuilder("Hots=h"));
        // Not shown once it is open.
        using var c = new NucleusConnection(Settings(x => x.Password = "nucleus").ConnectionString);
        True(c.ConnectionString.Contains("Password", StringComparison.OrdinalIgnoreCase));
        c.Open();
        True(!c.ConnectionString.Contains("Password", StringComparison.OrdinalIgnoreCase));
        c.Close();
        c.Open();
        Equal(1, Scalar(c, "SELECT 1"));
        True(c.ServerVersion.Split('.').Length == 3);
    }

    [Test]
    private static void Targets()
    {
        True(Throws<NucleusException>(() => Connect(b => (b.Target, b.FailoverTimeout, b.ConnectTimeout) = (NucleusTarget.Replica, 1, 1))).Message.Contains("primary"));
        using (var c = Connect(b => b.Target = NucleusTarget.PreferReplica)) Equal(NucleusServerRole.Primary, c.ServerRole);
        using (var c = Connect(b => b.Target = NucleusTarget.Any)) Equal(1, Scalar(c, "SELECT 1"));
        // One of the servers not there: passed by.
        var s = Settings();
        using (var c = Connect(b => (b.Host, b.LoadBalance) = ($"127.0.0.1:1,{s.Host}:{s.Port}", true))) Equal(1, Scalar(c, "SELECT 1"));
    }

    [Test]
    private static async Task By_ADO_NET_alone()
    {
        string t = Table();
        DbProviderFactory f = NucleusFactory.Instance;
        await using DbDataSource source = f.CreateDataSource(Settings().ConnectionString);
        await using DbConnection c = await source.OpenConnectionAsync();
        await using DbCommand create = c.CreateCommand();
        create.CommandText = $"CREATE TABLE {t} (id INT, name TEXT)";
        Equal(-1, await create.ExecuteNonQueryAsync());
        await using (DbTransaction tx = await c.BeginTransactionAsync())
        {
            await using DbCommand insert = c.CreateCommand();
            insert.Transaction = tx;
            insert.CommandText = $"INSERT INTO {t} VALUES (@id, @name)";
            DbParameter id = insert.CreateParameter(), name = insert.CreateParameter();
            (id.ParameterName, id.DbType, id.Value) = ("@id", DbType.Int32, 5);
            (name.ParameterName, name.Value) = ("name", DBNull.Value);
            insert.Parameters.Add(id);
            insert.Parameters.Add(name);
            Equal(1, await insert.ExecuteNonQueryAsync());
            await tx.CommitAsync();
        }
        await using DbCommand select = source.CreateCommand($"SELECT * FROM {t}");
        await using DbDataReader r = await select.ExecuteReaderAsync();
        True(await r.ReadAsync() && r.GetInt32(0) == 5 && await r.IsDBNullAsync(1));
        True(c.CanCreateBatch && c.CreateBatch() is NucleusBatch && f.CanCreateBatch);
    }

    /// <summary>
    /// A primary and two replicas (scripts/cluster-tests.sh): the target settled on, one's writes
    /// read on a replica, the new primary found once the first is killed.
    /// </summary>
    [Test]
    private static async Task A_failover()
    {
        string servers = Need("NUCLEUS_CLUSTER");
        int primary = int.Parse(Need("NUCLEUS_CLUSTER_PRIMARY_PID"));
        string first = servers.Split(',')[0];
        string backwards = string.Join(',', servers.Split(',').Reverse());
        NucleusConnection To(string hosts, NucleusTarget target)
        {
            var c = new NucleusConnection($"Host={hosts};Username=nucleus;Password=nucleus;Pooling=false;Target={target}");
            c.Open();
            return c;
        }
        using NucleusConnection writer = To(backwards, NucleusTarget.Primary), txn = To(backwards, NucleusTarget.Primary), reader = To(servers, NucleusTarget.Replica);
        Equal(first, writer.DataSource);
        Equal((NucleusServerRole.Primary, NucleusServerRole.Replica), (writer.ServerRole, reader.ServerRole));
        string t = Table();
        Run(writer, $"CREATE TABLE {t} (id BIGINT PRIMARY KEY)");
        Run(writer, $"INSERT INTO {t} VALUES (1)");
        ulong commit = writer.LastCommit;
        True(commit > 0 && await reader.WaitForCommitAsync(commit, TimeSpan.FromSeconds(5)));
        Equal(1L, Scalar(reader, $"SELECT count(*) FROM {t}"));
        var tx = txn.BeginTransaction();
        Run(txn, $"INSERT INTO {t} VALUES (100)");
        Process.GetProcessById(primary).Kill();
        bool ok = false;
        for (int i = 2; i < 5 && !ok; i++)
        {
            try
            {
                Run(writer, $"INSERT INTO {t} VALUES ({i})");
                ok = true;
            }
            catch (NucleusException e)
            {
                Console.WriteLine($"        after the kill: {e.Message}");
            }
        }
        True(ok && writer.DataSource != first && writer.ServerRole == NucleusServerRole.Primary && writer.LastCommit > commit);
        Fails("08006", () => Run(txn, $"INSERT INTO {t} VALUES (101)"));
        Fails("08007", () => Run(txn, $"INSERT INTO {t} VALUES (102)"));
        tx.Rollback();
        Run(txn, $"INSERT INTO {t} VALUES (103)");
        Equal(0L, Scalar(txn, $"SELECT count(*) FROM {t} WHERE id BETWEEN 100 AND 102"));
        // The new primary alone loses its lease and refuses writes (25006): the statement refused is
        // to run on the primary looked for anew, and there is none.
        if (Env("NUCLEUS_CLUSTER_PIDS")?.Split(',') is not { } pids) return;
        string[] all = servers.Split(',');
        using var lone = new NucleusConnection($"Host={backwards};Username=nucleus;Password=nucleus;Pooling=false;Failover Timeout=2");
        lone.Open();
        Equal(writer.DataSource, lone.DataSource);
        Process.GetProcessById(int.Parse(pids[all[1] == writer.DataSource ? 2 : 1])).Kill();
        string? state = null;
        for (int i = 0; i < 100 && state is null; i++)
        {
            try
            {
                Run(lone, $"INSERT INTO {t} VALUES ({1000 + i})");
                await Task.Delay(100);
            }
            catch (NucleusException e)
            {
                state = e.SqlState;
                Console.WriteLine($"        alone: {e.Message}");
            }
        }
        True(state is not null and not "25006");
    }
}
