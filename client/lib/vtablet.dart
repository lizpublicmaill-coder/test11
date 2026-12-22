import 'dart:async';
import 'dart:math' as math;
import 'dart:ui' as ui;

import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:fullscreen_window/fullscreen_window.dart';
import 'package:vtablet/app_info.dart';
import 'package:vtablet/area.dart';
import 'package:vtablet/components/delay.dart';
import 'package:vtablet/configs.dart';
import 'package:vtablet/services/connect.dart';
import 'package:vtablet/services/stream.dart';
import 'package:wakelock_plus/wakelock_plus.dart';

class _Cursor {
  const _Cursor(this.position, this.down);
  final Offset position;
  final bool down;
}

/// One local sketch line. Never sent to the PC.
class _Stroke {
  _Stroke(this.color);
  final Color color;
  final List<Offset> points = [];
  final List<double> widths = [];
}

const List<Color> _sketchColors = [
  Color(0xFFFFFFFF),
  Color(0xFFFF66AA),
  Color(0xFF5BC0FF),
  Color(0xFF7CFC9A),
  Color(0xFFFFD84D),
  Color(0xFFFF5A5A),
];

// Stream presets: width in pixels and JPEG quality for Low / Medium / High.
const List<int> _streamWidths = [960, 1280, 1920];
const List<int> _streamQualities = [50, 60, 70];

/// The full-screen drawing surface. In control mode it streams pen input to
/// the PC (and shows the PC screen inside the active area); in sketch mode it
/// draws locally on top of the picture.
class TabletPage extends StatefulWidget {
  const TabletPage({super.key});

  @override
  State<TabletPage> createState() => _TabletPageState();
}

class _TabletPageState extends State<TabletPage> {
  // Settings are read once; changing them requires leaving this screen anyway.
  final double _scale = Configs.ariaScale.get();
  final double _offsetX = Configs.ariaOffsetX.get();
  final double _offsetY = Configs.ariaOffsetY.get();
  final double _ratio = Configs.ariaRatio.get();
  final bool _enablePen = Configs.inputEnablePen.get();
  final bool _enableTouch = Configs.inputEnableTouch.get();
  final bool _enableMouse = Configs.inputEnableMouse.get();
  final bool _hoverOnly = Configs.inputIgnoreClick.get();
  final bool _showLatency = Configs.uiShowDelay.get();
  final bool _keepAwake = Configs.preventSleep.get();

  final ValueNotifier<_Cursor?> _cursor = ValueNotifier<_Cursor?>(null);
  final ValueNotifier<int> _sketchTick = ValueNotifier<int>(0);
  final List<_Stroke> _strokes = [];
  _Stroke? _current;
  bool _sketch = false;
  int _colorIndex = 0;

  Rect _area = Rect.zero;
  int _lastExitRequest = 0;
  bool _dialogShown = false;

  @override
  void initState() {
    super.initState();
    VTabletWS.state.addListener(_onConnectionChanged);
    _safely(() => WakelockPlus.toggle(enable: _keepAwake));
    _safely(() => FullScreenWindow.setFullScreen(true));
    _startStream();
  }

  @override
  void dispose() {
    // Runs on every exit path. The old code removed its listeners in only some
    // of them, so a stale "connection lost" dialog could fire later.
    VTabletWS.state.removeListener(_onConnectionChanged);
    ScreenStream.stop();
    _cursor.dispose();
    _sketchTick.dispose();
    _safely(() => WakelockPlus.disable());
    _safely(() => FullScreenWindow.setFullScreen(false));
    super.dispose();
  }

  void _startStream() {
    if (!Configs.streamEnabled.get()) return;
    final uid = Services.activeScreenUid.value;
    if (uid == null) return;
    final preset = Configs.streamQuality.get().clamp(0, 2).toInt();
    ScreenStream.start(
      host: Services.serverHost.value.trim(),
      screenUid: uid,
      width: _streamWidths[preset],
      quality: _streamQualities[preset],
      fps: Configs.streamFps.get() >= 60 ? 60 : 30,
    );
  }

  void _safely(Future<void> Function() action) {
    unawaited(action().catchError((Object _) {}));
  }

  void _onConnectionChanged() {
    if (VTabletWS.state.value == WsConnectionState.connected) return;
    if (_dialogShown || !mounted) return;
    _dialogShown = true;

    showDialog<void>(
      context: context,
      barrierDismissible: false,
      builder: (dialogContext) {
        final l10n = dialogContext.l10n;
        return AlertDialog(
          icon: const Icon(Icons.sensors_off_rounded),
          title: Text(l10n.lostConnectTitle),
          content: Text(l10n.lostConnect),
          actions: [
            FilledButton(
              onPressed: () => Navigator.of(dialogContext).pop(),
              child: Text(l10n.okBtn),
            ),
          ],
        );
      },
    ).then((_) {
      if (mounted) Navigator.of(context).pop();
    });
  }

  void _requestExit() {
    final now = DateTime.now().millisecondsSinceEpoch;
    if (now - _lastExitRequest < 1500) {
      Navigator.of(context).pop();
      return;
    }
    _lastExitRequest = now;
    _snack(context.l10n.tabletTapAgainToExit);
  }

  void _snack(String message) {
    ScaffoldMessenger.of(context)
      ..hideCurrentSnackBar()
      ..showSnackBar(SnackBar(
        content: Text(message),
        duration: const Duration(seconds: 1),
      ));
  }

  // ---- Sketch mode -------------------------------------------------------

  void _toggleSketch() {
    final l10n = context.l10n;
    setState(() {
      _sketch = !_sketch;
      _current = null;
    });
    _cursor.value = null;
    _snack(_sketch ? l10n.tabletModeSketch : l10n.tabletModeControl);
  }

  void _cycleColor() =>
      setState(() => _colorIndex = (_colorIndex + 1) % _sketchColors.length);

  void _undo() {
    if (_strokes.isEmpty) return;
    _strokes.removeLast();
    _current = null;
    _sketchTick.value++;
  }

  void _clearSketch() {
    _strokes.clear();
    _current = null;
    _sketchTick.value++;
  }

  void _onSketchPointer(PointerEvent e) {
    if (e is PointerDownEvent) {
      final stroke = _Stroke(_sketchColors[_colorIndex]);
      _addPoint(stroke, e);
      _strokes.add(stroke);
      _current = stroke;
    } else if (e is PointerMoveEvent && _current != null) {
      _addPoint(_current!, e);
    } else if (e is PointerUpEvent || e is PointerCancelEvent) {
      _current = null;
    } else {
      return; // hover does nothing in sketch mode
    }
    _sketchTick.value++;
  }

  void _addPoint(_Stroke stroke, PointerEvent e) {
    var width = 4.0;
    final isPen = e.kind == PointerDeviceKind.stylus ||
        e.kind == PointerDeviceKind.invertedStylus;
    final range = e.pressureMax - e.pressureMin;
    if (isPen && range > 0) {
      final n = ((e.pressure - e.pressureMin) / range).clamp(0.0, 1.0);
      width = 2.0 + n.toDouble() * 6.0;
    }
    stroke.points.add(e.localPosition);
    stroke.widths.add(width);
  }

  // ---- Control mode ------------------------------------------------------

  void _onPointer(PointerEvent e) {
    if (_sketch) {
      _onSketchPointer(e);
      return;
    }
    if (_area.isEmpty) return;

    switch (e.kind) {
      case PointerDeviceKind.mouse:
      case PointerDeviceKind.trackpad:
        if (!_enableMouse) return;
      case PointerDeviceKind.touch:
        if (!_enableTouch) return;
      case PointerDeviceKind.stylus:
      case PointerDeviceKind.invertedStylus:
        if (!_enablePen) return;
      case PointerDeviceKind.unknown:
        return;
    }

    // Position inside the active area, clamped so dragging past an edge pins
    // the cursor to it instead of spilling onto the PC's other monitors.
    final p = e.localPosition;
    final nx = ((p.dx - _area.left) / _area.width).clamp(0.0, 1.0).toDouble();
    final ny = ((p.dy - _area.top) / _area.height).clamp(0.0, 1.0).toDouble();
    final x = (nx * 32767).round();
    final y = (ny * 32767).round();

    var pressure = 0;
    if (e.down && !_hoverOnly) {
      final range = e.pressureMax - e.pressureMin;
      final normalized =
          range > 0 ? (e.pressure - e.pressureMin) / range : 1.0;
      // At least 1 while touching so a light contact still registers a click.
      pressure = math.max(
        1,
        (normalized.clamp(0.0, 1.0).toDouble() * 8192).round(),
      );
    }

    // Flutter reports tilt in radians (0 = upright) plus an azimuth.
    var tiltX = 0.0;
    var tiltY = 0.0;
    if (e.kind == PointerDeviceKind.stylus ||
        e.kind == PointerDeviceKind.invertedStylus) {
      final degrees = e.tilt * 180 / math.pi;
      tiltX = (degrees * math.cos(e.orientation)).clamp(-90.0, 90.0).toDouble();
      tiltY = (degrees * math.sin(e.orientation)).clamp(-90.0, 90.0).toDouble();
    }

    VTabletWS.sendDigi(x, y, pressure, tiltX, tiltY);
    _cursor.value = _Cursor(
      Offset(
        _area.left + nx * _area.width,
        _area.top + ny * _area.height,
      ),
      e.down,
    );
  }

  @override
  Widget build(BuildContext context) {
    final l10n = context.l10n;
    final accent = Theme.of(context).colorScheme.primary;

    return PopScope(
      canPop: false,
      onPopInvokedWithResult: (didPop, _) {
        if (!didPop) _requestExit();
      },
      child: Scaffold(
        backgroundColor: Colors.black,
        body: LayoutBuilder(
          builder: (context, constraints) {
            _area = AreaGeometry.compute(
              constraints.biggest,
              _scale,
              _offsetX,
              _offsetY,
              _ratio,
            );

            return Stack(
              children: [
                Positioned.fill(
                  child: Listener(
                    behavior: HitTestBehavior.opaque,
                    onPointerDown: _onPointer,
                    onPointerMove: _onPointer,
                    onPointerHover: _onPointer,
                    onPointerUp: _onPointer,
                    onPointerCancel: _onPointer,
                    child: CustomPaint(
                      painter: _SurfacePainter(
                        area: _area,
                        accent: accent,
                        cursor: _cursor,
                        frame: ScreenStream.frame,
                        strokes: _strokes,
                        sketchTick: _sketchTick,
                      ),
                      size: Size.infinite,
                    ),
                  ),
                ),
                Positioned(
                  left: 12,
                  bottom: 12,
                  child: SafeArea(
                    child: _showLatency
                        ? LatencyChip(opacity: 0.35, onTap: _requestExit)
                        : Opacity(
                            opacity: 0.35,
                            child: IconButton.filledTonal(
                              onPressed: _requestExit,
                              icon: const Icon(Icons.close_rounded),
                            ),
                          ),
                  ),
                ),
                Positioned(
                  right: 12,
                  bottom: 12,
                  child: SafeArea(
                    child: Opacity(
                      opacity: 0.55,
                      child: Row(
                        mainAxisSize: MainAxisSize.min,
                        children: [
                          if (_sketch) ...[
                            IconButton.filledTonal(
                              tooltip: l10n.tabletSketchColor,
                              onPressed: _cycleColor,
                              icon: Icon(
                                Icons.circle,
                                color: _sketchColors[_colorIndex],
                              ),
                            ),
                            IconButton.filledTonal(
                              tooltip: l10n.tabletSketchUndo,
                              onPressed: _undo,
                              icon: const Icon(Icons.undo_rounded),
                            ),
                            IconButton.filledTonal(
                              tooltip: l10n.tabletSketchClear,
                              onPressed: _clearSketch,
                              icon: const Icon(Icons.delete_outline_rounded),
                            ),
                          ],
                          IconButton.filled(
                            tooltip: l10n.tabletToggleMode,
                            onPressed: _toggleSketch,
                            icon: Icon(
                              _sketch
                                  ? Icons.brush_rounded
                                  : Icons.mouse_rounded,
                            ),
                          ),
                        ],
                      ),
                    ),
                  ),
                ),
              ],
            );
          },
        ),
      ),
    );
  }
}

class _SurfacePainter extends CustomPainter {
  _SurfacePainter({
    required this.area,
    required this.accent,
    required this.cursor,
    required this.frame,
    required this.strokes,
    required this.sketchTick,
  }) : super(repaint: Listenable.merge([cursor, frame, sketchTick]));

  final Rect area;
  final Color accent;
  final ValueNotifier<_Cursor?> cursor;
  final ValueNotifier<ui.Image?> frame;
  final List<_Stroke> strokes;
  final ValueNotifier<int> sketchTick;

  @override
  void paint(Canvas canvas, Size size) {
    if (area.isEmpty) return;

    final rrect = RRect.fromRectAndRadius(area, const Radius.circular(10));
    final image = frame.value;

    if (image != null) {
      // The PC screen, stretched over the active area.
      canvas.save();
      canvas.clipRRect(rrect);
      canvas.drawImageRect(
        image,
        Rect.fromLTWH(0, 0, image.width.toDouble(), image.height.toDouble()),
        area,
        Paint()..filterQuality = FilterQuality.medium,
      );
      canvas.restore();
    } else {
      canvas.drawRRect(rrect, Paint()..color = accent.withValues(alpha: 0.08));

      final grid = Paint()
        ..color = Colors.white.withValues(alpha: 0.05)
        ..strokeWidth = 1;
      for (var i = 1; i < 4; i++) {
        final dx = area.left + area.width * i / 4;
        final dy = area.top + area.height * i / 4;
        canvas.drawLine(Offset(dx, area.top), Offset(dx, area.bottom), grid);
        canvas.drawLine(Offset(area.left, dy), Offset(area.right, dy), grid);
      }
    }

    canvas.drawRRect(
      rrect,
      Paint()
        ..style = PaintingStyle.stroke
        ..strokeWidth = 2
        ..color = accent.withValues(alpha: 0.55),
    );

    for (final stroke in strokes) {
      final paint = Paint()
        ..color = stroke.color
        ..strokeCap = StrokeCap.round
        ..style = PaintingStyle.stroke;
      if (stroke.points.length == 1) {
        canvas.drawCircle(
          stroke.points.first,
          stroke.widths.first / 2,
          Paint()..color = stroke.color,
        );
        continue;
      }
      for (var i = 1; i < stroke.points.length; i++) {
        paint.strokeWidth = stroke.widths[i];
        canvas.drawLine(stroke.points[i - 1], stroke.points[i], paint);
      }
    }

    final c = cursor.value;
    if (c != null) {
      canvas.drawCircle(
        c.position,
        c.down ? 9 : 5,
        Paint()
          ..style = c.down ? PaintingStyle.fill : PaintingStyle.stroke
          ..strokeWidth = 2
          ..color = accent,
      );
    }
  }

  @override
  bool shouldRepaint(_SurfacePainter old) =>
      old.area != area || old.accent != accent;
}
