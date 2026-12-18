import 'dart:convert';
import 'dart:typed_data';

/// A push notification sent by the application.
class OutboxPush {
  /// Creates a push notification.
  const OutboxPush({
    required this.token,
    required this.title,
    required this.body,
    required this.data,
  });

  /// Decodes the JSON of the bridge.
  factory OutboxPush.fromJson(Map<String, Object?> json) => OutboxPush(
    token: json['token']! as String,
    title: json['title'] as String?,
    body: json['body'] as String?,
    data: (json['data']! as Map<String, Object?>).cast<String, String>(),
  );

  /// Device token.
  final String token;

  /// Title, when set.
  final String? title;

  /// Body, when set.
  final String? body;

  /// Custom data.
  final Map<String, String> data;
}

/// An attachment of an [OutboxMail].
class OutboxAttachment {
  /// Creates an attachment.
  const OutboxAttachment({
    required this.filename,
    required this.contentType,
    required this.body,
  });

  /// Decodes the JSON of the bridge.
  factory OutboxAttachment.fromJson(Map<String, Object?> json) =>
      OutboxAttachment(
        filename: json['filename']! as String,
        contentType: json['content_type']! as String,
        body: base64Decode(json['body_base64']! as String),
      );

  /// File name.
  final String filename;

  /// Media type.
  final String contentType;

  /// Decoded content.
  final Uint8List body;
}

/// An email sent by the application.
class OutboxMail {
  /// Creates an email.
  const OutboxMail({
    required this.from,
    required this.to,
    required this.cc,
    required this.bcc,
    required this.replyTo,
    required this.subject,
    required this.text,
    required this.html,
    required this.attachments,
    required this.headers,
  });

  /// Decodes the JSON of the bridge.
  factory OutboxMail.fromJson(Map<String, Object?> json) => OutboxMail(
    from: json['from']! as String,
    to: _strings(json['to']),
    cc: _strings(json['cc']),
    bcc: _strings(json['bcc']),
    replyTo: json['reply_to'] as String?,
    subject: json['subject']! as String,
    text: json['text'] as String?,
    html: json['html'] as String?,
    attachments: [
      for (final attachment in json['attachments']! as List<Object?>)
        OutboxAttachment.fromJson(attachment! as Map<String, Object?>),
    ],
    headers: (json['headers']! as Map<String, Object?>).cast<String, String>(),
  );

  /// Sender.
  final String from;

  /// Recipients.
  final List<String> to;

  /// Copy recipients.
  final List<String> cc;

  /// Blind copy recipients.
  final List<String> bcc;

  /// Reply-to address, when set.
  final String? replyTo;

  /// Subject.
  final String subject;

  /// Plain text body, when set.
  final String? text;

  /// HTML body, when set.
  final String? html;

  /// Attachments.
  final List<OutboxAttachment> attachments;

  /// Extra headers.
  final Map<String, String> headers;
}

/// A Slack message posted by the application.
class OutboxSlack {
  /// Creates a Slack message.
  const OutboxSlack({
    required this.ts,
    required this.channel,
    required this.text,
    required this.blocks,
    required this.threadTs,
  });

  /// Decodes the JSON of the bridge.
  factory OutboxSlack.fromJson(Map<String, Object?> json) => OutboxSlack(
    ts: json['ts']! as String,
    channel: json['channel']! as String,
    text: json['text']! as String,
    blocks: json['blocks'],
    threadTs: json['thread_ts'] as String?,
  );

  /// Message timestamp.
  final String ts;

  /// Channel.
  final String channel;

  /// Text.
  final String text;

  /// Decoded Block Kit JSON, when set.
  final Object? blocks;

  /// Timestamp of the thread the message answers, when set.
  final String? threadTs;
}

/// Everything the application sent through the mocks of a session.
class SptestingOutbox {
  /// Creates an outbox.
  const SptestingOutbox({
    required this.push,
    required this.mail,
    required this.slack,
  });

  /// Decodes the JSON of the bridge.
  factory SptestingOutbox.fromJson(Map<String, Object?> json) =>
      SptestingOutbox(
        push: [
          for (final item in json['push']! as List<Object?>)
            OutboxPush.fromJson(item! as Map<String, Object?>),
        ],
        mail: [
          for (final item in json['mail']! as List<Object?>)
            OutboxMail.fromJson(item! as Map<String, Object?>),
        ],
        slack: [
          for (final item in json['slack']! as List<Object?>)
            OutboxSlack.fromJson(item! as Map<String, Object?>),
        ],
      );

  /// Push notifications, in order.
  final List<OutboxPush> push;

  /// Emails, in order.
  final List<OutboxMail> mail;

  /// Slack messages, in order.
  final List<OutboxSlack> slack;
}

List<String> _strings(Object? value) =>
    (value! as List<Object?>).cast<String>();
