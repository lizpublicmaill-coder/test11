import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:http/http.dart' as http;
import 'package:logger/logger.dart';
import 'package:vtablet/configs.dart';
import 'package:web_socket_channel/io.dart';
import 'package:web_socket_channel/web_socket_channel.dart';

final _log = Logger(printer: SimplePrinter());

class ScreenData {
  const ScreenData(this.uid, this.path, this.width, this.height);

  factory ScreenData.fromJson(Map<String, dynamic> json) => ScreenData(
        json['uid'] as String,
        json['path'] as String,
        (json['width'] as num).toInt(),
        (json['height'] as num).toInt(),
      );

  final String uid;
  final String path;
  final int width;
  final int height;

  @override
  bool operator ==(Object other) => other is ScreenData && other.uid == uid;

  @override
  int get hashCode => uid.hashCode;

  /// Opens the pointer socket for this display and remembers the choice.
  void connect() {
    Services.activeScreenUid.value = uid;
    Configs.screenUidSaved.set(uid);
    Configs.ariaRatio.set(width / height);
    VTabletWS.connect(Services.serverHost.value.trim(), path);
  }
}

/// Server discovery: asks the PC which displays it exposes.
class Services {
  /// Text shown in the server field. Shared so deep links can update it.
  static final ValueNotifier<String> serverHost =
      ValueNotifier<String>(Configs.serverHostSaved.get());

  static final ValueNotifier<List<ScreenData>> screens =
      ValueNotifier<List<ScreenData>>(const []);

  static final ValueNotifier<String?> activeScreenUid =
      ValueNotifier<String?>(null);

  static final ValueNotifier<bool> busy = ValueNotifier<bool>(false);

  static void loadSaved() {
    serverHost.value = Configs.serverHostSaved.get();
  }

  /// Returns true when the server answered. Never throws.
  static Future<bool> fetchData() async {
    if (busy.value) return false;
    busy.value = true;
    try {
      await VTabletWS.disconnect();
      screens.value = const [];

      final host = serverHost.value.trim();
      if (host.isEmpty) return false;

      final response = await http
          .get(Uri.parse('http://$host/connect'))
          .timeout(const Duration(seconds: 5));
      if (response.statusCode != 200) return false;

      final decoded = jsonDecode(response.body);
      if (decoded is! List) return false;
      final list = <ScreenData>[
        for (final item in decoded)
          ScreenData.fromJson(Map<String, dynamic>.from(item as Map)),
      ];

      Configs.serverHostSaved.set(host);
      screens.value = list;

      // Auto-connect to the last used display, else the first one.
      // (An empty list used to crash here.)
      if (list.isNotEmpty) {
        final last = Configs.screenUidSaved.get();
        final target = list.firstWhere(
          (s) => s.uid == last,
          orElse: () => list.first,
        );
        target.connect();
      }
      return true;
    } catch (e) {
      _log.w('fetchData failed: $e');
      return false;
    } finally {
      busy.value = false;
    }
  }

  static Future<void> reset() async {
    await VTabletWS.disconnect();
    screens.value = const [];
  }
}

enum WsConnectionState { pending, connected, disconnected, deprecated }

class WsClient {
  WsClient.connect(
    String host,
    String path,
    this._onDelay,
    this._onStateChange,
  ) {
    final uri = Uri.parse('ws://$host$path');
    _setState(WsConnectionState.pending);

    if (kIsWeb) {
      channel = WebSocketChannel.connect(uri);
      channel.sink.add('0000');
    } else {
      channel = IOWebSocketChannel.connect(
        uri,
        headers: const {'origin': 'https://vtablet.teages.xyz'},
        connectTimeout: const Duration(seconds: 5),
      );
    }

    // Becomes "connected" as soon as the handshake completes instead of
    // waiting for the first ping round trip.
    channel.ready.then<void>(
      (_) {
        if (state == WsConnectionState.pending) {
          _setState(WsConnectionState.connected);
          _ping();
        }
      },
      onError: (Object e) => _onError(e),
    );

    channel.stream.listen(
      _onMessage,
      onError: _onError,
      onDone: disconnect,
    );

    _pingTimer = Timer.periodic(const Duration(seconds: 1), (_) {
      if (state == WsConnectionState.connected) _ping();
    });
  }

  late final WebSocketChannel channel;
  WsConnectionState state = WsConnectionState.disconnected;

  final void Function(int) _onDelay;
  final void Function(WsConnectionState) _onStateChange;
  final int _baseTime = DateTime.now().millisecondsSinceEpoch;
  Timer? _pingTimer;

  void _setState(WsConnectionState newState) {
    if (state == WsConnectionState.deprecated) return;
    state = newState;
    _onStateChange(newState);
  }

  void _onMessage(dynamic message) {
    if (state == WsConnectionState.pending) {
      _setState(WsConnectionState.connected);
    }
    final value = int.tryParse(message.toString());
    if (value != null && state == WsConnectionState.connected) {
      _onDelay(((_timeFromBase() + value) / 2).ceil());
    }
  }

  void _onError(Object error) {
    _log.d('WebSocket error: $error');
    disconnect();
  }

  void _ping() {
    _sendBlob(buildMessage(_evSyn, _synPing, 0 - _timeFromBase()));
  }

  void sendDigi(int x, int y, int pressure, double tiltX, double tiltY) {
    final msg = Uint8List(6 * 8);
    _put(msg, 0, _evAbs, _absX, x);
    _put(msg, 8, _evAbs, _absY, y);
    _put(msg, 16, _evAbs, _absPressure, pressure);
    _put(msg, 24, _evAbs, _absTiltX, (tiltX * 32767 / 90).round());
    _put(msg, 32, _evAbs, _absTiltY, (tiltY * 32767 / 90).round());
    _put(msg, 40, _evSyn, _synReport, 0);
    _sendBlob(msg);
  }

  void _sendBlob(Uint8List blob) {
    try {
      channel.sink.add(blob);
    } catch (_) {
      disconnect();
    }
  }

  /// 8 bytes, big endian: type(2) code(2) value(4).
  static Uint8List buildMessage(int type, int code, int value) {
    final bytes = Uint8List(8);
    _put(bytes, 0, type, code, value);
    return bytes;
  }

  static void _put(Uint8List b, int o, int type, int code, int value) {
    b[o] = (type >> 8) & 0xff;
    b[o + 1] = type & 0xff;
    b[o + 2] = (code >> 8) & 0xff;
    b[o + 3] = code & 0xff;
    b[o + 4] = (value >> 24) & 0xff;
    b[o + 5] = (value >> 16) & 0xff;
    b[o + 6] = (value >> 8) & 0xff;
    b[o + 7] = value & 0xff;
  }

  Future<void> disconnect() async {
    _pingTimer?.cancel();
    _setState(WsConnectionState.deprecated);
    try {
      await channel.sink.close();
    } catch (_) {
      // Already closed.
    }
  }

  int _timeFromBase() =>
      (DateTime.now().millisecondsSinceEpoch - _baseTime) % 0x100000000;

  // Wire protocol constants (must match server/internal/protocol).
  static const _evSyn = 0x0000;
  static const _evAbs = 0x0003;
  static const _synReport = 0x0000;
  static const _synPing = 0xffff;
  static const _absX = 0x0000;
  static const _absY = 0x0001;
  static const _absPressure = 0x0018;
  static const _absTiltX = 0x001a;
  static const _absTiltY = 0x001b;
}

class VTabletWS {
  static final ValueNotifier<WsConnectionState> state =
      ValueNotifier<WsConnectionState>(WsConnectionState.disconnected);
  static final ValueNotifier<int> delay = ValueNotifier<int>(-1);

  static WsClient? client;

  static void connect(String host, String path) {
    client?.disconnect();
    try {
      client = WsClient.connect(
        host,
        path,
        (ms) => delay.value = ms,
        (newState) {
          state.value = newState;
          if (newState == WsConnectionState.disconnected ||
              newState == WsConnectionState.deprecated) {
            delay.value = -1;
          }
        },
      );
    } catch (e) {
      _log.w('Could not open socket: $e');
      client = null;
      state.value = WsConnectionState.disconnected;
    }
  }

  static Future<void> disconnect() async {
    final old = client;
    client = null;
    await old?.disconnect();
    state.value = WsConnectionState.disconnected;
    delay.value = -1;
    Services.activeScreenUid.value = null;
  }

  static void sendDigi(int x, int y, int pressure, double tiltX, double tiltY) {
    if (state.value == WsConnectionState.connected) {
      client?.sendDigi(x, y, pressure, tiltX, tiltY);
    }
  }
}
