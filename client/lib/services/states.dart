import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:shared_preferences/shared_preferences.dart';

/// Small JSON-backed key/value store on top of SharedPreferences.
///
/// [init] must be awaited before `runApp`. The previous version started the
/// load without waiting, so the first screen read default values instead of
/// the saved ones (and the field was initialised with an invalid cast).
class ConfigManager {
  static const _prefsKey = 'appConfig';

  static SharedPreferences? _prefs;
  static Map<String, dynamic> _store = {};

  static Future<void> init() async {
    try {
      final prefs = await SharedPreferences.getInstance();
      _prefs = prefs;
      final raw = prefs.getString(_prefsKey);
      if (raw != null && raw.isNotEmpty) {
        final decoded = json.decode(raw);
        if (decoded is Map<String, dynamic>) {
          _store = decoded;
        }
      }
    } catch (e) {
      debugPrint('Could not load settings: $e');
    }
  }

  static T getConfig<T>(String key, T defaultValue) {
    final value = _store[key];
    if (value == null) return defaultValue;
    if (value is T) return value;
    // JSON may hand back `1` for a double setting.
    if (defaultValue is double && value is num) {
      return value.toDouble() as T;
    }
    return defaultValue;
  }

  static void setConfig(String key, dynamic value) {
    _store[key] = value;
    final prefs = _prefs;
    if (prefs == null) return;
    unawaited(prefs.setString(_prefsKey, json.encode(_store)));
  }
}
