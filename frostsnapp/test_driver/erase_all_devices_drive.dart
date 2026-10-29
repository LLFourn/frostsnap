import 'dart:async';
import 'dart:io';

import 'sim_harness.dart';

// The tray's "Erase all devices", driven the way a person does it: build a wallet across
// two devices, plug them in, click the button. This is the BENCH wiping the chips, not the
// app's own erase (erase_device_drive), so the two halves of the outcome point opposite ways:
//
//   * the DEVICES are strangers — new ids, no names, nothing to offer for recovery — at the
//     same numbers and in the same chain order;
//   * the APP was never told — the wallet is still there, and still counts the devices it was
//     built on as its key holders.
//
// Run: `./fsim test erase_all_devices [--android]`.

Future<void> main() async {
  await SimHarness.runScenario('erase_all_devices', (h) async {
    await h.createWallet(name: 'EraseAllTest', deviceCount: 2);
    final fleet = await h.deviceNumbers();
    // createWallet finishes with the fleet unplugged. Plug it back in tail-first, so the
    // chain is NOT in number order: an erase that re-cabled by number would show here.
    final order = fleet.reversed.toList();
    await h.setChain(order);
    final built = await _ids(h, fleet);

    // The human path: the tray's own button. (Docked and visible on a wide surface; behind
    // the edge handle on a narrow one.)
    if (!await h.exists('Erase all devices')) {
      await h.tap('Open simulator');
      await h.waitFor('Erase all devices');
    }
    // The button's row at the largest scale the font-scale suite lays out at, in whichever
    // presentation this surface has. An overflow is an app error, which fails the command
    // after it — so the wait is the assertion.
    await h.setFontScale(1.3);
    await h.waitFor('Erase all devices');
    await h.resetFontScale();
    await h.tap('Erase all devices');
    final wiped = await _idsOnceAllChanged(h, fleet, from: built);
    if (await h.exists('Close simulator')) {
      await h.tap('Close simulator');
      await h.waitForAbsent('Close simulator');
    }

    await _expectSameBench(h, fleet: fleet, order: order);

    // The app meets two strangers. The connected-devices list is a navigation-drawer
    // destination: always on stage on a wide window, behind the menu button on a phone.
    if (!await h.exists(RegExp('Connected Devices'))) {
      await h.tap('Open navigation menu');
      await h.waitFor(RegExp('Connected Devices'));
    }
    await h.tap(RegExp('Connected Devices'));
    // A list entry is one composite label — the tile's title over its subtitle — and two
    // strangers carry the SAME one, so count instances rather than distinct labels.
    final unnamed = RegExp(r'^Unnamed\b');
    final strangersDeadline = DateTime.now().add(const Duration(seconds: 30));
    for (;;) {
      final shown = await h.hitTestableCount(unnamed);
      if (shown == fleet.length) break;
      if (!DateTime.now().isBefore(strangersDeadline)) {
        throw StateError(
          'expected ${fleet.length} unnamed devices after the erase, the app '
          'shows $shown',
        );
      }
      await Future<void>.delayed(const Duration(milliseconds: 200));
    }
    if (await h.exists(RegExp('SimDev'))) {
      throw StateError(
        'an erased device is still listed under its old name — the app '
        're-attached records that belong to a device that no longer exists',
      );
    }
    if (await h.exists(RegExp('Wallet available for recovery'))) {
      throw StateError(
        'an erased device is being offered as a recovery source for a wallet '
        'whose share it no longer holds',
      );
    }

    // Back to the bare wallet screen. On a wide window the device list is a sheet, so one
    // dismissal is enough; on a phone it is a PAGE reached through the drawer, so leaving
    // it lands back on that open drawer, which a second BACK would turn into quitting the
    // app — close it the way a person does, by touching the screen beside it.
    await h.dismissSheetOrDialog();
    if (h.emulatorSerial != null) {
      final m = await h.viewMetrics();
      await h.tapAppAt(m.width * 0.9, m.height * 0.5);
    }
    await h.waitFor(RegExp('Receive'));

    // The app was not told. Its wallet still names the devices it was built on.
    await h.tapTooltip('More');
    await h.tapUntil(
      // A tile's label is its title AND subtitle merged, and the title alone ('Keys') is a
      // substring of the page it opens — so match the subtitle.
      RegExp('View wallet access structure'),
      RegExp('can be unlocked with'),
    );
    for (var i = 1; i <= fleet.length; i++) {
      if (!await h.exists(RegExp('SimDev$i'))) {
        throw StateError(
          'SimDev$i is no longer a key holder of EraseAllTest — a bench wipe '
          'says nothing to the app, so the wallet must be exactly as it was',
        );
      }
    }

    // The CLI's half: the same erase through the harness call `./fsim erase-devices` runs.
    await h.eraseAllDevices();
    final wipedAgain = await _ids(h, fleet);
    for (final n in fleet) {
      if (wipedAgain[n] == wiped[n]) {
        throw StateError(
          'eraseAllDevices() left device $n with its identity (${wiped[n]})',
        );
      }
    }
    await _expectSameBench(h, fleet: fleet, order: order);

    stdout.writeln(
      'ERASE_ALL_DEVICES_OK: the tray wiped ${fleet.length} devices in place '
      '($built -> $wiped), the app met them as strangers and kept its wallet, '
      'and the harness erase wiped them again ($wipedAgain)',
    );
  }, deviceCount: 2);
}

Future<Map<int, String>> _ids(AppSession h, List<int> fleet) async => {
  for (final n in fleet) n: await h.device(n).deviceId(),
};

/// The tray's erase runs in the app after the tap returns, so wait for it to land.
Future<Map<int, String>> _idsOnceAllChanged(
  AppSession h,
  List<int> fleet, {
  required Map<int, String> from,
}) async {
  final deadline = DateTime.now().add(const Duration(seconds: 30));
  for (;;) {
    final now = await _ids(h, fleet);
    if (fleet.every((n) => now[n] != from[n])) return now;
    if (!DateTime.now().isBefore(deadline)) {
      throw StateError(
        'the tray erase never landed: ids are still $now (were $from)',
      );
    }
    await Future<void>.delayed(const Duration(milliseconds: 200));
  }
}

Future<void> _expectSameBench(
  AppSession h, {
  required List<int> fleet,
  required List<int> order,
}) async {
  final numbers = await h.deviceNumbers();
  if (numbers.toString() != fleet.toString()) {
    throw StateError(
      'an erase must leave every device its number: was $fleet, now $numbers',
    );
  }
  final chain = await h.chain();
  if (chain.toString() != order.toString()) {
    throw StateError(
      'an erase must re-cable the chain as it was: was $order, now $chain',
    );
  }
}
