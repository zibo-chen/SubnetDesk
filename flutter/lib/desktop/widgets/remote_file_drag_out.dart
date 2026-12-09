import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:math';

import 'package:flutter/gestures.dart';
import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';

import '../../models/model.dart';
import '../../models/platform_model.dart';

class RemoteFileDragOut extends StatefulWidget {
  const RemoteFileDragOut({
    super.key,
    required this.session,
    required this.child,
  });

  static final enabled =
      const String.fromEnvironment('SUBNETDESK_EXPERIMENTAL_DRAG_OUT') == '1' ||
      Platform.environment['SUBNETDESK_EXPERIMENTAL_DRAG_OUT'] == '1';

  final FFI? session;
  final Widget child;

  @override
  State<RemoteFileDragOut> createState() => _RemoteFileDragOutState();
}

class _RemoteFileDragOutState extends State<RemoteFileDragOut> {
  static const _native = MethodChannel('org.rustdesk.rustdesk/file_drag_out');
  static final _random = Random.secure();

  FFI? _gestureSession;
  int? _pointer;
  bool _probed = false;
  _DragRequest? _drag;
  Timer? _idle;

  @override
  void initState() {
    super.initState();
    _native.setMethodCallHandler(_handleNative);
  }

  @override
  void dispose() {
    _native.setMethodCallHandler(null);
    _finish();
    super.dispose();
  }

  void _down(PointerDownEvent event) {
    final session = widget.session;
    if (event.kind != PointerDeviceKind.mouse ||
        event.buttons != kPrimaryMouseButton ||
        session == null ||
        !session.ffiModel.keyboard ||
        session.ffiModel.pi.platformAdditions['experimental_file_drag_out'] !=
            true) {
      return;
    }
    _pointer = event.pointer;
    _gestureSession = session;
    _probed = false;
  }

  void _end(PointerEvent event) {
    if (event.pointer == _pointer) {
      _pointer = null;
      _gestureSession = null;
    }
  }

  void _move(PointerMoveEvent event) {
    final session = _gestureSession;
    if (event.pointer != _pointer ||
        event.buttons != kPrimaryMouseButton ||
        session == null ||
        !identical(session, widget.session) ||
        _probed ||
        _drag != null) {
      return;
    }
    final view = View.of(context);
    final bounds = Offset.zero & (view.physicalSize / view.devicePixelRatio);
    if (bounds.contains(event.position)) return;
    _probed = true;
    unawaited(_probe(session, event.pointer));
  }

  Future<void> _probe(FFI session, int pointer) async {
    final drag = _DragRequest(session, _random.nextInt(0xffffffff) + 1);
    _drag = drag;
    try {
      final offer = await drag.request('probe', 0, const Duration(seconds: 2));
      if (!mounted ||
          _pointer != pointer ||
          !identical(widget.session, session)) {
        _finish();
        return;
      }
      final entries = jsonDecode(offer['files'] as String);
      if (entries is! List || entries.isEmpty || entries.length > 32) {
        throw const FormatException('Invalid dragged file selection');
      }
      final files = <Map<String, Object>>[];
      for (final entry in entries) {
        if (entry is! Map ||
            entry['name'] is! String ||
            entry['size'] is! int) {
          throw const FormatException('Invalid dragged file');
        }
        final name = entry['name'] as String;
        final size = entry['size'] as int;
        if (name.isEmpty ||
            name == '.' ||
            name == '..' ||
            name.contains(RegExp(r'[/\\\x00]')) ||
            size < 0) {
          throw const FormatException('Invalid dragged filename or size');
        }
        files.add({'name': name, 'size': size});
      }
      drag.sizes = files.map((file) => file['size'] as int).toList();
      final started = await _native.invokeMethod<bool>('begin', {
        'id': drag.id,
        'files': files,
      });
      if (!identical(_drag, drag)) return;
      if (started == true) {
        debugPrint('Remote file drag ${drag.id} handed off to AppKit');
        _resetIdleTimer();
      } else {
        _finish();
      }
    } catch (error) {
      debugPrint('Remote file drag ${drag.id} ended before handoff: $error');
      if (identical(_drag, drag)) _finish();
    }
  }

  Future<Object?> _handleNative(MethodCall call) async {
    final args = call.arguments;
    final drag = _drag;
    if (args is! Map || drag == null || args['id'] != drag.id) {
      throw PlatformException(code: 'drag-expired');
    }
    if (call.method == 'finished') {
      _finish();
      return null;
    }
    final offset = args['offset'];
    final index = args['index'];
    if (call.method != 'read' ||
        index is! int ||
        index < 0 ||
        index >= drag.sizes.length ||
        offset is! int ||
        offset < 0 ||
        offset >= drag.sizes[index]) {
      throw PlatformException(code: 'invalid-drag-read');
    }
    if (offset == 0) debugPrint('Finder accepted remote file drag ${drag.id}');
    _resetIdleTimer();
    final Map<String, dynamic> reply;
    try {
      reply = await drag.read(index, offset);
    } on TimeoutException {
      // A late response cannot be attributed safely after a transport timeout.
      if (identical(_drag, drag)) _finish();
      rethrow;
    }
    if (identical(_drag, drag)) _resetIdleTimer();
    final data = reply['data'];
    if (reply['file_index'] != '$index' ||
        reply['offset'] != '$offset' ||
        data is! String) {
      throw PlatformException(code: 'invalid-drag-block');
    }
    return base64Decode(data);
  }

  void _resetIdleTimer() {
    _idle?.cancel();
    _idle = Timer(const Duration(seconds: 25), _finish);
  }

  void _finish() {
    _idle?.cancel();
    final drag = _drag;
    _drag = null;
    if (drag != null) unawaited(drag.close());
  }

  @override
  Widget build(BuildContext context) => Listener(
    onPointerDown: _down,
    onPointerMove: _move,
    onPointerUp: _end,
    onPointerCancel: _end,
    child: widget.child,
  );
}

class _DragRequest {
  _DragRequest(this.session, this.id) {
    session.ffiModel.onFileDragOutResponse = _receive;
  }

  final FFI session;
  final int id;
  List<int> sizes = const [];
  bool _closed = false;
  Completer<Map<String, dynamic>>? _waiting;
  Future<void> _reads = Future.value();

  void _receive(Map<String, dynamic> reply) {
    final waiting = _waiting;
    if (reply['id'] == '$id' && waiting != null && !waiting.isCompleted) {
      waiting.complete(reply);
    }
  }

  Future<Map<String, dynamic>> request(
    String action,
    int offset,
    Duration timeout, {
    int fileIndex = 0,
  }) async {
    if (_closed) throw StateError('Drag closed');
    if (_waiting != null) throw StateError('Request already pending');
    final waiting = Completer<Map<String, dynamic>>();
    _waiting = waiting;
    try {
      if (!await _send(action, fileIndex, offset)) {
        throw StateError('Control session closed');
      }
      final reply = await waiting.future.timeout(timeout);
      if (reply['error'] case final String error) throw StateError(error);
      return reply;
    } on TimeoutException {
      // Mark closed before the next queued read can send to this lease.
      _closed = true;
      rethrow;
    } finally {
      _waiting = null;
    }
  }

  Future<Map<String, dynamic>> read(int index, int offset) {
    // Finder can invoke several providers concurrently. The control session
    // keeps one block request in flight while each file retains its own offset.
    final read = _reads.then(
      (_) => request(
        'read',
        offset,
        const Duration(seconds: 15),
        fileIndex: index,
      ),
    );
    _reads = read.then<void>((_) {}, onError: (Object _, StackTrace _) {});
    return read;
  }

  Future<bool> _send(String action, int fileIndex, int offset) =>
      bind.sessionFileDragOut(
        sessionId: session.sessionId,
        id: id,
        action: action,
        fileIndex: fileIndex,
        offset: offset,
      );

  Future<void> close() async {
    _closed = true;
    if (session.ffiModel.onFileDragOutResponse == _receive) {
      session.ffiModel.onFileDragOutResponse = null;
    }
    final waiting = _waiting;
    if (waiting != null && !waiting.isCompleted) {
      // Complete with a value so disposal before the bridge returns cannot
      // create an unhandled asynchronous error.
      waiting.complete({'error': 'Drag closed'});
    }
    try {
      await _send('close', 0, 0);
    } catch (error) {
      debugPrint('Remote file drag $id close failed: $error');
    }
  }
}
