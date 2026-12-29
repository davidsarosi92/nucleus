// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The build hook (nucleus PLAN.md §M14.36 DF3): bundles nucleus's embedded
// engine for the target — Android's ABIs, iOS (device and simulator),
// macOS, Linux, Windows — as the code asset
// `package:nucleus_db/nucleus_embedded`, which lib/src/embedded.dart calls.
//
// Where the library comes from, first that applies (the app's pubspec.yaml,
// `hooks: user_defines: nucleus_db:`):
//
// - `engine: none` — none: a program that only reaches servers;
// - `library: <path>` — a library file of your own build (a relative path
//   is the pubspec's), for whatever the target;
// - `engines: <dir>` — a directory of libraries named as the release names
//   them (`nucleus_embedded-<version>-<target>.<ext>`, what nucleus's
//   scripts/dart-engines.sh builds), the target's taken;
// - else the release's build for the target, downloaded from `url`
//   (default: this package's release on GitHub) and checked against the
//   sha256 sum in hook/engines.json, which the release writes.
//
// The hook never fails a build for want of an engine: the network driver
// works without one; Database.open says why it has none.

import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:code_assets/code_assets.dart';
import 'package:hooks/hooks.dart';
import 'package:nucleus_db/src/crypto.dart' show sha256;

void main(List<String> args) async {
  await build(args, (input, output) async {
    if (!input.config.buildCodeAssets) return;
    final code = input.config.code;
    void say(String s) => stderr.writeln('nucleus_db: $s');
    if (input.userDefines['engine'] == 'none') return;

    final os = code.targetOS;
    final arch = code.targetArchitecture;
    final simulator = os == OS.iOS && code.iOS.targetSdk == IOSSdk.iPhoneSimulator;
    final target = '${os.name}-${arch.name}${simulator ? '-simulator' : ''}';
    final fileName = os.dylibFileName('nucleus_embedded');

    Uri? library = input.userDefines.path('library');
    if (library != null) {
      if (File.fromUri(library).existsSync()) {
        output.dependencies.add(library);
      } else {
        say('no library at ${library.toFilePath()} (hooks.user_defines.nucleus_db.library)');
        library = null;
      }
    }

    final ext = fileName.substring(fileName.lastIndexOf('.'));
    final dir = input.userDefines.path('engines');
    if (library == null && dir != null && Directory.fromUri(dir).existsSync()) {
      final suffix = '-$target$ext';
      final found = Directory.fromUri(dir)
          .listSync()
          .whereType<File>()
          .where((f) => f.uri.pathSegments.last.startsWith('nucleus_embedded-') && f.path.endsWith(suffix))
          .toList();
      if (found.isEmpty) {
        say('no engine for $target in ${dir.toFilePath()} (hooks.user_defines.nucleus_db.engines)');
      } else {
        library = found.first.uri;
        output.dependencies.add(library);
      }
    }

    if (library == null) {
      final enginesFile = input.packageRoot.resolve('hook/engines.json');
      final hasEngines = File.fromUri(enginesFile).existsSync();
      if (hasEngines) output.dependencies.add(enginesFile);
      final engines = hasEngines
          ? jsonDecode(File.fromUri(enginesFile).readAsStringSync()) as Map<String, Object?>
          : const <String, Object?>{};
      final sums = (engines['sums'] as Map?)?.cast<String, String>() ?? const {};
      // nucleus_embedded-0.1.0-android-arm64.so, …-ios-arm64-simulator.dylib
      final asset = 'nucleus_embedded-${engines['version']}-$target$ext';
      final sum = sums[asset];
      if (sum == null) {
        say(
          'no engine for $target in this release of the package: Database.open will say so '
          '(hooks.user_defines.nucleus_db.library names one of your own)',
        );
        return;
      }
      final cached = File.fromUri(input.outputDirectoryShared.resolve('$sum/$fileName'));
      if (!cached.existsSync() || _hex(sha256(cached.readAsBytesSync())) != sum) {
        final base = (input.userDefines['url'] as String?) ?? engines['url'] as String;
        final from = Uri.parse(base.endsWith('/') ? '$base$asset' : '$base/$asset');
        say('downloading $from');
        final bytes = await _download(from);
        if (_hex(sha256(bytes)) != sum) {
          throw StateError('nucleus_db: $from does not have the sum hook/engines.json gives ($sum)');
        }
        cached.parent.createSync(recursive: true);
        final part = File('${cached.path}.part')..writeAsBytesSync(bytes, flush: true);
        part.renameSync(cached.path);
      }
      library = cached.uri;
    }

    output.assets.code.add(
      CodeAsset(package: input.packageName, name: 'nucleus_embedded', linkMode: DynamicLoadingBundled(), file: library),
    );
  });
}

String _hex(List<int> b) => b.map((x) => x.toRadixString(16).padLeft(2, '0')).join();

Future<List<int>> _download(Uri from) async {
  final client = HttpClient()..connectionTimeout = const Duration(seconds: 30);
  try {
    for (var attempt = 1; ; attempt++) {
      try {
        final request = await client.getUrl(from);
        final response = await request.close().timeout(const Duration(minutes: 5));
        if (response.statusCode != 200) {
          throw HttpException('HTTP ${response.statusCode}', uri: from);
        }
        final out = BytesBuilder(copy: false);
        await for (final chunk in response.timeout(const Duration(minutes: 5))) {
          out.add(chunk);
        }
        return out.takeBytes();
      } catch (e) {
        if (attempt == 3) rethrow;
        await Future<void>.delayed(Duration(seconds: 2 * attempt));
      }
    }
  } finally {
    client.close(force: true);
  }
}
