import 'dart:math' as math;

import 'package:flutter/material.dart';
import 'package:vtablet/app_info.dart';
import 'package:vtablet/area.dart';
import 'package:vtablet/components/area_preview.dart';
import 'package:vtablet/components/panel.dart';
import 'package:vtablet/configs.dart';

enum InputTypes { pen, touch, mouse }

class ControlPage extends StatefulWidget {
  const ControlPage({super.key});

  @override
  State<ControlPage> createState() => _ControlPageState();
}

class _ControlPageState extends State<ControlPage> {
  static const _defaultScale = 0.8;

  late double _scale = Configs.ariaScale.get().clamp(0.1, 1.0).toDouble();
  late double _offsetX = Configs.ariaOffsetX.get().clamp(-1.0, 1.0).toDouble();
  late double _offsetY = Configs.ariaOffsetY.get().clamp(-1.0, 1.0).toDouble();

  late bool _pen = Configs.inputEnablePen.get();
  late bool _touch = Configs.inputEnableTouch.get();
  late bool _mouse = Configs.inputEnableMouse.get();
  late bool _hoverOnly = Configs.inputIgnoreClick.get();
  late bool _keepAwake = Configs.preventSleep.get();
  late bool _showLatency = Configs.uiShowDelay.get();

  late bool _streamEnabled = Configs.streamEnabled.get();
  late int _streamQuality = Configs.streamQuality.get().clamp(0, 2).toInt();
  late int _streamFps = Configs.streamFps.get() >= 60 ? 60 : 30;

  void _reset() {
    setState(() {
      _scale = _defaultScale;
      _offsetX = 0;
      _offsetY = 0;
    });
    Configs.ariaScale.set(_scale);
    Configs.ariaOffsetX.set(0);
    Configs.ariaOffsetY.set(0);
  }

  @override
  Widget build(BuildContext context) {
    final l10n = context.l10n;
    final scheme = Theme.of(context).colorScheme;
    final text = Theme.of(context).textTheme;

    // Preview this device in landscape, whatever its current orientation.
    final size = MediaQuery.sizeOf(context);
    final deviceRatio =
        (math.max(size.width, size.height) / math.min(size.width, size.height))
            .clamp(1.2, 2.4)
            .toDouble();
    final ratio = Configs.ariaRatio.get();

    final area = AreaGeometry.compute(
      Size(deviceRatio * 100, 100),
      _scale,
      _offsetX,
      _offsetY,
      ratio,
    );
    final coverage =
        (area.width * area.height / (deviceRatio * 100 * 100) * 100).round();

    return PageBody(
      title: l10n.controlPageTitle,
      children: [
        Panel(
          title: l10n.controlPreviewTitle,
          icon: Icons.crop_free_rounded,
          trailing: Container(
            padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 4),
            decoration: BoxDecoration(
              color: scheme.secondaryContainer,
              borderRadius: BorderRadius.circular(999),
            ),
            child: Text(
              l10n.controlAreaCoverage(coverage),
              style: text.labelMedium?.copyWith(
                color: scheme.onSecondaryContainer,
                fontWeight: FontWeight.w600,
              ),
            ),
          ),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Center(
                child: ConstrainedBox(
                  constraints: const BoxConstraints(maxWidth: 420),
                  child: AreaPreview(
                    scale: _scale,
                    offsetX: _offsetX,
                    offsetY: _offsetY,
                    ratio: ratio,
                    deviceRatio: deviceRatio,
                  ),
                ),
              ),
              const SizedBox(height: 12),
              Text(
                l10n.controlPreviewHint,
                style: text.bodySmall?.copyWith(color: scheme.onSurfaceVariant),
              ),
              const SizedBox(height: 8),
              _AreaSlider(
                label: l10n.controlAriaScaleLabel,
                value: _scale,
                min: 0.1,
                max: 1,
                divisions: 90,
                format: (v) => '${(v * 100).round()}%',
                onChanged: (v) {
                  setState(() => _scale = v);
                  Configs.ariaScale.set(v);
                },
              ),
              _AreaSlider(
                label: l10n.controlAriaOffsetXLabel,
                value: _offsetX,
                min: -1,
                max: 1,
                divisions: 200,
                format: (v) => v.toStringAsFixed(2),
                onChanged: (v) {
                  setState(() => _offsetX = v);
                  Configs.ariaOffsetX.set(v);
                },
              ),
              _AreaSlider(
                label: l10n.controlAriaOffsetYLabel,
                value: _offsetY,
                min: -1,
                max: 1,
                divisions: 200,
                format: (v) => v.toStringAsFixed(2),
                onChanged: (v) {
                  setState(() => _offsetY = v);
                  Configs.ariaOffsetY.set(v);
                },
              ),
              Align(
                alignment: Alignment.centerRight,
                child: TextButton.icon(
                  onPressed: _reset,
                  icon: const Icon(Icons.restart_alt_rounded, size: 18),
                  label: Text(l10n.controlResetBtn),
                ),
              ),
            ],
          ),
        ),
        Panel(
          title: l10n.controlInputTypeTitle,
          icon: Icons.edit_rounded,
          child: Column(
            children: [
              SizedBox(
                width: double.infinity,
                child: SegmentedButton<InputTypes>(
                  multiSelectionEnabled: true,
                  emptySelectionAllowed: true,
                  showSelectedIcon: false,
                  segments: [
                    ButtonSegment(
                      value: InputTypes.pen,
                      icon: const Icon(Icons.edit_rounded),
                      label: Text(l10n.controlInputTypenamePen),
                    ),
                    ButtonSegment(
                      value: InputTypes.touch,
                      icon: const Icon(Icons.touch_app_rounded),
                      label: Text(l10n.controlInputTypenameTouch),
                    ),
                    ButtonSegment(
                      value: InputTypes.mouse,
                      icon: const Icon(Icons.mouse_rounded),
                      label: Text(l10n.controlInputTypenameMouse),
                    ),
                  ],
                  selected: {
                    if (_pen) InputTypes.pen,
                    if (_touch) InputTypes.touch,
                    if (_mouse) InputTypes.mouse,
                  },
                  onSelectionChanged: (selection) {
                    setState(() {
                      _pen = selection.contains(InputTypes.pen);
                      _touch = selection.contains(InputTypes.touch);
                      _mouse = selection.contains(InputTypes.mouse);
                    });
                    Configs.inputEnablePen.set(_pen);
                    Configs.inputEnableTouch.set(_touch);
                    Configs.inputEnableMouse.set(_mouse);
                  },
                ),
              ),
              const SizedBox(height: 4),
              _SwitchRow(
                title: l10n.controlInputIgnoreClick,
                subtitle: l10n.controlInputIgnoreClickSub,
                value: _hoverOnly,
                onChanged: (v) {
                  setState(() => _hoverOnly = v);
                  Configs.inputIgnoreClick.set(v);
                },
              ),
            ],
          ),
        ),
        Panel(
          title: l10n.controlStreamTitle,
          icon: Icons.cast_rounded,
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              _SwitchRow(
                title: l10n.controlStreamEnable,
                subtitle: l10n.controlStreamEnableSub,
                value: _streamEnabled,
                onChanged: (v) {
                  setState(() => _streamEnabled = v);
                  Configs.streamEnabled.set(v);
                },
              ),
              if (_streamEnabled) ...[
                const SizedBox(height: 8),
                Text(l10n.controlStreamQuality, style: text.bodyMedium),
                const SizedBox(height: 8),
                SizedBox(
                  width: double.infinity,
                  child: SegmentedButton<int>(
                    showSelectedIcon: false,
                    segments: [
                      ButtonSegment(
                          value: 0, label: Text(l10n.streamQualityLow)),
                      ButtonSegment(
                          value: 1, label: Text(l10n.streamQualityMedium)),
                      ButtonSegment(
                          value: 2, label: Text(l10n.streamQualityHigh)),
                    ],
                    selected: {_streamQuality},
                    onSelectionChanged: (s) {
                      setState(() => _streamQuality = s.first);
                      Configs.streamQuality.set(s.first);
                    },
                  ),
                ),
                const SizedBox(height: 16),
                Text(l10n.controlStreamFps, style: text.bodyMedium),
                const SizedBox(height: 8),
                SizedBox(
                  width: double.infinity,
                  child: SegmentedButton<int>(
                    showSelectedIcon: false,
                    segments: [
                      ButtonSegment(value: 30, label: Text(l10n.fpsValue(30))),
                      ButtonSegment(value: 60, label: Text(l10n.fpsValue(60))),
                    ],
                    selected: {_streamFps},
                    onSelectionChanged: (s) {
                      setState(() => _streamFps = s.first);
                      Configs.streamFps.set(s.first);
                    },
                  ),
                ),
              ],
            ],
          ),
        ),
        Panel(
          title: l10n.controlOtherTitle,
          icon: Icons.tune_rounded,
          child: Column(
            children: [
              _SwitchRow(
                title: l10n.controlPreventSleep,
                subtitle: l10n.controlPreventSleepSub,
                value: _keepAwake,
                onChanged: (v) {
                  setState(() => _keepAwake = v);
                  Configs.preventSleep.set(v);
                },
              ),
              _SwitchRow(
                title: l10n.controlShowLatency,
                subtitle: l10n.controlShowLatencySub,
                value: _showLatency,
                onChanged: (v) {
                  setState(() => _showLatency = v);
                  Configs.uiShowDelay.set(v);
                },
              ),
            ],
          ),
        ),
      ],
    );
  }
}

class _AreaSlider extends StatelessWidget {
  const _AreaSlider({
    required this.label,
    required this.value,
    required this.min,
    required this.max,
    required this.divisions,
    required this.format,
    required this.onChanged,
  });

  final String label;
  final double value;
  final double min;
  final double max;
  final int divisions;
  final String Function(double) format;
  final ValueChanged<double> onChanged;

  @override
  Widget build(BuildContext context) {
    final text = Theme.of(context).textTheme;
    final scheme = Theme.of(context).colorScheme;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Padding(
          padding: const EdgeInsets.only(top: 6),
          child: Row(
            children: [
              Expanded(child: Text(label, style: text.bodyMedium)),
              Text(
                format(value),
                style: text.labelLarge?.copyWith(
                  color: scheme.primary,
                  fontWeight: FontWeight.w700,
                  fontFeatures: const [FontFeature.tabularFigures()],
                ),
              ),
            ],
          ),
        ),
        Slider(
          value: value.clamp(min, max).toDouble(),
          min: min,
          max: max,
          divisions: divisions,
          onChanged: onChanged,
        ),
      ],
    );
  }
}

class _SwitchRow extends StatelessWidget {
  const _SwitchRow({
    required this.title,
    required this.subtitle,
    required this.value,
    required this.onChanged,
  });

  final String title;
  final String subtitle;
  final bool value;
  final ValueChanged<bool> onChanged;

  @override
  Widget build(BuildContext context) {
    return SwitchListTile(
      contentPadding: EdgeInsets.zero,
      title: Text(title),
      subtitle: Text(subtitle),
      value: value,
      onChanged: onChanged,
    );
  }
}
