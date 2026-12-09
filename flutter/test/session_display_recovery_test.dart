import 'dart:ui' show Rect;

import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

class _Canvas extends Fake implements CanvasModel {
  @override
  Future<void> tryUpdateScrollStyle(Duration duration, String? style) async {}
}

class _DialogManager extends OverlayDialogManager {
  @override
  Future<T?> show<T>(
    DialogBuilder builder, {
    bool clickMaskDismiss = false,
    bool backDismiss = false,
    String? tag,
    bool useAnimation = true,
    bool forceGlobal = false,
  }) async => null;
}

class _Session extends Fake implements FFI {
  @override
  final SessionID sessionId = const Uuid().v4obj();
  @override
  final connType = ConnType.defaultConn;
  @override
  final canvasModel = _Canvas();
  @override
  final dialogManager = _DialogManager();
}

class _RecoveryModel extends FfiModel {
  _RecoveryModel(FFI ffi) : super(WeakReference(ffi));

  int displayUpdates = 0;
  int waitingDialogs = 0;
  int detachedDialogs = 0;
  int recoveryFrameRequests = 0;
  int reconnectRequests = 0;
  final allDisplayRequests = <int>[];
  final restoredMonitors = <int>[];
  final syncedMonitorRequests = <int>[];

  @override
  void requestSyncedMonitor(SessionID sessionId, int display) {
    syncedMonitorRequests.add(display);
  }

  @override
  void showMonitorDetached(SessionID sessionId) {
    detachedDialogs++;
  }

  @override
  void reconnect(
    OverlayDialogManager dialogManager,
    SessionID sessionId,
    bool manual,
  ) {
    reconnectRequests++;
  }

  @override
  Future<void> requestDisplayRecoveryFrame(SessionID sessionId) async {
    recoveryFrameRequests++;
  }

  @override
  void restoreMonitor(int display) {
    restoredMonitors.add(display);
  }

  @override
  void requestAllDisplays(SessionID sessionId, int count) {
    allDisplayRequests.add(count);
  }

  @override
  void showDisplayRecovery(
    OverlayDialogManager dialogManager,
    SessionID sessionId,
  ) {
    waitingDialogs++;
  }

  @override
  Future<void> updateCurDisplay(
    SessionID sessionId, {
    updateCursorPos = false,
  }) async {
    displayUpdates++;
  }
}

void main() {
  test('Windows recovery accepts frames for the selected monitor', () async {
    final session = _Session();
    final model = _RecoveryModel(session);
    addTearDown(model.dispose);
    model.pi.platform = 'Windows';
    model.pi.platformAdditions['user_session_display_recovery'] = true;
    model.pi.isSupportMultiUiSession = true;
    model.pi.currentDisplay = 1;

    model.applyLoginDisplays('[]', session.sessionId, isCache: false);
    expect(model.acceptsDisplayFrame(1), isFalse);
    expect(model.waitForFirstImage.value, isTrue);

    const both =
        '[{"name":"Primary","x":0,"y":0,"width":1920,"height":1080},'
        '{"name":"Selected","x":1920,"y":0,"width":1280,"height":720}]';
    await model.handleSyncPeerInfo(
      {'displays': both},
      session.sessionId,
      'peer',
    );
    expect(model.recoveryFrameRequests, 1);
    expect(model.acceptsDisplayFrame(0), isFalse);
    expect(model.acceptsDisplayFrame(2), isFalse);
    expect(model.acceptsDisplayFrame(1), isTrue);

    model.pi.currentDisplay = kAllDisplayValue;
    expect(model.acceptsDisplayFrame(0), isTrue);
    expect(model.acceptsDisplayFrame(2), isFalse);

    model.pi.isSupportMultiUiSession = false;
    model.pi.currentDisplay = 1;
    expect(model.acceptsDisplayFrame(0), isTrue);
  });

  testWidgets('headless login cancels retry from the previous connection', (
    tester,
  ) async {
    final session = _Session();
    final model = _RecoveryModel(session);
    addTearDown(() {
      model.clear();
      model.dispose();
    });
    model.pi.platform = 'Windows';
    model.pi.platformAdditions['user_session_display_recovery'] = true;

    void scheduleRetry() => model.showMsgBox(
      session.sessionId,
      'custom-nook-nocancel-error',
      'Connection Error',
      'Remote desktop is offline',
      '',
      true,
      session.dialogManager,
    );

    scheduleRetry();
    model.applyLoginDisplays('[]', session.sessionId, isCache: true);
    await tester.pump(const Duration(seconds: 1));
    expect(model.reconnectRequests, 1);

    scheduleRetry();
    model.applyLoginDisplays('[]', session.sessionId, isCache: false);
    await tester.pump(const Duration(seconds: 2));
    expect(model.reconnectRequests, 1);
    expect(model.waitForFirstImage.value, isTrue);
    expect(model.waitingDialogs, 1);

    await model.handleSyncPeerInfo(
      {'displays': '[{"x":0,"y":0,"width":1920,"height":1080}]'},
      session.sessionId,
      'peer',
    );
    expect(model.recoveryFrameRequests, 1);
    expect(model.displayUpdates, 1);

    scheduleRetry();
    await tester.pump(const Duration(seconds: 1));
    expect(model.reconnectRequests, 2);
  });

  test(
    'headless Windows login waits for a display on the same connection',
    () async {
      final session = _Session();
      final model = _RecoveryModel(session);
      addTearDown(model.dispose);
      model.pi.platform = 'Windows';
      model.pi.platformAdditions['user_session_display_recovery'] = true;
      model.waitForFirstImage.value = false;

      model.applyLoginDisplays('[]', session.sessionId, isCache: true);
      expect(model.waitingDialogs, 0);
      expect(model.waitForFirstImage.value, isFalse);

      model.applyLoginDisplays('[]', session.sessionId, isCache: false);
      expect(model.waitingDialogs, 1);
      expect(model.waitForFirstImage.value, isTrue);
      expect(model.waitForImageDialogShow.value, isTrue);

      const update = '[{"x":0,"y":0,"width":1920,"height":1080}]';
      await model.handleSyncPeerInfo(
        {'displays': update},
        session.sessionId,
        'peer',
      );
      expect(model.pi.displays.single.width, 1920);
      expect(model.cachedPeerData.peerInfo['displays'], update);
      expect(model.displayUpdates, 1);
      expect(model.waitingDialogs, 1);
      expect(model.recoveryFrameRequests, 1);
    },
  );

  test(
    'Windows display loss waits and the same connection accepts recovery',
    () async {
      final session = _Session();
      final model = _RecoveryModel(session);
      final sessionId = const Uuid().v4obj();
      const display = '[{"x":0,"y":0,"width":1920,"height":1080}]';
      model.pi.platform = 'Windows';
      model.pi.platformAdditions['user_session_display_recovery'] = true;
      model.pi.isSet.value = true;
      model.applyLoginDisplays(display, sessionId, isCache: false);
      model.waitForFirstImage.value = false;

      await model.handleSyncPeerInfo({'displays': '[]'}, sessionId, 'peer');
      expect(model.pi.isSet.value, isTrue);
      expect(model.pi.displays, isEmpty);
      expect(model.waitForFirstImage.value, isTrue);
      expect(model.waitingDialogs, 1);

      await model.handleSyncPeerInfo({'displays': display}, sessionId, 'peer');
      await model.handleSyncPeerInfo({'displays': display}, sessionId, 'peer');
      expect(model.pi.isSet.value, isTrue);
      expect(model.pi.displays.single.width, 1920);
      expect(model.displayUpdates, 3);
      expect(model.waitingDialogs, 1);
      expect(model.recoveryFrameRequests, 1);
      model.dispose();
    },
  );

  test(
    'all displays refresh their subscriptions as Windows displays return',
    () async {
      final session = _Session();
      final model = _RecoveryModel(session);
      addTearDown(model.dispose);
      model.pi.platform = 'Windows';
      model.pi.platformAdditions['user_session_display_recovery'] = true;
      model.pi.isSupportMultiUiSession = true;
      model.pi.currentDisplay = kAllDisplayValue;
      model.pi.isSet.value = true;

      const single = '[{"x":0,"y":0,"width":1920,"height":1080}]';
      const both =
          '[{"x":0,"y":0,"width":1920,"height":1080},'
          '{"x":1920,"y":0,"width":1280,"height":720}]';
      const resized =
          '[{"x":0,"y":0,"width":1600,"height":900},'
          '{"x":1600,"y":0,"width":1280,"height":720}]';
      Future<void> sync(String displays) async {
        await model.handleSyncPeerInfo(
          {'displays': displays},
          session.sessionId,
          'peer',
        );
      }

      model.applyLoginDisplays(single, session.sessionId, isCache: false);
      await sync('[]');
      expect(model.allDisplayRequests, isEmpty);
      expect(model.waitingDialogs, 1);

      await sync(both);
      await sync(both);
      await sync(resized);
      await sync(single);
      expect(model.allDisplayRequests, [2, 1]);
      expect(model.pi.isSet.value, isTrue);
      expect(model.pi.currentDisplay, kAllDisplayValue);
      expect(model.pi.displays, hasLength(1));
    },
  );

  test(
    'Windows display sync keeps the selected monitor when its index moves',
    () async {
      final session = _Session();
      final model = _RecoveryModel(session);
      addTearDown(model.dispose);
      model.pi.platform = 'Windows';
      model.pi.platformAdditions['user_session_display_recovery'] = true;
      model.pi.isSupportMultiUiSession = true;
      model.pi.currentDisplay = 1;
      model.lastUserDisplay = 1;

      const internal =
          '{"name":"Internal","x":0,"y":0,"width":1366,"height":768}';
      const external =
          '{"name":"External","x":1366,"y":0,"width":1920,"height":1080}';
      const right = '{"name":"Right","x":3286,"y":0,"width":1280,"height":720}';
      const externalPrimary =
          '{"name":"External","x":0,"y":0,"width":1920,"height":1080}';
      const rightMoved =
          '{"name":"Right","x":1920,"y":0,"width":1280,"height":720}';
      Future<void> sync(String displays) => model.handleSyncPeerInfo(
        {'displays': displays},
        session.sessionId,
        'peer',
      );

      model.applyLoginDisplays(
        '[$internal,$external,$right]',
        session.sessionId,
        isCache: false,
      );
      await sync('[$externalPrimary,$rightMoved]');
      await sync('[$externalPrimary,$rightMoved]');
      expect(model.syncedMonitorRequests, [0]);
      expect(model.pi.currentDisplay, 0);
      expect(model.pi.getCurDisplays().single.name, 'External');
      expect(model.displaysRect(), const Rect.fromLTWH(0, 0, 1920, 1080));
      expect(model.lastUserDisplay, 0);

      await sync('[]');
      await sync('[$internal,$external,$right]');
      expect(model.syncedMonitorRequests, [0, 1]);
      expect(model.pi.currentDisplay, 1);
      expect(model.pi.getCurDisplays().single.name, 'External');
      expect(model.displaysRect(), const Rect.fromLTWH(1366, 0, 1920, 1080));
      expect(model.lastUserDisplay, 1);
      expect(model.detachedDialogs, 0);

      // The previous index still exists, but its monitor was unplugged.
      const rightLeft =
          '{"name":"Right","x":-1280,"y":0,"width":1280,"height":720}';
      expect(model.pi.primaryDisplay, 0);
      await sync('[$rightLeft,$internal]');
      expect(model.syncedMonitorRequests, [0, 1, 1]);
      expect(model.pi.currentDisplay, 1);
      expect(model.pi.primaryDisplay, 1);
      expect(model.pi.getCurDisplays().single.name, 'Internal');
      expect(model.displaysRect(), const Rect.fromLTWH(0, 0, 1366, 768));
      expect(model.lastUserDisplay, isNull);
      expect(model.detachedDialogs, 1);
    },
  );

  testWidgets(
    'headless reconnect retains the selected monitor until recovery',
    (tester) async {
      final session = _Session();
      final model = _RecoveryModel(session);
      addTearDown(model.dispose);
      model.pi.platform = 'Windows';
      model.pi.platformAdditions['user_session_display_recovery'] = true;

      model.applyLoginDisplays('[]', session.sessionId, isCache: false);
      model.queueMonitorRestore(1);
      model.restorePendingMonitor();
      await tester.pump(const Duration(seconds: 2));
      expect(model.pendingMonitorRestore, 1);
      expect(model.restoredMonitors, isEmpty);

      const both =
          '[{"x":0,"y":0,"width":1920,"height":1080},'
          '{"x":1920,"y":0,"width":1280,"height":720}]';
      await model.handleSyncPeerInfo(
        {'displays': both},
        session.sessionId,
        'peer',
      );
      expect(model.restoredMonitors, isEmpty);
      await tester.pump(const Duration(milliseconds: 1500));
      expect(model.restoredMonitors, [1]);
      expect(model.pendingMonitorRestore, isNull);
      model.restorePendingMonitor();
      expect(model.restoredMonitors, [1]);
    },
  );

  testWidgets(
    'headless reconnect restores a selected monitor that returns later',
    (tester) async {
      final session = _Session();
      final model = _RecoveryModel(session);
      addTearDown(model.dispose);
      model.pi.platform = 'Windows';
      model.pi.platformAdditions['user_session_display_recovery'] = true;

      const primary = '[{"x":0,"y":0,"width":1920,"height":1080}]';
      const both =
          '[{"x":0,"y":0,"width":1920,"height":1080},'
          '{"x":1920,"y":0,"width":1280,"height":720}]';
      Future<void> sync(String displays) => model.handleSyncPeerInfo(
        {'displays': displays},
        session.sessionId,
        'peer',
      );

      model.applyLoginDisplays('[]', session.sessionId, isCache: false);
      model.queueMonitorRestore(1);
      await sync(primary);
      // The primary monitor can deliver an image before the other monitor appears.
      model.restorePendingMonitor();
      await tester.pump(const Duration(seconds: 2));
      expect(model.restoredMonitors, isEmpty);
      expect(model.pendingMonitorRestore, 1);

      await sync(both);
      await tester.pump(const Duration(seconds: 1));
      await sync(both);
      await tester.pump(const Duration(milliseconds: 500));
      expect(model.restoredMonitors, [1]);
      expect(model.pendingMonitorRestore, isNull);
      expect(model.reconnectRequests, 0);

      // A reconnect may already report the primary monitor during login.
      model.applyLoginDisplays(primary, session.sessionId, isCache: false);
      model.queueMonitorRestore(1);
      expect(model.pendingMonitorRestore, 1);
      await sync(both);
      await tester.pump(const Duration(milliseconds: 1500));
      expect(model.restoredMonitors, [1, 1]);
    },
  );

  testWidgets('Windows reconnect waits for the selected monitor by name', (
    tester,
  ) async {
    final session = _Session();
    final model = _RecoveryModel(session);
    addTearDown(model.dispose);
    model.pi.platform = 'Windows';
    model.pi.platformAdditions['user_session_display_recovery'] = true;
    model.pi.isSupportMultiUiSession = true;
    const builtIn = '{"name":"Internal","x":0,"y":0,"width":1366,"height":768}';
    const selected =
        '{"name":"External","x":1366,"y":0,"width":1920,"height":1080}';
    const replacement =
        '{"name":"Dock","x":-1280,"y":0,"width":1280,"height":720}';

    model.applyLoginDisplays(
      '[$builtIn,$selected]',
      session.sessionId,
      isCache: false,
    );
    model.lastUserDisplay = 1;

    model.applyLoginDisplays(
      '[$builtIn,$replacement]',
      session.sessionId,
      isCache: false,
    );
    model.pi.currentDisplay = 1;
    model.queueMonitorRestore(model.lastUserDisplay, currentDisplay: 1);
    model.restorePendingMonitor();
    await tester.pump(const Duration(seconds: 2));
    expect(model.restoredMonitors, isEmpty);
    expect(model.pendingMonitorRestore, 1);

    await model.handleSyncPeerInfo(
      {'displays': '[$builtIn,$replacement,$selected,$selected]'},
      session.sessionId,
      'peer',
    );
    await tester.pump(const Duration(seconds: 2));
    expect(model.restoredMonitors, isEmpty);

    await model.handleSyncPeerInfo(
      {'displays': '[$builtIn,$replacement,$selected]'},
      session.sessionId,
      'peer',
    );
    await tester.pump(const Duration(milliseconds: 1500));
    expect(model.restoredMonitors, [2]);
    expect(model.lastUserDisplay, 2);
    expect(model.pendingMonitorRestore, isNull);
  });
}
