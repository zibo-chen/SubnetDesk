import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/subnet_ui.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/widgets/remote_toolbar.dart';
import 'package:flutter_hbb/desktop/widgets/remote_toolbar_style.dart';
import 'package:flutter_hbb/generated_bridge.dart' show RustdeskImpl;
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';
import 'package:window_size/window_size.dart';

class _ResolutionSession extends Fake implements FFI {
  @override
  final sessionId = const Uuid().v4obj();

  @override
  bool get closed => false;

  @override
  late final ffiModel = FfiModel(WeakReference(this));
}

class _VirtualDisplayBridge extends Fake implements RustdeskImpl {
  final mode = Completer<String?>();
  final customQuality = Completer<Int32List?>();
  final customReadStarted = Completer<void>();
  final writes = <int>[];
  late String requestId;
  bool physical = false;

  @override
  Future<void> sessionOpenVirtualDisplay({
    required UuidValue sessionId,
    required String requestId,
    required int width,
    required int height,
    required int scalePercent,
    required String displayName,
    required bool physicalDisplay,
    dynamic hint,
  }) async {
    physical = physicalDisplay;
    this.requestId = requestId;
  }

  @override
  Future<String?> sessionGetImageQuality({
    required UuidValue sessionId,
    dynamic hint,
  }) => mode.future;

  @override
  Future<Int32List?> sessionGetCustomImageQuality({
    required UuidValue sessionId,
    dynamic hint,
  }) {
    customReadStarted.complete();
    return customQuality.future;
  }

  @override
  Future<void> sessionSetCustomImageQuality({
    required UuidValue sessionId,
    required int value,
    dynamic hint,
  }) async => writes.add(value);
}

class _ResolutionAdjustor extends ScreenAdjustor {
  _ResolutionAdjustor(FFI session)
      : super(id: 'test-session', ffi: session, cbExitFullscreen: () {});

  final maximized = Completer<bool>();
  int adjustments = 0;

  @override
  bool get isFullscreen => false;

  @override
  Future<bool> isWindowCanBeAdjusted([BuildContext? context]) async => true;

  @override
  Future<bool> isWindowMaximized() => maximized.future;

  @override
  Future<void> doAdjustWindow({
    BuildContext? context,
    bool Function()? stillApplies,
  }) async {
    if (stillApplies?.call() != false) adjustments++;
  }
}

void main() {
  test('resizing waits for the same remote display even if its slot is reused',
      () async {
    final session = _ResolutionSession();
    final model = session.ffiModel;
    addTearDown(model.dispose);
    final peer = model.pi;
    peer.displays.add(model.evtToDisplay({
      'name': 'original display',
      'width': 1920,
      'height': 1080,
    }));
    final adjustor = _ResolutionAdjustor(session);
    final requested = Resolution(1920, 1080);
    final pending = adjustor.adjustWindowAfterResolutionChange(
      peer: peer,
      display: 0,
      displayName: 'original display',
      requested: requested,
    );
    await Future<void>.delayed(Duration.zero);
    peer.displays[0] = model.evtToDisplay({
      'name': 'replacement display',
      'width': 1920,
      'height': 1080,
    });
    adjustor.maximized.complete(false);
    await pending;
    expect(adjustor.adjustments, 0);

    await adjustor.adjustWindowAfterResolutionChange(
      peer: peer,
      display: 0,
      displayName: 'replacement display',
      requested: requested,
    );
    expect(adjustor.adjustments, 1);
  });

  test('display mode dimensions stay independent of local rotation', () {
    final session = _ResolutionSession();
    final model = FfiModel(WeakReference(session));
    addTearDown(model.dispose);
    model.pi.platform = kPeerPlatformWindows;
    model.pi.displays.add(model.evtToDisplay({'width': 1920, 'height': 1080}));
    model.clientRotation.value = 90;

    final landscape = model.pi.resolutionOfDisplay(0)!;
    expect((landscape.width, landscape.height), (1920, 1080));

    model.pi.displays[0] = model.evtToDisplay({'width': 1080, 'height': 1920});
    final portrait = model.pi.resolutionOfDisplay(0)!;
    expect((portrait.width, portrait.height), (1080, 1920));
    expect(model.pi.resolutionOfDisplay(kAllDisplayValue), isNull);
  });

  test('logical display mode dimensions apply the reported scale once', () {
    final session = _ResolutionSession();
    final model = FfiModel(WeakReference(session));
    addTearDown(model.dispose);
    model.pi.platform = kPeerPlatformLinux;
    model.pi.displays.add(model.evtToDisplay({
      'width': 2880,
      'height': 1620,
      'scaled_width': 1920,
    }));

    // The Linux view rectangle has already been converted to logical units.
    expect(model.displaysRect()?.size, const Size(1920, 1080));
    final resolution = model.pi.resolutionOfDisplay(0)!;
    expect((resolution.width, resolution.height), (1920, 1080));
  });

  test('fit resolution uses the window monitor instead of its work area', () {
    final screen = Screen(
      const Rect.fromLTWH(-1920, 0, 1920, 1080),
      const Rect.fromLTWH(-1920, 24, 1920, 1056),
      1.5,
    );
    final resolution = monitorResolutionForWindow(screen, x11: false);
    expect((resolution!.width, resolution.height), (1920, 1080));
  });

  test('fit resolution converts scaled X11 monitor coordinates to pixels', () {
    const frame = Rect.fromLTWH(0, 0, 1280, 720);
    final resolution = monitorResolutionForWindow(
      Screen(frame, frame, 2),
      x11: true,
    );
    expect((resolution!.width, resolution.height), (2560, 1440));
  });

  test('a Windows virtual display can match the backing pixels of a Mac screen', () {
    const frame = Rect.fromLTWH(0, 0, 1512, 982);
    final resolution = monitorResolutionForWindow(
      Screen(frame, frame, 2),
      x11: false,
      macPixels: true,
    );
    expect((resolution!.width, resolution.height), (3024, 1964));
  });

  test('virtual mode and scale come from the same monitor', () {
    const laptop = Rect.fromLTWH(0, 0, 1920, 1080);
    const external = Rect.fromLTWH(-2560, 0, 2560, 1440);
    final first = monitorSettingsForWindow(
      Screen(laptop, laptop, 1.25),
      x11: false,
      macPixels: false,
    )!;
    final second = monitorSettingsForWindow(
      Screen(external, external, 1.5),
      x11: false,
      macPixels: false,
    )!;
    expect((first.virtualMode!.width, first.virtualMode!.height,
        first.scalePercent), (1920, 1080, 125));
    expect((second.virtualMode!.width, second.virtualMode!.height,
        second.scalePercent), (2560, 1440, 150));

    final mac = monitorSettingsForWindow(
      Screen(laptop, laptop, 2),
      x11: false,
      macPixels: true,
    )!;
    expect((mac.resolution.width, mac.resolution.height), (1920, 1080));
    expect((mac.virtualMode!.width, mac.virtualMode!.height, mac.scalePercent),
        (3840, 2160, 200));
  });

  test('Wayland uses the active monitor pixels and fractional scale', () {
    const primary = Rect.fromLTWH(0, 0, 1280, 720);
    const portrait = Rect.fromLTWH(-1440, 0, 1440, 2560);
    final modes = <Map<String, dynamic>>[
      {
        'x': 0,
        'y': 0,
        'width': 1920,
        'height': 1080,
        'logical_size': [1280, 720],
        'transform': 0,
      },
      {
        'x': -1440,
        'y': 0,
        'width': 3840,
        'height': 2160,
        'logical_size': [1440, 2560],
        'transform': 90,
      },
    ];
    LocalMonitorSettings settings(Rect frame) =>
        monitorSettingsForWaylandWindow(
          Screen(frame, frame, 2),
          modes,
          physicalLayout: false,
        )!;
    final first = settings(primary);
    final second = settings(portrait);
    final physical = settings(const Rect.fromLTWH(0, 0, 1920, 1080));
    expect((first.resolution.width, first.resolution.height), (1280, 720));
    expect(
      (first.virtualMode!.width, first.virtualMode!.height, first.scalePercent),
      (1920, 1080, 150),
    );
    expect(
      (
        second.virtualMode!.width,
        second.virtualMode!.height,
        second.scalePercent,
      ),
      (2160, 3840, 150),
    );
    expect(
      (
        physical.virtualMode!.width,
        physical.virtualMode!.height,
        physical.scalePercent,
      ),
      (1920, 1080, 150),
    );
  });

  test('Wayland uses the GDK scale when native modes are unavailable', () {
    const logical = Rect.fromLTWH(0, 0, 1280, 720);
    const physical = Rect.fromLTWH(0, 0, 2560, 1440);
    final settings = monitorSettingsForWaylandWindow(
      Screen(logical, logical, 2),
      const [],
      physicalLayout: false,
    )!;
    final alreadyPhysical = monitorSettingsForWaylandWindow(
      Screen(physical, physical, 2),
      const [],
      physicalLayout: true,
    )!;
    for (final monitor in [settings, alreadyPhysical]) {
      expect(
        (
          monitor.virtualMode!.width,
          monitor.virtualMode!.height,
          monitor.scalePercent,
        ),
        (2560, 1440, 200),
      );
    }
  });

  test('Wayland preserves output geometry that is already rotated', () {
    const frame = Rect.fromLTWH(-1440, 0, 1440, 2560);
    const modes = <Map<String, dynamic>>[
      {
        'x': -1440,
        'y': 0,
        'width': 2160,
        'height': 3840,
        'logical_size': [1440, 2560],
        'transform': 270,
      },
      {
        'x': 0,
        'y': 0,
        'width': 1920,
        'height': 1080,
        'logical_size': [1920, 1080],
      },
    ];
    const physical = Rect.fromLTWH(-1440, 0, 2160, 3840);
    for (final reportedFrame in [frame, physical]) {
      final monitor = monitorSettingsForWaylandWindow(
        Screen(reportedFrame, reportedFrame, 2),
        modes,
        physicalLayout: reportedFrame == physical,
      )!;
      expect(
        (
          monitor.virtualMode!.width,
          monitor.virtualMode!.height,
          monitor.scalePercent,
        ),
        (2160, 3840, 150),
      );
    }

    final withoutLogicalSize = monitorSettingsForWaylandWindow(
      Screen(physical, physical, 2),
      [
        {...modes.first, 'logical_size': null},
      ],
      physicalLayout: false,
    )!;
    expect(
      (
        withoutLogicalSize.virtualMode!.width,
        withoutLogicalSize.virtualMode!.height,
        withoutLogicalSize.scalePercent,
      ),
      (2160, 3840, 200),
    );
  });

  test('matching the physical Windows display uses Retina backing pixels', () {
    const logical = Rect.fromLTWH(0, 0, 1920, 1080);
    final monitor = monitorSettingsForWindow(
      Screen(logical, logical, 2),
      x11: false,
      macPixels: true,
    );
    final logicalMode = Resolution(1920, 1080);
    final physicalMode = Resolution(3840, 2160);
    final peer = PeerInfo()
      ..platform = kPeerPlatformWindows
      ..resolutions = [logicalMode, physicalMode];
    addTearDown(peer.dispose);

    expect(matchingLocalResolution(monitor, peer), same(physicalMode));
    peer.resolutions.remove(physicalMode);
    expect(matchingLocalResolution(monitor, peer), isNull);

    peer.platform = kPeerPlatformLinux;
    expect(matchingLocalResolution(monitor, peer), same(logicalMode));
  });

  test('matching a Windows mode uses the native fractional Wayland size', () {
    const logical = Rect.fromLTWH(0, 0, 1280, 720);
    final monitor = monitorSettingsForWaylandWindow(
      Screen(logical, logical, 2),
      const [
        {
          'x': 0,
          'y': 0,
          'width': 1920,
          'height': 1080,
          'logical_size': [1280, 720],
        },
      ],
      physicalLayout: false,
    );
    final mode = Resolution(1920, 1080);
    final peer = PeerInfo()
      ..platform = kPeerPlatformWindows
      ..resolutions = [mode, Resolution(2560, 1440)];
    addTearDown(peer.dispose);

    expect(matchingLocalResolution(monitor, peer), same(mode));
  });

  test('physical resolution matching is independent of virtual driver limits', () {
    const frame = Rect.fromLTWH(0, 0, 5120, 1440);
    final monitor = monitorSettingsForWindow(
      Screen(frame, frame, 2),
      x11: false,
      macPixels: true,
    )!;
    final nativeMode = Resolution(10240, 2880);
    final peer = PeerInfo()
      ..platform = kPeerPlatformWindows
      ..resolutions = [nativeMode];
    addTearDown(peer.dispose);

    expect(monitor.virtualMode, isNull);
    expect(matchingLocalResolution(monitor, peer), same(nativeMode));
  });

  test(
    'applying a local match reads the current size and keeps the selected display',
    () async {
      const first = r'\\.\DISPLAY1';
      const second = r'\\.\DISPLAY2';
      final previousMode = Resolution(1920, 1080);
      final movedMode = Resolution(2560, 1440);
      final currentMonitor = LocalMonitorSettings(
        resolution: movedMode,
        pixelResolution: movedMode,
        scalePercent: 125,
      );
      final peer = PeerInfo()
        ..platform = kPeerPlatformWindows
        ..displays.addAll([Display()..name = first, Display()..name = second])
        ..currentDisplay = 0
        ..resolutions = [previousMode, movedMode];
      addTearDown(peer.dispose);
      final requests = <Resolution>[];

      Future<void> match(Future<LocalMonitorSettings?> Function() read) =>
          applyMatchingLocalResolution(
            peer,
            0,
            first,
            readMonitor: read,
            applyResolution: (resolution) async => requests.add(resolution),
          );

      // The menu was opened on the 1080p monitor before the window was moved.
      await match(() async => currentMonitor);
      expect(requests, [movedMode]);
      await match(() async => null);
      expect(requests, [movedMode]);

      final delayed = Completer<LocalMonitorSettings?>();
      final matching = match(() => delayed.future);
      peer.currentDisplay = 1;
      delayed.complete(currentMonitor);
      await matching;
      expect(requests, [movedMode]);

      await match(() async {
        fail(
          'An action for an unselected display should not read the local mode',
        );
      });
      peer.currentDisplay = 0;
      final replaced = Completer<LocalMonitorSettings?>();
      final matchingReplaced = match(() => replaced.future);
      peer.displays[0] = Display()..name = second;
      replaced.complete(currentMonitor);
      await matchingReplaced;
      expect(requests, [movedMode]);
    },
  );

  testWidgets('unknown monitor scale preserves the remote scale', (tester) async {
    const frame = Rect.fromLTWH(0, 0, 1920, 1080);
    final monitor = monitorSettingsForWindow(
      Screen(frame, frame, double.nan),
      x11: false,
      macPixels: false,
    )!;
    ({Resolution resolution, int scalePercent, bool preferImageQuality})? result;
    await tester.pumpWidget(MaterialApp(
      home: Scaffold(
        body: Builder(builder: (context) {
          return TextButton(
            onPressed: () async {
              result = await showDialog(
                context: context,
                builder: (_) => WindowsDisplaySettings(
                  localMode: monitor.virtualMode,
                  localScale: monitor.scalePercent,
                ),
              );
            },
            child: const Text('Settings'),
          );
        }),
      ),
    ));
    await tester.tap(find.text('Settings'));
    await tester.pumpAndSettle();
    expect(find.text('Keep the remote scale'), findsOneWidget);
    await tester.tap(find.text('Open virtual display'));
    await tester.pumpAndSettle();
    expect(result!.scalePercent, 0);
  });

  test(
    'matching local DPI is offered even when physical resolution already fits',
    () {
      const frame = Rect.fromLTWH(0, 0, 1920, 1080);
      const movedFrame = Rect.fromLTWH(-1920, 0, 1920, 1080);
      final peer = PeerInfo()
        ..platform = kPeerPlatformWindows
        ..platformAdditions['virtual_display_mode_request'] = true
        ..platformAdditions['virtual_display_scale_request'] = true
        ..displays.add(Display()..name = 'physical')
        ..resolutions.add(Resolution(1920, 1080));
      addTearDown(peer.dispose);

      final first = monitorSettingsForWindow(
        Screen(frame, frame, 1.25),
        x11: false,
        macPixels: false,
      )!;
      final second = monitorSettingsForWindow(
        Screen(movedFrame, movedFrame, 1.5),
        x11: false,
        macPixels: false,
      )!;
      for (final (monitor, scale) in [(first, 125), (second, 150)]) {
        expect(matchingLocalResolution(monitor, peer), isNotNull);
        final mode = localModeForNewVirtualDisplay(monitor, peer);
        expect((mode?.width, mode?.height), (1920, 1080));
        expect(
          matchingVirtualDisplaySettings(monitor, peer, '')?.scalePercent,
          scale,
        );
      }

      final unknownScale = LocalMonitorSettings(
        resolution: second.resolution,
        pixelResolution: second.pixelResolution,
        scalePercent: 0,
      );
      expect(localModeForNewVirtualDisplay(unknownScale, peer), isNull);
      peer.resolutions[0] = Resolution(1366, 768);
      final fallback = localModeForNewVirtualDisplay(unknownScale, peer);
      expect((fallback?.width, fallback?.height), (1920, 1080));

      const virtual = r'\\.\DISPLAY2';
      peer.platformAdditions[kPlatformAdditionsAmyuniVirtualDisplayNames] = [
        virtual,
      ];
      peer.displays[0].name = virtual;
      expect(localModeForNewVirtualDisplay(second, peer), isNull);
      expect(
        matchingVirtualDisplaySettings(second, peer, virtual)?.scalePercent,
        150,
      );
    },
  );

  test('virtual display offers unmatched local mode and one 4K choice', () {
    Iterable<(int, int)> dimensions(Resolution? local) =>
        virtualDisplayModes(local).map((mode) => (mode.width, mode.height));

    expect(dimensions(Resolution(1920, 1080)), [(1920, 1080), (3840, 2160)]);
    expect(dimensions(Resolution(3840, 2160)), [(3840, 2160)]);
    expect(dimensions(Resolution(0, 1080)), [(3840, 2160)]);
    expect(dimensions(null), [(3840, 2160)]);
  });

  test('virtual display reads advertised modes only for the reported output', () {
    final session = _ResolutionSession();
    final model = session.ffiModel;
    const physical = r'\\.\DISPLAY1';
    const virtual = r'\\.\DISPLAY2';
    model.pi.displays.addAll([
      Display()..name = physical,
      Display()..name = virtual,
    ]);
    model.handleResolutions('[{"width":5120,"height":2880}]', 1);
    model.pi.currentDisplay = 0;

    expect(model.pi.resolutionsForDisplay(physical), isEmpty);
    final mode = model.pi.resolutionsForDisplay(virtual).single;
    expect((mode.width, mode.height), (5120, 2880));

    model.handleResolutions('[{"width":1920,"height":1080}]', 0);
    expect(model.pi.resolutionsForDisplay(virtual), isEmpty);
  });

  test('virtual display quality uses the LAN default as a minimum', () {
    expect(virtualDisplayQualityOverride(kRemoteImageQualityBest, null), 200);
    expect(virtualDisplayQualityOverride(kRemoteImageQualityCustom, 50), 200);
    expect(virtualDisplayQualityOverride(kRemoteImageQualityCustom, 100), 200);
    expect(virtualDisplayQualityOverride(kRemoteImageQualityCustom, 200), isNull);
    expect(virtualDisplayQualityOverride(kRemoteImageQualityCustom, 250), isNull);
    expect(virtualDisplayQualityOverride(kRemoteImageQualityCustom, null), isNull);
    expect(virtualDisplayQualityOverride(null, null), isNull);
  });

  test('physical scaling requires a capable host, control and the selected monitor',
      () async {
    final session = _ResolutionSession();
    final model = session.ffiModel;
    addTearDown(model.dispose);
    final peer = model.pi
      ..platform = kPeerPlatformWindows
      ..displays.addAll([
        model.evtToDisplay({'name': 'first', 'width': 3840, 'height': 2160}),
        model.evtToDisplay({'name': 'second', 'width': 1920, 'height': 1080}),
      ]);
    expect(model.canConfigurePhysicalDisplay, isFalse);
    peer.platformAdditions['physical_display_scale_request'] = true;
    expect(model.canOpenVirtualDisplay, isFalse);
    expect(model.canConfigurePhysicalDisplay, isTrue);
    model.permissions['keyboard'] = false;
    expect(model.canConfigurePhysicalDisplay, isFalse);
    model.permissions['keyboard'] = true;
    peer.currentDisplay = kAllDisplayValue;
    expect(model.canConfigurePhysicalDisplay, isFalse);
    final bridge = _VirtualDisplayBridge();
    Future<void> apply() => model.applyDisplaySettings(Resolution(3840, 2160),
        displayName: 'first', physicalDisplay: true, scalePercent: 175,
        bridge: bridge);
    peer.currentDisplay = 1;
    await apply();
    expect(model.openingVirtualDisplay, isFalse);
    peer.currentDisplay = 0;
    await apply();
    expect(bridge.physical, isTrue);
    expect(model.openingVirtualDisplay, isTrue);
    final onEvent = model.startEventListener(session.sessionId, 'windows-host');
    await onEvent({
      'name': 'virtual_display_mode_result',
      'request_id': bridge.requestId,
      'display_name': 'first',
      'applied_scale_percent': '175',
    });
    expect(model.openingVirtualDisplay, isFalse);
    expect(bridge.writes, isEmpty);
    expect(peer.currentDisplay, 0);
  });

  testWidgets('physical display can scale alone or resize without changing quality',
      (tester) async {
    ({Resolution resolution, int scalePercent, bool preferImageQuality})? result;
    await tester.pumpWidget(MaterialApp(
      home: Scaffold(
        body: Builder(builder: (context) {
          return TextButton(
            onPressed: () async {
              result = await showDialog(
                context: context,
                builder: (_) => WindowsDisplaySettings(
                  physicalDisplay: true,
                  localMode: Resolution(3024, 1964),
                  localScale: 200,
                  currentMode: Resolution(3840, 2160),
                  supportedModes: [Resolution(2560, 1440)],
                ),
              );
            },
            child: const Text('Settings'),
          );
        }),
      ),
    ));
    for (final resize in [false, true]) {
      await tester.tap(find.text('Settings'));
      await tester.pumpAndSettle();
      expect(find.text('Keep the remote scale'), findsOneWidget);
      expect(find.byType(DropdownButton<bool>), findsNothing);
      if (resize) {
        await tester.tap(find.byType(DropdownButton<Resolution>));
        await tester.pumpAndSettle();
        expect(find.text('3024 × 1964'), findsNothing);
        await tester.tap(find.text('2560 × 1440').last);
        await tester.pumpAndSettle();
      }
      await tester.tap(find.byType(DropdownButton<int>));
      await tester.pumpAndSettle();
      await tester.tap(find.text('150%').last);
      await tester.pumpAndSettle();
      await tester.tap(find.text('Apply'));
      await tester.pumpAndSettle();
      expect(result!.resolution.width, resize ? 2560 : 3840);
      expect(result!.scalePercent, 150);
      expect(result!.preferImageQuality, isFalse);
    }
  });

  test('an opened virtual display keeps a monitor selected during the request',
      () async {
    final session = _ResolutionSession();
    final model = session.ffiModel;
    addTearDown(model.dispose);
    final peer = model.pi
      ..platform = kPeerPlatformWindows
      ..platformAdditions['virtual_display_mode_request'] = true
      ..platformAdditions['virtual_display_scale_request'] = true
      ..displays.addAll([
        model.evtToDisplay({'name': 'first', 'width': 1920, 'height': 1080}),
        model.evtToDisplay({'name': 'second', 'width': 1920, 'height': 1080}),
      ])
      ..currentDisplay = 0;
    final bridge = _VirtualDisplayBridge();
    final onEvent = model.startEventListener(session.sessionId, 'windows-host');
    await model.applyDisplaySettings(Resolution(3840, 2160),
        preferImageQuality: true, bridge: bridge);
    expect(model.openingVirtualDisplay, isTrue);

    peer.currentDisplay = 1;
    model.lastUserDisplay = 1;
    peer.displays.add(
      model.evtToDisplay({'name': 'virtual', 'width': 3840, 'height': 2160}),
    );
    await onEvent({
      'name': 'virtual_display_mode_result',
      'request_id': bridge.requestId,
      'display_name': 'virtual',
    });

    expect(peer.currentDisplay, 1);
    expect(model.lastUserDisplay, 1);
    expect(model.openingVirtualDisplay, isFalse);
  });

  test('virtual display quality follows the display selected when it opened',
      () async {
    final session = _ResolutionSession();
    final model = session.ffiModel;
    addTearDown(model.dispose);
    model.pi.displays.addAll([
      model.evtToDisplay({'name': 'physical', 'width': 1920, 'height': 1080}),
      model.evtToDisplay({'name': 'virtual', 'width': 3840, 'height': 2160}),
    ]);

    final switched = _VirtualDisplayBridge();
    model.pi.currentDisplay = 1;
    final pending = model.applyVirtualDisplayImageQuality('', bridge: switched);
    switched.mode.complete(kRemoteImageQualityCustom);
    await switched.customReadStarted.future;
    model.pi.currentDisplay = 0;
    switched.customQuality.complete(Int32List.fromList([50]));
    await pending;
    expect(switched.writes, isEmpty);

    final retained = _VirtualDisplayBridge();
    model.pi.currentDisplay = 1;
    final applied = model.applyVirtualDisplayImageQuality('', bridge: retained);
    retained.mode.complete(kRemoteImageQualityBalanced);
    await applied;
    expect(retained.writes, [200]);
  });

  test('only an advertised Amyuni display exposes the apply action', () {
    final peer = PeerInfo()
      ..platform = kPeerPlatformWindows
      ..platformAdditions['virtual_display_scale_request'] = true
      ..platformAdditions[kPlatformAdditionsAmyuniVirtualDisplays] = 2;
    const virtual = r'\\.\DISPLAY2';
    const physical = r'\\.\DISPLAY1';
    expect(peer.isAmyuniVirtualDisplay(virtual), isFalse);

    peer.platformAdditions[kPlatformAdditionsAmyuniVirtualDisplayNames] = [
      virtual,
      r'\\.\DISPLAY3',
    ];
    expect(peer.isAmyuniVirtualDisplay(virtual), isTrue);
    expect(peer.isAmyuniVirtualDisplay(physical), isFalse);
    expect(peer.isAmyuniVirtualDisplay(''), isFalse);
  });

  test('matching the active virtual display uses local pixels and DPI', () {
    const frame = Rect.fromLTWH(0, 0, 1512, 982);
    final monitor = monitorSettingsForWindow(
      Screen(frame, frame, 2),
      x11: false,
      macPixels: true,
    )!;
    const virtual = r'\\.\DISPLAY2';
    const physical = r'\\.\DISPLAY1';
    final peer = PeerInfo()
      ..platform = kPeerPlatformWindows
      ..platformAdditions['virtual_display_mode_request'] = true
      ..platformAdditions['virtual_display_scale_request'] = true
      ..platformAdditions[kPlatformAdditionsAmyuniVirtualDisplayNames] = [
        virtual,
      ]
      ..displays.addAll([Display()..name = physical, Display()..name = virtual])
      ..currentDisplay = 1;
    addTearDown(peer.dispose);

    final settings = matchingVirtualDisplaySettings(monitor, peer, virtual)!;
    expect(
      (settings.mode.width, settings.mode.height, settings.scalePercent),
      (3024, 1964, 200),
    );
    final unknownScale = LocalMonitorSettings(
      resolution: monitor.resolution,
      pixelResolution: monitor.pixelResolution,
      scalePercent: 0,
    );
    expect(
      matchingVirtualDisplaySettings(unknownScale, peer, virtual)?.scalePercent,
      0,
    );
    expect(matchingVirtualDisplaySettings(null, peer, virtual), isNull);
    expect(matchingVirtualDisplaySettings(monitor, peer, physical), isNull);

    peer.currentDisplay = 0;
    expect(matchingVirtualDisplaySettings(monitor, peer, virtual), isNull);
    expect(matchingVirtualDisplaySettings(monitor, peer, ''), isNotNull);
    peer.currentDisplay = kAllDisplayValue;
    expect(matchingVirtualDisplaySettings(monitor, peer, virtual), isNull);
  });

  testWidgets('virtual display sends 4K, scale and selected image quality together',
      (tester) async {
    ({Resolution resolution, int scalePercent, bool preferImageQuality})? result;
    await tester.pumpWidget(MaterialApp(
      home: Scaffold(
        body: Builder(builder: (context) {
          return TextButton(
            onPressed: () async {
              result = await showDialog(
                context: context,
                builder: (_) => WindowsDisplaySettings(
                  localMode: Resolution(3024, 1964),
                  localScale: 150,
                ),
              );
            },
            child: const Text('Settings'),
          );
        }),
      ),
    ));

    await tester.tap(find.text('Settings'));
    await tester.pumpAndSettle();
    final resolution = find.byType(DropdownButton<Resolution>);
    await tester.tap(resolution);
    await tester.pumpAndSettle();
    await tester.tap(find.text('3840 × 2160').last);
    await tester.pumpAndSettle();
    await tester.tap(find.text('Open virtual display'));
    await tester.pumpAndSettle();
    expect((result!.resolution.width, result!.resolution.height), (3840, 2160));
    expect(result!.scalePercent, 150);
    expect(result!.preferImageQuality, isTrue);

    await tester.tap(find.text('Settings'));
    await tester.pumpAndSettle();
    final quality = find.byType(DropdownButton<bool>);
    await tester.tap(quality);
    await tester.pumpAndSettle();
    await tester.tap(find.text('Keep current quality').last);
    await tester.pumpAndSettle();
    await tester.tap(find.text('Open virtual display'));
    await tester.pumpAndSettle();
    expect((result!.resolution.width, result!.resolution.height), (3024, 1964));
    expect(result!.scalePercent, 150);
    expect(result!.preferImageQuality, isFalse);
  });

  testWidgets('editing starts at the remote resolution and keeps its scale',
      (tester) async {
    ({Resolution resolution, int scalePercent, bool preferImageQuality})? result;
    await tester.pumpWidget(MaterialApp(
      home: Scaffold(
        body: Builder(builder: (context) {
          return TextButton(
            onPressed: () async {
              result = await showDialog(
                context: context,
                builder: (_) => WindowsDisplaySettings(
                  localMode: Resolution(3024, 1964),
                  localScale: 150,
                  currentMode: Resolution(3440, 1440),
                  supportedModes: [
                    Resolution(3840, 2160),
                    Resolution(5120, 2880),
                    Resolution(5120, 2880),
                    Resolution(9000, 1440),
                  ],
                ),
              );
            },
            child: const Text('Settings'),
          );
        }),
      ),
    ));
    await tester.tap(find.text('Settings'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Apply'));
    await tester.pumpAndSettle();
    expect((result!.resolution.width, result!.resolution.height), (3440, 1440));
    expect(result!.scalePercent, 0);

    await tester.tap(find.text('Settings'));
    await tester.pumpAndSettle();
    final resolution = find.byType(DropdownButton<Resolution>);
    await tester.tap(resolution);
    await tester.pumpAndSettle();
    expect(find.text('5120 × 2880'), findsOneWidget);
    expect(find.text('9000 × 1440'), findsNothing);
    await tester.tap(find.text('5120 × 2880'));
    await tester.pumpAndSettle();
    final scale = find.byType(DropdownButton<int>);
    await tester.tap(scale);
    await tester.pumpAndSettle();
    await tester.ensureVisible(find.text('200%').last);
    await tester.tap(find.text('200%').last);
    await tester.pumpAndSettle();
    await tester.tap(find.text('Apply'));
    await tester.pumpAndSettle();
    expect((result!.resolution.width, result!.resolution.height), (5120, 2880));
    expect(result!.scalePercent, 200);
  });

  testWidgets('new virtual display uses the host modes before it is attached',
      (tester) async {
    final peer = PeerInfo()
      ..platform = kPeerPlatformWindows
      ..platformAdditions['idd_impl'] = 'amyuni_idd'
      ..platformAdditions['virtual_display_mode_request'] = true
      ..platformAdditions['virtual_display_scale_request'] = true
      ..platformAdditions['amyuni_configured_modes'] = [
        [1920, 1080],
        [5120, 2880],
        [7680, 4320],
        [9000, 4320],
        ['3840', 2160],
      ];
    ({Resolution resolution, int scalePercent, bool preferImageQuality})? result;
    await tester.pumpWidget(MaterialApp(
      home: Scaffold(
        body: Builder(builder: (context) {
          return TextButton(
            onPressed: () async {
              result = await showDialog(
                context: context,
                builder: (_) => WindowsDisplaySettings(
                  localMode: Resolution(3840, 2160),
                  localScale: 150,
                  supportedModes: peer.configuredVirtualDisplayModes,
                ),
              );
            },
            child: const Text('Settings'),
          );
        }),
      ),
    ));
    await tester.tap(find.text('Settings'));
    await tester.pumpAndSettle();
    await tester.tap(find.byType(DropdownButton<Resolution>));
    await tester.pumpAndSettle();
    expect(find.text('3840 × 2160'), findsNothing);
    expect(find.text('9000 × 4320'), findsNothing);
    expect(find.text('5120 × 2880'), findsOneWidget);
    await tester.tap(find.text('7680 × 4320'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Open virtual display'));
    await tester.pumpAndSettle();
    expect((result!.resolution.width, result!.resolution.height), (7680, 4320));
    expect(result!.scalePercent, 150);
  });

  for (final horizontal in [true, false]) {
    for (final dark in [false, true]) {
      testWidgets('toolbar scrolls to the last action: horizontal=$horizontal '
          'dark=$dark', (tester) async {
        tester.view.physicalSize = const Size(320, 240);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);
        var disconnected = false;
        await tester.pumpWidget(
          MaterialApp(
            theme: SubnetPalette.apply(
              dark ? ThemeData.dark() : ThemeData.light(),
            ),
            home: Scaffold(
              body: Align(
                alignment: Alignment.topCenter,
                child: Builder(
                  builder: (context) {
                    Widget action(int index) => Padding(
                      padding: const EdgeInsets.symmetric(
                        horizontal: RemoteToolbarStyle.buttonHMargin,
                        vertical: RemoteToolbarStyle.buttonVMargin,
                      ),
                      child: SizedBox.square(
                        dimension: RemoteToolbarStyle.buttonSize,
                        child: MenuItemButton(
                          key: ValueKey('action-$index'),
                          style: RemoteToolbarStyle.buttonStyle(
                            context,
                            danger: index == 9,
                          ),
                          onPressed: () => disconnected = index == 9,
                          child: const Center(child: Icon(Icons.close)),
                        ),
                      ),
                    );
                    return RemoteToolbarSurface(
                      isHorizontal: horizontal,
                      children: [
                        RemoteToolbarGrip(isHorizontal: horizontal),
                        RemoteToolbarSeparator(isHorizontal: horizontal),
                        for (var i = 0; i < 10; i++) action(i),
                      ],
                    );
                  },
                ),
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();
        final surface = tester.getSize(find.byType(RemoteToolbarSurface));
        expect(surface.height, horizontal ? 56 : lessThanOrEqualTo(240));
        expect(surface.width, horizontal ? lessThanOrEqualTo(320) : 48);
        expect(surface.width, lessThanOrEqualTo(320));
        expect(surface.height, lessThanOrEqualTo(240));
        expect(tester.takeException(), isNull);
        final lastAction = find.byKey(const ValueKey('action-9'));
        await tester.ensureVisible(lastAction);
        await tester.pumpAndSettle();
        await tester.tap(lastAction);
        await tester.pumpAndSettle();
        expect(disconnected, isTrue);
        expect(tester.takeException(), isNull);
      });
    }
  }

  testWidgets('menus open outside the clipped toolbar and remain usable', (
    tester,
  ) async {
    var selected = false;
    await tester.pumpWidget(
      MaterialApp(
        theme: SubnetPalette.apply(ThemeData.light()),
        home: Scaffold(
          body: Align(
            alignment: Alignment.topCenter,
            child: Builder(
              builder: (context) {
                return RemoteToolbarSurface(
                  isHorizontal: true,
                  children: [
                    Padding(
                      padding: const EdgeInsets.all(6),
                      child: MenuBar(
                        children: [
                          SubmenuButton(
                            style: RemoteToolbarStyle.buttonStyle(context),
                            menuChildren: [
                              MenuItemButton(
                                onPressed: () => selected = true,
                                child: const Text('Fit to window'),
                              ),
                            ],
                            child: const Icon(Icons.desktop_windows_outlined),
                          ),
                        ],
                      ),
                    ),
                  ],
                );
              },
            ),
          ),
        ),
      ),
    );
    await tester.tap(find.byType(SubmenuButton));
    await tester.pumpAndSettle();
    expect(find.text('Fit to window').hitTestable(), findsOneWidget);
    await tester.tap(find.text('Fit to window'));
    await tester.pumpAndSettle();
    expect(selected, isTrue);
    expect(find.text('Fit to window'), findsNothing);
    expect(tester.takeException(), isNull);
  });
}
