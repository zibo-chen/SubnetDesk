import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/subnet_ui.dart';
import 'package:flutter_hbb/desktop/widgets/file_transfer_drop.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:path/path.dart' as path;

class DesktopFileOfferDialog extends StatefulWidget {
  const DesktopFileOfferDialog({super.key});

  @override
  State<DesktopFileOfferDialog> createState() => _DesktopFileOfferDialogState();
}

class _DesktopFileOfferDialogState extends State<DesktopFileOfferDialog> {
  final _targets = bind.mainGetDesktopFileDropTargets().then((value) {
    return (jsonDecode(value) as List).cast<Map<String, dynamic>>();
  });
  int? _target;
  List<String> _files = const [];
  bool _sending = false;
  bool _failed = false;

  String _label(String zh, String en) => subnetText(context, zh, en);

  Future<void> _send() async {
    final connId = _target;
    if (_sending || connId == null || _files.isEmpty || _files.length > 64) {
      return;
    }
    setState(() {
      _sending = true;
      _failed = false;
    });
    try {
      final error = await bind.mainOfferDesktopFiles(
        connId: connId,
        paths: _files,
      );
      if (error.isNotEmpty) throw StateError(error);
      if (mounted) Navigator.of(context).pop(true);
    } catch (error) {
      debugPrint('Could not offer dropped files: $error');
      if (mounted) {
        setState(() {
          _sending = false;
          _failed = true;
        });
      }
    }
  }

  @override
  Widget build(BuildContext context) => FutureBuilder(
    future: _targets,
    builder: (context, snapshot) {
      final targets = snapshot.data ?? const <Map<String, dynamic>>[];
      final recipient = _target;
      final canSend =
          recipient != null && _files.isNotEmpty && _files.length <= 64;
      return AlertDialog(
        title: Text(_label('向控制端发送文件', 'Send files to the controller')),
        content: SizedBox(
          width: 420,
          child: snapshot.connectionState != ConnectionState.done
              ? const LinearProgressIndicator()
              : targets.isEmpty
              ? Text(
                  snapshot.hasError
                      ? _label('无法读取当前连接', 'Could not load current connections')
                      : _label(
                          '没有支持接收拖放文件的控制端连接',
                          'No connected controller supports file drops',
                        ),
                )
              : Column(
                  mainAxisSize: MainAxisSize.min,
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                    DropdownButton<int>(
                      isExpanded: true,
                      value: _target,
                      hint: Text(_label('选择控制端', 'Choose a controller')),
                      items: [
                        for (final target in targets)
                          DropdownMenuItem(
                            value: target['id'] as int,
                            child: Text(
                              "${target['name']} · ${target['address']} · #${target['id']}",
                              overflow: TextOverflow.ellipsis,
                            ),
                          ),
                      ],
                      onChanged: _sending
                          ? null
                          : (id) => setState(() {
                              _target = id;
                              _files = const [];
                              _failed = false;
                            }),
                    ),
                    RemoteDesktopFileDrop(
                      enabled: recipient != null && !_sending,
                      recipient: recipient,
                      hoverLabel: _label('松开以选中文件', 'Drop to select files'),
                      onDrop: (files) {
                        if (recipient != _target || _sending) return;
                        setState(() {
                          _files = files;
                          _failed = false;
                        });
                      },
                      child: Container(
                        constraints: const BoxConstraints(minHeight: 144),
                        padding: const EdgeInsets.all(12),
                        alignment: Alignment.center,
                        color: Theme.of(
                          context,
                        ).colorScheme.surfaceContainerHigh,
                        child: Text(
                          _files.isEmpty
                              ? _label(
                                  '将本机文件或文件夹拖到这里',
                                  'Drag files or folders from this device here',
                                )
                              : _files.map(path.basename).join(', '),
                          maxLines: 4,
                          overflow: TextOverflow.ellipsis,
                        ),
                      ),
                    ),
                    if (_files.length > 64)
                      Text(_label('单次最多发送 64 项', 'Select at most 64 items')),
                    if (_failed)
                      Text(
                        _label(
                          '发送失败，请检查文件和当前连接',
                          'Could not send the offer. Check the files and connection.',
                        ),
                      ),
                  ],
                ),
        ),
        actions: [
          TextButton(
            onPressed: _sending ? null : () => Navigator.of(context).pop(),
            child: Text(_label('关闭', 'Close')),
          ),
          if (targets.isNotEmpty)
            FilledButton(
              onPressed: _sending || !canSend ? null : _send,
              child: Text(_label('发送', 'Send')),
            ),
        ],
      );
    },
  );
}
