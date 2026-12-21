import 'dart:async';

import 'package:app_links/app_links.dart';
import 'package:flutter/material.dart';
import 'package:vtablet/app_info.dart';
import 'package:vtablet/services/connect.dart';
import 'package:vtablet/setting_screens/about.dart';
import 'package:vtablet/setting_screens/appearance.dart';
import 'package:vtablet/setting_screens/connection.dart';
import 'package:vtablet/setting_screens/control.dart';
import 'package:vtablet/vtablet.dart';

class Home extends StatefulWidget {
  const Home({super.key});

  @override
  State<Home> createState() => _HomeState();
}

class _HomeState extends State<Home> {
  static const _wideBreakpoint = 720.0;

  int _index = 0;
  StreamSubscription<Uri>? _linkSub;

  @override
  void initState() {
    super.initState();
    _bootstrap();
  }

  @override
  void dispose() {
    _linkSub?.cancel();
    super.dispose();
  }

  Future<void> _bootstrap() async {
    Services.loadSaved();

    // `?server=host:port` arrives from the PC server via ADB (or a shared
    // link). It can also arrive later while the app is already running.
    try {
      final initial = await AppLinks().getLatestLink();
      _applyLink(initial, connect: false);
      _linkSub = AppLinks().uriLinkStream.listen(
            (uri) => _applyLink(uri, connect: true),
            onError: (Object _) {},
          );
    } catch (_) {
      // Deep links are unavailable on this platform; that's fine.
    }

    final ok = await Services.fetchData();
    if (ok && mounted) {
      _showSnack(context.l10n.succeedConnected(Services.serverHost.value));
    }
  }

  void _applyLink(Uri? uri, {required bool connect}) {
    final server = uri?.queryParameters['server'];
    if (server == null || server.isEmpty) return;
    Services.serverHost.value = server;
    if (connect) {
      unawaited(Services.fetchData().then((ok) {
        if (ok && mounted) {
          _showSnack(context.l10n.succeedConnected(server));
        }
      }));
    }
  }

  void _showSnack(String message) {
    ScaffoldMessenger.of(context)
      ..hideCurrentSnackBar()
      ..showSnackBar(SnackBar(
        content: Text(message),
        duration: const Duration(seconds: 2),
      ));
  }

  void _start() {
    if (VTabletWS.state.value != WsConnectionState.connected) {
      _showSnack(context.l10n.connectFirstPlease);
      return;
    }
    Navigator.of(context).push(
      MaterialPageRoute<void>(builder: (_) => const TabletPage()),
    );
  }

  Widget _page() {
    return switch (_index) {
      0 => const ConnectionPage(),
      1 => const ControlPage(),
      2 => const AppearancePage(),
      _ => const AboutPage(),
    };
  }

  @override
  Widget build(BuildContext context) {
    final l10n = context.l10n;
    final scheme = Theme.of(context).colorScheme;
    final wide = MediaQuery.sizeOf(context).width >= _wideBreakpoint;

    final destinations = <({IconData icon, IconData selected, String label})>[
      (
        icon: Icons.sensors_outlined,
        selected: Icons.sensors_rounded,
        label: l10n.navConnection,
      ),
      (
        icon: Icons.tune_outlined,
        selected: Icons.tune_rounded,
        label: l10n.navControl,
      ),
      (
        icon: Icons.palette_outlined,
        selected: Icons.palette_rounded,
        label: l10n.navAppearance,
      ),
      (
        icon: Icons.info_outline_rounded,
        selected: Icons.info_rounded,
        label: l10n.navAbout,
      ),
    ];

    final body = AnimatedSwitcher(
      duration: const Duration(milliseconds: 220),
      child: KeyedSubtree(key: ValueKey<int>(_index), child: _page()),
    );

    return Scaffold(
      floatingActionButton: _index <= 1
          ? ValueListenableBuilder<WsConnectionState>(
              valueListenable: VTabletWS.state,
              builder: (context, state, _) {
                final ready = state == WsConnectionState.connected;
                return FloatingActionButton.extended(
                  onPressed: _start,
                  elevation: ready ? 3 : 0,
                  backgroundColor:
                      ready ? scheme.primary : scheme.surfaceContainerHighest,
                  foregroundColor:
                      ready ? scheme.onPrimary : scheme.onSurfaceVariant,
                  icon: const Icon(Icons.play_arrow_rounded),
                  label: Text(l10n.startBtn),
                );
              },
            )
          : null,
      bottomNavigationBar: wide
          ? null
          : NavigationBar(
              selectedIndex: _index,
              onDestinationSelected: (i) => setState(() => _index = i),
              destinations: [
                for (final d in destinations)
                  NavigationDestination(
                    icon: Icon(d.icon),
                    selectedIcon: Icon(d.selected),
                    label: d.label,
                  ),
              ],
            ),
      body: wide
          ? Row(
              children: [
                SafeArea(
                  child: NavigationRail(
                    selectedIndex: _index,
                    onDestinationSelected: (i) => setState(() => _index = i),
                    labelType: NavigationRailLabelType.all,
                    leading: Padding(
                      padding: const EdgeInsets.symmetric(vertical: 16),
                      child: Icon(Icons.draw_rounded,
                          size: 30, color: scheme.primary),
                    ),
                    destinations: [
                      for (final d in destinations)
                        NavigationRailDestination(
                          icon: Icon(d.icon),
                          selectedIcon: Icon(d.selected),
                          label: Text(d.label),
                        ),
                    ],
                  ),
                ),
                VerticalDivider(width: 1, color: scheme.outlineVariant),
                Expanded(child: body),
              ],
            )
          : body,
    );
  }
}
