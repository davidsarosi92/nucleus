// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Collections;
using System.Net;
using System.Runtime.Serialization;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;

namespace Nucleus.Data.Tests;

/// <summary>The cases that every driver has (drivers/python/tests/test_nucleus.py).</summary>
internal static partial class Tests
{
    private enum Mood
    {
        [EnumMember(Value = "sad")] Sad,
        [EnumMember(Value = "happy")] Happy,
    }

    [Test]
    private static void Types_both_ways()
    {
        string t = Table();
        using var c = Connect();
        Run(c, $"CREATE TABLE {t} (id BIGINT PRIMARY KEY, b BOOLEAN, f FLOAT, s TEXT, n NUMERIC(10, 2), d DATE, ts TIMESTAMP, tz TIMESTAMPTZ, iv INTERVAL, tags TEXT[])");
        object?[] row =
        [
            1L, true, 0.5, "héllo", 123.45m, new DateOnly(2024, 2, 29), new DateTime(2024, 3, 10, 14, 5, 6, 500),
            new DateTimeOffset(2024, 3, 10, 12, 0, 0, TimeSpan.Zero), new NucleusInterval(1, 2, 3_000_000), new[] { "a", null, "c" },
        ];
        Equal(1, Run(c, $"INSERT INTO {t} VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)", row));
        using (var command = c.CreateCommand($"SELECT * FROM {t}"))
        using (var r = command.ExecuteReader())
        {
            True(r.HasRows && r.Read());
            for (int i = 0; i < row.Length; i++)
            {
                Equal(row[i], r.GetValue(i));
                Equal(r.GetFieldType(i), r.GetValue(i).GetType());
            }
            Equal("numeric", r.GetDataTypeName(4));
            Equal("date", r.GetDataTypeName(5));
            Equal("text[]", r.GetDataTypeName(9));
            Equal(123.45m, r.GetDecimal(4));
            Equal(1, r.GetInt32(0));
            Equal(new DateTime(2024, 2, 29), r.GetDateTime(5));
            Equal(DateTimeKind.Unspecified, r.GetDateTime(6).Kind);
            Equal(DateTimeKind.Utc, r.GetDateTime(7).Kind);
            Equal("héllo", r["S"]);
            Equal(new List<string?> { "a", null, "c" }, r.GetFieldValue<List<string?>>(9));
            True(!r.Read() && !r.Read());
        }
        Run(c, $"INSERT INTO {t} (id, iv) VALUES ($1, $2)", 1L << 62, TimeSpan.FromDays(1) + TimeSpan.FromSeconds(5));
        Equal(new object?[] { null, new NucleusInterval(0, 1, 5_000_000) }, Rows(c, $"SELECT b, iv FROM {t} WHERE id = $1", 1L << 62)[0]);
        Equal(1L, Scalar(c, $"SELECT id FROM {t} WHERE d = $1", "2024-02-29"));
        Equal(new object?[] { 2.50m, 3.5m }, Rows(c, "SELECT 1.50 + 1, 7 / 2.0")[0]);
        // Arrays of the numbers and dates, and a time zone's time as its instant.
        Equal(new int?[] { 1, null, 3 }, Scalar(c, "SELECT $1::int[]", new int?[] { 1, null, 3 }));
        Equal(new[] { 1.5m, 2m }, Rows(c, "SELECT $1::numeric[]", new[] { 1.5m, 2m })[0][0]);
        Equal(new DateTimeOffset(2024, 1, 1, 10, 0, 0, TimeSpan.Zero), Scalar(c, "SELECT $1", new DateTimeOffset(2024, 1, 1, 12, 0, 0, TimeSpan.FromHours(2))));
        Equal(new DateTimeOffset(2024, 1, 1, 10, 0, 0, TimeSpan.Zero), Scalar(c, "SELECT $1", new DateTime(2024, 1, 1, 10, 0, 0, DateTimeKind.Utc)));
        Equal(DBNull.Value, Scalar(c, "SELECT $1::int", (object?)null));
        Equal(null, Scalar(c, "SELECT 1 WHERE false"));
    }

    [Test]
    private static void Numeric_is_exact()
    {
        using var c = Connect();
        // More digits than a decimal has: a type of its own, never a rounded one.
        const string Wide = "12345678901234567890123456789012345.678";
        var wide = NucleusNumeric.Parse(Wide);
        object? got = Scalar(c, $"SELECT {Wide}::numeric(38, 3)");
        Equal(wide, got);
        Equal(Wide, got!.ToString());
        Equal(wide, Scalar(c, "SELECT $1::numeric(38, 3)", wide));
        using (var command = c.CreateCommand($"SELECT {Wide}::numeric(38, 3), 1.5, 5000000000"))
        using (var r = command.ExecuteReader())
        {
            r.Read();
            Throws<OverflowException>(() => r.GetDecimal(0));
            Equal(wide, r.GetFieldValue<NucleusNumeric>(0));
            Throws<InvalidCastException>(() => r.GetInt32(1));
            Throws<InvalidCastException>(() => r.GetDouble(1));
            Throws<OverflowException>(() => r.GetInt32(2));
        }
        foreach (decimal d in new[] { decimal.MaxValue, decimal.MinValue, 0.0000000000000000000000000001m, -1.10m, 0m }) Equal(d, Scalar(c, "SELECT $1", d));
    }

    [Test]
    private static void Uuid()
    {
        string t = Table();
        var u = Guid.Parse("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11");
        using var c = Connect();
        Run(c, $"CREATE TABLE {t} (id UUID PRIMARY KEY, n INT)");
        Run(c, $"INSERT INTO {t} VALUES ($1, 1)", u);
        var row = Rows(c, $"SELECT id, id::text, gen_random_uuid() FROM {t}")[0];
        Equal(u, row[0]);
        Equal(u.ToString(), row[1]);
        Equal('4', ((Guid)row[2]!).ToString()[14]);
        Equal(1, Scalar(c, $"SELECT n FROM {t} WHERE id = $1", u.ToString().ToUpperInvariant()));
    }

    [Test]
    private static void Json()
    {
        string t = Table();
        using var c = Connect();
        Run(c, $"CREATE TABLE {t} (id INT PRIMARY KEY, doc JSON)");
        c.ExecuteMany($"INSERT INTO {t} VALUES ($1, $2)",
        [
            [1, JsonNode.Parse("""{"name": "Ann", "tags": ["a", "b"], "n": 2.5}""")],
            [2, new NucleusJson("[1, \"two\", null]")],
            [3, "\"just text\""],
            [4, null],
        ]);
        using (var command = c.CreateCommand($"SELECT doc, doc::text FROM {t} ORDER BY id"))
        using (var r = command.ExecuteReader())
        {
            r.Read();
            Equal("json", r.GetDataTypeName(0));
            Equal("""{"n": 2.5, "name": "Ann", "tags": ["a", "b"]}""", r.GetString(1));
            Equal("Ann", (string?)r.GetFieldValue<JsonNode>(0)["name"]);
            Equal(2.5, r.GetFieldValue<JsonElement>(0).GetProperty("n").GetDouble());
            r.Read();
            Equal("two", (string?)r.GetFieldValue<JsonArray>(0)[1]);
            r.Read();
            Equal("\"just text\"", r.GetString(0));
            r.Read();
            True(r.IsDBNull(0));
        }
        Fails("22P02", () => Scalar(c, "SELECT '{bad'::json"));
    }

    [Test]
    private static void JsonAndUuidArrays()
    {
        string t = Table();
        using var c = Connect();
        try
        {
            Scalar(c, "SELECT ARRAY['1'::json]");
        }
        catch (NucleusException e) when (e.SqlState == "0A000")
        {
            return; // (They came with 0.5.0.)
        }
        var u = Guid.Parse("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11");
        Run(c, $"CREATE TABLE {t} (docs JSON[], ids UUID[])");
        c.ExecuteMany($"INSERT INTO {t} VALUES ($1, $2)",
            [[new object?[] { new NucleusJson("{\"a\": [1, \"x\"]}"), null, new NucleusJson("2") }, new Guid?[] { u, null }]]);
        using var command = c.CreateCommand($"SELECT docs, ids FROM {t}");
        using var r = command.ExecuteReader();
        r.Read();
        Equal(new string?[] { "{\"a\": [1, \"x\"]}", null, "2" }, (string?[])r.GetValue(0));
        Equal("x", (string?)r.GetFieldValue<JsonNode[]>(0)[0]["a"]![1]);
        Equal(new Guid?[] { u, null }, (Guid?[])r.GetValue(1));
        Equal(new Guid?[] { u, null }, r.GetFieldValue<Guid?[]>(1));
    }

    [Test]
    private static void Vectors()
    {
        string t = Table();
        using var c = Connect();
        Run(c, $"CREATE TABLE {t} (id INT PRIMARY KEY, v vector(3), s sparsevec(100000))");
        var a = NucleusSparseVector.Of(new Dictionary<int, float> { [0] = 1, [99999] = 2 }, 100000);
        var none = NucleusSparseVector.Of([], 100000);
        c.ExecuteMany($"INSERT INTO {t} VALUES ($1, $2, $3)",
            [[1, new float[] { 1, 2, 3 }, a], [2, new float[] { 4, 6, 3 }, none], [3, new float[] { -1, 0.5f, 1e-7f }, none]]);
        var rows = Rows(c, $"SELECT id, v, v <-> $1 FROM {t} ORDER BY v <-> $1 LIMIT 2", new float[] { 1, 2, 3.5f });
        Equal(new object[] { 1, new float[] { 1, 2, 3 }, 0.5 }, rows[0]);
        Equal(3, rows[1][0]);
        Equal("[-1,0.5,1e-7]", Scalar(c, $"SELECT v::text FROM {t} WHERE id = 3"));
        Throws<NucleusException>(() => Run(c, $"INSERT INTO {t} (id, v) VALUES (4, $1)", new float[] { 1 }));
        var s = (NucleusSparseVector)Scalar(c, $"SELECT s FROM {t} WHERE id = 1")!;
        Equal(a, s);
        Equal("{1:1,100000:2}/100000", s.ToString());
        Equal(0.5, Scalar(c, $"SELECT s <-> $1 FROM {t} WHERE id = 1", NucleusSparseVector.Of(new Dictionary<int, float> { [99999] = 2.5f, [0] = 1 }, 100000)));
        Equal(2L, c.Load(t, [[5, new float[] { 0, 0, 1 }, a], [6, new float[] { 0, 1, 0 }, null]]));
        Equal(new object[] { new object[] { 3 }, new object[] { 5 }, new object[] { 6 } }, Rows(c, $"SELECT id FROM {t} WHERE v <-> '[0,0,1]' < 1.5 ORDER BY id"));
        Equal(a, Scalar(c, $"SELECT s FROM {t} WHERE id = 5"));
        using var command = c.CreateCommand($"SELECT v FROM {t} WHERE id = 5");
        using var r = command.ExecuteReader();
        r.Read();
        Equal(1f, r.GetFieldValue<ReadOnlyMemory<float>>(0).Span[2]);
    }

    [Test]
    private static void Core_types()
    {
        string t = Table();
        using var c = Connect();
        Run(c, $"CREATE TYPE {t}_mood AS ENUM ('sad', 'happy')");
        Run(c, $"CREATE TABLE {t} (s SMALLINT, i INTEGER, r REAL, b BYTEA, tm TIME, ch CHAR(3), ip INET, net CIDR, m {t}_mood)");
        object[] row =
        [
            (short)-2, 70000, 0.1f, new byte[] { 0, 255 }, new TimeOnly(12, 34, 56, 500), "ab ",
            new NucleusInet(IPAddress.Parse("10.1.2.3"), 8), IPNetwork.Parse("2001:db8::/32"), "happy",
        ];
        Run(c, $"INSERT INTO {t} VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)", row);
        Equal(row, Rows(c, $"SELECT * FROM {t}")[0]);
        using (var command = c.CreateCommand($"SELECT * FROM {t} WHERE m = $1 AND b = $2 AND ip <<= $3", Mood.Happy, new ReadOnlyMemory<byte>([0, 255]), IPNetwork.Parse("10.0.0.0/8")))
        using (var r = command.ExecuteReader())
        {
            True(r.Read());
            Equal(new[] { "smallint", "integer", "real", "bytea", "time", "character", "inet", "cidr", t + "_mood" },
                Enumerable.Range(0, r.FieldCount).Select(r.GetDataTypeName).ToArray());
            Equal(Mood.Happy, r.GetFieldValue<Mood>(8));
            Equal(2L, r.GetBytes(3, 0, null, 0, 0));
        }
        // A plain address is a host; 24:00 is the end of the day, kept as it is in a TimeSpan.
        using (var command = c.CreateCommand("SELECT $1::inet, time '24:00'", IPAddress.IPv6Loopback))
        using (var r = command.ExecuteReader())
        {
            r.Read();
            Equal(IPAddress.IPv6Loopback, r.GetFieldValue<IPAddress>(0));
            Equal(TimeSpan.FromHours(24), r.GetTimeSpan(1));
        }
        // Types said: DbType, NucleusDbType.
        using var typed = new NucleusCommand("SELECT $1, $2, $3::json", c);
        typed.Parameters.Add(new NucleusParameter { DbType = System.Data.DbType.Date, Value = new DateTime(2024, 1, 2) });
        typed.Parameters.Add(new NucleusParameter { DbType = System.Data.DbType.Int64, Value = 7 });
        typed.Parameters.AddWithValue("", NucleusDbType.Json, "{\"a\": 1}");
        using var got = typed.ExecuteReader();
        got.Read();
        Equal(new DateOnly(2024, 1, 2), got.GetValue(0));
        Equal(7L, got.GetValue(1));
        Equal("json", got.GetDataTypeName(2));
    }

    [Test]
    private static void Encrypted_columns()
    {
        string path = Env("NUCLEUS_VECTORS") ?? "encrypted-columns.txt";
        if (!File.Exists(path)) throw new SkipException("no NUCLEUS_VECTORS");
        var lines = File.ReadAllLines(path).Where(l => l.Length > 0 && l[0] != '#').Select(l => l.Split(' ')).ToList();
        byte[] master = Convert.FromHexString(lines[0][1]);
        foreach (string[] line in lines[1..])
        {
            string value = line[2] == "-" ? "" : line[2];
            object v = line[1] switch
            {
                "bytes" => Convert.FromHexString(value),
                "text" => Encoding.UTF8.GetString(Convert.FromHexString(value)),
                _ => long.Parse(value),
            };
            var k = new NucleusColumnKey(master, line[0]);
            Equal(line[4], Convert.ToHexString(k.Encrypt(v, Convert.FromHexString(line[3]))).ToLowerInvariant());
            Equal(line[5], Convert.ToHexString(k.BlindIndex(v)!).ToLowerInvariant());
            Equal(v, k.Decrypt(Convert.FromHexString(line[4])));
        }
        True(lines.Count > 5);
        byte[] key = Enumerable.Repeat((byte)0x5a, 32).ToArray();
        NucleusColumnKey email = new(key, "users.email"), balance = new(key, "users.balance");
        Throws<CryptographicException>(() => balance.Decrypt(email.Encrypt("x")));
        string t = Table();
        using var c = Connect();
        Run(c, $"CREATE TABLE {t} (id BIGINT PRIMARY KEY, email BYTEA, email_index BYTEA, balance BYTEA)");
        foreach (var (id, who, money) in new[] { (1, "ann@example.com", 100), (2, "bob@example.com", -5), (3, "ann@example.com", 7) })
            Run(c, $"INSERT INTO {t} VALUES ($1, $2, $3, $4)", id, email.Encrypt(who), email.BlindIndex(who), balance.Encrypt(money));
        var rows = Rows(c, $"SELECT id, email, balance FROM {t} WHERE email_index = $1 ORDER BY id", email.BlindIndex("ann@example.com"));
        Equal(new object[] { 1L, 3L }, rows.Select(r => r[0]).ToArray());
        Equal("ann@example.com", email.Decrypt((byte[])rows[0][1]!));
        Equal(7L, balance.Decrypt((byte[])rows[1][2]!));
    }

    [Test]
    private static async Task Subject_key()
    {
        string t = Table(), who = "net-" + t;
        byte[] secret = Enumerable.Range(0, 32).Select(i => (byte)i).ToArray();
        using NucleusConnection admin = Connect(), other = Connect();
        try
        {
            Run(admin, $"CREATE TABLE {t} (id INT PRIMARY KEY, owner TEXT, body TEXT) WITH (storage = sealed)");
            Run(admin, $"ALTER TABLE {t} SET SUBJECT (owner)");
            Run(admin, $"INSERT INTO {t} VALUES (1, $1, 'held')", who);
            await admin.HoldSubjectKeyAsync(who, secret);
        }
        catch (NucleusException e) when (e.SqlState == "55000")
        {
            throw new SkipException("no store of subject keys here");
        }
        Fails("28000", () => Scalar(other, $"SELECT body FROM {t}"));
        await ThrowsAsync<NucleusException>(() => other.PresentSubjectKeyAsync(who, new byte[32]), "28000");
        await other.PresentSubjectKeyAsync(who, secret);
        Equal("held", Scalar(other, $"SELECT body FROM {t}"));
    }

    [Test]
    private static void Errors()
    {
        string t = Table();
        using var c = Connect();
        Fails("42P01", () => Run(c, "SELECT * FROM nosuch"));
        Fails("22012", () => Run(c, "SELECT 1 / 0"));
        Run(c, $"CREATE TABLE {t} (id INT PRIMARY KEY)");
        Run(c, $"INSERT INTO {t} VALUES (1)");
        Fails("23505", () => Run(c, $"INSERT INTO {t} VALUES (1)"));
        Equal("Perhaps you meant column \"id\".", Fails("42703", () => Run(c, $"SELECT ib FROM {t}")).Hint);
        Equal(null, Throws<NucleusException>(() => Run(c, "SELECT 'x'::integer")).Hint);
        Equal(3, Scalar(c, "SELECT 3"));
        // Several statements: their results in turn, until the first error.
        using var command = c.CreateCommand("SELECT 1; SELECT 2, 3; SELECT 1 / 0; INSERT INTO nosuch VALUES (1)");
        using var r = command.ExecuteReader();
        True(r.Read() && r.GetInt32(0) == 1 && !r.Read());
        True(r.NextResult() && r.FieldCount == 2 && r.Read());
        Fails("22012", () => r.NextResult());
        // Failed, it says so again: never an end.
        Throws<NucleusException>(() => r.NextResult());
    }

    [Test]
    private static void A_value_that_dotnet_cannot_hold()
    {
        using var c = Connect();
        const string Far = "SELECT 1, DATE '9999-12-31' + 10 UNION ALL SELECT 2, DATE '2020-01-01'";
        foreach (string q in new[] { Far, "SELECT 1, TIMESTAMP '9999-12-31 23:00' + INTERVAL '2 days'", "SELECT 1, DATE '0001-01-01' - 1" })
        {
            Fails("22008", () => Rows(c, q));
            Equal(42, Scalar(c, "SELECT 42"));
        }
        // That value fails, the rest come.
        using (var command = c.CreateCommand(Far))
        using (var r = command.ExecuteReader())
        {
            r.Read();
            Fails("22008", () => r.GetValue(1));
            Equal(1, r.GetInt32(0));
            True(r.Read());
            Equal(new DateOnly(2020, 1, 1), r.GetValue(1));
            True(!r.Read());
        }
        Fails("22008", () => Scalar(c, "SELECT DATE '9999-12-31' + 10"));
        Equal(44, Scalar(c, "SELECT 44"));
    }

    [Test]
    private static async Task Documents()
    {
        string t = Table();
        using var c = Connect();
        Run(c, $"CREATE COLLECTION {t}");
        Run(c, $"CREATE TABLE {t}_audit (n INT)");
        var p = c.Collection(t);
        Equal("1", (await p.InsertOneAsync("""{"_id": 1, "name": "ann", "age": 34}""")).ToString());
        Equal(2, (await p.InsertManyAsync(["""{"_id": 2, "name": "bob", "age": 25, "tags": ["x"]}""", """{"_id": 3, "name": "cy", "age": 40}"""])).Count);
        Equal(new[] { """{"name": "ann"}""" }, await p.FindAsync("""{"age": {"$gte": 25}}""", """{"name": 1, "_id": 0}""", """{"age": -1}""", 1, 1));
        Equal(2L, await p.CountAsync("""{"age": {"$gt": 30}}"""));
        var u = await p.UpdateManyAsync("{}", """{"$max": {"age": 30}}""");
        Equal(new NucleusUpdateResult(3, 1, null), u);
        u = await p.UpdateOneAsync("""{"name": "dan"}""", """{"$set": {"age": 5}}""", upsert: true);
        True(u.Matched == 0 && u.UpsertedId is not null);
        u = await p.ReplaceOneAsync("""{"_id": 3}""", """{"name": "cyrus"}""");
        Equal(new NucleusUpdateResult(1, 1, null), u);
        Equal("""{"_id": 3, "name": "cyrus"}""", await p.FindOneAsync("""{"_id": 3}"""));
        await ThrowsAsync<NucleusException>(() => p.UpdateOneAsync("{}", """{"name": "x"}"""), "22023");
        await ThrowsAsync<NucleusException>(() => p.ReplaceOneAsync("{}", """{"$set": {"a": 1}}"""), "22023");
        Equal(1L, await p.DeleteOneAsync("""{"age": {"$gte": 30}}"""));
        Equal(3L, await p.DeleteManyAsync("{}"));
        foreach (bool commit in new[] { false, true })
        {
            await using (var tx = await c.BeginTransactionAsync())
            {
                Run(c, $"INSERT INTO {t}_audit VALUES (1)");
                await p.InsertOneAsync("""{"_id": 9}""");
                if (commit) await tx.CommitAsync();
            }
            Equal(commit ? 1L : 0L, await p.CountAsync());
            Equal(commit ? 1L : 0L, Scalar(c, $"SELECT count(*) FROM {t}_audit"));
        }
        await ThrowsAsync<NucleusException>(() => c.Collection("net_nosuch").CountAsync(), "42P01");
    }

    [Test]
    private static async Task Queues()
    {
        string t = Table();
        using var c = Connect();
        Run(c, $"CREATE QUEUE {t} (kind TEXT NOT NULL) WITH (max_attempts = 2, backoff = '1 millisecond')");
        Run(c, $"CREATE TABLE {t}_worked (id BIGINT PRIMARY KEY, kind TEXT)");
        var q = c.QueueOf(t);
        long first = await q.AddAsync(new Dictionary<string, object?> { ["kind"] = "one" });
        long urgent = await q.AddAsync(new Dictionary<string, object?> { ["kind"] = "urgent", ["priority"] = -1 });
        var task = (await q.TakeAsync(lease: TimeSpan.FromMinutes(1))).Single();
        Equal(urgent, Convert.ToInt64(task["id"]));
        await q.FinishAsync(task);
        task = (await q.TakeAsync(5)).Single();
        Equal(first, Convert.ToInt64(task["id"]));
        Equal("retry", await q.FailAsync(task, "try later", TimeSpan.Zero));
        var again = (await q.TakeAsync()).Single();
        Equal(2L, Convert.ToInt64(again["attempt"]));
        await ThrowsAsync<NucleusException>(() => q.FinishAsync(task), "55000");
        Equal("dead", await q.FailAsync(again));
        for (int i = 0; i < 6; i++) await q.AddAsync(new Dictionary<string, object?> { ["kind"] = i == 2 ? "bad" : $"t{i}" });
        int finished = 0;
        for (int i = 0; i < 200 && (long)Scalar(c, $"SELECT count(*) FROM {t}")! > 0; i++)
        {
            finished += await q.ProcessAsync(async one =>
            {
                await using var insert = c.CreateCommand($"INSERT INTO {t}_worked VALUES ($1, $2)", one["id"], one["kind"]);
                await insert.ExecuteNonQueryAsync();
                if ((string)one["kind"]! == "bad") throw new InvalidOperationException("bad work");
            }, limit: 4);
            await Task.Delay(2);
        }
        Equal(5, finished);
        Equal(5L, Scalar(c, $"SELECT count(*) FROM {t}_worked"));
        Equal(new object[] { new object[] { "one", "failed on attempt 2" }, new object[] { "bad", "bad work" } },
            Rows(c, $"SELECT kind, error FROM {t}_dead ORDER BY seq"));
        await ThrowsAsync<NucleusException>(() => c.QueueOf("net_nosuch").TakeAsync(), "42P01");
    }

    [Test]
    private static async Task A_queue_s_conflict_runs_the_work_again()
    {
        string t = Table();
        using NucleusConnection c = Connect(), other = Connect();
        Run(c, $"CREATE QUEUE {t} (kind TEXT)");
        Run(c, $"CREATE TABLE {t}_count (id INT PRIMARY KEY, n INT)");
        Run(c, $"INSERT INTO {t}_count VALUES (1, 0)");
        await c.QueueOf(t).AddAsync(new Dictionary<string, object?> { ["kind"] = "counted" });
        int tries = 0;
        Equal(1, await c.QueueOf(t).ProcessAsync(_ =>
        {
            tries++;
            Run(c, $"UPDATE {t}_count SET n = n + 1 WHERE id = 1");
            if (tries == 1) Run(other, $"UPDATE {t}_count SET n = n + 100 WHERE id = 1");
            return Task.CompletedTask;
        }));
        Equal(2, tries);
        Equal(101, Scalar(c, $"SELECT n FROM {t}_count"));
        Equal(0L, Scalar(c, $"SELECT count(*) FROM {t}"));
    }

    [Test]
    private static async Task Live_queries()
    {
        string t = Table(), name;
        using NucleusConnection c = Connect(), other = Connect();
        Run(c, $"CREATE TABLE {t} (id INT PRIMARY KEY, title TEXT, done BOOLEAN)");
        Run(c, $"INSERT INTO {t} VALUES (1, 'a', false), (2, 'b', true)");
        await using (var s = await c.SubscribeAsync($"SELECT id, title FROM {t} WHERE done = $1 ORDER BY id", [false]))
        {
            name = s.Name;
            Equal(new[] { "id", "title" }, s.Columns.Select(x => x.Name).ToArray());
            Equal(new object[] { new object[] { 1, "a" } }, s.Rows);
            Equal(0, (await s.ChangesAsync()).Count);
            Run(c, $"INSERT INTO {t} VALUES (3, 'c', false)");
            Run(c, $"UPDATE {t} SET title = 'A' WHERE id = 1");
            long at = s.At;
            var got = await s.ChangesAsync(TimeSpan.FromSeconds(1));
            True(got.Any(x => x.Diff == -1 && Same(x.Row, new object[] { 1, "a" })) && got.Any(x => x.Diff == 1 && Same(x.Row, new object[] { 1, "A" })));
            Equal(new object[] { new object[] { 1, "A" }, new object[] { 3, "c" } }, s.Rows.OrderBy(r => (int)r[0]!).ToList());
            True(s.At > at);
            // Enumerated: woken by another's commits, until cancelled.
            using var stop = new CancellationTokenSource();
            _ = Task.Run(async () =>
            {
                await Task.Delay(50);
                Run(other, $"INSERT INTO {t} VALUES (4, 'd', false)");
                await Task.Delay(50);
                Run(other, $"INSERT INTO {t} VALUES (5, 'e', false)");
            });
            await ThrowsAsync<OperationCanceledException>(async () =>
            {
                await foreach (var batch in s.WithCancellation(stop.Token))
                {
                    if (s.Rows.Count == 4) stop.CancelAfter(100);
                }
            });
            Equal(4, s.Rows.Count);
        }
        // (An older server cancels nothing: the connection went instead.)
        if (!Older) Fails("42704", () => Run(c, $"CHANGES {name}"));
    }

    [Test]
    private static async Task Streams()
    {
        string t = Table();
        using NucleusConnection c = Connect(), other = Connect();
        Run(c, $"CREATE STREAM {t} (name TEXT NOT NULL, n INT)");
        Run(c, $"CREATE TABLE {t}_done (seq BIGINT PRIMARY KEY, name TEXT)");
        var s = c.StreamOf(t);
        Equal(0L, await s.WaitAsync(0, TimeSpan.FromMilliseconds(20)));
        for (int i = 0; i < 5; i++) await s.AppendAsync(new Dictionary<string, object?> { ["name"] = $"job{i}", ["n"] = i });
        Equal(5L, await s.WaitAsync(0, TimeSpan.FromMilliseconds(20)));
        var done = new List<long>();
        Task Work(List<IReadOnlyDictionary<string, object?>> entries)
        {
            foreach (var e in entries)
            {
                Run(c, $"INSERT INTO {t}_done VALUES ($1, $2)", e["seq"], e["name"]);
                done.Add((long)e["seq"]!);
            }
            return Task.CompletedTask;
        }
        Equal(3, await s.ProcessAsync("workers", Work, 3));
        Equal(2, await s.ProcessAsync("workers", Work, 3));
        Equal(0, await s.ProcessAsync("workers", Work, 3, TimeSpan.FromMilliseconds(20)));
        Equal(new[] { 1L, 2, 3, 4, 5 }, done);
        Equal(5L, await s.PositionAsync("workers"));
        await s.AppendAsync(new Dictionary<string, object?> { ["name"] = "bad" });
        await ThrowsAsync<InvalidOperationException>(() => s.ProcessAsync("workers", _ =>
        {
            Run(c, $"INSERT INTO {t}_done VALUES (99, 'x')");
            throw new InvalidOperationException("the work failed");
        }));
        True(!c.InTransaction);
        Equal(5L, await s.PositionAsync("workers"));
        Equal(5L, Scalar(c, $"SELECT count(*) FROM {t}_done"));
        await using (await c.BeginTransactionAsync()) Equal(2, (await s.ConsumeAsync("audit", 2)).Count);
        Equal(0L, await s.PositionAsync("audit"));
        // Woken by another's commit.
        var wait = other.StreamOf(t).WaitAsync(6, TimeSpan.FromSeconds(20));
        await Task.Delay(50);
        await s.AppendAsync(new Dictionary<string, object?> { ["name"] = "late" });
        Equal(7L, await wait.WaitAsync(TimeSpan.FromSeconds(10)));
        await ThrowsAsync<NucleusException>(() => c.StreamOf("net_nosuch").WaitAsync(0, default), "42P01");
    }

    [Test]
    private static async Task Copy_and_load()
    {
        string t = Table();
        using var c = Connect();
        Run(c, $"CREATE TABLE {t} (id INT PRIMARY KEY, name TEXT DEFAULT 'none', score FLOAT, born DATE, at TIMESTAMPTZ, n NUMERIC(8, 2), ok BOOLEAN, u UUID, tags TEXT[])");
        Equal(2L, c.CopyIn($"COPY {t} (id, name) FROM STDIN", "1\tann\n2\t\\N\n"));
        Equal(1L, await c.CopyInAsync($"COPY {t} (id, score) FROM STDIN WITH (FORMAT csv, HEADER)", "id,score\n3,1.5\n"));
        True(Fails("23505", () => c.CopyIn($"COPY {t} (id) FROM STDIN", "9\n1\n")).Message.Contains("line 2"));
        object?[] row =
        [
            10, "x", 0.5, new DateOnly(2024, 1, 2), new DateTimeOffset(2024, 1, 2, 3, 4, 0, TimeSpan.Zero), 1.25m, true, Guid.NewGuid(), new[] { "a", null },
        ];
        Equal(2L, c.Load(t, [row, [11, null, null, null, null, null, null, null, null]]));
        Equal(row, Rows(c, $"SELECT * FROM {t} WHERE id = 10")[0]);
        Equal(new object?[8], Rows(c, $"SELECT * FROM {t} WHERE id = 11")[0][1..]);
        async IAsyncEnumerable<object?[]> Later()
        {
            for (int i = 100; i < 20100; i++)
            {
                if (i % 5000 == 0) await Task.Yield();
                yield return [i, i];
            }
        }
        Equal(20000L, await c.LoadAsync(t, Later(), ["id", "score"]));
        Equal(new object[] { "none", 20099.0 }, Rows(c, $"SELECT name, score FROM {t} WHERE id = 20099")[0]);
        Throws<NucleusException>(() => c.Load(t, [[30, "not a date"]], ["id", "born"]));
        Throws<NucleusException>(() => c.Load(t, [[30], [31, 32]], ["id"]));
        // The caller's own error comes back as it is, and nothing is stored.
        static IEnumerable<object?[]> Failing()
        {
            yield return [30];
            throw new InvalidDataException("mine");
        }
        Throws<InvalidDataException>(() => c.Load(t, Failing(), ["id"]));
        Equal(0L, Scalar(c, $"SELECT count(*) FROM {t} WHERE id = 30"));
        Fails("57014", () => Run(c, $"COPY {t} FROM STDIN"));
        Throws<InvalidOperationException>(() => c.CopyIn("SELECT 1", ""));
        Equal(1, Scalar(c, "SELECT 1"));
    }

    // -------------------------------------------------------------- logins

    [Test]
    private static async Task Authentication()
    {
        Fails("28P01", () => Connect(b => b.Password = "wrong"));
        await using var c = new NucleusConnection(Settings(b => b.Password = "wrong").ConnectionString);
        await ThrowsAsync<NucleusException>(() => c.OpenAsync(), "28P01");
        Equal(System.Data.ConnectionState.Closed, c.State);
    }

    /// <summary>A server that asks for the password and never proves that it knows it (scripts/fake-server.py).</summary>
    [Test]
    private static void An_impostor_is_refused()
    {
        int port = int.Parse(Need("NUCLEUS_IMPOSTOR"));
        True(Fails("28000", () => Connect(b => (b.Host, b.Port, b.Password) = ("127.0.0.1", port, "nucleus"))).Message.Contains("did not prove"));
    }

    [Test]
    private static void Directory_logins_over_tls_only()
    {
        string user = Need("NUCLEUS_LDAP_USER"), password = Need("NUCLEUS_LDAP_PASSWORD");
        using (var c = ConnectTls(b => (b.Username, b.Password) = (user, password))) Equal(user, Scalar(c, "SELECT current_user"));
        Throws<NucleusException>(() => ConnectTls(b => (b.Username, b.Password) = (user, "wrong")));
        Throws<NucleusException>(() => Connect(b => (b.Username, b.Password) = (user, password)));
    }

    [Test]
    private static void Token()
    {
        string token = Need("NUCLEUS_TOKEN");
        using (var c = Connect(b => (b.Username, b.Password, b.Token) = ("", null, token)))
            Equal(new object[] { "drivers_oidc", "acme" }, Rows(c, "SELECT current_user, current_setting('nucleus.claims.tenant')")[0]);
        Fails("28000", () => Connect(b => b.Token = "not.a.token"));
    }

    [Test]
    private static void Unix_socket()
    {
        string path = Need("NUCLEUS_SOCKET");
        using (var c = Connect(b => b.Host = path)) Equal("by the socket", Scalar(c, "SELECT 'by the socket'"));
        Throws<Exception>(() => Connect(b => (b.Host, b.Tls) = (path, true)));
    }

    [Test]
    private static async Task Tls()
    {
        using (var c = ConnectTls()) Equal("over tls", Scalar(c, "SELECT 'over tls'"));
        await using (var c = new NucleusConnection(Settings(b => b.TlsCa = Need("NUCLEUS_TLS_CA")).ConnectionString))
        {
            await c.OpenAsync();
            // Through SslStream, both ways, more than a record.
            string text = new('x', 1 << 20);
            await using var command = c.CreateCommand("SELECT $1", text);
            Equal(text.Length, ((string)(await command.ExecuteScalarAsync())!).Length);
        }
        using (var c = Connect(b => (b.Tls, b.TlsVerify) = (true, false))) Equal(1, Scalar(c, "SELECT 1"));
        // The test CA is not among the system's.
        Throws<NucleusException>(() => Connect(b => b.Tls = true));
        // A client certificate naming the user stands in for its password.
        string cert = Need("NUCLEUS_TLS_CERT"), key = Need("NUCLEUS_TLS_KEY");
        using (var c = ConnectTls(b => (b.TlsCertificate, b.TlsKey, b.Password) = (cert, key, "wrong"))) Equal("nucleus", Scalar(c, "SELECT current_user"));
    }

    [Test]
    private static void A_wrong_channel_binding_is_refused()
    {
        string settings = Settings(b => b.TlsCa = Need("NUCLEUS_TLS_CA")).ConnectionString;
        int asked = 0;
        // As it is: bound, by SCRAM-SHA-256-PLUS.
        using (var c = new NucleusConnection(settings)
        {
            SpoilBinding = b =>
            {
                asked++;
                return b;
            },
        }) c.Open();
        Equal(1, asked);
        // Another certificate's: what a server in the middle would give.
        using var wrong = new NucleusConnection(settings) { SpoilBinding = b => [.. b[..^1], (byte)(b[^1] ^ 1)] };
        // (The server names it a malformed message, not a wrong password.)
        Fails("08P01", wrong.Open);
        Equal(System.Data.ConnectionState.Closed, wrong.State);
    }
}
