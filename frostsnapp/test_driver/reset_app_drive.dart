import 'dart:async';
import 'dart:io';

import 'sim_harness.dart';

// The tray's "Reset app", driven the way a person does it: build a wallet across two devices,
// leave one plugged in and one in a drawer, click the button. The app comes back as a fresh
// install; the devices are not app data and come back exactly as they were:
//
//   * the APP is at first-run, with no wallet and (on Android) no secure key;
//   * the DEVICES kept their identities, names and shares, under new numbers;
//   * the fresh app has met ONLY the device that was plugged in, and learns of the other when,
//     and only when, it is plugged in.
//
// Run: `./fsim test reset_app [--android]`.

Future<void> main() async {
  await SimHarness.runScenario('reset_app', (h) async {
    await h.createWallet(name: 'ResetTest', deviceCount: 2);
    final fleet = await h.deviceNumbers();
    final plugged = fleet.first;
    final drawer = fleet.last;
    // createWallet finishes with the fleet unplugged; one goes back in, one stays out.
    await h.connect(plugged);
    final ids = {for (final n in fleet) n: await h.device(n).deviceId()};

    // The human path: the tray's own button.
    await _openTray(h);
    await h.waitFor('Reset app');
    // Taken before the click: the reset runs in the session once the app's request reaches it.
    final asked = h.nextTrayReset();
    await h.tap('Reset app');
    final renumbered = await asked;

    await _expectFirstRun(h);
    if (h.emulatorSerial != null && await h.secureKeyExists()) {
      throw StateError('the app\'s secure key survived the reset');
    }

    final numbers = await h.deviceNumbers();
    if (numbers.length != fleet.length ||
        numbers.any(fleet.contains) ||
        numbers.toSet().difference(renumbered.values.toSet()).isNotEmpty) {
      throw StateError(
        'the fleet must come back as the same devices under new numbers: '
        'was $fleet, now $numbers, renumbered $renumbered',
      );
    }
    final nowPlugged = _carried(renumbered, plugged);
    final nowDrawer = _carried(renumbered, drawer);
    await _expectSameIdentity(h, nowPlugged, ids[plugged]);
    await _expectSameIdentity(h, nowDrawer, ids[drawer]);
    final chain = await h.chain();
    if (chain.length != 1 || chain.single != nowPlugged) {
      throw StateError(
        'only the device that was plugged in belongs in the chain: '
        'expected [$nowPlugged], got $chain',
      );
    }

    // The fresh app has met exactly one device, and it is not blank: it shows its name and
    // offers the wallet whose share it still holds.
    await _expectMet(h, {ids[plugged]});
    await _openConnectedDevices(h);
    await _expectRecoveryOffers(h, 1);

    // The drawer device is news to the fresh app only once it is plugged in.
    await h.connect(nowDrawer);
    await _expectMet(h, {ids[plugged], ids[drawer]});
    await _expectRecoveryOffers(h, 2);
    await _backToTheApp(h);

    // The CLI's half: the same reset through the harness call `./fsim reset-app` runs. Held
    // at its last step, when the replacement app is up and its tray has just been told it
    // has an owner, but the transaction is not over.
    final reached = Completer<void>();
    final release = Completer<void>();
    h.replacementAttachedGate = () async {
      reached.complete();
      await release.future;
    };
    final resetting = h.resetApp();
    await reached.future.timeout(const Duration(minutes: 4));
    h.replacementAttachedGate = null;
    // A reset is one generation transaction like a restart: nothing else may replace the
    // app until it is done.
    for (final overlapping in <Future<void> Function()>[
      h.restartApp,
      h.resetApp,
    ]) {
      Object? rejected;
      try {
        await overlapping();
      } catch (e) {
        rejected = e;
      }
      if (!'$rejected'.contains('already in flight')) {
        throw StateError(
          'a restart or reset overlapping a reset must be rejected, got: $rejected',
        );
      }
    }
    // The tray already offers the button here, so a click here has to be honoured: held
    // until the reset in flight is over, then run — not rejected like the overlaps above,
    // which would leave this tray on "Resetting app" for good.
    await _openTray(h);
    await h.waitFor('Reset app');
    final askedMidway = h.nextTrayReset();
    await h.tap('Reset app');
    // The request has to be pending INSIDE the hold for this to show anything.
    await h.trayResetRequested().timeout(const Duration(seconds: 30));
    release.complete();
    final again = await resetting;
    // The held request runs the moment that reset is over, so the app it produced is
    // already being replaced: assert on what the second one leaves.
    final third = await askedMidway;
    await _expectFirstRun(h);
    final lastPlugged = _carried(third, _carried(again, nowPlugged));
    final lastDrawer = _carried(third, _carried(again, nowDrawer));
    await _expectSameIdentity(h, lastPlugged, ids[plugged]);
    await _expectSameIdentity(h, lastDrawer, ids[drawer]);
    final lastChain = await h.chain();
    if (lastChain.toString() != [lastPlugged, lastDrawer].toString()) {
      throw StateError(
        'a reset must carry the chain in order: expected '
        '[$lastPlugged, $lastDrawer], got $lastChain',
      );
    }

    // A restart restores from the database. Nothing to restore means none survived the wipe.
    await h.restartApp();
    await _expectFirstRun(h);
    final next = await h.addDevice();
    if (next <= lastDrawer) {
      throw StateError(
        'numbering must continue past the carried devices: $next after $lastDrawer',
      );
    }

    stdout.writeln(
      'RESET_APP_OK: the tray reset the app to first-run and carried '
      '${fleet.length} devices across ($renumbered), the fresh app met only the '
      'plugged-in one until the other was connected, a click made while a reset '
      'was finishing was honoured once it had, and a restart found nothing left '
      'to restore',
    );
  }, deviceCount: 2);
}

/// Docked and visible on a wide surface; behind the edge handle on a narrow one.
Future<void> _openTray(AppSession h) async {
  if (await h.exists('Erase all devices')) return;
  await h.tap('Open simulator');
  await h.waitFor('Erase all devices');
}

int _carried(Map<int, int> renumbered, int was) =>
    renumbered[was] ??
    (throw StateError('device $was was not carried across: $renumbered'));

Future<void> _expectFirstRun(AppSession h) async {
  await h.waitFor(
    RegExp('Create a multi-sig wallet'),
    timeout: const Duration(seconds: 60),
  );
  if (await h.exists(RegExp('ResetTest'))) {
    throw StateError('the wallet survived the reset');
  }
}

Future<void> _expectSameIdentity(AppSession h, int number, String? id) async {
  final now = await h.device(number).deviceId();
  if (now != id) {
    throw StateError(
      'device $number must be the device that was carried across: its id was '
      '$id and is now $now',
    );
  }
}

Future<void> _expectMet(AppSession h, Set<String?> ids) async {
  final met = await h.recognizedDeviceIds();
  if (met.length != ids.length || !met.containsAll(ids)) {
    throw StateError('the app should have met exactly $ids, it has met $met');
  }
}

/// The connected-devices list is a navigation-drawer destination: always on stage on a wide
/// window, behind the menu button on a phone.
Future<void> _openConnectedDevices(AppSession h) async {
  if (!await h.exists(RegExp('Connected Devices'))) {
    await h.tap('Open navigation menu');
    await h.waitFor(RegExp('Connected Devices'));
  }
  await h.tap(RegExp('Connected Devices'));
}

/// A named device the app holds no wallet for shows its name over this offer. A list entry is
/// one composite label, and two such devices carry the same subtitle, so count instances.
Future<void> _expectRecoveryOffers(AppSession h, int count) async {
  final offer = RegExp(r'^SimDev\d[\s\S]*Wallet available for recovery');
  final deadline = DateTime.now().add(const Duration(seconds: 30));
  for (;;) {
    final shown = await h.hitTestableCount(offer);
    if (shown == count) break;
    if (!DateTime.now().isBefore(deadline)) {
      throw StateError(
        'expected $count named device(s) offering their wallet for recovery, '
        'the app shows $shown',
      );
    }
    await Future<void>.delayed(const Duration(milliseconds: 200));
  }
  if (await h.exists(RegExp('Unnamed'))) {
    throw StateError('a carried device came back blank');
  }
}

/// On a wide window the device list is a sheet, so one dismissal is enough; on a phone it is a
/// PAGE reached through the drawer, so leaving it lands back on that open drawer, which a
/// second BACK would turn into quitting the app — close it by touching the screen beside it.
Future<void> _backToTheApp(AppSession h) async {
  await h.dismissSheetOrDialog();
  if (h.emulatorSerial != null) {
    final m = await h.viewMetrics();
    await h.tapAppAt(m.width * 0.9, m.height * 0.5);
  }
  await h.waitFor(RegExp('Create a multi-sig wallet'));
}
