// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// Puts the database's web engine into an app's web/ folder (nucleus
// PLAN.md §M14.36 DF5): the worker that runs it (the JavaScript driver's,
// its scripts) and the engine compiled to WebAssembly, with their
// licences, under web/nucleus/ — where Database.open looks by default.
//
//   dart run nucleus_db:setup_web                  # this release's, downloaded
//   dart run nucleus_db:setup_web --from <dir>     # a build of your own:
//                                                  # <dir>/dist/*.js, <dir>/wasm/
//   dart run nucleus_db:setup_web --out web/nucleus
//
// The download is the release's nucleus_web-<version>.tar.gz, checked
// against the sum the package's hook/engines.json gives.

import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:nucleus_db/src/crypto.dart' show sha256;

Future<void> main(List<String> args) async {
  String? from;
  var out = 'web/nucleus';
  for (var i = 0; i < args.length; i++) {
    switch (args[i]) {
      case '--from':
        from = args[++i];
      case '--out':
        out = args[++i];
      case '-h' || '--help':
        stdout.writeln('dart run nucleus_db:setup_web [--from <dir>] [--out web/nucleus]');
        return;
      default:
        stderr.writeln('setup_web: unknown argument ${args[i]}');
        exit(64);
    }
  }
  final files = from != null ? _fromDir(from) : await _download();
  var n = 0;
  for (final MapEntry(key: name, value: bytes) in files.entries) {
    final f = File('$out/$name');
    f.parent.createSync(recursive: true);
    f.writeAsBytesSync(bytes);
    n++;
  }
  stdout.writeln('setup_web: $n files in $out/ (the worker: $out/dist/worker.js)');
}

/// A build's: `dist/*.js`, `wasm/nucleus.wasm` and the licence files.
Map<String, Uint8List> _fromDir(String dir) {
  final files = <String, Uint8List>{};
  final dist = Directory('$dir/dist');
  if (!dist.existsSync() || !File('$dir/wasm/nucleus.wasm').existsSync()) {
    stderr.writeln(
      'setup_web: $dir has no dist/ or wasm/nucleus.wasm '
      '(nucleus: drivers/js/wasm/build.sh, then npx tsc in drivers/js)',
    );
    exit(1);
  }
  for (final f in dist.listSync().whereType<File>().where((f) => f.path.endsWith('.js'))) {
    files['dist/${f.uri.pathSegments.last}'] = f.readAsBytesSync();
  }
  // The scripts' licence (MIT), the engine's (AGPL-3.0) beside it.
  if (File('$dir/LICENSE').existsSync()) files['dist/LICENSE'] = File('$dir/LICENSE').readAsBytesSync();
  for (final name in const ['nucleus.wasm', 'LICENSE', 'COPYRIGHT', 'THIRD_PARTY.md', 'THIRD_PARTY_CRATES.md']) {
    final f = File('$dir/wasm/$name');
    if (f.existsSync()) files['wasm/$name'] = f.readAsBytesSync();
  }
  return files;
}

/// The release's, from where hook/engines.json says, its sum checked.
Future<Map<String, Uint8List>> _download() async {
  final root = await _packageRoot();
  final engines = File.fromUri(root.resolve('hook/engines.json'));
  if (!engines.existsSync()) {
    stderr.writeln(
      'setup_web: this copy of nucleus_db names no release (no hook/engines.json): '
      'use --from <dir> with a build of your own',
    );
    exit(1);
  }
  final e = jsonDecode(engines.readAsStringSync()) as Map<String, Object?>;
  final name = 'nucleus_web-${e['version']}.tar.gz';
  final sum = (e['sums'] as Map?)?[name] as String?;
  if (sum == null) {
    stderr.writeln('setup_web: the release names no $name');
    exit(1);
  }
  final client = HttpClient()..connectionTimeout = const Duration(seconds: 30);
  try {
    final url = Uri.parse('${e['url']}/$name');
    for (var attempt = 1; ; attempt++) {
      try {
        final rs = await (await client.getUrl(url)).close().timeout(const Duration(minutes: 5));
        if (rs.statusCode != 200) throw HttpException('HTTP ${rs.statusCode}', uri: url);
        final b = BytesBuilder(copy: false);
        await rs.timeout(const Duration(minutes: 5)).forEach(b.add);
        final bytes = b.takeBytes();
        final got = sha256(bytes).map((x) => x.toRadixString(16).padLeft(2, '0')).join();
        if (got != sum) throw StateError('$name: sum $got, the release says $sum');
        return _untar(Uint8List.fromList(gzip.decode(bytes)));
      } catch (err) {
        if (attempt == 3) {
          stderr.writeln('setup_web: cannot fetch $url: $err');
          exit(1);
        }
        await Future<void>.delayed(Duration(seconds: attempt * 2));
      }
    }
  } finally {
    client.close(force: true);
  }
}

/// The nucleus_db package's folder, from the app's package config.
Future<Uri> _packageRoot() async {
  final config = File('.dart_tool/package_config.json');
  if (config.existsSync()) {
    final c = jsonDecode(config.readAsStringSync()) as Map<String, Object?>;
    for (final p in (c['packages'] as List).cast<Map<String, Object?>>()) {
      if (p['name'] == 'nucleus_db') {
        final root = config.uri.resolve(p['rootUri'] as String);
        return root.path.endsWith('/') ? root : Uri.parse('$root/');
      }
    }
  }
  return Platform.script.resolve('../');
}

/// A tar's regular files (ustar: 512-byte headers, the name's prefix
/// field joined).
Map<String, Uint8List> _untar(Uint8List t) {
  final files = <String, Uint8List>{};
  String field(int at, int len) {
    final end = t.indexOf(0, at);
    return ascii.decode(t.sublist(at, end < 0 || end > at + len ? at + len : end), allowInvalid: true);
  }

  for (var at = 0; at + 512 <= t.length;) {
    final name = field(at, 100);
    if (name.isEmpty) break;
    final size = int.parse(field(at + 124, 12).trim().isEmpty ? '0' : field(at + 124, 12).trim(), radix: 8);
    final type = t[at + 156];
    final prefix = field(at + 345, 155);
    final path = prefix.isEmpty ? name : '$prefix/$name';
    if (type == 0x30 || type == 0) {
      final clean = path.startsWith('./') ? path.substring(2) : path;
      if (clean.split('/').contains('..')) throw StateError('setup_web: $path leaves the folder');
      files[clean] = Uint8List.sublistView(t, at + 512, at + 512 + size);
    }
    at += 512 + (size + 511) ~/ 512 * 512;
  }
  return files;
}
