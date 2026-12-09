import 'dart:math' as math;

import 'package:desktop_multi_window/desktop_multi_window.dart';
import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/remote_input.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/models/input_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/view_rotation.dart';
import 'package:get/get.dart';

class RemoteScreenWall extends StatelessWidget {
  const RemoteScreenWall({
    super.key,
    required this.tabView,
    required this.visible,
    required this.tiles,
  });

  final Widget tabView;
  final bool visible;
  final List<Widget> tiles;

  @override
  Widget build(BuildContext context) {
    return Stack(
      fit: StackFit.expand,
      children: [
        Offstage(
          offstage: visible,
          child: ExcludeFocus(excluding: visible, child: tabView),
        ),
        if (visible && tiles.isNotEmpty)
          LayoutBuilder(
            builder: (context, constraints) {
              const gap = 8.0;
              final fittingColumns = math.max(
                1,
                (constraints.maxWidth / 220).floor(),
              );
              final rowWidth =
                  constraints.maxWidth / math.max(1, constraints.maxHeight);
              final preferredColumns = math.max(
                1,
                math.sqrt(tiles.length * rowWidth / (16 / 9)).ceil(),
              );
              final columns = math.min(
                tiles.length,
                math.min(fittingColumns, preferredColumns),
              );
              final rows = (tiles.length / columns).ceil();
              final tileHeight = math.max(
                126.0,
                (constraints.maxHeight - (rows + 1) * gap) / rows,
              );
              return GridView(
                padding: const EdgeInsets.all(gap),
                gridDelegate: SliverGridDelegateWithFixedCrossAxisCount(
                  crossAxisCount: columns,
                  mainAxisExtent: tileHeight,
                  mainAxisSpacing: gap,
                  crossAxisSpacing: gap,
                ),
                children: tiles,
              );
            },
          ),
      ],
    );
  }
}

class RemoteScreenWallTile extends StatelessWidget {
  const RemoteScreenWallTile({
    super.key,
    required this.label,
    required this.openLabel,
    required this.onOpen,
    this.selected = false,
    this.controlling = false,
    this.controlLabel,
    this.onControl,
    this.preview,
  });

  final String label;
  final String openLabel;
  final VoidCallback onOpen;
  final bool selected;
  final bool controlling;
  final String? controlLabel;
  final VoidCallback? onControl;
  final Widget? preview;

  @override
  Widget build(BuildContext context) {
    final colors = Theme.of(context).colorScheme;
    final image = ColoredBox(
      color: kColorCanvas,
      child:
          preview ?? const Center(child: Icon(Icons.desktop_windows_outlined)),
    );
    return Semantics(
      label: label,
      selected: selected || controlling,
      child: Material(
        color: colors.surface,
        shape: RoundedRectangleBorder(
          borderRadius: BorderRadius.circular(6),
          side: BorderSide(
            color: controlling || selected
                ? colors.primary
                : colors.outlineVariant,
          ),
        ),
        clipBehavior: Clip.antiAlias,
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            Expanded(
              child: controlling ? image : InkWell(onTap: onOpen, child: image),
            ),
            Padding(
              padding: const EdgeInsets.symmetric(horizontal: 9),
              child: Row(
                children: [
                  Expanded(
                    child: InkWell(
                      onTap: onOpen,
                      child: Text(
                        label,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                      ),
                    ),
                  ),
                  if (controlLabel != null)
                    IconButton(
                      visualDensity: VisualDensity.compact,
                      iconSize: 16,
                      tooltip: controlLabel,
                      color: controlling ? colors.primary : null,
                      icon: Icon(
                        controlling
                            ? Icons.stop_circle_outlined
                            : Icons.mouse_outlined,
                      ),
                      onPressed: onControl,
                    ),
                  IconButton(
                    visualDensity: VisualDensity.compact,
                    iconSize: 14,
                    tooltip: openLabel,
                    icon: const Icon(Icons.open_in_full),
                    onPressed: onOpen,
                  ),
                ],
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class RemoteScreenWallPreview extends StatelessWidget {
  const RemoteScreenWallPreview({
    super.key,
    required this.ffi,
    this.acceptsInput,
  });

  final FFI ffi;
  final bool Function()? acceptsInput;

  static bool canControl(FFI ffi) =>
      !ffi.closed &&
      ffi.ffiModel.pi.isSet.isTrue &&
      !ffi.ffiModel.connectionInterrupted &&
      ffi.ffiModel.waitForFirstImage.isFalse &&
      !ffi.ffiModel.viewOnly &&
      ffi.ffiModel.keyboard;

  @override
  Widget build(BuildContext context) {
    final model = ffi.ffiModel;
    return ListenableBuilder(
      listenable: Listenable.merge([model, ffi.imageModel]),
      builder: (context, _) => Obx(() {
        const placeholder = Center(child: Icon(Icons.desktop_windows_outlined));
        final waiting = model.waitForFirstImage.isTrue;
        if (waiting ||
            model.pi.isSet.isFalse ||
            model.connectionInterrupted ||
            ffi.closed) {
          return placeholder;
        }
        final display = model.pi.currentDisplay;
        final rotation = model.clientRotationValue;
        final useTexture =
            ffi.imageModel.useTextureRender || model.pi.forceTextureRender;
        final image = ffi.imageModel.image;
        final rawImage = RotatedBox(
          quarterTurns: rotation.quarterTurns,
          child: RawImage(
            image: image,
            fit: BoxFit.contain,
            filterQuality: FilterQuality.low,
          ),
        );
        final displays = model.pi.getCurDisplays();
        final rect = model.rect;
        if (rect == null || rect.isEmpty || displays.isEmpty) {
          return useTexture || image == null ? placeholder : rawImage;
        }
        final screens = [
          for (final (index, screen) in displays.indexed)
            (
              index: display == kAllDisplayValue ? index : display,
              name: screen.name,
              rect: Rect.fromLTWH(
                screen.x - rect.left,
                screen.y - rect.top,
                rotation.isQuarterTurn
                    ? rect.width
                    : screen.width / (model.isPeerLinux ? screen.scale : 1),
                rotation.isQuarterTurn
                    ? rect.height
                    : screen.height / (model.isPeerLinux ? screen.scale : 1),
              ),
              textureId: useTexture
                  ? ffi.textureModel
                        .getTextureId(
                          display == kAllDisplayValue ? index : display,
                        )
                        .value
                  : -1,
            ),
        ].where((screen) => useTexture ? screen.textureId >= 0 : image != null);
        if (screens.isEmpty) return placeholder;
        Widget pixels = useTexture
            ? Stack(
                children: [
                  for (final screen in screens)
                    Positioned.fromRect(
                      rect: screen.rect,
                      child: RotatedBox(
                        quarterTurns: rotation.quarterTurns,
                        child: Texture(
                          textureId: screen.textureId,
                          filterQuality: FilterQuality.low,
                        ),
                      ),
                    ),
                ],
              )
            : rawImage;
        final acceptsInput = this.acceptsInput;
        if (acceptsInput != null && model.keyboard && !model.viewOnly) {
          pixels = _ScreenWallInput(
            key: ObjectKey(ffi),
            input: ffi.inputModel,
            origin: rect.topLeft,
            screens: [
              for (final screen in screens)
                (index: screen.index, name: screen.name, rect: screen.rect),
            ],
            rotations: (view: rotation, panel: model.panelRotationValue),
            acceptsInput: acceptsInput,
            child: pixels,
          );
        }
        return FittedBox(
          fit: BoxFit.contain,
          child: SizedBox(
            width: rect.width,
            height: rect.height,
            child: pixels,
          ),
        );
      }),
    );
  }
}

typedef _WallDisplay = ({int index, String name, Rect rect});

class _WallTrackpadGesture extends EagerGestureRecognizer {
  _WallTrackpadGesture()
    : super(supportedDevices: const {PointerDeviceKind.trackpad});

  late bool Function(PointerPanZoomStartEvent) canStart;

  @override
  bool isPointerPanZoomAllowed(PointerPanZoomStartEvent event) =>
      super.isPointerPanZoomAllowed(event) && canStart(event);

  @override
  void addAllowedPointerPanZoom(PointerPanZoomStartEvent event) {
    // A controlled tile consumes the trackpad gesture before the grid scrolls.
    startTrackingPointer(event.pointer, event.transform);
    resolve(GestureDisposition.accepted);
    stopTrackingPointer(event.pointer);
  }
}

class _ScreenWallInput extends StatefulWidget {
  const _ScreenWallInput({
    super.key,
    required this.input,
    required this.origin,
    required this.screens,
    required this.rotations,
    required this.acceptsInput,
    required this.child,
  });

  final InputModel input;
  final Offset origin;
  final List<_WallDisplay> screens;
  final ({ViewRotation view, ViewRotation panel}) rotations;
  final bool Function() acceptsInput;
  final Widget child;

  @override
  State<_ScreenWallInput> createState() => _ScreenWallInputState();
}

class _ScreenWallInputState extends State<_ScreenWallInput>
    with MultiWindowListener {
  static const _buttons = {
    kPrimaryMouseButton: MouseButtons.left,
    kSecondaryMouseButton: MouseButtons.right,
    kMiddleMouseButton: MouseButtons.wheel,
    kBackMouseButton: MouseButtons.back,
    kForwardMouseButton: MouseButtons.forward,
  };

  final _focus = FocusNode(debugLabel: 'Screen wall input');
  final _held = <MouseButtons>{};
  bool _pointerOverScreen = false;
  ({int pointer, int device})? _mouseOwner;
  int? _trackpadPointer;

  @override
  void initState() {
    super.initState();
    DesktopMultiWindow.addListener(this);
  }

  @override
  void didUpdateWidget(covariant _ScreenWallInput oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.origin != widget.origin ||
        oldWidget.rotations != widget.rotations ||
        oldWidget.screens.any((screen) => !widget.screens.contains(screen))) {
      // End the gesture before the new display or orientation can redirect it.
      _releaseButtons();
      _trackpadPointer = null;
      widget.input.disposeSideButtonTracking();
      _pointerOverScreen = false;
    }
  }

  @override
  void onWindowBlur() {
    _focus.unfocus();
    _releaseInput();
  }

  @override
  void onWindowMinimize() => onWindowBlur();

  @override
  void dispose() {
    DesktopMultiWindow.removeListener(this);
    _releaseInput();
    _focus.dispose();
    super.dispose();
  }

  void _releaseInput() {
    _releaseButtons();
    _trackpadPointer = null;
    widget.input.setScreenWallFocus(false);
  }

  void _releaseButtons() {
    for (final button in _held) {
      widget.input.sendScreenWallPointer(
        null,
        type: kMouseEventTypeUp,
        button: button,
      );
    }
    _held.clear();
    _mouseOwner = null;
  }

  Offset? _point(PointerEvent event) {
    if (!mounted || !widget.acceptsInput()) return null;
    final box = context.findRenderObject();
    if (box is! RenderBox || !box.attached || !box.hasSize) return null;
    // An active drag keeps its original hit-test transform after the grid moves.
    final local = box.globalToLocal(event.position);
    return widget.screens.any((screen) => screen.rect.contains(local))
        ? widget.origin + local
        : null;
  }

  void _updateSideButtonTarget(bool overScreen) {
    _pointerOverScreen = overScreen;
    widget.input.setScreenWallSideButtonTarget(overScreen);
  }

  bool _canMoveMouse(PointerEvent event) =>
      _mouseOwner == null || _mouseOwner?.pointer == event.pointer;

  void _handleButtons(PointerEvent event) {
    if (event.kind != PointerDeviceKind.mouse || !_canMoveMouse(event)) return;
    final point = _point(event);
    _updateSideButtonTarget(point != null);
    final starting = event is PointerDownEvent;
    final canPress = point != null && (starting || _held.isNotEmpty);
    if (starting && point != null) _focus.requestFocus();
    for (final entry in _buttons.entries) {
      final button = entry.value;
      if ((event.buttons & entry.key) == 0) {
        if (_held.remove(button)) {
          widget.input.sendScreenWallPointer(
            point,
            type: kMouseEventTypeUp,
            button: button,
          );
        }
      } else if (canPress && !_held.contains(button)) {
        if (widget.input.sendScreenWallPointer(
          point,
          type: kMouseEventTypeDown,
          button: button,
        )) {
          _held.add(button);
          _trackpadPointer = null;
        }
      }
    }
    _mouseOwner = _held.isEmpty
        ? null
        : (pointer: event.pointer, device: event.device);
    if (event is PointerMoveEvent && _held.isNotEmpty && point != null) {
      widget.input.sendScreenWallPointer(point);
    }
  }

  void _handlePointerCancel(PointerCancelEvent event) {
    if (_trackpadPointer == event.pointer) _trackpadPointer = null;
    if (_mouseOwner?.pointer == event.pointer) {
      _focus.unfocus();
      _releaseInput();
    }
  }

  void _handleScroll(PointerSignalEvent event) {
    if (event is! PointerScrollEvent || !_focus.hasFocus) return;
    final dragDevice = _mouseOwner?.device;
    // Wheel signals identify a device independently of the drag's pointer ID.
    if (dragDevice != null &&
        (event.kind == PointerDeviceKind.trackpad ||
            event.device != dragDevice)) {
      return;
    }
    final point = _point(event);
    final delta = event.scrollDelta;
    if (point == null || delta == Offset.zero) return;
    final wheel = delta.dx.abs() > delta.dy.abs()
        ? Offset(-delta.dx.sign, 0)
        : Offset(0, -delta.dy.sign);
    GestureBinding.instance.pointerSignalResolver.register(event, (_) {
      widget.input.sendScreenWallPointer(point, type: 'wheel', scroll: wheel);
    });
  }

  bool _canStartTrackpad(PointerPanZoomStartEvent event) =>
      _mouseOwner == null && _focus.hasFocus && _point(event) != null;

  void _handleTrackpad(PointerPanZoomUpdateEvent event) {
    if (_trackpadPointer != event.pointer) return;
    final point = _point(event);
    if (point == null || !_focus.hasFocus) {
      _trackpadPointer = null;
      return;
    }
    widget.input.sendScreenWallTrackpad(point, event.panDelta);
  }

  @override
  Widget build(BuildContext context) {
    return RawKeyFocusScope(
      focusNode: _focus,
      autofocus: false,
      canSendInput: widget.acceptsInput,
      onFocusChange: (focused) {
        if (focused && widget.acceptsInput()) {
          widget.input.setScreenWallFocus(true);
          widget.input.setScreenWallSideButtonTarget(_pointerOverScreen);
        } else {
          _releaseInput();
        }
      },
      inputModel: widget.input,
      child: MouseRegion(
        onEnter: (event) {
          if (_canMoveMouse(event)) {
            _updateSideButtonTarget(_point(event) != null);
          }
        },
        onExit: (event) {
          if (_canMoveMouse(event)) _updateSideButtonTarget(false);
        },
        child: RawGestureDetector(
          gestures: {
            _WallTrackpadGesture:
                GestureRecognizerFactoryWithHandlers<_WallTrackpadGesture>(
                  _WallTrackpadGesture.new,
                  (gesture) => gesture.canStart = _canStartTrackpad,
                ),
          },
          child: Listener(
            behavior: HitTestBehavior.opaque,
            onPointerDown: _handleButtons,
            onPointerMove: _handleButtons,
            onPointerUp: _handleButtons,
            onPointerCancel: _handlePointerCancel,
            onPointerHover: (event) {
              if (!_canMoveMouse(event)) return;
              final point = _point(event);
              _updateSideButtonTarget(point != null);
              if (_focus.hasFocus && point != null) {
                widget.input.sendScreenWallPointer(point);
              }
            },
            onPointerSignal: _handleScroll,
            onPointerPanZoomStart: (event) {
              if (_canStartTrackpad(event)) _trackpadPointer = event.pointer;
            },
            onPointerPanZoomUpdate: _handleTrackpad,
            onPointerPanZoomEnd: (event) {
              if (_trackpadPointer == event.pointer) _trackpadPointer = null;
            },
            child: widget.child,
          ),
        ),
      ),
    );
  }
}
