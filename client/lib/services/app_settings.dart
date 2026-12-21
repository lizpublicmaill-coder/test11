import 'package:flutter/material.dart';
import 'package:vtablet/configs.dart';

/// Accent colors offered in Appearance. The first is osu! pink.
const List<Color> accentPalette = [
  Color(0xFFFF66AA),
  Color(0xFF4F7CFF),
  Color(0xFF8B5CF6),
  Color(0xFF10B981),
  Color(0xFFF59E0B),
  Color(0xFF06B6D4),
];

/// Language, theme and accent. Loaded once at startup; changing a value
/// persists it and rebuilds the whole app.
class AppSettings extends ChangeNotifier {
  AppSettings._();

  static final AppSettings instance = AppSettings._();

  ThemeMode _themeMode = ThemeMode.system;
  String _localeCode = 'system';
  int _accentIndex = 0;

  ThemeMode get themeMode => _themeMode;

  /// 'system', 'en' or 'zh'.
  String get localeCode => _localeCode;

  /// Null means "follow the device language".
  Locale? get locale => _localeCode == 'system' ? null : Locale(_localeCode);

  int get accentIndex => _accentIndex;
  Color get accent => accentPalette[_accentIndex];

  void load() {
    _themeMode = switch (Configs.uiThemeMode.get()) {
      'light' => ThemeMode.light,
      'dark' => ThemeMode.dark,
      _ => ThemeMode.system,
    };

    final code = Configs.uiLocale.get();
    _localeCode = (code == 'en' || code == 'zh') ? code : 'system';

    final accent = Configs.uiAccent.get();
    _accentIndex = (accent >= 0 && accent < accentPalette.length) ? accent : 0;
  }

  void setThemeMode(ThemeMode mode) {
    _themeMode = mode;
    Configs.uiThemeMode.set(switch (mode) {
      ThemeMode.light => 'light',
      ThemeMode.dark => 'dark',
      ThemeMode.system => 'system',
    });
    notifyListeners();
  }

  void setLocaleCode(String code) {
    _localeCode = code;
    Configs.uiLocale.set(code);
    notifyListeners();
  }

  void setAccentIndex(int index) {
    _accentIndex = index;
    Configs.uiAccent.set(index);
    notifyListeners();
  }
}
