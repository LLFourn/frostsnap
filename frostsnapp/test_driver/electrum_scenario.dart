import 'dart:convert';

import 'package:frostsnap/sim_faucet.dart';

import 'sim_harness.dart';

// What the Electrum scenarios share: the Electrum settings page and the Server Status sheet driven
// the way a user drives them, and the questions they all ask of the chain side.

const trustCertificate = 'Trust Certificate';

/// Fund a whole 1 BTC so the asserted amount is unmistakable.
const int oneBtcSats = 100000000;

/// Why a scenario that names a door's url cannot run on an emulator.
const doorUrlsAreHostOnly =
    'an emulator app reaches the doors through bridged ports, not the urls this scenario names';

/// What the Edit Server dialog settled on after Connect & Save.
enum EditServerOutcome { saved, prompt, failed }

void expectOutcome(EditServerOutcome got, EditServerOutcome want, String why) {
  if (got != want) throw StateError('$why: expected $want, got $got');
}

/// The Settings destination, not the Settings page's own title: its label carries the tab index.
final _settingsTab = RegExp(r'^Settings\n');

/// A server tile by the url it holds, on the Electrum settings page or the Server Status sheet.
/// Every network has a "Primary Server" row, and the sim tray shows the same url, so neither the
/// title nor the url alone picks out the regtest slot.
RegExp serverTile(String url, {String slot = '(Primary|Backup)'}) =>
    RegExp('^$slot Server\n${RegExp.escape(url)}\$');

/// Open the Electrum settings page with the regtest card on it. [regtestUrl] is a url one of
/// its slots holds, which is how the card is recognised.
Future<void> openElectrumSettings(
  AppSession h, {
  required String regtestUrl,
}) async {
  if (!await h.exists(_settingsTab)) {
    await h.tap('Open navigation menu');
  }
  await h.tap(_settingsTab);
  await h.tap(RegExp('^Electrum server'));
  if (!await h.exists(serverTile(regtestUrl))) {
    // Test networks are hidden outside developer mode.
    await h.tapTooltip('Back');
    // The page just left stays on stage while it slides away, and gains the regtest card the
    // moment developer mode is on: its tiles would then be found ahead of the new page's.
    await h.waitForAbsent(RegExp(r'^Primary Server\n'));
    await h.tap('Developer mode');
    await h.tap(RegExp('^Electrum server'));
    await h.waitFor(serverTile(regtestUrl));
  }
}

/// Back from the Electrum settings page to the wallet. Settings is a page over the wallet and
/// the Electrum page one over that; each has a Back, and both are on stage while the upper one
/// slides away. [shownUrl] is a url the Electrum page is showing, which is how its going is seen.
Future<void> backToWallet(AppSession h, {required String shownUrl}) async {
  await h.tapTooltip('Back');
  await h.waitForAbsent(serverTile(shownUrl));
  await h.tapTooltip('Back');
}

/// Open the regtest slot currently holding [currentUrl] and type [url], stopping short of
/// Connect & Save so a caller can read the world immediately before the tap.
Future<void> openServerEdit(
  AppSession h, {
  required String currentUrl,
  required String url,
}) async {
  await h.scrollIntoView(serverTile(currentUrl));
  await h.tap(serverTile(currentUrl));
  await h.waitFor('Server URL');
  await h.enterText('Server URL', url);
}

/// What the dialog settled on and what [clock] read once the snapshot showing it had come back,
/// or null if a snapshot taken after [clock] passed [until] still shows nothing settled.
///
/// Waited for as a set, because which one appears IS the result under test — waiting for the
/// expected one would report the others as a timeout rather than as what happened. Read from one
/// snapshot a pass: three label waits a pass would be accurate to seconds, not to a bound of a
/// few. The time is the caller's to judge. It is read AFTER the snapshot returns, so a slow read
/// can only make a result look later than it was, never earlier.
Future<({EditServerOutcome outcome, Duration at})?> editServerSettledBy(
  AppSession h,
  Stopwatch clock,
  Duration until,
) async {
  while (true) {
    final labels = await h.semantics().labels();
    final at = clock.elapsed;
    final outcome = labels.contains(trustCertificate)
        ? EditServerOutcome.prompt
        : labels.contains('Server saved')
        ? EditServerOutcome.saved
        : labels.contains('Connection failed')
        ? EditServerOutcome.failed
        : null;
    if (outcome != null) return (outcome: outcome, at: at);
    if (at >= until) return null;
    await Future<void>.delayed(const Duration(milliseconds: 100));
  }
}

const editServerResults = [
  trustCertificate,
  'Server saved',
  'Connection failed',
];

/// Wait an earlier result of the Edit Server dialog off stage. The dialog cross-fades between
/// its states and a closed dialog fades out, so a result outlives its dismissal for a moment and
/// would be read as the next submit's own.
Future<void> editServerResultsGone(AppSession h) async {
  for (final earlier in editServerResults) {
    await h.waitForAbsent(earlier);
  }
}

Future<EditServerOutcome> submitServerEdit(AppSession h) async {
  await editServerResultsGone(h);
  await h.tap('Connect & Save');
  const within = Duration(seconds: 30);
  final settled = await editServerSettledBy(h, Stopwatch()..start(), within);
  return settled?.outcome ??
      (throw StateError(
        'Connect & Save settled on nothing within ${within.inSeconds}s',
      ));
}

/// Open the regtest slot currently holding [currentUrl], type [url] and submit.
Future<EditServerOutcome> connectAndSave(
  AppSession h, {
  required String currentUrl,
  required String url,
}) async {
  await openServerEdit(h, currentUrl: currentUrl, url: url);
  return submitServerEdit(h);
}

final editServerDialog = RegExp(r'^Edit (Primary|Backup) Server$');

/// Wait for [label] to leave the stage, or fail with [orElse]: for a wait whose failure is the
/// harness's and has to say so.
Future<void> offStage(
  AppSession h,
  Pattern label, {
  required String orElse,
}) async {
  final deadline = DateTime.now().add(const Duration(seconds: 10));
  bool shown(String l) => label is RegExp ? label.hasMatch(l) : l == label;
  while ((await h.semantics().labels()).any(shown)) {
    if (DateTime.now().isAfter(deadline)) throw StateError(orElse);
    await Future<void>.delayed(const Duration(milliseconds: 50));
  }
}

/// Tap outside the open Edit Server dialog, which is how a user dismisses it: it has no Close
/// of its own. The node carrying the dialog's title is its whole route, barrier included, and
/// the dialog sits in the middle of it, so a corner of that node is barrier. Returns as the tap
/// lands, not once the dialog has gone: what arrives while it is closing is a caller's subject.
Future<void> tapOutsideEditServer(AppSession h) async {
  final snapshot =
      jsonDecode(await h.semantics().json()) as Map<String, dynamic>;
  final routes = (snapshot['nodes'] as List)
      .cast<Map<String, dynamic>>()
      .where((n) => editServerDialog.hasMatch((n['label'] ?? '') as String))
      .toList();
  if (routes.length != 1) {
    throw StateError('expected one Edit Server dialog, got $routes');
  }
  final route = routes.single['bounds'] as Map<String, dynamic>;
  await h.tapAppAt((route['left'] as num) + 16.0, (route['top'] as num) + 16.0);
}

/// Open the Server Status sheet from the wallet's chain-status icon, which carries its state
/// only in its tooltip, `"<state>: <url>"`.
Future<void> openServerStatus(AppSession h) async {
  await h.tapTooltip(RegExp(r'^(Idle|Connecting|Connected|Disconnected): '));
  await h.waitFor('Server Status');
}

/// Tap Swap on the card whose backup slot holds [backupUrl]. Every network's card has a Swap
/// with the same tooltip, so the regtest one is told apart by position: the one directly above
/// that tile.
Future<void> tapSwap(AppSession h, {required String backupUrl}) async {
  final tile = serverTile(backupUrl, slot: 'Backup');
  await h.scrollIntoView(tile);
  final snapshot =
      jsonDecode(await h.semantics().json()) as Map<String, dynamic>;
  final nodes = (snapshot['nodes'] as List).cast<Map<String, dynamic>>();
  Map<String, dynamic> bounds(Map<String, dynamic> node) =>
      node['bounds'] as Map<String, dynamic>;
  final tiles = nodes.where((n) => tile.hasMatch((n['label'] ?? '') as String));
  if (tiles.length != 1) {
    throw StateError('expected one tile holding $backupUrl, got $tiles');
  }
  final top = bounds(tiles.single)['top'] as num;
  final above =
      nodes
          .where((n) => n['tooltip'] == 'Swap primary and backup')
          .where((n) => (bounds(n)['bottom'] as num) <= top + 1)
          .toList()
        ..sort(
          (x, y) => (bounds(y)['bottom'] as num).compareTo(
            bounds(x)['bottom'] as num,
          ),
        );
  if (above.isEmpty) {
    throw StateError('no Swap above the tile holding $backupUrl');
  }
  final swap = bounds(above.first);
  await h.tapAppAt(
    ((swap['left'] as num) + (swap['right'] as num)) / 2,
    ((swap['top'] as num) + (swap['bottom'] as num)) / 2,
  );
}

/// The wallet's first receive address, derived OUTSIDE the app from its exported descriptor, so
/// funding it cannot inherit an app-side derivation bug. Avoids driving the Receive sheet, which
/// the Electrum scenarios have no reason to exercise.
Future<String> firstReceiveAddress(AppSession h, SimFaucet faucet) async {
  final descriptor = await h.walletDescriptor();
  final receive = descriptor.replaceAll('<0;1>', '0').split('#').first;
  final info = await faucet.rpc('getdescriptorinfo', [receive]);
  final canonical = (info as Map)['descriptor'] as String;
  final addrs = await faucet.rpc('deriveaddresses', [
    canonical,
    [0, 0],
  ]);
  return (addrs as List).first as String;
}

/// How many connections door [id] has accepted since it started. Cumulative, so it can tell a
/// reconnect from a kept connection where the live count cannot.
Future<int> acceptedBy(SimFaucet faucet, String id) async {
  final servers = await faucet.electrumServers();
  return servers.firstWhere((s) => s['id'] == id)['accepted'] as int;
}

/// Door [id]'s open connections and how many it has ever accepted, from ONE read.
Future<({int live, int accepted})> sessionsOn(
  SimFaucet faucet,
  String id,
) async {
  final door = (await faucet.electrumServers()).firstWhere(
    (s) => s['id'] == id,
  );
  return (live: door['connections'] as int, accepted: door['accepted'] as int);
}

/// Door [id]'s accept count once it passes [after]: the app has just started an attempt on it,
/// with that attempt's whole connect timeout still ahead. Acting on this instead of on a bare
/// tap is what makes a bound of a few seconds mean the same thing on every run.
Future<int> nextAccept(
  SimFaucet faucet,
  String id, {
  required int after,
  Duration within = const Duration(seconds: 30),
}) async {
  final deadline = DateTime.now().add(within);
  while (DateTime.now().isBefore(deadline)) {
    final accepted = await acceptedBy(faucet, id);
    if (accepted > after) return accepted;
    await Future<void>.delayed(const Duration(milliseconds: 100));
  }
  throw StateError(
    'door $id accepted nothing new within ${within.inSeconds}s: the app is not trying it',
  );
}

/// How long the app gives a server to answer a connect before giving up on it
/// (`CONNECT_TIMEOUT`). Every bound below is this, less room for what has to follow.
const _connectTimeoutMs = 5000;

/// What happens sooner than this after a connect began was not the connect timing out by itself.
const beforeConnectTimesOut = Duration(milliseconds: _connectTimeoutMs - 1000);

/// How long after an attempt on a door begins the harness has to act on it. Later than that the
/// attempt's own timeout is too close for what follows to say anything about the app.
const actWithinOfAttempt = Duration(milliseconds: _connectTimeoutMs ~/ 2);

typedef _Knocks = ({int a, int b, int c});

/// All three doors' accept counts from ONE read, so they are of the same moment.
Future<_Knocks> _knocks(SimFaucet faucet) async {
  final accepted = {
    for (final door in await faucet.electrumServers())
      door['id'] as String: door['accepted'] as int,
  };
  return (a: accepted['a'] ?? 0, b: accepted['b'] ?? 0, c: accepted['c'] ?? 0);
}

/// The v0.4.1 report as a flow: both configured servers put in [failing] (`down` or `hang`)
/// before the wallet exists, and one slot then pointed at a healthy server the app is not
/// configured with (door `c`) through the real Edit Server dialog. Returns that server's url
/// once the edit was answered, saved, connected to and synced through, or null when
/// [unanswered] was hit.
///
/// [answerWithin] is how soon "Server saved" counts as answered, on a clock that includes the
/// tap itself. Against hanging servers a bound shorter than their retry cycle needs both of the
/// others. [fromAnAttempt] starts that clock at a new accept on `a`, so the bound is measured
/// from an attempt beginning and a slow tap cannot hand a late answer the time it needed; the
/// tap must land within [actWithinOfAttempt] or the run says nothing. [thenWatch] keeps watching
/// past a miss and excuses a late save as the known defect, because nothing can be read off the
/// doors until that attempt has had time to end.
Future<String?> editWhileEveryServerFails(
  AppSession h, {
  required String walletName,
  required String failing,
  required bool backupSlot,
  required ExpectedFailure unanswered,
  required Duration answerWithin,
  bool fromAnAttempt = false,
  Duration thenWatch = Duration.zero,
}) async {
  final faucet = await h.faucet();
  final doors = await faucet.electrumServers();
  final healthy = doors.firstWhere((d) => d['id'] == 'c')['url'] as String;
  final (slot, otherSlot) = backupSlot
      ? ('backup', 'primary')
      : ('primary', 'backup');

  // Failing BEFORE a wallet exists. The chain client starts with the wallet, so it never gets a
  // connection at all: both servers failing from the first attempt, as in the report.
  await faucet.electrumSetMode('a', failing);
  await faucet.electrumSetMode('b', failing);
  await h.createWallet(name: walletName);
  final before = await h.waitForElectrum(
    (st) => st.state == 'disconnected',
    describe: 'disconnected with both configured servers $failing',
  );
  String held(ElectrumStatus st, {required bool backup}) =>
      backup ? st.backupUrl : st.primaryUrl;

  await openElectrumSettings(h, regtestUrl: before.primaryUrl);
  await openServerEdit(
    h,
    currentUrl: held(before, backup: backupSlot),
    url: healthy,
  );
  if (fromAnAttempt) {
    await nextAccept(faucet, 'a', after: await acceptedBy(faucet, 'a'));
  }
  final clock = Stopwatch()..start();
  final atTap = await _knocks(faucet);
  await h.tap('Connect & Save');
  if (fromAnAttempt && clock.elapsed > actWithinOfAttempt) {
    throw StateError(
      'the harness took ${clock.elapsedMilliseconds}ms to submit after an attempt began: '
      'a ${answerWithin.inSeconds}s bound cannot be judged',
    );
  }
  final watched = answerWithin + thenWatch;
  final clockStart = fromAnAttempt
      ? 'the attempt on the primary began'
      : 'Connect & Save';
  final settled = await editServerSettledBy(h, clock, watched);
  final onTime = settled != null && settled.at <= answerWithin;
  final answer = onTime ? settled.outcome : null;
  final lateAnswer = onTime ? null : settled?.outcome;
  final connecting = await h.exists('Connecting to server...');
  final after = await _knocks(faucet);

  // Only two things are the known defect: an edit never answered (the dialog still waiting, a
  // probe that was never sent, and a loop that is alive and retrying), and, for a caller that
  // watches past its bound, one saved only during that watch. Anything else that stops the
  // dialog settling in time is a different failure and must not be excused.
  final answeredLate =
      thenWatch > Duration.zero && lateAnswer == EditServerOutcome.saved;
  if (lateAnswer != null && !answeredLate) {
    throw StateError(
      'Connect & Save settled on $lateAnswer '
      '${settled?.at.inMilliseconds}ms after the clock started, past the '
      '${answerWithin.inSeconds}s it had',
    );
  }
  if (answeredLate && after.c == atTap.c) {
    throw StateError('the dialog reported "Server saved" without connecting');
  }
  if (answer == null && lateAnswer == null) {
    if (!connecting) {
      throw StateError(
        'Connect & Save settled on nothing, and the dialog is not connecting either',
      );
    }
    if (after.c != atTap.c) {
      throw StateError(
        'the probe reached the new server (${after.c - atTap.c} connection(s)) and '
        'the dialog still never settled',
      );
    }
    if (after.a == atTap.a && after.b == atTap.b) {
      throw StateError(
        'the app stopped retrying its configured servers altogether — the connection '
        'loop is not cycling, which is not the reported hang',
      );
    }
  }
  final hit = await unanswered.guard(() async {
    if (answeredLate) {
      throw StateError(
        '"Server saved" came ${settled?.at.inMilliseconds}ms after $clockStart, past the '
        '${answerWithin.inSeconds}s it had: the edit waited for the attempts on the '
        'configured servers to run out',
      );
    }
    if (answer == null) {
      throw StateError(
        'the dialog was still on "Connecting to server..." '
        '${watched.inSeconds}s after $clockStart, and the new server had '
        'seen no connection: the probe was never sent, while the app knocked '
        '${after.a - atTap.a}x on its primary and ${after.b - atTap.b}x on its backup',
      );
    }
  });
  if (hit) {
    await faucet.close();
    return null;
  }

  if (answer != EditServerOutcome.saved) {
    throw StateError('a healthy plaintext server must save, got $answer');
  }
  if (after.c <= atTap.c) {
    throw StateError('the dialog reported "Server saved" without connecting');
  }
  await h.tap('Done');

  // Saved: what the page shows, and what a relaunch would load. A relaunch itself cannot
  // show it — the sim seeds both slots from the harness at every launch.
  await h.waitFor(serverTile(healthy, slot: backupSlot ? 'Backup' : 'Primary'));
  final persisted = await h.persistedSetting(
    backupSlot ? 'backup_electrum_server_regtest' : 'electrum_server_regtest',
  );
  if (persisted != healthy) {
    throw StateError(
      'the edit is not in the app\'s database: it holds $persisted, not $healthy',
    );
  }

  final connected = await h.waitForElectrum(
    (st) =>
        st.connectedTo(backup: backupSlot) &&
        held(st, backup: backupSlot) == healthy,
    describe: 'connected to the server just saved',
  );
  if (held(connected, backup: !backupSlot) !=
      held(before, backup: !backupSlot)) {
    throw StateError('editing the $slot moved the $otherSlot: $connected');
  }

  // Sync resumes, and through the new server: the other two are still failing.
  await faucet.fund(await firstReceiveAddress(h, faucet), oneBtcSats);
  await backToWallet(h, shownUrl: healthy);
  await h.waitFor(RegExp('Receiving'), timeout: const Duration(seconds: 90));
  await h.waitFor(
    RegExp(r'1\.00 000 000'),
    timeout: const Duration(seconds: 20),
  );
  final now = await faucet.electrumServers();
  final session = now.firstWhere((d) => d['id'] == 'c')['connections'];
  if ((session as int) < 1 ||
      now.any((d) => d['id'] != 'c' && d['mode'] != failing)) {
    throw StateError(
      'the receive must have synced through the new server alone: $now',
    );
  }

  await faucet.close();
  return healthy;
}
