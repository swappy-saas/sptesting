/// An error reported by the native bridge (`{"error": "…"}`), or a use of a closed session.
class SptestingException implements Exception {
  /// Creates an exception carrying the [message] of the bridge.
  const SptestingException(this.message);

  /// Message of the bridge.
  final String message;

  @override
  String toString() => 'SptestingException: $message';
}
