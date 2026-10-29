import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/sim_device_tray.dart';
import 'package:frostsnap/sim_owner.dart';
import 'package:frostsnap/src/rust/api/sim.dart';

class FakeSimDevice implements SimDevice {
  @override
  int number() => 1;

  @override
  String id() => '02${'ab' * 32}';

  @override
  Stream<SimFrame> frames() => Stream<SimFrame>.empty();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// One unplugged device, and a wipe the test ends by hand.
class FakeDevicePool implements DevicePool {
  final _device = FakeSimDevice();
  var _wipe = Completer<void>();
  var wipes = 0;

  @override
  Future<List<SimDevice>> devices() async => [_device];

  // Unplugged, so the console shows the device without streaming a screen for it.
  @override
  Uint32List chain() => Uint32List(0);

  @override
  Future<void> eraseAllDevices() {
    wipes++;
    return (_wipe = Completer<void>()).future;
  }

  void finishWipe() => _wipe.complete();

  void failWipe(String why) => _wipe.completeError(StateError(why));

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// Narrow enough that the shell presents the console as a slide-in panel.
const narrowSurface = Size(420, 900);

/// Wide enough that the shell docks the console beside the app.
const wideSurface = Size(1200, 900);

Future<FakeDevicePool> pumpTray(
  WidgetTester tester,
  Size surface, {
  SimOwnerLink? owner,
}) async {
  tester.view.physicalSize = surface;
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.reset);
  final pool = FakeDevicePool();
  final link = owner ?? SimOwnerLink();
  await tester.pumpWidget(
    MaterialApp(
      builder: (context, child) =>
          SimTrayShell(app: child!, pool: pool, owner: link),
      home: const Scaffold(body: Text('app')),
    ),
  );
  await settleTray(tester);
  return pool;
}

/// Past the panel's slide and the console's first poll. Not `pumpAndSettle`: the console polls on
/// a timer for as long as it is mounted.
Future<void> settleTray(WidgetTester tester) async {
  await tester.pump();
  await tester.pump(const Duration(milliseconds: 400));
  await tester.pump();
}

Future<void> openTrayPanel(WidgetTester tester) async {
  await tester.tap(find.byIcon(Icons.drag_indicator_rounded));
  await settleTray(tester);
}

Future<void> closeTrayPanel(WidgetTester tester) async {
  await tester.tap(find.byTooltip('Close simulator'));
  await settleTray(tester);
  expect(find.text('Erase all devices'), findsNothing);
}

/// Whether the tray's outlined button labelled [label] can be pressed.
bool trayButtonEnabled(WidgetTester tester, String label) => tester
    .widget<OutlinedButton>(
      find.ancestor(
        of: find.text(label),
        matching: find.bySubtype<OutlinedButton>(),
      ),
    )
    .enabled;

/// Unmount the shell so its polls stop before the test ends.
Future<void> disposeTray(WidgetTester tester) =>
    tester.pumpWidget(const SizedBox());
