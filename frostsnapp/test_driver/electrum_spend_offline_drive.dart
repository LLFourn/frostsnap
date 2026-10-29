import 'dart:io';

import 'package:frostsnap/sim_faucet.dart';

import 'electrum_scenario.dart';
import 'sim_harness.dart';

// Spending with no server to send through. A transaction is signed while the chain is
// reachable, both servers then go away, and Broadcast is tapped. The app refuses: it says so,
// keeps the signed transaction ready, and sends NOTHING when a server returns, because a spend
// the user was told had failed must not go out behind their back. A second tap, with a server
// back, is what sends it. That server is the BACKUP alone, so the spend goes out through the
// fallback.
//
// The failure has to be the app's own reason, that it is not connected. A wait that ran out
// says something else, and is what an app that queued the broadcast shows.
//
// Run: `./fsim test electrum_spend_offline [--android]`.

/// Device hold-to-confirm point (sim-3 calibration).
const int _confirmX = 120;
const int _confirmY = 215;

final _queued = ExpectedFailure(
  'a broadcast with no server is refused at once and never sent later',
  fixedBy: 'electrum-review-1-fixes (f583d5bd9)',
);

/// A failure on screen this soon is a refusal. Later than 3s it can be the app giving up its
/// own wait on a broadcast it has queued.
const _promptly = Duration(milliseconds: 2500);

/// How soon a live UI acknowledges a tap, and answers a snapshot.
const _tapReturnsWithin = Duration(seconds: 2);
const _answersWithin = Duration(seconds: 1);

/// What a refusal says, and what an app that queued the broadcast and gave up waiting says.
const _notConnected = 'not connected to an Electrum server';
const _gaveUpWaiting = 'TimeoutException';

/// How long the node is watched for a transaction the app was not asked to send again. One left
/// queued would go out as the returning session starts.
const _unsentFor = Duration(seconds: 10);

final _signedTile = RegExp('^Signed');
final _refusal = RegExp('^Failed to broadcast transaction');
final _offered = RegExp('Tap to broadcast');

Future<List<Object?>> _mempool(SimFaucet faucet) async =>
    await faucet.rpc('getrawmempool', []) as List;

/// Tap Broadcast with no server, and return what the app says failed and when it said it.
///
/// The app has to stay alive until then, whatever it is doing with the broadcast: a UI that
/// froze, recovered and then reported would read the same from a look taken afterwards. A
/// snapshot is answered by the UI itself, so each one coming back in time, with the signed
/// transaction still on it, is the UI being alive at that moment. The time is read after the
/// snapshot showing the failure returns, so a slow one can only make it look later.
Future<({String said, Duration after})> _broadcastWithNoServer(
  AppSession h,
) async {
  final sinceTap = Stopwatch()..start();
  await h.tap(RegExp('^Broadcast'));
  if (sinceTap.elapsed > _tapReturnsWithin) {
    throw StateError(
      'the tap on Broadcast took ${sinceTap.elapsedMilliseconds}ms to return: the app was '
      'not answering',
    );
  }
  while (true) {
    final asked = sinceTap.elapsedMilliseconds;
    final labels = await h.semantics().labels().timeout(
      _answersWithin,
      onTimeout: () => throw StateError(
        'the app stopped answering ${asked}ms after Broadcast, before it had said the '
        'broadcast failed',
      ),
    );
    final after = sinceTap.elapsed;
    if (!labels.any(_signedTile.hasMatch)) {
      throw StateError(
        '${asked}ms after Broadcast the signed transaction is no longer shown',
      );
    }
    final said = labels.where(_refusal.hasMatch).firstOrNull;
    if (said != null) return (said: said, after: after);
    if (after > const Duration(seconds: 15)) {
      throw StateError('Broadcast with no server showed no failure in 15s');
    }
    await Future<void>.delayed(const Duration(milliseconds: 100));
  }
}

Future<void> _expectNothingSent(SimFaucet faucet, String when) async {
  final sent = await _mempool(faucet);
  if (sent.isNotEmpty) {
    throw StateError('a transaction reached the node $when: $sent');
  }
}

void _step(String what) {
  stdout.writeln('ELECTRUM_SPEND_OFFLINE_STEP: $what');
}

Future<void> main() async {
  await SimHarness.runScenario('electrum_spend_offline', withRegtest: true, expectedToFail: _queued, (
    h,
  ) async {
    final faucet = await h.faucet();
    await h.createWallet(name: 'SimSpendOffline');
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: false),
      describe: 'connected to the primary',
    );

    _step('fund');
    await faucet.fund(await firstReceiveAddress(h, faucet), oneBtcSats);
    await h.waitFor(RegExp('Receiving'), timeout: const Duration(seconds: 90));
    await faucet.mine(1);
    await h.waitFor(RegExp('Received'), timeout: const Duration(seconds: 90));

    _step('sign a spend of the whole balance');
    final nodeAddr = await faucet.faucetAddress();
    await h.tap('Send');
    await h.waitFor(
      RegExp('Paste|Later'),
      timeout: const Duration(seconds: 30),
    );
    if (await h.exists('Later')) await h.tap('Later');
    await h.waitFor('Paste');
    await h.enterFocusedText(nodeAddr);
    await h.tapUntil('Confirm recipient', RegExp('Send Max|Custom'));
    if (await h.exists(RegExp('Custom'))) {
      await h.tapUntil(RegExp('Custom'), 'Confirm');
      await h.tap('Confirm');
    }
    await h.waitFor(RegExp('Send Max'));
    await h.tap(RegExp('Send Max'));
    await h.tapUntil('Confirm amount', RegExp('Select Signers'));
    await h.tap(RegExp('SimDev1'));
    await h.waitFor(RegExp('Sign transaction'));
    await h.tap(RegExp('Sign transaction'));
    final signer = h.device((await h.deviceNumbers()).single);
    await signer.setConnected(true);
    var signed = false;
    for (var round = 0; round < 8 && !signed; round++) {
      await signer.swipe(120, 240, 120, 80, const Duration(milliseconds: 250));
      await signer.holdConfirm(
        _confirmX,
        _confirmY,
        const Duration(milliseconds: 3200),
      );
      signed = await h.exists(RegExp('Signed'));
    }
    if (!signed) {
      throw StateError('the device never contributed its signature');
    }

    _step('broadcast with no server');
    await faucet.electrumSetMode('a', 'down');
    await faucet.electrumSetMode('b', 'down');
    await h.waitForElectrum(
      (st) => st.state == 'disconnected',
      describe: 'disconnected with both servers down',
    );
    final failure = await _broadcastWithNoServer(h);
    await h.waitFor(_offered);
    await _expectNothingSent(faucet, 'with both servers down');

    _step('the backup returns, and nothing is sent');
    final sentFrom = await acceptedBy(faucet, 'b');
    await faucet.electrumSetMode('b', 'tcp');
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: true),
      describe: 'reconnected once the backup came back',
      timeout: const Duration(seconds: 60),
    );
    final connected = Stopwatch()..start();
    var sentUnasked = const <Object?>[];
    while (sentUnasked.isEmpty && connected.elapsed < _unsentFor) {
      await Future<void>.delayed(const Duration(milliseconds: 500));
      sentUnasked = await _mempool(faucet);
    }
    // On one line, the time and the node's side first: the message is the app's own text and
    // can be any length.
    final observed =
        '${failure.after.inMilliseconds}ms after Broadcast was tapped with no server the '
        'app showed a failure, and once a server returned the node held '
        '${sentUnasked.isEmpty ? 'nothing' : '$sentUnasked'} with no second tap. The '
        'failure said "${failure.said.replaceAll('\n', ' ')}"';
    final refused =
        failure.said.contains(_notConnected) &&
        failure.after < _promptly &&
        sentUnasked.isEmpty;
    // The known defect is exactly one thing: the app queued the broadcast, said so only when
    // its own wait on it ran out, and the queue went out when a session started. Any other
    // message, a late one with nothing sent, or a prompt one sent anyway, is a different
    // failure.
    final queuedInstead =
        failure.said.contains(_gaveUpWaiting) &&
        failure.after >= _promptly &&
        sentUnasked.isNotEmpty;
    if (!refused && !queuedInstead) throw StateError(observed);
    final known = await _queued.guard(() async {
      if (queuedInstead) {
        throw StateError(
          '$observed: the broadcast was queued, not refused, and went out behind the '
          'failure the user was shown',
        );
      }
    });
    if (!known) {
      await h.waitFor(_signedTile);
      await h.waitFor(_offered);

      _step('broadcast again');
      await _expectNothingSent(faucet, 'before Broadcast was tapped again');
      await h.tap(RegExp('^Broadcast'));
      final deadline = DateTime.now().add(const Duration(seconds: 60));
      while ((await _mempool(faucet)).isEmpty) {
        if (DateTime.now().isAfter(deadline)) {
          throw StateError(
            'the signed transaction never reached the node after Broadcast was tapped '
            'with the backup connected',
          );
        }
        await Future<void>.delayed(const Duration(milliseconds: 500));
      }
    }
    await faucet.mine(1);
    await h.waitFor(RegExp('Sent'), timeout: const Duration(seconds: 90));
    // The whole balance less a fee, once electrs has indexed the block.
    const least = oneBtcSats * 99 ~/ 100;
    var arrived = 0;
    for (var i = 0; i < 30 && arrived <= least; i++) {
      if (i > 0) await Future<void>.delayed(const Duration(seconds: 1));
      arrived = await faucet.addressBalanceSat(nodeAddr);
    }
    if (arrived <= least || arrived >= oneBtcSats) {
      throw StateError(
        'expected the wallet\'s whole balance less a fee at $nodeAddr, got $arrived sats',
      );
    }
    final doors = await faucet.electrumServers();
    if (doors.first['mode'] != 'down' ||
        await acceptedBy(faucet, 'b') <= sentFrom) {
      throw StateError(
        'the spend must have gone out through the backup: $doors',
      );
    }

    await faucet.close();
    if (known) return;
    stdout.writeln(
      'ELECTRUM_SPEND_OFFLINE_OK: broadcast refused ${failure.after.inMilliseconds}ms after '
      'the tap with no server, nothing sent when the backup returned, and a second tap sent '
      '$arrived sats through it',
    );
  });
}
