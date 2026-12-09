import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_hbb/common/widgets/lan_workspace.dart';
import 'package:flutter_hbb/common/widgets/subnet_ui.dart';
import 'package:flutter_hbb/models/favorite_group_model.dart';

String fingerprint(int value) => value.toRadixString(16).padLeft(64, '0');
List<WorkspaceDevice> devices() => List.generate(
  96,
  (i) => WorkspaceDevice(
    id: fingerprint(i),
    fingerprint: fingerprint(i),
    name: 'Workstation ${i.toString().padLeft(3, '0')}',
    address: '192.0.2.${i + 1}:21118',
    platform: 'Windows',
    online: i % 3 == 0 ? null : i.isEven,
  ),
);

Future<void> openFavorites(
  WidgetTester tester,
  FavoriteGroupModel model, {
  Future<UndoDeviceAddress> Function(WorkspaceDevice, String, bool)?
  onEditAddress,
  Future<void> Function(WorkspaceDevice, String)? onRenameDevice,
  double scale = 1,
  bool allSources = false,
  List<WorkspaceDevice>? savedDevices,
}) async {
  final saved = savedDevices ?? devices();
  await tester.pumpWidget(
    MaterialApp(
      theme: SubnetPalette.apply(ThemeData()),
      home: MediaQuery(
        data: MediaQueryData(
          size: tester.view.physicalSize / tester.view.devicePixelRatio,
          textScaler: TextScaler.linear(scale),
        ),
        child: AnimatedBuilder(
          animation: model,
          builder: (_, __) => LanWorkspace(
            nearby: allSources ? saved : const [],
            recent: allSources ? saved : const [],
            favorites: saved,
            groups: model.groups,
            groupFor: model.groupIdForPeer,
            onAssignGroups: model.setPeerGroups,
            captureGroupUndo: model.captureUndo,
            onAssignGroup: model.setPeerGroup,
            onCreateGroup: model.createGroup,
            onRenameGroup: model.renameGroup,
            onDeleteGroup: model.deleteGroup,
            onEditAddress: onEditAddress,
            onRenameDevice: onRenameDevice,
            onConnect: (_, __) {},
            onFavorite: (_, __) {},
            onRefresh: () {},
            onSettings: () {},
          ),
        ),
      ),
    ),
  );
  await tester.pumpAndSettle();
  await tester.ensureVisible(find.text('Favorites').first);
  await tester.tap(find.text('Favorites').first);
  await tester.pumpAndSettle();
}

void main() {
  testWidgets('recent devices and favorites keep separate ports on one IP', (
    tester,
  ) async {
    await tester.binding.setSurfaceSize(const Size(966, 677));
    addTearDown(() => tester.binding.setSurfaceSize(null));
    final saved = [
      for (final port in [21118, 21119])
        WorkspaceDevice(
          id: fingerprint(port),
          fingerprint: fingerprint(port),
          name: 'Workstation',
          address: '192.0.2.1:$port',
        ),
    ];
    final connected = <(String, String)>[];
    await tester.pumpWidget(
      MaterialApp(
        home: LanWorkspace(
          nearby: saved,
          recent: saved,
          favorites: saved,
          onConnect: (device, _) =>
              connected.add((device.id, device.connectionAddress)),
          onFavorite: (_, __) {},
          onRefresh: () {},
          onSettings: () {},
        ),
      ),
    );
    await tester.tap(find.byKey(const ValueKey('workspace-nav-1')));
    await tester.pumpAndSettle();
    for (final source in ['Recent', 'Favorites']) {
      await tester.tap(find.widgetWithText(ChoiceChip, source));
      await tester.pumpAndSettle();
      for (final device in saved) {
        final row = find.byKey(ValueKey('device-row-${device.id}'));
        expect(row, findsOneWidget);
        expect(
          find.descendant(of: row, matching: find.text(device.displayAddress)),
          findsOneWidget,
        );
        await tester.tap(row);
      }
    }
    final expected = saved.map((device) => (device.id, device.address));
    expect(connected, [...expected, ...expected]);
  });

  testWidgets('mobile can switch between all, favorite, and recent devices', (
    tester,
  ) async {
    await tester.binding.setSurfaceSize(const Size(390, 844));
    addTearDown(() => tester.binding.setSurfaceSize(null));
    final [first, second, other] = devices().take(3).toList();
    final model = FavoriteGroupModel(read: () => '', write: (_) {});
    model.createGroup('Office');
    model.setPeerGroup(first.id, model.groups.first.id);
    await tester.pumpWidget(
      MaterialApp(
        home: LanWorkspace(
          mobile: true,
          nearby: [other],
          recent: [first, second, other],
          favorites: [first, second],
          groups: model.groups,
          groupFor: model.groupIdForPeer,
          onConnect: (_, __) {},
          onFavorite: (_, __) {},
          onRefresh: () {},
          onSettings: () {},
        ),
      ),
    );
    await tester.tap(find.byKey(const ValueKey('workspace-nav-1')));
    await tester.pumpAndSettle();

    final selector = find.byKey(
      const ValueKey('workspace-mobile-device-source'),
    );
    final otherRow = find.byKey(ValueKey('device-row-${other.id}'));
    expect(otherRow, findsOneWidget);
    for (final source in ['Favorites', 'Recent connections']) {
      await tester.tap(selector);
      await tester.pumpAndSettle();
      await tester.tap(find.widgetWithText(PopupMenuItem<int>, source));
      await tester.pumpAndSettle();
      expect(find.byKey(ValueKey('device-row-${first.id}')), findsOneWidget);
      expect(find.byKey(ValueKey('device-row-${second.id}')), findsOneWidget);
      expect(otherRow, source == 'Favorites' ? findsNothing : findsOneWidget);
    }

    Future<void> showFavorites() async {
      await tester.tap(selector);
      await tester.pumpAndSettle();
      await tester.tap(find.widgetWithText(PopupMenuItem<int>, 'Favorites'));
      await tester.pumpAndSettle();
    }

    final secondRow = find.byKey(ValueKey('device-row-${second.id}'));
    await showFavorites();
    await tester.tap(find.widgetWithText(ChoiceChip, 'Office'));
    await tester.pumpAndSettle();
    expect(secondRow, findsNothing);
    await showFavorites();
    expect(secondRow, findsOneWidget);
  });

  testWidgets(
    'the Favorites source shows every group after using a group filter',
    (tester) async {
      tester.view.physicalSize = const Size(1440, 1000);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      final model = FavoriteGroupModel(read: () => '', write: (_) {});
      model.createGroup('Office');
      final saved = devices().take(2).toList();
      final [first, second] = saved;
      model.setPeerGroup(first.id, model.groups.first.id);
      await openFavorites(tester, model, allSources: true, savedDevices: saved);
      final firstRow = find.byKey(ValueKey('device-row-${first.id}'));
      final secondRow = find.byKey(ValueKey('device-row-${second.id}'));
      final office = find.widgetWithText(TextButton, 'Office');
      final favorites = find.widgetWithText(ChoiceChip, 'Favorites');
      final recent = find.widgetWithText(ChoiceChip, 'Recent');

      for (final switchViaRecent in [false, true]) {
        await tester.tap(office);
        await tester.pumpAndSettle();
        expect(firstRow, findsOneWidget);
        expect(secondRow, findsNothing);
        if (switchViaRecent) {
          await tester.tap(recent);
          await tester.pumpAndSettle();
          expect(secondRow, findsOneWidget);
        }
        await tester.tap(favorites);
        await tester.pumpAndSettle();
        expect(firstRow, findsOneWidget);
        expect(secondRow, findsOneWidget);
      }
      expect(model.groupIdForPeer(first.id), model.groups.first.id);
      expect(model.groupIdForPeer(second.id), isNull);
    },
  );

  testWidgets(
    'Favorites opens with all device statuses after switching sources',
    (tester) async {
      tester.view.physicalSize = const Size(1440, 1000);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      final saved = devices().take(3).toList();
      await openFavorites(
        tester,
        FavoriteGroupModel(read: () => '', write: (_) {}),
        allSources: true,
        savedDevices: saved,
      );
      final nearby = find.widgetWithText(ChoiceChip, 'Nearby');
      final favorites = find.widgetWithText(ChoiceChip, 'Favorites');
      final status = find.byType(DropdownButtonFormField<String>).first;
      await tester.tap(nearby);
      await tester.pumpAndSettle();
      await tester.tap(status);
      await tester.pumpAndSettle();
      await tester.tap(find.text('Reachable').last);
      await tester.pumpAndSettle();

      Finder row(WorkspaceDevice device) =>
          find.byKey(ValueKey('device-row-${device.id}'));
      expect(row(saved.first), findsNothing);
      expect(row(saved[1]), findsNothing);
      expect(row(saved[2]), findsOneWidget);

      await tester.tap(favorites);
      await tester.pumpAndSettle();
      for (final device in saved) {
        expect(row(device), findsOneWidget);
      }
      expect(tester.state<FormFieldState<String>>(status).value, 'all');
    },
  );

  testWidgets('renaming one favorite targets only its fingerprint', (
    tester,
  ) async {
    tester.view.physicalSize = const Size(1440, 1000);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    final changes = <String, String>{};
    await openFavorites(
      tester,
      FavoriteGroupModel(read: () => '', write: (_) {}),
      onRenameDevice: (device, alias) async => changes[device.id] = alias,
    );
    await tester.tap(find.byKey(ValueKey('device-actions-${fingerprint(1)}')));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Rename device'));
    await tester.pumpAndSettle();
    await tester.enterText(find.byType(TextFormField), '  Test laptop  ');
    await tester.tap(find.text('Save'));
    await tester.pumpAndSettle();
    expect(changes, {fingerprint(1): 'Test laptop'});
    expect(
      find.byKey(ValueKey('device-row-${fingerprint(0)}')),
      findsOneWidget,
    );
  });

  testWidgets('source tabs retain the same desktop layout', (tester) async {
    tester.view.physicalSize = const Size(1440, 1000);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    final model = FavoriteGroupModel(read: () => '', write: (_) {});
    model.createGroup('Office');
    await openFavorites(tester, model, allSources: true);
    final keys = [
      const ValueKey('workspace-desktop-header'),
      const ValueKey('saved-device-groups'),
      const ValueKey('saved-device-sources'),
      const ValueKey('workspace-device-list'),
      ValueKey('device-row-${fingerprint(0)}'),
    ];
    final positions = {
      for (final key in keys) key: tester.getRect(find.byKey(key)),
    };
    final next = tester.getRect(find.byTooltip('Next page'));
    for (final label in ['Nearby', 'Recent', 'All devices', 'Favorites']) {
      await tester.tap(find.widgetWithText(ChoiceChip, label));
      await tester.pumpAndSettle();
      for (final key in keys) {
        expect(
          tester.getRect(find.byKey(key)),
          positions[key],
          reason: '$label: $key',
        );
      }
      expect(tester.getRect(find.byTooltip('Next page')), next);
      expect(tester.takeException(), isNull);
    }
  });

  testWidgets('96 devices support cross-page moves and undo by fingerprint', (
    tester,
  ) async {
    tester.view.physicalSize = const Size(1440, 1000);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    final model = FavoriteGroupModel(read: () => '', write: (_) {});
    model.createGroup('Office');
    model.createGroup('Backup');
    model.setPeerGroups(
      devices().take(24).map((d) => d.id),
      model.groups.first.id,
    );
    await openFavorites(tester, model);
    expect(find.text('Favorite devices'), findsOneWidget);
    await tester.tap(find.byKey(ValueKey('select-device-${fingerprint(0)}')));
    await tester.tap(find.byTooltip('Next page'));
    await tester.pumpAndSettle();
    await tester.tap(find.byKey(ValueKey('select-device-${fingerprint(12)}')));
    await tester.tap(find.text('Move to group'));
    await tester.pumpAndSettle();
    await tester.enterText(
      find.widgetWithText(TextField, 'Search destination groups'),
      'Backup',
    );
    await tester.pumpAndSettle();
    await tester.tap(find.widgetWithText(RadioListTile<String>, 'Backup'));
    await tester.tap(find.text('Move 2 devices'));
    await tester.pumpAndSettle();
    expect(model.groupIdForPeer(fingerprint(0)), model.groups.last.id);
    expect(model.groupIdForPeer(fingerprint(12)), model.groups.last.id);
    expect(
      model.countForGroup(devices().map((d) => d.id), model.groups.last.id),
      2,
    );
    await tester.tap(find.text('Undo'));
    await tester.pumpAndSettle();
    expect(model.groupIdForPeer(fingerprint(0)), model.groups.first.id);
    expect(model.groupIdForPeer(fingerprint(12)), model.groups.first.id);
    expect(tester.takeException(), isNull);
  });

  testWidgets(
    'editing IP passes stable fingerprint and preserves automatic updates',
    (tester) async {
      tester.view.physicalSize = const Size(1440, 1000);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      String? id, address;
      bool? automatic;
      var undone = false;
      final model = FavoriteGroupModel(read: () => '', write: (_) {});
      await openFavorites(
        tester,
        model,
        onEditAddress: (device, value, auto) async {
          id = device.id;
          address = value;
          automatic = auto;
          return () async {
            undone = true;
          };
        },
      );
      await tester.tap(
        find.byKey(ValueKey('device-actions-${fingerprint(0)}')),
      );
      await tester.pumpAndSettle();
      await tester.tap(find.text('Edit address'));
      await tester.pumpAndSettle();
      await tester.enterText(find.byType(TextFormField), '999.1.1.1');
      await tester.tap(find.text('Save address'));
      await tester.pumpAndSettle();
      expect(id, isNull);
      expect(find.text('Enter a valid IP address or hostname'), findsOneWidget);
      await tester.enterText(find.byType(TextFormField), '192.0.2.200');
      await tester.tap(find.text('Save address'));
      await tester.pumpAndSettle();
      expect(id, fingerprint(0));
      expect(address, '192.0.2.200');
      expect(automatic, isTrue);
      await tester.tap(find.text('Undo'));
      await tester.pumpAndSettle();
      expect(undone, isTrue);
      expect(tester.takeException(), isNull);
    },
  );

  for (final scenario in [
    (const Size(960, 678), 1.0),
    (const Size(640, 452), 2.0),
    (const Size(1440, 900), 1.5),
  ]) {
    testWidgets(
      'saved devices fit ${scenario.$1} at ${scenario.$2} text scale',
      (tester) async {
        tester.view.physicalSize = scenario.$1;
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);
        final model = FavoriteGroupModel(read: () => '', write: (_) {});
        model.createGroup('A very long office group name');
        await openFavorites(tester, model, scale: scenario.$2);
        expect(find.byTooltip('Next page').hitTestable(), findsOneWidget);
        expect(
          find.byKey(ValueKey('select-device-${fingerprint(0)}')).hitTestable(),
          findsOneWidget,
        );
        expect(tester.takeException(), isNull);
      },
    );
  }
}
