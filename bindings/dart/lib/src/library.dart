import 'dart:convert';
import 'dart:ffi';

import 'package:ffi/ffi.dart';

import 'exception.dart';

typedef _OpenNative = Pointer<Utf8> Function(
  Pointer<Utf8>,
  Pointer<Utf8>,
  Pointer<Utf8>,
);
typedef _OpenDart = Pointer<Utf8> Function(
  Pointer<Utf8>,
  Pointer<Utf8>,
  Pointer<Utf8>,
);
typedef _SessionStringNative = Pointer<Utf8> Function(Uint64, Pointer<Utf8>);
typedef _SessionStringDart = Pointer<Utf8> Function(int, Pointer<Utf8>);
typedef _SessionNative = Pointer<Utf8> Function(Uint64);
typedef _SessionDart = Pointer<Utf8> Function(int);
typedef _FreeNative = Void Function(Pointer<Utf8>);
typedef _FreeDart = void Function(Pointer<Utf8>);

/// The native library of an application exporting the sptesting bridge, with its six functions
/// bound.
///
/// Every call decodes the JSON result, releases it with `sptesting_free` and raises a
/// [SptestingException] when the bridge answered `{"error": …}`.
class SptestingLibrary {
  /// Loads the native library at [path] (`.so`, `.dylib` or `.dll`).
  factory SptestingLibrary.open(String path) =>
      SptestingLibrary._(DynamicLibrary.open(path));

  SptestingLibrary._(DynamicLibrary library)
    : _open = library
          .lookup<NativeFunction<_OpenNative>>('sptesting_open')
          .asFunction<_OpenDart>(),
      _login = library
          .lookup<NativeFunction<_SessionStringNative>>('sptesting_login')
          .asFunction<_SessionStringDart>(),
      _request = library
          .lookup<NativeFunction<_SessionStringNative>>('sptesting_request')
          .asFunction<_SessionStringDart>(),
      _outbox = library
          .lookup<NativeFunction<_SessionNative>>('sptesting_outbox')
          .asFunction<_SessionDart>(),
      _close = library
          .lookup<NativeFunction<_SessionNative>>('sptesting_close')
          .asFunction<_SessionDart>(),
      _free = library
          .lookup<NativeFunction<_FreeNative>>('sptesting_free')
          .asFunction<_FreeDart>();

  final _OpenDart _open;
  final _SessionStringDart _login;
  final _SessionStringDart _request;
  final _SessionDart _outbox;
  final _SessionDart _close;
  final _FreeDart _free;

  /// `sptesting_open`: returns the id of the new session.
  int open(String root, String scenario, String? today) =>
      _withUtf8(root, (rootPtr) {
        return _withUtf8(scenario, (scenarioPtr) {
          if (today == null) {
            return _decodeSession(_open(rootPtr, scenarioPtr, nullptr));
          }
          return _withUtf8(
            today,
            (todayPtr) => _decodeSession(_open(rootPtr, scenarioPtr, todayPtr)),
          );
        });
      });

  /// `sptesting_login`: the authentication token of [reference].
  String login(int session, String reference) => _withUtf8(
    reference,
    (ptr) => _decode(_login(session, ptr))['token']! as String,
  );

  /// `sptesting_request`: the decoded JSON response of [requestJson].
  Map<String, Object?> request(int session, String requestJson) =>
      _withUtf8(requestJson, (ptr) => _decode(_request(session, ptr)));

  /// `sptesting_outbox`: the decoded JSON outbox of the session.
  Map<String, Object?> outbox(int session) => _decode(_outbox(session));

  /// `sptesting_close`.
  void close(int session) => _decode(_close(session));

  int _decodeSession(Pointer<Utf8> result) =>
      _decode(result)['session']! as int;

  Map<String, Object?> _decode(Pointer<Utf8> result) {
    if (result == nullptr) {
      throw const SptestingException('the native library returned null');
    }
    final String text;
    try {
      text = result.toDartString();
    } finally {
      _free(result);
    }
    final decoded = jsonDecode(text) as Map<String, Object?>;
    final error = decoded['error'];
    if (error != null) {
      throw SptestingException(error.toString());
    }
    return decoded;
  }
}

/// Runs [action] with [value] as a NUL-terminated UTF-8 string, released afterwards.
T _withUtf8<T>(String value, T Function(Pointer<Utf8>) action) {
  final pointer = value.toNativeUtf8();
  try {
    return action(pointer);
  } finally {
    calloc.free(pointer);
  }
}
