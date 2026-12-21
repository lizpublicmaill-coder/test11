import 'package:flutter/material.dart';
import 'package:vtablet/home.dart';
import 'package:vtablet/l10n/app_localizations.dart';
import 'package:vtablet/services/app_settings.dart';
import 'package:vtablet/services/states.dart';
import 'package:vtablet/theme.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  // Saved settings must be loaded before the first frame is built.
  await ConfigManager.init();
  AppSettings.instance.load();
  runApp(const App());
}

class App extends StatelessWidget {
  const App({super.key});

  @override
  Widget build(BuildContext context) {
    final settings = AppSettings.instance;
    return ListenableBuilder(
      listenable: settings,
      builder: (context, _) {
        return MaterialApp(
          debugShowCheckedModeBanner: false,
          title: 'vTablet',
          localizationsDelegates: AppLocalizations.localizationsDelegates,
          supportedLocales: AppLocalizations.supportedLocales,
          // Null follows the device language; en is the fallback.
          locale: settings.locale,
          themeMode: settings.themeMode,
          theme: buildTheme(settings.accent, Brightness.light),
          darkTheme: buildTheme(settings.accent, Brightness.dark),
          home: const Home(),
        );
      },
    );
  }
}
