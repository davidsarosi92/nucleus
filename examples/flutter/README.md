# nucleus in a Flutter app

Notes kept in nucleus inside the app (nucleus PLAN.md §M14.36): a box on
a database in the app's own folder, the list kept by the box's `watch`.
The engine comes with the `nucleus_db` package (its build hook); in this
repository, from this checkout's build.

```sh
scripts/dart-engines.sh macos-arm64          # the targets you run on
cd examples/flutter
flutter create --platforms=android,ios,macos,linux,windows .   # Flutter's folders
flutter run -d macos
flutter test integration_test -d macos       # the conformance cases in the app
```

On the web the engine runs in a worker of the page, its files put into
`web/nucleus/` first:

```sh
flutter create --platforms=web .
dart run nucleus_db:setup_web --from ../../drivers/js   # a release: no --from
flutter run -d chrome
```
