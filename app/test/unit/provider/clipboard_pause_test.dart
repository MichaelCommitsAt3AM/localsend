import 'dart:convert';
import 'dart:io';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:localsend_app/provider/clipboard_sync_provider.dart';
import 'package:localsend_isolates/rust/api/clipboard.dart';
import 'package:refena_flutter/refena_flutter.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test('pairing addresses put the local network first and overlay ranges last', () {
    expect(
      rankPairingAddresses(['100.117.117.19', '203.0.113.5', '192.168.100.128', '10.0.0.2', '172.20.1.1', '100.117.117.19', 'invalid']),
      ['192.168.100.128', '10.0.0.2', '172.20.1.1', '203.0.113.5', 'invalid', '100.117.117.19'],
    );
  });

  group('pause', () {
    const channel = MethodChannel('org.localsend.localsend_app/clipboard');
    final identity = 'B' * 64;
    late RefenaContainer container;
    late String stored;
    late List<String> calls;
    late ClipboardSyncController controller;

    setUp(() {
      calls = [];
      stored = jsonEncode({
        'version': 1,
        'certificate': 'fixture',
        'privateKey': 'fixture',
        'fingerprint': 'A' * 64,
        'enabled': true,
        'syncImages': false,
        'peers': [ClipboardPeer(fingerprint: identity, address: '192.168.100.85:53318', name: 'Phone').toJson()],
      });
      controller = ClipboardSyncController(probePeers: (_, _, _, _, _) async => {});
      container = RefenaContainer(overrides: [clipboardSyncProvider.overrideWithNotifier((_) => controller)]);
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger.setMockMethodCallHandler(channel, (call) async {
        calls.add(call.method);
        switch (call.method) {
          case 'loadSecret':
            return stored;
          case 'saveSecret':
            stored = (call.arguments as Map)['value'] as String;
            return null;
          case 'status':
            return {'supported': true, 'authorized': false};
          case 'stop':
            return null;
        }
        fail('Unexpected native operation: ${call.method}');
      });
    });
    tearDown(() {
      container.disposeContainer();
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger.setMockMethodCallHandler(channel, null);
    });

    test('a timed pause stops sharing, survives a restart and keeps the pairing', () async {
      await controller.initialize();
      calls.clear();
      await controller.pause(const Duration(hours: 1));
      final state = container.read(clipboardSyncProvider);
      expect(state.paused, true);
      expect(state.enabled, true);
      expect(state.pausedUntil!.isAfter(DateTime.now().add(const Duration(minutes: 59))), true);
      expect(state.status, 'Paused');
      expect(calls, ['stop', 'saveSecret']);
      expect((jsonDecode(stored) as Map)['pausedUntil'], isA<int>());

      // A new process reads the pause and does not start sharing.
      final restarted = ClipboardSyncController(probePeers: (_, _, _, _, _) async => {});
      final other = RefenaContainer(overrides: [clipboardSyncProvider.overrideWithNotifier((_) => restarted)]);
      calls.clear();
      await restarted.initialize();
      expect(other.read(clipboardSyncProvider).paused, true);
      expect(calls, isNot(contains('status')));
      other.disposeContainer();
    });

    test('resume clears the pause and starts sharing again', () async {
      await controller.initialize();
      await controller.pause();
      expect(container.read(clipboardSyncProvider).pausedUntil, isNull);
      expect((jsonDecode(stored) as Map)['pausedUntil'], -1);
      calls.clear();
      await controller.resume();
      expect(container.read(clipboardSyncProvider).paused, false);
      expect((jsonDecode(stored) as Map)['pausedUntil'], isNull);
      expect(calls, ['saveSecret', 'status']);
    });

    test('paused sharing does not probe or react to network changes', () async {
      var probed = false;
      controller = ClipboardSyncController(
        probePeers: (_, _, _, _, _) async {
          probed = true;
          return {};
        },
      );
      container.disposeContainer();
      container = RefenaContainer(overrides: [clipboardSyncProvider.overrideWithNotifier((_) => controller)]);
      await controller.initialize();
      await controller.pause();
      calls.clear();
      await controller.refreshDiscoveredAddresses(['192.168.100.90']);
      await controller.handleNetworkChange();
      expect(probed, false);
      expect(calls, isNot(contains('status')));
    });

    test('a ninth device cannot be paired, an already paired one can pair again', () async {
      stored = jsonEncode({
        ...(jsonDecode(stored) as Map<String, dynamic>),
        'peers': [
          for (var i = 0; i < ClipboardSyncController.maxPeers; i++)
            ClipboardPeer(fingerprint: '$i'.padLeft(64, 'B'), address: '192.168.100.${i + 10}:53318').toJson(),
        ],
      });
      await controller.initialize();
      RsPairingUpdate update(String fingerprint) => RsPairingUpdate(
        revision: BigInt.one,
        phase: 'complete',
        code: '',
        fingerprint: fingerprint,
        address: '192.168.100.99:53318',
        name: 'Tablet',
        expires: BigInt.zero,
      );
      final newcomer = 'C' * 64;
      final known = '0'.padLeft(64, 'B');
      expect(controller.canPairWith(newcomer), false);
      expect(controller.canPairWith(known), true);
      final before = stored;
      await expectLater(controller.savePairing(update(newcomer), pending: false), throwsA(isA<ClipboardPeerLimitReached>()));
      expect(stored, before);
      expect(container.read(clipboardSyncProvider).peers, hasLength(ClipboardSyncController.maxPeers));
    });
  }, skip: !Platform.isWindows);
}
