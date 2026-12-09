// Exercise the raw-key compatibility path alongside the current Flutter API.
// ignore_for_file: deprecated_member_use

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart' show isDesktop;
import 'package:flutter_hbb/common/widgets/remote_input.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/models/input_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/relative_mouse_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';
import 'package:uuid/uuid.dart';

class _Session extends Fake implements FFI {
  @override
  final sessionId = const Uuid().v4obj();

  @override
  final connType = ConnType.viewCamera;

  @override
  String get id => '';
}

class _RecordingInputModel extends InputModel {
  _RecordingInputModel(FFI parent, this.peerPlatform)
    : super(WeakReference(parent));

  @override
  final String peerPlatform;

  @override
  bool get isFlutterInputSource => flutterInputSource;

  bool flutterInputSource = true;

  @override
  bool get isViewOnly => false;

  @override
  bool get isViewCamera => false;

  @override
  bool get keyboardPerm => true;

  final events = <(bool, bool)>[];
  final rawRoutes = <String>[];

  @override
  void inputKey(String name, {bool? down, bool? press}) {
    rawRoutes.add('legacy');
    events.add((down ?? false, press ?? false));
  }

  @override
  void newKeyboardMode(
    String character,
    int usbHid,
    bool down,
    bool iosCapsLock,
  ) {
    events.add((down, false));
  }

  @override
  void inputRawKey(
    String name,
    int platformCode,
    int positionCode,
    bool down,
    bool iosCapsLock,
  ) {
    rawRoutes.add('mapped');
    events.add((down, false));
  }
}

class _WallRecordingInputModel extends _RecordingInputModel {
  _WallRecordingInputModel(FFI parent) : super(parent, kPeerPlatformWindows);

  @override
  void enterOrLeave(bool enter, {bool releaseImmediately = false}) {
    if (!enter) releaseFlutterKeys();
  }

  @override
  void setSystemKeyPropagationStopped(bool stopped) {}
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test(
    'relative mouse exit consumes only the shortcut key until it is released',
    () {
      final enabled = true.obs;
      final mouse = RelativeMouseModel(
        sessionId: const Uuid().v4obj(),
        enabled: enabled,
        keyboardPerm: () => true,
        isViewCamera: () => false,
        peerVersion: () => '2.0.0',
        peerPlatform: () => kPeerPlatformWindows,
        modify: (message) => message,
        getPointerInsideImage: () => false,
        setPointerInsideImage: (_) {},
        rotateDelta: (delta) => delta,
      );
      addTearDown(mouse.dispose);
      final physical = isMacOS
          ? PhysicalKeyboardKey.keyG
          : PhysicalKeyboardKey.altLeft;
      final logical = isMacOS
          ? LogicalKeyboardKey.keyG
          : LogicalKeyboardKey.altLeft;
      bool send(KeyEvent event) => mouse.handleKeyEvent(
        event,
        ctrlPressed: !isMacOS,
        shiftPressed: false,
        altPressed: false,
        commandPressed: isMacOS,
      );

      final down = KeyDownEvent(
        physicalKey: physical,
        logicalKey: logical,
        timeStamp: Duration.zero,
      );
      expect(send(down), isTrue);
      expect(enabled.value, isFalse);
      expect(
        send(
          const KeyUpEvent(
            physicalKey: PhysicalKeyboardKey.shiftLeft,
            logicalKey: LogicalKeyboardKey.shiftLeft,
            timeStamp: Duration.zero,
          ),
        ),
        isFalse,
      );
      expect(
        send(
          KeyRepeatEvent(
            physicalKey: physical,
            logicalKey: logical,
            timeStamp: Duration.zero,
          ),
        ),
        isTrue,
      );
      expect(
        send(
          KeyUpEvent(
            physicalKey: physical,
            logicalKey: logical,
            timeStamp: Duration.zero,
          ),
        ),
        isTrue,
      );
      expect(send(down), isFalse);

      enabled.value = true;
      expect(send(down), isTrue);
      expect(send(down), isFalse);
    },
    skip: !isDesktop,
  );

  test(
    'a held raw key keeps its route after the keyboard mode changes',
    () {
      final session = _Session();
      final input = _RecordingInputModel(session, kPeerPlatformMacOS)
        ..keyboardMode = kKeyLegacyMode;
      addTearDown(input.disposeRelativeMouseMode);
      const data = RawKeyEventDataMacOs(keyCode: 125);

      input.handleRawKeyEvent(const RawKeyDownEvent(data: data));
      input.keyboardMode = kKeyMapMode;
      input.handleRawKeyEvent(const RawKeyDownEvent(data: data, repeat: true));
      input.handleRawKeyEvent(const RawKeyUpEvent(data: data));
      expect(input.events, [(true, false), (true, false), (false, false)]);
      expect(input.rawRoutes, ['legacy', 'legacy', 'legacy']);

      input.handleRawKeyEvent(const RawKeyDownEvent(data: data));
      input.handleRawKeyEvent(const RawKeyUpEvent(data: data));
      expect(input.rawRoutes.skip(3), ['mapped', 'mapped']);
    },
    skip: !isDesktop,
  );

  test(
    'raw repeat keeps focus-released modifiers off until a new key down',
    () {
      final ffi = _Session();
      final input = _RecordingInputModel(ffi, kPeerPlatformMacOS);
      addTearDown(input.disposeRelativeMouseMode);

      final modifiers = [
        (
          (50, 0xffe1),
          (62, 0xffe2),
          GtkKeyHelper.modifierShift,
          () => input.shift,
        ),
        (
          (37, 0xffe3),
          (105, 0xffe4),
          GtkKeyHelper.modifierControl,
          () => input.ctrl,
        ),
        (
          (64, 0xffe9),
          (108, 0xffea),
          GtkKeyHelper.modifierMod1,
          () => input.alt,
        ),
        (
          (133, 0xffeb),
          (134, 0xffec),
          GtkKeyHelper.modifierMeta,
          () => input.command,
        ),
      ];
      void raw(
        (int, int) code,
        int flags, {
        bool down = true,
        bool repeat = false,
      }) {
        final data = RawKeyEventDataLinux(
          keyHelper: GtkKeyHelper(),
          scanCode: code.$1,
          keyCode: code.$2,
          modifiers: flags,
          isDown: down,
        );
        input.handleRawKeyEvent(
          down
              ? RawKeyDownEvent(data: data, repeat: repeat)
              : RawKeyUpEvent(data: data),
        );
      }

      const arrow = (116, 0xff54);
      for (final (left, right, flags, held) in modifiers) {
        raw(left, flags);
        input.onWindowBlur();
        expect(held(), isFalse);

        input.events.clear();
        raw(arrow, flags);
        raw(arrow, flags, repeat: true);
        expect(input.events, [(true, false), (true, false)]);
        expect(held(), isFalse, reason: 'released key code $left');
        raw(arrow, flags, down: false);

        raw(right, flags);
        expect(held(), isTrue, reason: 'new key down for $right');
        raw(right, flags, down: false);
        raw(arrow, flags);
        expect(held(), isFalse, reason: 'only local key $left is still held');
        raw(arrow, flags, down: false);
        raw(left, 0, down: false);

        raw(left, flags);
        expect(held(), isTrue, reason: 'new key down for $left');
        raw(left, 0, down: false);
      }
    },
  );

  for (final raw in [false, true]) {
    test(
      '${raw ? 'raw' : 'Flutter'} input retains the other modifier during repeats',
      () {
        final ffi = _Session();
        final input = _RecordingInputModel(ffi, kPeerPlatformMacOS);
        addTearDown(input.disposeRelativeMouseMode);

        final modifierPairs = [
          (56, 60, RawKeyEventDataMacOs.modifierShift, () => input.shift),
          (59, 62, RawKeyEventDataMacOs.modifierControl, () => input.ctrl),
          (58, 61, RawKeyEventDataMacOs.modifierOption, () => input.alt),
          if (raw || isMacOS)
            (55, 54, RawKeyEventDataMacOs.modifierCommand, () => input.command),
        ];
        void sendKey(
          int code,
          int flags, {
          bool down = true,
          bool repeat = false,
        }) {
          final data = RawKeyEventDataMacOs(keyCode: code, modifiers: flags);
          if (raw) {
            input.handleRawKeyEvent(
              down
                  ? RawKeyDownEvent(data: data, repeat: repeat)
                  : RawKeyUpEvent(data: data),
            );
          } else if (repeat) {
            input.handleKeyEvent(
              KeyRepeatEvent(
                physicalKey: data.physicalKey,
                logicalKey: data.logicalKey,
                timeStamp: const Duration(milliseconds: 500),
              ),
            );
          } else {
            input.handleKeyEvent(
              down
                  ? KeyDownEvent(
                      physicalKey: data.physicalKey,
                      logicalKey: data.logicalKey,
                      timeStamp: Duration.zero,
                    )
                  : KeyUpEvent(
                      physicalKey: data.physicalKey,
                      logicalKey: data.logicalKey,
                      timeStamp: Duration.zero,
                    ),
            );
          }
        }

        const arrowDown = 125;
        for (final (left, right, flags, modifierHeld) in modifierPairs) {
          sendKey(left, flags);
          sendKey(right, flags);
          expect(modifierHeld(), isTrue, reason: 'key code $right');
          sendKey(arrowDown, flags);
          sendKey(left, flags, down: false);
          expect(modifierHeld(), isTrue, reason: 'key code $right');

          final beforeRepeat = input.events.length;
          sendKey(arrowDown, flags, repeat: true);
          expect(input.events.sublist(beforeRepeat), [(true, false)]);
          expect(modifierHeld(), isTrue, reason: 'key code $right');

          sendKey(right, 0, down: false);
          expect(modifierHeld(), isFalse, reason: 'key code $right');
          sendKey(arrowDown, 0, down: false);
        }
      },
    );

    test('${raw ? 'raw' : 'Flutter'} input releases a held key on blur', () {
      final ffi = _Session();
      final input = _RecordingInputModel(ffi, kPeerPlatformMacOS);
      addTearDown(input.disposeRelativeMouseMode);
      const key = PhysicalKeyboardKey.arrowDown;
      const logical = LogicalKeyboardKey.arrowDown;
      const data = RawKeyEventDataMacOs(keyCode: 125);
      void down() => raw
          ? input.handleRawKeyEvent(const RawKeyDownEvent(data: data))
          : input.handleKeyEvent(
              const KeyDownEvent(
                physicalKey: key,
                logicalKey: logical,
                timeStamp: Duration.zero,
              ),
            );
      void repeat() => raw
          ? input.handleRawKeyEvent(
              const RawKeyDownEvent(data: data, repeat: true),
            )
          : input.handleKeyEvent(
              const KeyRepeatEvent(
                physicalKey: key,
                logicalKey: logical,
                timeStamp: Duration(seconds: 1),
              ),
            );
      void up() => raw
          ? input.handleRawKeyEvent(const RawKeyUpEvent(data: data))
          : input.handleKeyEvent(
              const KeyUpEvent(
                physicalKey: key,
                logicalKey: logical,
                timeStamp: Duration(seconds: 2),
              ),
            );

      down();
      repeat();
      input.onWindowBlur();
      input.onWindowBlur();
      if (!raw) {
        input.handleKeyEvent(
          const KeyDownEvent(
            physicalKey: key,
            logicalKey: logical,
            timeStamp: Duration(seconds: 1),
            synthesized: true,
          ),
        );
      }
      repeat();
      up();
      expect(input.events, [(true, false), (true, false), (false, false)]);

      input.events.clear();
      down();
      up();
      expect(input.events, [(true, false), (false, false)]);
    });
  }

  for (final raw in [false, true]) {
    test(
      '${raw ? 'raw' : 'Flutter'} key-up survives an input source change',
      () {
        final ffi = _Session();
        final input = _RecordingInputModel(ffi, kPeerPlatformMacOS);
        addTearDown(input.disposeRelativeMouseMode);

        if (raw) {
          const data = RawKeyEventDataMacOs(keyCode: 125);
          input.handleRawKeyEvent(const RawKeyDownEvent(data: data));
          input.handleRawKeyEvent(
            const RawKeyDownEvent(data: data, repeat: true),
          );
          input.flutterInputSource = false;
          input.handleRawKeyEvent(const RawKeyUpEvent(data: data));
        } else {
          const key = PhysicalKeyboardKey.arrowDown;
          const logical = LogicalKeyboardKey.arrowDown;
          input.handleKeyEvent(
            const KeyDownEvent(
              physicalKey: key,
              logicalKey: logical,
              timeStamp: Duration.zero,
            ),
          );
          input.handleKeyEvent(
            const KeyRepeatEvent(
              physicalKey: key,
              logicalKey: logical,
              timeStamp: Duration(milliseconds: 800),
            ),
          );
          input.flutterInputSource = false;
          input.handleKeyEvent(
            const KeyUpEvent(
              physicalKey: key,
              logicalKey: logical,
              timeStamp: Duration(milliseconds: 850),
            ),
          );
        }

        expect(input.events, [(true, false), (true, false), (false, false)]);
        input.releaseFlutterKeys();
        expect(input.events.length, 3);
      },
      skip: !isDesktop,
    );
  }

  testWidgets('moving focus out of the remote view releases held keys', (
    tester,
  ) async {
    final ffi = _Session();
    final input = _RecordingInputModel(ffi, kPeerPlatformMacOS);
    final remote = FocusNode();
    final local = FocusNode();
    addTearDown(() {
      remote.dispose();
      local.dispose();
      input.disposeRelativeMouseMode();
    });
    await tester.pumpWidget(
      MaterialApp(
        home: Column(
          children: [
            RawKeyFocusScope(
              autofocus: false,
              inputModel: input,
              focusNode: remote,
              child: const Text('Remote'),
            ),
            Focus(focusNode: local, child: const Text('Local')),
          ],
        ),
      ),
    );

    remote.requestFocus();
    await tester.pump();
    await tester.sendKeyDownEvent(LogicalKeyboardKey.arrowDown);
    expect(input.events, [(true, false)]);
    local.requestFocus();
    await tester.pump();
    await tester.sendKeyUpEvent(LogicalKeyboardKey.arrowDown);
    expect(input.events, [(true, false), (false, false)]);
  });

  testWidgets('removing the remote view releases held keys', (tester) async {
    final session = _Session();
    final input = _RecordingInputModel(session, kPeerPlatformMacOS);
    addTearDown(input.disposeRelativeMouseMode);

    await tester.pumpWidget(
      MaterialApp(
        home: RawKeyFocusScope(inputModel: input, child: const Text('Remote')),
      ),
    );
    await tester.sendKeyDownEvent(LogicalKeyboardKey.arrowDown);
    await tester.sendKeyRepeatEvent(LogicalKeyboardKey.arrowDown);
    expect(input.events, [(true, false), (true, false)]);

    await tester.pumpWidget(const MaterialApp(home: Text('Local')));
    await tester.sendKeyUpEvent(LogicalKeyboardKey.arrowDown);
    expect(input.events, [(true, false), (true, false), (false, false)]);
  });

  testWidgets('replacing the remote view input releases the old session keys', (
    tester,
  ) async {
    final firstSession = _Session();
    final secondSession = _Session();
    final first = _RecordingInputModel(firstSession, kPeerPlatformMacOS);
    final second = _RecordingInputModel(secondSession, kPeerPlatformMacOS);
    addTearDown(first.disposeRelativeMouseMode);
    addTearDown(second.disposeRelativeMouseMode);

    Widget view(InputModel model) => MaterialApp(
      home: RawKeyFocusScope(inputModel: model, child: const Text('Remote')),
    );

    await tester.pumpWidget(view(first));
    await tester.sendKeyDownEvent(LogicalKeyboardKey.arrowDown);
    expect(first.events, [(true, false)]);

    await tester.pumpWidget(view(second));
    await tester.sendKeyRepeatEvent(LogicalKeyboardKey.arrowDown);
    await tester.sendKeyUpEvent(LogicalKeyboardKey.arrowDown);
    expect(first.events, [(true, false), (false, false)]);
    expect(second.events, isEmpty);

    await tester.sendKeyEvent(LogicalKeyboardKey.arrowDown);
    expect(second.events, [(true, false), (false, false)]);
  });

  testWidgets(
    'switching screen wall focus keeps key-up on its original session',
    (tester) async {
      final firstSession = _Session();
      final secondSession = _Session();
      final first = _WallRecordingInputModel(firstSession);
      final second = _WallRecordingInputModel(secondSession);
      final firstFocus = FocusNode();
      final secondFocus = FocusNode();
      addTearDown(() {
        first.setScreenWallFocus(false);
        second.setScreenWallFocus(false);
        firstFocus.dispose();
        secondFocus.dispose();
        first.disposeRelativeMouseMode();
        second.disposeRelativeMouseMode();
      });

      await tester.pumpWidget(
        MaterialApp(
          home: Column(
            children: [
              RawKeyFocusScope(
                autofocus: false,
                focusNode: firstFocus,
                onFocusChange: first.setScreenWallFocus,
                inputModel: first,
                child: const Text('First screen'),
              ),
              RawKeyFocusScope(
                autofocus: false,
                focusNode: secondFocus,
                onFocusChange: second.setScreenWallFocus,
                inputModel: second,
                child: const Text('Second screen'),
              ),
            ],
          ),
        ),
      );

      firstFocus.requestFocus();
      await tester.pump();
      await tester.sendKeyDownEvent(LogicalKeyboardKey.arrowDown);
      expect(first.events, [(true, false)]);

      secondFocus.requestFocus();
      await tester.pump();
      await tester.sendKeyUpEvent(LogicalKeyboardKey.arrowDown);
      expect(first.events, [(true, false), (false, false)]);
      expect(second.events, isEmpty);

      await tester.sendKeyEvent(LogicalKeyboardKey.arrowDown);
      expect(second.events, [(true, false), (false, false)]);
    },
  );

  test(
    'raw input ignores modifiers held before focusing a screen wall tile',
    () {
      final firstSession = _Session();
      final secondSession = _Session();
      final first = _WallRecordingInputModel(firstSession);
      final second = _WallRecordingInputModel(secondSession);
      addTearDown(() {
        first.setScreenWallFocus(false);
        second.setScreenWallFocus(false);
        first.disposeRelativeMouseMode();
        second.disposeRelativeMouseMode();
      });

      RawKeyEvent raw(
        int code,
        int scan, {
        required bool down,
        bool shift = true,
      }) {
        final data = RawKeyEventDataLinux(
          keyHelper: GtkKeyHelper(),
          scanCode: scan,
          keyCode: code,
          modifiers: shift ? GtkKeyHelper.modifierShift : 0,
          isDown: down,
        );
        return down ? RawKeyDownEvent(data: data) : RawKeyUpEvent(data: data);
      }

      first.setScreenWallFocus(true);
      first.handleRawKeyEvent(raw(0xffe1, 50, down: true));
      expect(first.shift, isTrue);
      first.setScreenWallFocus(false);
      second.setScreenWallFocus(true);

      second.handleRawKeyEvent(raw(0xff54, 116, down: true));
      expect(second.shift, isFalse);
      second.handleRawKeyEvent(raw(0xffe1, 50, down: false, shift: false));
      second.handleRawKeyEvent(raw(0xff54, 116, down: false, shift: false));
      expect(second.events, [(true, false), (false, false)]);

      second.handleRawKeyEvent(raw(0xffe1, 50, down: true));
      expect(second.shift, isTrue);
      second.handleRawKeyEvent(raw(0xffe1, 50, down: false, shift: false));
      expect(second.shift, isFalse);
    },
  );

  test(
    'keyboard state synchronization cannot transfer a held key to a new session',
    () {
      final firstSession = _Session();
      final secondSession = _Session();
      final first = _RecordingInputModel(firstSession, kPeerPlatformWindows);
      final second = _RecordingInputModel(secondSession, kPeerPlatformWindows);
      addTearDown(first.disposeRelativeMouseMode);
      addTearDown(second.disposeRelativeMouseMode);
      const physical = PhysicalKeyboardKey.arrowDown;
      const logical = LogicalKeyboardKey.arrowDown;
      const down = KeyDownEvent(
        physicalKey: physical,
        logicalKey: logical,
        timeStamp: Duration.zero,
      );
      first.handleKeyEvent(down);
      first.releaseFlutterKeys();
      second.handleKeyEvent(
        const KeyDownEvent(
          physicalKey: physical,
          logicalKey: logical,
          timeStamp: Duration.zero,
          synthesized: true,
        ),
      );
      second.handleKeyEvent(
        const KeyRepeatEvent(
          physicalKey: physical,
          logicalKey: logical,
          timeStamp: Duration(milliseconds: 500),
        ),
      );
      second.handleKeyEvent(
        const KeyUpEvent(
          physicalKey: physical,
          logicalKey: logical,
          timeStamp: Duration(milliseconds: 550),
        ),
      );
      expect(first.events, [(true, false), (false, false)]);
      expect(second.events, isEmpty);

      second.handleKeyEvent(down);
      second.handleKeyEvent(
        const KeyUpEvent(
          physicalKey: physical,
          logicalKey: logical,
          timeStamp: Duration(seconds: 1),
          synthesized: true,
        ),
      );
      expect(second.events, [(true, false), (false, false)]);
    },
  );

  for (final platform in [kPeerPlatformMacOS, kPeerPlatformAndroid]) {
    test('legacy input repeats a held key on $platform', () {
      final ffi = _Session();
      final input = _RecordingInputModel(ffi, platform);
      addTearDown(input.disposeRelativeMouseMode);
      final repeated = platform == kPeerPlatformMacOS
          ? (true, false)
          : (false, true);
      final expected = [(true, false), repeated, repeated, (false, false)];

      const key = PhysicalKeyboardKey.arrowDown;
      const logicalKey = LogicalKeyboardKey.arrowDown;
      input.legacyKeyboardMode(
        const KeyDownEvent(
          physicalKey: key,
          logicalKey: logicalKey,
          timeStamp: Duration.zero,
        ),
      );
      for (var i = 1; i <= 2; i++) {
        input.legacyKeyboardMode(
          KeyRepeatEvent(
            physicalKey: key,
            logicalKey: logicalKey,
            timeStamp: Duration(milliseconds: 500 + i * 50),
          ),
        );
      }
      input.legacyKeyboardMode(
        const KeyUpEvent(
          physicalKey: key,
          logicalKey: logicalKey,
          timeStamp: Duration(milliseconds: 650),
        ),
      );
      expect(input.events, expected);

      // The compatibility path receives the same sequence as raw key events.
      input.events.clear();
      const data = RawKeyEventDataMacOs(keyCode: 125);
      input.legacyKeyboardModeRaw(const RawKeyDownEvent(data: data));
      input.legacyKeyboardModeRaw(
        const RawKeyDownEvent(data: data, repeat: true),
      );
      input.legacyKeyboardModeRaw(
        const RawKeyDownEvent(data: data, repeat: true),
      );
      input.legacyKeyboardModeRaw(const RawKeyUpEvent(data: data));
      expect(input.events, expected);
    });
  }
}
