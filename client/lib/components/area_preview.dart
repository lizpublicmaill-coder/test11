import 'package:flutter/material.dart';
import 'package:vtablet/area.dart';

/// A miniature of this device's screen with the active area drawn on it.
class AreaPreview extends StatelessWidget {
  const AreaPreview({
    super.key,
    required this.scale,
    required this.offsetX,
    required this.offsetY,
    required this.ratio,
    required this.deviceRatio,
  });

  final double scale;
  final double offsetX;
  final double offsetY;

  /// Width / height of the PC display being mapped.
  final double ratio;

  /// Width / height of this device's screen (landscape).
  final double deviceRatio;

  @override
  Widget build(BuildContext context) {
    final scheme = Theme.of(context).colorScheme;
    return AspectRatio(
      aspectRatio: deviceRatio,
      child: CustomPaint(
        painter: _PreviewPainter(
          scale: scale,
          offsetX: offsetX,
          offsetY: offsetY,
          ratio: ratio,
          bezel: scheme.outline,
          screen: scheme.surfaceContainerHighest,
          accent: scheme.primary,
          grid: scheme.onSurface.withValues(alpha: 0.08),
        ),
      ),
    );
  }
}

class _PreviewPainter extends CustomPainter {
  _PreviewPainter({
    required this.scale,
    required this.offsetX,
    required this.offsetY,
    required this.ratio,
    required this.bezel,
    required this.screen,
    required this.accent,
    required this.grid,
  });

  final double scale;
  final double offsetX;
  final double offsetY;
  final double ratio;
  final Color bezel;
  final Color screen;
  final Color accent;
  final Color grid;

  @override
  void paint(Canvas canvas, Size size) {
    final device = RRect.fromRectAndRadius(
      Offset.zero & size,
      const Radius.circular(18),
    );
    canvas.drawRRect(device, Paint()..color = screen);
    canvas.drawRRect(
      device,
      Paint()
        ..style = PaintingStyle.stroke
        ..strokeWidth = 2
        ..color = bezel.withValues(alpha: 0.5),
    );

    final area =
        AreaGeometry.compute(size, scale, offsetX, offsetY, ratio);
    if (area.isEmpty) return;

    final rrect = RRect.fromRectAndRadius(area, const Radius.circular(8));
    canvas.drawRRect(
      rrect,
      Paint()..color = accent.withValues(alpha: 0.22),
    );

    final gridPaint = Paint()
      ..color = grid
      ..strokeWidth = 1;
    for (var i = 1; i < 3; i++) {
      final dx = area.left + area.width * i / 3;
      final dy = area.top + area.height * i / 3;
      canvas.drawLine(Offset(dx, area.top), Offset(dx, area.bottom), gridPaint);
      canvas.drawLine(Offset(area.left, dy), Offset(area.right, dy), gridPaint);
    }

    canvas.drawRRect(
      rrect,
      Paint()
        ..style = PaintingStyle.stroke
        ..strokeWidth = 2.5
        ..color = accent,
    );
  }

  @override
  bool shouldRepaint(_PreviewPainter old) =>
      old.scale != scale ||
      old.offsetX != offsetX ||
      old.offsetY != offsetY ||
      old.ratio != ratio ||
      old.accent != accent ||
      old.screen != screen;
}
