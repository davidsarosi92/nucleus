// The C++ driver for nucleus: a header-only C++17 layer over libnucleus
// (drivers/c): RAII connections, exceptions, std::variant values.
//
//   nucleus::Connection db;                      // 127.0.0.1:20035, nucleus / nucleus
//   db.query("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)");
//   db.query("INSERT INTO t VALUES ($1, $2)", {1, "one"});
//   for (const auto& row : db.query("SELECT id, name FROM t").rows)
//       std::cout << row[0].str() << " " << row[1].str() << "\n";
//   for (const auto& row : db.cursor("SELECT id FROM t"))  // a large result,
//       std::cout << row[0].str() << "\n";                 // as it arrives
//   auto batches = db.batches("SELECT id FROM t");          // a column at a time
//   while (batches.next()) sum += batches.values<int32_t>(0)[0];
//
// Build with the C driver's nucleus.c (or libnucleus.a) and -I its folder:
// drivers/c in nucleus's repository, c/ in the driver's own (nucleus-cpp).
#ifndef NUCLEUS_HPP
#define NUCLEUS_HPP

#include <algorithm>
#include <array>
#include <cstdint>
#include <cstring>
#include <deque>
#include <istream>
#include <memory>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>
#include <utility>
#include <variant>
#include <vector>

#include "nucleus.h"

/// This driver's version.
#define NUCLEUS_HPP_VERSION "0.1.1"

namespace nucleus {

/// An error from the server (`code()` is the SQLSTATE, `hint()` what to do
/// about it — empty: none) or the driver.
class Error : public std::runtime_error {
public:
    Error(const std::string& message, std::string code, std::string hint = "")
        : std::runtime_error(code.empty() ? message : message + " (" + code + ")"),
          code_(std::move(code)),
          hint_(std::move(hint)) {}
    const std::string& code() const { return code_; }
    /// The name meant, the cast that would work (protocol version 5).
    const std::string& hint() const { return hint_; }

private:
    std::string code_;
    std::string hint_;
};

/// An exact decimal (mantissa × 10^-scale), parsed from and printed as text.
struct Numeric {
    uint64_t lo = 0;
    int64_t hi = 0;
    uint8_t scale = 0;

    static Numeric parse(const std::string& text) {
        nc_value v;
        if (nc_numeric(text.c_str(), &v) != 0) throw Error("invalid numeric: " + text, "22P02");
        return Numeric{v.as.numeric.lo, v.as.numeric.hi, v.as.numeric.scale};
    }
    bool operator==(const Numeric& o) const { return lo == o.lo && hi == o.hi && scale == o.scale; }
};

/// Days since 2000-01-01.
struct Date {
    int32_t days = 0;
    static Date ymd(int y, int m, int d) { return Date{nc_days_from_ymd(y, m, d)}; }
    bool operator==(const Date& o) const { return days == o.days; }
};

/// Microseconds since 2000-01-01 00:00.
struct Timestamp {
    int64_t micros = 0;
    bool operator==(const Timestamp& o) const { return micros == o.micros; }
};

/// Microseconds since 2000-01-01 00:00 UTC.
struct TimestampTz {
    int64_t micros = 0;
    bool operator==(const TimestampTz& o) const { return micros == o.micros; }
};

/// Months, days and microseconds, kept apart.
struct Interval {
    int32_t months = 0, days = 0;
    int64_t micros = 0;
    bool operator==(const Interval& o) const { return months == o.months && days == o.days && micros == o.micros; }
};

/// A uuid: its 16 bytes.
struct Uuid {
    std::array<uint8_t, 16> bytes{};

    static Uuid parse(const std::string& text) {
        nc_uuid u;
        if (nc_uuid_parse(text.c_str(), &u) != 0) throw Error("invalid uuid: " + text, "22P02");
        Uuid out;
        std::copy(std::begin(u.bytes), std::end(u.bytes), out.bytes.begin());
        return out;
    }
    bool operator==(const Uuid& o) const { return bytes == o.bytes; }
};

/// A `smallint`.
struct SmallInt {
    int16_t value = 0;
    bool operator==(const SmallInt& o) const { return value == o.value; }
};

/// An `integer`.
struct Integer {
    int32_t value = 0;
    bool operator==(const Integer& o) const { return value == o.value; }
};

/// A `real`.
struct Real {
    float value = 0;
    bool operator==(const Real& o) const { return value == o.value; }
};

/// A `bytea`.
struct Bytes {
    std::vector<uint8_t> data;
    bool operator==(const Bytes& o) const { return data == o.data; }
};

/// A `time`: microseconds since midnight (`24:00:00` included).
struct Time {
    int64_t micros = 0;
    bool operator==(const Time& o) const { return micros == o.micros; }
};

/// An `inet` (an address and its mask length) or, as `Cidr`, a network.
struct Inet {
    uint8_t family = 4; // 4 or 6
    uint8_t bits = 32;
    std::array<uint8_t, 16> addr{}; // the first 4 for IPv4

    /// Parses "10.1.2.3/8", "::1".
    static Inet parse(const std::string& text) {
        nc_value v;
        if (nc_inet_parse(text.c_str(), &v) != 0) throw Error("invalid address: " + text, "22P02");
        Inet out;
        out.family = v.as.net.family;
        out.bits = v.as.net.bits;
        std::copy(std::begin(v.as.net.addr), std::end(v.as.net.addr), out.addr.begin());
        return out;
    }
    bool operator==(const Inet& o) const { return family == o.family && bits == o.bits && addr == o.addr; }
};

/// A `cidr`: a network (its host bits zero).
struct Cidr : Inet {
    static Cidr parse(const std::string& text) { return Cidr{Inet::parse(text)}; }
    bool operator==(const Cidr& o) const { return Inet::operator==(o); }
};

/// A value of another registered type: its name and binary form.
struct Ext {
    std::string type_name;
    std::vector<uint8_t> data;
    bool operator==(const Ext& o) const { return type_name == o.type_name && data == o.data; }
};

/// A `json` value: its text (the server's as a result; any JSON text as a
/// parameter, which the server checks).
struct Json {
    std::string text;
    bool operator==(const Json& o) const { return text == o.text; }
};

/// A `sparsevec`: its dimensions and its non-zero components — positions
/// from 0, ascending, each with its value (the text form counts from 1:
/// `{1:0.5,4:2}/10`).
struct SparseVector {
    uint32_t dims = 0;
    std::vector<uint32_t> indices;
    std::vector<float> values;
    bool operator==(const SparseVector& o) const {
        return dims == o.dims && indices == o.indices && values == o.values;
    }
};

struct Value;
using Array = std::vector<Value>;
/// A `vector`: its components.
using Vector = std::vector<float>;
using Variant = std::variant<std::monostate, bool, int64_t, double, std::string, Numeric, Date, Timestamp,
                             TimestampTz, Interval, Array, Uuid, Ext, SmallInt, Integer, Real, Bytes, Time,
                             Inet, Cidr, Vector, SparseVector, Json>;

/// A value: NULL (monostate), bool, int64 (bigint), double, text (also
/// char(n) and enums), numeric, date, timestamp, timestamptz, interval, an
/// array, a uuid, another registered type's value, smallint, integer,
/// real, bytea, time, inet, cidr, a vector (std::vector<float>), a sparse
/// vector (SparseVector), json (Json: its text).
struct Value : Variant {
    using Variant::Variant;
    Value() = default;
    Value(int v) : Variant(int64_t{v}) {}
    Value(long v) : Variant(int64_t{v}) {}
    Value(long long v) : Variant(int64_t{v}) {}
    Value(const char* s) : Variant(std::string(s)) {}

    bool is_null() const { return std::holds_alternative<std::monostate>(*this); }
    template <class T> const T& as() const { return std::get<T>(*this); }

    /// As nucleus prints it (NULL as an empty string).
    std::string str() const;
};

/// Where and as whom to connect (the defaults reach a local server).
struct Config {
    std::string host = "127.0.0.1";
    uint16_t port = NC_DEFAULT_PORT;
    std::string user = "nucleus";
    std::string password = "nucleus";
    std::string database = "nucleus";
    std::string client_name = "nucleus-cpp";
    // TLS (the C driver built with NC_WITH_OPENSSL): the server's
    // certificate checked against the system's CAs, or tls_ca's (a PEM
    // file; setting it implies tls); tls_no_verify skips the check.
    bool tls = false;
    std::string tls_ca;
    bool tls_no_verify = false;
    // A client certificate and its key (PEM files), for mutual TLS.
    std::string tls_cert;
    std::string tls_key;
    // An OpenID Connect identity token, instead of the password.
    std::string token;
    // A cluster (nc_config's hosts): more servers "host:port,…", the
    // target ("primary", "any", "replica", "prefer-replica"), shuffled
    // first or not, how long to look for a server after a failover (ms).
    std::string hosts;
    std::string target;
    bool load_balance = false;
    int failover_timeout_ms = 0;
};

struct Column {
    std::string name;
    nc_type type;
    nc_type element;       // for arrays
    std::string type_name; // for registered types ("uuid", "vector", …) and enums
};

/// One statement's result.
struct Result {
    std::vector<Column> columns;
    std::vector<std::vector<Value>> rows;
    std::string command; // "SELECT", "INSERT", …
    uint64_t count = 0;  // rows returned or affected
};

namespace detail {

inline Value from_c(const nc_value& v) {
    switch (v.type) {
    case NC_BOOL: return Value(bool(v.as.boolean));
    case NC_INT: return Value(int64_t{v.as.integer});
    case NC_SMALLINT: return Value(SmallInt{static_cast<int16_t>(v.as.integer)});
    case NC_INTEGER: return Value(Integer{static_cast<int32_t>(v.as.integer)});
    case NC_REAL: return Value(Real{v.as.real4});
    case NC_BYTEA: return Value(Bytes{std::vector<uint8_t>(v.as.bytes.ptr, v.as.bytes.ptr + v.as.bytes.len)});
    case NC_TIME: return Value(Time{v.as.time});
    case NC_INET:
    case NC_CIDR: {
        Inet n;
        n.family = v.as.net.family;
        n.bits = v.as.net.bits;
        std::copy(std::begin(v.as.net.addr), std::end(v.as.net.addr), n.addr.begin());
        return v.type == NC_INET ? Value(n) : Value(Cidr{n});
    }
    case NC_FLOAT: return Value(v.as.real);
    case NC_TEXT: return Value(std::string(v.as.text.ptr, v.as.text.len));
    case NC_NUMERIC: return Value(Numeric{v.as.numeric.lo, v.as.numeric.hi, v.as.numeric.scale});
    case NC_DATE: return Value(Date{v.as.date});
    case NC_TIMESTAMP: return Value(Timestamp{v.as.timestamp});
    case NC_TIMESTAMPTZ: return Value(TimestampTz{v.as.timestamp});
    case NC_INTERVAL: return Value(Interval{v.as.interval.months, v.as.interval.days, v.as.interval.micros});
    case NC_ARRAY: {
        Array items;
        for (size_t i = 0; i < v.as.array.len; i++) items.push_back(from_c(v.as.array.items[i]));
        return Value(std::move(items));
    }
    case NC_UUID: {
        Uuid u;
        std::copy(std::begin(v.as.uuid.bytes), std::end(v.as.uuid.bytes), u.bytes.begin());
        return Value(u);
    }
    case NC_VECTOR: return Value(Vector(v.as.vector.ptr, v.as.vector.ptr + v.as.vector.len));
    case NC_SPARSEVEC:
        return Value(SparseVector{v.as.sparse.dims,
                                  std::vector<uint32_t>(v.as.sparse.indices, v.as.sparse.indices + v.as.sparse.nnz),
                                  std::vector<float>(v.as.sparse.values, v.as.sparse.values + v.as.sparse.nnz)});
    case NC_JSON: return Value(Json{std::string(v.as.text.ptr, v.as.text.len)});
    case NC_EXT:
        return Value(Ext{v.as.ext.type_name, std::vector<uint8_t>(v.as.ext.data, v.as.ext.data + v.as.ext.len)});
    default: return Value();
    }
}

/// Converts values for a call; nested arrays live in `store`.
inline nc_value to_c(const Value& v, std::deque<std::vector<nc_value>>& store) {
    struct Visit {
        std::deque<std::vector<nc_value>>& store;
        nc_value operator()(std::monostate) const { return nc_null(); }
        nc_value operator()(bool b) const { return nc_bool(b); }
        nc_value operator()(int64_t i) const { return nc_int(i); }
        nc_value operator()(double f) const { return nc_float(f); }
        nc_value operator()(const std::string& s) const {
            nc_value r = nc_text(s.c_str());
            r.as.text.len = s.size();
            return r;
        }
        nc_value operator()(const Numeric& n) const {
            nc_value r = nc_null();
            r.type = NC_NUMERIC;
            r.as.numeric.lo = n.lo;
            r.as.numeric.hi = n.hi;
            r.as.numeric.scale = n.scale;
            return r;
        }
        nc_value operator()(const Date& d) const { return nc_date(d.days); }
        nc_value operator()(const Timestamp& t) const { return nc_timestamp(t.micros); }
        nc_value operator()(const TimestampTz& t) const { return nc_timestamptz(t.micros); }
        nc_value operator()(const Interval& i) const { return nc_interval(i.months, i.days, i.micros); }
        nc_value operator()(const Uuid& u) const {
            nc_uuid c;
            std::copy(u.bytes.begin(), u.bytes.end(), c.bytes);
            return nc_uuid_value(c);
        }
        nc_value operator()(const Vector& f) const { return nc_vector(f.data(), f.size()); }
        nc_value operator()(const SparseVector& s) const {
            if (s.indices.size() != s.values.size())
                throw Error("a sparse vector's indices and values differ in number", "22000");
            return nc_sparsevec(s.dims, s.indices.data(), s.values.data(), s.indices.size());
        }
        nc_value operator()(const Json& j) const {
            nc_value r = nc_json(j.text.c_str());
            r.as.text.len = j.text.size();
            return r;
        }
        nc_value operator()(const Ext& e) const { return nc_ext(e.type_name.c_str(), e.data.data(), e.data.size()); }
        nc_value operator()(const SmallInt& i) const { return nc_smallint(i.value); }
        nc_value operator()(const Integer& i) const { return nc_integer(i.value); }
        nc_value operator()(const Real& f) const { return nc_real(f.value); }
        nc_value operator()(const Bytes& b) const { return nc_bytea(b.data.data(), b.data.size()); }
        nc_value operator()(const Time& t) const { return nc_time(t.micros); }
        nc_value operator()(const Inet& n) const { return nc_inet(n.family, n.addr.data(), n.bits); }
        nc_value operator()(const Cidr& n) const { return nc_cidr(n.family, n.addr.data(), n.bits); }
        nc_value operator()(const Array& a) const {
            std::vector<nc_value> items;
            for (const auto& item : a) items.push_back(to_c(item, store));
            store.push_back(std::move(items));
            return nc_array(store.back().data(), store.back().size());
        }
    };
    return std::visit(Visit{store}, static_cast<const Variant&>(v));
}

inline std::vector<Column> columns_of(const nc_result* r) {
    std::vector<Column> out;
    for (size_t c = 0; c < nc_columns(r); c++)
        out.push_back({nc_column_name(r, c), nc_column_type(r, c), nc_column_element(r, c),
                       nc_column_type_name(r, c) ? nc_column_type_name(r, c) : ""});
    return out;
}

} // namespace detail

/// One statement's rows as they arrive (`Connection::cursor`): iterate it,
/// or call `next`; closes (stopping the statement) when destroyed.
class Cursor {
public:
    explicit Cursor(nc_cursor* cur) : cur_(cur), columns_(detail::columns_of(nc_cursor_result(cur))) {}
    Cursor(const Cursor&) = delete;
    Cursor& operator=(const Cursor&) = delete;
    Cursor(Cursor&& o) noexcept : cur_(std::exchange(o.cur_, nullptr)), columns_(std::move(o.columns_)) {}
    Cursor& operator=(Cursor&& o) noexcept {
        if (this != &o) {
            nc_cursor_close(cur_);
            cur_ = std::exchange(o.cur_, nullptr);
            columns_ = std::move(o.columns_);
        }
        return *this;
    }
    ~Cursor() { nc_cursor_close(cur_); }

    /// The result's columns (empty for a statement without rows).
    const std::vector<Column>& columns() const { return columns_; }

    /// The next row into `row`; false after the last.  Throws the
    /// statement's error when it fails after rows.
    bool next(std::vector<Value>& row) {
        if (!cur_) return false;
        nc_error err;
        int rc = nc_cursor_next(cur_, &err);
        if (rc < 0) throw Error(err.message, err.code, err.hint);
        if (rc == 0) return false;
        const nc_result* r = nc_cursor_result(cur_);
        row.clear();
        for (size_t c = 0; c < nc_columns(r); c++) row.push_back(detail::from_c(*nc_value_at(r, 0, c)));
        return true;
    }

    /// "SELECT", …, once the statement has ended (else empty).
    std::string command() const { return cur_ ? nc_command(nc_cursor_result(cur_)) : ""; }
    /// The rows sent, once the statement has ended.
    uint64_t count() const { return cur_ ? nc_count(nc_cursor_result(cur_)) : 0; }

    /// Stops reading: the server is told to send no more.  The tag stays.
    void close() {
        if (cur_) nc_cursor_stop(cur_);
    }

    class iterator {
    public:
        using iterator_category = std::input_iterator_tag;
        using value_type = std::vector<Value>;
        using difference_type = std::ptrdiff_t;
        using pointer = const value_type*;
        using reference = const value_type&;
        iterator() = default;
        explicit iterator(Cursor* c) : c_(c) { ++*this; }
        reference operator*() const { return row_; }
        pointer operator->() const { return &row_; }
        iterator& operator++() {
            if (c_ && !c_->next(row_)) c_ = nullptr;
            return *this;
        }
        bool operator==(const iterator& o) const { return c_ == o.c_; }
        bool operator!=(const iterator& o) const { return c_ != o.c_; }

    private:
        Cursor* c_ = nullptr;
        value_type row_;
    };
    iterator begin() { return iterator(this); }
    iterator end() { return iterator(); }

private:
    nc_cursor* cur_ = nullptr;
    std::vector<Column> columns_;
};

/// One statement's result as it arrives, a batch of rows at a time with a
/// buffer per column (`Connection::batches`): `next()` moves to the next
/// batch; `values<T>(col)` points into it (valid until the next `next()`).
class Batches {
public:
    explicit Batches(nc_cursor* cur) : cur_(cur), columns_(detail::columns_of(nc_cursor_result(cur))) {}
    Batches(const Batches&) = delete;
    Batches& operator=(const Batches&) = delete;
    Batches(Batches&& o) noexcept : cur_(std::exchange(o.cur_, nullptr)), columns_(std::move(o.columns_)) {}
    Batches& operator=(Batches&& o) noexcept {
        if (this != &o) {
            nc_cursor_close(cur_);
            cur_ = std::exchange(o.cur_, nullptr);
            columns_ = std::move(o.columns_);
        }
        return *this;
    }
    ~Batches() { nc_cursor_close(cur_); }

    const std::vector<Column>& columns() const { return columns_; }

    /// The next batch; false after the last.  Throws the statement's error
    /// when it fails after batches.
    bool next() {
        if (!cur_) return false;
        nc_error err;
        int rc = nc_cursor_next(cur_, &err);
        if (rc < 0) throw Error(err.message, err.code, err.hint);
        return rc == 1;
    }

    /// The rows of the current batch.
    size_t rows() const { return cur_ ? nc_batch_rows(cur_) : 0; }

    /// A fixed-width column's values (`int32_t` for integer and date,
    /// `int64_t` for bigint and timestamps, `double`, …; see nucleus.h).
    template <class T> const T* values(size_t col) const {
        return static_cast<const T*>(nc_batch_data(cur_, col, nullptr));
    }

    bool is_null(size_t col, size_t row) const { return nc_batch_is_null(cur_, col, row) != 0; }

    /// A variable-width value's bytes (text: UTF-8).
    std::string_view text(size_t col, size_t row) const {
        const uint32_t* off = nc_batch_offsets(cur_, col);
        const char* data = static_cast<const char*>(nc_batch_data(cur_, col, nullptr));
        if (!off || !data) return {};
        return std::string_view(data + off[row], off[row + 1] - off[row]);
    }

    std::string command() const { return cur_ ? nc_command(nc_cursor_result(cur_)) : ""; }
    uint64_t count() const { return cur_ ? nc_count(nc_cursor_result(cur_)) : 0; }

    /// Stops reading: the server is told to send no more.
    void close() {
        if (cur_) nc_cursor_stop(cur_);
    }

private:
    nc_cursor* cur_ = nullptr;
    std::vector<Column> columns_;
};

inline std::string Value::str() const {
    std::deque<std::vector<nc_value>> store;
    nc_value v = detail::to_c(*this, store);
    size_t n = nc_format(&v, nullptr, 0);
    std::string s(n, '\0');
    nc_format(&v, s.data(), n + 1);
    return s;
}

/// Cancels one statement (Connection::cancel_token), from any thread.
class CancelToken {
public:
    /// true: the statement was still to be answered — it ends with `57014`,
    /// unless it finishes first; false: it had ended, nothing is stopped.
    bool cancel() const {
        nc_error err;
        int r = nc_cancel(token_.get(), &err);
        if (r < 0) throw Error(err.message, err.code, err.hint);
        return r == 1;
    }

private:
    friend class Connection;
    explicit CancelToken(nc_cancel_token* t) : token_(t, nc_cancel_token_free) {
        if (!t) throw Error("this connection's statements cannot be cancelled", "0A000", "");
    }
    std::shared_ptr<nc_cancel_token> token_;
};

/// A connection; closes when destroyed.  One thread at a time.
class Collection;
class StreamOf;
class QueueOf;
class Subscription;

class Connection {
public:
    explicit Connection(const Config& config = Config()) {
        nc_config c = nc_default_config();
        c.host = config.host.c_str();
        c.port = config.port;
        c.user = config.user.c_str();
        c.password = config.password.c_str();
        c.database = config.database.c_str();
        c.client_name = config.client_name.c_str();
        c.tls = config.tls ? 1 : 0;
        c.tls_ca = config.tls_ca.empty() ? nullptr : config.tls_ca.c_str();
        c.tls_no_verify = config.tls_no_verify ? 1 : 0;
        c.tls_cert = config.tls_cert.empty() ? nullptr : config.tls_cert.c_str();
        c.tls_key = config.tls_key.empty() ? nullptr : config.tls_key.c_str();
        c.token = config.token.empty() ? nullptr : config.token.c_str();
        c.hosts = config.hosts.empty() ? nullptr : config.hosts.c_str();
        c.target = config.target.empty() ? nullptr : config.target.c_str();
        c.load_balance = config.load_balance ? 1 : 0;
        c.failover_timeout_ms = config.failover_timeout_ms;
        nc_error err;
        conn_ = nc_connect(&c, &err);
        if (!conn_) throw Error(err.message, err.code, err.hint);
    }
    Connection(const Connection&) = delete;
    Connection& operator=(const Connection&) = delete;
    Connection(Connection&& o) noexcept : conn_(std::exchange(o.conn_, nullptr)) {}
    Connection& operator=(Connection&& o) noexcept {
        if (this != &o) {
            nc_close(conn_);
            conn_ = std::exchange(o.conn_, nullptr);
        }
        return *this;
    }
    ~Connection() { nc_close(conn_); }

  private:
    /// `r` as a Result (freed).
    static Result take(nc_result* r) {
        Result out;
        out.columns = detail::columns_of(r);
        for (size_t i = 0; i < nc_rows(r); i++) {
            std::vector<Value> row;
            for (size_t c = 0; c < nc_columns(r); c++) row.push_back(detail::from_c(*nc_value_at(r, i, c)));
            out.rows.push_back(std::move(row));
        }
        out.command = nc_command(r);
        out.count = nc_count(r);
        nc_result_free(r);
        return out;
    }

  public:

    /// Runs one statement (or several: the last one's result).
    Result query(const std::string& sql, const std::vector<Value>& params = {}) {
        std::deque<std::vector<nc_value>> store;
        std::vector<nc_value> args;
        for (const auto& p : params) args.push_back(detail::to_c(p, store));
        nc_error err;
        nc_result* r = nc_query(conn_, sql.c_str(), args.data(), args.size(), &err);
        if (!r) throw Error(err.message, err.code, err.hint);
        return take(r);
    }

    /// A statement of a pipeline: its SQL and parameters.
    using Statement = std::pair<std::string, std::vector<Value>>;

    /// Runs `statements` sent without waiting for the replies before
    /// (pipelined, nc_pipeline): a round trip for many.  In each one's
    /// place its Result (a text of several statements: the last one's) or
    /// its Error, not thrown.  Each runs as if sent alone: one that fails
    /// does not stop the rest (inside a transaction block the rest fail as
    /// the block has).  No COPY FROM STDIN.  Throws for the connection.
    std::vector<std::variant<Result, Error>> pipeline(const std::vector<Statement>& statements) {
        std::deque<std::vector<nc_value>> store;
        std::vector<std::vector<nc_value>> args(statements.size());
        std::vector<nc_statement> stmts(statements.size());
        for (size_t i = 0; i < statements.size(); i++) {
            for (const auto& p : statements[i].second) args[i].push_back(detail::to_c(p, store));
            stmts[i] = nc_statement{statements[i].first.c_str(), args[i].data(), args[i].size()};
        }
        std::vector<nc_result*> results(statements.size());
        std::vector<nc_error> errors(statements.size());
        nc_error err;
        if (nc_pipeline(conn_, stmts.data(), stmts.size(), results.data(), errors.data(), &err) != 0)
            throw Error(err.message, err.code, err.hint);
        std::vector<std::variant<Result, Error>> out;
        out.reserve(statements.size());
        for (size_t i = 0; i < statements.size(); i++) {
            if (results[i])
                out.emplace_back(take(results[i]));
            else
                out.emplace_back(Error(errors[i].message, errors[i].code, errors[i].hint));
        }
        return out;
    }

    /// Runs `sql` once for each of `rows` (its parameters), pipelined, all
    /// or none (nc_execute_many): outside a transaction block in one of
    /// their own, inside one in it.  The rows affected or returned, all
    /// told; throws the first failure (nothing it ran outside a block
    /// stays; a block it ran in has failed).
    uint64_t execute_many(const std::string& sql, const std::vector<std::vector<Value>>& rows) {
        if (rows.empty()) return 0;
        const size_t n = rows.front().size();
        std::deque<std::vector<nc_value>> store;
        std::vector<nc_value> args;
        args.reserve(rows.size() * n);
        for (const auto& row : rows) {
            if (row.size() != n) throw Error("every row needs the same number of parameters", "", "");
            for (const auto& p : row) args.push_back(detail::to_c(p, store));
        }
        nc_error err;
        int64_t count = nc_execute_many(conn_, sql.c_str(), args.data(), rows.size(), n, &err);
        if (count < 0) throw Error(err.message, err.code, err.hint);
        return uint64_t(count);
    }

    /// Runs one statement and reads its rows as they arrive, `fetch` at a
    /// time (0: NC_DEFAULT_FETCH): the server sends a batch and waits until
    /// it is read.  Throws when the statement fails before its first row.
    /// Running another statement ends the cursor (what is left is skipped).
    Cursor cursor(const std::string& sql, const std::vector<Value>& params = {}, unsigned fetch = 0) {
        std::deque<std::vector<nc_value>> store;
        std::vector<nc_value> args;
        for (const auto& p : params) args.push_back(detail::to_c(p, store));
        nc_error err;
        nc_cursor* c = nc_cursor_open(conn_, sql.c_str(), args.data(), args.size(), fetch, &err);
        if (!c) throw Error(err.message, err.code, err.hint);
        return Cursor(c);
    }

    /// Runs one statement and reads its result `rows` rows at a time (0:
    /// NC_DEFAULT_BATCH), each column one buffer (protocol version 7).
    Batches batches(const std::string& sql, const std::vector<Value>& params = {}, unsigned rows = 0) {
        std::deque<std::vector<nc_value>> store;
        std::vector<nc_value> args;
        for (const auto& p : params) args.push_back(detail::to_c(p, store));
        nc_error err;
        nc_cursor* c = nc_batches_open(conn_, sql.c_str(), args.data(), args.size(), rows, &err);
        if (!c) throw Error(err.message, err.code, err.hint);
        return Batches(c);
    }

    /// Runs `COPY … FROM STDIN` (`sql`) with `data` (text or CSV, as the
    /// statement says); the rows stored.  A bad row stores nothing.
    uint64_t copy(const std::string& sql, std::string_view data) {
        nc_error err;
        int64_t n = nc_copy(conn_, sql.c_str(), data.data(), data.size(), &err);
        if (n < 0) throw Error(err.message, err.code, err.hint);
        return static_cast<uint64_t>(n);
    }

    /// Presents `secret` — 32 bytes only the user has (a passkey's PRF output,
    /// a device's key) — for `subject`: this session then reads and writes the
    /// subject's sealed rows whose key its user holds (nucleus DOCS.md §8.40).
    /// A message of its own, never a statement's text.  A secret that does not
    /// open the subject's key throws Error with code 28000.
    void present_subject_key(const std::string& subject, const std::array<uint8_t, 32>& secret) {
        nc_error err;
        if (nc_present_subject_key(conn_, subject.c_str(), secret.data(), &err) != 0)
            throw Error(err.message, err.code, err.hint);
    }

    /// Gives `subject`'s key into its user's keeping, wrapped under `secret`
    /// (an administrator's call): from then on only a session that presents
    /// it opens the subject's sealed rows.
    void hold_subject_key(const std::string& subject, const std::array<uint8_t, 32>& secret) {
        nc_error err;
        if (nc_hold_subject_key(conn_, subject.c_str(), secret.data(), &err) != 0)
            throw Error(err.message, err.code, err.hint);
    }

    /// A collection's documents (protocol 9; nucleus DOCS.md §10,
    /// *Documents*): MongoDB's requests, each one message, run by the server
    /// as one statement in this connection's transaction.
    Collection collection(const std::string& name);

    /// A stream's entries (protocol 10; nucleus DOCS.md §8.43): appended,
    /// consumed by a group in this connection's transaction, waited for.
    StreamOf stream_of(const std::string& name);

    /// A task queue's tasks (nucleus DOCS.md §8.45): added, taken under a
    /// lease, finished with their work, failed.
    QueueOf queue_of(const std::string& name);

    /// Subscribes to a query (nucleus DOCS.md §8.47): its result now, kept
    /// by Subscription::changes as commits change it.  Its parameters are
    /// bound now.  Not inside a transaction.
    Subscription subscribe(const std::string& sql, const std::vector<Value>& params = {});

    /// Waits until stream `stream` has an entry after `after`, or
    /// `timeout_ms` has passed — one message, the server waiting without
    /// holding a transaction (nc_wait_stream).  The stream's newest seq.
    int64_t wait_stream(const std::string& stream, int64_t after, uint32_t timeout_ms) {
        nc_error err;
        int64_t n = nc_wait_stream(conn_, stream.c_str(), after, timeout_ms, &err);
        if (n < 0) throw Error(err.message, err.code, err.hint);
        return n;
    }

    /// Runs a document request (nc_document): its result.
    Result document(const nc_document_request& request) {
        nc_error err;
        nc_result* r = nc_document(conn_, &request, &err);
        if (!r) throw Error(err.message, err.code, err.hint);
        return take(r);
    }

    /// The same with the data read from `in` (a file, …), 64 KiB at a time.
    uint64_t copy(const std::string& sql, std::istream& in) {
        nc_error err;
        int rc = nc_copy_start(conn_, sql.c_str(), &err);
        if (rc < 0) throw Error(err.message, err.code, err.hint);
        std::vector<char> buf(1 << 16);
        while (rc == 1 && in) {
            in.read(buf.data(), static_cast<std::streamsize>(buf.size()));
            if (in.gcount() > 0 && nc_copy_write(conn_, buf.data(), static_cast<size_t>(in.gcount()), &err) != 0)
                throw Error(err.message, err.code, err.hint);
        }
        int64_t n = nc_copy_end(conn_, rc == 1 && in.bad() ? "the client could not read its data" : nullptr, &err);
        if (n < 0) throw Error(err.message, err.code, err.hint);
        return static_cast<uint64_t>(n);
    }

    /// BEGIN, `body(*this)`, then COMMIT — or ROLLBACK if it throws.
    template <class F> auto transaction(F body) -> decltype(body(*this)) {
        query("BEGIN");
        try {
            if constexpr (std::is_void_v<decltype(body(*this))>) {
                body(*this);
                query(status() == 2 ? "ROLLBACK" : "COMMIT");
            } else {
                auto v = body(*this);
                query(status() == 2 ? "ROLLBACK" : "COMMIT");
                return v;
            }
        } catch (...) {
            query("ROLLBACK");
            throw;
        }
    }

    /// What cancels the *next* statement sent here, from another thread
    /// while it runs (`57014`; the connection goes on): taken before it, it
    /// names that one alone — late, it stops nothing.  Throws `0A000` where
    /// there is no way to (a server older than protocol version 17, a
    /// connection over a transport of the caller's).
    CancelToken cancel_token() const { return CancelToken(nc_cancel_token_new(conn_)); }

    /// 0 idle, 1 in a transaction block, 2 in a failed block.
    int status() const { return nc_status(conn_); }
    std::string server_version() const { return nc_server_version(conn_); }
    /// The server's role: NC_ROLE_PRIMARY, NC_ROLE_REPLICA,
    /// NC_ROLE_READ_ONLY (-1 from an older server).
    int role() const { return nc_role(conn_); }
    /// The server settled on.
    std::string server_host() const { return nc_server_host(conn_); }
    uint16_t server_port() const { return nc_server_port(conn_); }
    /// The newest commit token seen (kept across reconnects).
    uint64_t last_commit() const { return nc_last_commit(conn_); }
    /// Waits until this server's snapshot has commit `token`, at most
    /// `timeout_ms`: whether it does.
    bool wait_commit(uint64_t token, uint32_t timeout_ms) {
        nc_error err;
        int r = nc_wait_commit(conn_, token, timeout_ms, &err);
        if (r < 0) throw Error(err.message, err.code, err.hint);
        return r == 1;
    }
    /// Connects anew to the server the target asks for.
    void reconnect() {
        nc_error err;
        if (nc_reconnect(conn_, &err) != 0) throw Error(err.message, err.code, err.hint);
    }

private:
    nc_conn* conn_ = nullptr;
};

/// What an update or a replacement did.
struct UpdateResult {
    uint64_t matched = 0;
    uint64_t modified = 0; // the documents it changed
    Value upserted_id;     // the _id of the document an upsert inserted, else NULL
};

/// A find's options: JSON texts (empty: none), skip, limit (0: all).
struct FindOptions {
    std::string projection;
    std::string sort; // its fields in its text's order
    uint64_t skip = 0;
    uint64_t limit = 0;
};

/// A collection's documents (Connection::collection): MongoDB's requests
/// with filter documents.  Filters, documents, updates, projections and
/// sorts are JSON texts ("" or "{}": every document); documents come back as
/// Json, their text.
class Collection {
public:
    Collection(Connection& db, std::string name) : db_(db), name_(std::move(name)) {}

    /// The documents `filter` matches.
    std::vector<Json> find(const std::string& filter = "", const FindOptions& options = {}) {
        auto q = request(NC_DOC_FIND, filter, options.projection, 0);
        q.sort = options.sort.c_str();
        q.skip = options.skip;
        q.limit = options.limit;
        std::vector<Json> out;
        for (auto& row : db_.document(q).rows) out.push_back(row[0].as<Json>());
        return out;
    }

    /// The first document `filter` matches, if any.
    std::optional<Json> find_one(const std::string& filter = "") {
        FindOptions o;
        o.limit = 1;
        auto found = find(filter, o);
        if (found.empty()) return std::nullopt;
        return found[0];
    }

    /// How many documents `filter` matches.
    uint64_t count_documents(const std::string& filter = "") {
        return static_cast<uint64_t>(db_.document(request(NC_DOC_COUNT, filter, "", 0)).rows[0][0].as<int64_t>());
    }

    /// Inserts `document`; its _id (made where it has none).
    Value insert_one(const std::string& document) {
        return db_.document(request(NC_DOC_INSERT, "", document, 0)).rows[0][0];
    }

    /// Inserts `documents`, in their order; their _ids.
    std::vector<Value> insert_many(const std::vector<std::string>& documents) {
        std::string body = "[";
        for (size_t i = 0; i < documents.size(); i++) body += (i ? ", " : "") + documents[i];
        body += "]";
        std::vector<Value> ids;
        for (auto& row : db_.document(request(NC_DOC_INSERT, "", body, 0)).rows) ids.push_back(row[0]);
        return ids;
    }

    /// Updates the first document `filter` matches by `update`'s operators
    /// ({"$set": …}); with `upsert`, inserts one where none matches.
    UpdateResult update_one(const std::string& filter, const std::string& update, bool upsert = false) {
        return updated(NC_DOC_UPDATE, filter, update, upsert ? NC_DOC_UPSERT : 0);
    }

    /// Updates every document `filter` matches.
    UpdateResult update_many(const std::string& filter, const std::string& update, bool upsert = false) {
        return updated(NC_DOC_UPDATE, filter, update, NC_DOC_MANY | (upsert ? NC_DOC_UPSERT : 0));
    }

    /// Replaces the first document `filter` matches (its _id kept).
    UpdateResult replace_one(const std::string& filter, const std::string& document, bool upsert = false) {
        return updated(NC_DOC_REPLACE, filter, document, upsert ? NC_DOC_UPSERT : 0);
    }

    /// Deletes the first document `filter` matches; how many (0 or 1).
    uint64_t delete_one(const std::string& filter) { return db_.document(request(NC_DOC_DELETE, filter, "", 0)).count; }

    /// Deletes every document `filter` matches; how many.
    uint64_t delete_many(const std::string& filter) {
        return db_.document(request(NC_DOC_DELETE, filter, "", NC_DOC_MANY)).count;
    }

private:
    // The request points into its arguments, which outlive it.
    nc_document_request request(nc_document_op op, const std::string& filter, const std::string& body,
                                unsigned flags) const {
        nc_document_request q{};
        q.op = op;
        q.collection = name_.c_str();
        q.filter = filter.c_str();
        q.body = body.c_str();
        q.flags = flags;
        return q;
    }

    UpdateResult updated(nc_document_op op, const std::string& filter, const std::string& body, unsigned flags) {
        auto row = db_.document(request(op, filter, body, flags)).rows[0];
        UpdateResult u;
        u.matched = static_cast<uint64_t>(row[0].as<int64_t>());
        u.modified = static_cast<uint64_t>(row[1].as<int64_t>());
        u.upserted_id = row[2];
        return u;
    }

    Connection& db_;
    std::string name_;
};

inline Collection Connection::collection(const std::string& name) { return Collection(*this, name); }

/// A stream's entries (Connection::stream_of): `append` a row, `consume` a
/// group's next entries in the connection's transaction, `position`,
/// `wait`, and `process` — a group's next batch handled exactly once.
class StreamOf {
public:
    StreamOf(Connection& db, std::string name) : db_(db), name_(std::move(name)) {}

    /// Appends an entry: its columns' values, in order; its seq and time
    /// are the commit's.  In the connection's transaction.
    void append(const std::vector<std::string>& columns, const std::vector<Value>& values) {
        std::string names, marks;
        for (size_t i = 0; i < columns.size(); i++) {
            names += (i ? ", " : "") + ident(columns[i]);
            marks += (i ? ", $" : "$") + std::to_string(i + 1);
        }
        db_.query("INSERT INTO " + ident(name_) + " (" + names + ") VALUES (" + marks + ")", values);
    }

    /// Group `group`'s next entries, at most `limit` (seq first); its
    /// position moves past them in the connection's transaction —
    /// committed with the work done on them, or not at all.
    Result consume(const std::string& group, int64_t limit = 100) {
        return db_.query("CONSUME FROM " + ident(name_) + " GROUP " + ident(group) + " LIMIT $1", {Value(limit)});
    }

    /// Group `group`'s position: the last seq it consumed.
    int64_t position(const std::string& group) {
        return db_.query("SELECT stream_position($1, $2)", {Value(name_), Value(group)}).rows[0][0].as<int64_t>();
    }

    /// Connection::wait_stream on this stream.
    int64_t wait(int64_t after, uint32_t timeout_ms) { return db_.wait_stream(name_, after, timeout_ms); }

    /// One batch for `group`, exactly once: in a transaction, its next
    /// entries (at most `limit`, waiting up to `timeout_ms` for one when
    /// there is none) given to `work(entries)`, which does its work on this
    /// connection; then the commit, the group's position with it.  A
    /// conflict (another consumer of the group took them) runs it again;
    /// an exception of `work` rolls all back and is rethrown.  How many
    /// entries were processed (0: none came in time).  Not inside a
    /// transaction of the caller's.
    template <class F> size_t process(const std::string& group, int64_t limit, uint32_t timeout_ms, F work) {
        bool waited = false;
        for (;;) {
            db_.query("BEGIN");
            try {
                Result entries = consume(group, limit);
                if (entries.rows.empty()) {
                    int64_t at = position(group);
                    db_.query("ROLLBACK");
                    if (waited || timeout_ms == 0) return 0;
                    wait(at, timeout_ms);
                    waited = true;
                    continue;
                }
                work(entries);
                db_.query("COMMIT");
                return entries.rows.size();
            } catch (const Error& e) {
                if (db_.status() != 0) db_.query("ROLLBACK");
                if (e.code() != "40001") throw;
            } catch (...) {
                if (db_.status() != 0) db_.query("ROLLBACK");
                throw;
            }
        }
    }

private:
    static std::string ident(const std::string& s) {
        std::string out = "\"";
        for (char c : s) {
            if (c == '"') out += '"';
            out += c;
        }
        return out + "\"";
    }

    Connection& db_;
    std::string name_;
};

inline StreamOf Connection::stream_of(const std::string& name) { return StreamOf(*this, name); }

/// A task a queue's `take` leased: its id, the attempt it is (finished or
/// failed by that number), and the queue's columns after its own.
struct Task {
    int64_t id = 0;
    int64_t attempt = 0;
    std::vector<Value> values;
};

/// A task queue's tasks (Connection::queue_of): `add` a task, `take` the
/// next ones under a lease, `finish` one in the connection's transaction
/// (its work's), `fail` one, and `process` — tasks taken and each done
/// exactly once.
class QueueOf {
public:
    QueueOf(Connection& db, std::string name) : db_(db), name_(std::move(name)) {}

    /// Adds a task: its columns' values, in order — the queue's own
    /// `priority` (lower first) and `available_at` (a delay) among them if
    /// given.  In the connection's transaction.  Its id.
    int64_t add(const std::vector<std::string>& columns, const std::vector<Value>& values) {
        std::string sql = "INSERT INTO " + ident(name_);
        if (columns.empty()) {
            sql += " DEFAULT VALUES";
        } else {
            std::string names, marks;
            for (size_t i = 0; i < columns.size(); i++) {
                names += (i ? ", " : "") + ident(columns[i]);
                marks += (i ? ", $" : "$") + std::to_string(i + 1);
            }
            sql += " (" + names + ") VALUES (" + marks + ")";
        }
        return db_.query(sql + " RETURNING id", values).rows[0][0].as<int64_t>();
    }

    /// The next available tasks, at most `limit`, leased for `lease_ms`
    /// (negative: the queue's lease) — TAKE, a transaction of its own
    /// unless the connection is in one.
    std::vector<Task> take(int64_t limit = 1, int64_t lease_ms = -1) {
        std::string sql = "TAKE FROM " + ident(name_) + " LIMIT " + std::to_string(limit < 1 ? 1 : limit);
        if (lease_ms >= 0) sql += " LEASE interval '" + std::to_string(lease_ms) + " milliseconds'";
        std::vector<Task> tasks;
        for (auto& row : db_.query(sql).rows) {
            Task t;
            t.id = row[0].as<int64_t>();
            t.attempt = row[1].as<int64_t>();
            t.values.assign(row.begin() + 2, row.end());
            tasks.push_back(std::move(t));
        }
        return tasks;
    }

    /// Finishes `task` (deleted, in the connection's transaction — the one
    /// its work is in); 55000 if its attempt no longer holds it.
    void finish(const Task& task) {
        db_.query("FINISH TASK $1 OF " + ident(name_) + " ATTEMPT $2", {Value(task.id), Value(task.attempt)});
    }

    /// Fails `task`: available again after `retry_after_ms` (negative: the
    /// queue's backoff), or — its last attempt — a dead letter.  "retry" or
    /// "dead".
    std::string fail(const Task& task, const std::optional<std::string>& error = std::nullopt,
                     int64_t retry_after_ms = -1) {
        std::string sql = "FAIL TASK $1 OF " + ident(name_) + " ATTEMPT $2";
        std::vector<Value> params{Value(task.id), Value(task.attempt)};
        if (error) {
            sql += " ERROR $3";
            params.emplace_back(*error);
        }
        if (retry_after_ms >= 0) sql += " RETRY AFTER interval '" + std::to_string(retry_after_ms) + " milliseconds'";
        return db_.query(sql, params).rows[0][0].as<std::string>();
    }

    /// Takes up to `limit` tasks (leased for `lease_ms`, negative: the
    /// queue's) and does each exactly once: in a transaction, `work(task)`
    /// on this connection, then `finish`, then the commit — the work and
    /// the task's end together.  A task whose work throws is rolled back
    /// and failed with the exception's text (retried after the backoff, or
    /// a dead letter); a conflict (40001) runs its work again, until its
    /// finish says the lease ran out and another took it (55000): then it
    /// is left to that one.  How many were finished.  Not inside a
    /// transaction of the caller's.
    template <class F> size_t process(int64_t limit, int64_t lease_ms, F work) {
        auto lost = [](const Error& e) { return e.code() == "40001" || e.code() == "55000"; };
        size_t finished = 0;
        for (const Task& task : take(limit, lease_ms)) {
            for (int tries = 0; tries < 10; tries++) {
                std::string why;
                db_.query("BEGIN");
                try {
                    work(task);
                    finish(task);
                    db_.query("COMMIT");
                    finished++;
                    break;
                } catch (const Error& e) {
                    if (db_.status() != 0) db_.query("ROLLBACK");
                    if (e.code() == "40001") continue;
                    if (e.code() == "55000") break;
                    why = e.what();
                } catch (const std::exception& e) {
                    if (db_.status() != 0) db_.query("ROLLBACK");
                    why = e.what();
                }
                try {
                    fail(task, why);
                } catch (const Error& e) {
                    if (!lost(e)) throw;
                }
                break;
            }
        }
        return finished;
    }

private:
    static std::string ident(const std::string& s) {
        std::string out = "\"";
        for (char c : s) {
            if (c == '"') out += '"';
            out += c;
        }
        return out + "\"";
    }

    Connection& db_;
    std::string name_;
};

inline QueueOf Connection::queue_of(const std::string& name) { return QueueOf(*this, name); }

/// One row's change in a live query's batch: `diff` copies of `row` came
/// (+n) or went (-n); an update is a -1 and a +1.
struct Change {
    int64_t diff = 0;
    std::vector<Value> row;
};

/// A live query (Connection::subscribe): `rows()` its result as of the last
/// batch, kept on this side — the first in the query's order, rows that
/// come after appended, rows gone taken out; `changes(timeout_ms)` the next
/// batch, applied; `close()`.
class Subscription {
public:
    Subscription(Connection& db, const std::string& sql, const std::vector<Value>& params) : db_(db) {
        static uint64_t next = 0;
        name_ = "nc_live_" + std::to_string(++next);
        Result r = db_.query("SUBSCRIBE " + name_ + " AS " + sql, params);
        columns_.assign(r.columns.begin() + (r.columns.size() >= 2 ? 2 : 0), r.columns.end());
        apply(r.rows);
    }

    /// Its name in the session (CHANGES and UNSUBSCRIBE take it).
    const std::string& name() const { return name_; }
    /// The query's columns.
    const std::vector<Column>& columns() const { return columns_; }
    /// The result as of the last batch.
    const std::vector<std::vector<Value>>& rows() const { return rows_; }
    /// The commit the last batch was read at (nc_ts).
    int64_t at() const { return at_; }

    /// The next batch (CHANGES … WAIT), applied to rows(): waiting up to
    /// `timeout_ms` for a commit that changes the result; empty when none
    /// came in time.  An error ends the subscription on the server (its
    /// table dropped, a privilege taken back).
    std::vector<Change> changes(uint32_t timeout_ms = 0) {
        Result r = db_.query("CHANGES " + name_ + " WAIT $1", {Value(int64_t{timeout_ms})});
        return apply(r.rows);
    }

    /// Ends it (UNSUBSCRIBE).
    void close() { db_.query("UNSUBSCRIBE " + name_); }

private:
    static bool same(const std::vector<Value>& a, const std::vector<Value>& b) {
        if (a.size() != b.size()) return false;
        for (size_t i = 0; i < a.size(); i++) {
            if (a[i].index() != b[i].index() || a[i].str() != b[i].str()) return false;
        }
        return true;
    }

    std::vector<Change> apply(std::vector<std::vector<Value>>& batch) {
        std::vector<Change> out;
        for (auto& r : batch) {
            if (r.size() < 2) throw Error("a live query's row without nc_ts, nc_diff", "08P01");
            at_ = r[0].as<int64_t>();
            Change c;
            c.diff = r[1].as<int64_t>();
            c.row.assign(r.begin() + 2, r.end());
            if (c.diff > 0) {
                for (int64_t i = 0; i < c.diff; i++) rows_.push_back(c.row);
            } else {
                for (int64_t i = 0; i < -c.diff; i++) {
                    auto it = std::find_if(rows_.begin(), rows_.end(), [&](const auto& x) { return same(x, c.row); });
                    if (it == rows_.end()) throw Error("a live query's batch took out a row it did not hold", "XX000");
                    rows_.erase(it);
                }
            }
            out.push_back(std::move(c));
        }
        return out;
    }

    Connection& db_;
    std::string name_;
    std::vector<Column> columns_;
    std::vector<std::vector<Value>> rows_;
    int64_t at_ = 0;
};

inline Subscription Connection::subscribe(const std::string& sql, const std::vector<Value>& params) {
    return Subscription(*this, sql, params);
}

/// A client-side encrypted column's keys (nucleus PLAN.md §M14.30 K5,
/// DOCS.md §11; the C driver's nc_column_key): from a 32-byte master key the
/// application keeps and the column's name.  Encrypts values — bytes, a text,
/// an integer — into the `bytea` to store, decrypts them, and makes their
/// blind index (equal values, equal indexes: `WHERE email_index = $1`).
class ColumnKey {
public:
    /// A value an encrypted column holds.
    using Plain = std::variant<Bytes, std::string, int64_t>;

    ColumnKey(const std::array<uint8_t, 32>& master, const std::string& name) {
        nc_column_key_init(&key_, master.data(), name.c_str());
    }

    /// `value` encrypted, with a fresh random nonce (or `nonce`, 24 bytes,
    /// for test vectors only).
    Bytes encrypt(const Plain& value, const uint8_t* nonce = nullptr) const {
        nc_plain_type t;
        const void* data;
        size_t len;
        parts(value, t, data, len);
        Bytes out{std::vector<uint8_t>(len + NC_COLUMN_OVERHEAD)};
        if (nc_encrypt(&key_, t, data, len, nonce, out.data.data()) != 0)
            throw Error("no randomness for a nonce", "58000");
        return out;
    }

    /// The value in `sealed`; Error (22023) when this key did not make it,
    /// or it was changed.
    Plain decrypt(const Bytes& sealed) const {
        if (sealed.data.size() < NC_COLUMN_OVERHEAD)
            throw Error("an encrypted value this column's key does not open", "22023");
        std::vector<uint8_t> out(sealed.data.size() - NC_COLUMN_OVERHEAD + 1);
        nc_plain_type t;
        size_t n;
        if (nc_decrypt(&key_, sealed.data.data(), sealed.data.size(), &t, out.data(), &n) != 0)
            throw Error("an encrypted value this column's key does not open", "22023");
        if (t == NC_PLAIN_TEXT) return std::string(reinterpret_cast<const char*>(out.data()), n);
        if (t == NC_PLAIN_INT) {
            int64_t i;
            std::memcpy(&i, out.data(), 8);
            return i;
        }
        out.resize(n);
        return Bytes{std::move(out)};
    }

    /// `value`'s blind index (16 bytes).
    Bytes blind_index(const Plain& value) const {
        nc_plain_type t;
        const void* data;
        size_t len;
        parts(value, t, data, len);
        Bytes out{std::vector<uint8_t>(NC_BLIND_INDEX_LEN)};
        nc_blind_index(&key_, t, data, len, out.data.data());
        return out;
    }

private:
    static void parts(const Plain& v, nc_plain_type& t, const void*& data, size_t& len) {
        if (auto* b = std::get_if<Bytes>(&v)) {
            t = NC_PLAIN_BYTES, data = b->data.data(), len = b->data.size();
        } else if (auto* s = std::get_if<std::string>(&v)) {
            t = NC_PLAIN_TEXT, data = s->data(), len = s->size();
        } else {
            t = NC_PLAIN_INT, data = &std::get<int64_t>(v), len = 8;
        }
    }

    nc_column_key key_;
};

} // namespace nucleus

#endif // NUCLEUS_HPP
