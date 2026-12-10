import 'dart:async';
import 'dart:io';

import 'package:flutter/foundation.dart';
import 'package:localsend_isolates/rust/api/clipboard.dart' as rust;
import 'package:logging/logging.dart';

final _log = Logger('NetworkChange');

final _cellular = RegExp(r'^(rmnet|r_rmnet|rev_rmnet|v4-rmnet|ccmni|ccinet|seth_|pdp_ip|wwan|clat)', caseSensitive: false);

/// Mobile-data interfaces churn addresses constantly and never carry LAN
/// traffic, so their changes are not network switches.
@visibleForTesting
bool isCellularInterface(String name) => _cellular.hasMatch(name);

/// A change of this device's IPv4 addresses.
class NetworkChange {
  final Set<String> added;
  final Set<String> removed;

  const NetworkChange({required this.added, required this.removed});

  @override
  String toString() => 'added: ${added.isEmpty ? 'none' : added.join(', ')}; removed: ${removed.isEmpty ? 'none' : removed.join(', ')}';
}

Future<Set<String>> _listIpv4Addresses() async {
  final interfaces = await NetworkInterface.list(type: InternetAddressType.IPv4, includeLoopback: false);
  final addresses = interfaces
      .where((i) => !isCellularInterface(i.name))
      .expand((i) => i.addresses)
      .map((a) => a.address)
      .where((a) => !a.startsWith('169.254.'))
      .toSet();
  try {
    // Dart keeps listing a Windows adapter that went down with its old address.
    return addresses.intersection((await rust.activeIpv4Addresses()).toSet());
  } catch (error) {
    _log.fine('Active interfaces unavailable, using all listed ones', error);
    return addresses;
  }
}

/// Polls the local interface addresses and reports when they change.
///
/// Platform connectivity events are unreliable on desktop (and unused on
/// Windows), but sockets bound per interface address, such as the multicast
/// discovery sockets, keep pointing at the old network after a switch until
/// they are rebound.
class NetworkChangeMonitor {
  final Future<Set<String>> Function() _listAddresses;
  final FutureOr<void> Function(NetworkChange change) onChange;
  final Duration interval;

  Timer? _timer;
  Set<String>? _last;
  bool _checking = false;

  NetworkChangeMonitor({
    required this.onChange,
    this.interval = const Duration(seconds: 5),
    Future<Set<String>> Function()? listAddresses,
  }) : _listAddresses = listAddresses ?? _listIpv4Addresses;

  Future<void> start() async {
    _timer?.cancel();
    await check();
    _timer = Timer.periodic(interval, (_) => unawaited(check()));
  }

  void stop() {
    _timer?.cancel();
    _timer = null;
  }

  /// Compares the current addresses with the last observed ones.
  /// The first observation only records the baseline.
  Future<void> check() async {
    if (_checking) return;
    _checking = true;
    try {
      final Set<String> current;
      try {
        current = await _listAddresses();
      } catch (error) {
        _log.warning('Could not list network interfaces', error);
        return;
      }
      final last = _last;
      _last = current;
      if (last == null) return;
      final change = NetworkChange(added: current.difference(last), removed: last.difference(current));
      if (change.added.isEmpty && change.removed.isEmpty) return;
      _log.info('Local addresses changed ($change)');
      try {
        await onChange(change);
      } catch (error, stack) {
        _log.warning('Network change handling failed', error, stack);
      }
    } finally {
      _checking = false;
    }
  }
}
