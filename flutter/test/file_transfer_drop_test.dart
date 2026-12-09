import 'dart:io';
import 'dart:ui';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/widgets/file_transfer_drop.dart';
import 'package:flutter_hbb/models/file_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';

class _TransferController implements FileController {
  _TransferController(this.isLocal, String path) {
    directory.value.path = path;
  }

  @override
  final bool isLocal;
  @override
  final directory = FileDirectory().obs;
  @override
  late final selectedItems = SelectedItems(isLocal: isLocal);

  final sent = <({List<Entry> entries, String destination})>[];

  @override
  DirectoryData directoryData() =>
      DirectoryData(directory.value, DirectoryOptions());

  @override
  Future<Set<String>> sendFiles(
    SelectedItems items,
    DirectoryData otherSideData, {
    String? destinationPath,
  }) async {
    expect(items.isLocal, isLocal);
    sent.add((
      entries: List.of(items.items),
      destination: destinationPath ?? otherSideData.directory.path,
    ));
    return items.items.map((entry) => entry.path).toSet();
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

Entry _entry(String name, String path, {bool directory = false}) => Entry()
  ..name = name
  ..path = path
  ..entryType = directory ? 0 : 4;

Widget _pane(
  _TransferController controller,
  _TransferController opposite,
  List<Entry> entries,
) {
  Widget pane = FileTransferDropTarget(
    source: opposite,
    destination: controller,
    child: Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        for (final entry in entries) _row(entry, controller, opposite),
        Expanded(
          child: ColoredBox(
            key: ValueKey(controller.isLocal ? 'local-space' : 'remote-space'),
            color: Colors.transparent,
          ),
        ),
      ],
    ),
  );
  if (!controller.isLocal) {
    pane = NativeFileTransferDropTarget(
      source: opposite,
      destination: controller,
      child: pane,
    );
  }
  return SizedBox(width: 260, height: 280, child: pane);
}

Widget _row(Entry entry, FileController pane, FileController opposite) {
  final row = FileTransferDraggable(
    source: pane,
    entry: entry,
    child: SizedBox(
      key: ValueKey(entry.name),
      height: 56,
      child: Center(child: Text(entry.name)),
    ),
  );
  if (!entry.isDirectory) return row;
  return FileTransferDropTarget(
    source: opposite,
    destination: pane,
    folder: entry,
    child: row,
  );
}

Widget _window(Widget body) => MaterialApp(home: Scaffold(body: body));

Future<void> _drag(
  WidgetTester tester,
  String from,
  String to, {
  VoidCallback? afterStart,
}) async {
  final gesture = await tester.startGesture(
    tester.getCenter(find.byKey(ValueKey(from))),
    kind: PointerDeviceKind.mouse,
  );
  await gesture.moveBy(const Offset(32, 0));
  await tester.pump();
  afterStart?.call();
  await gesture.moveTo(tester.getCenter(find.byKey(ValueKey(to))));
  await tester.pump();
  await gesture.up();
  await tester.pumpAndSettle();
}

Future<void> _nativeDrop(
  WidgetTester tester,
  Offset point,
  List<String> paths, {
  Offset? releasedAt,
  Future<void> Function()? beforeDrop,
}) async {
  final messenger =
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger;
  const codec = StandardMethodCodec();
  await messenger.handlePlatformMessage(
    'desktop_drop',
    codec.encodeMethodCall(MethodCall('entered', [point.dx, point.dy])),
    (_) {},
  );
  await beforeDrop?.call();
  if (releasedAt != null) {
    await messenger.handlePlatformMessage(
      'desktop_drop',
      codec.encodeMethodCall(
        MethodCall('updated', [releasedAt.dx, releasedAt.dy]),
      ),
      (_) {},
    );
  }
  await messenger.handlePlatformMessage(
    'desktop_drop',
    codec.encodeMethodCall(MethodCall('performOperation', paths)),
    (_) {},
  );
  await tester.pumpAndSettle();
}

void main() {
  testWidgets('hands uploaded files from the remote window to the main window',
      (tester) async {
    const peerId = 'peer';
    const files = ['/local/report.txt'];
    const channel = MethodChannel('mixin.one/flutter_multi_window_channel');
    final messenger = tester.binding.defaultBinaryMessenger;
    final requests = <Map>[];
    messenger.setMockMethodCallHandler(channel, (call) async {
      expect(call.method, kWindowConnect);
      final args = call.arguments as Map;
      expect(args['targetWindowId'], kMainWindowId);
      requests.add(args['arguments'] as Map);
    });
    addTearDown(() => messenger.setMockMethodCallHandler(channel, null));

    final previousDesktopType = desktopType;
    desktopType = DesktopType.remote;
    addTearDown(() => desktopType = previousDesktopType);
    await tester.pumpWidget(_window(const SizedBox()));
    await connect(tester.element(find.byType(Scaffold)), peerId,
        isFileTransfer: true, droppedFiles: files);

    final request = requests.single;
    expect(request['id'], peerId);
    expect(request['isFileTransfer'], isTrue);
    expect(request['droppedFiles'], files);
  });

  testWidgets('remote desktop stages each native file once while enabled', (
    tester,
  ) async {
    final files = <List<String>>[];
    final scratch = Directory.systemTemp.createTempSync(
      'subnetdesk-remote-drop',
    );
    addTearDown(() => scratch.deleteSync(recursive: true));
    final file = File('${scratch.path}/report.txt')
      ..writeAsStringSync('upload');

    Widget surface(bool enabled) => _window(
      RemoteDesktopFileDrop(
        enabled: enabled,
        recipient: 'peer',
        onDrop: files.add,
        child: const Center(child: Text('Remote display')),
      ),
    );

    await tester.pumpWidget(surface(true));
    final point = tester.getCenter(find.text('Remote display'));
    await _nativeDrop(tester, point, [file.path, file.path, 'relative.txt']);
    expect(files, [
      [file.path],
    ]);

    await tester.pumpWidget(surface(false));
    await _nativeDrop(tester, point, [file.path]);
    expect(files, hasLength(1));
  });

  testWidgets('an in-progress drop cannot move to another remote session', (
    tester,
  ) async {
    final uploads = <(String, List<String>)>[];
    final scratch = Directory.systemTemp.createTempSync('subnetdesk-drop-tab');
    addTearDown(() => scratch.deleteSync(recursive: true));
    final file = File('${scratch.path}/report.txt')..writeAsStringSync('upload');

    Widget surface(String? recipient) => _window(
      RemoteDesktopFileDrop(
        enabled: recipient != null,
        recipient: recipient,
        onDrop: (files) => uploads.add((recipient!, files)),
        child: const Center(child: Text('Remote display')),
      ),
    );

    await tester.pumpWidget(surface('first'));
    final point = tester.getCenter(find.text('Remote display'));
    await _nativeDrop(tester, point, [file.path], beforeDrop: () async {
      await tester.pumpWidget(surface('second'));
    });
    expect(uploads, isEmpty);

    await _nativeDrop(tester, point, [file.path], releasedAt: point,
        beforeDrop: () async {
      await tester.pumpWidget(surface(null));
      await tester.pumpWidget(surface('first'));
    });
    expect(uploads, isEmpty);

    await _nativeDrop(tester, point, [file.path],
        beforeDrop: () => tester.pumpWidget(surface('first')));
    expect(uploads.single.$1, 'first');
    expect(uploads.single.$2, [file.path]);
  });

  testWidgets(
    'transfers the selected batch into the remote folder under the drop',
    (tester) async {
      final local = _TransferController(true, '/local');
      final remote = _TransferController(false, r'C:\Incoming');
      final a = _entry('first.txt', '/local/first.txt');
      final b = _entry('second.txt', '/local/second.txt');
      final other = _entry('unselected.txt', '/local/unselected.txt');
      final folder = _entry('archive', r'C:\Incoming\archive', directory: true);
      local.selectedItems.add(a);
      local.selectedItems.add(b);
      await tester.pumpWidget(
        _window(
          Row(
            children: [
              _pane(local, remote, [a, b, other]),
              _pane(remote, local, [folder]),
            ],
          ),
        ),
      );

      await _drag(
        tester,
        b.name,
        folder.name,
        afterStart: local.selectedItems.clear,
      );

      expect(local.sent.single.entries, [a, b]);
      expect(local.sent.single.destination, folder.path);
      expect(remote.sent, isEmpty);
    },
  );

  testWidgets(
    'downloads to the current local directory when dropped on the pane',
    (tester) async {
      final local = _TransferController(true, '/local/downloads');
      final remote = _TransferController(false, r'C:\Source');
      final file = _entry('remote.txt', r'C:\Source\remote.txt');
      await tester.pumpWidget(
        _window(
          Row(
            children: [
              _pane(local, remote, []),
              _pane(remote, local, [file]),
            ],
          ),
        ),
      );

      await _drag(tester, file.name, 'remote-space');
      expect(remote.sent, isEmpty);
      await _drag(tester, file.name, 'local-space');

      expect(remote.sent.single.entries, [file]);
      expect(remote.sent.single.destination, '/local/downloads');
      expect(local.sent, isEmpty);
    },
  );

  testWidgets(
    'rejects an in-app drop when the destination changes under the pointer',
    (tester) async {
      final local = _TransferController(true, '/local');
      final remote = _TransferController(false, r'C:\Incoming');
      final file = _entry('local.txt', '/local/local.txt');
      await tester.pumpWidget(
        _window(
          Row(
            children: [
              _pane(local, remote, [file]),
              _pane(remote, local, []),
            ],
          ),
        ),
      );

      final gesture = await tester.startGesture(
        tester.getCenter(find.byKey(ValueKey(file.name))),
        kind: PointerDeviceKind.mouse,
      );
      await gesture.moveBy(const Offset(32, 0));
      await gesture.moveTo(
        tester.getCenter(find.byKey(const ValueKey('remote-space'))),
      );
      await tester.pump();

      remote.directory.value.path = r'C:\Other';
      await gesture.up();
      await tester.pumpAndSettle();
      expect(local.sent, isEmpty);
      expect(
        find.text('Destination folder changed. Drop the files again.'),
        findsOneWidget,
      );

      await _drag(tester, file.name, 'remote-space');
      expect(local.sent.single.destination, r'C:\Other');
    },
  );

  testWidgets(
    'uploads operating system files and directories to a remote folder',
    (tester) async {
      final local = _TransferController(true, '/a-different-local-directory');
      final remote = _TransferController(false, r'C:\Incoming');
      final folder = _entry('archive', r'C:\Incoming\archive', directory: true);
      final scratch = Directory.systemTemp.createTempSync(
        'subnetdesk-drop-test',
      );
      addTearDown(() => scratch.deleteSync(recursive: true));
      final file = File('${scratch.path}/file.txt')..writeAsStringSync('abc');
      final empty = Directory('${scratch.path}/empty')..createSync();
      await tester.pumpWidget(_window(_pane(remote, local, [folder])));

      final point = tester.getCenter(find.byKey(ValueKey(folder.name)));
      final hoverPoint = tester.getCenter(
        find.byKey(const ValueKey('remote-space')),
      );
      final context = tester.element(find.byKey(ValueKey(folder.name)));
      final modal = showDialog<void>(
        context: context,
        builder: (context) => const AlertDialog(content: Text('Confirm')),
      );
      await tester.pumpAndSettle();
      await _nativeDrop(tester, point, [file.path, empty.path]);
      expect(local.sent, isEmpty);
      Navigator.of(context).pop();
      await tester.pumpAndSettle();
      await modal;

      await tester.runAsync(() async {
        await _nativeDrop(tester, hoverPoint, [
          file.path,
          empty.path,
        ], releasedAt: point);
        for (var attempt = 0; local.sent.isEmpty && attempt < 50; attempt++) {
          await Future<void>.delayed(const Duration(milliseconds: 10));
        }
      });

      expect(local.sent.single.destination, folder.path);
      expect(local.sent.single.entries.map((item) => item.path), [
        file.path,
        empty.path,
      ]);
      expect(local.sent.single.entries.map((item) => item.isDirectory), [
        false,
        true,
      ]);
      expect(local.sent.single.entries.first.size, 3);
      expect(remote.sent, isEmpty);
    },
  );
}
