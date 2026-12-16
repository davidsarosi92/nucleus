// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// Inside the app, on the device or simulator (nucleus PLAN.md §M14.36 DF4):
// the drivers' conformance cases on a database in the app's folder, the
// engine the build hook bundled; then the app itself, a note added.
//
//   flutter test integration_test -d <device>

// (material_ui on Flutter 3.47 and later; this one on the oldest the
// example claims.)
// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:integration_test/integration_test.dart';
import 'package:nucleus_db/nucleus_db.dart';
import 'package:nucleus_flutter_example/main.dart';
import 'package:path_provider/path_provider.dart';

import '../../../drivers/dart/test/nucleus_test.dart' as suite;

void main() {
  IntegrationTestWidgetsFlutterBinding.ensureInitialized();

  testWidgets('the conformance cases in the app', (tester) async {
    final failed = await tester.runAsync(() async {
      final dir = await getApplicationSupportDirectory();
      final db = await Database.open('${dir.path}/suite-${DateTime.now().microsecondsSinceEpoch}');
      try {
        return await suite.runInApp(db.connect);
      } finally {
        await db.close();
      }
    });
    expect(failed, 0);
  });

  testWidgets('a note added shows up', (tester) async {
    final box = (await tester.runAsync(() async {
      final dir = await getApplicationSupportDirectory();
      final db = await Database.open('${dir.path}/notes-test');
      final store = BoxStore(await db.connect(), db.connect);
      final box = await store.box<String>('notes');
      await box.clear();
      return box;
    }))!;
    await tester.pumpWidget(NotesApp(box));
    await tester.enterText(find.byKey(const Key('note')), 'buy milk');
    await tester.tap(find.byKey(const Key('add')));
    for (var i = 0; i < 100 && find.text('buy milk').evaluate().isEmpty; i++) {
      await tester.runAsync(() => Future<void>.delayed(const Duration(milliseconds: 50)));
      await tester.pump();
    }
    expect(find.text('buy milk'), findsOneWidget);
    expect(await tester.runAsync(() => box.values()), ['buy milk']);
  });
}
