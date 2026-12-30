#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# Starts `nucleus server` (default credentials) on a free port and runs the
# drivers' test suites and the examples against it (PLAN.md §M14.8).
#
#   scripts/driver-tests.sh <path-to-nucleus-binary> [rust|python|js|java|hibernate|c|cpp|swift|dart|go|dotnet|python-embedded|js-embedded|js-wasm|codegen|apps|django ...]
#
# Without a list it runs every language whose toolchain is installed.
# python-embedded and js-embedded (PLAN.md §M14.23) run the Python and
# JavaScript suites again on a database in their own process (the
# embedded edition, built from this checkout), and the `anywhere`
# examples both there and against the server, changing only the
# connection string.  js-wasm runs the JavaScript suite on the edition in
# WebAssembly (the browser's), in Node, on files and in memory, then the
# browser example in headless Chrome (when there is one) across reloads,
# and the playground with its tour.  codegen checks `nucleus codegen`'s
# types in TypeScript, Python, Java and Rust against a schema of every type.
set -euo pipefail
bin=$(cd "$(dirname "${1:?usage: scripts/driver-tests.sh <nucleus binary> [langs]}")" && pwd)/$(basename "$1")
shift
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
# With openssl at hand, a CA and a server certificate (for 127.0.0.1 and
# localhost) of its own, so the drivers' TLS tests run (NUCLEUS_TLS_CA).
tls=()
if command -v openssl >/dev/null; then
  (
    cd "$work"
    printf "[req]\ndistinguished_name=dn\nx509_extensions=ca\nprompt=no\n[dn]\nCN=nucleus test CA\n[ca]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n" >ca.cnf
    openssl req -x509 -config ca.cnf -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 1
    openssl req -newkey rsa:2048 -nodes -keyout server.key -out server.csr -subj "/CN=localhost"
    printf "subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid\n" >ext.cnf
    openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out server.pem -days 1 -extfile ext.cnf
    # A client certificate for the user nucleus (mutual TLS).
    openssl req -newkey rsa:2048 -nodes -keyout client.key -out client.csr -subj "/CN=nucleus"
    printf "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature\nextendedKeyUsage=clientAuth\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid\n" >client.cnf
    openssl x509 -req -in client.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out client.pem -days 1 -extfile client.cnf
    # The same as a PKCS #12 file, for Swift (OpenSSL 3's own defaults are
    # newer than macOS's keychain reads; LibreSSL has no -legacy).
    openssl pkcs12 -export -legacy -in client.pem -inkey client.key -out client.p12 -passout pass:nucleus ||
      openssl pkcs12 -export -in client.pem -inkey client.key -out client.p12 -passout pass:nucleus
  ) >/dev/null 2>&1
  tls=(--tls-cert "$work/server.pem" --tls-key "$work/server.key" --tls-client-ca "$work/ca.pem")
  export NUCLEUS_TLS_CA="$work/ca.pem" NUCLEUS_TLS_CERT="$work/client.pem" NUCLEUS_TLS_KEY="$work/client.key" \
    NUCLEUS_TLS_P12="$work/client.p12"
fi
# A directory (scripts/fake-ldap.py) for drivers_ldap's password, which
# needs TLS.
ldap=()
if [ ${#tls[@]} -gt 0 ]; then
  python3 "$root/scripts/fake-ldap.py" >"$work/ldap.port" &
  ldap_pid=$!
  for _ in $(seq 50); do [ -s "$work/ldap.port" ] && break; sleep 0.1; done
  ldap=(--ldap-url "ldap://127.0.0.1:$(cat "$work/ldap.port")" --ldap-bind-dn "uid={user},ou=people,dc=test")
fi
# An impostor (scripts/fake-server.py), which every driver refuses.
python3 "$root/scripts/fake-server.py" >"$work/impostor.port" &
impostor_pid=$!
for _ in $(seq 50); do [ -s "$work/impostor.port" ] && break; sleep 0.1; done
NUCLEUS_IMPOSTOR=$(cat "$work/impostor.port")
export NUCLEUS_IMPOSTOR
# The test issuer (scripts/fixtures/oidc): its token logs drivers_oidc in.
oidc=(--oidc-issuer https://issuer.nucleus.test --oidc-audience nucleus-driver-tests
  --oidc-jwks "$root/scripts/fixtures/oidc/jwks.json")
# Its Unix socket too, at a short path (a socket's is bounded: 104 bytes
# on macOS), for the drivers' socket tests.
socket=/tmp/nucleus-drivers-$$.sock
"$bin" server "$work/db" --listen 127.0.0.1:0 --web 127.0.0.1:0 --socket "$socket" --history 1h ${tls[@]+"${tls[@]}"} \
  ${ldap[@]+"${ldap[@]}"} "${oidc[@]}" 2>"$work/server.log" &
pid=$!
trap 'kill $pid $impostor_pid ${ldap_pid:-} 2>/dev/null; wait $pid $impostor_pid ${ldap_pid:-} 2>/dev/null || true; rm -rf "$work"; rm -f "$socket"' EXIT
for _ in $(seq 100); do grep -q "listening on" "$work/server.log" 2>/dev/null && break; sleep 0.1; done
port=$(sed -n 's/.*listening on 127\.0\.0\.1:\([0-9]*\).*/\1/p' "$work/server.log" | head -1)
[ -n "$port" ] || { cat "$work/server.log"; echo "server did not start"; exit 1; }
# The nucleus protocol over WebSocket and HTTP (the `web` front end).
web=$(sed -n 's/.* \(127\.0\.0\.1:[0-9]*\) (nucleus protocol over WebSocket and HTTP).*/\1/p' "$work/server.log" | head -1)
[ -n "$web" ] || { cat "$work/server.log"; echo "no web front end"; exit 1; }
export NUCLEUS_HOST=127.0.0.1 NUCLEUS_PORT=$port NUCLEUS_SOCKET=$socket NUCLEUS_WS="ws://nucleus:nucleus@$web/ncp" \
  NUCLEUS_HTTP="http://nucleus:nucleus@$web/ncp"
echo "nucleus server on port $port, web $web"
"$bin" sql -h "127.0.0.1:$port" -c "CREATE USER drivers_oidc" >/dev/null
if [ ${#ldap[@]} -gt 0 ]; then
  "$bin" sql -h "127.0.0.1:$port" -c "CREATE USER drivers_ldap" >/dev/null
  export NUCLEUS_LDAP_USER=drivers_ldap NUCLEUS_LDAP_PASSWORD=ldap-secret
fi
NUCLEUS_TOKEN=$(cat "$root/scripts/fixtures/oidc/token")
export NUCLEUS_TOKEN
# The encrypted columns' format's test vectors, which every driver checks.
export NUCLEUS_VECTORS="$root/drivers/encrypted-columns.txt"
# A server from before protocol 17 cancels no statement: the drivers' tests
# of it are passed over there.
speaks=$("$bin" --version | sed -n 's/^protocol [0-9]*–\([0-9]*\),.*/\1/p')
if [ -z "$speaks" ]; then echo "no protocol version in $bin --version"; exit 1; fi
if [ "$speaks" -lt 17 ]; then
  export NUCLEUS_NO_CANCEL=1
  echo "the server speaks protocol $speaks: cancellation (17) not tested"
fi

have() { command -v "$1" >/dev/null; }
langs=("$@")
if [ ${#langs[@]} -eq 0 ]; then
  have cargo && langs+=(rust)
  have python3 && langs+=(python)
  have node && langs+=(js)
  have javac && langs+=(java)
  have cc && langs+=(c)
  have c++ && langs+=(cpp)
  have swift && langs+=(swift)
  have dart && langs+=(dart)
  have go && langs+=(go)
  have dotnet && langs+=(dotnet)
fi

# The C driver with TLS when OpenSSL is at hand.
ctls=() cflags=() clibs=()
if pkg-config --exists openssl 2>/dev/null; then
  ctls=(TLS=openssl)
  read -r -a cflags <<<"-DNC_WITH_OPENSSL $(pkg-config --cflags openssl)"
  read -r -a clibs <<<"$(pkg-config --libs openssl)"
fi

# A unittest run: its last lines, or, when a test fails, every failure's
# report (CI's log is all there is to go by).
unittest() {
  if "$@" >"$work/unittest.log" 2>&1; then
    tail -3 "$work/unittest.log"
  else
    sed -n '/^======/,$p' "$work/unittest.log"
    return 1
  fi
}

# The Dart package here as the formatter pub.dev scores by has it: a newer
# one's; the oldest Dart supported (CI's) lays some lines out otherwise.
dart_formatted() {
  local v
  v=$(dart --version 2>&1 | sed -n 's/.*version: 3\.\([0-9]*\)\..*/\1/p')
  if [ "${v:-0}" -lt 14 ]; then
    echo "dart 3.${v:-?}: the format is not checked (from 3.14)"
  elif ! dart format -o none --set-exit-if-changed .; then
    echo "not formatted: run \`dart format .\`"
    return 1
  fi
}

for lang in "${langs[@]}"; do
  echo "== $lang"
  case $lang in
    rust)
      cargo run -q --manifest-path "$root/Cargo.toml" -p nucleus-example ;;
    django)
      # Django's cache and task backends (drivers/django/tests/nucleus_tests)
      # and the Kombu transport, a Celery worker through it
      # (drivers/python/tests/test_kombu.py) — against this server.
      python3 -m venv "$work/backends"
      "$work/backends/bin/pip" install -q "Django>=6.1,<6.2" "celery>=5.5"
      (
        cd "$root/drivers/django/tests"
        # (With the embedded edition's library, where it is built: its key.)
        for lib in "$root"/target/release/{libnucleus_embedded.dylib,libnucleus_embedded.so}; do
          [ -f "$lib" ] && export NUCLEUS_EMBEDDED_LIB=$lib && break
        done
        PYTHONPATH="$root/drivers/python:$root/drivers/django:$root/drivers/django/tests" \
          unittest "$work/backends/bin/python" -m django test nucleus_tests --settings=settings_backends
      )
      unittest "$work/backends/bin/python" "$root/drivers/python/tests/test_kombu.py" -v ;;
    python)
      unittest python3 "$root/drivers/python/tests/test_nucleus.py" -v
      unittest python3 "$root/drivers/python/tests/test_pool.py" -v
      python3 "$root/examples/python/quickstart.py"
      python3 "$root/examples/python/memory.py"
      python3 "$root/examples/python/structured.py"
      python3 "$root/examples/python/branches.py"
      python3 "$root/examples/agents/agents.py"
      python3 "$root/examples/live/live.py" ;;
    js)
      node --test "$root/drivers/js/test/nucleus.test.ts"
      node --test "$root/drivers/js/test/pool.test.ts"
      NUCLEUS_URL="$NUCLEUS_WS" node --test "$root/drivers/js/test/nucleus.test.ts"
      NUCLEUS_URL="$NUCLEUS_HTTP" node --test "$root/drivers/js/test/nucleus.test.ts"
      node "$root/examples/js/quickstart.ts"
      node "$root/examples/js/memory.ts"
      node "$root/examples/agents/agents.ts"
      node "$root/examples/live/live.ts" ;;
    java)
      out="$work/java"
      javac -Xlint:all -Werror -d "$out" $(find "$root/drivers/java/src" "$root/examples/java" -name '*.java')
      java -cp "$out" org.nucleusdb.NucleusTest
      java -cp "$out:$root/drivers/java/src/main/resources" org.nucleusdb.jdbc.JdbcTest
      java -cp "$out" Quickstart ;;
    hibernate)
      # The Hibernate dialect over the JDBC driver, on Hibernate 7 (Spring
      # Boot 4) and 6.6 (Spring Boot 3.5); the driver installed first.
      (cd "$root/drivers/java" && mvn -q -B install -Dmaven.test.skip=true)
      for v in 7.4.18.Final 6.6.59.Final; do
        echo "hibernate $v"
        (
          cd "$root/drivers/hibernate"
          mvn -q -B -Dhibernate.version="$v" clean test-compile dependency:build-classpath \
            -Dmdep.outputFile="$work/hibernate-cp.txt" -Dmdep.includeScope=test
          java -cp "target/test-classes:target/classes:$(cat "$work/hibernate-cp.txt")" \
            org.nucleusdb.hibernate.HibernateTest
        )
      done ;;
    c)
      make -s -C "$root/drivers/c" OUT="$work/c" ${ctls[@]+"${ctls[@]}"} test
      "$work/c/test_nucleus"
      cc -std=c99 -Wall -Wextra -Werror ${cflags[@]+"${cflags[@]}"} -I"$root/drivers/c" -o "$work/c/quickstart" \
        "$root/examples/c/quickstart.c" "$root/drivers/c/nucleus.c" ${clibs[@]+"${clibs[@]}"}
      "$work/c/quickstart" ;;
    cpp)
      mkdir -p "$work/cpp"
      cc -std=c99 -Wall -Wextra -Werror ${cflags[@]+"${cflags[@]}"} -c -o "$work/cpp/nucleus.o" "$root/drivers/c/nucleus.c"
      for src in "$root/drivers/cpp/test/test_nucleus.cpp" "$root/examples/cpp/quickstart.cpp"; do
        exe="$work/cpp/$(basename "$src" .cpp)"
        c++ -std=c++17 -Wall -Wextra -Werror -pthread -I"$root/drivers/c" -I"$root/drivers/cpp" \
          -o "$exe" "$src" "$work/cpp/nucleus.o" ${clibs[@]+"${clibs[@]}"}
        "$exe"
      done ;;
    dart)
      # The Dart and Flutter driver (PLAN.md §M14.36) against the server;
      # its build hook's packages fetched when not in the cache.
      (cd "$root/drivers/dart" && { dart pub get --offline >/dev/null 2>&1 || dart pub get >/dev/null; } \
        && dart analyze --fatal-infos . >/dev/null \
        && dart_formatted \
        && dart run test/nucleus_test.dart)
      # The graphql package's store over it (its one dependency besides).
      (cd "$root/drivers/dart_graphql" && { dart pub get --offline >/dev/null 2>&1 || dart pub get >/dev/null; } \
        && dart analyze --fatal-infos . >/dev/null \
        && dart_formatted \
        && NUCLEUS_URL="nucleus://$NUCLEUS_HOST:$NUCLEUS_PORT/nucleus" dart run test/store_test.dart) ;;
    dart-embedded)
      # The Dart suite on a database in the process (PLAN.md §M14.36 DF2,
      # DF3), the engine bundled by the package's build hook as an app's
      # would be — a package of an app's shape, its hooks.user_defines
      # naming this checkout's library — with the server beside it (sync).
      cargo build -q --release --manifest-path "$root/Cargo.toml" -p nucleus-embedded
      lib="$root/target/release/libnucleus_embedded.so"
      [ -f "$lib" ] || lib="$root/target/release/libnucleus_embedded.dylib"
      app="$work/dart-app"
      mkdir -p "$app/bin"
      printf 'name: dart_app\nenvironment:\n  sdk: ^3.10.0\ndependencies:\n  nucleus_db:\n    path: %s\nhooks:\n  user_defines:\n    nucleus_db:\n      library: %s\n' \
        "$root/drivers/dart" "$lib" >"$app/pubspec.yaml"
      printf "import '%s' as t;\nFuture<void> main() => t.main();\n" "$root/drivers/dart/test/nucleus_test.dart" >"$app/bin/main.dart"
      (cd "$app" && dart pub get >/dev/null && NUCLEUS_URL="file:$work/dart-embedded" dart run bin/main.dart)
      # And compiled ahead of time, the library beside the program.
      printf "import 'package:nucleus_db/nucleus_db.dart';\nFuture<void> main() async {\n  final db = await Database.open(':memory:');\n  final c = await db.connect();\n  print('compiled: \${(await c.query('SELECT 6 * 7')).rows[0][0]}');\n  await db.close();\n}\n" >"$app/bin/compiled.dart"
      (cd "$app" && dart build cli -t bin/compiled.dart -o "$work/dart-compiled" >/dev/null \
        && "$work/dart-compiled/bundle/bin/compiled" | tee /dev/stderr | grep -qx 'compiled: 42')
      # The package's example, as its page on pub.dev shows it.
      printf "import '%s' as e;\nFuture<void> main() => e.main();\n" "$root/drivers/dart/example/main.dart" >"$app/bin/example.dart"
      (cd "$app" && dart run bin/example.dart) ;;
    swift)
      # The driver over the C driver; NucleusEmbedded too when its
      # XCFramework is built (drivers/swift/build-xcframework.sh).
      swift test --package-path "$root/drivers/swift" --scratch-path "$work/swift" 2>&1 | grep -E "^Test Suite 'All tests'|Executed|error" | tail -3
      swift run --package-path "$root/examples/swift-cli" --scratch-path "$work/swift-example" quickstart ;;
    go)
      # The driver, with the race detector (its connection is used by a
      # goroutine at a time; a cancellation comes from another).
      (cd "$root/drivers/go" && go vet ./... && go test -race -count=1 -timeout 180s ./...) ;;
    dotnet)
      # bin/ and obj/ outside the sources.
      dotnet run -f net10.0 --artifacts-path "$work/dotnet" --project "$root/drivers/dotnet/test/Nucleus.Data.Tests" ;;
    apps)
      # The example applications (examples/*/README.md), each against this
      # server as a deployment would run it: first with the defaults, then
      # with TLS, a client certificate (the password wrong: the certificate
      # logs in) and a cluster's list whose first member does not answer —
      # the settings from the environment as they would be set.  Built on
      # this checkout's drivers.
      [ ${#tls[@]} -gt 0 ] || { echo "apps: openssl is needed (TLS)"; exit 1; }
      plain=(env -u NUCLEUS_TLS_CA -u NUCLEUS_TLS_CERT -u NUCLEUS_TLS_KEY)
      full=(env NUCLEUS_PASSWORD=wrong NUCLEUS_POOL_SIZE=2 BOOKSHELF_EXPECT_HOST="localhost:$port")
      url="nucleus://nucleus@127.0.0.1:$port/nucleus"
      urls="nucleus://nucleus@127.0.0.1:1,localhost:$port/nucleus"
      echo "app: spring-boot"
      (cd "$root/drivers/java" && mvn -q -B install -Dmaven.test.skip=true)
      (cd "$root/drivers/hibernate" && mvn -q -B install -Dmaven.test.skip=true)
      (
        cd "$root/examples/spring-boot"
        "${plain[@]}" mvn -q -B test
        SPRING_PROFILES_ACTIVE=tls,mtls NUCLEUS_JDBC_URL="jdbc:nucleus://127.0.0.1:1,localhost:$port/nucleus" \
          "${full[@]}" mvn -q -B test
        rm -r target
      )
      echo "app: django"
      python3 -m venv "$work/django"
      "$work/django/bin/pip" install -q "Django>=6.1,<6.2"
      (
        cd "$root/examples/django"
        export PYTHONPATH="$root/drivers/python:$root/drivers/django"
        "${plain[@]}" "$work/django/bin/python" manage.py test
        NUCLEUS_PORT=1 NUCLEUS_HOSTS="localhost:$port" "${full[@]}" "$work/django/bin/python" manage.py test
      )
      echo "app: express"
      (cd "$root/drivers/js" && npm install --no-package-lock --no-audit --no-fund --silent && npx tsc)
      (
        cd "$root/examples/express"
        npm install --no-package-lock --no-audit --no-fund --silent
        npm install --no-save --no-package-lock --no-audit --no-fund --silent "$root/drivers/js"
        NUCLEUS_URL=$url "${plain[@]}" npm test --silent
        NUCLEUS_URL=$urls "${full[@]}" npm test --silent
      )
      echo "app: axum"
      (
        cd "$root/examples/axum"
        export CARGO_TARGET_DIR="$root/target/examples"
        # (Not --locked: the lock file names this checkout's crates by the
        # version of the release before; the others stay as it has them.)
        "${plain[@]}" cargo test -q
        NUCLEUS_PORT=1 NUCLEUS_HOSTS="localhost:$port" "${full[@]}" cargo test -q
      )
      echo "app: python-service"
      (
        cd "$root/examples/python-service"
        export PYTHONPATH="$root/drivers/python"
        NUCLEUS_URL=$url "${plain[@]}" python3 -m unittest -q test_bookshelf
        NUCLEUS_URL=$urls "${full[@]}" python3 -m unittest -q test_bookshelf
      ) ;;
    mirror-*)
      # A driver's own repository (PLAN.md §M28 D2): its tree at HEAD as
      # scripts/drivers-mirror.py makes it, standing alone, its tests run
      # from its root as a user's would (the vectors found there).
      [ -d "$work/mirrors" ] || python3 "$root/scripts/drivers-mirror.py" snapshot all "$work/mirrors" >/dev/null
      (
        cd "$work/mirrors/nucleus-${lang#mirror-}"
        unset NUCLEUS_VECTORS
        case $lang in
          mirror-python) unittest python3 tests/test_nucleus.py -v && unittest python3 tests/test_pool.py -v ;;
          mirror-js) node --test test/nucleus.test.ts ;;
          mirror-go) go vet ./... && go test -count=1 -timeout 180s ./... ;;
          mirror-dotnet) dotnet run -f net10.0 --project test/Nucleus.Data.Tests ;;
          mirror-dart) dart pub get >/dev/null && dart analyze --fatal-infos && dart run test/nucleus_test.dart ;;
          mirror-java)
            javac -Xlint:all -Werror -d "$work/mirror-java" $(find src -name '*.java')
            java -cp "$work/mirror-java" org.nucleusdb.NucleusTest
            java -cp "$work/mirror-java:src/main/resources" org.nucleusdb.jdbc.JdbcTest ;;
          mirror-c)
            make -s OUT="$work/mirror-c" ${ctls[@]+"${ctls[@]}"} test
            "$work/mirror-c/test_nucleus" ;;
          mirror-cpp)
            mkdir -p "$work/mirror-cpp"
            cc -std=c99 -Wall -Wextra -Werror ${cflags[@]+"${cflags[@]}"} -c -o "$work/mirror-cpp/nucleus.o" c/nucleus.c
            c++ -std=c++17 -Wall -Wextra -Werror -Ic -I. -o "$work/mirror-cpp/test" \
              test/test_nucleus.cpp "$work/mirror-cpp/nucleus.o" ${clibs[@]+"${clibs[@]}"}
            "$work/mirror-cpp/test" ;;
          mirror-swift)
            swift build --build-tests --package-path . --scratch-path "$work/mirror-swift" 2>&1 | grep -E "error|Compiling|Build complete" | tail -3 ;;
          *) echo "no mirror test for $lang"; exit 1 ;;
        esac
      ) ;;
    python-embedded)
      cargo build -q --release --manifest-path "$root/Cargo.toml" -p nucleus-embedded
      for lib in "$root"/target/release/{libnucleus_embedded.dylib,libnucleus_embedded.so,nucleus_embedded.dll}; do
        [ -f "$lib" ] && export NUCLEUS_EMBEDDED_LIB=$lib && break
      done
      NUCLEUS_URL="file:$work/py-embedded" unittest python3 "$root/drivers/python/tests/test_nucleus.py" -v
      (unset NUCLEUS_HOST; unittest python3 "$root/drivers/python/tests/test_pool.py" -v)
      python3 "$root/examples/python/anywhere.py" "file:$work/py-anywhere"
      python3 "$root/examples/python/anywhere.py" ":memory:"
      python3 "$root/examples/python/memory.py" ":memory:"
      python3 "$root/examples/python/structured.py" ":memory:"
      python3 "$root/examples/python/branches.py" "file:$work/py-branches"
      python3 "$root/examples/agents/agents.py" "file:$work/py-agents"
      python3 "$root/examples/live/live.py" "file:$work/py-live"
      python3 "$root/examples/sync/sync.py" "file:$work/py-sync"
      python3 "$root/examples/sync/sync.py" "nucleus://nucleus:nucleus@127.0.0.1:$port/nucleus"
      python3 "$root/examples/python/anywhere.py" "nucleus://nucleus:nucleus@127.0.0.1:$port/nucleus" ;;
    js-embedded)
      "$root/drivers/js/native/build.sh"
      NUCLEUS_URL="file:$work/js-embedded" node --test "$root/drivers/js/test/nucleus.test.ts"
      NUCLEUS_URL=":memory:" node --test "$root/drivers/js/test/pool.test.ts"
      node "$root/examples/js/anywhere.ts" "file:$work/js-anywhere"
      node "$root/examples/js/anywhere.ts" ":memory:"
      node "$root/examples/js/memory.ts" ":memory:"
      node "$root/examples/agents/agents.ts" "file:$work/js-agents"
      node "$root/examples/live/live.ts" "file:$work/js-live"
      node "$root/examples/sync/sync.ts" "file:$work/js-sync"
      node "$root/examples/js/anywhere.ts" "nucleus://nucleus:nucleus@127.0.0.1:$port/nucleus" ;;
    js-wasm)
      "$root/drivers/js/wasm/build.sh"
      (cd "$root/drivers/js" && npm install --no-package-lock --no-audit --no-fund --silent && npx tsc)
      NUCLEUS_POOL="$work/js-wasm-pool" NUCLEUS_URL="wasm:file:suite" node --test "$root/drivers/js/test/nucleus.test.ts"
      NUCLEUS_URL="wasm::memory:" node --test "$root/drivers/js/test/nucleus.test.ts"
      # A server from the browser's entry, over a WebSocket and over HTTP.
      NUCLEUS_URL="wasm:$NUCLEUS_WS" node --test "$root/drivers/js/test/nucleus.test.ts"
      NUCLEUS_URL="wasm:$NUCLEUS_HTTP" node --test "$root/drivers/js/test/nucleus.test.ts"
      if [ -n "${CHROME:-}" ] || [ -x "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" ] || command -v google-chrome >/dev/null; then
        node "$root/drivers/js/test/browser.mjs"
        # The playground (PLAN.md §M14.17 E4, E5): the tour, every step.
        node "$root/playground/test.mjs"
      else
        echo "no Chrome: the browser test is skipped"
      fi ;;
    dart-web)
      # The Dart driver in a page (PLAN.md §M14.36 DF5): its tests compiled
      # to JavaScript and to WebAssembly, the engine in the JavaScript
      # driver's worker, then
      # a server over the page's WebSocket; headless Chrome.
      [ -f "$root/drivers/js/wasm/nucleus.wasm" ] || "$root/drivers/js/wasm/build.sh"
      [ -f "$root/drivers/js/dist/worker.js" ] ||
        (cd "$root/drivers/js" && npm install --no-package-lock --no-audit --no-fund --silent && npx tsc)
      (cd "$root/drivers/dart" && dart pub get --offline >/dev/null 2>&1 || dart pub get >/dev/null)
      (cd "$root/drivers/dart" && dart compile js -O1 -o test/web/main.dart.js test/web/main.dart >/dev/null &&
        dart compile wasm -O1 -o test/web/wasm/main.wasm test/web/main.dart >/dev/null)
      if [ -n "${CHROME:-}" ] || [ -x "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" ] || command -v google-chrome >/dev/null; then
        # Compiled to JavaScript, and to WebAssembly.
        node "$root/drivers/js/test/browser.mjs" --page "drivers/dart/test/web/wasm.html?ws=$NUCLEUS_WS"
        node "$root/drivers/js/test/browser.mjs" --page "drivers/dart/test/web/index.html?ws=$NUCLEUS_WS"
      else
        echo "no Chrome: the Dart page test is skipped"
      fi ;;
    codegen)
      # nucleus codegen (PLAN.md §M14.16 M5, M6): the types of a schema of
      # every type and the functions of named queries over it, in each
      # language, compiled strictly and reading its rows.
      fx="$root/scripts/fixtures/codegen" cg="$work/codegen"
      mkdir -p "$cg/rust/src"
      "$bin" sql -h "127.0.0.1:$port" <"$fx/schema.sql" >/dev/null
      js="$root/drivers/js/src/index.ts"
      "$bin" codegen ts -h "127.0.0.1:$port" --import "$js" --out "$cg/schema.ts"
      "$bin" codegen ts -h "127.0.0.1:$port" --import "$js" --queries "$fx/queries.sql" --out "$cg/queries.ts"
      sed "s|\"nucleus-db\"|\"$js\"|" "$fx/check.ts" >"$cg/check.ts"
      echo '{"type": "module"}' >"$cg/package.json"
      [ -x "$root/drivers/js/node_modules/.bin/tsc" ] ||
        (cd "$root/drivers/js" && npm install --no-package-lock --no-audit --no-fund --silent)
      printf '{"compilerOptions": {"target": "ES2022", "module": "NodeNext", "moduleResolution": "NodeNext", "strict": true, "noEmit": true, "allowImportingTsExtensions": true, "skipLibCheck": true, "types": ["node"], "typeRoots": ["%s"]}, "files": ["check.ts", "schema.ts", "queries.ts"]}\n' \
        "$root/drivers/js/node_modules/@types" >"$cg/tsconfig.json"
      "$root/drivers/js/node_modules/.bin/tsc" -p "$cg/tsconfig.json"
      node "$cg/check.ts"
      "$bin" codegen python -h "127.0.0.1:$port" --out "$cg/schema.py"
      "$bin" codegen python -h "127.0.0.1:$port" --queries "$fx/queries.sql" --out "$cg/queries.py"
      python3 "$fx/check.py" "$cg"
      "$bin" codegen java -h "127.0.0.1:$port" --out "$cg/Schema.java"
      "$bin" codegen java -h "127.0.0.1:$port" --queries "$fx/queries.sql" --out "$cg/Queries.java"
      javac -Xlint:all -Werror -d "$cg/java" $(find "$root/drivers/java/src/main" -name '*.java') "$cg/Schema.java" "$cg/Queries.java" "$fx/Check.java"
      java -cp "$cg/java" Check
      "$bin" codegen rust -h "127.0.0.1:$port" --out "$cg/rust/src/schema.rs"
      "$bin" codegen rust -h "127.0.0.1:$port" --queries "$fx/queries.sql" --out "$cg/rust/src/queries.rs"
      cp "$fx/check.rs" "$cg/rust/src/main.rs"
      printf '[package]\nname = "codegen-check"\nversion = "0.0.0"\nedition = "2024"\n\n[dependencies]\nnucleus-client = { path = "%s" }\n\n[workspace]\n' \
        "$root/crates/client" >"$cg/rust/Cargo.toml"
      CARGO_TARGET_DIR="$root/target/codegen-check" cargo clippy -q --manifest-path "$cg/rust/Cargo.toml" -- -D warnings
      CARGO_TARGET_DIR="$root/target/codegen-check" cargo run -q --manifest-path "$cg/rust/Cargo.toml"
      # The sample project: migrations, queries, the code made of them.
      "$root/examples/migrations/run.sh" "$bin" ;;
    *) echo "unknown language $lang"; exit 1 ;;
  esac
done
echo "driver tests passed: ${langs[*]}"
