import 'package:flutter_test/flutter_test.dart';
import 'package:localsend_app/util/network_change_monitor.dart';

void main() {
  test('mobile-data interfaces are not network switches', () {
    for (final name in ['rmnet_data0', 'rmnet16', 'ccmni1', 'pdp_ip0', 'v4-rmnet_data2', 'clat4', 'wwan0']) {
      expect(isCellularInterface(name), isTrue, reason: name);
    }
    for (final name in ['wlan0', 'eth0', 'Wi-Fi', 'Ethernet', 'tun0', 'Tailscale', 'en0']) {
      expect(isCellularInterface(name), isFalse, reason: name);
    }
  });

  group('NetworkChangeMonitor', () {
    test('first observation is a baseline, later differences are reported once', () async {
      var addresses = {'192.168.1.10'};
      final changes = <NetworkChange>[];
      final monitor = NetworkChangeMonitor(listAddresses: () async => addresses, onChange: changes.add);

      await monitor.check();
      await monitor.check();
      expect(changes, isEmpty);

      addresses = {'10.0.0.5'};
      await monitor.check();
      expect(changes, hasLength(1));
      expect(changes.single.added, {'10.0.0.5'});
      expect(changes.single.removed, {'192.168.1.10'});

      await monitor.check();
      expect(changes, hasLength(1));
    });

    test('added interface reports no removal', () async {
      var addresses = {'192.168.1.10'};
      final changes = <NetworkChange>[];
      final monitor = NetworkChangeMonitor(listAddresses: () async => addresses, onChange: changes.add);
      await monitor.check();
      addresses = {'192.168.1.10', '10.8.0.2'};
      await monitor.check();
      expect(changes.single.added, {'10.8.0.2'});
      expect(changes.single.removed, isEmpty);
    });

    test('listing and handler errors do not stop monitoring', () async {
      Set<String>? addresses = {'192.168.1.10'};
      var calls = 0;
      final monitor = NetworkChangeMonitor(
        listAddresses: () async => addresses ?? (throw Exception('unavailable')),
        onChange: (_) {
          calls++;
          throw Exception('handler failed');
        },
      );
      await monitor.check();
      addresses = null;
      await monitor.check();
      addresses = {'10.0.0.5'};
      await monitor.check();
      addresses = {'10.0.0.6'};
      await monitor.check();
      expect(calls, 2);
    });
  });
}
