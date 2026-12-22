import 'package:vtablet/services/states.dart';

/// Every persisted setting, in one place.
class Configs {
  // Connection
  static final serverHostSaved =
      Config<String>('server.host', 'localhost:23052');
  static final screenUidSaved = Config<String>('aria.screenId', '');

  // Active area
  static final ariaScale = Config<double>('aria.scale', 0.8);
  static final ariaOffsetX = Config<double>('aria.offset.x', 0);
  static final ariaOffsetY = Config<double>('aria.offset.y', 0);
  static final ariaRatio = Config<double>('aria.ratio', 16 / 9);

  // Input
  static final inputEnablePen = Config<bool>('input.enable.pen', true);
  static final inputEnableTouch = Config<bool>('input.enable.touch', false);
  static final inputEnableMouse = Config<bool>('input.enable.mouse', false);
  static final inputIgnoreClick = Config<bool>('input.ignoreClick', false);

  // Other
  static final preventSleep = Config<bool>('other.preventSleep', true);

  // Screen streaming (PC screen shown inside the active area)
  static final streamEnabled = Config<bool>('stream.enabled', true);
  static final streamQuality = Config<int>('stream.quality', 1); // 0 low..2 high
  static final streamFps = Config<int>('stream.fps', 30);

  // UI
  static final uiShowDelay = Config<bool>('ui.showDelay', true);
  static final uiThemeMode = Config<String>('ui.themeMode', 'system');
  static final uiLocale = Config<String>('ui.locale', 'system');
  static final uiAccent = Config<int>('ui.accent', 0);
}

class Config<T> {
  const Config(this.key, this.defaultValue);

  final String key;
  final T defaultValue;

  T get() => ConfigManager.getConfig<T>(key, defaultValue);

  void set(T newValue) => ConfigManager.setConfig(key, newValue);
}
