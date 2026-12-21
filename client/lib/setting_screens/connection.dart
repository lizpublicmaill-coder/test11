import 'package:flutter/material.dart';
import 'package:url_launcher/url_launcher_string.dart';
import 'package:vtablet/app_info.dart';
import 'package:vtablet/components/delay.dart';
import 'package:vtablet/components/panel.dart';
import 'package:vtablet/services/connect.dart';

class ConnectionPage extends StatelessWidget {
  const ConnectionPage({super.key});

  @override
  Widget build(BuildContext context) {
    return PageBody(
      title: context.l10n.connectionPageTitle,
      children: const [
        _StatusHero(),
        _ServerPanel(),
        _DisplaysPanel(),
      ],
    );
  }
}

class _StatusHero extends StatelessWidget {
  const _StatusHero();

  @override
  Widget build(BuildContext context) {
    final l10n = context.l10n;
    final scheme = Theme.of(context).colorScheme;

    return ValueListenableBuilder<WsConnectionState>(
      valueListenable: VTabletWS.state,
      builder: (context, state, _) {
        final connected = state == WsConnectionState.connected;
        final connecting = state == WsConnectionState.pending;

        final Color bg;
        final Color fg;
        final IconData icon;
        final String title;
        final String subtitle;
        if (connected) {
          bg = scheme.primaryContainer;
          fg = scheme.onPrimaryContainer;
          icon = Icons.sensors_rounded;
          title = l10n.connectionHeroConnected;
          subtitle = l10n.connectionHeroConnectedSub;
        } else if (connecting) {
          bg = scheme.tertiaryContainer;
          fg = scheme.onTertiaryContainer;
          icon = Icons.sync_rounded;
          title = l10n.connectionHeroConnecting;
          subtitle = l10n.connectionHeroConnectingSub;
        } else {
          bg = scheme.surfaceContainerHighest;
          fg = scheme.onSurfaceVariant;
          icon = Icons.sensors_off_rounded;
          title = l10n.connectionHeroDisconnected;
          subtitle = l10n.connectionHeroDisconnectedSub;
        }

        return AnimatedContainer(
          duration: const Duration(milliseconds: 300),
          curve: Curves.easeOut,
          padding: const EdgeInsets.all(22),
          decoration: BoxDecoration(
            borderRadius: BorderRadius.circular(28),
            gradient: LinearGradient(
              begin: Alignment.topLeft,
              end: Alignment.bottomRight,
              colors: [bg, Color.alphaBlend(scheme.surface.withValues(alpha: 0.35), bg)],
            ),
          ),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(
                children: [
                  Container(
                    width: 56,
                    height: 56,
                    decoration: BoxDecoration(
                      shape: BoxShape.circle,
                      color: fg.withValues(alpha: 0.12),
                    ),
                    child: Icon(icon, size: 30, color: fg),
                  ),
                  const SizedBox(width: 16),
                  Expanded(
                    child: Text(
                      title,
                      style: Theme.of(context).textTheme.headlineSmall?.copyWith(
                            color: fg,
                            fontWeight: FontWeight.w700,
                          ),
                    ),
                  ),
                  if (connected) const LatencyChip(),
                ],
              ),
              const SizedBox(height: 14),
              Text(
                subtitle,
                style: Theme.of(context)
                    .textTheme
                    .bodyMedium
                    ?.copyWith(color: fg.withValues(alpha: 0.85)),
              ),
              const SizedBox(height: 10),
              Wrap(
                spacing: 4,
                children: [
                  if (connected || connecting)
                    TextButton.icon(
                      style: TextButton.styleFrom(foregroundColor: fg),
                      onPressed: () => Services.reset(),
                      icon: const Icon(Icons.link_off_rounded, size: 18),
                      label: Text(l10n.connectionDisconnectBtn),
                    ),
                  TextButton.icon(
                    style: TextButton.styleFrom(foregroundColor: fg),
                    onPressed: () => launchUrlString(
                      helpUrl,
                      mode: LaunchMode.externalApplication,
                    ),
                    icon: const Icon(Icons.help_outline_rounded, size: 18),
                    label: Text(l10n.helpBtn),
                  ),
                ],
              ),
            ],
          ),
        );
      },
    );
  }
}

class _ServerPanel extends StatefulWidget {
  const _ServerPanel();

  @override
  State<_ServerPanel> createState() => _ServerPanelState();
}

class _ServerPanelState extends State<_ServerPanel> {
  late final TextEditingController _controller;

  @override
  void initState() {
    super.initState();
    _controller = TextEditingController(text: Services.serverHost.value);
    Services.serverHost.addListener(_syncFromService);
  }

  @override
  void dispose() {
    Services.serverHost.removeListener(_syncFromService);
    _controller.dispose();
    super.dispose();
  }

  // A deep link (e.g. from ADB) can change the host while this page is open.
  void _syncFromService() {
    if (_controller.text != Services.serverHost.value) {
      _controller.text = Services.serverHost.value;
    }
  }

  Future<void> _connect() async {
    FocusScope.of(context).unfocus();
    final ok = await Services.fetchData();
    if (!mounted) return;
    final l10n = context.l10n;
    final host = Services.serverHost.value;
    ScaffoldMessenger.of(context)
      ..hideCurrentSnackBar()
      ..showSnackBar(SnackBar(
        content: Text(
          ok ? l10n.succeedConnected(host) : l10n.failedConnected(host),
        ),
        duration: const Duration(seconds: 2),
      ));
  }

  @override
  Widget build(BuildContext context) {
    final l10n = context.l10n;
    return Panel(
      title: l10n.connectionServerTitle,
      icon: Icons.dns_rounded,
      child: ListenableBuilder(
        listenable: Listenable.merge([VTabletWS.state, Services.busy]),
        builder: (context, _) {
          final state = VTabletWS.state.value;
          final busy = Services.busy.value;
          final idle = state == WsConnectionState.disconnected ||
              state == WsConnectionState.deprecated;
          final connected = state == WsConnectionState.connected;

          return Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              TextField(
                controller: _controller,
                enabled: idle && !busy,
                keyboardType: TextInputType.url,
                textInputAction: TextInputAction.go,
                autocorrect: false,
                onChanged: (v) => Services.serverHost.value = v,
                onSubmitted: (_) => _connect(),
                decoration: InputDecoration(
                  labelText: l10n.connectionServer,
                  hintText: l10n.connectionServerHint,
                  helperText: l10n.connectionServerHelp,
                  helperMaxLines: 3,
                  prefixIcon: const Icon(Icons.lan_outlined),
                  border: OutlineInputBorder(
                    borderRadius: BorderRadius.circular(16),
                  ),
                ),
              ),
              const SizedBox(height: 16),
              SizedBox(
                width: double.infinity,
                child: FilledButton.icon(
                  style: FilledButton.styleFrom(
                    minimumSize: const Size.fromHeight(48),
                  ),
                  onPressed: busy ? null : _connect,
                  icon: busy
                      ? const SizedBox(
                          width: 18,
                          height: 18,
                          child: CircularProgressIndicator(strokeWidth: 2),
                        )
                      : Icon(connected
                          ? Icons.refresh_rounded
                          : Icons.power_settings_new_rounded),
                  label: Text(connected
                      ? l10n.connectionReconnectBtn
                      : l10n.connectionConnectBtn),
                ),
              ),
            ],
          );
        },
      ),
    );
  }
}

class _DisplaysPanel extends StatelessWidget {
  const _DisplaysPanel();

  @override
  Widget build(BuildContext context) {
    final l10n = context.l10n;
    final scheme = Theme.of(context).colorScheme;

    return Panel(
      title: l10n.connectionDisplaysTitle,
      icon: Icons.desktop_windows_rounded,
      child: ListenableBuilder(
        listenable: Listenable.merge([
          Services.screens,
          Services.activeScreenUid,
          VTabletWS.state,
        ]),
        builder: (context, _) {
          final screens = Services.screens.value;
          if (screens.isEmpty) {
            return Padding(
              padding: const EdgeInsets.symmetric(vertical: 8),
              child: Text(
                l10n.connectionNoDisplays,
                style: Theme.of(context)
                    .textTheme
                    .bodyMedium
                    ?.copyWith(color: scheme.onSurfaceVariant),
              ),
            );
          }

          final active = Services.activeScreenUid.value;
          return Column(
            children: [
              for (var i = 0; i < screens.length; i++)
                Padding(
                  padding: EdgeInsets.only(top: i == 0 ? 0 : 10),
                  child: _DisplayTile(
                    index: i + 1,
                    screen: screens[i],
                    selected: screens[i].uid == active,
                  ),
                ),
            ],
          );
        },
      ),
    );
  }
}

class _DisplayTile extends StatelessWidget {
  const _DisplayTile({
    required this.index,
    required this.screen,
    required this.selected,
  });

  final int index;
  final ScreenData screen;
  final bool selected;

  @override
  Widget build(BuildContext context) {
    final l10n = context.l10n;
    final scheme = Theme.of(context).colorScheme;

    return Material(
      color: selected
          ? scheme.primaryContainer.withValues(alpha: 0.7)
          : scheme.surfaceContainer,
      borderRadius: BorderRadius.circular(18),
      child: InkWell(
        borderRadius: BorderRadius.circular(18),
        onTap: selected ? null : screen.connect,
        child: Container(
          padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 14),
          decoration: BoxDecoration(
            borderRadius: BorderRadius.circular(18),
            border: Border.all(
              color: selected ? scheme.primary : Colors.transparent,
              width: 1.5,
            ),
          ),
          child: Row(
            children: [
              // Tiny monitor drawn at the display's real aspect ratio.
              SizedBox(
                width: 52,
                height: 36,
                child: Center(
                  child: AspectRatio(
                    aspectRatio: screen.width / screen.height,
                    child: Container(
                      decoration: BoxDecoration(
                        borderRadius: BorderRadius.circular(4),
                        border: Border.all(
                          color: selected
                              ? scheme.primary
                              : scheme.onSurfaceVariant,
                          width: 2,
                        ),
                      ),
                    ),
                  ),
                ),
              ),
              const SizedBox(width: 14),
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      l10n.connectionDisplayName(index),
                      style: Theme.of(context)
                          .textTheme
                          .titleSmall
                          ?.copyWith(fontWeight: FontWeight.w600),
                    ),
                    Text(
                      l10n.connectionDisplaySize(screen.width, screen.height),
                      style: Theme.of(context)
                          .textTheme
                          .bodySmall
                          ?.copyWith(color: scheme.onSurfaceVariant),
                    ),
                  ],
                ),
              ),
              Icon(
                selected
                    ? Icons.check_circle_rounded
                    : Icons.radio_button_unchecked_rounded,
                color: selected ? scheme.primary : scheme.outline,
              ),
            ],
          ),
        ),
      ),
    );
  }
}
