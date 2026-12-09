import 'package:desktop_multi_window/desktop_multi_window.dart';
import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart' show OverlayDialogManager, SessionID;
import 'package:flutter_hbb/common/shared_state.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/pages/remote_page.dart';
import 'package:flutter_hbb/desktop/widgets/remote_screen_wall.dart';
import 'package:flutter_hbb/desktop/widgets/tabbar_widget.dart';
import 'package:flutter_hbb/main.dart';
import 'package:flutter_hbb/models/desktop_render_texture.dart';
import 'package:flutter_hbb/models/input_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/state_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';
import 'package:uuid/uuid.dart';

class _Session implements FFI {
  _Session(this.id, int textureId) {
    CurrentDisplayState.init(id);
    ffiModel.pi.displays.add(
      Display()
        ..width = 1920
        ..height = 1080,
    );
    ffiModel.pi.isSet.value = true;
    ffiModel.waitForFirstImage.value = false;
    textureModel.setRgbaTextureId(display: 0, id: textureId);
  }

  @override
  String id;
  @override
  final connType = ConnType.defaultConn;
  @override
  bool closed = false;
  @override
  final sessionId = const Uuid().v4obj();
  @override
  late final ffiModel = _SessionInfo(WeakReference(this));
  @override
  late final imageModel = _TextureImage(WeakReference(this));
  @override
  late final _WallInputRecorder inputModel = _WallInputRecorder(
    WeakReference(this),
  );
  @override
  late final textureModel = TextureModel(WeakReference(this));
  @override
  final dialogManager = OverlayDialogManager();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _SessionInfo extends FfiModel {
  _SessionInfo(super.parent);

  @override
  Rect? get rect => displaysRect();

  @override
  bool get clientRotationSupported => pi.getCurDisplays().length == 1;

  @override
  Future<void> updateCurDisplay(
    SessionID sessionId, {
    updateCursorPos = false,
  }) async {}

  @override
  Future<void> showMsgBox(
    SessionID sessionId,
    String type,
    String title,
    String text,
    String link,
    bool hasRetry,
    OverlayDialogManager dialogManager, {
    bool? hasCancel,
  }) async {}
}

class _TextureImage extends ImageModel {
  _TextureImage(super.parent);

  @override
  bool get useTextureRender => true;
}

class _WallInputRecorder extends InputModel {
  _WallInputRecorder(super.parent);

  bool focused = false;
  bool sideButtonsTargeted = false;
  final keys = <LogicalKeyboardKey>[];
  final systemKeyChanges = <bool>[];
  final pointerEvents =
      <
        ({String type, Offset? position, MouseButtons? button, Offset? scroll})
      >[];

  @override
  bool setRelativeMouseMode(bool enabled) => false;

  @override
  void enterOrLeave(bool enter, {bool releaseImmediately = false}) {
    focused = enter;
  }

  @override
  void disposeSideButtonTracking() => sideButtonsTargeted = false;

  @override
  void setSystemKeyPropagationStopped(bool stopped) {
    systemKeyChanges.add(stopped);
  }

  @override
  void setScreenWallSideButtonTarget(bool overScreen) {
    sideButtonsTargeted = overScreen;
  }

  @override
  bool sendScreenWallPointer(
    Offset? position, {
    String type = '',
    MouseButtons? button,
    Offset? scroll,
  }) {
    pointerEvents.add((
      position: position,
      type: type,
      button: button,
      scroll: scroll,
    ));
    return true;
  }

  @override
  KeyEventResult handleKeyEvent(KeyEvent event) {
    keys.add(event.logicalKey);
    return KeyEventResult.handled;
  }

  @override
  KeyEventResult handleRawKeyEvent(RawKeyEvent event) {
    keys.add(event.logicalKey);
    return KeyEventResult.handled;
  }
}

void main() {
  test('an old remote page can only remove its own session registration', () {
    const id = 'reconnected-device';
    initSharedStates(id);
    final oldSession = _Session(id, 300);
    final newSession = _Session(id, 301);
    addTearDown(() {
      GetInstance().delete<FFI>(tag: id);
      if (Get.isRegistered<RxInt>(tag: CurrentDisplayState.tag(id))) {
        removeSharedStates(id);
      }
    });

    registerRemotePageSession(id, oldSession);
    registerRemotePageSession(id, newSession);
    CurrentDisplayState.find(id).value = 1;
    unregisterRemotePageSession(id, oldSession, replacementPending: false);
    expect(Get.find<FFI>(tag: id), same(newSession));
    expect(CurrentDisplayState.find(id).value, 1);

    unregisterRemotePageSession(id, newSession, replacementPending: false);
    expect(Get.isRegistered<FFI>(tag: id), isFalse);
    expect(Get.isRegistered<RxInt>(tag: CurrentDisplayState.tag(id)), isFalse);
  });

  test('closing while the replacement mounts keeps the new tab state', () {
    const id = 'pending-device';
    initSharedStates(id);
    final oldSession = _Session(id, 302);
    final newSession = _Session(id, 303);
    addTearDown(() {
      GetInstance().delete<FFI>(tag: id);
      if (Get.isRegistered<RxInt>(tag: CurrentDisplayState.tag(id))) {
        removeSharedStates(id);
      }
    });

    registerRemotePageSession(id, oldSession);
    unregisterRemotePageSession(id, oldSession, replacementPending: true);
    expect(Get.isRegistered<FFI>(tag: id), isFalse);
    expect(CurrentDisplayState.find(id).value, 0);
    expect(UnreadChatCountState.find(id).value, 0);

    registerRemotePageSession(id, newSession);
    expect(Get.find<FFI>(tag: id), same(newSession));
  });

  testWidgets(
    'mounts remote sessions before their tabs are visited and focuses only the selected tab',
    (tester) async {
      final oldWindowId = kWindowId;
      final oldShowTabBar = stateGlobal.showTabBar.value;
      kWindowId = 1;
      stateGlobal.showTabBar.value = false;
      const windowChannel = MethodChannel('mixin.one/flutter_multi_window');
      final messenger = tester.binding.defaultBinaryMessenger;
      messenger.setMockMethodCallHandler(windowChannel, (_) async => false);
      addTearDown(() {
        kWindowId = oldWindowId;
        stateGlobal.showTabBar.value = oldShowTabBar;
        messenger.setMockMethodCallHandler(windowChannel, null);
      });

      final controller = DesktopTabController(
        tabType: DesktopTabType.remoteScreen,
      );
      final wallVisible = ValueNotifier(false);
      addTearDown(wallVisible.dispose);
      final focusNodes = List.generate(5, (_) => FocusNode());
      addTearDown(() {
        for (final node in focusNodes) {
          node.dispose();
        }
        controller.state.value.pageController.dispose();
      });
      controller.state.value.tabs.addAll([
        for (final (index, focus) in focusNodes.indexed)
          TabInfo(
            key: 'device-$index',
            label: 'Device $index',
            page: TextField(key: ValueKey('input-$index'), focusNode: focus),
          ),
      ]);
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: DesktopTab(
              controller: controller,
              pageViewBuilder: (tabView) => ValueListenableBuilder(
                valueListenable: wallVisible,
                builder: (_, visible, _) => RemoteScreenWall(
                  tabView: tabView,
                  visible: visible,
                  tiles: const [Text('Screen wall')],
                ),
              ),
            ),
          ),
        ),
      );
      await tester.pump(const Duration(milliseconds: 500));
      expect(find.byType(TextField, skipOffstage: false), findsNWidgets(5));

      final first = find.byKey(const ValueKey('input-0'), skipOffstage: false);
      final last = find.byKey(const ValueKey('input-4'), skipOffstage: false);
      await tester.enterText(first.hitTestable(), 'first device');
      expect(focusNodes.first.hasFocus, isTrue);

      controller.state.update((state) => state!.selected = 4);
      await tester.pumpAndSettle();
      expect(focusNodes.first.hasFocus, isFalse);
      expect(first.hitTestable(), findsNothing);
      await tester.enterText(last.hitTestable(), 'last device');
      expect(focusNodes.last.hasFocus, isTrue);

      controller.state.update((state) => state!.selected = 0);
      await tester.pumpAndSettle();
      expect(focusNodes.last.hasFocus, isFalse);
      expect(find.text('first device').hitTestable(), findsOneWidget);

      // Removing and re-adding the same peer before the next frame creates a
      // new session while keeping its ID in the tab bar.
      final replacement = FocusNode();
      addTearDown(replacement.dispose);
      controller.state.update((state) {
        state!.tabs[4] = TabInfo(
          key: 'device-4',
          label: 'Device 4',
          page: TextField(
            key: const ValueKey('input-4'),
            focusNode: replacement,
          ),
        );
      });
      await tester.pumpAndSettle();
      expect(find.text('first device').hitTestable(), findsOneWidget);
      expect(find.text('last device', skipOffstage: false), findsNothing);

      final selectedDevices = <String>[];
      controller.onSelected = selectedDevices.add;
      controller.onRemoved = (_, _) {};
      controller.jumpToByKey('device-2');
      await tester.pumpAndSettle();
      final active = find.byKey(const ValueKey('input-2'));
      final editor = find.descendant(
        of: active,
        matching: find.byType(EditableText),
      );
      await tester.enterText(active, 'stay on this device');
      final activeState = tester.state<EditableTextState>(editor);

      wallVisible.value = true;
      await tester.pumpAndSettle();
      expect(find.text('Screen wall'), findsOneWidget);
      controller.closeBy('device-3');
      await tester.pumpAndSettle();
      expect(controller.state.value.selectedTabInfo.key, 'device-2');
      wallVisible.value = false;
      await tester.pumpAndSettle();
      expect(active.hitTestable(), findsOneWidget);
      expect(tester.state(editor), same(activeState));
      await tester.showKeyboard(active);

      for (final closed in ['device-4', 'device-0']) {
        controller.closeBy(closed);
        await tester.pumpAndSettle();
        expect(controller.state.value.selectedTabInfo.key, 'device-2');
        expect(focusNodes[2].hasFocus, isTrue);
        expect(tester.state(editor), same(activeState));
        expect(activeState.widget.controller.text, 'stay on this device');
      }
      expect(selectedDevices, List.filled(4, 'device-2'));

      controller.closeBy('device-2');
      await tester.pumpAndSettle();
      expect(controller.state.value.selectedTabInfo.key, 'device-1');
    },
  );

  testWidgets(
    'shows five distinct live textures while retaining the tab view',
    (tester) async {
      await tester.binding.setSurfaceSize(const Size(1280, 720));
      addTearDown(() => tester.binding.setSurfaceSize(null));

      final sessions = List.generate(
        5,
        (index) => _Session('Device ${index + 1}', 100 + index),
      );
      addTearDown(() {
        for (final session in sessions) {
          CurrentDisplayState.delete(session.id);
        }
      });
      final visible = ValueNotifier(false);
      addTearDown(visible.dispose);
      final focusNode = FocusNode();
      addTearDown(focusNode.dispose);
      var active = sessions.first.id;
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: ValueListenableBuilder(
              valueListenable: visible,
              child: TextField(focusNode: focusNode),
              builder: (_, showWall, child) => RemoteScreenWall(
                tabView: child!,
                visible: showWall,
                tiles: [
                  for (final session in sessions)
                    RemoteScreenWallTile(
                      key: ValueKey(session.id),
                      label: session.id,
                      openLabel: 'Open',
                      preview: RemoteScreenWallPreview(ffi: session),
                      onOpen: () {
                        active = session.id;
                        visible.value = false;
                      },
                    ),
                ],
              ),
            ),
          ),
        ),
      );
      await tester.enterText(find.byType(TextField), 'retained');
      expect(focusNode.hasFocus, isTrue);

      visible.value = true;
      await tester.pumpAndSettle();
      expect(focusNode.hasFocus, isFalse);
      expect(find.byType(TextField), findsNothing);
      expect(
        tester
            .widgetList<Texture>(find.byType(Texture))
            .map((widget) => widget.textureId),
        unorderedEquals([100, 101, 102, 103, 104]),
      );
      for (final session in sessions) {
        final tile = find.byKey(ValueKey(session.id));
        expect(find.text(session.id), findsOneWidget);
        expect(tester.getRect(tile).bottom, lessThanOrEqualTo(720));
      }

      final last = sessions.last;
      last.ffiModel.waitForFirstImage.value = true;
      await tester.pump();
      expect(find.byType(Texture), findsNWidgets(4));
      last.ffiModel.waitForFirstImage.value = false;
      last.textureModel.setRgbaTextureId(display: 0, id: 220);
      await tester.pump();
      expect(
        tester
            .widgetList<Texture>(find.byType(Texture))
            .map((widget) => widget.textureId),
        unorderedEquals([100, 101, 102, 103, 220]),
      );

      await tester.tap(find.byKey(ValueKey(last.id)));
      await tester.pumpAndSettle();
      expect(active, last.id);
      expect(find.text('retained'), findsOneWidget);
      expect(find.byType(Texture), findsNothing);
    },
  );

  testWidgets(
    'only the controlled screen receives input and switching releases its buttons',
    (tester) async {
      final first = _Session('First', 111);
      final second = _Session('Second', 222);
      final controlled = ValueNotifier<_Session?>(null);
      final connected = ValueNotifier([first, second]);
      final opened = <String>[];
      addTearDown(() {
        controlled.dispose();
        connected.dispose();
        CurrentDisplayState.delete(first.id);
        CurrentDisplayState.delete(second.id);
      });
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: ListenableBuilder(
              listenable: Listenable.merge([controlled, connected]),
              builder: (_, _) => RemoteScreenWall(
                visible: true,
                tabView: const SizedBox(),
                tiles: [
                  for (final session in connected.value)
                    RemoteScreenWallTile(
                      key: ValueKey(session.id),
                      label: session.id,
                      openLabel: 'Open ${session.id}',
                      controlLabel: controlled.value == session
                          ? 'Stop ${session.id}'
                          : 'Control ${session.id}',
                      controlling: controlled.value == session,
                      onControl: () => controlled.value =
                          controlled.value == session ? null : session,
                      onOpen: () => opened.add(session.id),
                      preview: RemoteScreenWallPreview(
                        ffi: session,
                        acceptsInput: controlled.value == session
                            ? () => controlled.value == session
                            : null,
                      ),
                    ),
                ],
              ),
            ),
          ),
        ),
      );

      Finder texture(int id) => find.byWidgetPredicate(
        (widget) => widget is Texture && widget.textureId == id,
      );
      final firstCenter = tester.getCenter(texture(111));
      final secondCenter = tester.getCenter(texture(222));
      await tester.tapAt(secondCenter);
      expect(opened, ['Second']);
      expect(second.inputModel.pointerEvents, isEmpty);

      await tester.tap(find.byTooltip('Control First'));
      await tester.pumpAndSettle();
      final aboveImage = Offset(
        firstCenter.dx,
        tester.getTopLeft(texture(111)).dy - 10,
      );
      await tester.tapAt(aboveImage, kind: PointerDeviceKind.mouse);
      expect(first.inputModel.pointerEvents, isEmpty);

      final drag = await tester.createGesture(kind: PointerDeviceKind.mouse);
      await drag.down(firstCenter);
      await tester.pump();
      expect(first.inputModel.focused, isTrue);
      expect(first.inputModel.pointerEvents.single.type, kMouseEventTypeDown);
      expect(first.inputModel.pointerEvents.single.button, MouseButtons.left);
      expect(
        (first.inputModel.pointerEvents.single.position! -
                const Offset(960, 540))
            .distance,
        lessThan(0.01),
      );
      await drag.moveBy(const Offset(10, 4));
      expect(
        first.inputModel.pointerEvents.last.position!.dx,
        greaterThan(960),
      );
      await tester.sendKeyEvent(LogicalKeyboardKey.keyA);
      expect(first.inputModel.keys, isNotEmpty);
      expect(second.inputModel.keys, isEmpty);

      controlled.value = second;
      await tester.pumpAndSettle();
      expect(first.inputModel.focused, isFalse);
      expect(first.inputModel.pointerEvents.last, (
        type: kMouseEventTypeUp,
        position: null,
        button: MouseButtons.left,
        scroll: null,
      ));
      await drag.up();
      expect(
        first.inputModel.pointerEvents.where(
          (event) => event.type == kMouseEventTypeUp,
        ),
        hasLength(1),
      );
      expect(second.inputModel.pointerEvents, isEmpty);

      final right = await tester.createGesture(
        kind: PointerDeviceKind.mouse,
        buttons: kSecondaryMouseButton,
      );
      await right.down(secondCenter);
      await tester.pump();
      expect(second.inputModel.sideButtonsTargeted, isTrue);
      await right.moveTo(aboveImage);
      await right.up();
      expect(second.inputModel.sideButtonsTargeted, isFalse);
      expect(second.inputModel.pointerEvents.first.button, MouseButtons.right);
      expect(second.inputModel.pointerEvents.last, (
        type: kMouseEventTypeUp,
        position: null,
        button: MouseButtons.right,
        scroll: null,
      ));
      await tester.sendKeyEvent(LogicalKeyboardKey.keyB);
      expect(second.inputModel.keys, contains(LogicalKeyboardKey.keyB));
      expect(first.inputModel.keys, isNot(contains(LogicalKeyboardKey.keyB)));

      tester.binding.handlePointerEvent(
        PointerScrollEvent(
          position: secondCenter,
          scrollDelta: const Offset(0, 30),
        ),
      );
      expect(second.inputModel.pointerEvents.last.scroll, const Offset(0, -1));

      final repositioned = await tester.createGesture(
        kind: PointerDeviceKind.mouse,
      );
      await repositioned.down(secondCenter);
      final eventsBeforeRemovingFirst = second.inputModel.pointerEvents.length;
      connected.value = [second];
      first.inputModel.setDesktopSystemKeyTarget(false);
      await tester.pumpAndSettle();
      expect(second.inputModel.focused, isTrue);
      expect(first.inputModel.systemKeyChanges, [false, true]);
      expect(second.inputModel.systemKeyChanges, [false]);
      expect(
        second.inputModel.pointerEvents,
        hasLength(eventsBeforeRemovingFirst),
      );
      await tester.sendKeyEvent(LogicalKeyboardKey.keyD);
      expect(second.inputModel.keys, contains(LogicalKeyboardKey.keyD));
      expect(first.inputModel.keys, isNot(contains(LogicalKeyboardKey.keyD)));
      final movedCenter = tester.getCenter(texture(222));
      expect(movedCenter, isNot(secondCenter));
      await repositioned.moveTo(movedCenter);
      await repositioned.up();
      final upAfterMove = second.inputModel.pointerEvents.last;
      expect(upAfterMove.type, kMouseEventTypeUp);
      expect(upAfterMove.position, isNotNull);
      expect(
        (upAfterMove.position! - const Offset(960, 540)).distance,
        lessThan(0.01),
      );

      final replacement = _Session(first.id, 333);
      connected.value = [replacement, second];
      await tester.pumpAndSettle();
      expect(texture(333), findsOneWidget);
      expect(texture(111), findsNothing);
      expect(second.inputModel.focused, isTrue);
      await tester.sendKeyEvent(LogicalKeyboardKey.keyE);
      expect(second.inputModel.keys, contains(LogicalKeyboardKey.keyE));
      expect(replacement.inputModel.keys, isEmpty);

      final held = await tester.createGesture(kind: PointerDeviceKind.mouse);
      await held.down(tester.getCenter(texture(222)));
      for (final listener in DesktopMultiWindow.listeners) {
        listener.onWindowBlur();
      }
      await tester.pump();
      expect(second.inputModel.focused, isFalse);
      expect(second.inputModel.systemKeyChanges, [false, true]);
      expect(second.inputModel.pointerEvents.last, (
        type: kMouseEventTypeUp,
        position: null,
        button: MouseButtons.left,
        scroll: null,
      ));
      await held.up();
      await tester.sendKeyEvent(LogicalKeyboardKey.keyC);
      expect(second.inputModel.keys, isNot(contains(LogicalKeyboardKey.keyC)));

      await tester.tap(find.byTooltip('Stop Second'));
      await tester.pumpAndSettle();
      expect(second.inputModel.focused, isFalse);
      expect(opened, ['Second']);
    },
  );

  testWidgets('screen wall input follows the current session permission', (
    tester,
  ) async {
    const id = 'Reconnected screen';
    final previous = _Session(id, 111);
    final active = _Session(id, 222);
    KeyboardEnabledState.init(id);
    addTearDown(() {
      CurrentDisplayState.delete(id);
      KeyboardEnabledState.delete(id);
    });

    previous.ffiModel.updatePermission({'keyboard': 'false'}, id);
    expect(KeyboardEnabledState.find(id).value, isFalse);
    expect(RemoteScreenWallPreview.canControl(previous), isFalse);
    expect(RemoteScreenWallPreview.canControl(active), isTrue);

    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: Obx(() {
            final canControl = RemoteScreenWallPreview.canControl(active);
            return RemoteScreenWallPreview(
              ffi: active,
              acceptsInput: canControl
                  ? () => RemoteScreenWallPreview.canControl(active)
                  : null,
            );
          }),
        ),
      ),
    );
    final point = tester.getCenter(find.byType(Texture));
    final drag = await tester.createGesture(kind: PointerDeviceKind.mouse);
    await drag.down(point);
    await tester.pump();
    expect(active.inputModel.focused, isTrue);
    expect(active.inputModel.pointerEvents.single.type, kMouseEventTypeDown);

    active.ffiModel.updatePermission({'keyboard': 'false'}, id);
    previous.ffiModel.updatePermission({'keyboard': 'true'}, id);
    expect(KeyboardEnabledState.find(id).value, isTrue);
    await tester.pump();
    expect(RemoteScreenWallPreview.canControl(active), isFalse);
    expect(active.inputModel.focused, isFalse);
    expect(active.inputModel.pointerEvents.last.type, kMouseEventTypeUp);
    await drag.up();
    await tester.sendKeyEvent(LogicalKeyboardKey.keyA);
    expect(active.inputModel.keys, isEmpty);
    expect(previous.inputModel.pointerEvents, isEmpty);

    active.ffiModel.updatePermission({'keyboard': 'true'}, id);
    previous.ffiModel.updatePermission({'keyboard': 'false'}, id);
    await tester.pump();
    expect(RemoteScreenWallPreview.canControl(active), isTrue);
    expect(active.inputModel.focused, isFalse);
    await tester.tapAt(point, kind: PointerDeviceKind.mouse);
    await tester.pump();
    await tester.sendKeyEvent(LogicalKeyboardKey.keyB);
    expect(active.inputModel.keys, contains(LogicalKeyboardKey.keyB));
    expect(previous.inputModel.keys, isEmpty);
  });

  testWidgets('screen wall waits for a new frame after disconnect', (
    tester,
  ) async {
    final session = _Session('Reconnecting peer', 111);
    addTearDown(() => CurrentDisplayState.delete(session.id));
    final model = session.ffiModel;
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: RemoteScreenWallPreview(
            ffi: session,
            acceptsInput: () => RemoteScreenWallPreview.canControl(session),
          ),
        ),
      ),
    );
    final picture = find.byType(Texture);
    final point = tester.getCenter(picture);
    final drag = await tester.createGesture(kind: PointerDeviceKind.mouse);
    await drag.down(point);
    await tester.pump();
    expect(session.inputModel.focused, isTrue);
    expect(session.inputModel.pointerEvents.single.type, kMouseEventTypeDown);

    await model.startEventListener(session.sessionId, session.id)({
      'name': 'msgbox',
      'type': 'error',
      'title': 'Connection Error',
      'text': 'Reset by the peer',
      'link': '',
      'hasRetry': 'true',
    });
    await tester.pump();
    expect(picture, findsNothing);
    expect(RemoteScreenWallPreview.canControl(session), isFalse);
    expect(session.inputModel.focused, isFalse);
    expect(session.inputModel.pointerEvents.last.type, kMouseEventTypeUp);
    await drag.up();
    await tester.sendKeyEvent(LogicalKeyboardKey.keyA);
    expect(session.inputModel.keys, isEmpty);

    const displays = '[{"x":0,"y":0,"width":1920,"height":1080}]';
    model.applyLoginDisplays(displays, session.sessionId, isCache: true);
    model.waitForFirstImage.value = false;
    await tester.pump();
    expect(picture, findsNothing);
    expect(RemoteScreenWallPreview.canControl(session), isFalse);

    model.applyLoginDisplays(displays, session.sessionId, isCache: false);
    await tester.pump();
    expect(picture, findsNothing);
    model.waitForFirstImage.value = false;
    await tester.pump();
    expect(picture, findsOneWidget);
    expect(RemoteScreenWallPreview.canControl(session), isTrue);
    expect(session.inputModel.focused, isFalse);
    await tester.tapAt(point, kind: PointerDeviceKind.mouse);
    await tester.pump();
    await tester.sendKeyEvent(LogicalKeyboardKey.keyB);
    expect(session.inputModel.keys, contains(LogicalKeyboardKey.keyB));
  });

  testWidgets('trackpad scrolling stays with the focused screen wall tile', (
    tester,
  ) async {
    final first = _Session('Trackpad first', 111);
    final second = _Session('Trackpad second', 222);
    final controlled = ValueNotifier(first);
    addTearDown(controlled.dispose);
    addTearDown(() {
      CurrentDisplayState.delete(first.id);
      CurrentDisplayState.delete(second.id);
    });
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: SizedBox(
            width: 460,
            height: 230,
            child: ValueListenableBuilder(
              valueListenable: controlled,
              builder: (_, target, _) => RemoteScreenWall(
                visible: true,
                tabView: const SizedBox(),
                tiles: [
                  for (final session in [first, second])
                    RemoteScreenWallPreview(
                      key: ValueKey(session.id),
                      ffi: session,
                      acceptsInput: session == target
                          ? () => controlled.value == session
                          : null,
                    ),
                  for (int i = 0; i < 6; ++i) const SizedBox(),
                ],
              ),
            ),
          ),
        ),
      ),
    );
    final position = tester
        .state<ScrollableState>(find.byType(Scrollable))
        .position;
    expect(position.maxScrollExtent, greaterThan(60));
    final point = tester.getCenter(find.byType(Texture).first);
    await tester.tapAt(point, kind: PointerDeviceKind.mouse);
    await tester.pump();
    expect(first.inputModel.focused, isTrue);
    first.inputModel.pointerEvents.clear();

    final pan = await tester.createGesture(kind: PointerDeviceKind.trackpad);
    await pan.panZoomStart(point);
    await pan.panZoomUpdate(point, pan: const Offset(0, -80));
    await tester.pump();
    final forwarded = first.inputModel.pointerEvents.single;
    expect(forwarded.type, 'trackpad');
    expect(forwarded.position!.dx, closeTo(960, 0.01));
    expect(forwarded.scroll!.dy, lessThan(0));
    expect(position.pixels, 0);

    controlled.value = second;
    await tester.pump();
    await pan.panZoomUpdate(point, pan: const Offset(0, -160));
    await pan.panZoomEnd();
    await tester.pumpAndSettle();
    expect(first.inputModel.pointerEvents, hasLength(1));
    expect(second.inputModel.pointerEvents, isEmpty);

    final gridPan = await tester.createGesture(kind: PointerDeviceKind.trackpad);
    await gridPan.panZoomStart(point);
    await gridPan.panZoomUpdate(point, pan: const Offset(0, -100));
    await gridPan.panZoomEnd();
    await tester.pumpAndSettle();
    expect(position.pixels, greaterThan(0));
    expect(second.inputModel.pointerEvents, isEmpty);
  });

  test('legacy texture notifications use the session display selection', () {
    final session = _Session('Legacy shared peer', 111);
    addTearDown(() => CurrentDisplayState.delete(session.id));
    session.ffiModel.pi.currentDisplay = 1;
    session.textureModel.setRgbaTextureId(display: 1, id: 222);
    session.textureModel.setGpuTextureId(display: 1, id: 223);
    session.textureModel.setTextureType(display: 0, gpuTexture: true);
    expect(session.textureModel.getTextureId(1).value, 223);
  });

  testWidgets('the preview and input use the display selected by this session', (
    tester,
  ) async {
    final session = _Session('Shared peer', 111);
    addTearDown(() => CurrentDisplayState.delete(session.id));
    session.ffiModel.pi.displays.add(
      Display()
        ..x = 1920
        ..width = 1280
        ..height = 720,
    );
    session.textureModel.setRgbaTextureId(display: 1, id: 222);
    // A replacement page can update the shared peer state independently.
    session.ffiModel.pi.currentDisplay = 1;
    expect(CurrentDisplayState.find(session.id).value, 0);

    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: RemoteScreenWallPreview(ffi: session, acceptsInput: () => true),
        ),
      ),
    );
    final preview = find.byType(Texture);
    expect(tester.widget<Texture>(preview).textureId, 222);
    final drag = await tester.createGesture(kind: PointerDeviceKind.mouse);
    await drag.down(tester.getCenter(preview));
    final event = session.inputModel.pointerEvents.single;
    expect(event.position!.dx, closeTo(2560, 0.01));
    expect(event.position!.dy, closeTo(360, 0.01));

    session.ffiModel.pi.currentDisplay = 0;
    await tester.pump();
    expect(tester.widget<Texture>(preview).textureId, 111);
    expect(session.inputModel.pointerEvents.last, (
      type: kMouseEventTypeUp,
      position: null,
      button: MouseButtons.left,
      scroll: null,
    ));
    await drag.up();
    expect(session.inputModel.pointerEvents, hasLength(2));
  });

  testWidgets('a tile releases input when its picture is lost', (tester) async {
    final controlled = _Session('Controlled', 111);
    final other = _Session('Other', 222);
    addTearDown(() {
      CurrentDisplayState.delete(controlled.id);
      CurrentDisplayState.delete(other.id);
    });

    Finder texture(int id) => find.byWidgetPredicate(
      (widget) => widget is Texture && widget.textureId == id,
    );
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: RemoteScreenWall(
            visible: true,
            tabView: const SizedBox(),
            tiles: [
              RemoteScreenWallPreview(
                ffi: controlled,
                acceptsInput: () => true,
              ),
              RemoteScreenWallPreview(ffi: other),
            ],
          ),
        ),
      ),
    );

    final gesture = await tester.createGesture(kind: PointerDeviceKind.mouse);
    await gesture.down(tester.getCenter(texture(111)));
    await tester.pump();
    expect(controlled.inputModel.focused, isTrue);
    expect(controlled.inputModel.pointerEvents.last.type, kMouseEventTypeDown);

    controlled.textureModel.setRgbaTextureId(display: 0, id: -1);
    await tester.pumpAndSettle();
    expect(texture(111), findsNothing);
    expect(texture(222), findsOneWidget);
    expect(controlled.inputModel.focused, isFalse);
    expect(controlled.inputModel.pointerEvents.last, (
      type: kMouseEventTypeUp,
      position: null,
      button: MouseButtons.left,
      scroll: null,
    ));
    await gesture.up();
    await tester.sendKeyEvent(LogicalKeyboardKey.keyA);
    expect(controlled.inputModel.keys, isEmpty);
    expect(other.inputModel.keys, isEmpty);

    controlled.textureModel.setRgbaTextureId(display: 0, id: 333);
    await tester.pumpAndSettle();
    await tester.sendKeyEvent(LogicalKeyboardKey.keyB);
    expect(controlled.inputModel.keys, isEmpty);
    await tester.tapAt(
      tester.getCenter(texture(333)),
      kind: PointerDeviceKind.mouse,
    );
    await tester.pump();
    await tester.sendKeyEvent(LogicalKeyboardKey.keyC);
    expect(controlled.inputModel.keys, contains(LogicalKeyboardKey.keyC));
    expect(other.inputModel.keys, isEmpty);
  });

  testWidgets(
    'display loss retires stale wall textures for only that session',
    (tester) async {
      final reconnecting = _Session('Missing displays', 111);
      final others = [
        for (var index = 0; index < 4; index++)
          _Session('Still connected $index', 222 + index),
      ];
      addTearDown(() {
        CurrentDisplayState.delete(reconnecting.id);
        for (final session in others) {
          CurrentDisplayState.delete(session.id);
        }
      });
      final displays = reconnecting.ffiModel.pi.displays;
      final display = displays.single;
      reconnecting.ffiModel.pi.currentDisplay = kAllDisplayValue;
      final oldTexture = reconnecting.textureModel.getTextureId(0);

      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: RemoteScreenWall(
              visible: true,
              tabView: const SizedBox(),
              tiles: [
                RemoteScreenWallPreview(ffi: reconnecting),
                for (final session in others)
                  RemoteScreenWallPreview(ffi: session),
              ],
            ),
          ),
        ),
      );
      Finder texture(int id) => find.byWidgetPredicate(
        (widget) => widget is Texture && widget.textureId == id,
      );
      void expectOtherPictures() {
        for (var index = 0; index < others.length; index++) {
          expect(texture(222 + index), findsOneWidget);
        }
      }

      expect(texture(111), findsOneWidget);
      expectOtherPictures();

      displays.clear();
      reconnecting.textureModel.updateCurrentDisplay(kAllDisplayValue);
      await tester.pump();
      expect(texture(111), findsNothing);
      expectOtherPictures();

      displays.add(display);
      await tester.pump();
      expect(texture(111), findsNothing);
      expect(oldTexture.value, -1);
      expectOtherPictures();

      reconnecting.textureModel.setRgbaTextureId(display: 0, id: 333);
      await tester.pump();
      expect(texture(333), findsOneWidget);
      expectOtherPictures();
    },
  );

  testWidgets('a drag ends when one monitor of a tile loses its picture', (
    tester,
  ) async {
    final session = _Session('Multiple displays', 111);
    addTearDown(() => CurrentDisplayState.delete(session.id));
    session.ffiModel.pi.displays.add(
      Display()
        ..x = 1920
        ..width = 1920
        ..height = 1080,
    );
    session.ffiModel.pi.currentDisplay = kAllDisplayValue;
    CurrentDisplayState.find(session.id).value = kAllDisplayValue;
    session.textureModel.setRgbaTextureId(display: 1, id: 222);

    Finder texture(int id) => find.byWidgetPredicate(
      (widget) => widget is Texture && widget.textureId == id,
    );
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: RemoteScreenWallPreview(ffi: session, acceptsInput: () => true),
        ),
      ),
    );

    final drag = await tester.createGesture(kind: PointerDeviceKind.mouse);
    await drag.down(tester.getCenter(texture(222)));
    await tester.pump();
    expect(session.inputModel.focused, isTrue);
    expect(session.inputModel.pointerEvents.single.type, kMouseEventTypeDown);
    expect(
      session.inputModel.pointerEvents.single.position!.dx,
      closeTo(2880, 0.01),
    );

    session.textureModel.setRgbaTextureId(display: 1, id: 333);
    await tester.pump();
    expect(texture(333), findsOneWidget);
    expect(session.inputModel.pointerEvents, hasLength(1));
    expect(session.inputModel.sideButtonsTargeted, isTrue);

    session.textureModel.setRgbaTextureId(display: 1, id: -1);
    await tester.pump();
    expect(texture(111), findsOneWidget);
    expect(texture(333), findsNothing);
    expect(session.inputModel.pointerEvents.last, (
      type: kMouseEventTypeUp,
      position: null,
      button: MouseButtons.left,
      scroll: null,
    ));
    expect(session.inputModel.sideButtonsTargeted, isFalse);

    await drag.moveTo(tester.getCenter(texture(111)));
    await drag.up();
    expect(session.inputModel.pointerEvents, hasLength(2));
    await tester.sendKeyEvent(LogicalKeyboardKey.keyA);
    expect(session.inputModel.keys, contains(LogicalKeyboardKey.keyA));

    await tester.tapAt(
      tester.getCenter(texture(111)),
      kind: PointerDeviceKind.mouse,
    );
    expect(session.inputModel.pointerEvents, hasLength(4));
    expect(
      session.inputModel.pointerEvents.last.position!.dx,
      closeTo(960, 0.01),
    );
  });

  testWidgets('only the pointer that started a wall drag can end it', (
    tester,
  ) async {
    final session = _Session('Wall pointer ownership', 111);
    addTearDown(() => CurrentDisplayState.delete(session.id));
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: RemoteScreenWallPreview(ffi: session, acceptsInput: () => true),
        ),
      ),
    );

    final center = tester.getCenter(find.byType(Texture));
    final drag = await tester.createGesture(kind: PointerDeviceKind.mouse);
    await drag.down(center);
    await tester.pump();
    expect(session.inputModel.focused, isTrue);
    expect(session.inputModel.pointerEvents.single.type, kMouseEventTypeDown);

    final touch = await tester.startGesture(center);
    await touch.cancel();
    await tester.pump();
    expect(session.inputModel.focused, isTrue);
    expect(session.inputModel.pointerEvents, hasLength(1));

    final otherMouse = TestGesture(
      dispatcher: tester.sendEventToBinding,
      pointer: tester.nextPointer,
      kind: PointerDeviceKind.mouse,
      device: 2,
    );
    await otherMouse.addPointer(location: center);
    await otherMouse.moveBy(const Offset(20, 0));
    await otherMouse.down(center);
    await otherMouse.up();
    await otherMouse.removePointer();
    expect(session.inputModel.pointerEvents, hasLength(1));
    expect(session.inputModel.sideButtonsTargeted, isTrue);

    await drag.moveBy(const Offset(25, 0));
    expect(session.inputModel.pointerEvents.last.type, isEmpty);
    await drag.cancel();
    await tester.pump();
    expect(session.inputModel.pointerEvents.last, (
      type: kMouseEventTypeUp,
      position: null,
      button: MouseButtons.left,
      scroll: null,
    ));
    expect(session.inputModel.pointerEvents, hasLength(3));
    expect(session.inputModel.focused, isFalse);
  });

  testWidgets(
    'another mouse wheel or trackpad cannot move an active wall drag',
    (tester) async {
      final session = _Session('Wall drag scroll ownership', 111);
      addTearDown(() => CurrentDisplayState.delete(session.id));
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: RemoteScreenWallPreview(
              ffi: session,
              acceptsInput: () => true,
            ),
          ),
        ),
      );

      final center = tester.getCenter(find.byType(Texture));
      const dragDevice = 3;
      const otherDevice = 4;
      final events = session.inputModel.pointerEvents;
      await tester.tapAt(center, kind: PointerDeviceKind.mouse);
      await tester.pump();
      events.clear();

      final drag = TestGesture(
        dispatcher: tester.sendEventToBinding,
        pointer: tester.nextPointer,
        kind: PointerDeviceKind.mouse,
        device: dragDevice,
      );
      final pan = TestGesture(
        dispatcher: tester.sendEventToBinding,
        pointer: tester.nextPointer + 1,
        kind: PointerDeviceKind.trackpad,
        device: otherDevice + 1,
      );
      await pan.panZoomStart(center);
      await drag.down(center);
      await tester.pump();
      expect(events.single.type, kMouseEventTypeDown);

      Future<void> wheel(int device) => tester.sendEventToBinding(
        PointerScrollEvent(
          kind: PointerDeviceKind.mouse,
          device: device,
          position: center + const Offset(30, 0),
          scrollDelta: const Offset(0, 80),
        ),
      );
      await wheel(otherDevice);
      await pan.panZoomUpdate(center, pan: const Offset(0, -80));
      await pan.panZoomEnd();
      await pan.panZoomStart(center);
      await pan.panZoomUpdate(center, pan: const Offset(0, -80));
      await pan.panZoomEnd();
      expect(events.map((event) => event.type), [kMouseEventTypeDown]);

      await wheel(dragDevice);
      await drag.moveBy(const Offset(20, 0));
      await drag.up();
      await wheel(otherDevice);
      expect(events.map((event) => event.type), [
        kMouseEventTypeDown,
        'wheel',
        '',
        kMouseEventTypeUp,
        'wheel',
      ]);
    },
  );

  for (final change in ['monitor replacement', 'orientation change']) {
    testWidgets('a drag ends after $change at the same bounds', (tester) async {
      final session = _Session('Wall input $change', 111);
      addTearDown(() => CurrentDisplayState.delete(session.id));
      session.ffiModel.pi.displays[0].name = 'First monitor';
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: RemoteScreenWallPreview(
              ffi: session,
              acceptsInput: () => true,
            ),
          ),
        ),
      );

      final texture = find.byType(Texture);
      final bounds = tester.getRect(texture);
      final oldDrag = await tester.createGesture(kind: PointerDeviceKind.mouse);
      await oldDrag.down(bounds.center);
      await tester.pump();
      expect(session.inputModel.focused, isTrue);
      expect(session.inputModel.pointerEvents.single.type, kMouseEventTypeDown);

      if (change == 'monitor replacement') {
        session.ffiModel.pi.displays[0] = Display()
          ..name = 'Replacement monitor'
          ..width = 1920
          ..height = 1080;
      } else {
        session.ffiModel.panelRotation.value = 180;
      }
      await tester.pump();
      expect(tester.getRect(texture), bounds);
      expect(tester.widget<Texture>(texture).textureId, 111);
      expect(session.inputModel.pointerEvents.last, (
        type: kMouseEventTypeUp,
        position: null,
        button: MouseButtons.left,
        scroll: null,
      ));
      expect(session.inputModel.focused, isTrue);

      await oldDrag.moveBy(const Offset(10, 0));
      await oldDrag.up();
      expect(session.inputModel.pointerEvents, hasLength(2));
      await tester.tapAt(bounds.center, kind: PointerDeviceKind.mouse);
      expect(session.inputModel.pointerEvents, hasLength(4));
      await tester.sendKeyEvent(LogicalKeyboardKey.keyA);
      expect(session.inputModel.keys, contains(LogicalKeyboardKey.keyA));
    });
  }
}
