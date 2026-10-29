import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/sim_owner.dart';

import 'support/sim_tray.dart';

// "Reset app" is a request to whatever launched the app, which is the only thing that can kill
// and relaunch it. So the tray offers it only once an owner has said it is there, and a request
// once made stands until the process dies — whichever console happens to be mounted.

void main() {
  testWidgets('with no owner the tray offers no reset', (tester) async {
    final owner = SimOwnerLink();
    await pumpTray(tester, wideSurface, owner: owner);
    expect(find.text('Erase all devices'), findsOneWidget);
    expect(find.text('Reset app'), findsNothing);

    owner.requestReset();
    expect(
      owner.resetRequested,
      isFalse,
      reason: 'there is nobody to act on a request',
    );

    owner.attach();
    await tester.pump();
    expect(
      trayButtonEnabled(tester, 'Reset app'),
      isTrue,
      reason:
          'the button appears when the owner does, in a console already open',
    );
    await disposeTray(tester);
  });

  testWidgets('a requested reset stands whichever console is mounted', (
    tester,
  ) async {
    final owner = SimOwnerLink()..attach();
    await pumpTray(tester, narrowSurface, owner: owner);
    await openTrayPanel(tester);

    await tester.tap(find.text('Reset app'));
    await tester.pump();
    expect(owner.resetRequested, isTrue);
    expect(find.text('Reset app'), findsNothing);
    expect(trayButtonEnabled(tester, 'Resetting app…'), isFalse);

    await closeTrayPanel(tester);
    await openTrayPanel(tester);
    expect(
      find.text('Reset app'),
      findsNothing,
      reason: 'the reopened console cannot ask for another',
    );
    expect(trayButtonEnabled(tester, 'Resetting app…'), isFalse);
    await disposeTray(tester);
  });
}
