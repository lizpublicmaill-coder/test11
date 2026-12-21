import 'package:flutter/widgets.dart';
import 'package:vtablet/l10n/app_localizations.dart';

const String appVersion = '3.1.0';
const String repoUrl = 'https://github.com/Teages/vTablet';
const String helpUrl = 'https://github.com/Teages/vTablet#help';

extension L10nContext on BuildContext {
  AppLocalizations get l10n => AppLocalizations.of(this);
}
