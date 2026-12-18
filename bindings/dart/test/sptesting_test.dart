import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:http/http.dart' as http;
import 'package:sptesting/sptesting.dart';
import 'package:test/test.dart';

/// Native library of `examples/ffi_library`, built by `cargo build -p ffi_library`.
SptestingLibrary openLibrary() {
  final path = Platform.environment['SPTESTING_EXAMPLE_LIB'];
  if (path == null || path.isEmpty) {
    throw StateError(
      'set SPTESTING_EXAMPLE_LIB to the library built by `cargo build -p ffi_library`',
    );
  }
  return SptestingLibrary.open(path);
}

/// Project of the example: the tests run from `bindings/dart`.
String exampleRoot() => Directory.current.parent.parent.uri
    .resolve('examples/ffi_library')
    .toFilePath();

const base = 'http://localhost';

Map<String, String> bearer(String token) => {'authorization': 'Bearer $token'};

void main() {
  late SptestingLibrary library;
  final sessions = <SptestingSession>[];

  setUpAll(() => library = openLibrary());

  SptestingSession open({String scenario = 'library', DateTime? today}) {
    final session = SptestingSession.open(
      library,
      root: exampleRoot(),
      scenario: scenario,
      today: today,
    );
    sessions.add(session);
    return session;
  }

  tearDown(() {
    for (final session in sessions) {
      session.close();
    }
    sessions.clear();
  });

  test('a session goes from open to close', () async {
    final session = open();
    final client = SptestingHttpClient(session);
    final token = session.login('@pg.members.alice');
    expect(token, startsWith('token-'));

    final refused = await client.post(
      Uri.parse('$base/members'),
      body: jsonEncode({'first_name': 'Zed'}),
    );
    expect(refused.statusCode, 401);

    final created = await client.post(
      Uri.parse('$base/members'),
      headers: bearer(token),
      body: jsonEncode({'first_name': 'Zed'}),
    );
    expect(created.statusCode, 201);
    final id = (jsonDecode(created.body) as Map<String, Object?>)['id'];

    final members = await client.get(Uri.parse('$base/members'));
    expect(members.statusCode, 200);
    expect(members.headers['content-type'], 'application/json');
    expect(jsonDecode(members.body), ['Claire', 'Alice', 'Zed']);

    final outbox = session.outbox();
    expect(outbox.push, hasLength(1));
    expect(outbox.push.single.token, 'device-1');
    expect(outbox.push.single.title, 'Welcome');
    expect(outbox.push.single.body, isNull);
    expect(outbox.push.single.data, {'member': '$id'});
    expect(outbox.mail, hasLength(1));
    expect(outbox.mail.single.to, ['Zed@library.test']);
    expect(outbox.mail.single.subject, 'Welcome');
    expect(outbox.mail.single.text, 'Your card is ready');
    expect(outbox.mail.single.html, isNull);
    expect(outbox.mail.single.attachments, isEmpty);
    expect(outbox.slack.single.channel, '#desk');
    expect(outbox.slack.single.text, 'New member Zed');
    expect(outbox.slack.single.threadTs, isNull);

    session.close();
  });

  test(
    'binary bodies travel unchanged and repeated headers are joined',
    () async {
      final client = SptestingHttpClient(open());
      final binary = Uint8List.fromList(List.generate(256, (index) => index));
      final response = await client.post(Uri.parse('$base/echo'), body: binary);
      expect(response.bodyBytes, binary);
      expect(response.headers['x-twice'], 'one, two');
    },
  );

  test('the application receives the complete URL', () async {
    final client = SptestingHttpClient(open());
    final response = await client.get(
      Uri.parse('https://api.library.test/uri?page=2'),
    );
    expect(jsonDecode(response.body), {
      'uri': 'https://api.library.test/uri?page=2',
      'host': 'api.library.test',
    });
  });

  test('a multipart request goes through', () async {
    final client = SptestingHttpClient(open());
    final bytes = List.generate(64, (index) => 255 - index);
    final request = http.MultipartRequest('POST', Uri.parse('$base/echo'))
      ..fields['title'] = 'Earthsea'
      ..files.add(
        http.MultipartFile.fromBytes('cover', bytes, filename: 'cover.bin'),
      );
    final response = await http.Response.fromStream(await client.send(request));
    expect(response.statusCode, 200);
    expect(
      response.headers['content-type'],
      startsWith('multipart/form-data; boundary='),
    );
    final echoed = latin1.decode(response.bodyBytes);
    expect(echoed, contains('name="title"'));
    expect(echoed, contains('Earthsea'));
    expect(echoed, contains('filename="cover.bin"'));
    expect(echoed, contains(latin1.decode(bytes)));
  });

  test(
    'the low level request returns the status, the headers and the body',
    () {
      final session = open();
      final response = session.request('GET', '/members');
      expect(response.status, 200);
      expect(response.headers['content-type'], 'application/json');
      expect(jsonDecode(utf8.decode(response.body)), ['Claire', 'Alice']);
    },
  );

  test('sessions do not see each other', () async {
    final north = open();
    final south = open();
    final northClient = SptestingHttpClient(north);
    final southClient = SptestingHttpClient(south);
    await northClient.post(
      Uri.parse('$base/members'),
      headers: bearer(north.login('@pg.members.alice')),
      body: jsonEncode({'first_name': 'North'}),
    );
    final northMembers = jsonDecode(
      (await northClient.get(Uri.parse('$base/members'))).body,
    );
    final southMembers = jsonDecode(
      (await southClient.get(Uri.parse('$base/members'))).body,
    );
    expect(northMembers, ['Claire', 'Alice', 'North']);
    expect(southMembers, ['Claire', 'Alice']);
    expect(north.outbox().mail, hasLength(1));
    expect(south.outbox().mail, isEmpty);
  });

  test('today is a date', () {
    open(today: DateTime(2026, 3, 1)).close();
  });

  group('errors', () {
    test('an unknown scenario', () {
      expect(
        () => SptestingSession.open(
          library,
          root: exampleRoot(),
          scenario: 'library/nowhere',
        ),
        throwsA(
          isA<SptestingException>().having(
            (e) => e.message,
            'message',
            isNotEmpty,
          ),
        ),
      );
    });

    test('an unknown reference', () {
      final session = open();
      expect(
        () => session.login('@pg.members.nobody'),
        throwsA(isA<SptestingException>()),
      );
    });

    test('a request that cannot be built', () {
      final session = open();
      expect(
        () => session.request('NOT A METHOD', '/members'),
        throwsA(
          isA<SptestingException>().having(
            (e) => e.message,
            'message',
            startsWith('invalid request'),
          ),
        ),
      );
    });

    test('a session used after its close', () async {
      final session = open();
      final client = SptestingHttpClient(session);
      session.close();
      session.close();
      expect(
        () => session.login('@pg.members.alice'),
        throwsA(isA<SptestingException>()),
      );
      expect(session.outbox, throwsA(isA<SptestingException>()));
      expect(
        () => client.get(Uri.parse('$base/members')),
        throwsA(
          isA<SptestingException>().having(
            (e) => e.message,
            'message',
            contains('is closed'),
          ),
        ),
      );
    });
  });
}
