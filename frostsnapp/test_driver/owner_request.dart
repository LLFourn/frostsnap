/// The line the sim app prints, once a second, from the moment its tray's "Reset app" is clicked
/// until its owner kills it. It rides the app's stdout as the liveness beat does, which the owner
/// already reads on host and Android alike.
const kSimResetRequestLine = '[sim-owner-request] reset-app';

// What the tooling puts in front of a `print`: `flutter: ` from a desktop app launched directly,
// `I/flutter ( 1234): ` from logcat through `flutter run`.
final _printPrefix = RegExp(r'^(?:flutter: |[A-Z]/flutter\s*\(\s*\d+\): )');

/// Whether [line] of app output IS that request: the whole line, once the tooling's own prefix is
/// set aside. The beat is matched as a substring, which is too loose for something that wipes the
/// app — any log line that merely quoted the marker would do it.
bool isSimResetRequest(String line) =>
    line.trimRight().replaceFirst(_printPrefix, '') == kSimResetRequestLine;
