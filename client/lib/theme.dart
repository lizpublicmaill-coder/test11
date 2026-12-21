import 'package:flutter/material.dart';

ThemeData buildTheme(Color seed, Brightness brightness) {
  final scheme = ColorScheme.fromSeed(seedColor: seed, brightness: brightness);
  return ThemeData(
    useMaterial3: true,
    colorScheme: scheme,
    scaffoldBackgroundColor: scheme.surface,
    snackBarTheme: const SnackBarThemeData(behavior: SnackBarBehavior.floating),
  );
}

/// Latency color shared by the connection page and the drawing surface.
Color latencyColor(int ms) {
  if (ms < 0 || ms > 40) return const Color(0xFFF98E8E);
  if (ms > 15) return const Color(0xFFFFE082);
  return const Color(0xFF8DE8B0);
}
