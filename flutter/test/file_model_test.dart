import 'dart:async';
import 'dart:convert';

import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/file_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

final _sessionId = UuidValue('00000000-0000-0000-0000-000000000000');

class _FakeFFI implements FFI {
  @override
  String id = 'test-peer';
  @override
  UuidValue get sessionId => _sessionId;
  @override
  late final FfiModel ffiModel = FfiModel(WeakReference(this));

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeFileTransferBridge implements RustdeskImpl {
  final sent = <({String source, String destination, bool download})>[];
  final includeHiddenByJob = <bool>[];
  final created = <({String destination, bool remote})>[];
  void Function(int)? onCreateDirectory;
  StateError? createDirectoryError;
  final failingSources = <String>{};
  final added =
      <({int id, String source, String destination, bool download})>[];
  final resumed = <int>[];
  final submissionOrder = <String>[];
  Completer<void>? submitting;
  Completer<void>? loading;
  Completer<void>? resuming;

  @override
  Future<void> sessionSendFiles({
    required UuidValue sessionId,
    required int actId,
    required String path,
    required String to,
    required int fileNum,
    required bool includeHidden,
    required bool isRemote,
    required bool isDir,
    dynamic hint,
  }) async {
    final submission = submitting;
    if (submission != null) await submission.future;
    if (failingSources.contains(path)) throw StateError('Session is closed');
    submissionOrder.add('send:$actId');
    sent.add((source: path, destination: to, download: isRemote));
    includeHiddenByJob.add(includeHidden);
  }

  @override
  Future<void> sessionAddJob({
    required UuidValue sessionId,
    required int actId,
    required String path,
    required String to,
    required int fileNum,
    required bool includeHidden,
    required bool isRemote,
    dynamic hint,
  }) async {
    added.add((id: actId, source: path, destination: to, download: isRemote));
    await loading?.future;
  }

  @override
  Future<void> sessionResumeJob({
    required UuidValue sessionId,
    required int actId,
    required bool isRemote,
    dynamic hint,
  }) async {
    resumed.add(actId);
    await resuming?.future;
    submissionOrder.add('resume:$actId');
  }

  @override
  Future<void> sessionCancelJob({
    required UuidValue sessionId,
    required int actId,
    dynamic hint,
  }) async {
    submissionOrder.add('cancel:$actId');
  }

  @override
  Future<void> sessionCreateDir({
    required UuidValue sessionId,
    required int actId,
    required String path,
    required bool isRemote,
    dynamic hint,
  }) async {
    final error = createDirectoryError;
    if (error != null) throw error;
    created.add((destination: path, remote: isRemote));
    onCreateDirectory?.call(actId);
  }

  @override
  int versionToNumber({required String v, dynamic hint}) => switch (v) {
        '2.0.0' => 20000,
        '1.3.3' => 10303,
        _ => 0,
      };

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _EmptyFolderFetcher extends FileFetcher {
  _EmptyFolderFetcher() : super(() => _sessionId);

  final started = Completer<void>();
  final listing = Completer<List<FileDirectory>>();

  @override
  Future<List<FileDirectory>> readEmptyDirs(
      String path, bool isLocal, bool showHidden) {
    if (!started.isCompleted) started.complete();
    return listing.future;
  }
}

FileController _createController(FileFetcher fileFetcher,
    {bool isLocal = false, RustdeskImpl? fileTransferBridge}) {
  final ffi = _FakeFFI();
  final jobs = JobController(() => _sessionId, () => null,
      fileTransferBridge: fileTransferBridge);
  if (fileTransferBridge is _FakeFileTransferBridge) {
    fileTransferBridge.onCreateDirectory ??= (id) {
      unawaited(jobs.jobDone({'id': id.toString()}));
    };
  }
  return FileController(
    isLocal: isLocal,
    getSessionID: () => _sessionId,
    rootState: WeakReference(ffi),
    jobController: jobs,
    fileFetcher: fileFetcher,
    getOtherSideDirectoryData: () =>
        DirectoryData(FileDirectory(), DirectoryOptions()),
  );
}

FileDirectory _directory(String path) => FileDirectory()..path = path;

String _directoryJson(String path) => jsonEncode({
      'id': 0,
      'path': path,
      'entries': <Object>[],
    });

String _emptyDirectoriesJson(String path, List<String> directories) =>
    jsonEncode({
      'path': path,
      'empty_dirs': [
        for (final directory in directories)
          jsonDecode(_directoryJson(directory)),
      ],
    });

class _SentRead {
  final String path;
  final bool includeHidden;

  const _SentRead(this.path, this.includeHidden);
}

void main() {
  test('requires a real destination folder instead of the Windows drive list', () {
    final windows =
        DirectoryData(FileDirectory(), DirectoryOptions(isWindows: true));
    final posix = DirectoryData(FileDirectory(), DirectoryOptions());
    expect(windows.canReceiveFiles(''), isFalse);
    expect(windows.canReceiveFiles('/'), isFalse);
    expect(windows.canReceiveFiles(r'C:\'), isTrue);
    expect(posix.canReceiveFiles('/'), isTrue);
  });

  test('validates filenames on the receiving platform', () {
    expect(PathUtil.validName('2026.txt', false), isTrue);
    expect(PathUtil.validName(r'notes\draft', false), isTrue);
    expect(PathUtil.validName(r'notes\draft', true), isFalse);
    expect(PathUtil.validName('nested/file', false), isFalse);
    expect(PathUtil.validName('..', true), isFalse);
    expect(PathUtil.validName('a\u0000b', false), isFalse);
    expect(PathUtil.validName('a\u0000b', true), isFalse);
    expect(PathUtil.validName('draft.txt.', true), isFalse);
    expect(PathUtil.validName('draft.txt ', true), isFalse);
    expect(PathUtil.validName('Con.txt', true), isFalse);
    expect(PathUtil.validName('LPT².txt', true), isFalse);
    expect(PathUtil.validName('Con.txt', false), isTrue);
    expect(PathUtil.validName('.draft.txt', true), isTrue);
  });

  test('both transfer directions use the source pane hidden file setting',
      () async {
    for (final isLocal in [true, false]) {
      for (final showHidden in [true, false]) {
        final bridge = _FakeFileTransferBridge();
        final source = _createController(FileFetcher(() => _sessionId),
            isLocal: isLocal, fileTransferBridge: bridge);
        source.options.value.showHidden = showHidden;
        final selection = SelectedItems(isLocal: isLocal)
          ..add(Entry()
            ..name = 'report.txt'
            ..path = '/shared/report.txt');
        final destination = DirectoryData(_directory('/incoming'),
            DirectoryOptions(showHidden: !showHidden));

        expect(await source.sendFiles(selection, destination),
            {'/shared/report.txt'});
        expect(bridge.sent.single.download, !isLocal);
        expect(bridge.includeHiddenByJob.single, showHidden);
      }
    }
  });

  test('a batch does not start two jobs for the same Windows destination',
      () async {
    final controller = _createController(FileFetcher(() => _sessionId));
    final items = SelectedItems(isLocal: false);
    for (final (path, name) in [
      ('/shared/first/Report.txt', 'Report.txt'),
      ('/shared/second/report.TXT', 'report.TXT'),
    ]) {
      items.add(Entry()
        ..path = path
        ..name = name
        ..entryType = 4);
    }
    final destination = DirectoryData(
        _directory(r'C:\Incoming'), DirectoryOptions(isWindows: true));

    await controller.sendFiles(items, destination);

    expect(controller.jobController.jobTable.length, 2);
    expect(controller.jobController.jobTable.map((job) => job.state),
        everyElement(JobState.error));
    expect(controller.jobController.jobTable.map((job) => job.hasConflictingDestination),
        everyElement(isTrue));
    expect(controller.jobController.jobTable.map((job) => job.to),
        [r'C:\Incoming\Report.txt', r'C:\Incoming\report.TXT']);
  });

  test('a drop into a folder already being transferred reports a conflict',
      () async {
    final controller =
        _createController(FileFetcher(() => _sessionId), isLocal: true);
    final jobs = controller.jobController;
    final sourceFolder = Entry()
      ..path = '/shared/Reports'
      ..name = 'Reports'
      ..entryType = 0;
    final activeJob = jobs.addTransferJob(sourceFolder, false);
    final target = PathUtil.transferDestinationKey(r'C:\Incoming\Reports', true);
    expect(jobs.reserveTransferDestination(activeJob, false, target,
        isWindows: true), isTrue);
    final drop = SelectedItems(isLocal: true)
      ..add(Entry()
        ..path = '/other/june.txt'
        ..name = 'june.txt'
        ..entryType = 4);
    final destination = DirectoryData(
      _directory(r'c:/Incoming/REPORTS/subfolder'),
      DirectoryOptions(isWindows: true),
    );

    await controller.sendFiles(drop, destination);

    expect(jobs.jobTable.first.state, JobState.inProgress);
    expect(jobs.jobTable.last.hasConflictingDestination, isTrue);
  });

  test('a Windows drop can send distinct Unicode names that lowercase alike',
      () async {
    final bridge = _FakeFileTransferBridge();
    final source = _createController(FileFetcher(() => _sessionId),
        isLocal: true, fileTransferBridge: bridge);
    final files = SelectedItems(isLocal: true);
    for (final name in ['K-notes.txt', 'k-notes.txt']) {
      files.add(Entry()
        ..name = name
        ..path = '/shared/$name'
        ..entryType = 4);
    }
    final destination = DirectoryData(
        _directory(r'C:\Incoming'), DirectoryOptions(isWindows: true));

    expect(await source.sendFiles(files, destination),
        {'/shared/K-notes.txt', '/shared/k-notes.txt'});
    expect(bridge.sent.map((job) => job.destination),
        [r'C:\Incoming\K-notes.txt', r'C:\Incoming\k-notes.txt']);
  });

  test('distinct Unicode directories do not reserve each other on Windows',
      () {
    final jobs = _createController(FileFetcher(() => _sessionId)).jobController;
    final existing = PathUtil.transferDestinationKey(r'C:\Incoming\K', true);
    final other = PathUtil.transferDestinationKey(r'C:\Incoming\k\notes', true);
    expect(jobs.reserveTransferDestination(1, false, existing, isWindows: true),
        isTrue);
    expect(jobs.reserveTransferDestination(2, false, other, isWindows: true),
        isTrue);
  });

  test('a mixed drop only consumes files submitted to the transfer session',
      () async {
    final bridge = _FakeFileTransferBridge()
      ..failingSources.add('/shared/try-again.txt');
    final controller = _createController(FileFetcher(() => _sessionId),
        fileTransferBridge: bridge);
    final drop = SelectedItems(isLocal: false);
    for (final (path, name) in [
      ('/shared/first/report.txt', 'report.txt'),
      ('/shared/second/Report.TXT', 'Report.TXT'),
      ('/shared/try-again.txt', 'try-again.txt'),
      ('/shared/ok.txt', 'ok.txt'),
      ('/shared/Con.txt', 'Con.txt'),
    ]) {
      drop.add(Entry()
        ..path = path
        ..name = name);
    }
    final destination = DirectoryData(
        _directory(r'C:\Incoming'), DirectoryOptions(isWindows: true));

    final submitted = await controller.sendFiles(drop, destination);

    expect(submitted, {'/shared/ok.txt'});
    expect(bridge.sent.single, (
      source: '/shared/ok.txt',
      destination: r'C:\Incoming\ok.txt',
      download: true,
    ));
    expect(
      controller.jobController.jobTable
          .where((job) => job.state == JobState.error),
      hasLength(4),
    );

    bridge.failingSources.clear();
    final retry = SelectedItems(isLocal: false)
      ..add(drop.items.singleWhere((item) => item.name == 'try-again.txt'));
    expect(
        await controller.sendFiles(retry, destination), {'/shared/try-again.txt'});
    expect(bridge.sent.last.destination, r'C:\Incoming\try-again.txt');
  });

  test('a completed job releases its destination for a later transfer', () async {
    final controller = JobController(() => _sessionId, () => null);
    final from = Entry()..path = '/source/report.txt';
    final first = controller.addTransferJob(from, false);
    final second = controller.addTransferJob(from, false);
    final sending = PathUtil.transferDestinationKey(r'C:\Incoming\Report.txt', true);
    final incoming = PathUtil.transferDestinationKey(r'c:/Incoming/report.TXT', true);
    expect(controller.reserveTransferDestination(first, false, sending,
        isWindows: true), isTrue);
    expect(controller.reserveTransferDestination(second, false, incoming,
        isWindows: true), isFalse);
    await controller.jobDone({'id': first.toString()});
    expect(controller.reserveTransferDestination(second, false, incoming,
        isWindows: true), isTrue);
  });

  for (final cancelBatch in [false, true]) {
    final selection = cancelBatch ? 'a batch' : 'a file';
    test('cancelling $selection during submission keeps the offer available',
        () async {
      final bridge = _FakeFileTransferBridge()..submitting = Completer<void>();
      final source = _createController(FileFetcher(() => _sessionId),
          fileTransferBridge: bridge);
      final drop = SelectedItems(isLocal: false)
        ..add(Entry()
          ..path = '/shared/report.txt'
          ..name = 'report.txt'
          ..entryType = 4);
      final destination = DirectoryData(
        _directory(r'C:\Incoming'),
        DirectoryOptions(isWindows: true),
      );

      final transfer = source.sendFiles(drop, destination);
      final jobs = source.jobController;
      final job = jobs.jobTable.single;
      if (!cancelBatch) jobs.jobTable.remove(job);
      final cancellation = cancelBatch
          ? jobs.cancelTransferConflictBatch(job.id)
          : jobs.cancelJob(job.id);
      final overlapping = source.sendFiles(drop, destination);
      final orderWhileSubmitting = bridge.submissionOrder.toList();
      bridge.submitting!.complete();

      expect(await overlapping, isEmpty);
      expect(await transfer, isEmpty);
      await cancellation;
      expect(orderWhileSubmitting, isEmpty);
      expect(bridge.submissionOrder, ['send:${job.id}', 'cancel:${job.id}']);
      expect(await source.sendFiles(drop, destination), {'/shared/report.txt'});
    });
  }

  test(
    'cancelling a folder drop discards a late empty-directory listing',
    () async {
      for (final isLocal in [true, false]) {
        final bridge = _FakeFileTransferBridge();
        final fetcher = _EmptyFolderFetcher();
        final source = _createController(
          fetcher,
          isLocal: isLocal,
          fileTransferBridge: bridge,
        );
        source.rootState.target!.ffiModel.pi.version = '2.0.0';
        final drop = SelectedItems(isLocal: isLocal)
          ..add(
            Entry()
              ..name = 'Reports'
              ..path = '/shared/Reports'
              ..entryType = 0,
          );
        final destination = DirectoryData(
          _directory(r'C:\Incoming'),
          DirectoryOptions(isWindows: true),
        );

        final transfer = source.sendFiles(drop, destination);
        await fetcher.started.future.timeout(const Duration(seconds: 2));
        await source.jobController.cancelJob(
          source.jobController.jobTable.single.id,
        );
        fetcher.listing.complete([_directory('/shared/Reports/empty')]);
        await transfer;
        expect(bridge.created, isEmpty);

        await source.sendFiles(drop, destination);
        expect(bridge.created, [
          (destination: r'C:\Incoming\Reports\empty', remote: isLocal),
        ]);
      }
    },
  );

  test(
    'a folder destination stays reserved until the receiver confirms its directories',
    () async {
      final bridge = _FakeFileTransferBridge();
      final fetcher = _EmptyFolderFetcher();
      final source = _createController(
        fetcher,
        isLocal: true,
        fileTransferBridge: bridge,
      );
      final directoryRequested = Completer<int>();
      final acknowledgeDirectory = bridge.onCreateDirectory!;
      bridge.onCreateDirectory = directoryRequested.complete;
      final drop = SelectedItems(isLocal: true)
        ..add(
          Entry()
            ..name = 'Reports'
            ..path = '/shared/Reports'
            ..entryType = 0,
        );
      final destination = DirectoryData(
        _directory(r'C:\Incoming'),
        DirectoryOptions(isWindows: true),
      );

      final transfer = source.sendFiles(drop, destination);
      await fetcher.started.future.timeout(const Duration(seconds: 2));
      final job = source.jobController.jobTable.single;
      await source.jobController.jobDone({'id': job.id.toString()});

      fetcher.listing.complete([_directory('/shared/Reports/empty')]);
      final action = await directoryRequested.future.timeout(
        const Duration(seconds: 2),
      );
      expect(job.state, JobState.inProgress);
      final retry = source.sendFiles(drop, destination);
      acknowledgeDirectory(action);
      await transfer;
      expect(await retry, isEmpty);
      expect(job.state, JobState.done);
      expect(bridge.created, [
        (destination: r'C:\Incoming\Reports\empty', remote: true),
      ]);
      bridge.onCreateDirectory = acknowledgeDirectory;
      expect(await source.sendFiles(drop, destination), {'/shared/Reports'});
    },
  );

  test('a folder drop reports a conflicting empty directory on the receiver',
      () async {
    final bridge = _FakeFileTransferBridge();
    final fetcher = _EmptyFolderFetcher();
    final source = _createController(
      fetcher,
      isLocal: true,
      fileTransferBridge: bridge,
    );
    final directoryRequested = Completer<int>();
    bridge.onCreateDirectory = directoryRequested.complete;
    final drop = SelectedItems(isLocal: true)
      ..add(Entry()
        ..name = 'Reports'
        ..path = '/shared/Reports'
        ..entryType = 0);
    final destination = DirectoryData(
      _directory(r'C:\Incoming'),
      DirectoryOptions(isWindows: true),
    );

    final transfer = source.sendFiles(drop, destination);
    await fetcher.started.future.timeout(const Duration(seconds: 2));
    final job = source.jobController.jobTable.single;
    await source.jobController.jobDone({'id': job.id.toString()});
    fetcher.listing.complete([_directory('/shared/Reports/empty')]);
    final action = await directoryRequested.future.timeout(
      const Duration(seconds: 2),
    );
    final beforeReply = job.state;
    source.jobController.jobError({
      'id': action.toString(),
      'err': 'A file with the same name already exists',
    });

    expect(beforeReply, JobState.inProgress);
    expect(await transfer, isEmpty);
    expect(job.state, JobState.error);
    expect(job.err, contains('A file with the same name already exists'));
    expect(bridge.created, [
      (destination: r'C:\Incoming\Reports\empty', remote: true),
    ]);
  });

  test('a folder drop releases its destination when the connection closes',
      () async {
    final bridge = _FakeFileTransferBridge()
      ..createDirectoryError = StateError('File transfer session is closed');
    final fetcher = _EmptyFolderFetcher();
    final source = _createController(
      fetcher,
      isLocal: true,
      fileTransferBridge: bridge,
    );
    final drop = SelectedItems(isLocal: true)
      ..add(
        Entry()
          ..name = 'Reports'
          ..path = '/shared/Reports'
          ..entryType = 0,
      );
    final destination = DirectoryData(
      _directory(r'C:\Incoming'),
      DirectoryOptions(isWindows: true),
    );

    final transfer = source.sendFiles(drop, destination);
    await fetcher.started.future.timeout(const Duration(seconds: 2));
    final job = source.jobController.jobTable.single;
    await source.jobController.jobDone({'id': job.id.toString()});
    fetcher.listing.complete([_directory('/shared/Reports/empty')]);

    expect(await transfer.timeout(const Duration(seconds: 2)), isEmpty);
    expect(job.state, JobState.error);
    expect(job.err, contains('File transfer session is closed'));
    expect(bridge.created, isEmpty);

    bridge.createDirectoryError = null;
    expect(await source.sendFiles(drop, destination), {'/shared/Reports'});
    expect(bridge.created, [
      (destination: r'C:\Incoming\Reports\empty', remote: true),
    ]);
  });

  test('a paused transfer stays paused when its destination is in use',
      () async {
    final bridge = _FakeFileTransferBridge();
    final controller = JobController(() => _sessionId, () => null,
        fileTransferBridge: bridge);
    final activeJob = controller.addTransferJob(Entry()..path = '/shared', true);
    expect(
      controller.reserveTransferDestination(
        activeJob,
        true,
        '/incoming/reports',
        isWindows: false,
      ),
      isTrue,
    );
    final paused = JobProgress()
      ..id = -1
      ..type = JobType.transfer
      ..state = JobState.paused
      ..isRemoteToLocal = true
      ..to = '/incoming/reports/june.txt';
    controller.jobTable.add(paused);

    await controller.resumeJob(paused.id);
    expect(bridge.resumed, isEmpty);
    expect(paused.state, JobState.paused);
    expect(paused.hasConflictingDestination, isTrue);

    await controller.jobDone({'id': activeJob.toString()});
    await controller.resumeJob(paused.id);
    expect(bridge.resumed, [paused.id]);
    expect(paused.state, JobState.inProgress);
    expect(paused.hasConflictingDestination, isFalse);
    expect(
      controller.reserveTransferDestination(-2, true, '/incoming/reports',
          isWindows: false),
      isFalse,
    );
  });

  test('a reconnect can resume its own reservation once and release it on error',
      () async {
    final bridge = _FakeFileTransferBridge()..resuming = Completer<void>();
    final controller = JobController(
      () => _sessionId,
      () => null,
      remoteIsWindows: () => true,
      fileTransferBridge: bridge,
    );
    final paused = JobProgress()
      ..id = -1
      ..type = JobType.transfer
      ..state = JobState.paused
      ..to = r'c:/Incoming/REPORTS';
    controller.jobTable.add(paused);
    final path = PathUtil.transferDestinationKey(r'C:\Incoming\reports', true);
    expect(controller.reserveTransferDestination(paused.id, false, path,
        isWindows: true), isTrue);

    final resume = controller.resumeJob(paused.id);
    await controller.resumeJob(paused.id);
    expect(bridge.resumed, [paused.id]);
    expect(
      controller.reserveTransferDestination(-2, false,
          PathUtil.transferDestinationKey(r'C:\INCOMING\Reports\June.txt', true),
          isWindows: true),
      isFalse,
    );
    bridge.resuming!.completeError(StateError('connection interrupted'));
    await resume;
    expect(paused.state, JobState.paused);
    expect(paused.err, contains('connection interrupted'));
    expect(controller.reserveTransferDestination(-2, false, path,
        isWindows: true), isTrue);
  });

  test('automatic upload recovery waits for setup and checks the remote target',
      () async {
    final bridge = _FakeFileTransferBridge()..loading = Completer<void>();
    final controller = JobController(
      () => _sessionId,
      () => null,
      remoteIsWindows: () => true,
      fileTransferBridge: bridge,
    );
    final activeJob = controller.addTransferJob(Entry()..path = '/shared', false);
    final path = PathUtil.transferDestinationKey(r'C:\Incoming\Reports', true);
    expect(controller.reserveTransferDestination(activeJob, false, path,
        isWindows: true), isTrue);
    const id = 42;
    const remote = r'c:/Incoming/REPORTS/June.txt';
    final event = {
      'value': jsonEncode({
        'id': id,
        'is_remote': false,
        'remote': remote,
        'to': '/local/June.txt',
        'auto_start': true,
        'show_hidden': false,
        'file_num': 0,
      }),
    };
    final loading = controller.loadLastJob(event);
    final restored = controller.jobTable.last;
    await controller.loadLastJob(event);
    await controller.resumeJob(id);
    expect(restored.restoring, isTrue);
    expect(bridge.resumed, isEmpty);
    bridge.loading!.complete();
    await loading;

    expect(bridge.added, [
      (id: id, source: '/local/June.txt', destination: remote, download: false),
    ]);
    expect(bridge.resumed, isEmpty);
    expect(restored.to, remote);
    expect(restored.state, JobState.paused);
    expect(restored.hasConflictingDestination, isTrue);

    await controller.jobDone({'id': activeJob.toString()});
    await controller.loadLastJob(event);
    expect(controller.jobTable.length, 2);
    expect(controller.jobTable.last, same(restored));
    expect(bridge.resumed, [id]);
    expect(restored.state, JobState.inProgress);
  });

  test('cancelling a resumed transfer waits for its resume command', () async {
    final bridge = _FakeFileTransferBridge()..resuming = Completer<void>();
    final controller = JobController(() => _sessionId, () => null,
        fileTransferBridge: bridge);
    final paused = JobProgress()
      ..id = 43
      ..type = JobType.transfer
      ..state = JobState.paused
      ..to = '/incoming/june.txt';
    controller.jobTable.add(paused);

    final resume = controller.resumeJob(paused.id);
    controller.jobTable.remove(paused);
    final cancel = controller.cancelJob(paused.id);
    final commandsWhileResuming = bridge.submissionOrder.toList();
    bridge.resuming!.complete();
    await Future.wait([resume, cancel]);

    expect(commandsWhileResuming, isEmpty);
    expect(bridge.submissionOrder, ['resume:43', 'cancel:43']);
    expect(controller.jobTable, isEmpty);
  });

  test('a nested job reserves its parent in the same direction only', () async {
    final controller = JobController(() => _sessionId, () => null);
    final first = controller.addTransferJob(Entry()..path = '/source/report.txt', false);
    bool reserve(int id, String path, {bool download = false}) =>
        controller.reserveTransferDestination(id, download, path, isWindows: false);

    expect(reserve(first, '/incoming/reports/report.txt'), isTrue);
    expect(reserve(-1, '/incoming/reports'), isFalse);
    expect(reserve(-2, '/incoming/reports-archive'), isTrue);
    expect(reserve(-3, '/incoming/reports', download: true), isTrue);
    await controller.jobDone({'id': first.toString()});
    expect(reserve(-1, '/incoming/reports'), isTrue);
  });

  test('overlapping drag batches remember and clear their own conflict choices',
      () {
    final controller = JobController(() => _sessionId, () => null);
    controller.registerTransferConflictBatch([11, 12]);
    controller.registerTransferConflictBatch([21, 22]);
    final overwriteBatch = controller.transferConflictBatchId(11);
    final skipBatch = controller.transferConflictBatchId(21);

    controller.rememberTransferConflictBatch(11, true);
    controller.rememberTransferConflictBatch(21, null);
    controller.unregisterTransferConflictJob(11);
    expect(controller.isTransferConflictRememberBatch(overwriteBatch), isTrue);
    expect(controller.transferConflictRememberOverrideConfirm(overwriteBatch),
        isTrue);
    expect(controller.isTransferConflictRememberBatch(skipBatch), isTrue);
    expect(controller.transferConflictRememberOverrideConfirm(skipBatch), isNull);

    controller.unregisterTransferConflictJob(12);
    expect(controller.isTransferConflictRememberBatch(overwriteBatch), isFalse);
    expect(controller.isTransferConflictRememberBatch(skipBatch), isTrue);
    controller.clear();
    expect(controller.isTransferConflictRememberBatch(skipBatch), isFalse);
  });

  test('empty directory destinations are relative to the transferred tree', () {
    expect(
      PathUtil.getOtherSidePath('/external/folder', '/external/folder/empty',
          false, r'C:\Documents\folder', true),
      r'C:\Documents\folder\empty',
    );
    expect(
      PathUtil.getOtherSidePath('/external/empty', '/external/empty', false,
          r'C:\Documents\empty', true),
      r'C:\Documents\empty',
    );
    expect(
      PathUtil.getOtherSidePath('/external/folder', '/external/elsewhere',
          false, r'C:\Documents\folder', true),
      isNull,
    );
  });

  test('a fast remote response is matched after registration', () async {
    late final FileFetcher fileFetcher;
    fileFetcher = FileFetcher(
      () => _sessionId,
      readRemoteDirectory: (_, path, __) {
        fileFetcher.tryCompleteTask(_directoryJson(path), 'false');
        return Future<void>.value();
      },
    );
    final directory = await fileFetcher.fetchDirectory('/fast', false, false);
    expect(directory.path, '/fast');
  });

  test('a fast empty-folder response is registered before sending', () async {
    late final FileFetcher fileFetcher;
    fileFetcher = FileFetcher(
      () => _sessionId,
      readRemoteEmptyDirs: (_, path, __) {
        fileFetcher.tryCompleteEmptyDirsTask(
            _emptyDirectoriesJson(path, ['$path/empty']), 'false');
        return Future<void>.value();
      },
    );

    final directories =
        await fileFetcher.readEmptyDirs('/dragged', false, false);
    expect(directories.map((directory) => directory.path), ['/dragged/empty']);
  });

  test('empty-folder requests isolate hidden options and session changes',
      () async {
    final sent = <bool>[];
    final fileFetcher = FileFetcher(
      () => _sessionId,
      readRemoteEmptyDirs: (_, __, includeHidden) async {
        sent.add(includeHidden);
      },
    );
    const path = '/dragged';
    final first = fileFetcher.readEmptyDirs(path, false, false);
    final waiting = fileFetcher.readEmptyDirs(path, false, true);
    expect(sent, [false]);
    final firstError = expectLater(first, throwsA(isA<StateError>()));
    final waitingError = expectLater(waiting, throwsA(isA<StateError>()));

    fileFetcher.beginRemoteSession();
    await firstError;
    await waitingError;
    expect(sent, [false]);

    final replacement = fileFetcher.readEmptyDirs(path, false, true);
    expect(sent, [false, true]);
    fileFetcher.tryCompleteEmptyDirsTask(
        _emptyDirectoriesJson(path, ['$path/.empty']), 'false');
    expect((await replacement).map((directory) => directory.path),
        ['$path/.empty']);
  });

  test('a send failure fails and removes its registered task', () async {
    final failure = StateError('send failed');
    final fileFetcher = FileFetcher(
      () => _sessionId,
      readRemoteDirectory: (_, __, ___) => Future<void>.error(failure),
    );
    await expectLater(
      fileFetcher.fetchDirectory('/failed', false, false),
      throwsA(same(failure)),
    );
    expect(fileFetcher.hasPendingRemoteRead('/failed'), isFalse);
  });

  test('a resolved Home path completes the sole empty-path request', () async {
    final sent = <_SentRead>[];
    final fileFetcher = FileFetcher(
      () => _sessionId,
      readRemoteDirectory: (_, path, includeHidden) async {
        sent.add(_SentRead(path, includeHidden));
      },
    );
    final controller = _createController(fileFetcher);
    controller.directory.value = _directory('/initial');

    final home = controller.openDirectory('');
    await Future<void>.delayed(Duration.zero);
    final response = _directoryJson('/home/user');
    controller.initDirAndHome({'value': response});
    expect(controller.homePath, '/home/user');
    expect(controller.directory.value.path, '/initial');
    fileFetcher.tryCompleteTask(response, 'false');
    expect(await home, isTrue);
    expect(controller.directory.value.path, '/home/user');
    expect(sent.single.path, isEmpty);
  });

  test('an automatic response initializes Home without a pending request', () {
    final controller = _createController(FileFetcher(() => _sessionId));

    controller.initDirAndHome({'value': _directoryJson('/home/user')});

    expect(controller.homePath, '/home/user');
    expect(controller.directory.value.path, '/home/user');
  });

  test('an exact path response is not taken by a pending Home request',
      () async {
    final sent = <_SentRead>[];
    final fileFetcher = FileFetcher(
      () => _sessionId,
      readRemoteDirectory: (_, path, includeHidden) async {
        sent.add(_SentRead(path, includeHidden));
      },
    );
    final home = fileFetcher.fetchDirectory('', false, false);
    final regular = fileFetcher.fetchDirectory('/regular', false, false);
    await Future<void>.delayed(Duration.zero);
    var homeCompleted = false;
    home.then<void>((_) => homeCompleted = true);

    fileFetcher.tryCompleteTask(_directoryJson('/unmatched'), 'false');
    await Future<void>.delayed(Duration.zero);
    expect(homeCompleted, isFalse);

    fileFetcher.tryCompleteTask(_directoryJson('/regular'), 'false');
    expect((await regular).path, '/regular');
    await Future<void>.delayed(Duration.zero);
    expect(homeCompleted, isFalse);

    fileFetcher.tryCompleteTask(_directoryJson('/home/user'), 'false');
    expect((await home).path, '/home/user');
    expect(sent.map((request) => request.path), ['', '/regular']);
  });

  test('a read error completes the sole pending request', () async {
    final fileFetcher = FileFetcher(
      () => _sessionId,
      readRemoteDirectory: (_, __, ___) async {},
    );
    final request = fileFetcher.fetchDirectory('/denied', false, false);
    await Future<void>.delayed(Duration.zero);
    final expectation = expectLater(request, throwsA('permission denied'));

    fileFetcher.tryCompleteRemoteTaskWithError('permission denied');

    await expectation;
    expect(fileFetcher.hasPendingRemoteRead('/denied'), isFalse);
  });

  test('same-path requests share the pending read', () async {
    final sent = <_SentRead>[];
    late final FileFetcher fileFetcher;
    fileFetcher = FileFetcher(
      () => _sessionId,
      readRemoteDirectory: (_, path, includeHidden) async {
        sent.add(_SentRead(path, includeHidden));
      },
    );
    final controller = _createController(fileFetcher);
    controller.directory.value = _directory('/initial');

    final first = controller.openDirectory('/same');
    final waiting = controller.openDirectory('/same');

    await Future<void>.delayed(Duration.zero);
    expect(sent.map((request) => request.path), ['/same']);
    fileFetcher.tryCompleteTask(_directoryJson('/same'), 'false');
    expect(await first, isTrue);
    await Future<void>.delayed(Duration.zero);

    expect(sent.map((request) => request.path), ['/same']);
    expect(await waiting, isTrue);
    expect(controller.directory.value.path, '/same');
  });

  test('same-path requests with different hidden options are serialized',
      () async {
    final sent = <_SentRead>[];
    final fileFetcher = FileFetcher(
      () => _sessionId,
      readRemoteDirectory: (_, path, includeHidden) async {
        sent.add(_SentRead(path, includeHidden));
      },
    );

    final first = fileFetcher.fetchDirectory('/same', false, false);
    final second = fileFetcher.fetchDirectory('/same', false, true);

    await Future<void>.delayed(Duration.zero);
    expect(sent.map((request) => request.includeHidden), [false]);

    fileFetcher.tryCompleteTask(_directoryJson('/same'), 'false');
    expect((await first).path, '/same');
    await Future<void>.delayed(Duration.zero);
    expect(sent.map((request) => request.includeHidden), [false, true]);

    fileFetcher.tryCompleteTask(_directoryJson('/same'), 'false');
    expect((await second).path, '/same');
  });

  test('session invalidation cancels active and waiting reads', () async {
    final sent = <_SentRead>[];
    final fileFetcher = FileFetcher(
      () => _sessionId,
      readRemoteDirectory: (_, path, includeHidden) async {
        sent.add(_SentRead(path, includeHidden));
      },
    );
    final first = fileFetcher.fetchDirectory('/same', false, false);
    final waiting = fileFetcher.fetchDirectory('/same', false, true);
    await Future<void>.delayed(Duration.zero);
    final firstError = expectLater(first, throwsA(isA<StateError>()));
    final waitingError = expectLater(waiting, throwsA(isA<StateError>()));

    fileFetcher.beginRemoteSession();

    await firstError;
    await Future<void>.delayed(Duration.zero);
    expect(sent.map((request) => request.includeHidden), [false]);
    await waitingError;
    expect(fileFetcher.hasPendingRemoteRead('/same'), isFalse);
    final replacement = fileFetcher.fetchDirectory('/same', false, true);
    await Future<void>.delayed(Duration.zero);
    expect(sent.map((request) => request.includeHidden), [false, true]);
    fileFetcher.tryCompleteTask(_directoryJson('/same'), 'false');
    expect((await replacement).path, '/same');
  });

  test('a late dispatch failure cannot remove a replacement task', () async {
    final dispatches = <Completer<void>>[];
    final fileFetcher = FileFetcher(
      () => _sessionId,
      readRemoteDirectory: (_, __, ___) {
        final dispatch = Completer<void>();
        dispatches.add(dispatch);
        return dispatch.future;
      },
    );
    final first = fileFetcher.fetchDirectory('/same', false, false);
    await Future<void>.delayed(Duration.zero);
    final firstError = expectLater(first, throwsA(isA<StateError>()));
    fileFetcher.beginRemoteSession();
    await firstError;

    final replacement = fileFetcher.fetchDirectory('/same', false, false);
    await Future<void>.delayed(Duration.zero);
    expect(dispatches, hasLength(2));
    dispatches.first.completeError(StateError('late dispatch failure'));
    await Future<void>.delayed(Duration.zero);

    expect(fileFetcher.hasPendingRemoteRead('/same'), isTrue);
    fileFetcher.tryCompleteTask(_directoryJson('/same'), 'false');
    expect((await replacement).path, '/same');
    dispatches.last.complete();
    await Future<void>.delayed(Duration.zero);
  });

  test('navigation ignores stale directory responses', () async {
    final fileFetcher = FileFetcher(
      () => _sessionId,
      readRemoteDirectory: (_, __, ___) async {},
    );
    final controller = _createController(fileFetcher);
    controller.directory.value = _directory('/initial');

    final stale = controller.openDirectory('/stale');
    final latest = controller.openDirectory('/latest');
    await Future<void>.delayed(Duration.zero);

    fileFetcher.tryCompleteTask(_directoryJson('/latest'), 'false');
    expect(await latest, isTrue);
    fileFetcher.tryCompleteTask(_directoryJson('/stale'), 'false');
    expect(await stale, isTrue);

    expect(controller.directory.value.path, '/latest');
  });
}
