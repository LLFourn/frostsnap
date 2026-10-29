import 'dart:io';

/// What a sim launch starts with: how many devices, and the number its first one gets.
///
/// A launcher that owns the app's environment says so there. One that does not — an app on an
/// Android emulator — leaves it as [kSimLaunchFile] in the app's data dir instead; without that,
/// such a launch could only ever start with the fleet compiled into the shared APK.
class SimLaunch {
  final int deviceCount;

  /// A relaunch within a session continues that session's numbering, and has to from its very
  /// first device: a number handed out before the launcher could correct it is already in use.
  final int firstDeviceNumber;

  const SimLaunch({required this.deviceCount, required this.firstDeviceNumber});

  String encode() => '$deviceCount $firstDeviceNumber';

  factory SimLaunch.decode(String text) {
    final parts = text.trim().split(' ');
    if (parts.length != 2) {
      throw FormatException('expected "<device count> <first number>"', text);
    }
    return SimLaunch(
      deviceCount: int.parse(parts[0]),
      firstDeviceNumber: int.parse(parts[1]),
    );
  }
}

const kSimLaunchFile = 'sim-launch';

/// What this process was launched with, once it has settled it — for a launcher to check that
/// the instruction it left was the one acted on.
SimLaunch? simLaunchedWith;

/// Take the instruction left in [appDir], or null when none was. It is removed as it is read: it
/// speaks for one launch, and must not decide the fleet of a later one.
Future<SimLaunch?> takeSimLaunch(String appDir) async {
  final file = File('$appDir/$kSimLaunchFile');
  if (!await file.exists()) return null;
  final launch = SimLaunch.decode(await file.readAsString());
  await file.delete();
  return launch;
}
