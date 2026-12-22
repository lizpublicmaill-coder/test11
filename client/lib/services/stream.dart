import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';
import 'package:logger/logger.dart';
import 'package:web_socket_channel/io.dart';
import 'package:web_socket_channel/web_socket_channel.dart';

final _log = Logger(printer: SimplePrinter());

/// Receives the PC screen as a sequence of JPEG frames.
///
/// Decoding is "latest wins": if frames arrive faster than they can be
/// decoded, the stale ones are dropped so the picture never falls behind.
class ScreenStream {
  /// The most recent decoded frame, or null before the first one arrives.
  static final ValueNotifier<ui.Image?> frame = ValueNotifier<ui.Image?>(null);

  static WebSocketChannel? _channel;
  static StreamSubscription<dynamic>? _sub;
  static Uint8List? _pending;
  static bool _decoding = false;
  static int _generation = 0;

  static void start({
    required String host,
    required String screenUid,
    required int width,
    required int quality,
    required int fps,
  }) {
    stop();
    final generation = ++_generation;
    try {
      final uri = Uri.parse(
        'ws://$host/stream/$screenUid?w=$width&q=$quality&fps=$fps',
      );
      final channel = kIsWeb
          ? WebSocketChannel.connect(uri)
          : IOWebSocketChannel.connect(
              uri,
              headers: const {'origin': 'https://vtablet.teages.xyz'},
              connectTimeout: const Duration(seconds: 5),
            );
      _channel = channel;
      channel.ready.then<void>(
        (_) {},
        onError: (Object e) => _log.d('Stream not available: $e'),
      );
      _sub = channel.stream.listen(
        (message) {
          if (generation != _generation) return;
          if (message is List<int>) {
            _enqueue(message is Uint8List ? message : Uint8List.fromList(message));
          }
        },
        onError: (Object e) => _log.d('Stream error: $e'),
        cancelOnError: true,
      );
    } catch (e) {
      _log.w('Could not start stream: $e');
    }
  }

  static void stop() {
    _generation++;
    _sub?.cancel();
    _sub = null;
    try {
      _channel?.sink.close();
    } catch (_) {}
    _channel = null;
    _pending = null;
    final old = frame.value;
    frame.value = null;
    old?.dispose();
  }

  static void _enqueue(Uint8List bytes) {
    _pending = bytes;
    if (!_decoding) unawaited(_drain());
  }

  static Future<void> _drain() async {
    _decoding = true;
    final generation = _generation;
    try {
      while (_pending != null) {
        final bytes = _pending!;
        _pending = null;
        final codec = await ui.instantiateImageCodec(bytes);
        final decoded = (await codec.getNextFrame()).image;
        codec.dispose();

        if (generation != _generation) {
          decoded.dispose();
          break;
        }
        final old = frame.value;
        frame.value = decoded;
        old?.dispose();
      }
    } catch (e) {
      _log.d('Frame decode failed: $e');
    } finally {
      _decoding = false;
    }
  }
}
