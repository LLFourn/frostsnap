import 'package:flutter/foundation.dart';

/// This app process's line to whatever launched it.
///
/// The process is owned from outside: only its launcher can kill and relaunch it. So a reset
/// asked for inside the app is a REQUEST, and one worth offering only when a launcher has said it
/// is there to act on it — a sim app started by hand has none.
///
/// Process-wide, like the device pool: the driver-data handler records the owner, the tray asks
/// for the reset, and neither outlives nor is outlived by the other.
class SimOwnerLink extends ChangeNotifier {
  bool _attached = false;
  bool _resetRequested = false;

  /// Whether an owner has announced that it services requests from this process.
  bool get attached => _attached;

  /// Whether a reset has been asked for. Never cleared: the answer is this process being killed.
  bool get resetRequested => _resetRequested;

  void attach() {
    if (_attached) return;
    _attached = true;
    notifyListeners();
  }

  void requestReset() {
    if (!_attached || _resetRequested) return;
    _resetRequested = true;
    notifyListeners();
  }
}

final simOwner = SimOwnerLink();
