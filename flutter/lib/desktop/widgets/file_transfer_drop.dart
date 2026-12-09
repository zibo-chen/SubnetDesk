import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:desktop_drop/desktop_drop.dart';
import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter_hbb/common/widgets/subnet_ui.dart';
import 'package:flutter_hbb/models/file_model.dart';
import 'package:path/path.dart' as path;

SelectedItems receivedDesktopFiles(String offer, {required bool isWindows}) {
  final selected = SelectedItems(isLocal: false);
  final filePaths = isWindows ? PathUtil.windowsContext : PathUtil.posixContext;
  final Set<String> seen = {};
  try {
    final rows = jsonDecode(offer);
    if (rows is! List || rows.length > 64) return selected;
    for (final row in rows) {
      if (row is! Map) continue;
      final source = row['path'];
      final name = row['name'];
      final size = row['size'];
      if (source is! String ||
          name is! String ||
          size is! int ||
          size < 0 ||
          !filePaths.isAbsolute(source) ||
          source.contains('\u0000') ||
          filePaths.basename(source) != name ||
          !PathUtil.validName(name, isWindows) ||
          !seen.add(source)) {
        continue;
      }
      selected.add(
        Entry()
          ..path = source
          ..name = name
          ..size = size
          ..entryType = row['directory'] == true ? 0 : 4,
      );
    }
  } on FormatException {
    return selected;
  }
  return selected;
}

String? remainingDesktopFileOffer(
    SelectedItems files, Set<String> submittedPaths) {
  final remaining = [
    for (final item in files.items)
      if (!submittedPaths.contains(item.path))
        {
          'path': item.path,
          'name': item.name,
          'directory': item.isDirectory,
          'size': item.size,
        },
  ];
  return remaining.isEmpty ? null : jsonEncode(remaining);
}

List<String> nativeFileDropPaths(Iterable<String> paths) => paths
    .where((file) => path.isAbsolute(file) && path.basename(file).isNotEmpty)
    .toSet()
    .toList();

Future<SelectedItems> readNativeFileDrop(Iterable<String> paths) async {
  final items = SelectedItems(isLocal: true);
  for (final file in nativeFileDropPaths(paths)) {
    final stat = await FileStat.stat(file);
    final isDirectory = stat.type == FileSystemEntityType.directory;
    if (!isDirectory && stat.type != FileSystemEntityType.file) continue;
    items.add(
      Entry()
        ..path = file
        ..name = path.basename(file)
        ..entryType = isDirectory ? 0 : 4
        ..size = isDirectory ? 0 : stat.size,
    );
  }
  return items;
}

class RemoteDesktopFileDrop extends StatefulWidget {
  const RemoteDesktopFileDrop({
    super.key,
    required this.enabled,
    required this.onDrop,
    required this.child,
    required this.recipient,
    this.hoverLabel,
  }) : assert(!enabled || recipient != null);

  final bool enabled;
  final Object? recipient;
  final ValueChanged<List<String>> onDrop;
  final Widget child;
  final String? hoverLabel;

  @override
  State<RemoteDesktopFileDrop> createState() => _RemoteDesktopFileDropState();
}

class _RemoteDesktopFileDropState extends State<RemoteDesktopFileDrop> {
  bool _hovering = false;
  Object? _dragRecipient;
  bool _invalidatedDrop = false;

  @override
  void didUpdateWidget(covariant RemoteDesktopFileDrop oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (_dragRecipient != null &&
        (!widget.enabled || _dragRecipient != widget.recipient)) {
      _invalidatedDrop = true;
    }
  }

  @override
  Widget build(BuildContext context) => DropTarget(
    // Keep receiving events for this drag while temporarily disabled. An
    // ordinary drag update must not look like a new drag over the next tab.
    enable: widget.enabled || _hovering,
    onDragEntered: (_) => setState(() {
      _hovering = true;
      _dragRecipient = widget.recipient;
      _invalidatedDrop = !widget.enabled;
    }),
    // The plugin also reports an exit immediately before a completed drop.
    onDragExited: (_) => setState(() => _hovering = false),
    onDragDone: (details) {
      final canDrop = widget.enabled && !_invalidatedDrop;
      _dragRecipient = null;
      _invalidatedDrop = false;
      if (!canDrop) return;
      final files = nativeFileDropPaths(details.files.map((file) => file.path));
      if (files.isNotEmpty) widget.onDrop(files);
    },
    child: Stack(
      fit: StackFit.passthrough,
      children: [
        widget.child,
        if (_hovering && widget.enabled && !_invalidatedDrop)
          Positioned.fill(
            child: IgnorePointer(
              child: DecoratedBox(
                decoration: BoxDecoration(
                  border: Border.all(
                    color: Theme.of(context).colorScheme.primary,
                    width: 2,
                  ),
                ),
                child: Align(
                  alignment: Alignment.bottomCenter,
                  child: Padding(
                    padding: const EdgeInsets.all(12),
                    child: Chip(
                      avatar: const Icon(Icons.upload_file_outlined),
                      label: Text(
                        widget.hoverLabel ??
                            subnetText(
                              context,
                              '松开后选择远端文件夹',
                              'Drop to choose a remote folder',
                            ),
                      ),
                    ),
                  ),
                ),
              ),
            ),
          ),
      ],
    ),
  );
}

class _FileTransferDrag {
  _FileTransferDrag(this.source, this.entry);

  final FileController source;
  final Entry entry;
  late final SelectedItems items = SelectedItems(isLocal: source.isLocal);
  ({FileController pane, String path})? target;

  void captureSelection() {
    target = null;
    final selected = source.selectedItems.items;
    final batch = selected.contains(entry) ? selected : [entry];
    items.items
      ..clear()
      ..addAll(batch.where((item) => !item.isDrive && item.path.isNotEmpty));
  }
}

class FileTransferDraggable extends StatelessWidget {
  const FileTransferDraggable({
    super.key,
    required this.source,
    required this.entry,
    required this.child,
  });

  final FileController source;
  final Entry entry;
  final Widget child;

  @override
  Widget build(BuildContext context) {
    if (entry.isDrive || entry.path.isEmpty) return child;
    final data = _FileTransferDrag(source, entry);
    return Draggable<_FileTransferDrag>(
      data: data,
      maxSimultaneousDrags: 1,
      affinity: Axis.horizontal,
      allowedButtonsFilter: (buttons) => buttons == kPrimaryButton,
      onDragStarted: data.captureSelection,
      feedback: Material(
        elevation: 4,
        borderRadius: BorderRadius.circular(6),
        child: Container(
          constraints: const BoxConstraints(maxWidth: 220),
          padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
          child: Text(entry.name, overflow: TextOverflow.ellipsis),
        ),
      ),
      child: child,
    );
  }
}

class FileTransferDropTarget extends StatelessWidget {
  const FileTransferDropTarget({
    super.key,
    required this.source,
    required this.destination,
    required this.child,
    this.folder,
  });

  final FileController source;
  final FileController destination;
  final Entry? folder;
  final Widget child;

  String get _path => folder?.path ?? destination.directory.value.path;

  bool _accepts(_FileTransferDrag drag, String path) =>
      identical(drag.source, source) &&
      source.isLocal != destination.isLocal &&
      drag.items.items.isNotEmpty &&
      destination.directoryData().canReceiveFiles(path);

  static String? _pathAt(
    BuildContext context,
    Offset position,
    FileController destination,
  ) {
    final hit = HitTestResult();
    WidgetsBinding.instance.hitTestInView(
      hit,
      position,
      View.of(context).viewId,
    );
    for (final entry in hit.path) {
      final target = entry.target;
      if (target is RenderMetaData) {
        final value = target.metaData;
        if (value is ({FileController pane, Entry? folder}) &&
            identical(value.pane, destination)) {
          return value.folder?.path ?? destination.directory.value.path;
        }
      }
    }
    return null;
  }

  @override
  Widget build(BuildContext context) {
    final target = DragTarget<_FileTransferDrag>(
      onWillAcceptWithDetails: (details) {
        final path = _path;
        if (!_accepts(details.data, path)) return false;
        details.data.target = (pane: destination, path: path);
        return true;
      },
      onAcceptWithDetails: (details) {
        final path = _path;
        final accepted = details.data.target;
        if (accepted == null ||
            !identical(accepted.pane, destination) ||
            accepted.path != path) {
          ScaffoldMessenger.maybeOf(context)?.showSnackBar(
            SnackBar(
              content: Text(
                subnetText(
                  context,
                  '目标文件夹已更改，请重新拖放文件',
                  'Destination folder changed. Drop the files again.',
                ),
              ),
            ),
          );
          return;
        }
        if (!_accepts(details.data, path)) return;
        unawaited(
          source.sendFiles(
            details.data.items,
            destination.directoryData(),
            destinationPath: path,
          ),
        );
      },
      builder: (context, candidates, rejected) {
        if (candidates.isEmpty) return child;
        return DecoratedBox(
          position: DecorationPosition.foreground,
          decoration: BoxDecoration(
            border: Border.all(color: Theme.of(context).colorScheme.primary),
            borderRadius: BorderRadius.circular(5),
          ),
          child: child,
        );
      },
    );
    return MetaData(
      metaData: (pane: destination, folder: folder),
      behavior: HitTestBehavior.translucent,
      child: target,
    );
  }
}

class NativeFileTransferDropTarget extends StatelessWidget {
  const NativeFileTransferDropTarget({
    super.key,
    required this.source,
    required this.destination,
    required this.child,
  });

  final FileController source;
  final FileController destination;
  final Widget child;

  Future<void> _sendDrop(BuildContext context, DropDoneDetails details) async {
    final path = FileTransferDropTarget._pathAt(
      context,
      details.globalPosition,
      destination,
    );
    final destinationData = destination.directoryData();
    if (path == null || !destinationData.canReceiveFiles(path)) return;
    final items = await readNativeFileDrop(
      details.files.map((file) => file.path),
    );
    if (!context.mounted || items.items.isEmpty) return;
    await source.sendFiles(items, destinationData, destinationPath: path);
  }

  @override
  Widget build(BuildContext context) => DropTarget(
    enable: source.isLocal && !destination.isLocal,
    onDragDone: (detail) => unawaited(_sendDrop(context, detail)),
    child: child,
  );
}
