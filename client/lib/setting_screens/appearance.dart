import 'package:flutter/material.dart';
import 'package:vtablet/app_info.dart';
import 'package:vtablet/components/panel.dart';
import 'package:vtablet/services/app_settings.dart';

class AppearancePage extends StatelessWidget {
  const AppearancePage({super.key});

  @override
  Widget build(BuildContext context) {
    final l10n = context.l10n;
    final settings = AppSettings.instance;

    return ListenableBuilder(
      listenable: settings,
      builder: (context, _) {
        return PageBody(
          title: l10n.appearancePageTitle,
          children: [
            Panel(
              title: l10n.appearanceLanguageTitle,
              icon: Icons.language_rounded,
              child: SizedBox(
                width: double.infinity,
                child: SegmentedButton<String>(
                  showSelectedIcon: false,
                  segments: [
                    ButtonSegment(
                      value: 'system',
                      label: Text(l10n.languageSystem),
                    ),
                    ButtonSegment(
                      value: 'en',
                      label: Text(l10n.languageEnglish),
                    ),
                    ButtonSegment(
                      value: 'zh',
                      label: Text(l10n.languageChinese),
                    ),
                  ],
                  selected: {settings.localeCode},
                  onSelectionChanged: (s) => settings.setLocaleCode(s.first),
                ),
              ),
            ),
            Panel(
              title: l10n.appearanceThemeTitle,
              icon: Icons.brightness_6_rounded,
              child: SizedBox(
                width: double.infinity,
                child: SegmentedButton<ThemeMode>(
                  showSelectedIcon: false,
                  segments: [
                    ButtonSegment(
                      value: ThemeMode.system,
                      icon: const Icon(Icons.brightness_auto_rounded),
                      label: Text(l10n.themeSystem),
                    ),
                    ButtonSegment(
                      value: ThemeMode.light,
                      icon: const Icon(Icons.light_mode_rounded),
                      label: Text(l10n.themeLight),
                    ),
                    ButtonSegment(
                      value: ThemeMode.dark,
                      icon: const Icon(Icons.dark_mode_rounded),
                      label: Text(l10n.themeDark),
                    ),
                  ],
                  selected: {settings.themeMode},
                  onSelectionChanged: (s) => settings.setThemeMode(s.first),
                ),
              ),
            ),
            Panel(
              title: l10n.appearanceAccentTitle,
              icon: Icons.palette_rounded,
              child: Wrap(
                spacing: 14,
                runSpacing: 14,
                children: [
                  for (var i = 0; i < accentPalette.length; i++)
                    _AccentDot(
                      color: accentPalette[i],
                      selected: i == settings.accentIndex,
                      onTap: () => settings.setAccentIndex(i),
                    ),
                ],
              ),
            ),
          ],
        );
      },
    );
  }
}

class _AccentDot extends StatelessWidget {
  const _AccentDot({
    required this.color,
    required this.selected,
    required this.onTap,
  });

  final Color color;
  final bool selected;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    final scheme = Theme.of(context).colorScheme;
    return InkResponse(
      onTap: onTap,
      radius: 28,
      child: AnimatedContainer(
        duration: const Duration(milliseconds: 180),
        width: 48,
        height: 48,
        decoration: BoxDecoration(
          color: color,
          shape: BoxShape.circle,
          border: Border.all(
            color: selected ? scheme.onSurface : Colors.transparent,
            width: 3,
          ),
        ),
        child: AnimatedOpacity(
          duration: const Duration(milliseconds: 180),
          opacity: selected ? 1 : 0,
          child: const Icon(Icons.check_rounded, color: Colors.white),
        ),
      ),
    );
  }
}
