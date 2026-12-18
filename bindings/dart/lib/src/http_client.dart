import 'package:http/http.dart' as http;

import 'session.dart';

/// An `http` client whose requests are served in memory by the application of a
/// [SptestingSession].
///
/// The complete URL of the request (scheme, host, path and query) reaches the application, which
/// receives it as an absolute URI: it can route on the host, for instance to serve several APIs
/// from one library.
///
/// Closing the client does not close the session.
class SptestingHttpClient extends http.BaseClient {
  /// Creates a client on [session].
  SptestingHttpClient(this.session);

  /// Session serving the requests.
  final SptestingSession session;

  @override
  Future<http.StreamedResponse> send(http.BaseRequest request) async {
    final body = await request.finalize().toBytes();
    final response = session.request(
      request.method,
      request.url.toString(),
      headers: request.headers,
      body: body,
    );
    return http.StreamedResponse(
      Stream.value(response.body),
      response.status,
      contentLength: response.body.length,
      request: request,
      headers: response.headers,
    );
  }
}
