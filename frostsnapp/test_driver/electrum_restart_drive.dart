import 'dart:io';

import 'electrum_scenario.dart';
import 'sim_harness.dart';

// What a relaunch brings back. The app is restarted with a wallet and no reachable server, and
// has to start connecting by itself, keep trying, and recover when a server returns. The server
// that returns speaks TLS with a certificate trusted BEFORE the restart, so reaching it also
// shows the trust store was loaded: nothing after the restart could have granted it.
//
// The sim re-applies the harness's two server urls at every launch, so this is recovery after a
// restart, not proof that a relaunch loads saved urls.
//
// Not asserted: what the relaunched wallet SHOWS while there is no server. On the unfixed
// connection loop its chain-status icon is a race the app sometimes loses at launch (the UI's
// subscription and the wallet's first sync reach the loop in either order, and it stops
// listening once it starts connecting), so neither a plain assertion nor an expected failure
// would be honest here. It belongs with the fix. For the same reason nothing below reads the
// app's status until it is connected again.
//
// Host only. Run: `./fsim test electrum_restart`.

const _wallet = 'SimRelaunch';

void _step(String what) {
  stdout.writeln('ELECTRUM_RESTART_STEP: $what');
}

Future<void> main() async {
  if (skippedOnEmulator(doorUrlsAreHostOnly)) return;
  await SimHarness.runScenario('electrum_restart', withRegtest: true, (
    h,
  ) async {
    final faucet = await h.faucet();
    await h.createWallet(name: _wallet);
    final start = await h.waitForElectrum(
      (st) => st.connectedTo(backup: false),
      describe: 'connected to the primary',
    );
    final address = await firstReceiveAddress(h, faucet);

    _step('trust a TLS backup');
    final backupTls = await faucet.electrumSetMode('b', 'tls', identity: 'b1');
    await openElectrumSettings(h, regtestUrl: start.primaryUrl);
    expectOutcome(
      await connectAndSave(h, currentUrl: start.backupUrl, url: backupTls),
      EditServerOutcome.prompt,
      'a first-seen self-signed server must prompt',
    );
    await h.tap(trustCertificate);
    await h.waitFor('Server saved');
    await h.tap('Done');
    await backToWallet(h, shownUrl: backupTls);

    _step('restart with every server down');
    await faucet.electrumSetMode('a', 'down');
    await faucet.electrumSetMode('b', 'down');
    await h.waitForElectrum(
      (st) => st.state == 'disconnected',
      describe: 'disconnected with both servers down',
    );
    await h.restartApp();
    await h.waitFor(RegExp(_wallet), timeout: const Duration(seconds: 60));
    // Nobody has touched the relaunched app, and the old one is gone: these knocks are its own,
    // and the second says it is still trying.
    final first = await nextAccept(
      faucet,
      'a',
      after: await acceptedBy(faucet, 'a'),
    );
    await nextAccept(faucet, 'a', after: first);

    _step('the TLS backup returns');
    // Named through the settings API, which never probes and so can never prompt: only trust
    // stored before the restart lets the connection loop accept this certificate.
    await h.setElectrumServers(primary: start.primaryUrl, backup: backupTls);
    final returnedFrom = await acceptedBy(faucet, 'b');
    await faucet.electrumSetMode('b', 'tls', identity: 'b1');
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: true) && st.backupUrl == backupTls,
      describe: 'connected to the TLS backup trusted before the restart',
      timeout: const Duration(seconds: 60),
    );
    if (await acceptedBy(faucet, 'b') <= returnedFrom) {
      throw StateError(
        'the app reports the backup without having connected to it',
      );
    }

    _step('sync');
    await faucet.fund(address, oneBtcSats);
    await h.waitFor(RegExp('Receiving'), timeout: const Duration(seconds: 90));
    await h.waitFor(
      RegExp(r'1\.00 000 000'),
      timeout: const Duration(seconds: 20),
    );

    await faucet.close();
    stdout.writeln(
      'ELECTRUM_RESTART_OK: relaunched with no server, retried unprompted, reconnected '
      'over TLS on trust stored before the restart, and synced a receive',
    );
  });
}
