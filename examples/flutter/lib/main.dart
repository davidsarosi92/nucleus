// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// Notes kept in nucleus inside the app (nucleus PLAN.md §M14.36 DF4): a
// box (a collection) on a database in the app's own folder; the list is
// the box's watch, so a note written anywhere — this screen, a sync, SQL —
// shows up.

import 'dart:async';

// (material_ui on Flutter 3.47 and later; this one on the oldest the
// example claims.)
import 'package:flutter/foundation.dart' show kIsWeb;
// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:nucleus_db/nucleus_db.dart';
import 'package:path_provider/path_provider.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  // In a page the database is the page's (OPFS; the engine in web/nucleus/,
  // `dart run nucleus_db:setup_web`); elsewhere a folder of the app's.
  final db = await Database.open(kIsWeb ? 'notes' : '${(await getApplicationSupportDirectory()).path}/notes');
  final store = BoxStore(await db.connect(), db.connect);
  runApp(NotesApp(await store.box<String>('notes')));
}

class NotesApp extends StatelessWidget {
  final Box<String> notes;
  const NotesApp(this.notes, {super.key});

  @override
  Widget build(BuildContext context) => MaterialApp(
        title: 'nucleus notes',
        theme: ThemeData(colorSchemeSeed: Colors.indigo),
        home: NotesPage(notes),
      );
}

class NotesPage extends StatefulWidget {
  final Box<String> notes;
  const NotesPage(this.notes, {super.key});

  @override
  State<NotesPage> createState() => _NotesPageState();
}

class _NotesPageState extends State<NotesPage> {
  final _text = TextEditingController();
  Map<Object, String> _notes = {};
  StreamSubscription<BoxEvent>? _watch;

  @override
  void initState() {
    super.initState();
    unawaited(_start());
  }

  Future<void> _start() async {
    final changes = await widget.notes.watching();
    _watch = changes.listen((e) => setState(() => e.deleted ? _notes.remove(e.key) : _notes[e.key] = e.value as String));
    final now = await widget.notes.toMap();
    if (mounted) setState(() => _notes = {...now, ..._notes});
  }

  @override
  void dispose() {
    unawaited(_watch?.cancel());
    _text.dispose();
    super.dispose();
  }

  Future<void> _add() async {
    final text = _text.text.trim();
    if (text.isEmpty) return;
    _text.clear();
    // A key that sorts by time: the note's moment in microseconds.
    await widget.notes.put('${DateTime.now().toUtc().microsecondsSinceEpoch}', text);
  }

  @override
  Widget build(BuildContext context) {
    final keys = _notes.keys.toList()..sort((a, b) => '$b'.compareTo('$a'));
    return Scaffold(
      appBar: AppBar(title: const Text('Notes')),
      body: Column(children: [
        Padding(
          padding: const EdgeInsets.all(12),
          child: Row(children: [
            Expanded(
              child: TextField(
                key: const Key('note'),
                controller: _text,
                decoration: const InputDecoration(hintText: 'A note'),
                onSubmitted: (_) => _add(),
              ),
            ),
            IconButton(key: const Key('add'), icon: const Icon(Icons.add), onPressed: _add),
          ]),
        ),
        Expanded(
          child: ListView(children: [
            for (final k in keys)
              ListTile(
                title: Text(_notes[k]!),
                trailing: IconButton(icon: const Icon(Icons.delete_outline), onPressed: () => widget.notes.delete(k)),
              ),
          ]),
        ),
      ]),
    );
  }
}
