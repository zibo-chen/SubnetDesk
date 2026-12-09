import 'dart:async';
import 'dart:math';

import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/pages/remote_page.dart';
import 'package:flutter_hbb/generated_bridge.dart' show RustdeskImpl;
import 'package:flutter_hbb/models/input_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/view_rotation.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:image/image.dart' as image;
import 'package:uuid/uuid.dart';

class _Canvas extends Fake implements CanvasModel {
  final metrics = <(Size?, double?)>[];

  @override
  Future<void> updateViewStyle({
    refreshMousePos = true,
    notify = true,
    Size? knownSize,
    double? knownDevicePixelRatio,
  }) async {
    metrics.add((knownSize, knownDevicePixelRatio));
  }
}

class _Input extends Fake implements InputModel {
  @override
  void updateImageWidgetSize(Size size) {}
}

class _Session extends Fake implements FFI {
  @override
  final sessionId = const Uuid().v4obj();

  @override
  String get id => '';

  @override
  ConnType get connType => ConnType.defaultConn;

  @override
  final _SessionCursor cursorModel = _SessionCursor();

  @override
  late final _SessionCanvas canvasModel = _SessionCanvas(this);

  @override
  late final inputModel = InputModel(WeakReference<FFI>(this));

  @override
  final _SessionDisplay ffiModel = _SessionDisplay();
}

class _SessionDisplay extends Fake implements FfiModel {
  @override
  Rect rect = const Rect.fromLTWH(0, 0, 1600, 900);

  @override
  final pi = PeerInfo()..platform = kPeerPlatformWindows;

  @override
  bool get keyboard => true;

  @override
  bool get viewOnly => false;

  @override
  ViewRotation get clientRotationValue => ViewRotation.none;

  @override
  ViewRotation get panelRotationValue => ViewRotation.none;

  @override
  Offset displayedToPanelPoint(Offset point) => point;
}

class _SessionCursor extends Fake implements CursorModel {
  @override
  bool get gotMouseControl => true;

  @override
  bool isPeerControlProtected = false;
}

class _WheelRecorder extends Fake implements RustdeskImpl {
  final events = <(int?, int?, String)>[];

  @override
  Future<void> sessionSendMouse({
    required UuidValue sessionId,
    required String msg,
    dynamic hint,
  }) async => events.add((null, null, msg));

  @override
  void sessionSendMouseAt({
    required UuidValue sessionId,
    int? x,
    int? y,
    required String msg,
    dynamic hint,
  }) => events.add((x, y, msg));
}

class _SessionCanvas extends CanvasModel {
  _SessionCanvas(FFI session) : super(WeakReference(session));

  String style = kRemoteViewStyleCustom;
  final scaleReads = <Completer<double>>[];

  @override
  Size getSize() => const Size(800, 600);

  @override
  Future<String?> loadViewStyle() async => style;

  @override
  Future<double> loadCustomScale() {
    final read = Completer<double>();
    scaleReads.add(read);
    return read.future;
  }
}

void main() {
  testWidgets('moving to a higher DPI updates an unchanged canvas size', (
    tester,
  ) async {
    final canvas = _Canvas();
    final input = _Input();
    const size = Size(320, 240);
    Widget desktop(double pixelRatio) => MediaQuery(
      data: MediaQueryData(devicePixelRatio: pixelRatio),
      child: Center(
        child: SizedBox.fromSize(
          size: size,
          child: ViewStyleUpdater(
            canvasModel: canvas,
            inputModel: input,
            child: const SizedBox.expand(),
          ),
        ),
      ),
    );

    await tester.pumpWidget(desktop(1));
    expect(canvas.metrics, [(size, 1.0)]);

    await tester.pumpWidget(desktop(2));
    expect(canvas.metrics, [(size, 1.0), (size, 2.0)]);

    await tester.pumpWidget(desktop(2));
    expect(canvas.metrics, hasLength(2));
  });

  testWidgets('late scale reply cannot move the mouse off the new 4K canvas', (
    tester,
  ) async {
    final session = _Session();
    final canvas = session.canvasModel;
    final old = canvas.updateViewStyle(
      knownSize: const Size(1000, 700),
      knownDevicePixelRatio: 1,
      refreshMousePos: false,
    );
    await tester.pump();

    session.ffiModel.rect = const Rect.fromLTWH(1920, -100, 3840, 2160);
    final current = canvas.updateViewStyle(
      knownSize: const Size(1200, 800),
      knownDevicePixelRatio: 2,
      refreshMousePos: false,
    );
    await tester.pump();

    canvas.scaleReads.last.complete(0.5);
    await current;
    canvas.scaleReads.first.complete(1.0);
    await old;

    expect(canvas.size, const Size(1200, 800));
    expect(canvas.devicePixelRatio, 2);
    expect(canvas.scale, 0.25);
    expect(Offset(canvas.x, canvas.y), const Offset(120, 130));
    expect(
      session.inputModel.handlePointerDevicePos(
        kPointerEventKindMouse,
        CanvasModel.leftToEdge + 600,
        CanvasModel.topToEdge + 400,
        false,
        kMouseEventTypeDown,
      ),
      const Point<double>(3840, 980),
    );
  });

  test(
    'remote display update keeps the measured window size and DPI',
    () async {
      final session = _Session();
      final canvas = session.canvasModel..style = kRemoteViewStyleOriginal;
      const measured = Size(1200, 800);
      await canvas.updateViewStyle(
        knownSize: measured,
        knownDevicePixelRatio: 2,
        refreshMousePos: false,
      );

      session.ffiModel.rect = const Rect.fromLTWH(0, 0, 3840, 2160);
      await canvas.updateViewStyle(refreshMousePos: false);

      expect(canvas.size, measured);
      expect(canvas.devicePixelRatio, 2);
      expect(canvas.viewStyle.displayWidth, 3840);
      expect(canvas.scale, 0.5);
    },
  );

  test(
    'a pointer move uses the same 4K canvas offset as the pan it triggers',
    () async {
      final session = _Session();
      session.ffiModel.rect = const Rect.fromLTWH(1920, -100, 3840, 2160);
      final canvas = session.canvasModel..style = kRemoteViewStyleOriginal;
      await canvas.updateViewStyle(
        knownSize: const Size(800, 600),
        knownDevicePixelRatio: 1,
        refreshMousePos: false,
      );

      Point? move() => session.inputModel.handlePointerDevicePos(
        kPointerEventKindMouse,
        CanvasModel.leftToEdge + 100,
        CanvasModel.topToEdge + 75,
        true,
        kMouseEventTypeDefault,
      );
      final point = move();
      expect(Offset(canvas.x, canvas.y), const Offset(-380, -195));
      expect(point, const Point<double>(2400, 170));
      expect(move(), point);
    },
  );

  test('dragging between Windows monitors uses the receiving window DPI', () {
    final target = RemoteWindowCoords(
      const Rect.fromLTWH(0, 600, 1200, 800),
      CanvasCoords()..devicePixelRatio = 2,
      CursorCoords(),
      const Rect.fromLTWH(1920, 0, 3840, 2160),
    );
    final received = RemoteWindowCoords.fromJson(target.toJson())
      ..relativeOffset = const Offset(0, 600);
    final result = InputModel.findOtherRemoteWindow(
      const Offset(300, 900),
      const Rect.fromLTWH(0, 0, 1200, 600),
      [received],
      1,
      physicalFrames: true,
    );
    expect(result?.window, same(received));
    expect(result?.position, const Offset(150, 150));

    final first = RemoteWindowCoords(
      const Rect.fromLTWH(0, 0, 1200, 600),
      CanvasCoords(),
      CursorCoords(),
      const Rect.fromLTWH(0, 0, 1920, 1080),
    )..relativeOffset = const Offset(0, -600);
    final returning = InputModel.findOtherRemoteWindow(
      const Offset(150, -25),
      received.windowRect,
      [first],
      2,
      physicalFrames: true,
    );
    expect(returning?.position, const Offset(300, 550));
  });

  test('Windows wheel follows the display layout even without a pointer move',
      () async {
    final session = _Session();
    final input = session.inputModel;
    final canvas = session.canvasModel..style = kRemoteViewStyleOriginal;
    final route = _WheelRecorder();
    const viewport = Size(800, 600);
    const wheel = '{"type": "wheel", "x": "0", "y": "-1"}';
    final signal = PointerScrollEvent(
      position: Offset(CanvasModel.leftToEdge + 400, CanvasModel.topToEdge + 300),
      scrollDelta: const Offset(0, 40),
    );
    await canvas.updateViewStyle(
      knownSize: viewport,
      knownDevicePixelRatio: 1,
      refreshMousePos: false,
    );
    input.onPointerSignalImage(signal, mouseBridge: route);

    session.ffiModel.rect = const Rect.fromLTWH(-1024, 0, 1024, 768);
    await canvas.updateViewStyle(refreshMousePos: false);
    input.onPointerSignalImage(signal, mouseBridge: route);
    expect(route.events, [(800, 450, wheel), (-512, 384, wheel)]);

    session.cursorModel.isPeerControlProtected = true;
    input.onPointerSignalImage(signal, mouseBridge: route);
    expect(route.events, hasLength(2));

    session.cursorModel.isPeerControlProtected = false;
    input.relativeMouseMode.value = true;
    input.onPointerSignalImage(signal, mouseBridge: route);
    expect(route.events.last, (null, null, wheel));
  });

  test('logical window frames stay in logical pixels during a drag', () {
    final target = RemoteWindowCoords(
      const Rect.fromLTWH(0, 300, 500, 400),
      CanvasCoords()..devicePixelRatio = 2,
      CursorCoords(),
      const Rect.fromLTWH(1920, 0, 3840, 2160),
    )..relativeOffset = const Offset(0, 300);
    final result = InputModel.findOtherRemoteWindow(
      const Offset(100, 375),
      const Rect.fromLTWH(0, 0, 500, 300),
      [target],
      1.5,
      physicalFrames: false,
    );
    expect(result?.position, const Offset(100, 75));
  });

  test('scaled wide cursor preserves the minimum height and hotspot', () {
    final cursor = CursorData(
      peerId: 'peer',
      id: 'cursor',
      image: image.Image(width: 64, height: 16),
      scale: 1,
      data: null,
      hotxOrigin: 16,
      hotyOrigin: 8,
      width: 64,
      height: 16,
    );

    cursor.updateGetKey(0.5);

    expect(cursor.scale, 0.75);
    expect(cursor.hotx, 12);
    expect(cursor.hoty, 6);
  });
}
