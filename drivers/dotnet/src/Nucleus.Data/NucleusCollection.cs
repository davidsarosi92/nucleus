// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

namespace Nucleus.Data;

/// <summary>
/// A collection's documents (<see cref="NucleusConnection.Collection"/>): MongoDB's requests with
/// filter documents. Filters, documents, updates, projections and sorts are JSON texts (null: none;
/// a sort's fields in their order), documents come back as JSON texts: the application's own
/// serializer reads and writes them.
/// </summary>
public sealed class NucleusCollection
{
    private readonly NucleusConnection _connection;

    internal NucleusCollection(NucleusConnection connection, string name) => (_connection, Name) = (connection, name);

    /// <summary>The collection's name.</summary>
    public string Name { get; }

    private ValueTask<Result> Ask(int op, string? filter, string? body, string? sort, long skip, long limit, bool many, bool upsert, CancellationToken ct) =>
        _connection.Run(new Request("", Request.None)
        {
            Kind = 'O',
            Body = w =>
            {
                w.U8(op);
                w.U8((many ? 1 : 0) | (upsert ? 2 : 0));
                w.Str(Name);
                w.Str(filter ?? "");
                w.Str(body ?? "");
                w.Str(sort ?? "");
                w.I64(skip);
                w.I64(limit);
            },
        }, true, ct);

    /// <summary>
    /// The documents <paramref name="filter"/> matches: <paramref name="projection"/> of each, in
    /// <paramref name="sort"/>'s order, <paramref name="skip"/> skipped, at most
    /// <paramref name="limit"/> (0: all).
    /// </summary>
    public async Task<List<string>> FindAsync(string? filter = null, string? projection = null, string? sort = null, long skip = 0, long limit = 0,
        CancellationToken cancellationToken = default)
    {
        ArgumentOutOfRangeException.ThrowIfNegative(skip);
        ArgumentOutOfRangeException.ThrowIfNegative(limit);
        var r = await Ask(1, filter, projection, sort, skip, limit, false, false, cancellationToken).ConfigureAwait(false);
        return r.Rows.ConvertAll(row => (string)row[0]!);
    }

    /// <summary>The first document <paramref name="filter"/> matches, or null.</summary>
    public async Task<string?> FindOneAsync(string? filter = null, string? projection = null, string? sort = null, CancellationToken cancellationToken = default) =>
        (await FindAsync(filter, projection, sort, 0, 1, cancellationToken).ConfigureAwait(false)).FirstOrDefault();

    /// <summary>How many documents <paramref name="filter"/> matches.</summary>
    public async Task<long> CountAsync(string? filter = null, CancellationToken cancellationToken = default) =>
        (long)(await Ask(2, filter, null, null, 0, 0, false, false, cancellationToken).ConfigureAwait(false)).Rows[0][0]!;

    /// <summary>Inserts <paramref name="document"/>; its <c>_id</c> (made where it has none).</summary>
    public async Task<object> InsertOneAsync(string document, CancellationToken cancellationToken = default) =>
        (await Ask(3, null, document, null, 0, 0, false, false, cancellationToken).ConfigureAwait(false)).Rows[0][0]!;

    /// <summary>Inserts <paramref name="documents"/>, in their order, all or none; their <c>_id</c>s.</summary>
    public async Task<List<object>> InsertManyAsync(IEnumerable<string> documents, CancellationToken cancellationToken = default) =>
        (await Ask(3, null, $"[{string.Join(", ", documents)}]", null, 0, 0, false, false, cancellationToken).ConfigureAwait(false)).Rows.ConvertAll(r => r[0]!);

    private async Task<NucleusUpdateResult> Update(int op, string? filter, string body, bool many, bool upsert, CancellationToken ct)
    {
        var row = (await Ask(op, filter, body, null, 0, 0, many, upsert, ct).ConfigureAwait(false)).Rows[0];
        return new NucleusUpdateResult((long)row[0]!, (long)row[1]!, row[2]);
    }

    /// <summary>
    /// Updates the first document <paramref name="filter"/> matches by <paramref name="update"/>'s
    /// operators (<c>{"$set": …}</c>); with <paramref name="upsert"/>, inserts one where none matches.
    /// </summary>
    public Task<NucleusUpdateResult> UpdateOneAsync(string? filter, string update, bool upsert = false, CancellationToken cancellationToken = default) =>
        Update(4, filter, update, false, upsert, cancellationToken);

    /// <summary>Updates every document <paramref name="filter"/> matches.</summary>
    public Task<NucleusUpdateResult> UpdateManyAsync(string? filter, string update, bool upsert = false, CancellationToken cancellationToken = default) =>
        Update(4, filter, update, true, upsert, cancellationToken);

    /// <summary>Replaces the first document <paramref name="filter"/> matches (its <c>_id</c> kept).</summary>
    public Task<NucleusUpdateResult> ReplaceOneAsync(string? filter, string document, bool upsert = false, CancellationToken cancellationToken = default) =>
        Update(5, filter, document, false, upsert, cancellationToken);

    /// <summary>Deletes the first document <paramref name="filter"/> matches; how many (0 or 1).</summary>
    public async Task<long> DeleteOneAsync(string? filter, CancellationToken cancellationToken = default) =>
        (await Ask(6, filter, null, null, 0, 0, false, false, cancellationToken).ConfigureAwait(false)).Count;

    /// <summary>Deletes every document <paramref name="filter"/> matches; how many.</summary>
    public async Task<long> DeleteManyAsync(string? filter, CancellationToken cancellationToken = default) =>
        (await Ask(6, filter, null, null, 0, 0, true, false, cancellationToken).ConfigureAwait(false)).Count;
}

/// <summary>What an update or a replacement did.</summary>
/// <param name="Matched">The documents the filter matched.</param>
/// <param name="Modified">Those that changed.</param>
/// <param name="UpsertedId">The <c>_id</c> of the document inserted because none matched, or null.</param>
public sealed record NucleusUpdateResult(long Matched, long Modified, object? UpsertedId);
