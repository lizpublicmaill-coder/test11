import 'package:flutter/painting.dart';

/// Where the active area sits inside a drawing surface. Used by both the live
/// preview on the Control page and the real pen surface, so they always agree.
class AreaGeometry {
  const AreaGeometry._();

  /// [scale] is the fraction of the surface the area may use, [offX]/[offY]
  /// run -1..1 (left/top to right/bottom) and [ratio] is width / height of the
  /// PC display being mapped.
  static Rect compute(
    Size box,
    double scale,
    double offX,
    double offY,
    double ratio,
  ) {
    if (box.isEmpty || ratio <= 0 || scale <= 0) return Rect.zero;

    final regionW = box.width * scale;
    final regionH = box.height * scale;

    var w = regionW;
    var h = w / ratio;
    if (h > regionH) {
      h = regionH;
      w = h * ratio;
    }

    final left = (offX + 1) / 2 * (box.width - w);
    final top = (offY + 1) / 2 * (box.height - h);
    return Rect.fromLTWH(left, top, w, h);
  }
}
