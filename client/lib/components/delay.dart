import 'package:flutter/material.dart';
import 'package:vtablet/app_info.dart';
import 'package:vtablet/services/connect.dart';
import 'package:vtablet/theme.dart';

/// Live round-trip latency, colored by quality.
class LatencyChip extends StatelessWidget {
  const LatencyChip({super.key, this.onTap, this.opacity = 1});

  final VoidCallback? onTap;
  final double opacity;

  @override
  Widget build(BuildContext context) {
    return ValueListenableBuilder<int>(
      valueListenable: VTabletWS.delay,
      builder: (context, ms, _) {
        final color = latencyColor(ms);
        return Opacity(
          opacity: opacity,
          child: Material(
            color: color,
            borderRadius: BorderRadius.circular(999),
            child: InkWell(
              borderRadius: BorderRadius.circular(999),
              onTap: onTap,
              child: Padding(
                padding:
                    const EdgeInsets.symmetric(horizontal: 14, vertical: 8),
                child: Row(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    const Icon(Icons.speed_rounded,
                        size: 16, color: Colors.black87),
                    const SizedBox(width: 6),
                    Text(
                      ms < 0 ? '—' : context.l10n.latencyMs(ms),
                      style: const TextStyle(
                        color: Colors.black87,
                        fontWeight: FontWeight.w600,
                        fontFeatures: [FontFeature.tabularFigures()],
                      ),
                    ),
                  ],
                ),
              ),
            ),
          ),
        );
      },
    );
  }
}
