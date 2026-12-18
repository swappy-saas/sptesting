# sptesting for Dart and Flutter

Dart bindings for the [sptesting](https://github.com/swappy-saas/sptesting) native bridge.
Your Rust HTTP application runs in memory, in a native library, on a sptesting scenario (a real
Postgres database loaded from Jsonnet, Redis, mocks of S3, push, mail, Slack…); your Dart or
Flutter tests call it through `dart:ffi`, with the `http` package.

Compatible with **sptesting 0.7.x** (the `ffi` feature). Pure Dart: no Flutter dependency.

## Install

```yaml
dev_dependencies:
  sptesting: ^0.1.0
  test: ^1.25.0 # or flutter_test
```

## Build the native library

The library is your application compiled as a `cdylib` that calls `sptesting::export_ffi!`; see
"Native bridge for other languages" in the [main README](../../README.md#native-bridge-for-other-languages).
A complete small application is in [`examples/ffi_library`](../../examples/ffi_library):

```sh
cargo build -p ffi_library   # target/debug/libffi_library.so (.dylib on macOS, .dll on Windows)
```

## Use

```dart
import 'package:http/http.dart' as http;
import 'package:sptesting/sptesting.dart';
import 'package:test/test.dart';

void main() {
  final library = SptestingLibrary.open('target/debug/libffi_library.so');

  test('adds a member', () async {
    final session = SptestingSession.open(
      library,
      root: 'examples/ffi_library', // where sptesting.toml is looked up
      scenario: 'library',
    );
    addTearDown(session.close);
    final client = SptestingHttpClient(session);

    final token = session.login('@pg.members.alice');
    final created = await client.post(
      Uri.parse('http://localhost/members'),
      headers: {'authorization': 'Bearer $token'},
      body: '{"first_name": "Zed"}',
    );
    expect(created.statusCode, 201);
    expect(session.outbox().mail.single.subject, 'Welcome');
  });
}
```

`SptestingHttpClient` is an `http.BaseClient`: hand it to the code under test in place of
`http.Client()`. The complete URL (scheme, host, path and query) reaches the application, which
can route on the host. Bodies are sent as bytes, so JSON, binary and `http.MultipartRequest` all work. Closing the client does not
close the session.

With Flutter, the same code runs in `testWidgets`. The native calls are synchronous (they block
on a runtime of their own), so they work in the simulated time of `testWidgets` without
`tester.runAsync`:

```dart
testWidgets('shows the members', (tester) async {
  final session = SptestingSession.open(library, root: root, scenario: 'library');
  addTearDown(session.close);
  await tester.pumpWidget(App(client: SptestingHttpClient(session)));
  await tester.pumpAndSettle();
  expect(find.text('Claire'), findsOneWidget);
});
```

## API

| | |
|---|---|
| `SptestingLibrary.open(path)` | loads the native library and binds its six functions |
| `SptestingSession.open(library, root:, scenario:, today:)` | opens a scenario with a database copy of its own |
| `session.login(reference)` | token of a row of the scenario, e.g. `@pg.members.alice` |
| `session.request(method, url, headers:, body:)` | low level request, returns a `SptestingResponse` |
| `session.outbox()` | `SptestingOutbox` with `push`, `mail`, `slack` |
| `session.close()` | drops the database copy; idempotent |
| `SptestingHttpClient(session)` | `http` client served by the application |

Errors reported by the bridge, and any use of a closed session, are `SptestingException`s.
Always close sessions: a session that is never closed leaves its database copy to the cleanup of
the next processes.

## Memory contract

Arguments are copied to native UTF-8 strings (`toNativeUtf8`) and freed with `malloc.free` after each call. Every
result of the library is a native string that the package decodes and releases with
`sptesting_free`, whatever happens (`try`/`finally`). Nothing native is ever kept: there is
nothing to free from your code.

## License

MIT, see [LICENSE](LICENSE).
