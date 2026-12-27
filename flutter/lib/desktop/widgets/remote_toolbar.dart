import 'dart:convert';
import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common/widgets/audio_input.dart';
import 'package:flutter_hbb/common/widgets/dialog.dart';
import 'package:flutter_hbb/common/widgets/subnet_ui.dart';
import 'package:flutter_hbb/common/widgets/toolbar.dart';
import 'package:flutter_hbb/models/chat_model.dart';
import 'package:flutter_hbb/models/state_model.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/utils/multi_window_manager.dart';
import 'package:flutter_hbb/plugin/widgets/desc_ui.dart';
import 'package:flutter_hbb/plugin/common.dart';
import 'package:flutter_svg/flutter_svg.dart';
import 'package:get/get.dart';
import 'package:provider/provider.dart';
import 'package:debounce_throttle/debounce_throttle.dart';
import 'package:desktop_multi_window/desktop_multi_window.dart';
import 'package:window_size/window_size.dart' as window_size;

import '../../common.dart';
import '../../models/model.dart';
import '../../models/platform_model.dart';
import '../../common/shared_state.dart';
import './popup_menu.dart';
import './kb_layout_type_chooser.dart';
import './remote_toolbar_style.dart';
import 'package:flutter_hbb/utils/scale.dart';
import 'package:flutter_hbb/common/widgets/custom_scale_base.dart';
import 'package:flutter_hbb/common/widgets/safe_slider.dart';

enum _ToolbarEdge { top, right, bottom, left }

_ToolbarEdge _parseToolbarEdge(String? s) {
  switch (s) {
    case 'right':
      return _ToolbarEdge.right;
    case 'bottom':
      return _ToolbarEdge.bottom;
    case 'left':
      return _ToolbarEdge.left;
    default:
      return _ToolbarEdge.top;
  }
}

String _toolbarEdgeToString(_ToolbarEdge e) {
  switch (e) {
    case _ToolbarEdge.top:
      return 'top';
    case _ToolbarEdge.right:
      return 'right';
    case _ToolbarEdge.bottom:
      return 'bottom';
    case _ToolbarEdge.left:
      return 'left';
  }
}

bool _isHorizontalEdge(_ToolbarEdge e) =>
    e == _ToolbarEdge.top || e == _ToolbarEdge.bottom;

const _legacyRemoteMenubarDragX = 'remote-menubar-drag-x';

double _clampToolbarFraction(double fraction, double left, double right) {
  if (fraction < left) fraction = left;
  if (fraction > right) fraction = right;
  return fraction;
}

Size _toolbarSizeForEdge(_ToolbarEdge edge, Size? measured) {
  final isHorizontal = _isHorizontalEdge(edge);
  final fallback = isHorizontal ? const Size(360, 40) : const Size(40, 360);
  final size = measured ?? fallback;
  final long = size.longestSide;
  final short = size.shortestSide;
  return Size(isHorizontal ? long : short, isHorizontal ? short : long);
}

Offset _toolbarOffsetForEdge({
  required _ToolbarEdge edge,
  required double fraction,
  required Size parentSize,
  required Size toolbarSize,
}) {
  final xTravel = parentSize.width - toolbarSize.width;
  final yTravel = parentSize.height - toolbarSize.height;
  switch (edge) {
    case _ToolbarEdge.top:
      return Offset(xTravel * fraction, 0);
    case _ToolbarEdge.bottom:
      return Offset(xTravel * fraction, yTravel);
    case _ToolbarEdge.left:
      return Offset(0, yTravel * fraction);
    case _ToolbarEdge.right:
      return Offset(xTravel, yTravel * fraction);
  }
}

double _fractionForAlignedDrag({
  required double cursor,
  required double grabOffset,
  required double parentExtent,
  required double toolbarExtent,
  required double left,
  required double right,
}) {
  final travelExtent = parentExtent - toolbarExtent;
  if (travelExtent <= 0) {
    return _clampToolbarFraction(0.5, left, right);
  }
  return _clampToolbarFraction(
      (cursor - grabOffset) / travelExtent, left, right);
}

({double left, double right}) _fractionBoundsForEdge(
  _ToolbarEdge edge,
  double left,
  double right,
) {
  return _isHorizontalEdge(edge)
      ? (left: left, right: right)
      : (left: 0, right: 1);
}

String _toolbarRawFraction({
  required bool multiEdgeEnabled,
  required _ToolbarEdge edge,
  required String? savedFraction,
  required String? legacyFraction,
}) {
  if (!multiEdgeEnabled) {
    return (legacyFraction != null && legacyFraction.isNotEmpty)
        ? legacyFraction
        : '0.5';
  }
  if (savedFraction != null && savedFraction.isNotEmpty) {
    return savedFraction;
  }
  if (edge == _ToolbarEdge.top &&
      legacyFraction != null &&
      legacyFraction.isNotEmpty) {
    return legacyFraction;
  }
  return '0.5';
}

// Returns the alignment for the wrapper Align that positions the entire
// toolbar against the given edge at the given fraction along that edge.
// Alignment uses [-1, 1] coordinates (0 = center).
Alignment _alignmentForEdge(_ToolbarEdge edge, double fraction) {
  final f = fraction * 2 - 1;
  switch (edge) {
    case _ToolbarEdge.top:
      return Alignment(f, -1);
    case _ToolbarEdge.bottom:
      return Alignment(f, 1);
    case _ToolbarEdge.left:
      return Alignment(-1, f);
    case _ToolbarEdge.right:
      return Alignment(1, f);
  }
}

// The drag handle hangs off the side of the toolbar facing away from the
// docked edge, so the icons themselves sit flush against that edge.
BorderRadius _collapseHandleBorderRadius(_ToolbarEdge edge) {
  const r = Radius.circular(10);
  switch (edge) {
    case _ToolbarEdge.top:
      return const BorderRadius.vertical(bottom: r);
    case _ToolbarEdge.bottom:
      return const BorderRadius.vertical(top: r);
    case _ToolbarEdge.left:
      return const BorderRadius.horizontal(right: r);
    case _ToolbarEdge.right:
      return const BorderRadius.horizontal(left: r);
  }
}

int _monitorMenuQuarterTurns(_ToolbarEdge edge) {
  switch (edge) {
    case _ToolbarEdge.left:
      return 1;
    case _ToolbarEdge.right:
      return 3;
    case _ToolbarEdge.top:
    case _ToolbarEdge.bottom:
      return 0;
  }
}

String _toolbarCollapseIcon(_ToolbarEdge edge, bool isCollapsed) {
  switch (edge) {
    case _ToolbarEdge.top:
      return isCollapsed ? 'chevron-down' : 'chevron-up';
    case _ToolbarEdge.bottom:
      return isCollapsed ? 'chevron-up' : 'chevron-down';
    case _ToolbarEdge.left:
      return isCollapsed ? 'chevron-right' : 'chevron-left';
    case _ToolbarEdge.right:
      return isCollapsed ? 'chevron-left' : 'chevron-right';
  }
}

class _ToolbarDockingOptions {
  _ToolbarDockingOptions({
    required this.edge,
    required this.fraction,
    required this.multiEdgeEnabled,
  });

  _ToolbarEdge edge;
  double fraction;
  bool multiEdgeEnabled;
}

final _toolbarDockingOptionsBySession = <String, _ToolbarDockingOptions>{};

String _toolbarDockingCacheKey(SessionID sessionId) => sessionId.toString();

_ToolbarDockingOptions? _cachedToolbarDockingOptions(SessionID sessionId) =>
    _toolbarDockingOptionsBySession[_toolbarDockingCacheKey(sessionId)];

void _cacheToolbarDockingOptions({
  required SessionID sessionId,
  required _ToolbarEdge edge,
  required double fraction,
  required bool multiEdgeEnabled,
}) {
  final key = _toolbarDockingCacheKey(sessionId);
  final cached = _toolbarDockingOptionsBySession[key];
  if (cached == null) {
    _toolbarDockingOptionsBySession[key] = _ToolbarDockingOptions(
      edge: edge,
      fraction: fraction,
      multiEdgeEnabled: multiEdgeEnabled,
    );
    return;
  }
  cached.edge = edge;
  cached.fraction = fraction;
  cached.multiEdgeEnabled = multiEdgeEnabled;
}

class ToolbarState {
  late RxBool _pin;

  RxBool collapse = false.obs;
  RxBool hide = false.obs;

  // Track initialization state to prevent flickering
  final RxBool initialized = false.obs;
  bool _isInitializing = false;

  ToolbarState() {
    _pin = RxBool(false);
    final s = bind.getLocalFlutterOption(k: kOptionRemoteMenubarState);
    if (s.isEmpty) {
      return;
    }

    try {
      final m = jsonDecode(s);
      if (m != null) {
        _pin = RxBool(m['pin'] ?? false);
      }
    } catch (e) {
      debugPrint('Failed to decode toolbar state ${e.toString()}');
    }
  }

  bool get pin => _pin.value;

  /// Initialize all toolbar states from session options.
  /// This should be called once when the toolbar is first created.
  Future<void> init(SessionID sessionId) async {
    if (initialized.value || _isInitializing) return;
    _isInitializing = true;

    try {
      // Load both states in parallel for better performance
      final results = await Future.wait([
        bind.sessionGetToggleOption(
            sessionId: sessionId, arg: kOptionCollapseToolbar),
        bind.sessionGetToggleOption(
            sessionId: sessionId, arg: kOptionHideToolbar),
      ]);

      collapse.value = results[0] ?? false;
      hide.value = results[1] ?? false;
    } finally {
      _isInitializing = false;
      initialized.value = true;
    }
  }

  switchCollapse(SessionID sessionId) async {
    bind.sessionToggleOption(
        sessionId: sessionId, value: kOptionCollapseToolbar);
    collapse.value = !collapse.value;
  }

  // Switch hide state for entire toolbar visibility
  switchHide(SessionID sessionId) async {
    bind.sessionToggleOption(sessionId: sessionId, value: kOptionHideToolbar);
    hide.value = !hide.value;
  }

  switchPin() async {
    _pin.value = !_pin.value;
    // Save everytime changed, as this func will not be called frequently
    await _savePin();
  }

  setPin(bool v) async {
    if (_pin.value != v) {
      _pin.value = v;
      // Save everytime changed, as this func will not be called frequently
      await _savePin();
    }
  }

  _savePin() async {
    bind.setLocalFlutterOption(
        k: kOptionRemoteMenubarState, v: jsonEncode({'pin': _pin.value}));
  }
}

class _ToolbarTheme {
  static const Color blueColor = MyTheme.button;
  static const Color hoverBlueColor = MyTheme.accent;
  static Color inactiveColor = Colors.grey[800]!;
  static Color hoverInactiveColor = Colors.grey[850]!;

  static const Color redColor = Colors.redAccent;
  static const Color hoverRedColor = Colors.red;
  // kMinInteractiveDimension
  static const double height = 20.0;
  static const double dividerHeight = 12.0;

  static const double buttonSize = RemoteToolbarStyle.buttonSize;
  static const double buttonHMargin = RemoteToolbarStyle.buttonHMargin;
  static const double buttonVMargin = RemoteToolbarStyle.buttonVMargin;

  static double dividerSpaceToAction = isWindows ? 8 : 14;

  static const double menuBorderRadius = 14;
  static EdgeInsets menuPadding = isWindows
      ? EdgeInsets.fromLTRB(4, 12, 4, 12)
      : EdgeInsets.fromLTRB(6, 14, 6, 14);
  static const double menuButtonBorderRadius = 3.0;

  static Color borderColor(BuildContext context) =>
      MyTheme.color(context).border3 ?? MyTheme.border;

  static Color? dividerColor(BuildContext context) =>
      MyTheme.color(context).divider;

  static MenuStyle defaultMenuStyle(BuildContext context) => MenuStyle(
        side: MaterialStateProperty.all(BorderSide(
          width: 1,
          color: borderColor(context),
        )),
        shape: MaterialStatePropertyAll(RoundedRectangleBorder(
            borderRadius:
                BorderRadius.circular(_ToolbarTheme.menuBorderRadius))),
        padding: MaterialStateProperty.all(_ToolbarTheme.menuPadding),
      );
}

typedef DismissFunc = void Function();

class RemoteMenuEntry {
  static MenuEntryButton<String> insertLock(
    SessionID sessionId,
    EdgeInsets? padding, {
    DismissFunc? dismissFunc,
    DismissCallback? dismissCallback,
  }) {
    return MenuEntryButton<String>(
      childBuilder: (TextStyle? style) => Text(
        translate('Insert Lock'),
        style: style,
      ),
      proc: () {
        bind.sessionLockScreen(sessionId: sessionId);
        if (dismissFunc != null) {
          dismissFunc();
        }
      },
      padding: padding,
      dismissOnClicked: true,
      dismissCallback: dismissCallback,
    );
  }

  static insertCtrlAltDel(
    SessionID sessionId,
    EdgeInsets? padding, {
    DismissFunc? dismissFunc,
    DismissCallback? dismissCallback,
  }) {
    return MenuEntryButton<String>(
      childBuilder: (TextStyle? style) => Text(
        translate("Insert Ctrl + Alt + Del"),
        style: style,
      ),
      proc: () {
        bind.sessionCtrlAltDel(sessionId: sessionId);
        if (dismissFunc != null) {
          dismissFunc();
        }
      },
      padding: padding,
      dismissOnClicked: true,
      dismissCallback: dismissCallback,
    );
  }
}

class RemoteToolbar extends StatefulWidget {
  final String id;
  final FFI ffi;
  final ToolbarState state;
  final Function(int, Function(bool)) onEnterOrLeaveImageSetter;
  final Function(int) onEnterOrLeaveImageCleaner;
  final Function(VoidCallback) setRemoteState;

  RemoteToolbar({
    Key? key,
    required this.id,
    required this.ffi,
    required this.state,
    required this.onEnterOrLeaveImageSetter,
    required this.onEnterOrLeaveImageCleaner,
    required this.setRemoteState,
  }) : super(key: key);

  @override
  State<RemoteToolbar> createState() => _RemoteToolbarState();
}

class _RemoteToolbarState extends State<RemoteToolbar> {
  late Debouncer<int> _debouncerHide;
  bool _toolbarHovered = false;
  bool _toolbarHasFocus = false;
  int _openMenus = 0;
  Timer? _revealTimer;
  final _fraction = 0.5.obs;
  final _edge = _ToolbarEdge.top.obs;
  final _dragging = false.obs;
  // Live drag preview: where the toolbar would dock if the user dropped now.
  final _previewEdge = Rxn<_ToolbarEdge>();
  final _previewFraction = Rxn<double>();
  // Measured size of the live toolbar, so the preview ghost matches reality
  // (collapsed handle vs expanded toolbar). Updated after every layout pass.
  final _toolbarSize = Rxn<Size>();
  final _toolbarKey = GlobalKey(debugLabel: 'remote_toolbar_root');
  // When false (default), the toolbar stays on the top edge and the drag
  // handle just slides it horizontally — preserving long-standing UX while
  // still fixing the bug where dragging only moved the handle. When true,
  // the user has opted into multi-edge docking with nearest-edge snap.
  // Kept in sync after settings-triggered rebuilds.
  final _multiEdgeEnabled = false.obs;
  final _dockingOptionsInitialized = false.obs;
  bool _pendingDockingOptionSync = false;
  int _dockingOptionSyncSerial = 0;
  int _dragEpoch = 0;

  int get windowId => stateGlobal.windowId;

  void _setFullscreen(bool v) {
    stateGlobal.setFullscreen(v);
    // stateGlobal.fullscreen is RxBool now, no need to call setState.
    // setState(() {});
  }

  RxBool get collapse => widget.state.collapse;
  RxBool get hide => widget.state.hide;
  bool get pin => widget.state.pin;

  PeerInfo get pi => widget.ffi.ffiModel.pi;
  FfiModel get ffiModel => widget.ffi.ffiModel;

  void triggerAutoHide() {
    if (mounted) _debouncerHide.value = _debouncerHide.value + 1;
  }

  void _minimize() async =>
      await WindowController.fromWindowId(windowId).minimize();

  Future<void> _syncDockingOptions({required bool force}) async {
    final syncSerial = ++_dockingOptionSyncSerial;
    if (_dragging.isTrue) {
      _deferDockingOptionsSync();
      return;
    }
    final dragEpoch = _dragEpoch;

    // Use the canonical helper so the option's documented default semantics
    // apply (allow-* prefix => default false). Keeping it raw-string would
    // diverge from how _OptionCheckBox displays the same key.
    final multiEdgeEnabled =
        mainGetLocalBoolOptionSync(kOptionAllowMultiEdgeToolbarDock);
    final cached = _cachedToolbarDockingOptions(widget.ffi.sessionId);
    if (cached == null && pi.isSet.isFalse) {
      return;
    }
    final hadDockingOptions = cached != null;
    final wasMultiEdgeEnabled =
        cached?.multiEdgeEnabled ?? _multiEdgeEnabled.value;
    if (!force &&
        hadDockingOptions &&
        wasMultiEdgeEnabled == multiEdgeEnabled) {
      _pendingDockingOptionSync = false;
      return;
    }

    final savedFraction = await bind.sessionGetOption(
        sessionId: widget.ffi.sessionId, arg: kOptionRemoteMenubarFraction);
    // Backward compat: legacy horizontal-only position.
    final legacyFraction = await bind.sessionGetOption(
        sessionId: widget.ffi.sessionId, arg: _legacyRemoteMenubarDragX);
    if (!mounted || syncSerial != _dockingOptionSyncSerial) return;

    var nextEdge = _edge.value;
    var savedFractionForNextEdge = savedFraction;
    var keepCurrentPosition = false;
    if (!multiEdgeEnabled) {
      nextEdge = _ToolbarEdge.top;
    } else if (force || wasMultiEdgeEnabled || cached == null) {
      final edgeStr = await bind.sessionGetOption(
          sessionId: widget.ffi.sessionId, arg: kOptionRemoteMenubarEdge);
      if (!mounted || syncSerial != _dockingOptionSyncSerial) return;
      nextEdge = _parseToolbarEdge(edgeStr);
    } else {
      // The setting changed from top-only to multi-edge while this toolbar is
      // already visible. Keep its current position instead of jumping to the
      // last saved multi-edge dock.
      nextEdge = cached.edge;
      savedFractionForNextEdge = cached.fraction.toString();
      keepCurrentPosition = true;
    }

    final rawFraction = _toolbarRawFraction(
      multiEdgeEnabled: multiEdgeEnabled,
      edge: nextEdge,
      savedFraction: savedFractionForNextEdge,
      legacyFraction: legacyFraction,
    );
    // Clamp to the saved drag-bound contract so a corrupted or out-of-range
    // saved value can't bypass it until the user drags again.
    final dragLeft = double.tryParse(
            bind.mainGetLocalOption(key: kOptionRemoteMenubarDragLeft)) ??
        0.0;
    final dragRight = double.tryParse(
            bind.mainGetLocalOption(key: kOptionRemoteMenubarDragRight)) ??
        1.0;
    final fractionBounds =
        _fractionBoundsForEdge(nextEdge, dragLeft, dragRight);
    final nextFraction = (double.tryParse(rawFraction) ?? 0.5)
        .clamp(fractionBounds.left, fractionBounds.right)
        .toDouble();
    if (!mounted || syncSerial != _dockingOptionSyncSerial) return;
    if (_dragging.isTrue || dragEpoch != _dragEpoch) {
      _deferDockingOptionsSync();
      return;
    }
    _edge.value = nextEdge;
    _fraction.value = nextFraction;
    _multiEdgeEnabled.value = multiEdgeEnabled;
    _dockingOptionsInitialized.value = true;
    _cacheToolbarDockingOptions(
      sessionId: widget.ffi.sessionId,
      edge: nextEdge,
      fraction: nextFraction,
      multiEdgeEnabled: multiEdgeEnabled,
    );
    _pendingDockingOptionSync = false;
    if (!multiEdgeEnabled || keepCurrentPosition) {
      bind.sessionPeerOption(
        sessionId: widget.ffi.sessionId,
        name: kOptionRemoteMenubarEdge,
        value: _toolbarEdgeToString(nextEdge),
      );
      bind.sessionPeerOption(
        sessionId: widget.ffi.sessionId,
        name: kOptionRemoteMenubarFraction,
        value: nextFraction.toString(),
      );
    }
  }

  void _deferDockingOptionsSync() {
    _pendingDockingOptionSync = true;
    if (_dragging.isFalse) {
      _syncDockingOptionsAfterDragIfNeeded();
    }
  }

  void _markToolbarDragEpoch() {
    ++_dragEpoch;
  }

  void _syncDockingOptionsAfterDragIfNeeded() {
    if (!_pendingDockingOptionSync) return;
    WidgetsBinding.instance.addPostFrameCallback((_) async {
      await _syncDockingOptions(force: false);
    });
  }

  @override
  initState() {
    super.initState();

    final cached = _cachedToolbarDockingOptions(widget.ffi.sessionId);
    final multiEdgeEnabled =
        mainGetLocalBoolOptionSync(kOptionAllowMultiEdgeToolbarDock);
    final shouldResetToTop =
        cached != null && cached.multiEdgeEnabled && !multiEdgeEnabled;
    if (cached != null && !shouldResetToTop) {
      _edge.value = cached.edge;
      _fraction.value = cached.fraction;
      _multiEdgeEnabled.value = multiEdgeEnabled;
      _dockingOptionsInitialized.value = true;
    }

    WidgetsBinding.instance.addPostFrameCallback((_) async {
      await _syncDockingOptions(force: cached == null || shouldResetToTop);
      // Initialize toolbar states (collapse, hide) from session options
      widget.state.init(widget.ffi.sessionId);
    });

    _debouncerHide = Debouncer<int>(
      Duration(milliseconds: 2000),
      onChanged: _debouncerHideProc,
      initialValue: 0,
    );

    widget.onEnterOrLeaveImageSetter(identityHashCode(this), (enter) {
      if (enter) {
        triggerAutoHide();
      }
    });
  }

  @override
  void didUpdateWidget(covariant RemoteToolbar oldWidget) {
    super.didUpdateWidget(oldWidget);
    WidgetsBinding.instance.addPostFrameCallback((_) async {
      await _syncDockingOptions(force: false);
    });
  }

  _debouncerHideProc(int v) {
    if (!mounted) return;
    if (!pin && collapse.isFalse &&
        !_toolbarHovered &&
        !_toolbarHasFocus &&
        _openMenus == 0 && _dragging.isFalse) {
      collapse.value = true;
    }
  }

  @override
  dispose() {
    ++_dockingOptionSyncSerial;
    _revealTimer?.cancel();
    _debouncerHide.cancel();
    widget.onEnterOrLeaveImageCleaner(identityHashCode(this));
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return Obx(() {
      // Wait for initialization to complete to prevent flickering
      if (!widget.state.initialized.value ||
          !_dockingOptionsInitialized.value) {
        return const SizedBox.shrink();
      }
      // If toolbar is hidden, return empty widget
      if (hide.value) {
        return const SizedBox.shrink();
      }
      final edge = _edge.value;
      final isHorizontal = _isHorizontalEdge(edge);

      // Measure the live toolbar after every layout so the preview ghost can
      // match its actual footprint (collapsed handle vs expanded toolbar).
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (_dragging.isTrue) return;
        final ro = _toolbarKey.currentContext?.findRenderObject();
        if (ro is RenderBox && ro.hasSize) {
          final s = ro.size;
          if (_toolbarSize.value != s) _toolbarSize.value = s;
        }
      });

      final toolbar = Align(
        alignment: _alignmentForEdge(edge, _fraction.value),
        child: KeyedSubtree(
          key: _toolbarKey,
          child: collapse.isFalse
              ? _buildToolbar(context, edge, isHorizontal)
              : _buildDraggableCollapse(context, edge, isHorizontal),
        ),
      );

      // Always return the Stack — even when not dragging — so the toolbar's
      // position in the Element tree stays stable. Wrapping/unwrapping it
      // mid-drag was killing the Draggable's gesture state.
      return Stack(
        fit: StackFit.expand,
        children: [
          IgnorePointer(
            child: Obx(() {
              final pe = _previewEdge.value;
              final pf = _previewFraction.value;
              if (!_dragging.isTrue || pe == null || pf == null) {
                return const SizedBox.shrink();
              }
              return _buildDragPreview(context, pe, pf, _toolbarSize.value);
            }),
          ),
          toolbar,
        ],
      );
    });
  }

  Widget _buildDragPreview(BuildContext context, _ToolbarEdge edge,
      double fraction, Size? measured) {
    final color = Theme.of(context).colorScheme.primary;
    // Use the measured live toolbar size so collapsed vs expanded looks
    // right. The current orientation may differ from the preview orientation
    // (e.g. dragging a top-docked toolbar toward the left edge), so swap the
    // long/short axes when previewing a different orientation.
    final previewSize = _toolbarSizeForEdge(edge, measured);
    return Align(
      alignment: _alignmentForEdge(edge, fraction),
      child: Container(
        width: previewSize.width,
        height: previewSize.height,
        decoration: BoxDecoration(
          color: color.withOpacity(0.10),
          borderRadius: BorderRadius.circular(RemoteToolbarStyle.radius),
          border: Border.all(color: color.withOpacity(0.55), width: 1.5),
        ),
      ),
    );
  }

  Widget _buildDraggableCollapse(
    BuildContext context,
    _ToolbarEdge edge,
    bool isHorizontal, {
    List<Widget>? toolbarItems,
  }) {
    return Obx(() {
      if (collapse.isFalse && _dragging.isFalse) {
        triggerAutoHide();
      }
      return MouseRegion(
        onEnter: (_) {
          _revealTimer?.cancel();
          if (collapse.isTrue && _dragging.isFalse) {
            _revealTimer = Timer(const Duration(milliseconds: 150), () {
              if (mounted) collapse.value = false;
            });
          }
        },
        onExit: (_) => _revealTimer?.cancel(),
        child: Offstage(
          offstage: _dragging.isTrue,
          child: _DraggableShowHide(
            id: widget.id,
            ffi: widget.ffi,
            sessionId: widget.ffi.sessionId,
            dragging: _dragging,
            fraction: _fraction,
            edge: _edge,
            previewEdge: _previewEdge,
            previewFraction: _previewFraction,
            toolbarSize: _toolbarSize,
            markDragEpoch: _markToolbarDragEpoch,
            syncDockingOptionsAfterDragIfNeeded:
                _syncDockingOptionsAfterDragIfNeeded,
            isHorizontal: isHorizontal,
            multiEdgeEnabled: _multiEdgeEnabled.value,
            toolbarState: widget.state,
            setFullscreen: _setFullscreen,
            setMinimize: _minimize,
            borderRadius: _collapseHandleBorderRadius(edge),
            toolbarItems: toolbarItems,
          ),
        ),
      );
    });
  }

  Widget _buildToolbar(
    BuildContext context,
    _ToolbarEdge edge,
    bool isHorizontal,
  ) {
    final List<Widget> toolbarItems = [];
    toolbarItems.add(_PinMenu(state: widget.state));
    toolbarItems.add(RemoteToolbarSeparator(isHorizontal: isHorizontal));
    toolbarItems.add(
      Obx(() {
        final privacyModeState = PrivacyModeState.find(widget.id);
        if ((privacyModeState.isEmpty ||
                allowDisplaySwitchInPrivacyMode(pi, privacyModeState.value)) &&
            pi.displaysCount.value > 1 &&
            mainGetLocalBoolOptionSync(kOptionAllowMonitorSwitchMainToolbar)) {
          return _MainMonitorSwitchButton(id: widget.id, ffi: widget.ffi);
        } else {
          return const Offstage();
        }
      }),
    );
    if (!isWebDesktop) {
      toolbarItems.add(_MobileActionMenu(ffi: widget.ffi));
    }

    toolbarItems.add(
      Obx(() {
        final privacyModeState = PrivacyModeState.find(widget.id);
        if ((privacyModeState.isEmpty ||
                allowDisplaySwitchInPrivacyMode(pi, privacyModeState.value)) &&
            pi.displaysCount.value > 1) {
          return _MonitorMenu(
            id: widget.id,
            ffi: widget.ffi,
            edge: edge,
            setRemoteState: widget.setRemoteState,
          );
        } else {
          return Offstage();
        }
      }),
    );

    toolbarItems.add(
      _ControlMenu(id: widget.id, ffi: widget.ffi, state: widget.state),
    );
    toolbarItems.add(
      _DisplayMenu(
        id: widget.id,
        ffi: widget.ffi,
        state: widget.state,
        setFullscreen: _setFullscreen,
      ),
    );
    // Do not show keyboard for camera connection type.
    if (widget.ffi.connType == ConnType.defaultConn) {
      toolbarItems.add(_KeyboardMenu(id: widget.id, ffi: widget.ffi));
    }
    toolbarItems.add(_ChatMenu(id: widget.id, ffi: widget.ffi));
    if (!isWeb) {
      toolbarItems.add(_VoiceCallMenu(id: widget.id, ffi: widget.ffi));
    }
    if (!isWeb) toolbarItems.add(_RecordMenu());
    return _ToolbarInteractionScope(
      onMenuChanged: (open) {
        _openMenus = (_openMenus + (open ? 1 : -1)).clamp(0, 100);
        if (!open) triggerAutoHide();
      },
      child: Focus(
        onFocusChange: (focused) {
          _toolbarHasFocus = focused;
          if (!focused) triggerAutoHide();
        },
        child: MouseRegion(
          onEnter: (_) => _toolbarHovered = true,
          onExit: (_) {
            _toolbarHovered = false;
            triggerAutoHide();
          },
          child: Theme(
            data: themeData(),
            child: _buildDraggableCollapse(
              context,
              edge,
              isHorizontal,
              toolbarItems: toolbarItems,
            ),
          ),
        ),
      ),
    );
  }

  ThemeData themeData() {
    return Theme.of(context).copyWith(
      menuButtonTheme: MenuButtonThemeData(
        style: ButtonStyle(
          minimumSize: MaterialStatePropertyAll(Size(64, 32)),
          textStyle: MaterialStatePropertyAll(
            TextStyle(fontWeight: FontWeight.normal),
          ),
          shape: MaterialStatePropertyAll(RoundedRectangleBorder(
              borderRadius:
                  BorderRadius.circular(_ToolbarTheme.menuButtonBorderRadius))),
        ),
      ),
      dividerTheme: DividerThemeData(
        space: _ToolbarTheme.dividerSpaceToAction,
        color: _ToolbarTheme.dividerColor(context),
      ),
      menuBarTheme: MenuBarThemeData(
          style: MenuStyle(
        padding: MaterialStatePropertyAll(EdgeInsets.zero),
        elevation: MaterialStatePropertyAll(0),
        shape: MaterialStatePropertyAll(BeveledRectangleBorder()),
      ).copyWith(
              backgroundColor:
                  Theme.of(context).menuBarTheme.style?.backgroundColor)),
    );
  }
}

class _PinMenu extends StatelessWidget {
  final ToolbarState state;
  const _PinMenu({Key? key, required this.state}) : super(key: key);

  @override
  Widget build(BuildContext context) {
    return Obx(
      () => _IconMenuButton(
        icon: const RemoteToolbarIcon('pinned'),
        selected: state.pin,
        tooltip: state.pin ? 'Unpin Toolbar' : 'Pin Toolbar',
        onPressed: state.switchPin,
        color:
            state.pin ? _ToolbarTheme.blueColor : _ToolbarTheme.inactiveColor,
        hoverColor: state.pin
            ? _ToolbarTheme.hoverBlueColor
            : _ToolbarTheme.hoverInactiveColor,
      ),
    );
  }
}

class _MobileActionMenu extends StatelessWidget {
  final FFI ffi;
  const _MobileActionMenu({Key? key, required this.ffi}) : super(key: key);

  @override
  Widget build(BuildContext context) {
    if (!ffi.ffiModel.isPeerAndroid) return Offstage();
    return Obx(() => _IconMenuButton(
          icon: const RemoteToolbarIcon('hand-click'),
          selected: ffi.dialogManager.mobileActionsOverlayVisible.isTrue,
          tooltip: 'Mobile Actions',
          onPressed: () => ffi.dialogManager.setMobileActionsOverlayVisible(
              !ffi.dialogManager.mobileActionsOverlayVisible.value),
          color: ffi.dialogManager.mobileActionsOverlayVisible.isTrue
              ? _ToolbarTheme.blueColor
              : _ToolbarTheme.inactiveColor,
          hoverColor: ffi.dialogManager.mobileActionsOverlayVisible.isTrue
              ? _ToolbarTheme.hoverBlueColor
              : _ToolbarTheme.hoverInactiveColor,
        ));
  }
}

class _MonitorCycle {
  final String id;
  final FFI ffi;
  const _MonitorCycle(this.id, this.ffi);

  PeerInfo get _pi => ffi.ffiModel.pi;
  int get total => _pi.displays.length;
  int get _current => CurrentDisplayState.find(id).value;
  bool get _inRange => _current >= 0 && _current < total;

  String get label => _inRange ? '${_current + 1}' : '*';
  String get tooltip => '${translate('Switch display')} ($label/$total)';

  void next() {
    final t = total;
    if (t < 2) return;
    final from = _inRange ? _current : -1;
    final target = (from + 1) % t;
    final isChooseDisplayToOpenInNewWindow = _pi.isSupportMultiDisplay &&
        bind.sessionGetDisplaysAsIndividualWindows(sessionId: ffi.sessionId) ==
            'Y';
    if (isChooseDisplayToOpenInNewWindow) {
      openMonitorInNewTabOrWindow(target, ffi.id, _pi);
    } else {
      openMonitorInTheSameTab(target, ffi, _pi, updateCursorPos: false);
    }
  }
}

class _MainMonitorSwitchButton extends StatelessWidget {
  final String id;
  final FFI ffi;

  const _MainMonitorSwitchButton({
    Key? key,
    required this.id,
    required this.ffi,
  }) : super(key: key);

  @override
  Widget build(BuildContext context) {
    final cycle = _MonitorCycle(id, ffi);
    return Obx(() {
      if (cycle.total < 2) return const Offstage();
      final label = cycle.label;

      return _IconMenuButton(
        tooltip: cycle.tooltip,
        color: _ToolbarTheme.blueColor,
        hoverColor: _ToolbarTheme.hoverBlueColor,
        onPressed: cycle.next,
        icon: SizedBox(
          width: _ToolbarTheme.buttonSize,
          height: _ToolbarTheme.buttonSize,
          child: Stack(
            alignment: const Alignment(0, -0.125),
            children: [
              const RemoteToolbarIcon('device-desktop', size: 30),
              Text(
                label,
                textAlign: TextAlign.center,
                style: TextStyle(
                  color: Theme.of(context).colorScheme.onSurface,
                  fontSize: 10,
                  height: 1,
                  fontWeight: FontWeight.bold,
                ),
              ),
            ],
          ),
        ),
      );
    });
  }
}

class _MonitorMenu extends StatelessWidget {
  final String id;
  final FFI ffi;
  final _ToolbarEdge edge;
  final Function(VoidCallback) setRemoteState;
  const _MonitorMenu({
    Key? key,
    required this.id,
    required this.ffi,
    required this.edge,
    required this.setRemoteState,
  }) : super(key: key);

  bool get showMonitorsToolbar =>
      bind.mainGetUserDefaultOption(key: kKeyShowMonitorsToolbar) == 'Y';

  bool get supportIndividualWindows =>
      !isWeb && ffi.ffiModel.pi.isSupportMultiDisplay;

  @override
  Widget build(BuildContext context) {
    final child = showMonitorsToolbar
        ? buildMultiMonitorMenu(context)
        : Obx(() => buildMonitorMenu(context));
    final quarterTurns = _monitorMenuQuarterTurns(edge);
    if (quarterTurns == 0) return child;
    return RotatedBox(
      quarterTurns: quarterTurns,
      child: child,
    );
  }

  Widget buildMonitorMenu(BuildContext context) {
    final width = SimpleWrapper<double>(0);
    final monitorsIcon =
        globalMonitorsWidget(width, Colors.white, Colors.black38);
    return _IconSubmenuButton(
        tooltip: 'Select Monitor',
        icon: monitorsIcon,
        ffi: ffi,
        width: width.value,
        color: _ToolbarTheme.blueColor,
        hoverColor: _ToolbarTheme.hoverBlueColor,
        menuStyle: MenuStyle(
            padding:
                MaterialStatePropertyAll(EdgeInsets.symmetric(horizontal: 6))),
        menuChildrenGetter: (_) => [buildMonitorSubmenuWidget(context)]);
  }

  Widget buildMultiMonitorMenu(BuildContext context) {
    return Row(children: buildMonitorList(context, true));
  }

  Widget buildMonitorSubmenuWidget(BuildContext context) {
    return Column(
      mainAxisSize: MainAxisSize.min,
      children: [
        Row(children: buildMonitorList(context, false)),
        supportIndividualWindows ? Divider() : Offstage(),
        supportIndividualWindows ? chooseDisplayBehavior() : Offstage(),
      ],
    );
  }

  Widget chooseDisplayBehavior() {
    final value =
        bind.sessionGetDisplaysAsIndividualWindows(sessionId: ffi.sessionId) ==
            'Y';
    return CkbMenuButton(
        value: value,
        onChanged: (value) async {
          if (value == null) return;
          await bind.sessionSetDisplaysAsIndividualWindows(
              sessionId: ffi.sessionId, value: value ? 'Y' : 'N');
        },
        ffi: ffi,
        child: Text(translate('Show displays as individual windows')));
  }

  buildOneMonitorButton(i, curDisplay) => Text(
        '${i + 1}',
        style: TextStyle(
          color: i == curDisplay
              ? _ToolbarTheme.blueColor
              : _ToolbarTheme.inactiveColor,
          fontSize: 12,
          fontWeight: FontWeight.bold,
        ),
      );

  List<Widget> buildMonitorList(BuildContext context, bool isMulti) {
    final List<Widget> monitorList = [];
    final pi = ffi.ffiModel.pi;

    buildMonitorButton(int i) => Obx(() {
          RxInt display = CurrentDisplayState.find(id);

          final isAllMonitors = i == kAllDisplayValue;
          final width = SimpleWrapper<double>(0);
          Widget? monitorsIcon;
          if (isAllMonitors) {
            monitorsIcon = globalMonitorsWidget(
                width, Colors.white, _ToolbarTheme.blueColor);
          }
          return _IconMenuButton(
            tooltip: isMulti
                ? ''
                : isAllMonitors
                    ? 'All monitors'
                    : '#{${i + 1}} monitor',
            hMargin: isMulti ? null : 6,
            vMargin: isMulti ? null : 12,
            topLevel: false,
            selected: i == display.value,
            color: i == display.value
                ? _ToolbarTheme.blueColor
                : _ToolbarTheme.inactiveColor,
            hoverColor: i == display.value
                ? _ToolbarTheme.hoverBlueColor
                : _ToolbarTheme.hoverInactiveColor,
            width: isAllMonitors ? width.value : null,
            icon: isAllMonitors
                ? (monitorsIcon ?? const SizedBox.shrink())
                : Container(
                    alignment: AlignmentDirectional.center,
                    constraints:
                        const BoxConstraints(minHeight: _ToolbarTheme.height),
                    child: Stack(
                      alignment: Alignment.center,
                      children: [
                        SvgPicture.asset(
                          "assets/screen.svg",
                          colorFilter:
                              ColorFilter.mode(Colors.white, BlendMode.srcIn),
                        ),
                        Obx(() => buildOneMonitorButton(i, display.value)),
                      ],
                    ),
                  ),
            onPressed: () => onPressed(i, pi, isMulti),
          );
        });

    for (int i = 0; i < pi.displays.length; i++) {
      monitorList.add(buildMonitorButton(i));
    }
    if (supportIndividualWindows && pi.displays.length > 1) {
      monitorList.add(buildMonitorButton(kAllDisplayValue));
    }
    return monitorList;
  }

  globalMonitorsWidget(
      SimpleWrapper<double> width, Color activeTextColor, Color activeBgColor) {
    getMonitors() {
      final pi = ffi.ffiModel.pi;
      RxInt display = CurrentDisplayState.find(id);
      final rect = ffi.ffiModel.globalDisplaysRect();
      if (rect == null) {
        return Offstage();
      }

      final scale = _ToolbarTheme.buttonSize / rect.height * 0.75;
      final height = rect.height * scale;
      final startY = (_ToolbarTheme.buttonSize - height) * 0.5;
      final startX = startY;

      final children = <Widget>[];
      for (var i = 0; i < pi.displays.length; i++) {
        final d = pi.displays[i];
        double s = d.scale;
        int dWidth = d.width.toDouble() ~/ s;
        int dHeight = d.height.toDouble() ~/ s;
        final fontSize = (dWidth * scale < dHeight * scale
                ? dWidth * scale
                : dHeight * scale) *
            0.65;
        children.add(Positioned(
          left: (d.x - rect.left) * scale + startX,
          top: (d.y - rect.top) * scale + startY,
          width: dWidth * scale,
          height: dHeight * scale,
          child: Container(
            decoration: BoxDecoration(
              border: Border.all(
                color: Colors.grey,
                width: 1.0,
              ),
              color: display.value == i ? activeBgColor : Colors.white,
            ),
            child: Center(
                child: Text(
              '${i + 1}',
              style: TextStyle(
                color: display.value == i
                    ? activeTextColor
                    : _ToolbarTheme.inactiveColor,
                fontSize: fontSize,
                fontWeight: FontWeight.bold,
              ),
            )),
          ),
        ));
      }
      width.value = rect.width * scale + startX * 2;
      return SizedBox(
        width: width.value,
        height: height + startY * 2,
        child: Stack(
          children: children,
        ),
      );
    }

    return Stack(
      alignment: Alignment.center,
      children: [
        SizedBox(height: _ToolbarTheme.buttonSize),
        getMonitors(),
      ],
    );
  }

  onPressed(int i, PeerInfo pi, bool isMulti) {
    if (!isMulti) {
      // If show monitors in toolbar(`buildMultiMonitorMenu()`), then the menu will dismiss automatically.
      _menuDismissCallback(ffi);
    }
    RxInt display = CurrentDisplayState.find(id);
    if (display.value != i) {
      final isChooseDisplayToOpenInNewWindow = pi.isSupportMultiDisplay &&
          bind.sessionGetDisplaysAsIndividualWindows(
                  sessionId: ffi.sessionId) ==
              'Y';
      if (isChooseDisplayToOpenInNewWindow) {
        openMonitorInNewTabOrWindow(i, ffi.id, pi);
      } else {
        openMonitorInTheSameTab(i, ffi, pi, updateCursorPos: !isMulti);
      }
    }
  }
}

class _ControlMenu extends StatelessWidget {
  final String id;
  final FFI ffi;
  final ToolbarState state;
  _ControlMenu(
      {Key? key, required this.id, required this.ffi, required this.state})
      : super(key: key);

  @override
  Widget build(BuildContext context) {
    return _IconSubmenuButton(
        tooltip: 'Control Actions',
        icon: const RemoteToolbarIcon('bolt'),
        color: _ToolbarTheme.blueColor,
        hoverColor: _ToolbarTheme.hoverBlueColor,
        ffi: ffi,
        menuChildrenGetter: (_) => toolbarControls(context, id, ffi).map((e) {
              if (e.divider) {
                return Divider();
              } else {
                return MenuButton(
                    child: e.child,
                    onPressed: e.onPressed,
                    ffi: ffi,
                    trailingIcon: e.trailingIcon);
              }
            }).toList());
  }
}

class ScreenAdjustor {
  final String id;
  final FFI ffi;
  final VoidCallback cbExitFullscreen;
  window_size.Screen? _screen;
  Size? _waylandMaximizedWorkAreaSize;
  Rect? _waylandWorkAreaScreenFrame;
  double? _waylandWorkAreaScaleFactor;
  Rect? _x11WorkArea;
  Rect? _x11WorkAreaScreenFrame;
  double? _x11WorkAreaScaleFactor;

  ScreenAdjustor({
    required this.id,
    required this.ffi,
    required this.cbExitFullscreen,
  });

  bool get isFullscreen => stateGlobal.fullscreen.isTrue;
  int get windowId => stateGlobal.windowId;

  Future<bool?> isWindowMaximized() async {
    try {
      return await WindowController.fromWindowId(windowId).isMaximized();
    } catch (_) {
      // The delayed resolution callback may run after the window is disposed.
      return null;
    }
  }

  adjustWindow(BuildContext context) {
    return futureBuilder(
        future: isWindowCanBeAdjusted(context),
        hasData: (data) {
          final visible = data as bool;
          if (!visible) return Offstage();
          return Column(
            children: [
              MenuButton(
                  child: Text(translate('Adjust Window')),
                  onPressed: () => doAdjustWindow(context: context),
                  ffi: ffi),
              Divider(),
            ],
          );
        });
  }

  // Linux screen and work-area coordinates can use different units or become
  // unreliable across Wayland/X11 state changes, so normalize reported frames
  // and cache usable work-area measurements before sizing the window.

  Future<void> _updateLinuxWorkAreaCache({
    required window_size.Screen screen,
    required Rect wndRect,
    required bool isWayland,
    required bool isX11,
    required bool forMenu,
  }) async {
    if (isWayland &&
        (_waylandWorkAreaScreenFrame != screen.frame ||
            _waylandWorkAreaScaleFactor != screen.scaleFactor)) {
      _waylandMaximizedWorkAreaSize = null;
      _waylandWorkAreaScreenFrame = screen.frame;
      _waylandWorkAreaScaleFactor = screen.scaleFactor;
    }
    if (isWayland &&
        forMenu &&
        !isFullscreen &&
        await isWindowMaximized() == true) {
      _waylandMaximizedWorkAreaSize = wndRect.size;
    }
    if (isX11 &&
        (_x11WorkAreaScreenFrame != screen.frame ||
            _x11WorkAreaScaleFactor != screen.scaleFactor)) {
      _x11WorkArea = null;
      _x11WorkAreaScreenFrame = screen.frame;
      _x11WorkAreaScaleFactor = screen.scaleFactor;
    }
    if (isX11 && forMenu && !isFullscreen) {
      _x11WorkArea = screen.visibleFrame;
    }
  }

  Future<Rect?> _getEffectiveScreenFrame({
    required window_size.Screen screen,
    required bool isWayland,
    required bool isX11,
    required bool forMenu,
  }) async {
    Rect frameRect = screen.visibleFrame;
    if (isMacOS && forMenu && isFullscreen) {
      List<double>? workArea;
      try {
        workArea = await kMacOSPermChannel
            .invokeListMethod<double>('getMacOSWorkAreaSize');
      } catch (_) {
        return null;
      }
      if (workArea == null || workArea.length != 2) {
        return null;
      }
      frameRect = Rect.fromLTWH(
        frameRect.left,
        frameRect.top,
        workArea[0] < frameRect.width ? workArea[0] : frameRect.width,
        workArea[1] < frameRect.height ? workArea[1] : frameRect.height,
      );
    }
    final x11WorkArea = _x11WorkArea;
    if (isX11 &&
        forMenu &&
        isFullscreen &&
        x11WorkArea != null &&
        (x11WorkArea.width < frameRect.width ||
            x11WorkArea.height < frameRect.height)) {
      frameRect = x11WorkArea;
    }
    final screenScale = screen.scaleFactor;
    if (isWayland && screenScale > 1.01) {
      String monitorLayoutMode;
      try {
        monitorLayoutMode =
            await bind.mainGetCommon(key: 'gnome-monitor-layout-mode');
      } catch (_) {
        monitorLayoutMode = '';
      }
      if (monitorLayoutMode == 'physical') {
        frameRect = Rect.fromLTRB(
          frameRect.left / screenScale,
          frameRect.top / screenScale,
          frameRect.right / screenScale,
          frameRect.bottom / screenScale,
        );
      }
    }
    return frameRect;
  }

  Future<Rect?> _getAdjustedWindowFrame(Size mediaSize,
      {bool forMenu = false}) async {
    final screen = _screen;
    if (screen != null) {
      // Windows window frames use physical pixels while Flutter view sizes are
      // logical. macOS and Linux window frames use the same units as Flutter.
      double scale = isWindows ? screen.scaleFactor : 1.0;
      final Rect wndRect;
      try {
        wndRect = await WindowController.fromWindowId(windowId).getFrame();
      } catch (e) {
        debugPrint("Failed to get frame of window $windowId, it may be hidden");
        return null;
      }
      // On Windows, wndRect is GetWindowRect while mediaSize is GetClientRect.
      // https://stackoverflow.com/a/7561083
      double magicWidth =
          wndRect.right - wndRect.left - mediaSize.width * scale;
      double magicHeight =
          wndRect.bottom - wndRect.top - mediaSize.height * scale;
      final canvasModel = ffi.canvasModel;
      // canvasModel.scale is the rendered scale and already applies kIgnoreDpi.
      // Use it instead of the remote source resolution.
      final isWayland = isLinux && bind.mainCurrentIsWayland();
      final isX11 = isLinux && !isWayland;
      await _updateLinuxWorkAreaCache(
        screen: screen,
        wndRect: wndRect,
        isWayland: isWayland,
        isX11: isX11,
        forMenu: forMenu,
      );
      if (isWindows && forMenu && isFullscreen) {
        // desktop_multi_window's hidden title bar keeps 8 physical pixels on
        // each horizontal edge and at the bottom, plus up to 1px at the top.
        // Fullscreen removes these in WM_NCCALCSIZE, so predict the restored
        // frame's worst-case padding when deciding whether to show the menu.
        magicWidth = 16.0;
        magicHeight = 9.0;
      }
      double horizontalEdges;
      double verticalEdges;
      if (forMenu && (isLinux || ((isMacOS || isWindows) && isFullscreen))) {
        // Linux Adjust Window unmaximizes; macOS and Windows exit fullscreen
        // before resizing. Predict the restored normal-window edges when
        // deciding whether to show the menu item.
        final resizePadding = isLinux
            ? kDragToResizeAreaPaddingSize
            : 0.0;
        final windowEdge = kWindowBorderWidth + resizePadding;
        horizontalEdges = windowEdge * 2;
        verticalEdges = kDesktopRemoteTabBarHeight + windowEdge * 2;
      } else {
        horizontalEdges = CanvasModel.leftToEdge + CanvasModel.rightToEdge;
        verticalEdges = CanvasModel.topToEdge + CanvasModel.bottomToEdge;
      }
      final width = (canvasModel.getDisplayWidth() * canvasModel.scale +
                  horizontalEdges) *
              scale +
          magicWidth;
      final height =
          (canvasModel.getDisplayHeight() * canvasModel.scale + verticalEdges) *
                  scale +
              magicHeight;
      double left = wndRect.left + (wndRect.width - width) / 2;
      double top = wndRect.top + (wndRect.height - height) / 2;

      final frameRect = await _getEffectiveScreenFrame(
        screen: screen,
        isWayland: isWayland,
        isX11: isX11,
        forMenu: forMenu,
      );
      if (frameRect == null) {
        return null;
      }
      var availableSize = frameRect.size;
      if (isWayland && forMenu && _waylandMaximizedWorkAreaSize != null) {
        final cachedSize = _waylandMaximizedWorkAreaSize!;
        availableSize = Size(
          cachedSize.width < availableSize.width
              ? cachedSize.width
              : availableSize.width,
          cachedSize.height < availableSize.height
              ? cachedSize.height
              : availableSize.height,
        );
      }
      // A window frame cannot be smaller than its client area. Tolerate small
      // floating-point differences; larger negative values mean the native
      // frame and Flutter view metrics are not synchronized.
      if (magicWidth < -0.1 || magicHeight < -0.1) {
        return null;
      }
      // Reject implausibly small targets to avoid hiding the window.
      if (width < 300 || height < 300) {
        return null;
      }
      // The remote size may change after the menu is built. Reject targets
      // that exceed the available area.
      final exceedsScreen =
          width > availableSize.width || height > availableSize.height;
      if (exceedsScreen) {
        return null;
      }
      if (left < frameRect.left) {
        left = frameRect.left;
      }
      if (top < frameRect.top) {
        top = frameRect.top;
      }
      if ((left + width) > frameRect.right) {
        left = frameRect.right - width;
      }
      if ((top + height) > frameRect.bottom) {
        top = frameRect.bottom - height;
      }
      return Rect.fromLTWH(left, top, width, height);
    }
    return null;
  }

  Future<void> adjustWindowAfterResolutionChange({
    required PeerInfo peer,
    required int display,
    required String displayName,
    required Resolution requested,
  }) async {
    bool resolutionWasApplied() {
      final mode = peer.resolutionOfDisplay(display);
      return !ffi.closed &&
          !isFullscreen &&
          identical(ffi.ffiModel.pi, peer) &&
          peer.currentDisplay == display &&
          peer.tryGetDisplayIfNotAllDisplay()?.name == displayName &&
          mode?.width == requested.width &&
          mode?.height == requested.height;
    }

    if (!resolutionWasApplied() || !await isWindowCanBeAdjusted()) {
      return;
    }
    if (await isWindowMaximized() == false && resolutionWasApplied()) {
      await doAdjustWindow(stillApplies: resolutionWasApplied);
    }
  }

  Future<void> doAdjustWindow({
    BuildContext? context,
    bool Function()? stillApplies,
  }) async {
    // A resolution change is adjusted after a delay, when the menu context may
    // already be disposed. Each desktop_multi_window window has its own engine,
    // so that engine's first view is the current window.
    final views = WidgetsBinding.instance.platformDispatcher.views;
    if (context == null && views.isEmpty) {
      return;
    }
    final view = context != null ? View.of(context) : views.first;
    await updateScreen();
    if (_screen != null && stillApplies?.call() != false) {
      final wc = WindowController.fromWindowId(windowId);
      final wasFullscreen = isFullscreen;
      cbExitFullscreen();
      if (wasFullscreen) {
        // Wait for the native fullscreen exit to update the window frame.
        await Future.delayed(Duration(milliseconds: 700));
        await updateScreen();
      }
      if (isLinux) {
        final isMaximized = await isWindowMaximized();
        if (isMaximized == null || stillApplies?.call() == false) {
          return;
        }
        if (isMaximized == true) {
          // Only a manual adjustment may restore a maximized window.
          if (stillApplies != null) return;
          // setFrame may be ignored while the native window is maximized.
          try {
            await wc.unmaximize();
          } catch (_) {
            return;
          }
          stateGlobal.setMaximized(false);
          // Wait for the window manager and Flutter view metrics to reflect
          // the restored window before calculating and setting its frame.
          await Future.delayed(Duration(milliseconds: 300));
          await updateScreen();
        }
      }
      final mediaSize = MediaQueryData.fromView(view).size;
      final frame = await _getAdjustedWindowFrame(mediaSize);
      if (frame == null || stillApplies?.call() == false) {
        return;
      }
      try {
        await wc.setFrame(frame);
      } catch (_) {
        return;
      }
      stateGlobal.setMaximized(false);
    }
  }

  updateScreen() async {
    _screen = await _getCurrentScreen();
  }

  Future<window_size.Screen?> _getCurrentScreen() async {
    try {
      return (await window_size.getWindowInfo()).screen;
    } catch (e) {
      debugPrint('Failed to get current window screen: $e');
      return null;
    }
  }

  Future<bool> isWindowCanBeAdjusted([BuildContext? context]) async {
    if (isWeb) {
      return false;
    }
    // Capture the view before awaiting because the menu context may be disposed.
    final views = WidgetsBinding.instance.platformDispatcher.views;
    if (context == null && views.isEmpty) {
      return false;
    }
    final view = context != null ? View.of(context) : views.first;
    final mediaSize = MediaQueryData.fromView(view).size;
    final viewStyle =
        await bind.sessionGetViewStyle(sessionId: ffi.sessionId) ?? '';
    if (viewStyle != kRemoteViewStyleOriginal) {
      return false;
    }
    final remoteCount = RemoteCountState.find().value;
    if (remoteCount != 1) {
      return false;
    }
    await updateScreen();
    if (_screen == null) {
      return false;
    }
    return await _getAdjustedWindowFrame(mediaSize, forMenu: true) != null;
  }
}

class _DisplayMenu extends StatefulWidget {
  final String id;
  final FFI ffi;
  final ToolbarState state;
  final Function(bool) setFullscreen;
  final Widget pluginItem;
  _DisplayMenu(
      {Key? key,
      required this.id,
      required this.ffi,
      required this.state,
      required this.setFullscreen})
      : pluginItem = LocationItem.createLocationItem(
          id,
          ffi,
          kLocationClientRemoteToolbarDisplay,
          true,
        ),
        super(key: key);

  @override
  State<_DisplayMenu> createState() => _DisplayMenuState();
}

class _DisplayMenuState extends State<_DisplayMenu> {
  final RxInt _customPercent = 100.obs;
  late final ScreenAdjustor _screenAdjustor = ScreenAdjustor(
    id: widget.id,
    ffi: widget.ffi,
    cbExitFullscreen: () => widget.setFullscreen(false),
  );

  int get windowId => stateGlobal.windowId;
  Map<String, bool> get perms => widget.ffi.ffiModel.permissions;
  PeerInfo get pi => widget.ffi.ffiModel.pi;
  FfiModel get ffiModel => widget.ffi.ffiModel;
  FFI get ffi => widget.ffi;
  String get id => widget.id;

  @override
  void initState() {
    super.initState();
    // Initialize custom percent from stored option once
    WidgetsBinding.instance.addPostFrameCallback((_) async {
      try {
        final v = await getSessionCustomScalePercent(widget.ffi.sessionId);
        if (_customPercent.value != v) {
          _customPercent.value = v;
        }
      } catch (_) {}
    });
  }

  @override
  Widget build(BuildContext context) {
    final colorScheme = Theme.of(context).colorScheme;
    menuChildrenGetter(_IconSubmenuButtonState state) {
      final menuChildren = <Widget>[
        _screenAdjustor.adjustWindow(context),
        viewStyle(customPercent: _customPercent),
        scrollStyle(state, colorScheme),
        imageQuality(),
        if (versionCmp(pi.version, '1.2.0') >= 0) frameRate(),
        codec(),
        if (ffi.connType == ConnType.defaultConn)
          _ResolutionsMenu(
            id: widget.id,
            ffi: widget.ffi,
            screenAdjustor: _screenAdjustor,
          ),
        if (ffi.connType == ConnType.defaultConn &&
            ffiModel.clientRotationSupported)
          rotation(),
        if (showVirtualDisplayMenu(ffi) && ffi.connType == ConnType.defaultConn)
          _SubmenuButton(
            ffi: widget.ffi,
            menuChildren: getVirtualDisplayMenuChildren(ffi, id, null),
            child: Text(translate("Virtual display")),
          ),
        if (ffi.connType == ConnType.defaultConn) cursorToggles(),
        Divider(),
        toggles(),
      ];
      // privacy mode
      final privacyModeState = PrivacyModeState.find(id);
      if (ffi.connType == ConnType.defaultConn &&
          (pi.features.privacyMode || privacyModeState.isNotEmpty) &&
          (ffiModel.keyboard || privacyModeState.isNotEmpty)) {
        final privacyModeList =
            toolbarPrivacyMode(privacyModeState, context, id, ffi);
        if (privacyModeList.length == 1) {
          menuChildren.add(CkbMenuButton(
              value: privacyModeList[0].value,
              onChanged: privacyModeList[0].onChanged,
              child: privacyModeList[0].child,
              ffi: ffi));
        } else if (privacyModeList.length > 1) {
          menuChildren.addAll([
            Divider(),
            _SubmenuButton(
                ffi: widget.ffi,
                child: Text(translate('Privacy mode')),
                menuChildren: privacyModeList
                    .map((e) => CkbMenuButton(
                        value: e.value,
                        onChanged: e.onChanged,
                        child: e.child,
                        ffi: ffi))
                    .toList()),
          ]);
        }
      }
      if (ffi.connType == ConnType.defaultConn) {
        menuChildren.add(widget.pluginItem);
      }
      return menuChildren;
    }

    return _IconSubmenuButton(
      tooltip: 'Display Settings',
      icon: const RemoteToolbarIcon('device-desktop'),
      showChevron: true,
      ffi: widget.ffi,
      color: _ToolbarTheme.blueColor,
      hoverColor: _ToolbarTheme.hoverBlueColor,
      menuChildrenGetter: menuChildrenGetter,
    );
  }

  viewStyle({required RxInt customPercent}) {
    return futureBuilder(
        future: toolbarViewStyle(context, widget.id, widget.ffi),
        hasData: (data) {
          final v = data as List<TRadioMenu<String>>;
          final bool isCustomSelected = v.isNotEmpty
              ? v.first.groupValue == kRemoteViewStyleCustom
              : false;
          return Column(children: [
            ...v.map((e) {
              final isCustom = e.value == kRemoteViewStyleCustom;
              final child =
                  isCustom ? Text(translate('Scale custom')) : e.child;
              // Whether the current selection is already custom
              final bool isGroupCustomSelected =
                  e.groupValue == kRemoteViewStyleCustom;
              // Keep menu open when switching INTO custom so the slider is visible immediately
              final bool keepOpenForThisItem =
                  isCustom && !isGroupCustomSelected;
              return RdoMenuButton<String>(
                  value: e.value,
                  groupValue: e.groupValue,
                  onChanged: (value) {
                    // Perform the original change
                    e.onChanged?.call(value);
                    // Only force a rebuild when we keep the menu open to reveal the slider
                    if (keepOpenForThisItem) {
                      setState(() {});
                    }
                  },
                  child: child,
                  ffi: ffi,
                  // When entering custom, keep submenu open to show the slider controls
                  closeOnActivate: !keepOpenForThisItem);
            }).toList(),
            // Only show a divider when custom is NOT selected
            if (!isCustomSelected) Divider(),
            _customControlsIfCustomSelected(
                onChanged: (v) => customPercent.value = v),
          ]);
        });
  }

  Widget _customControlsIfCustomSelected({ValueChanged<int>? onChanged}) {
    return futureBuilder(future: () async {
      final current = await bind.sessionGetViewStyle(sessionId: ffi.sessionId);
      return current == kRemoteViewStyleCustom;
    }(), hasData: (data) {
      final isCustom = data as bool;
      return AnimatedSwitcher(
        duration: Duration(milliseconds: 220),
        switchInCurve: Curves.easeOut,
        switchOutCurve: Curves.easeIn,
        child: isCustom
            ? _CustomScaleMenuControls(ffi: ffi, onChanged: onChanged)
            : SizedBox.shrink(),
      );
    });
  }

  scrollStyle(_IconSubmenuButtonState state, ColorScheme colorScheme) {
    return futureBuilder(future: () async {
      final viewStyle =
          await bind.sessionGetViewStyle(sessionId: ffi.sessionId) ?? '';
      final visible = viewStyle == kRemoteViewStyleOriginal ||
          viewStyle == kRemoteViewStyleCustom;
      final scrollStyle =
          await bind.sessionGetScrollStyle(sessionId: ffi.sessionId) ?? '';
      final edgeScrollEdgeThickness = await bind
          .sessionGetEdgeScrollEdgeThickness(sessionId: ffi.sessionId);
      return {
        'visible': visible,
        'scrollStyle': scrollStyle,
        'edgeScrollEdgeThickness': edgeScrollEdgeThickness,
      };
    }(), hasData: (data) {
      final visible = data['visible'] as bool;
      if (!visible) return Offstage();
      final groupValue = data['scrollStyle'] as String;
      final edgeScrollEdgeThickness = data['edgeScrollEdgeThickness'] as int;

      onChangeScrollStyle(String? value) async {
        if (value == null) return;
        await bind.sessionSetScrollStyle(
            sessionId: ffi.sessionId, value: value);
        widget.ffi.canvasModel.updateScrollStyle();
        state.setState(() {});
      }

      onChangeEdgeScrollEdgeThickness(double? value) async {
        if (value == null) return;
        final newThickness = value.round();
        await bind.sessionSetEdgeScrollEdgeThickness(
            sessionId: ffi.sessionId, value: newThickness);
        widget.ffi.canvasModel.updateEdgeScrollEdgeThickness(newThickness);
        state.setState(() {});
      }

      return Obx(() => Column(children: [
            RdoMenuButton<String>(
              child: Text(translate('ScrollAuto')),
              value: kRemoteScrollStyleAuto,
              groupValue: groupValue,
              onChanged: widget.ffi.canvasModel.imageOverflow.value
                  ? (value) => onChangeScrollStyle(value)
                  : null,
              closeOnActivate: groupValue != kRemoteScrollStyleEdge,
              ffi: widget.ffi,
            ),
            RdoMenuButton<String>(
              child: Text(translate('Scrollbar')),
              value: kRemoteScrollStyleBar,
              groupValue: groupValue,
              onChanged: widget.ffi.canvasModel.imageOverflow.value
                  ? (value) => onChangeScrollStyle(value)
                  : null,
              closeOnActivate: groupValue != kRemoteScrollStyleEdge,
              ffi: widget.ffi,
            ),
            if (!isWeb) ...[
              RdoMenuButton<String>(
                child: Text(translate('ScrollEdge')),
                value: kRemoteScrollStyleEdge,
                groupValue: groupValue,
                closeOnActivate: false,
                onChanged: widget.ffi.canvasModel.imageOverflow.value
                    ? (value) => onChangeScrollStyle(value)
                    : null,
                ffi: widget.ffi,
              ),
              Offstage(
                  offstage: groupValue != kRemoteScrollStyleEdge,
                  child: EdgeThicknessControl(
                    value: edgeScrollEdgeThickness.toDouble(),
                    onChanged: onChangeEdgeScrollEdgeThickness,
                    colorScheme: colorScheme,
                  )),
            ],
            Divider(),
          ]));
    });
  }

  /// Client-side view and panel rotation. Both are local: the remote display
  /// is never rotated. Shown for single-display sessions (for example a
  /// tablet with a physically rotated panel that reports "normal" orientation
  /// to the compositor). The view rotation only changes how the frame is
  /// drawn; the panel orientation is the peer's pointer space and is used for
  /// input, so the two can differ.
  rotation() {
    return Obx(() {
      final viewValue = 'view:${ffiModel.clientRotation.value}';
      final panelValue = 'panel:${ffiModel.panelRotation.value}';
      Widget groupLabel(String key) => MenuButton(
            child: Text(
              translate(key),
              style: const TextStyle(fontWeight: FontWeight.bold),
            ),
          );
      return _SubmenuButton(
        ffi: widget.ffi,
        child: Text(translate('Rotation')),
        menuChildren: [
          groupLabel('View'),
          for (final angle in const [0, 90, 180, 270])
            RdoMenuButton<String>(
              value: 'view:$angle',
              groupValue: viewValue,
              onChanged: _changeViewRotation,
              child: Text(translate(_rotationLabel(angle))),
              ffi: ffi,
            ),
          Divider(),
          groupLabel('Panel'),
          for (final angle in const [0, 90, 180, 270])
            RdoMenuButton<String>(
              value: 'panel:$angle',
              groupValue: panelValue,
              onChanged: _changePanelRotation,
              child: Text(translate(_rotationLabel(angle))),
              ffi: ffi,
            ),
        ],
      );
    });
  }

  static String _rotationLabel(int angle) {
    switch (angle) {
      case 90:
        return 'Rotate 90° clockwise';
      case 180:
        return 'Rotate 180°';
      case 270:
        return 'Rotate 270° clockwise';
      default:
        return 'No rotation';
    }
  }

  void _changeViewRotation(String? value) {
    ffiModel.setClientRotation(_rotationFromValue(value));
  }

  void _changePanelRotation(String? value) {
    ffiModel.setPanelRotation(_rotationFromValue(value));
  }

  static int _rotationFromValue(String? value) =>
      int.tryParse(value?.split(':').last ?? '0') ?? 0;

  imageQuality() {
    return futureBuilder(
        future: toolbarImageQuality(context, widget.id, widget.ffi),
        hasData: (data) {
          final v = data as List<TRadioMenu<String>>;
          return _SubmenuButton(
            ffi: widget.ffi,
            child: Text(translate('Image Quality')),
            menuChildren: v
                .map((e) => RdoMenuButton<String>(
                    value: e.value,
                    groupValue: e.groupValue,
                    onChanged: e.onChanged,
                    child: e.child,
                    ffi: ffi))
                .toList(),
          );
        });
  }

  Widget frameRate() {
    return futureBuilder(
      future: bind
          .sessionGetOption(sessionId: ffi.sessionId, arg: 'custom-fps')
          .then((value) => value ?? ''),
      hasData: (data) {
        final fps = (int.tryParse(data as String) ?? kDefaultFps.toInt())
            .clamp(kMinFps.toInt(), kMaxFps.toInt())
            .toInt();
        final choices = <int>{30, 60, 90, 120, fps}.toList()..sort();
        return _SubmenuButton(
          ffi: ffi,
          child: Text('${translate('FPS')} · $fps'),
          menuChildren: [
            for (final value in choices)
              RdoMenuButton<int>(
                value: value,
                groupValue: fps,
                onChanged: (selected) {
                  if (selected != null) {
                    unawaited(bind.sessionSetCustomFps(
                      sessionId: ffi.sessionId,
                      fps: selected,
                    ));
                  }
                },
                child: Text('$value'),
                ffi: ffi,
              ),
          ],
        );
      },
    );
  }

  codec() {
    return futureBuilder(
        future: toolbarCodec(context, id, ffi),
        hasData: (data) {
          final v = data as List<TRadioMenu<String>>;
          if (v.isEmpty) return Offstage();

          return _SubmenuButton(
              ffi: widget.ffi,
              child: Text(translate('Codec')),
              menuChildren: v
                  .map((e) => RdoMenuButton(
                      value: e.value,
                      groupValue: e.groupValue,
                      onChanged: e.onChanged,
                      child: e.child,
                      ffi: ffi))
                  .toList());
        });
  }

  cursorToggles() {
    return futureBuilder(
        future: toolbarCursor(context, id, ffi),
        hasData: (data) {
          final v = data as List<TToggleMenu>;
          if (v.isEmpty) return Offstage();
          return Column(children: [
            Divider(),
            ...v
                .map((e) => CkbMenuButton(
                    value: e.value,
                    onChanged: e.onChanged,
                    child: e.child,
                    ffi: ffi))
                .toList(),
          ]);
        });
  }

  toggles() {
    return futureBuilder(
        future: toolbarDisplayToggle(context, id, ffi),
        hasData: (data) {
          final v = data as List<TToggleMenu>;
          if (v.isEmpty) return Offstage();
          return Column(
              children: v
                  .map((e) => CkbMenuButton(
                      value: e.value,
                      onChanged: e.onChanged,
                      child: e.child,
                      ffi: ffi))
                  .toList());
        });
  }
}

class _CustomScaleMenuControls extends StatefulWidget {
  final FFI ffi;
  final ValueChanged<int>? onChanged;
  const _CustomScaleMenuControls({Key? key, required this.ffi, this.onChanged})
      : super(key: key);

  @override
  State<_CustomScaleMenuControls> createState() =>
      _CustomScaleMenuControlsState();
}

class _CustomScaleMenuControlsState
    extends CustomScaleControls<_CustomScaleMenuControls> {
  @override
  FFI get ffi => widget.ffi;

  @override
  ValueChanged<int>? get onScaleChanged => widget.onChanged;

  @override
  Widget build(BuildContext context) {
    final colorScheme = Theme.of(context).colorScheme;
    const smallBtnConstraints = BoxConstraints(minWidth: 28, minHeight: 28);

    final sliderControl = SliderTheme(
      data: SliderTheme.of(context).copyWith(
        activeTrackColor: colorScheme.primary,
        thumbColor: colorScheme.primary,
        overlayColor: colorScheme.primary.withOpacity(0.1),
        showValueIndicator: ShowValueIndicator.never,
        thumbShape: _RectValueThumbShape(
          min: CustomScaleControls.minPercent.toDouble(),
          max: CustomScaleControls.maxPercent.toDouble(),
          width: 52,
          height: 24,
          radius: 4,
          displayValueForNormalized: (t) => mapPosToPercent(t),
        ),
      ),
      child: SafeSlider(
        value: scalePos,
        min: 0.0,
        max: 1.0,
        semanticLabel: translate('Custom scale slider'),
        semanticFormatterCallback: (_) => '$scaleValue%',
        thumbText: '$scaleValue%',
        // Use a wide range of divisions (calculated as (CustomScaleControls.maxPercent - CustomScaleControls.minPercent)) to provide ~1% precision increments.
        // This allows users to set precise scale values. Lower values would require more fine-tuning via the +/- buttons, which is undesirable for big ranges.
        divisions:
            (CustomScaleControls.maxPercent - CustomScaleControls.minPercent)
                .round(),
        onChanged: onSliderChanged,
      ),
    );

    return Column(children: [
      Padding(
        padding: const EdgeInsets.symmetric(horizontal: 12.0),
        child: Row(children: [
          Tooltip(
            message: translate('Decrease'),
            child: IconButton(
              iconSize: 16,
              padding: EdgeInsets.all(1),
              constraints: smallBtnConstraints,
              icon: const Icon(Icons.remove),
              onPressed: () => nudgeScale(-1),
            ),
          ),
          Expanded(child: sliderControl),
          Tooltip(
            message: translate('Increase'),
            child: IconButton(
              iconSize: 16,
              padding: EdgeInsets.all(1),
              constraints: smallBtnConstraints,
              icon: const Icon(Icons.add),
              onPressed: () => nudgeScale(1),
            ),
          ),
        ]),
      ),
      Divider(),
    ]);
  }
}

// Lightweight rectangular thumb that paints the current percentage.
// Stateless and uses only SliderTheme colors; avoids allocations beyond a TextPainter per frame.
class _RectValueThumbShape extends SliderComponentShape {
  final double min;
  final double max;
  final double width;
  final double height;
  final double radius;
  final String unit;
  // Optional mapper to compute display value from normalized position [0,1]
  // If null, falls back to linear interpolation between min and max.
  final int Function(double normalized)? displayValueForNormalized;

  const _RectValueThumbShape({
    required this.min,
    required this.max,
    required this.width,
    required this.height,
    required this.radius,
    this.displayValueForNormalized,
    this.unit = '%',
  });

  @override
  Size getPreferredSize(bool isEnabled, bool isDiscrete) {
    return Size(width, height);
  }

  @override
  void paint(
    PaintingContext context,
    Offset center, {
    required Animation<double> activationAnimation,
    required Animation<double> enableAnimation,
    required bool isDiscrete,
    required TextPainter labelPainter,
    required RenderBox parentBox,
    required SliderThemeData sliderTheme,
    required TextDirection textDirection,
    required double value,
    required double textScaleFactor,
    required Size sizeWithOverflow,
  }) {
    final Canvas canvas = context.canvas;

    // Resolve color based on enabled/disabled animation, with safe fallbacks.
    final ColorTween colorTween = ColorTween(
      begin: sliderTheme.disabledThumbColor,
      end: sliderTheme.thumbColor,
    );
    final Color? evaluatedColor = colorTween.evaluate(enableAnimation);
    final Color? thumbColor = sliderTheme.thumbColor;
    final Color fillColor = evaluatedColor ?? thumbColor ?? Colors.blueAccent;

    final RRect rrect = RRect.fromRectAndRadius(
      Rect.fromCenter(center: center, width: width, height: height),
      Radius.circular(radius),
    );
    final Paint paint = Paint()..color = fillColor;
    canvas.drawRRect(rrect, paint);

    // Compute displayed value from normalized slider value.
    final int displayValue = displayValueForNormalized != null
        ? displayValueForNormalized!(value)
        : (min + value * (max - min)).round();
    final TextSpan span = TextSpan(
      text: '$displayValue$unit',
      style: const TextStyle(
        color: Colors.white,
        fontSize: 12,
        fontWeight: FontWeight.w600,
      ),
    );
    final TextPainter tp = TextPainter(
      text: span,
      textAlign: TextAlign.center,
      textDirection: textDirection,
    );
    tp.layout(maxWidth: width - 4);
    tp.paint(
        canvas, Offset(center.dx - tp.width / 2, center.dy - tp.height / 2));
  }
}

class _ResolutionsMenu extends StatefulWidget {
  final String id;
  final FFI ffi;
  final ScreenAdjustor screenAdjustor;

  const _ResolutionsMenu({
    Key? key,
    required this.id,
    required this.ffi,
    required this.screenAdjustor,
  }) : super(key: key);

  @override
  State<_ResolutionsMenu> createState() => _ResolutionsMenuState();
}

const double _kCustomResolutionEditingWidth = 42;
const _kCustomResolutionValue = 'custom';

class LocalMonitorSettings {
  final Resolution resolution;
  final Resolution? pixelResolution;
  final int scalePercent;

  const LocalMonitorSettings({
    required this.resolution,
    required this.pixelResolution,
    required this.scalePercent,
  });

  Resolution? get virtualMode {
    final mode = pixelResolution;
    return mode != null && _isVirtualDisplayMode(mode) ? mode : null;
  }
}

@visibleForTesting
Resolution? monitorResolutionForWindow(
  window_size.Screen screen, {
  required bool x11,
  bool macPixels = false,
}) {
  // Windows reports pixels. Scale X11 coordinates and macOS points when the
  // destination expects the local backing pixels.
  final scale =
      (x11 || macPixels) && screen.scaleFactor > 0 ? screen.scaleFactor : 1.0;
  final size = screen.frame.size * scale;
  if (!size.isFinite || size.isEmpty) return null;
  return Resolution(size.width.round(), size.height.round());
}

bool _isVirtualDisplayMode(Resolution mode) =>
    mode.width > 0 &&
    mode.width <= 8192 &&
    mode.height > 0 &&
    mode.height <= 8192;

@visibleForTesting
LocalMonitorSettings? monitorSettingsForWindow(
  window_size.Screen screen, {
  required bool x11,
  required bool macPixels,
}) {
  final resolution = monitorResolutionForWindow(screen, x11: x11);
  if (resolution == null) return null;
  final pixelResolution = macPixels
      ? monitorResolutionForWindow(screen, x11: false, macPixels: true)
      : resolution;
  final scale = screen.scaleFactor * 100;
  return LocalMonitorSettings(
    resolution: resolution,
    pixelResolution: pixelResolution,
    scalePercent: scale >= 50 && scale <= 500 ? scale.round() : 0,
  );
}

@visibleForTesting
LocalMonitorSettings? monitorSettingsForWaylandWindow(
  window_size.Screen screen,
  List<Map<String, dynamic>> modes, {
  required bool physicalLayout,
}) {
  final settings = monitorSettingsForWindow(
    screen,
    x11: false,
    macPixels: false,
  );
  if (settings == null) return null;
  final frame = screen.frame;
  final matches = <(int, int, int)>{};
  for (final mode in modes) {
    if (mode['x'] != frame.left || mode['y'] != frame.top) continue;
    final width = mode['width'];
    final height = mode['height'];
    if (width is! int || height is! int || width <= 0 || height <= 0) continue;
    final logicalSize = switch (mode['logical_size']) {
      [int w, int h] when w > 0 && h > 0 => (w, h),
      _ => null,
    };
    final quarterTurn = mode['transform'] == 90 || mode['transform'] == 270;
    // Some compositors already apply the rotation to their reported mode.
    final logicalOrientation = logicalSize?.$1.compareTo(logicalSize.$2) ?? 0;
    final alreadyOriented = logicalOrientation == 0
        ? frame.width == width && frame.height == height
        : width.compareTo(height) == logicalOrientation;
    final (pixelsWide, pixelsHigh) = quarterTurn && !alreadyOriented
        ? (height, width)
        : (width, height);
    final (logicalWide, logicalHigh) = logicalSize ?? (pixelsWide, pixelsHigh);
    final logicalFrame =
        frame.width == logicalWide && frame.height == logicalHigh;
    final physicalFrame =
        frame.width == pixelsWide && frame.height == pixelsHigh;
    if (!logicalFrame && !physicalFrame) continue;
    var scalePercent = settings.scalePercent;
    if (logicalWide != pixelsWide || logicalHigh != pixelsHigh) {
      final horizontal = pixelsWide / logicalWide;
      final vertical = pixelsHigh / logicalHigh;
      // Wayland rounds logical sizes to whole pixels.
      final scale = (horizontal + vertical) * 50;
      if ((horizontal - vertical).abs() < 0.02 && scale >= 50 && scale <= 500) {
        scalePercent = scale.round();
      }
    }
    matches.add((pixelsWide, pixelsHigh, scalePercent));
  }

  // An ambiguous or unavailable mode can still use GDK's integer scale.
  final fallbackScale = physicalLayout || settings.scalePercent == 0
      ? 1.0
      : screen.scaleFactor;
  final (width, height, scalePercent) = matches.length == 1
      ? matches.single
      : (
          (frame.width * fallbackScale).round(),
          (frame.height * fallbackScale).round(),
          settings.scalePercent,
        );
  return LocalMonitorSettings(
    resolution: settings.resolution,
    pixelResolution: Resolution(width, height),
    scalePercent: scalePercent,
  );
}

@visibleForTesting
Resolution? matchingLocalResolution(
  LocalMonitorSettings? monitor,
  PeerInfo peer,
) {
  if (monitor == null) return null;
  final target = peer.platform == kPeerPlatformWindows
      ? monitor.pixelResolution ?? monitor.resolution
      : monitor.resolution;
  if (peer.tryGetDisplayIfNotAllDisplay()?.isVirtualDisplayResolution == true) {
    return target;
  }
  for (final mode in peer.resolutions) {
    if (mode.width == target.width && mode.height == target.height) return mode;
  }
  return null;
}

@visibleForTesting
Future<void> applyMatchingLocalResolution(
  PeerInfo peer,
  int displayIndex,
  String displayName, {
  required Future<LocalMonitorSettings?> Function() readMonitor,
  required Future<void> Function(Resolution) applyResolution,
}) async {
  bool isTargetSelected() =>
      peer.currentDisplay == displayIndex &&
      peer.tryGetDisplayIfNotAllDisplay()?.name == displayName;

  if (!isTargetSelected()) return;
  final monitor = await readMonitor();
  if (!isTargetSelected()) return;
  final resolution = matchingLocalResolution(monitor, peer);
  if (resolution != null) await applyResolution(resolution);
}

@visibleForTesting
({Resolution mode, int scalePercent})? matchingVirtualDisplaySettings(
  LocalMonitorSettings? monitor,
  PeerInfo peer,
  String displayName,
) {
  final mode = monitor?.virtualMode;
  if (monitor == null || mode == null || !peer.supportsVirtualDisplayMode) {
    return null;
  }
  if (displayName.isNotEmpty &&
      (!peer.isAmyuniVirtualDisplay(displayName) ||
          peer.tryGetDisplayIfNotAllDisplay()?.name != displayName)) {
    return null;
  }
  return (
    mode: mode,
    scalePercent: peer.supportsVirtualDisplayScale ? monitor.scalePercent : 0,
  );
}

@visibleForTesting
Resolution? localModeForNewVirtualDisplay(
  LocalMonitorSettings? monitor,
  PeerInfo peer,
) {
  final settings = matchingVirtualDisplaySettings(monitor, peer, '');
  if (settings == null ||
      peer.isAmyuniVirtualDisplay(
        peer.tryGetDisplayIfNotAllDisplay()?.name ?? '',
      )) {
    return null;
  }
  if (settings.scalePercent == 0 &&
      matchingLocalResolution(monitor, peer) != null) {
    return null;
  }
  return settings.mode;
}

@visibleForTesting
List<Resolution> virtualDisplayModes(Resolution? unmatchedLocalMode) {
  final ultraHd = Resolution(3840, 2160);
  final local = unmatchedLocalMode;
  return [
    if (local != null &&
        _isVirtualDisplayMode(local) &&
        (local.width != ultraHd.width || local.height != ultraHd.height))
      local,
    ultraHd,
  ];
}

@visibleForTesting
class WindowsDisplaySettings extends StatefulWidget {
  const WindowsDisplaySettings({
    super.key,
    required this.localMode,
    required this.localScale,
    this.currentMode,
    this.supportedModes = const [],
    this.physicalDisplay = false,
  }) : assert(!physicalDisplay || currentMode != null);

  final Resolution? localMode;
  final int localScale;
  final Resolution? currentMode;
  final List<Resolution> supportedModes;
  final bool physicalDisplay;

  @override
  State<WindowsDisplaySettings> createState() => _WindowsDisplaySettingsState();
}

class _WindowsDisplaySettingsState extends State<WindowsDisplaySettings> {
  late final _supportedModes =
      widget.supportedModes.where(_validMode).toList();
  bool _validMode(Resolution mode) => widget.physicalDisplay
      ? mode.width > 0 && mode.height > 0
      : _isVirtualDisplayMode(mode);
  late final _modes = {
    for (final mode in [
      if (_supportedModes.isEmpty && !widget.physicalDisplay) ...[
        Resolution(1920, 1080),
        Resolution(2560, 1440),
        ...virtualDisplayModes(widget.localMode),
      ] else
        ..._supportedModes,
      if (widget.currentMode case final mode? when _validMode(mode))
        mode,
    ])
      (mode.width, mode.height): mode,
  }.values.toList();
  bool get _editing => widget.currentMode != null;
  Resolution? get _initialMode => widget.currentMode ?? widget.localMode;
  late Resolution _mode = _modes.firstWhere(
        (mode) =>
            mode.width == _initialMode?.width &&
            mode.height == _initialMode?.height,
        orElse: () => _modes.first,
      );
  late int _scale = _editing || widget.localScale == 0 ? 0 : -1;
  bool _preferImageQuality = true;

  @override
  Widget build(BuildContext context) {
    String label(String zh, String en) => subnetText(context, zh, en);
    final localScale = widget.localScale;
    return AlertDialog(
      title: Text(widget.physicalDisplay
          ? label('分辨率与缩放', 'Resolution and scaling')
          : label('虚拟屏设置', 'Virtual display settings')),
      content: SizedBox(
        width: 380,
        child: SingleChildScrollView(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              Text(label('分辨率', 'Resolution')),
              DropdownButton<Resolution>(
                value: _mode,
                isExpanded: true,
                items: [
                  for (final mode in _modes)
                    DropdownMenuItem(
                      value: mode,
                      child: Text('${mode.width} × ${mode.height}'),
                    ),
                ],
                onChanged: (mode) {
                  if (mode != null) setState(() => _mode = mode);
                },
              ),
              const SizedBox(height: 12),
              Text(label('远端 Windows 缩放', 'Remote Windows scaling')),
              DropdownButton<int>(
                value: _scale,
                isExpanded: true,
                items: [
                  if (localScale != 0)
                    DropdownMenuItem(
                      value: -1,
                      child: Text(label('使用本机缩放（$localScale%）',
                          'Match this device ($localScale%)')),
                    ),
                  DropdownMenuItem(
                    value: 0,
                    child: Text(label('保留远端缩放', 'Keep the remote scale')),
                  ),
                  for (final percent in [100, 125, 150, 175, 200, 225, 250,
                    300, 350, 400, 450, 500])
                    DropdownMenuItem(value: percent, child: Text('$percent%')),
                ],
                onChanged: (percent) {
                  if (percent != null) setState(() => _scale = percent);
                },
              ),
              const SizedBox(height: 12),
              if (widget.physicalDisplay)
                Text(
                  label('缩放会改变远端的文字和窗口大小。最后一个远程连接断开后将尝试恢复原设置。',
                      'Scaling changes text and window sizes on the remote monitor. SubnetDesk will try to restore its settings when the last session ends.'),
                  style: Theme.of(context).textTheme.bodySmall,
                )
              else ...[
                Text(label('画质', 'Image Quality')),
                DropdownButton<bool>(
                  value: _preferImageQuality,
                  isExpanded: true,
                  items: [
                    DropdownMenuItem(
                      value: true,
                      child: Text(label('画质优先', 'Good image quality')),
                    ),
                    DropdownMenuItem(
                      value: false,
                      child: Text(label('保留当前画质', 'Keep current quality')),
                    ),
                  ],
                  onChanged: (value) {
                    if (value != null) setState(() => _preferImageQuality = value);
                  },
                ),
              ],
            ],
          ),
        ),
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.of(context).pop(),
          child: Text(label('取消', 'Cancel')),
        ),
        FilledButton(
          onPressed: () => Navigator.of(context).pop((
            resolution: _mode,
            scalePercent: _scale == -1 ? localScale : _scale,
            preferImageQuality: !widget.physicalDisplay && _preferImageQuality,
          )),
          child: Text(_editing
              ? label('应用', 'Apply')
              : label('打开虚拟屏', 'Open virtual display')),
        ),
      ],
    );
  }
}

class _ResolutionsMenuState extends State<_ResolutionsMenu> {
  String _groupValue = '';
  LocalMonitorSettings? _localMonitor;
  int _monitorQuery = 0;

  late final TextEditingController _customWidth =
      TextEditingController(text: _currentResolution?.width.toString() ?? '');
  late final TextEditingController _customHeight =
      TextEditingController(text: _currentResolution?.height.toString() ?? '');

  FFI get ffi => widget.ffi;
  PeerInfo get pi => widget.ffi.ffiModel.pi;
  FfiModel get ffiModel => widget.ffi.ffiModel;
  List<Resolution> get resolutions => pi.resolutions;
  Resolution? get _currentResolution =>
      pi.resolutionOfDisplay(pi.currentDisplay);

  bool _matchesCurrentResolution(int width, int height) {
    final current = _currentResolution;
    return current?.width == width && current?.height == height;
  }

  @override
  Widget build(BuildContext context) {
    final isVirtualDisplay = ffiModel.isVirtualDisplayResolution;
    final canOpenVirtualDisplay =
        context.watch<FfiModel>().canOpenVirtualDisplay;
    final physical = ffiModel.canConfigurePhysicalDisplay;
    final visible = ffiModel.keyboard &&
        (isVirtualDisplay ||
            resolutions.length > 1 ||
            canOpenVirtualDisplay ||
            physical) &&
        pi.currentDisplay != kAllDisplayValue;
    if (!visible) return Offstage();
    final showOriginalBtn =
        ffiModel.isOriginalResolutionSet && !ffiModel.isOriginalResolution;
    final selectedName = pi.tryGetDisplayIfNotAllDisplay()?.name ?? '';
    final matchingVirtualDisplay =
        canOpenVirtualDisplay && selectedName.isNotEmpty
        ? matchingVirtualDisplaySettings(_localMonitor, pi, selectedName)
        : null;
    final fitLocal = _getBestFitResolution();
    final needsLocalResize = fitLocal != null &&
        !_matchesCurrentResolution(fitLocal.width, fitLocal.height);
    final showFitLocalBtn = matchingVirtualDisplay != null || needsLocalResize;
    _setGroupValue();
    return _SubmenuButton(
      ffi: widget.ffi,
      onOpen: () => unawaited(_refreshLocalResolution()),
      menuChildren: <Widget>[
            if (physical)
              MenuButton(
                ffi: ffi,
                onPressed: _canChangeDisplay()
                    ? () => _showDisplaySettings(context,
                        selected: pi.tryGetDisplayIfNotAllDisplay(),
                        physicalDisplay: true)
                    : null,
                child: Text(subnetText(
                    context, '调整当前屏幕', 'Configure this monitor')),
              ),
            _OriginalResolutionMenuButton(context, showOriginalBtn),
            if (matchingVirtualDisplay != null)
              MenuButton(
                ffi: ffi,
                onPressed: _canChangeDisplay()
                    ? () => _openMatchingVirtualDisplay(
                          displayName: selectedName,
                        )
                    : null,
                child: Text(
                  subnetText(
                    context,
                    '当前虚拟屏 · 匹配本机分辨率和缩放',
                    'This virtual display · Match local resolution and scale',
                  ),
                ),
              )
            else if (fitLocal != null && needsLocalResize)
              _FitLocalResolutionMenuButton(fitLocal),
            if (canOpenVirtualDisplay)
              ..._virtualDisplayModeButtons(
                context,
                localModeForNewVirtualDisplay(_localMonitor, pi),
              ),
            _customResolutionMenuButton(context, isVirtualDisplay),
            _menuDivider(showOriginalBtn, showFitLocalBtn, isVirtualDisplay),
          ] +
          _supportedResolutionMenuButtons(),
      child: Text(physical || pi.supportsVirtualDisplayScale
          ? subnetText(context, '分辨率与缩放', 'Resolution and scaling')
          : translate('Resolution')),
    );
  }

  bool _canChangeDisplay() =>
      !ffiModel.openingVirtualDisplay &&
      PrivacyModeState.find(widget.id).isEmpty;

  List<Widget> _virtualDisplayModeButtons(
    BuildContext context,
    Resolution? localMode,
  ) {
    final configured =
        pi.configuredVirtualDisplayModes.where(_isVirtualDisplayMode);
    final modes = virtualDisplayModes(localMode).where((mode) =>
        configured.isEmpty ||
        configured.any(
            (other) => other.width == mode.width && other.height == mode.height));
    final supportsScale = pi.supportsVirtualDisplayScale;
    final canMatchScale =
        supportsScale && (_localMonitor?.scalePercent ?? 0) > 0;
    final enabled = _canChangeDisplay();
    final selected = pi.tryGetDisplayIfNotAllDisplay();
    return [
      if (selected != null && pi.isAmyuniVirtualDisplay(selected.name))
        MenuButton(
          ffi: ffi,
          onPressed: enabled
              ? () => _showDisplaySettings(context, selected: selected)
              : null,
          child: Text(subnetText(
              context, '调整当前虚拟屏', 'Configure this virtual display')),
        ),
      if (supportsScale)
        MenuButton(
          ffi: ffi,
          onPressed: enabled ? () => _showDisplaySettings(context) : null,
          child: Text(subnetText(context, '虚拟屏设置', 'Virtual display settings')),
        ),
      for (final mode in modes)
        if (mode.width == localMode?.width && mode.height == localMode?.height)
          MenuButton(
            ffi: ffi,
            onPressed: enabled ? _openMatchingVirtualDisplay : null,
            child: Text(canMatchScale
                ? subnetText(context, '虚拟屏 · 匹配本机分辨率和缩放',
                    'Virtual display · Match local resolution and scale')
                : '${translate('Virtual display')} · ${mode.width} × ${mode.height}'),
          )
        else
          MenuButton(
            ffi: ffi,
            onPressed: enabled ? () => ffiModel.applyDisplaySettings(mode) : null,
            child: Text(
              '${translate('Virtual display')} · ${mode.width} × ${mode.height}',
            ),
          ),
    ];
  }

  Future<void> _openMatchingVirtualDisplay({String displayName = ''}) async {
    final session = ffi;
    final privacyMode = PrivacyModeState.find(widget.id);
    final monitor = await _queryLocalMonitor();
    if (session.closed || privacyMode.isNotEmpty) return;
    final model = session.ffiModel;
    final settings = matchingVirtualDisplaySettings(
      monitor,
      model.pi,
      displayName,
    );
    if (settings == null) return;
    await model.applyDisplaySettings(
      settings.mode,
      scalePercent: settings.scalePercent,
      displayName: displayName,
    );
  }

  Future<void> _showDisplaySettings(BuildContext context,
      {Display? selected, bool physicalDisplay = false}) async {
    if (physicalDisplay && selected == null) return;
    final session = ffi;
    final privacyMode = PrivacyModeState.find(widget.id);
    final displayName = selected?.name ?? '';
    final currentMode = selected == null
        ? null
        : Resolution(selected.width, selected.height);
    final peer = session.ffiModel.pi;
    final supportedModes = selected == null
        ? peer.configuredVirtualDisplayModes
        : peer.resolutionsForDisplay(displayName);
    final monitor = await _queryLocalMonitor();
    if (!context.mounted || session.closed) return;
    final result = await showDialog<
        ({Resolution resolution, int scalePercent, bool preferImageQuality})>(
      context: context,
      builder: (_) => WindowsDisplaySettings(
        localMode: monitor?.virtualMode,
        localScale: monitor?.scalePercent ?? 0,
        currentMode: currentMode,
        physicalDisplay: physicalDisplay,
        supportedModes: supportedModes,
      ),
    );
    if (result != null &&
        !session.closed &&
        privacyMode.isEmpty &&
        identical(session.ffiModel.pi, peer)) {
      await session.ffiModel.applyDisplaySettings(
        result.resolution,
        physicalDisplay: physicalDisplay,
        scalePercent: result.scalePercent,
        preferImageQuality: result.preferImageQuality,
        displayName: displayName,
      );
    }
  }

  _setGroupValue() {
    if (pi.currentDisplay == kAllDisplayValue) {
      return;
    }
    final lastGroupValue =
        stateGlobal.getLastResolutionGroupValue(widget.id, pi.currentDisplay);
    if (lastGroupValue == _kCustomResolutionValue) {
      _groupValue = _kCustomResolutionValue;
    } else {
      final current = _currentResolution;
      _groupValue = '${current?.width ?? 0}x${current?.height ?? 0}';
    }
  }

  _menuDivider(
      bool showOriginalBtn, bool showFitLocalBtn, bool isVirtualDisplay) {
    return Offstage(
      offstage: !(showOriginalBtn || showFitLocalBtn || isVirtualDisplay),
      child: Divider(),
    );
  }

  Future<void> _refreshLocalResolution() async {
    final query = ++_monitorQuery;
    // The window may have moved since the previous menu opening.
    if (_localMonitor != null) {
      setState(() => _localMonitor = null);
    }
    final monitor = await _queryLocalMonitor();
    if (mounted && query == _monitorQuery && monitor != null) {
      setState(() => _localMonitor = monitor);
    }
  }

  Future<LocalMonitorSettings?> _queryLocalMonitor() async {
    final screen = isWeb
        ? null
        : await widget.screenAdjustor._getCurrentScreen();
    final wayland = isLinux && bind.mainCurrentIsWayland();
    if (screen != null && wayland) {
      var physicalLayout = false;
      var modes = <Map<String, dynamic>>[];
      try {
        final layout = await bind.mainGetCommon(
          key: 'gnome-monitor-layout-mode',
        );
        physicalLayout = layout == 'physical';
        final modesJson = await bind.mainGetCommon(
          key: 'wayland-monitor-modes',
        );
        if (modesJson.isNotEmpty) {
          modes = (jsonDecode(modesJson) as List)
              .whereType<Map<String, dynamic>>()
              .toList();
        }
      } catch (e) {
        debugPrint('Failed to read the Wayland monitor modes: $e');
      }
      return monitorSettingsForWaylandWindow(
        screen,
        modes,
        physicalLayout: physicalLayout,
      );
    }
    final current = screen == null
        ? null
        : monitorSettingsForWindow(screen, x11: isLinux, macPixels: isMacOS);
    if (current != null) return current;
    final resolution = _getPrimaryResolution();
    if (resolution == null) return null;
    return LocalMonitorSettings(
      resolution: resolution,
      pixelResolution: wayland ? null : resolution,
      scalePercent: 0,
    );
  }

  Resolution? _getPrimaryResolution() {
    try {
      final mainDisplay = bind.mainGetMainDisplay();
      if (mainDisplay.isEmpty) return null;
      final display = json.decode(mainDisplay);
      final width = display['w'] as num;
      final height = display['h'] as num;
      final scale = isWeb ? (display['scaleFactor'] as num? ?? 1) : 1;
      if (width > 0 && height > 0 && scale > 0) {
        return Resolution((width / scale).round(), (height / scale).round());
      }
    } catch (e) {
      debugPrint('Failed to read the primary monitor resolution: $e');
    }
    return null;
  }

  // This widget has been unmounted, so the State no longer has a context
  _onChanged(String? value) async {
    if (pi.currentDisplay == kAllDisplayValue) {
      return;
    }
    stateGlobal.setLastResolutionGroupValue(
        widget.id, pi.currentDisplay, value);
    if (value == null) return;

    int? w;
    int? h;
    if (value == _kCustomResolutionValue) {
      w = int.tryParse(_customWidth.text);
      h = int.tryParse(_customHeight.text);
    } else {
      final list = value.split('x');
      if (list.length == 2) {
        w = int.tryParse(list[0]);
        h = int.tryParse(list[1]);
      }
    }

    if (w != null && h != null && !_matchesCurrentResolution(w, h)) {
      await _changeResolution(w, h);
    }
  }

  Future<void> _changeResolution(int w, int h) async {
    final session = ffi;
    final peer = pi;
    final display = peer.currentDisplay;
    final displayName = peer.tryGetDisplayIfNotAllDisplay()?.name;
    final adjustor = widget.screenAdjustor;
    if (session.closed || displayName == null) {
      return;
    }
    await bind.sessionChangeResolution(
      sessionId: session.sessionId,
      display: display,
      width: w,
      height: h,
    );

    // This delayed callback can outlive the menu State.
    Future.delayed(
      const Duration(seconds: 3),
      () => adjustor.adjustWindowAfterResolutionChange(
        peer: peer,
        display: display,
        displayName: displayName,
        requested: Resolution(w, h),
      ),
    );
  }

  Widget _OriginalResolutionMenuButton(
      BuildContext context, bool showOriginalBtn) {
    final display = pi.tryGetDisplayIfNotAllDisplay();
    if (display == null) {
      return Offstage();
    }
    if (!resolutions.any((e) =>
        e.width == display.originalWidth &&
        e.height == display.originalHeight)) {
      return Offstage();
    }
    return Offstage(
      offstage: !showOriginalBtn,
      child: MenuButton(
        onPressed: () =>
            _changeResolution(display.originalWidth, display.originalHeight),
        ffi: widget.ffi,
        child: Text(
            '${translate('resolution_original_tip')} ${display.originalWidth}x${display.originalHeight}'),
      ),
    );
  }

  Widget _FitLocalResolutionMenuButton(Resolution mode) {
    final session = ffi;
    final peer = pi;
    final displayIndex = peer.currentDisplay;
    final displayName = peer.tryGetDisplayIfNotAllDisplay()?.name;
    return MenuButton(
      onPressed: () async {
        if (displayName == null || session.closed) return;
        await applyMatchingLocalResolution(
          peer,
          displayIndex,
          displayName,
          readMonitor: _queryLocalMonitor,
          applyResolution: (resolution) async {
            if (session.closed ||
                !identical(ffi, session) ||
                !identical(pi, peer) ||
                _matchesCurrentResolution(resolution.width, resolution.height)) {
              return;
            }
            await _changeResolution(resolution.width, resolution.height);
          },
        );
      },
      ffi: widget.ffi,
      child: Text(
          '${translate('resolution_fit_local_tip')} ${mode.width}x${mode.height}'),
    );
  }

  Widget _customResolutionMenuButton(BuildContext context, isVirtualDisplay) {
    return Offstage(
      offstage: !isVirtualDisplay,
      child: RdoMenuButton(
        value: _kCustomResolutionValue,
        groupValue: _groupValue,
        onChanged: (String? value) => _onChanged(value),
        ffi: widget.ffi,
        child: Row(
          children: [
            Text('${translate('resolution_custom_tip')} '),
            SizedBox(
              width: _kCustomResolutionEditingWidth,
              child: _resolutionInput(_customWidth),
            ),
            Text(' x '),
            SizedBox(
              width: _kCustomResolutionEditingWidth,
              child: _resolutionInput(_customHeight),
            ),
          ],
        ),
      ),
    );
  }

  Widget _resolutionInput(TextEditingController controller) {
    return TextField(
      decoration: InputDecoration(
        border: InputBorder.none,
        isDense: true,
        contentPadding: EdgeInsets.fromLTRB(3, 3, 3, 3),
      ),
      keyboardType: TextInputType.number,
      inputFormatters: <TextInputFormatter>[
        FilteringTextInputFormatter.digitsOnly,
        LengthLimitingTextInputFormatter(4),
        FilteringTextInputFormatter.allow(RegExp(r'[0-9]')),
      ],
      controller: controller,
    ).workaroundFreezeLinuxMint();
  }

  List<Widget> _supportedResolutionMenuButtons() => resolutions
      .map((e) => RdoMenuButton(
          value: '${e.width}x${e.height}',
          groupValue: _groupValue,
          onChanged: (String? value) => _onChanged(value),
          ffi: widget.ffi,
          child: Text('${e.width}x${e.height}')))
      .toList();

  Resolution? _getBestFitResolution() =>
      matchingLocalResolution(_localMonitor, pi);
}

class _KeyboardMenu extends StatelessWidget {
  final String id;
  final FFI ffi;
  _KeyboardMenu({
    Key? key,
    required this.id,
    required this.ffi,
  }) : super(key: key);

  PeerInfo get pi => ffi.ffiModel.pi;

  @override
  Widget build(BuildContext context) {
    var ffiModel = Provider.of<FfiModel>(context);
    if (!ffiModel.keyboard) return Offstage();
    toolbarToggles() {
      final toggles = toolbarKeyboardToggles(ffi)
          .map((e) => CkbMenuButton(
              value: e.value,
              onChanged: e.onChanged,
              child: e.child,
              ffi: ffi) as Widget)
          .toList();
      if (toggles.isNotEmpty) {
        toggles.add(Divider());
      }
      return toggles;
    }

    return _IconSubmenuButton(
        tooltip: 'Keyboard Settings',
        icon: const RemoteToolbarIcon('keyboard'),
        showChevron: true,
        ffi: ffi,
        color: _ToolbarTheme.blueColor,
        hoverColor: _ToolbarTheme.hoverBlueColor,
        menuChildrenGetter: (_) => [
              keyboardMode(),
              localKeyboardType(),
              inputSource(),
              Divider(),
              viewMode(),
              if ([kPeerPlatformWindows, kPeerPlatformMacOS, kPeerPlatformLinux]
                  .contains(pi.platform))
                showMyCursor(),
              Divider(),
              ...toolbarToggles(),
              ...mouseSpeed(),
              ...mobileActions(),
            ]);
  }

  mouseSpeed() {
    final speedWidgets = [];
    final sessionId = ffi.sessionId;
    if (isDesktop) {
      if (ffi.ffiModel.keyboard) {
        final enabled = !ffi.ffiModel.viewOnly;
        final trackpad = MenuButton(
          child: Text(translate('Trackpad speed')).paddingOnly(left: 26.0),
          onPressed: enabled ? () => trackpadSpeedDialog(sessionId, ffi) : null,
          ffi: ffi,
        );
        speedWidgets.add(trackpad);
      }
    }
    return speedWidgets;
  }

  keyboardMode() {
    return futureBuilder(future: () async {
      return await bind.sessionGetKeyboardMode(sessionId: ffi.sessionId) ??
          kKeyLegacyMode;
    }(), hasData: (data) {
      final groupValue = data as String;
      List<InputModeMenu> modes = [
        InputModeMenu(key: kKeyLegacyMode, menu: 'Legacy mode'),
        InputModeMenu(key: kKeyMapMode, menu: 'Map mode'),
        InputModeMenu(key: kKeyTranslateMode, menu: 'Translate mode'),
      ];
      List<RdoMenuButton> list = [];
      final enabled = !ffi.ffiModel.viewOnly;
      onChanged(String? value) async {
        if (value == null) return;
        await bind.sessionSetKeyboardMode(
            sessionId: ffi.sessionId, value: value);
        await ffi.inputModel.updateKeyboardMode();
      }

      // If use flutter to grab keys, we can only use one mode.
      // Map mode and Legacy mode, at least one of them is supported.
      String? modeOnly;
      // Keep both map and legacy mode on web at the moment.
      // TODO: Remove legacy mode after web supports translate mode on web.
      if (isInputSourceFlutter && isDesktop) {
        if (bind.sessionIsKeyboardModeSupported(
            sessionId: ffi.sessionId, mode: kKeyMapMode)) {
          modeOnly = kKeyMapMode;
        } else if (bind.sessionIsKeyboardModeSupported(
            sessionId: ffi.sessionId, mode: kKeyLegacyMode)) {
          modeOnly = kKeyLegacyMode;
        }
      }

      for (InputModeMenu mode in modes) {
        if (modeOnly != null && mode.key != modeOnly) {
          continue;
        } else if (!bind.sessionIsKeyboardModeSupported(
            sessionId: ffi.sessionId, mode: mode.key)) {
          continue;
        }

        if (pi.isWayland && mode.key != kKeyMapMode) {
          continue;
        }

        var text = translate(mode.menu);
        if (mode.key == kKeyTranslateMode) {
          text = '$text beta';
        }
        list.add(RdoMenuButton<String>(
          child: Text(text),
          value: mode.key,
          groupValue: groupValue,
          onChanged: enabled ? onChanged : null,
          ffi: ffi,
        ));
      }
      return Column(children: list);
    });
  }

  localKeyboardType() {
    final localPlatform = getLocalPlatformForKBLayoutType(pi.platform);
    final visible = localPlatform != '';
    if (!visible) return Offstage();
    final enabled = !ffi.ffiModel.viewOnly;
    return Column(
      children: [
        Divider(),
        MenuButton(
          child: Text(
              '${translate('Local keyboard type')}: ${KBLayoutType.value}'),
          trailingIcon: const Icon(Icons.settings),
          ffi: ffi,
          onPressed: enabled
              ? () => showKBLayoutTypeChooser(localPlatform, ffi.dialogManager)
              : null,
        )
      ],
    );
  }

  inputSource() {
    final supportedInputSource = bind.mainSupportedInputSource();
    if (supportedInputSource.isEmpty) return Offstage();
    late final List<dynamic> supportedInputSourceList;
    try {
      supportedInputSourceList = jsonDecode(supportedInputSource);
    } catch (e) {
      debugPrint('Failed to decode $supportedInputSource, $e');
      return;
    }
    if (supportedInputSourceList.length < 2) return Offstage();
    final inputSource = stateGlobal.getInputSource();
    final enabled = !ffi.ffiModel.viewOnly;
    final children = <Widget>[Divider()];
    children.addAll(supportedInputSourceList.map((e) {
      final d = e as List<dynamic>;
      return RdoMenuButton<String>(
        child: Text(translate(d[1] as String)),
        value: d[0] as String,
        groupValue: inputSource,
        onChanged: enabled
            ? (v) async {
                if (v != null && v != stateGlobal.getInputSource()) {
                  ffi.inputModel.releaseFlutterKeys();
                  await stateGlobal.setInputSource(ffi.sessionId, v);
                  await ffi.ffiModel.checkDesktopKeyboardMode();
                  await ffi.inputModel.updateKeyboardMode();
                }
              }
            : null,
        ffi: ffi,
      );
    }));
    return Column(children: children);
  }

  viewMode() {
    final ffiModel = ffi.ffiModel;
    final enabled = versionCmp(pi.version, '1.2.0') >= 0 && ffiModel.keyboard;
    return CkbMenuButton(
        value: ffiModel.viewOnly,
        onChanged: enabled
            ? (value) async {
                if (value == null) return;
                await bind.sessionToggleOption(
                    sessionId: ffi.sessionId, value: kOptionToggleViewOnly);
                final viewOnly = await bind.sessionGetToggleOption(
                    sessionId: ffi.sessionId, arg: kOptionToggleViewOnly);
                ffiModel.setViewOnly(id, viewOnly ?? value);
                final showMyCursor = await bind.sessionGetToggleOption(
                    sessionId: ffi.sessionId, arg: kOptionToggleShowMyCursor);
                ffiModel.setShowMyCursor(showMyCursor ?? value);
              }
            : null,
        ffi: ffi,
        child: Text(translate('View Mode')));
  }

  showMyCursor() {
    final ffiModel = ffi.ffiModel;
    return CkbMenuButton(
            value: ffiModel.showMyCursor,
            onChanged: (value) async {
              if (value == null) return;
              await bind.sessionToggleOption(
                  sessionId: ffi.sessionId, value: kOptionToggleShowMyCursor);
              final showMyCursor = await bind.sessionGetToggleOption(
                      sessionId: ffi.sessionId,
                      arg: kOptionToggleShowMyCursor) ??
                  value;
              ffiModel.setShowMyCursor(showMyCursor);

              // Also set view only if showMyCursor is enabled and viewOnly is not enabled.
              if (showMyCursor && !ffiModel.viewOnly) {
                await bind.sessionToggleOption(
                    sessionId: ffi.sessionId, value: kOptionToggleViewOnly);
                final viewOnly = await bind.sessionGetToggleOption(
                    sessionId: ffi.sessionId, arg: kOptionToggleViewOnly);
                ffiModel.setViewOnly(id, viewOnly ?? value);
              }
            },
            ffi: ffi,
            child: Text(translate('Show my cursor')))
        .paddingOnly(left: 26.0);
  }

  mobileActions() {
    if (pi.platform != kPeerPlatformAndroid) return [];
    final enabled = versionCmp(pi.version, '1.2.7') >= 0;
    if (!enabled) return [];
    return [
      Divider(),
      MenuButton(
          child: Text(translate('Back')),
          onPressed: () => ffi.inputModel.onMobileBack(),
          ffi: ffi),
      MenuButton(
          child: Text(translate('Home')),
          onPressed: () => ffi.inputModel.onMobileHome(),
          ffi: ffi),
      MenuButton(
          child: Text(translate('Apps')),
          onPressed: () => ffi.inputModel.onMobileApps(),
          ffi: ffi),
      MenuButton(
          child: Text(translate('Volume up')),
          onPressed: () => ffi.inputModel.onMobileVolumeUp(),
          ffi: ffi),
      MenuButton(
          child: Text(translate('Volume down')),
          onPressed: () => ffi.inputModel.onMobileVolumeDown(),
          ffi: ffi),
      MenuButton(
          child: Text(translate('Power')),
          onPressed: () => ffi.inputModel.onMobilePower(),
          ffi: ffi),
    ];
  }
}

class _ChatMenu extends StatefulWidget {
  final String id;
  final FFI ffi;
  _ChatMenu({
    Key? key,
    required this.id,
    required this.ffi,
  }) : super(key: key);

  @override
  State<_ChatMenu> createState() => _ChatMenuState();
}

class _ChatMenuState extends State<_ChatMenu> {
  // Using in StatelessWidget got `Looking up a deactivated widget's ancestor is unsafe`.
  final chatButtonKey = GlobalKey();

  @override
  Widget build(BuildContext context) {
    if (isWeb) {
      return buildTextChatButton();
    } else {
      return _IconSubmenuButton(
          tooltip: 'Chat',
          key: chatButtonKey,
          icon: const RemoteToolbarIcon('message'),
          ffi: widget.ffi,
          color: _ToolbarTheme.blueColor,
          hoverColor: _ToolbarTheme.hoverBlueColor,
          menuChildrenGetter: (_) => [textChat(), voiceCall()]);
    }
  }

  buildTextChatButton() {
    return _IconMenuButton(
      icon: const RemoteToolbarIcon('message'),
      tooltip: 'Text chat',
      key: chatButtonKey,
      onPressed: _textChatOnPressed,
      color: _ToolbarTheme.blueColor,
      hoverColor: _ToolbarTheme.hoverBlueColor,
    );
  }

  textChat() {
    return MenuButton(
        child: Text(translate('Text chat')),
        ffi: widget.ffi,
        onPressed: _textChatOnPressed);
  }

  _textChatOnPressed() {
    RenderBox? renderBox =
        chatButtonKey.currentContext?.findRenderObject() as RenderBox?;
    Offset? initPos;
    if (renderBox != null) {
      final pos = renderBox.localToGlobal(Offset.zero);
      initPos = Offset(pos.dx, pos.dy + _ToolbarTheme.dividerHeight);
    }
    widget.ffi.chatModel
        .changeCurrentKey(MessageKey(widget.ffi.id, ChatModel.clientModeID));
    widget.ffi.chatModel.toggleChatOverlay(chatInitPos: initPos);
  }

  voiceCall() {
    return MenuButton(
      child: Text(translate('Voice call')),
      ffi: widget.ffi,
      onPressed: () =>
          bind.sessionRequestVoiceCall(sessionId: widget.ffi.sessionId),
    );
  }
}

class _VoiceCallMenu extends StatelessWidget {
  final String id;
  final FFI ffi;
  _VoiceCallMenu({
    Key? key,
    required this.id,
    required this.ffi,
  }) : super(key: key);

  @override
  Widget build(BuildContext context) {
    menuChildrenGetter(_IconSubmenuButtonState state) {
      final audioInput = AudioInput(
        builder: (devices, currentDevice, setDevice) {
          return Column(
            children: devices
                .map((d) => RdoMenuButton<String>(
                      child: Container(
                        child: Text(
                          d,
                          overflow: TextOverflow.ellipsis,
                        ),
                        constraints: BoxConstraints(maxWidth: 250),
                      ),
                      value: d,
                      groupValue: currentDevice,
                      onChanged: (v) {
                        if (v != null) setDevice(v);
                      },
                      ffi: ffi,
                    ))
                .toList(),
          );
        },
        isCm: false,
        isVoiceCall: true,
      );
      return [
        audioInput,
        Divider(),
        MenuButton(
          child: Text(translate('End call')),
          onPressed: () => bind.sessionCloseVoiceCall(sessionId: ffi.sessionId),
          ffi: ffi,
        ),
      ];
    }

    return Obx(
      () {
        switch (ffi.chatModel.voiceCallStatus.value) {
          case VoiceCallStatus.waitingForResponse:
            return buildCallWaiting(context);
          case VoiceCallStatus.connected:
            return _IconSubmenuButton(
              tooltip: 'Voice call',
              icon: const RemoteToolbarIcon('phone'),
              color: _ToolbarTheme.blueColor,
              hoverColor: _ToolbarTheme.hoverBlueColor,
              menuChildrenGetter: menuChildrenGetter,
              ffi: ffi,
            );
          default:
            return Offstage();
        }
      },
    );
  }

  Widget buildCallWaiting(BuildContext context) {
    return _IconMenuButton(
      icon: const RemoteToolbarIcon('phone-call'),
      tooltip: "Waiting",
      onPressed: () => bind.sessionCloseVoiceCall(sessionId: ffi.sessionId),
      color: _ToolbarTheme.redColor,
      hoverColor: _ToolbarTheme.hoverRedColor,
    );
  }
}

class _RecordMenu extends StatelessWidget {
  const _RecordMenu({Key? key}) : super(key: key);

  @override
  Widget build(BuildContext context) {
    var ffi = Provider.of<FfiModel>(context);
    var recordingModel = Provider.of<RecordingModel>(context);
    final hideRecordingButton =
        bind.mainGetLocalOption(key: kOptionHideRecordingButton) == 'Y';
    final visible = !hideRecordingButton &&
        (recordingModel.start || ffi.permissions['recording'] != false);
    if (!visible) return Offstage();
    return _IconMenuButton(
      icon: RemoteToolbarIcon(recordingModel.start ? 'player-stop' : 'circle'),
      tooltip: recordingModel.start
          ? 'Stop session recording'
          : 'Start session recording',
      onPressed: () => recordingModel.toggle(),
      color: recordingModel.start
          ? _ToolbarTheme.redColor
          : _ToolbarTheme.blueColor,
      hoverColor: recordingModel.start
          ? _ToolbarTheme.hoverRedColor
          : _ToolbarTheme.hoverBlueColor,
    );
  }
}

class _CloseMenu extends StatelessWidget {
  final String id;
  final FFI ffi;
  const _CloseMenu({Key? key, required this.id, required this.ffi})
      : super(key: key);

  @override
  Widget build(BuildContext context) {
    return _IconMenuButton(
      icon: const RemoteToolbarIcon('x'),
      tooltip: 'Close',
      onPressed: () async {
        if (await showConnEndAuditDialogCloseCanceled(ffi: ffi)) {
          return;
        }
        closeConnection(id: id);
      },
      color: _ToolbarTheme.redColor,
      hoverColor: _ToolbarTheme.hoverRedColor,
    );
  }
}

class _IconMenuButton extends StatefulWidget {
  final Widget icon;
  final String tooltip;
  final Color color;
  final Color hoverColor;
  final VoidCallback? onPressed;
  final double? hMargin;
  final double? vMargin;
  final bool topLevel;
  final double? width;
  final bool selected;
  const _IconMenuButton({
    Key? key,
    required this.icon,
    required this.tooltip,
    required this.color,
    required this.hoverColor,
    required this.onPressed,
    this.hMargin,
    this.vMargin,
    this.topLevel = true,
    this.width,
    this.selected = false,
  }) : super(key: key);

  @override
  State<_IconMenuButton> createState() => _IconMenuButtonState();
}

class _IconMenuButtonState extends State<_IconMenuButton> {
  @override
  Widget build(BuildContext context) {
    var button =
        SizedBox(
          width: widget.width ?? _ToolbarTheme.buttonSize,
          height: _ToolbarTheme.buttonSize,
          child: MenuItemButton(
            style: RemoteToolbarStyle.buttonStyle(
              context,
              selected: widget.selected,
              danger: widget.color == _ToolbarTheme.redColor,
            ),
            onPressed: widget.onPressed,
            child: SizedBox(
              width: widget.width ?? _ToolbarTheme.buttonSize,
              height: _ToolbarTheme.buttonSize,
              child: Center(child: widget.icon),
            ),
          ),
        ).marginSymmetric(
          horizontal: widget.hMargin ?? _ToolbarTheme.buttonHMargin,
          vertical: widget.vMargin ?? _ToolbarTheme.buttonVMargin,
        );
    button = Tooltip(message: translate(widget.tooltip), child: button);
    if (widget.topLevel) {
      return MenuBar(children: [button]);
    } else {
      return button;
    }
  }
}

class _IconSubmenuButton extends StatefulWidget {
  final String tooltip;
  final Widget icon;
  final Color color;
  final Color hoverColor;
  final List<Widget> Function(_IconSubmenuButtonState state) menuChildrenGetter;
  final MenuStyle? menuStyle;
  final FFI? ffi;
  final double? width;
  final bool showChevron;

  _IconSubmenuButton({
    Key? key,
    required this.icon,
    required this.tooltip,
    required this.color,
    required this.hoverColor,
    required this.menuChildrenGetter,
    this.ffi,
    this.menuStyle,
    this.width,
    this.showChevron = false,
  }) : super(key: key);

  @override
  State<_IconSubmenuButton> createState() => _IconSubmenuButtonState();
}

class _IconSubmenuButtonState extends State<_IconSubmenuButton> {
  bool _open = false;

  @override // discard @protected
  void setState(VoidCallback fn) {
    super.setState(fn);
  }

  @override
  Widget build(BuildContext context) {
    final button = SizedBox(
      width:
          widget.width ?? (widget.showChevron ? 56 : _ToolbarTheme.buttonSize),
      height: _ToolbarTheme.buttonSize,
      child: SubmenuButton(
        onOpen: () {
          setState(() => _open = true);
          _ToolbarInteractionScope.maybeOf(context)?.onMenuChanged(true);
        },
        onClose: () {
          setState(() => _open = false);
          _ToolbarInteractionScope.maybeOf(context)?.onMenuChanged(false);
        },
        menuStyle: widget.menuStyle ?? _ToolbarTheme.defaultMenuStyle(context),
        style: RemoteToolbarStyle.buttonStyle(
          context,
          selected: _open,
          danger: widget.color == _ToolbarTheme.redColor,
        ),
        child: Tooltip(
          message: translate(widget.tooltip),
          child: SizedBox(
            width:
                widget.width ??
                (widget.showChevron ? 56 : _ToolbarTheme.buttonSize),
            height: _ToolbarTheme.buttonSize,
            child: Center(
              child: Row(
                mainAxisSize: MainAxisSize.min,
                children: [
                  widget.icon,
                  if (widget.showChevron) ...[
                    const SizedBox(width: 4),
                    const RemoteToolbarIcon('chevron-down', size: 16),
                  ],
                ],
              ),
            ),
          ),
        ),
        menuChildren: widget
            .menuChildrenGetter(this)
            .map((e) => _buildPointerTrackWidget(e, widget.ffi))
            .toList(),
      ),
    );
    return MenuBar(
      children: [
        button.marginSymmetric(
          horizontal: _ToolbarTheme.buttonHMargin,
          vertical: _ToolbarTheme.buttonVMargin,
        ),
      ],
    );
  }
}

class _SubmenuButton extends StatelessWidget {
  final List<Widget> menuChildren;
  final Widget? child;
  final FFI ffi;
  final VoidCallback? onOpen;
  const _SubmenuButton({
    Key? key,
    required this.menuChildren,
    required this.child,
    required this.ffi,
    this.onOpen,
  }) : super(key: key);

  @override
  Widget build(BuildContext context) {
    return SubmenuButton(
      onOpen: () {
        _ToolbarInteractionScope.maybeOf(context)?.onMenuChanged(true);
        onOpen?.call();
      },
      onClose: () =>
          _ToolbarInteractionScope.maybeOf(context)?.onMenuChanged(false),
      key: key,
      child: child,
      menuChildren:
          menuChildren.map((e) => _buildPointerTrackWidget(e, ffi)).toList(),
      menuStyle: _ToolbarTheme.defaultMenuStyle(context),
    );
  }
}

class MenuButton extends StatelessWidget {
  final VoidCallback? onPressed;
  final Widget? trailingIcon;
  final Widget? child;
  final FFI? ffi;
  MenuButton(
      {Key? key,
      this.onPressed,
      this.trailingIcon,
      required this.child,
      this.ffi})
      : super(key: key);

  @override
  Widget build(BuildContext context) {
    return MenuItemButton(
        key: key,
        onPressed: onPressed != null
            ? () {
                if (ffi != null) {
                  _menuDismissCallback(ffi!);
                }
                onPressed?.call();
              }
            : null,
        trailingIcon: trailingIcon,
        child: child);
  }
}

class CkbMenuButton extends StatelessWidget {
  final bool? value;
  final ValueChanged<bool?>? onChanged;
  final Widget? child;
  final FFI? ffi;
  const CkbMenuButton(
      {Key? key,
      required this.value,
      required this.onChanged,
      required this.child,
      this.ffi})
      : super(key: key);

  @override
  Widget build(BuildContext context) {
    return CheckboxMenuButton(
      key: key,
      value: value,
      child: child,
      onChanged: onChanged != null
          ? (bool? value) {
              if (ffi != null) {
                _menuDismissCallback(ffi!);
              }
              onChanged?.call(value);
            }
          : null,
    );
  }
}

class RdoMenuButton<T> extends StatelessWidget {
  final T value;
  final T? groupValue;
  final ValueChanged<T?>? onChanged;
  final Widget? child;
  final FFI? ffi;
  // When true, submenu will be dismissed on activate; when false, it stays open.
  final bool closeOnActivate;
  const RdoMenuButton({
    Key? key,
    required this.value,
    required this.groupValue,
    required this.child,
    this.ffi,
    this.onChanged,
    this.closeOnActivate = true,
  }) : super(key: key);

  @override
  Widget build(BuildContext context) {
    return RadioMenuButton(
      value: value,
      groupValue: groupValue,
      child: child,
      closeOnActivate: closeOnActivate,
      onChanged: onChanged != null
          ? (T? value) {
              if (ffi != null && closeOnActivate) {
                _menuDismissCallback(ffi!);
              }
              onChanged?.call(value);
            }
          : null,
    );
  }
}

class _DraggableShowHide extends StatefulWidget {
  final String id;
  final FFI ffi;
  final SessionID sessionId;
  final RxDouble fraction;
  final Rx<_ToolbarEdge> edge;
  final Rxn<_ToolbarEdge> previewEdge;
  final Rxn<double> previewFraction;
  final Rxn<Size> toolbarSize;
  final VoidCallback markDragEpoch;
  final VoidCallback syncDockingOptionsAfterDragIfNeeded;
  final bool isHorizontal;
  // Whether multi-edge docking is enabled for this session (toggled in
  // Settings -> Other). When false, the drag handle slides the toolbar
  // horizontally on the top edge and never switches edges.
  final bool multiEdgeEnabled;
  final RxBool dragging;
  final ToolbarState toolbarState;
  final BorderRadius borderRadius;
  final List<Widget>? toolbarItems;

  final Function(bool) setFullscreen;
  final Function() setMinimize;

  const _DraggableShowHide({
    Key? key,
    required this.id,
    required this.ffi,
    required this.sessionId,
    required this.fraction,
    required this.edge,
    required this.previewEdge,
    required this.previewFraction,
    required this.toolbarSize,
    required this.markDragEpoch,
    required this.syncDockingOptionsAfterDragIfNeeded,
    required this.isHorizontal,
    required this.multiEdgeEnabled,
    required this.dragging,
    required this.toolbarState,
    required this.setFullscreen,
    required this.setMinimize,
    required this.borderRadius,
    this.toolbarItems,
  }) : super(key: key);

  @override
  State<_DraggableShowHide> createState() => _DraggableShowHideState();
}

class _DraggableShowHideState extends State<_DraggableShowHide> {
  double left = 0.0;
  double right = 1.0;
  Offset? _lastPointerDown;
  Offset? _dragGrabOffset;
  double? _dragLongAxisGrabOffset;
  Size? _dragToolbarSize;

  RxBool get collapse => widget.toolbarState.collapse;

  @override
  initState() {
    super.initState();

    final confLeft = double.tryParse(
        bind.mainGetLocalOption(key: kOptionRemoteMenubarDragLeft));
    if (confLeft == null) {
      bind.mainSetLocalOption(
          key: kOptionRemoteMenubarDragLeft, value: left.toString());
    } else {
      left = confLeft;
    }
    final confRight = double.tryParse(
        bind.mainGetLocalOption(key: kOptionRemoteMenubarDragRight));
    if (confRight == null) {
      bind.mainSetLocalOption(
          key: kOptionRemoteMenubarDragRight, value: right.toString());
    } else {
      right = confRight;
    }
  }

  // Bias applied to the currently-previewed edge so a drag hovering between
  // two edges doesn't flicker. Only relevant when multi-edge is enabled.
  static const double _switchHysteresisPx = 50.0;

  _ToolbarEdge _nearestToolbarEdge(Offset cursor, Size mediaSize) {
    if (!widget.multiEdgeEnabled) return widget.edge.value;

    double rawDist(_ToolbarEdge e) {
      switch (e) {
        case _ToolbarEdge.top:
          return cursor.dy;
        case _ToolbarEdge.bottom:
          return mediaSize.height - cursor.dy;
        case _ToolbarEdge.left:
          return cursor.dx;
        case _ToolbarEdge.right:
          return mediaSize.width - cursor.dx;
      }
    }

    final previewed = widget.previewEdge.value;
    var winner = widget.edge.value;
    var best = double.infinity;
    for (final e in _ToolbarEdge.values) {
      final biased =
          e == previewed ? rawDist(e) - _switchHysteresisPx : rawDist(e);
      if (biased < best) {
        best = biased;
        winner = e;
      }
    }
    return winner;
  }

  void _ensureDragGrabOffset(Offset cursor) {
    if (_dragGrabOffset != null) return;
    final mediaSize = MediaQueryData.fromView(View.of(context)).size;
    final toolbarSize =
        _toolbarSizeForEdge(widget.edge.value, widget.toolbarSize.value);
    _dragToolbarSize = toolbarSize;
    final toolbarOffset = _toolbarOffsetForEdge(
      edge: widget.edge.value,
      fraction: widget.fraction.value,
      parentSize: mediaSize,
      toolbarSize: toolbarSize,
    );
    _dragGrabOffset = cursor - toolbarOffset;
    _dragLongAxisGrabOffset = _isHorizontalEdge(widget.edge.value)
        ? _dragGrabOffset?.dx
        : _dragGrabOffset?.dy;
  }

  double _dragGrabOffsetForEdge(_ToolbarEdge edge, Size toolbarSize) {
    final offset = _dragLongAxisGrabOffset ?? 0;
    final extent =
        _isHorizontalEdge(edge) ? toolbarSize.width : toolbarSize.height;
    return _clampToolbarFraction(offset, 0, extent);
  }

  void _updatePreview(Offset cursor) {
    _ensureDragGrabOffset(cursor);
    final mediaSize = MediaQueryData.fromView(View.of(context)).size;
    final winner = _nearestToolbarEdge(cursor, mediaSize);
    widget.previewEdge.value = winner;

    final toolbarSize = _toolbarSizeForEdge(winner, _dragToolbarSize);
    final grabOffset = _dragGrabOffsetForEdge(winner, toolbarSize);
    final double frac;
    if (winner == _ToolbarEdge.top || winner == _ToolbarEdge.bottom) {
      frac = _fractionForAlignedDrag(
        cursor: cursor.dx,
        grabOffset: grabOffset,
        parentExtent: mediaSize.width,
        toolbarExtent: toolbarSize.width,
        left: left,
        right: right,
      );
    } else {
      final fractionBounds = _fractionBoundsForEdge(winner, left, right);
      frac = _fractionForAlignedDrag(
        cursor: cursor.dy,
        grabOffset: grabOffset,
        parentExtent: mediaSize.height,
        toolbarExtent: toolbarSize.height,
        left: fractionBounds.left,
        right: fractionBounds.right,
      );
    }
    widget.previewFraction.value = frac;
  }

  void _resetDragTracking() {
    _lastPointerDown = null;
    _dragGrabOffset = null;
    _dragLongAxisGrabOffset = null;
    _dragToolbarSize = null;
  }

  void _commitPreview() {
    final newEdge = widget.previewEdge.value;
    final frac = widget.previewFraction.value;
    widget.previewEdge.value = null;
    widget.previewFraction.value = null;
    widget.dragging.value = false;
    widget.markDragEpoch();
    _resetDragTracking();
    widget.syncDockingOptionsAfterDragIfNeeded();
    if (newEdge == null || frac == null) return;
    widget.edge.value = newEdge;
    widget.fraction.value = frac;
    _cacheToolbarDockingOptions(
      sessionId: widget.sessionId,
      edge: newEdge,
      fraction: frac,
      multiEdgeEnabled: widget.multiEdgeEnabled,
    );
    bind.sessionPeerOption(
      sessionId: widget.sessionId,
      name: kOptionRemoteMenubarEdge,
      value: _toolbarEdgeToString(newEdge),
    );
    bind.sessionPeerOption(
      sessionId: widget.sessionId,
      name: kOptionRemoteMenubarFraction,
      value: frac.toString(),
    );
    if (widget.multiEdgeEnabled) {
      return;
    }
    bind.sessionPeerOption(
      sessionId: widget.sessionId,
      name: _legacyRemoteMenubarDragX,
      value: frac.toString(),
    );
  }

  Widget _buildDraggable(BuildContext context) {
    return Listener(
      onPointerDown: (event) => _lastPointerDown = event.position,
      child: Draggable(
        // When multi-edge docking is off the toolbar stays on the top edge,
        // so lock the feedback to horizontal motion — otherwise the handle
        // floats away from the top while dragging and the toolbar looks
        // unmoored. When multi-edge is on we need 2D drag for snap-to-edge.
        axis: widget.multiEdgeEnabled ? null : Axis.horizontal,
        child: RemoteToolbarGrip(
          isHorizontal: widget.isHorizontal,
          compact: widget.toolbarItems == null,
        ),
        // Keep keyed session menus in the live tree, not in drag feedback.
        feedback: RemoteToolbarSurface(
          isHorizontal: widget.isHorizontal,
          compact: true,
          children: [
            RemoteToolbarGrip(isHorizontal: widget.isHorizontal, compact: true),
          ],
        ),
        onDragStarted: () {
          widget.markDragEpoch();
          final pointerDown = _lastPointerDown;
          if (pointerDown != null) {
            _ensureDragGrabOffset(pointerDown);
          }
          widget.dragging.value = true;
          // Seed the preview at the current docked edge/fraction so something
          // shows the instant the drag begins, before the first onDragUpdate.
          widget.previewEdge.value = widget.edge.value;
          widget.previewFraction.value = widget.fraction.value;
        },
        onDragUpdate: (details) {
          _updatePreview(details.globalPosition);
        },
        onDragEnd: (_) => _commitPreview(),
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final compact = widget.toolbarItems == null;
    final isFullscreen = stateGlobal.fullscreen;

    Widget button(String tooltip, String icon, VoidCallback onPressed) {
      if (!compact) {
        return _IconMenuButton(
          icon: RemoteToolbarIcon(icon),
          tooltip: tooltip,
          onPressed: onPressed,
          color: _ToolbarTheme.blueColor,
          hoverColor: _ToolbarTheme.hoverBlueColor,
        );
      }
      return Tooltip(
        message: translate(tooltip),
        child: SizedBox(
          width: 32,
          height: 32,
          child: TextButton(
            style: RemoteToolbarStyle.buttonStyle(context).copyWith(
              minimumSize: const WidgetStatePropertyAll(Size(32, 32)),
              iconSize: const WidgetStatePropertyAll(18),
            ),
            onPressed: onPressed,
            child: RemoteToolbarIcon(icon, size: 18),
          ),
        ),
      );
    }

    return RemoteToolbarSurface(
      isHorizontal: widget.isHorizontal,
      compact: compact,
      borderRadius: compact ? widget.borderRadius : null,
      children: [
        _buildDraggable(context),
        if (compact)
          _MinimizedMonitorSwitchButton(id: widget.id, ffi: widget.ffi),
        ...?widget.toolbarItems,
        if (!compact) RemoteToolbarSeparator(isHorizontal: widget.isHorizontal),
        Obx(
          () => button(
            isFullscreen.isTrue ? 'Exit Fullscreen' : 'Fullscreen',
            isFullscreen.isTrue ? 'minimize' : 'maximize',
            () => widget.setFullscreen(!isFullscreen.value),
          ),
        ),
        if (!isMacOS && !isWebDesktop)
          Obx(
            () => isFullscreen.isTrue
                ? button('Minimize', 'minus', widget.setMinimize)
                : const Offstage(),
          ),
        Obx(
          () => button(
            collapse.isFalse ? 'Hide Toolbar' : 'Show Toolbar',
            _toolbarCollapseIcon(widget.edge.value, collapse.isTrue),
            () => widget.toolbarState.switchCollapse(widget.sessionId),
          ),
        ),
        if (!compact || isWebDesktop)
          _CloseMenu(id: widget.id, ffi: widget.ffi),
      ],
    );
  }
}


class InputModeMenu {
  final String key;
  final String menu;

  InputModeMenu({required this.key, required this.menu});
}

_menuDismissCallback(FFI ffi) => ffi.inputModel.refreshMousePos();

Widget _buildPointerTrackWidget(Widget child, FFI? ffi) {
  return Listener(
    onPointerHover: (PointerHoverEvent e) => {
      if (ffi != null) {ffi.inputModel.lastMousePos = e.position}
    },
    child: MouseRegion(
      child: child,
    ),
  );
}

class EdgeThicknessControl extends StatelessWidget {
  final double value;
  final ValueChanged<double>? onChanged;
  final ColorScheme? colorScheme;

  const EdgeThicknessControl({
    Key? key,
    required this.value,
    this.onChanged,
    this.colorScheme,
  }) : super(key: key);

  static const double kMin = 20;
  static const double kMax = 150;

  @override
  Widget build(BuildContext context) {
    final colorScheme = this.colorScheme ?? Theme.of(context).colorScheme;

    final slider = SliderTheme(
      data: SliderTheme.of(context).copyWith(
        activeTrackColor: colorScheme.primary,
        thumbColor: colorScheme.primary,
        overlayColor: colorScheme.primary.withOpacity(0.1),
        showValueIndicator: ShowValueIndicator.never,
        thumbShape: _RectValueThumbShape(
          min: EdgeThicknessControl.kMin,
          max: EdgeThicknessControl.kMax,
          width: 52,
          height: 24,
          radius: 4,
          unit: 'px',
        ),
      ),
      child: SafeSlider(
        value: value,
        min: EdgeThicknessControl.kMin,
        max: EdgeThicknessControl.kMax,
        semanticLabel: translate('Edge thickness'),
        thumbText: '${value.round()}px',
        divisions:
            (EdgeThicknessControl.kMax - EdgeThicknessControl.kMin).round(),
        semanticFormatterCallback: (double newValue) =>
            "${newValue.round()}px",
        onChanged: onChanged,
      ),
    );

    return slider;
  }
}

class _MinimizedMonitorSwitchButton extends StatelessWidget {
  final String id;
  final FFI ffi;

  const _MinimizedMonitorSwitchButton({
    Key? key,
    required this.id,
    required this.ffi,
  }) : super(key: key);

  @override
  Widget build(BuildContext context) {
    final cycle = _MonitorCycle(id, ffi);

    return Obx(() {
      final label = cycle.label;
      if (!mainGetLocalBoolOptionSync(kOptionAllowMonitorSwitchMainToolbar) ||
          !mainGetLocalBoolOptionSync(kOptionAllowMonitorSwitchMinToolbar)) {
        return const Offstage();
      }
      if (cycle.total < 2) return const Offstage();
      final privacyModeState = PrivacyModeState.find(id);
      if (privacyModeState.isNotEmpty &&
          !allowDisplaySwitchInPrivacyMode(
              ffi.ffiModel.pi, privacyModeState.value)) {
        return const Offstage();
      }

      return Tooltip(
        message: cycle.tooltip,
        child: TextButton(
          onPressed: cycle.next,
          style: RemoteToolbarStyle.buttonStyle(context).copyWith(
            minimumSize: const WidgetStatePropertyAll(Size(32, 32)),
            fixedSize: const WidgetStatePropertyAll(Size(32, 32)),
          ),
          child: Stack(
            alignment: const Alignment(0, -0.125),
            children: [
              const RemoteToolbarIcon('device-desktop', size: 24),
              Text(
                label,
                style: TextStyle(
                  color: Theme.of(context).colorScheme.onSurface,
                  fontSize: 8,
                  height: 1,
                  fontWeight: FontWeight.bold,
                ),
              ),
            ],
          ),
        ),
      );
    });
  }
}

class _ToolbarInteractionScope extends InheritedWidget {
  const _ToolbarInteractionScope({
    required this.onMenuChanged,
    required super.child,
  });
  final ValueChanged<bool> onMenuChanged;
  static _ToolbarInteractionScope? maybeOf(BuildContext context) =>
      context.dependOnInheritedWidgetOfExactType<_ToolbarInteractionScope>();
  @override
  bool updateShouldNotify(_ToolbarInteractionScope oldWidget) => false;
}
