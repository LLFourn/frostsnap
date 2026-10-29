import 'package:flutter_test/flutter_test.dart';

import 'support/sim_tray.dart';

// A wipe outlives the console that started it. On a narrow surface closing the slide-in disposes
// the console, and so does a change between the docked and slide-in presentations. The wipe must
// then neither report into the dead console nor be lost track of: the console mounted next has to
// see the SAME wipe still running, so one click is one wipe, and has to be the one that shows how
// it ended.

bool _canErase(WidgetTester tester) =>
    trayButtonEnabled(tester, 'Erase all devices');

void main() {
  testWidgets('a wipe outlives the slide-in panel that started it', (
    tester,
  ) async {
    final pool = await pumpTray(tester, narrowSurface);
    await openTrayPanel(tester);
    expect(_canErase(tester), isTrue);

    await tester.tap(find.text('Erase all devices'));
    await tester.pump();
    expect(pool.wipes, 1);
    await closeTrayPanel(tester);

    await openTrayPanel(tester);
    expect(
      _canErase(tester),
      isFalse,
      reason: 'the reopened panel sees the wipe that is still running',
    );
    await tester.tap(find.text('Erase all devices'), warnIfMissed: false);
    await tester.pump();
    expect(pool.wipes, 1, reason: 'one click is one wipe');

    await closeTrayPanel(tester);
    pool.finishWipe();
    await settleTray(tester);
    expect(
      tester.takeException(),
      isNull,
      reason: 'the wipe finished with no console to report to',
    );

    await openTrayPanel(tester);
    expect(_canErase(tester), isTrue);
    await disposeTray(tester);
  });

  testWidgets('a wipe outlives a change of presentation', (tester) async {
    final pool = await pumpTray(tester, wideSurface);
    await tester.tap(find.text('Erase all devices'));
    await tester.pump();
    expect(pool.wipes, 1);

    tester.view.physicalSize = narrowSurface;
    await settleTray(tester);
    expect(find.text('Erase all devices'), findsNothing);

    await openTrayPanel(tester);
    expect(
      _canErase(tester),
      isFalse,
      reason: 'the slide-in console sees the wipe the docked one started',
    );

    pool.finishWipe();
    await settleTray(tester);
    expect(tester.takeException(), isNull);
    expect(
      _canErase(tester),
      isTrue,
      reason: 'a console mounted when the wipe ends offers the next one',
    );
    await disposeTray(tester);
  });

  testWidgets('a wipe that fails is reported by the console mounted then', (
    tester,
  ) async {
    final pool = await pumpTray(tester, narrowSurface);
    await openTrayPanel(tester);

    // Fails in front of a console that did not start it.
    await tester.tap(find.text('Erase all devices'));
    await tester.pump();
    await closeTrayPanel(tester);
    await openTrayPanel(tester);
    pool.failWipe('the bench caught fire');
    await settleTray(tester);
    expect(tester.takeException(), isNull);
    expect(find.textContaining('the bench caught fire'), findsOneWidget);
    expect(_canErase(tester), isTrue, reason: 'a failed wipe can be retried');

    await tester.tap(find.text('Dismiss'));
    await tester.pump();
    expect(find.textContaining('the bench caught fire'), findsNothing);

    // Fails with no console mounted at all: the next one to open says so.
    await tester.tap(find.text('Erase all devices'));
    await tester.pump();
    expect(pool.wipes, 2);
    await closeTrayPanel(tester);
    pool.failWipe('and again');
    await settleTray(tester);
    expect(tester.takeException(), isNull);
    await openTrayPanel(tester);
    expect(find.textContaining('and again'), findsOneWidget);
    expect(_canErase(tester), isTrue);
    await disposeTray(tester);
  });
}
