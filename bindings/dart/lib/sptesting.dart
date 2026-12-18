/// Dart bindings for the sptesting native bridge.
///
/// Open the native library of an application with [SptestingLibrary.open], a scenario with
/// [SptestingSession.open], then talk to the application through the session or through an
/// `http` client, [SptestingHttpClient].
library;

export 'src/exception.dart';
export 'src/http_client.dart';
export 'src/library.dart';
export 'src/outbox.dart';
export 'src/session.dart';
