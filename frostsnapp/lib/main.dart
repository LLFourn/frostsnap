import 'dart:async';
import 'dart:io';

import 'package:confetti/confetti.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge.dart';
import 'package:google_fonts/google_fonts.dart';
import 'package:path_provider/path_provider.dart';
import 'package:wakelock_plus/wakelock_plus.dart';

import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/copy_feedback.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/sim_text_scale.dart';
import 'package:frostsnap/serialport.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/wallet_key_mismatch.dart';
import 'package:frostsnap/sim_device_tray.dart';
import 'package:frostsnap/sim_launch.dart';
import 'package:frostsnap/sim_owner.dart';
import 'package:frostsnap/stream_ext.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_list_controller.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/init.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/api/log.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';

/// Hold a connection to the serve daemon's liveness socket and [exit] when it closes, so a hard-killed
/// serve (which skips graceful teardown) doesn't leave this window orphaned. The serve binds this socket
/// BEFORE launching us, so a configured socket we CANNOT reach (after a brief retry for the startup race)
/// means the owner is already gone — exit too, rather than run orphaned.
Future<void> _exitWhenServeDies(String socketPath) async {
  Socket? conn;
  for (var attempt = 0; attempt < 15 && conn == null; attempt++) {
    try {
      conn = await Socket.connect(
        InternetAddress(socketPath, type: InternetAddressType.unix),
        0,
      );
    } catch (_) {
      await Future<void>.delayed(const Duration(milliseconds: 200));
    }
  }
  if (conn == null) {
    exit(0); // owner never reachable across ~3s → it's gone; don't run orphaned
  }
  // The serve never writes; any completion (EOF on its death, or an error) means the owner is gone.
  try {
    await conn.drain<void>();
  } catch (_) {}
  exit(0);
}

Future<void> main(List<String> args) async {
  // enable this if you're trying to figure out why things are displaying in
  // certain positions/sizes
  debugPaintSizeEnabled = false;
  // dunno what this is but for some reason it's needed 🤦
  // https://stackoverflow.com/questions/57689492/flutter-unhandled-exception-servicesbinding-defaultbinarymessenger-was-accesse
  WidgetsFlutterBinding.ensureInitialized();

  // 💡 re-enable if you want to mess around with different fonts
  GoogleFonts.config.allowRuntimeFetching = false;
  // 🖕 to all intellectual property but I am doing what I am told.
  LicenseRegistry.addLicense(() async* {
    final license = await rootBundle.loadString('assets/google_fonts/OFL.txt');
    yield LicenseEntryWithLineBreaks(['google_fonts'], license);
  });

  await RustLib.init();
  api = Api();

  String? startupError;
  // // set logging up first before doing anything else
  final Stream<String> logStream = api
      .turnLoggingOn(level: LogLevel.debug)
      .toReplaySubject();

  // // wait for first message to appear so that logging is working before we carry on
  await logStream.first;
  AppCtx? appCtx;

  try {
    // Lets `just run-dual` start two instances with separate wallets on one host.
    final dataDirArg = args
        .where((arg) => arg.startsWith('--data-dir='))
        .firstOrNull;
    final String appDirPath;
    if (dataDirArg != null) {
      appDirPath = dataDirArg.substring('--data-dir='.length);
      await Directory(appDirPath).create(recursive: true);
    } else {
      appDirPath = (await getApplicationSupportDirectory()).path;
    }
    if (kSim) {
      // If the serve daemon passed a liveness socket, hold it open and exit when it drops — a
      // hard-killed serve otherwise leaves this window orphaned. Host desktop only (unset on emulator,
      // where the app can't reach a host unix socket and the emulator owns its own lifetime).
      const compileLiveness = String.fromEnvironment(
        'SIM_SERVE_LIVENESS_SOCKET',
      );
      final livenessSock =
          Platform.environment['SIM_SERVE_LIVENESS_SOCKET'] ?? compileLiveness;
      if (livenessSock.isNotEmpty) {
        unawaited(_exitWhenServeDies(livenessSock));
      }
      // Point the sim at a disposable app dir (clean DB per run, and the device
      // channel's socket lives here too) via SIM_APP_DIR; defaults to the app-support dir.
      const compileSimAppDir = String.fromEnvironment('SIM_APP_DIR');
      final simAppDir = Platform.environment['SIM_APP_DIR'] ?? compileSimAppDir;
      const compileSimDeviceCount = int.fromEnvironment(
        'SIM_DEVICE_COUNT',
        defaultValue: 1,
      );
      final simDataDir = simAppDir.isEmpty ? appDirPath : simAppDir;
      // Settled BEFORE the pool exists: a device the fleet starts with is plugged in and
      // announces itself at once, and no later removal un-meets it.
      final left = await takeSimLaunch(simDataDir);
      final launch = SimLaunch(
        deviceCount:
            int.tryParse(Platform.environment['SIM_DEVICE_COUNT'] ?? '') ??
            left?.deviceCount ??
            compileSimDeviceCount,
        firstDeviceNumber:
            int.tryParse(
              Platform.environment['SIM_FIRST_DEVICE_NUMBER'] ?? '',
            ) ??
            left?.firstDeviceNumber ??
            1,
      );
      simLaunchedWith = launch;
      final (coord_, appCtx_, pool_) = await api.loadSim(
        appDir: simDataDir,
        seed: 1,
        deviceCount: launch.deviceCount,
        firstDeviceNumber: launch.firstDeviceNumber,
      );
      coord = coord_;
      appCtx = appCtx_;
      simDevicePool = pool_;
      globalHostPortHandler = null;
      // The harness seeds its local electrs URL here (regtest only); point the regtest wallet
      // at it via the existing setter so "receive bitcoin" syncs over the sim's own node. No
      // effect on other networks, and absent (offline sim) when the harness didn't start one.
      const compileSimRegtestElectrum = String.fromEnvironment(
        'SIM_REGTEST_ELECTRUM_URL',
      );
      final simRegtestElectrum =
          Platform.environment['SIM_REGTEST_ELECTRUM_URL'] ??
          compileSimRegtestElectrum;
      const compileSimRegtestControl = String.fromEnvironment(
        'SIM_REGTEST_CONTROL_SOCKET',
      );
      final simRegtestControl =
          Platform.environment['SIM_REGTEST_CONTROL_SOCKET'] ??
          compileSimRegtestControl;
      const compileSimRegtestElectrumBackup = String.fromEnvironment(
        'SIM_REGTEST_ELECTRUM_URL_BACKUP',
      );
      final simRegtestElectrumBackup =
          Platform.environment['SIM_REGTEST_ELECTRUM_URL_BACKUP'] ??
          compileSimRegtestElectrumBackup;
      simSettings = appCtx_.settings;
      if (simRegtestElectrum.isNotEmpty) {
        simRegtestElectrumUrl = simRegtestElectrum;
        simRegtestControlSocket = simRegtestControl.isEmpty
            ? null
            : simRegtestControl;
        // Two distinct servers only when the harness supplied a second one; otherwise keep the
        // one-server shape every existing regtest test runs on.
        final hasBackup = simRegtestElectrumBackup.isNotEmpty;
        simRegtestElectrumBackupUrl = hasBackup
            ? simRegtestElectrumBackup
            : null;
        final regtest = BitcoinNetwork.fromString(string: 'regtest')!;
        // Seeded unconditionally, so a restart re-applies it: a test that repoints the servers
        // and then restarts gets these back.
        await appCtx_.settings.setElectrumServers(
          network: regtest,
          primary: simRegtestElectrum,
          backup: hasBackup ? simRegtestElectrumBackup : simRegtestElectrum,
        );
        await appCtx_.settings.setElectrumEnabled(
          network: regtest,
          enabled: hasBackup
              ? ElectrumEnabled.all
              : ElectrumEnabled.primaryOnly,
        );
      }
    } else if (Platform.isAndroid) {
      final (coord_, appCtx_, ffiserial) = await api.loadHostHandlesSerial(
        appDir: appDirPath,
      );
      globalHostPortHandler = HostPortHandler(ffiserial);
      coord = coord_;
      appCtx = appCtx_;
    } else {
      final (coord_, appCtx_) = await api.load(appDir: appDirPath);
      coord = coord_;
      appCtx = appCtx_;
      globalHostPortHandler = null;
    }
    coord.startThread();
  } on PanicException catch (e) {
    startupError = "rust panic'd with: ${e.message}";
  } on AnyhowException catch (e, stacktrace) {
    startupError = "rust error: ${e.message}\n$stacktrace";
  } catch (error, stacktrace) {
    startupError = "$error\n$stacktrace";
    log(level: LogLevel.info, message: "startup failed with $startupError");
  }

  if (startupError != null) {
    runApp(MyApp(startupError: startupError));
  } else {
    GlobalStreams.deviceListSubject.forEach((update) {
      // If we detect a device that's in recovery mode we should tell it to exit
      // ASAP. Right now we don't confirm with the user this action but maybe in
      // the future we will.
      for (var change in update.changes) {
        // `pending` is the DEFERRED consolidation work left by finished restorations. Empty
        // does not mean the device is idle — an active restoration can have consolidation in
        // flight of its own — it means there is nothing for this background auto-exit to pick
        // up, because that flow holds the key and takes the device back out itself.
        final recoveryMode = change.device.recoveryMode;
        if (change.kind == DeviceListChangeKind.recoveryMode &&
            recoveryMode is RecoveryMode_On &&
            recoveryMode.pending.isNotEmpty) {
          final pendingConsolidations = recoveryMode.pending;
          final deviceId = change.device.id;
          () async {
            // Each wallet may be under a different key, so resolve and finish
            // them one at a time; a wallet whose key is gone must not block the
            // rest. Show the shared recovery dialog once after the batch, not per
            // dead wallet.
            var anyNeedsRecovery = false;
            final unavailable = <String>[];
            for (final asRef in pendingConsolidations) {
              switch (await resolveWalletKey(asRef)) {
                case WalletKeyResolved(:final key):
                  await coord.exitRecoveryMode(
                    deviceId: deviceId,
                    accessStructureRef: asRef,
                    encryptionKey: key,
                  );
                case WalletKeyNeedsRecovery():
                  anyNeedsRecovery = true;
                case WalletKeyUnavailable(:final detail):
                  unavailable.add(detail);
              }
            }
            if (anyNeedsRecovery) {
              await showWalletKeyMismatchDialog(
                action: 'take this device out of recovery mode',
              );
            }
            if (unavailable.isNotEmpty) {
              showOrdinaryKeyError(
                'take this device out of recovery mode',
                unavailable.first,
              );
            }
          }();
        }
      }

      // we want to stop the app from sleeping on mobile if there's a device plugged in.
      if (Platform.isLinux) {
        return; // not supported by wakelock
      }
      if (update.state.devices.isNotEmpty) {
        WakelockPlus.enable();
      } else {
        WakelockPlus.disable();
      }
    });
    // Lock orientation to portrait mode only
    SystemChrome.setPreferredOrientations([
      DeviceOrientation.portraitUp,
      DeviceOrientation.portraitDown,
    ]);
    SystemChrome.setEnabledSystemUIMode(SystemUiMode.edgeToEdge);
    SystemChrome.setSystemUIOverlayStyle(
      SystemUiOverlayStyle(systemNavigationBarColor: Colors.transparent),
    );

    final mainWidget = buildMainWidget(appCtx!, logStream);
    runApp(mainWidget);
  }
}

Widget buildMainWidget(AppCtx appCtx, Stream<String> logStream) {
  final settingsContext = SettingsContext(
    settings: appCtx.settings,
    child: SuperWalletContext(appCtx: appCtx, child: MyApp()),
  );
  // Published so the sim's app channel reads status through the SAME per-network subject the UI
  // does. `subscribeChainStatus` installs a single-owner sink in the coordinator, so a second
  // subscription would displace the UI's and leave it deaf.
  if (kSim) simSettingsContext = settingsContext;
  return FrostsnapContext(
    appCtx: appCtx,
    logStream: logStream,
    defaultNetwork: simRegtestElectrumUrl != null
        ? BitcoinNetwork.regtest
        : BitcoinNetwork.bitcoin,
    child: settingsContext,
  );
}

class MyApp extends StatefulWidget {
  final String? startupError;

  const MyApp({super.key, this.startupError});

  @override
  State<MyApp> createState() => _MyAppState();
}

class _MyAppState extends State<MyApp> {
  late final Future<List<void>> googleFontsPending;
  late ColorScheme colorScheme;

  void _setColorTheme() => colorScheme = ColorScheme.fromSeed(
    brightness: Brightness.dark,
    seedColor: seedColor,
  );

  @override
  void initState() {
    super.initState();
    googleFontsPending = GoogleFonts.pendingFonts([
      GoogleFonts.notoSansMono(),
      GoogleFonts.notoSansTextTheme(),
    ]);
    _setColorTheme();
  }

  @override
  void reassemble() {
    super.reassemble();
    _setColorTheme();
  }

  // This widget is the root of your application.
  @override
  Widget build(BuildContext context) {
    final baseTheme = ThemeData(useMaterial3: true, colorScheme: colorScheme);

    return FutureBuilder(
      future: googleFontsPending,
      builder: (context, snapshot) {
        if (snapshot.connectionState != ConnectionState.done) {
          return Center(child: CircularProgressIndicator());
        }
        final textTheme = GoogleFonts.notoSansTextTheme(baseTheme.textTheme);

        return MaterialApp(
          navigatorKey: rootNavKey,
          scaffoldMessengerKey: rootScaffoldMessengerKey,
          title: 'Frostsnap',
          theme: baseTheme.copyWith(
            colorScheme: colorScheme,
            textTheme: textTheme,
          ),
          // The sim console is mounted by SimTrayShell ABOVE the app's Navigator (not inside it),
          // so the app's fullscreen dialogs/overlays — which render in the Navigator's own Overlay
          // (the `child`) — never cover it and it stays interactable while a dialog (e.g. the
          // keygen Security Check) is up. The shell presents it responsively: docked beside the app
          // on a wide screen, or a slide-in panel on a narrow one (a phone).
          builder: (context, child) {
            final app = child ?? const SizedBox.shrink();
            final pool = simDevicePool;
            if (!kSim || pool == null) return app;
            return SimTrayShell(
              app: SimTextScale(child: app),
              pool: pool,
              owner: simOwner,
              regtestControlSocket: simRegtestControlSocket,
            );
          },
          home: widget.startupError == null
              ? const MyHomePage()
              : StartupErrorWidget(error: widget.startupError!),
          debugShowCheckedModeBanner: false,
        );
      },
    );
  }
}

class MyHomePage extends StatefulWidget {
  const MyHomePage({super.key});

  @override
  State<MyHomePage> createState() => _MyHomePageState();
}

class _MyHomePageState extends State<MyHomePage> {
  late final GlobalKey<ScaffoldState> scaffoldKey;
  late final WalletListController walletListController;
  late final ConfettiController confettiController;

  @override
  void initState() {
    super.initState();
    scaffoldKey = GlobalKey();
    walletListController = WalletListController(
      keyStream: GlobalStreams.keyStateSubject,
    );
    confettiController = ConfettiController(duration: Duration(seconds: 4));
  }

  @override
  void dispose() {
    confettiController.dispose();
    walletListController.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    // The sim device tray is hoisted to MaterialApp.builder (above the app's
    // dialog/overlay layer), so the home body here is unchanged from production.
    return HomeContext(
      scaffoldKey: scaffoldKey,
      walletListController: walletListController,
      confettiController: confettiController,
      child: Stack(
        alignment: AlignmentDirectional.center,
        children: [
          const WalletHome(),
          Center(
            child: ConfettiWidget(
              confettiController: confettiController,
              blastDirectionality: BlastDirectionality.explosive,
              numberOfParticles: 101,
            ),
          ),
        ],
      ),
    );
  }
}

class StartupErrorWidget extends StatefulWidget {
  final String error;

  const StartupErrorWidget({super.key, required this.error});

  @override
  State<StartupErrorWidget> createState() => _StartupErrorWidgetState();
}

class _StartupErrorWidgetState extends State<StartupErrorWidget> {
  final List<String> _logs = [];
  StreamSubscription<String>? _subscription;

  @override
  void initState() {
    super.initState();
    // Delay the context access until after the first frame
    WidgetsBinding.instance.addPostFrameCallback((_) {
      final logStream = FrostsnapContext.of(context)?.logStream;

      if (logStream != null) {
        _subscription = logStream.listen((log) {
          setState(() {
            _logs.add(log);
          });
        });
      }
    });
  }

  @override
  void dispose() {
    _subscription?.cancel();
    super.dispose();
  }

  /// Combines all logs and the error message into a single string.
  String get _combinedErrorWithLogs {
    if (_logs.isEmpty) {
      return widget.error;
    }

    // Format each log entry
    final String logsText = _logs.join('\n');

    // Combine logs with the error message
    return '$logsText\n------------------\n${widget.error}';
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Scaffold(
      appBar: AppBar(title: Text('Startup Error')),
      body: Padding(
        padding: EdgeInsets.all(16.0),
        child: SingleChildScrollView(
          child: Column(
            mainAxisAlignment: MainAxisAlignment.start,
            crossAxisAlignment: CrossAxisAlignment.center,
            children: <Widget>[
              Text(
                'STARTUP ERROR',
                style: theme.textTheme.titleMedium?.copyWith(
                  color: theme.colorScheme.error,
                ),
              ),
              SizedBox(height: 8),
              Text(
                "Sorry! Something has gone wrong with the app. Please report this directly to the frostsnap team.",
                style: theme.textTheme.titleMedium,
              ),
              SizedBox(height: 16),
              Container(
                padding: EdgeInsets.all(12.0),
                decoration: BoxDecoration(
                  color: theme.colorScheme.primaryContainer,
                  borderRadius: BorderRadius.circular(8.0),
                ),
                child: Row(
                  children: [
                    Icon(
                      Icons.info_outline,
                      color: theme.colorScheme.onPrimaryContainer,
                    ),
                    SizedBox(width: 12),
                    Expanded(
                      child: Text(
                        "Try upgrading to the latest version of Frostsnap. This may resolve the issue.",
                        style: theme.textTheme.bodyMedium?.copyWith(
                          color: theme.colorScheme.onPrimaryContainer,
                        ),
                      ),
                    ),
                  ],
                ),
              ),
              SizedBox(height: 12),
              Row(
                mainAxisAlignment: MainAxisAlignment.center,
                children: [
                  Text("Contact support: ", style: theme.textTheme.bodyMedium),
                  CopyTapTarget(
                    data: "support@frostsnap.com",
                    builder: (context, onCopy, _) => InkWell(
                      onTap: onCopy,
                      child: Text(
                        "support@frostsnap.com",
                        style: theme.textTheme.bodyMedium?.copyWith(
                          color: theme.colorScheme.primary,
                          decoration: TextDecoration.underline,
                        ),
                      ),
                    ),
                  ),
                ],
              ),
              SizedBox(height: 8),
              Builder(
                builder: (context) {
                  const buildVersion = String.fromEnvironment(
                    'BUILD_VERSION',
                    defaultValue: 'unknown',
                  );
                  return Text(
                    "Current version: $buildVersion",
                    style: theme.textTheme.bodySmall?.copyWith(
                      color: theme.colorScheme.onSurfaceVariant,
                    ),
                  );
                },
              ),
              SizedBox(height: 20),
              Container(
                width: double.infinity, // Ensure the container takes full width
                padding: EdgeInsets.all(8.0),
                decoration: BoxDecoration(
                  color: theme.colorScheme.surfaceContainer,
                  borderRadius: BorderRadius.circular(4.0),
                  border: Border.all(),
                ),
                child: SelectableText(_combinedErrorWithLogs),
              ),
              SizedBox(height: 20),
              CopyIconButton(
                data: _combinedErrorWithLogs,
                icon: Icons.content_copy,
              ),
            ],
          ),
        ),
      ),
    );
  }
}
