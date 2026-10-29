import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/sim_launch.dart';

// The instruction speaks for ONE launch. Left in place it would decide the fleet of every later
// launch from that data dir, including ones nobody left an instruction for.
void main() {
  test('the instruction is read once and then gone', () async {
    final dir = await Directory.systemTemp.createTemp('sim-launch-');
    addTearDown(() => dir.delete(recursive: true));
    expect(await takeSimLaunch(dir.path), isNull);

    final file = File('${dir.path}/$kSimLaunchFile');
    await file.writeAsString(
      '${const SimLaunch(deviceCount: 0, firstDeviceNumber: 5).encode()}\n',
    );
    final launch = await takeSimLaunch(dir.path);
    expect(launch?.deviceCount, 0);
    expect(launch?.firstDeviceNumber, 5);
    expect(await file.exists(), isFalse);
    expect(await takeSimLaunch(dir.path), isNull);
  });

  test('an instruction that is not one is refused, not guessed at', () {
    expect(() => SimLaunch.decode('0'), throwsFormatException);
    expect(() => SimLaunch.decode('zero 5'), throwsFormatException);
  });
}
