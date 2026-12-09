import 'dart:convert';
import 'dart:async';
import 'dart:ui' as ui;

import 'package:desktop_multi_window/desktop_multi_window.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/shared_state.dart';
import 'package:flutter_hbb/common/widgets/subnet_ui.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/models/input_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/state_model.dart';
import 'package:flutter_hbb/desktop/pages/remote_page.dart';
import 'package:flutter_hbb/desktop/widgets/file_transfer_drop.dart';
import 'package:flutter_hbb/desktop/widgets/remote_screen_wall.dart';
import 'package:flutter_hbb/desktop/widgets/remote_toolbar.dart';
import 'package:flutter_hbb/desktop/widgets/tabbar_widget.dart';
import 'package:flutter_hbb/desktop/widgets/material_mod_popup_menu.dart'
    as mod_menu;
import 'package:flutter_hbb/desktop/widgets/popup_menu.dart';
import 'package:flutter_hbb/utils/multi_window_manager.dart';
import 'package:flutter_svg/flutter_svg.dart';
import 'package:get/get.dart';
import 'package:bot_toast/bot_toast.dart';

import '../../common/widgets/dialog.dart';
import '../../models/input_model.dart';
import '../../models/platform_model.dart';

class _MenuTheme {
  static const Color blueColor = MyTheme.button;
  // kMinInteractiveDimension
  static const double height = 20.0;
  static const double dividerHeight = 12.0;
}

class ConnectionTabPage extends StatefulWidget {
  final Map<String, dynamic> params;

  const ConnectionTabPage({Key? key, required this.params}) : super(key: key);

  @override
  State<ConnectionTabPage> createState() => _ConnectionTabPageState(params);
}

class _ConnectionTabPageState extends State<ConnectionTabPage> {
  final tabController =
      Get.put(DesktopTabController(tabType: DesktopTabType.remoteScreen));
  final contentKey = UniqueKey();
  final _showScreenWall = false.obs;
  final _wallInputSession = Rxn<FFI>();
  final _openingFileOffer = false.obs;
  static const IconData selectedIcon = Icons.desktop_windows_sharp;
  static const IconData unselectedIcon = Icons.desktop_windows_outlined;

  String? peerId;
  FFI? _activeInputSession;
  bool _isScreenRectSet = false;
  int? _display;

  var connectionMap = RxList<Widget>.empty(growable: true);

  _ConnectionTabPageState(Map<String, dynamic> params) {
    RemoteCountState.init();
    peerId = params['id'];
    final sessionId = params['session_id'];
    final tabWindowId = params['tab_window_id'];
    final display = params['display'];
    final displays = params['displays'];
    final screenRect = parseParamScreenRect(params);
    _isScreenRectSet = screenRect != null;
    _display = display as int?;
    tryMoveToScreenAndSetFullscreen(screenRect);
    tabController.onSelected = (id) {
      final state = tabController.state.value;
      if (state.tabs.isEmpty || state.selectedTabInfo.key != id) return;
      final remotePage = tabController.widget(id);
      final ffi = remotePage is RemotePage ? remotePage.mountedFfi : null;
      if (ffi != null && _showScreenWall.isFalse) {
        if (_activeInputSession != ffi) {
          _releaseActiveInput();
          _activeInputSession = ffi;
        }
        bind.setCurSessionId(sessionId: ffi.sessionId);
      }
      WindowController.fromWindowId(params['windowId'])
          .setTitle(getWindowNameWithId(id));
      UnreadChatCountState.find(id).value = 0;
    };
    if (peerId != null) {
      ConnectionTypeState.init(peerId!);
      tabController.add(TabInfo(
        key: peerId!,
        label: peerId!,
        selectedIcon: selectedIcon,
        unselectedIcon: unselectedIcon,
        onTabCloseButton: () async {
          if (await desktopTryShowTabAuditDialogCloseCancelled(
            id: peerId!,
            tabController: tabController,
          )) {
            return;
          }
          tabController.closeBy(peerId!);
        },
        page: RemotePage(
          key: ValueKey(peerId),
          id: peerId!,
          sessionId: sessionId == null ? null : SessionID(sessionId),
          tabWindowId: tabWindowId,
          display: display,
          displays: displays?.cast<int>(),
          password: params['password'],
          toolbarState: ToolbarState(),
          tabController: tabController,
        ),
      ));
      _update_remote_count();
    }
    tabController.onRemoved = (_, id) => onRemoveId(id);
    rustDeskWinManager.setMethodHandler(_remoteMethodHandler);
  }

  @override
  void initState() {
    super.initState();

    if (!_isScreenRectSet) {
      Future.delayed(Duration.zero, () {
        restoreWindowPosition(
          WindowType.RemoteDesktop,
          windowId: windowId(),
          peerId: tabController.state.value.tabs.isEmpty
              ? null
              : tabController.state.value.tabs[0].key,
          display: _display,
        );
      });
    }
  }

  @override
  Widget build(BuildContext context) {
    final child = Scaffold(
      backgroundColor: Theme.of(context).colorScheme.background,
      body: DesktopTab(
        controller: tabController,
        onWindowCloseButton: handleWindowCloseButton,
        tail: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            _RelativeMouseModeHint(tabController: tabController),
            Obx(() {
              final active = _showScreenWall.value;
              if (!active && tabController.state.value.tabs.length < 2) {
                return const SizedBox.shrink();
              }
              return ActionIcon(
                message: active ? 'List View' : 'Grid View',
                icon: active ? Icons.view_agenda_outlined : Icons.grid_view,
                iconSize: 16,
                onTap: active ? _closeScreenWall : _openScreenWall,
              );
            }),
            const AddButton(),
          ],
        ),
        selectedBorderColor: MyTheme.accent,
        pageViewBuilder: _buildSessionViews,
        labelGetter: DesktopTab.tablabelGetter,
        tabBuilder: (key, icon, label, themeConf) => Obx(() {
          final connectionType = ConnectionTypeState.find(key);
          if (!connectionType.isValid()) {
            return Row(
              mainAxisAlignment: MainAxisAlignment.center,
              children: [
                icon,
                label,
              ],
            );
          } else {
            bool secure =
                connectionType.secure.value == ConnectionType.strSecure;
            bool direct =
                connectionType.direct.value == ConnectionType.strDirect;
            String msgConn = getConnectionText(
                secure, direct, connectionType.stream_type.value);
            var msgFingerprint = '${translate('Fingerprint')}:\n';
            var fingerprint = FingerprintState.find(key).value;
            if (fingerprint.isEmpty) {
              fingerprint = 'N/A';
            }
            if (fingerprint.length > 5 * 8) {
              var first = fingerprint.substring(0, 39);
              var second = fingerprint.substring(40);
              msgFingerprint += '$first\n$second';
            } else {
              msgFingerprint += fingerprint;
            }

            final tab = Row(
              mainAxisAlignment: MainAxisAlignment.center,
              children: [
                icon,
                Tooltip(
                  message: '$msgConn\n$msgFingerprint',
                  child: SvgPicture.asset(
                    'assets/${connectionType.secure.value}${connectionType.direct.value}.svg',
                    width: themeConf.iconSize,
                    height: themeConf.iconSize,
                  ).paddingOnly(right: 5),
                ),
                label,
                unreadMessageCountBuilder(UnreadChatCountState.find(key))
                    .marginOnly(left: 4),
              ],
            );

            return Listener(
              onPointerDown: (e) {
                if (e.kind != ui.PointerDeviceKind.mouse) {
                  return;
                }
                final remotePage = tabController.state.value.tabs
                    .firstWhere((tab) => tab.key == key)
                    .page as RemotePage;
                if (remotePage.ffi.ffiModel.pi.isSet.isTrue && e.buttons == 2) {
                  showRightMenu(
                    (CancelFunc cancelFunc) {
                      return _tabMenuBuilder(key, cancelFunc);
                    },
                    target: e.position,
                  );
                }
              },
              child: tab,
            );
          }
        }),
      ),
    );
    final tabWidget = isLinux
        ? buildVirtualWindowFrame(context, child)
        : workaroundWindowBorder(
            context,
            Obx(() => Container(
                  decoration: BoxDecoration(
                    border: Border.all(
                        color: MyTheme.color(context).border!,
                        width: stateGlobal.windowBorderWidth.value),
                  ),
                  child: child,
                )));
    return isMacOS
        ? tabWidget
        : Obx(() => SubWindowDragToResizeArea(
              key: contentKey,
              child: tabWidget,
              // Specially configured for a better resize area and remote control.
              childPadding: kDragToResizeAreaPadding,
              resizeEdgeSize: stateGlobal.resizeEdgeSize.value,
              enableResizeEdges: subWindowManagerEnableResizeEdges,
              windowId: stateGlobal.windowId,
            ));
  }

  Widget _buildSessionViews(Widget tabView) => Obx(() {
        final visible = _showScreenWall.value;
        final state = tabController.state.value;
        final recipient = _desktopFileRecipient();
        final wall = RemoteScreenWall(
          tabView: tabView,
          visible: visible,
          tiles: visible
              ? [
                  for (final (index, tab) in state.tabs.indexed)
                    _buildScreenWallTile(tab, index == state.selected),
                ]
              : const [],
        );
        return RemoteDesktopFileDrop(
          enabled: recipient != null,
          recipient: recipient,
          onDrop: (paths) async {
            if (recipient == null || _desktopFileRecipient() != recipient) {
              return;
            }
            try {
              await connect(context, recipient.fingerprint,
                  isFileTransfer: true, droppedFiles: paths);
            } catch (e) {
              debugPrint('Could not open file transfer for dropped files: $e');
              if (mounted) {
                showToast(subnetText(
                    context, '无法打开文件传输窗口', 'Could not open file transfer'));
              }
            }
          },
          child: Stack(
            fit: StackFit.passthrough,
            children: [
              wall,
              if (recipient != null)
                Positioned(
                  bottom: 20,
                  left: 20,
                  right: 20,
                  child: _incomingFileOffer(recipient.session),
                ),
            ],
          ),
        );
      });

  Widget _incomingFileOffer(FFI ffi) {
    final offers = ffi.ffiModel.desktopFileDrops;
    if (offers.isEmpty) return const SizedBox.shrink();
    final offer = offers.first;
    final items = receivedDesktopFiles(
      offer,
      isWindows: ffi.ffiModel.pi.platform == kPeerPlatformWindows,
    ).items;
    final opened = _openingFileOffer.value;
    final names = items.map((item) => item.name).join(', ');
    String label(String zh, String en) => subnetText(context, zh, en);
    return Align(
      alignment: Alignment.bottomCenter,
      child: Material(
        color: Theme.of(context).colorScheme.secondaryContainer,
        borderRadius: BorderRadius.circular(8),
        child: Padding(
          padding: const EdgeInsets.all(12),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              Text(items.isEmpty
                  ? label('无法读取对方提供的文件', 'The offered files could not be read')
                  : label('对方发送了 ${items.length} 项文件', '${items.length} items offered')),
              if (names.isNotEmpty)
                Text(names, maxLines: 2, overflow: TextOverflow.ellipsis),
              Wrap(
                spacing: 8,
                children: [
                  TextButton(
                    onPressed: opened ? null : () => offers.remove(offer),
                    child: Text(label('忽略', 'Dismiss')),
                  ),
                  FilledButton(
                    onPressed: opened || items.isEmpty
                        ? null
                        : () => _openFileOffer(ffi, offer),
                    child: Text(label('选择保存位置', 'Choose where to save')),
                  ),
                ],
              ),
            ],
          ),
        ),
      ),
    );
  }

  Future<void> _openFileOffer(FFI ffi, String offer) async {
    final recipient = _desktopFileRecipient();
    if (_openingFileOffer.value ||
        recipient == null ||
        recipient.session != ffi) {
      return;
    }
    _openingFileOffer.value = true;
    try {
      final accepted = await connect(context, recipient.fingerprint,
          isFileTransfer: true, offeredFiles: offer);
      if (accepted == true) {
        ffi.ffiModel.desktopFileDrops.remove(offer);
      } else if (mounted) {
        showToast(subnetText(
            context,
            '文件传输窗口暂时无法接收，请稍后重试',
            'File transfer could not accept these files. Try again shortly.'));
      }
    } catch (e) {
      debugPrint('Could not open file transfer for offered files: $e');
      if (mounted) {
        showToast(subnetText(
            context, '无法打开文件传输窗口', 'Could not open file transfer'));
      }
    } finally {
      if (mounted) _openingFileOffer.value = false;
    }
  }

  ({FFI session, String fingerprint})? _desktopFileRecipient() {
    final state = tabController.state.value;
    if (_showScreenWall.value || state.tabs.isEmpty) return null;
    final page = state.selectedTabInfo.page as RemotePage;
    final ffi = page.mountedFfi;
    if (ffi == null ||
        ffi.closed ||
        !ffi.ffiModel.pi.isSet.value ||
        ffi.ffiModel.waitForFirstImage.value ||
        ffi.ffiModel.viewOnly ||
        ffi.inputModel.relativeMouseMode.value) {
      return null;
    }
    final fingerprint = FingerprintState.find(page.id).value;
    return fingerprint.isEmpty ? null : (session: ffi, fingerprint: fingerprint);
  }

  Widget _buildScreenWallTile(TabInfo tab, bool selected) {
    final ffi = (tab.page as RemotePage).mountedFfi;
    final controlling = ffi != null && identical(_wallInputSession.value, ffi);
    final canControl = ffi != null && RemoteScreenWallPreview.canControl(ffi);
    return RemoteScreenWallTile(
      key: ValueKey(tab.key),
      label: DesktopTab.tablabelGetter(tab.key).value,
      openLabel: translate('Open'),
      selected: selected && _wallInputSession.value == null,
      controlling: controlling,
      controlLabel: controlling
          ? subnetText(context, '停止控制', 'Stop controlling')
          : subnetText(context, '控制此设备', 'Control this device'),
      onControl: controlling || canControl
          ? () => _setWallInputSession(controlling ? null : ffi)
          : null,
      onOpen: () {
        _setWallInputSession(null);
        _showScreenWall.value = false;
        tabController.jumpToByKey(tab.key);
      },
      preview: ffi == null
          ? null
          : RemoteScreenWallPreview(
              ffi: ffi,
              acceptsInput: controlling && canControl
                  ? () => _showScreenWall.isTrue &&
                      identical(_wallInputSession.value, ffi) &&
                      RemoteScreenWallPreview.canControl(ffi)
                  : null,
            ),
    );
  }

  void _setWallInputSession(FFI? next) {
    final previous = _wallInputSession.value;
    if (identical(next, previous)) return;
    if (next != null && !RemoteScreenWallPreview.canControl(next)) return;
    if (previous != null) previous.inputModel.setScreenWallFocus(false);
    _wallInputSession.value = next;
  }

  void _openScreenWall() {
    if (tabController.length < 2) return;
    final page = tabController.state.value.selectedTabInfo.page as RemotePage;
    _releaseActiveInput(fallback: page.mountedFfi);
    InputModel.clearDesktopSystemKeyTarget();
    FocusManager.instance.primaryFocus?.unfocus();
    _showScreenWall.value = true;
  }

  void _releaseActiveInput({FFI? fallback}) {
    final active = _activeInputSession ?? fallback;
    _activeInputSession = null;
    if (active == null || active.closed) return;
    final input = active.inputModel;
    if (input.relativeMouseMode.value) {
      input.exitRelativeMouseModeWithKeyRelease();
    }
    input.enterOrLeave(false, releaseImmediately: true);
  }

  void _closeScreenWall() {
    _setWallInputSession(null);
    _showScreenWall.value = false;
    final state = tabController.state.value;
    if (state.tabs.isNotEmpty) {
      tabController.onSelected?.call(state.selectedTabInfo.key);
    }
  }

  // Note: Some dup code to ../widgets/remote_toolbar
  Widget _tabMenuBuilder(String key, CancelFunc cancelFunc) {
    final List<MenuEntryBase<String>> menu = [];
    const EdgeInsets padding = EdgeInsets.only(left: 8.0, right: 5.0);
    final remotePage = tabController.state.value.tabs
        .firstWhere((tab) => tab.key == key)
        .page as RemotePage;
    final ffi = remotePage.ffi;
    final pi = ffi.ffiModel.pi;
    final perms = ffi.ffiModel.permissions;
    final sessionId = ffi.sessionId;
    final toolbarState = remotePage.toolbarState;
    menu.addAll([
      MenuEntryButton<String>(
        childBuilder: (TextStyle? style) => Obx(() => Text(
              translate(
                  toolbarState.hide.isTrue ? 'Show Toolbar' : 'Hide Toolbar'),
              style: style,
            )),
        proc: () {
          toolbarState.switchHide(sessionId);
          cancelFunc();
        },
        padding: padding,
      ),
    ]);

    if (tabController.state.value.tabs.length > 1) {
      final splitAction = MenuEntryButton<String>(
        childBuilder: (TextStyle? style) => Text(
          translate('Move tab to new window'),
          style: style,
        ),
        proc: () async {
          await DesktopMultiWindow.invokeMethod(
              kMainWindowId,
              kWindowEventMoveTabToNewWindow,
              '${windowId()},$key,$sessionId,RemoteDesktop');
          cancelFunc();
        },
        padding: padding,
      );
      menu.insert(1, splitAction);
    }

    if (perms['restart'] != false &&
        (pi.platform == kPeerPlatformLinux ||
            pi.platform == kPeerPlatformWindows ||
            pi.platform == kPeerPlatformMacOS)) {
      menu.add(MenuEntryButton<String>(
        childBuilder: (TextStyle? style) => Text(
          translate('Restart remote device'),
          style: style,
        ),
        proc: () => showRestartRemoteDevice(
            pi, peerId ?? '', sessionId, ffi.dialogManager),
        padding: padding,
        dismissOnClicked: true,
        dismissCallback: cancelFunc,
      ));
    }

    if (perms['keyboard'] != false && !ffi.ffiModel.viewOnly) {
      menu.add(RemoteMenuEntry.insertLock(sessionId, padding,
          dismissFunc: cancelFunc));

      if (pi.platform == kPeerPlatformLinux || pi.sasEnabled) {
        menu.add(RemoteMenuEntry.insertCtrlAltDel(sessionId, padding,
            dismissFunc: cancelFunc));
      }
    }

    menu.addAll([
      MenuEntryDivider<String>(),
      MenuEntryButton<String>(
        childBuilder: (TextStyle? style) => Text(
          translate('Copy Fingerprint'),
          style: style,
        ),
        proc: () => onCopyFingerprint(FingerprintState.find(key).value),
        padding: padding,
        dismissOnClicked: true,
        dismissCallback: cancelFunc,
      ),
      MenuEntryButton<String>(
        childBuilder: (TextStyle? style) => Text(
          translate('Close'),
          style: style,
        ),
        proc: () async {
          if (await desktopTryShowTabAuditDialogCloseCancelled(
            id: key,
            tabController: tabController,
          )) {
            return;
          }
          tabController.closeBy(key);
          cancelFunc();
        },
        padding: padding,
      )
    ]);

    return mod_menu.PopupMenu<String>(
      items: menu
          .map((entry) => entry.build(
              context,
              const MenuConfig(
                commonColor: _MenuTheme.blueColor,
                height: _MenuTheme.height,
                dividerHeight: _MenuTheme.dividerHeight,
              )))
          .expand((i) => i)
          .toList(),
    );
  }

  void onRemoveId(String id) async {
    if (_wallInputSession.value?.id == id) _setWallInputSession(null);
    if (tabController.state.value.tabs.isEmpty) {
      _showScreenWall.value = false;
      _activeInputSession = null;
      // Keep calling until the window status is hidden.
      //
      // Workaround for Windows:
      // If you click other buttons and close in msgbox within a very short period of time, the close may fail.
      // `await WindowController.fromWindowId(windowId()).close();`.
      Future<void> loopCloseWindow() async {
        int c = 0;
        final windowController = WindowController.fromWindowId(windowId());
        while (c < 20 &&
            tabController.state.value.tabs.isEmpty &&
            (!await windowController.isHidden())) {
          await windowController.close();
          await Future.delayed(Duration(milliseconds: 100));
          c++;
        }
      }

      loopCloseWindow();
    }
    ConnectionTypeState.delete(id);
    // Clean up relative mouse mode state for this peer.
    stateGlobal.relativeMouseModeState.remove(id);
    _update_remote_count();
  }

  int windowId() {
    return widget.params["windowId"];
  }

  Future<bool> handleWindowCloseButton() async {
    final connLength = tabController.length;
    if (connLength == 1) {
      if (await desktopTryShowTabAuditDialogCloseCancelled(
        id: tabController.state.value.tabs[0].key,
        tabController: tabController,
      )) {
        return false;
      }
    }
    if (connLength <= 1) {
      tabController.clear();
      return true;
    } else {
      final bool res;
      if (!option2bool(kOptionEnableConfirmClosingTabs,
          bind.mainGetLocalOption(key: kOptionEnableConfirmClosingTabs))) {
        res = true;
      } else {
        res = await closeConfirmDialog();
      }
      if (res) {
        tabController.clear();
      }
      return res;
    }
  }

  _update_remote_count() =>
      RemoteCountState.find().value = tabController.length;

  Future<dynamic> _remoteMethodHandler(call, fromWindowId) async {
    debugPrint(
        "[Remote Page] call ${call.method} from window $fromWindowId");

    dynamic returnValue;
    // for simplify, just replace connectionId
    if (call.method == kWindowEventNewRemoteDesktop) {
      final args = jsonDecode(call.arguments);
      final id = args['id'];
      final sessionId = args['session_id'];
      final tabWindowId = args['tab_window_id'];
      final display = args['display'];
      final displays = args['displays'];
      final screenRect = parseParamScreenRect(args);
      final prePeerCount = tabController.length;
      if (prePeerCount == 0) _showScreenWall.value = false;
      Future.delayed(Duration.zero, () async {
        if (stateGlobal.fullscreen.isTrue) {
          await WindowController.fromWindowId(windowId()).setFullscreen(false);
          stateGlobal.setFullscreen(false, procWnd: false);
        }
        if (_showScreenWall.isFalse) {
          await setNewConnectWindowFrame(windowId(), id!, prePeerCount,
              WindowType.RemoteDesktop, display, screenRect);
        }
        Future.delayed(Duration(milliseconds: isWindows ? 100 : 0), () async {
          await windowOnTop(windowId());
        });
      });
      ConnectionTypeState.init(id);
      tabController.add(TabInfo(
        key: id,
        label: id,
        selectedIcon: selectedIcon,
        unselectedIcon: unselectedIcon,
        onTabCloseButton: () async {
          if (await desktopTryShowTabAuditDialogCloseCancelled(
            id: id,
            tabController: tabController,
          )) {
            return;
          }
          tabController.closeBy(id);
        },
        page: RemotePage(
          key: ValueKey(id),
          id: id,
          sessionId: sessionId == null ? null : SessionID(sessionId),
          tabWindowId: tabWindowId,
          display: display,
          displays: displays?.cast<int>(),
          password: args['password'],
          toolbarState: ToolbarState(),
          tabController: tabController,
        ),
      ));
    } else if (call.method == kWindowDisableGrabKeyboard) {
      // ???
    } else if (call.method == "onDestroy") {
      tabController.clear();
    } else if (call.method == kWindowActionRebuild) {
      reloadCurrentWindow();
    } else if (call.method == kWindowEventActiveSession) {
      final jumpOk = tabController.jumpToByKey(call.arguments);
      if (jumpOk) {
        if (_showScreenWall.isTrue) _closeScreenWall();
        windowOnTop(windowId());
      }
      return jumpOk;
    } else if (call.method == kWindowEventActiveDisplaySession) {
      final args = jsonDecode(call.arguments);
      final id = args['id'];
      final display = args['display'];
      final jumpOk = tabController.jumpToByKeyAndDisplay(id, display);
      if (jumpOk) {
        if (_showScreenWall.isTrue) _closeScreenWall();
        windowOnTop(windowId());
      }
      return jumpOk;
    } else if (call.method == kWindowEventGetRemoteList) {
      return tabController.state.value.tabs
          .map((e) => e.key)
          .toList()
          .join(',');
    } else if (call.method == kWindowEventGetSessionIdList) {
      return tabController.state.value.tabs
          .map((e) => '${e.key},${(e.page as RemotePage).ffi.sessionId}')
          .toList()
          .join(';');
    } else if (call.method == kWindowEventGetCachedSessionData) {
      // Ready to show new window and close old tab.
      final args = jsonDecode(call.arguments);
      final id = args['id'];
      final close = args['close'];
      try {
        final remotePage = tabController.state.value.tabs
            .firstWhere((tab) => tab.key == id)
            .page as RemotePage;
        returnValue = remotePage.ffi.ffiModel.cachedPeerData.toString();
      } catch (e) {
        debugPrint('Failed to get cached session data: $e');
      }
      if (close && returnValue != null) {
        closeSessionOnDispose[id] = false;
        tabController.closeBy(id);
      }
    } else if (call.method == kWindowEventRemoteWindowCoords) {
      if (_showScreenWall.isTrue || tabController.length == 0) return null;
      final remotePage =
          tabController.state.value.selectedTabInfo.page as RemotePage;
      final ffi = remotePage.ffi;
      final displayRect = ffi.ffiModel.displaysRect();
      if (displayRect != null) {
        final wc = WindowController.fromWindowId(windowId());
        Rect? frame;
        try {
          frame = await wc.getFrame();
        } catch (e) {
          debugPrint(
              "Failed to get frame of window $windowId, it may be hidden");
        }
        if (frame != null) {
          ffi.cursorModel.moveLocal(0, 0);
          final coords = RemoteWindowCoords(
              frame,
              CanvasCoords.fromCanvasModel(ffi.canvasModel),
              CursorCoords.fromCursorModel(ffi.cursorModel),
              displayRect);
          returnValue = jsonEncode(coords.toJson());
        }
      }
    } else if (call.method == kWindowEventSetFullscreen) {
      stateGlobal.setFullscreen(call.arguments == 'true');
    }
    _update_remote_count();
    return returnValue;
  }
}

/// A widget that displays a hint in the tab bar when relative mouse mode is active.
/// This helps users remember how to exit relative mouse mode.
class _RelativeMouseModeHint extends StatelessWidget {
  final DesktopTabController tabController;

  const _RelativeMouseModeHint({Key? key, required this.tabController})
      : super(key: key);

  @override
  Widget build(BuildContext context) {
    return Obx(() {
      // Check if there are any tabs
      if (tabController.state.value.tabs.isEmpty) {
        return const SizedBox.shrink();
      }

      // Get current selected tab's RemotePage
      final selectedTabInfo = tabController.state.value.selectedTabInfo;
      if (selectedTabInfo.page is! RemotePage) {
        return const SizedBox.shrink();
      }

      final remotePage = selectedTabInfo.page as RemotePage;
      final String peerId = remotePage.id;

      // Use global state to check relative mouse mode (synced from InputModel).
      // This avoids timing issues with FFI registration.
      final isRelativeMouseMode =
          stateGlobal.relativeMouseModeState[peerId] ?? false;

      if (!isRelativeMouseMode) {
        return const SizedBox.shrink();
      }

      return Container(
        padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 4),
        margin: const EdgeInsets.only(right: 8),
        decoration: BoxDecoration(
          color: Colors.orange.withOpacity(0.2),
          borderRadius: BorderRadius.circular(4),
          border: Border.all(color: Colors.orange.withOpacity(0.5)),
        ),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(
              Icons.mouse,
              size: 14,
              color: Colors.orange[700],
            ),
            const SizedBox(width: 4),
            Text(
              translate(
                  'rel-mouse-exit-{${isMacOS ? "Cmd+G" : "Ctrl+Alt"}}-tip'),
              style: TextStyle(
                fontSize: 11,
                color: Colors.orange[700],
              ),
            ),
          ],
        ),
      );
    });
  }
}
