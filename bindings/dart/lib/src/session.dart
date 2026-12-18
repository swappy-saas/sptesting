import 'dart:convert';
import 'dart:typed_data';

import 'exception.dart';
import 'library.dart';
import 'outbox.dart';

/// Response of the application to a request of a [SptestingSession].
class SptestingResponse {
  /// Creates a response.
  const SptestingResponse({
    required this.status,
    required this.headers,
    required this.body,
  });

  /// HTTP status code.
  final int status;

  /// Response headers, names in lower case; a header that occurs several times is joined with
  /// `, `.
  final Map<String, String> headers;

  /// Decoded body.
  final Uint8List body;
}

/// An opened scenario with its application: a database copy of its own, independent from the
/// other sessions.
///
/// Every call is synchronous, so it works in the simulated time of Flutter's `testWidgets`
/// without `runAsync`. Call [close] when the test ends.
class SptestingSession {
  SptestingSession._(this._library, this._id);

  /// Opens [scenario] of the project found from the directory [root] (where `sptesting.toml`
  /// is looked up) and builds the application on it.
  ///
  /// [today], when given, is the date of the scenario (only its year, month and day are used).
  static SptestingSession open(
    SptestingLibrary library, {
    required String root,
    required String scenario,
    DateTime? today,
  }) {
    final id = library.open(
      root,
      scenario,
      today == null ? null : _date(today),
    );
    return SptestingSession._(library, id);
  }

  final SptestingLibrary _library;
  final int _id;
  bool _closed = false;

  /// Authentication token of the row [reference] of the scenario, e.g. `@pg.members.alice`.
  String login(String reference) {
    _ensureOpen();
    return _library.login(_id, reference);
  }

  /// Sends a request to the application. [url] is a path with query, or a full URL.
  SptestingResponse request(
    String method,
    String url, {
    Map<String, String> headers = const {},
    List<int> body = const [],
  }) {
    _ensureOpen();
    final response = _library.request(
      _id,
      jsonEncode({
        'method': method,
        'url': url,
        'headers': headers,
        'body_base64': base64Encode(body),
      }),
    );
    return SptestingResponse(
      status: response['status']! as int,
      headers: (response['headers']! as Map<String, Object?>)
          .cast<String, String>(),
      body: base64Decode(response['body_base64']! as String),
    );
  }

  /// What the application sent through the push, mail and Slack mocks of the session, in
  /// order.
  SptestingOutbox outbox() {
    _ensureOpen();
    return SptestingOutbox.fromJson(_library.outbox(_id));
  }

  /// Closes the session: drops its database copy. Closing a closed session does nothing.
  void close() {
    if (_closed) {
      return;
    }
    _closed = true;
    _library.close(_id);
  }

  void _ensureOpen() {
    if (_closed) {
      throw SptestingException('session $_id is closed');
    }
  }

  static String _date(DateTime date) {
    String pad(int value, int width) => value.toString().padLeft(width, '0');
    return '${pad(date.year, 4)}-${pad(date.month, 2)}-${pad(date.day, 2)}';
  }
}
