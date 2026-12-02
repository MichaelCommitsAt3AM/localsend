import 'dart:async';
import 'dart:io';

import 'package:logging/logging.dart';
import 'package:path_provider/path_provider.dart';

/// Loggers whose records are kept on disk to diagnose connection failures
/// after the fact. Others are excluded on purpose: the Refena logger dumps
/// whole provider states, which include secrets such as the show token.
const connectionLoggers = {
  'ClipboardSync',
  'ConnectionHealth',
  'Discovery',
  'NetworkInfo',
  'ReceiveController',
  'Send',
  'Server',
};

/// The file name of the current connection log, next to its rotated copy
/// `connection.log.1`.
const connectionLogName = 'connection.log';

/// Appends lines to a size-capped log file, keeping one rotated copy.
/// Writes are serialized so lines never interleave, and a failing disk never
/// throws into the caller: diagnostics must not break networking.
///
/// Failures are not silent either: lines that could not be written are
/// counted, and the next successful write first records how many were lost
/// and why, so a gap in the log explains itself.
class ConnectionLogFile {
  final File file;
  final int maxBytes;
  Future<void> _queue = Future.value();
  int? _size;
  int _lost = 0;
  Object? _lastError;

  ConnectionLogFile(this.file, {this.maxBytes = 1024 * 1024});

  File get rotated => File('${file.path}.1');

  /// The error of the most recent failed write, `null` once a write succeeds.
  Object? get lastError => _lastError;

  Future<void> append(String line) {
    final next = _queue.then((_) async {
      try {
        if (_size == null) {
          // First write, or the previous one failed: the folder may be gone.
          await file.parent.create(recursive: true);
          _size = await file.exists() ? await file.length() : 0;
        }
        if (_size! >= maxBytes) {
          if (await rotated.exists()) await rotated.delete();
          await file.rename(rotated.path);
          _size = 0;
        }
        final text = StringBuffer();
        if (_lost > 0) {
          text.writeln('${DateTime.now().toIso8601String()} WARNING [ConnectionLog] $_lost line(s) could not be written | error: $_lastError');
        }
        text.writeln(line);
        final content = text.toString();
        await file.writeAsString(content, mode: FileMode.append, flush: true);
        _size = _size! + content.length;
        _lost = 0;
        _lastError = null;
      } catch (e) {
        // Re-read the size on the next write; the file may have been removed.
        _size = null;
        _lost++;
        _lastError = e;
      }
    });
    _queue = next;
    return next;
  }
}

/// Drops a message that repeats within [window], so chatty sources such as
/// re-announcing peers or periodic network checks cannot flush the history
/// that explains a failure.
class RepeatFilter {
  final Duration window;
  final int capacity;
  final _lastSeen = <String, DateTime>{};

  RepeatFilter({this.window = const Duration(minutes: 5), this.capacity = 512});

  bool allow(String key, DateTime now) {
    final last = _lastSeen[key];
    if (last != null && now.difference(last) < window) return false;
    if (_lastSeen.length >= capacity) _lastSeen.remove(_lastSeen.keys.first);
    _lastSeen.remove(key);
    _lastSeen[key] = now;
    return true;
  }
}

String formatConnectionRecord(LogRecord record) {
  final buffer = StringBuffer('${record.time.toIso8601String()} ${record.level.name.padRight(7)} [${record.loggerName}] ${record.message}');
  if (record.error != null) buffer.write(' | error: ${record.error}');
  return buffer.toString();
}

/// Where the connection log lives.
///
/// - Windows: `%APPDATA%\LocalSend\logs`, next to `settings.json`. Resolved
///   from the environment like the settings file, not through path_provider,
///   whose Win32 lookup put the log in a different folder
///   (`%APPDATA%\<CompanyName>\<ProductName>`) and silently produced no log in
///   instances started at login.
/// - Android: the app-specific external folder
///   (`Android/data/<package>/files/logs`), readable over ADB without root and
///   removed with the app.
Future<Directory> connectionLogDirectory() async {
  final sep = Platform.pathSeparator;
  if (Platform.isWindows) {
    final appData = Platform.environment['APPDATA'];
    if (appData != null && appData.isNotEmpty) {
      return Directory('$appData${sep}LocalSend${sep}logs');
    }
  }
  final base = Platform.isAndroid
      ? await getExternalStorageDirectory() ?? await getApplicationSupportDirectory()
      : await getApplicationSupportDirectory();
  return Directory('${base.path}${sep}logs');
}

/// How often a failed lookup of the log folder is retried.
const _resolveRetryInterval = Duration(minutes: 1);

/// Lines kept in memory while the log folder cannot be resolved yet.
const _maxPendingLines = 500;

StreamSubscription<LogRecord>? _subscription;

/// Starts mirroring connection-related log records of this isolate to disk.
///
/// Records are captured from the start even if the log folder cannot be
/// resolved yet: they are held in memory and the lookup is retried, instead
/// of disabling the log for the whole session.
Future<void> startConnectionLog({required String appVersion}) async {
  if (_subscription != null) return;

  final pending = <String>[
    '${DateTime.now().toIso8601String()} INFO    [ConnectionLog] App started: version $appVersion, ${Platform.operatingSystem} ${Platform.operatingSystemVersion}',
  ];
  var dropped = 0;
  ConnectionLogFile? log;
  DateTime? lastAttempt;
  Future<void>? resolving;

  Future<void> resolve() async {
    lastAttempt = DateTime.now();
    try {
      final directory = await connectionLogDirectory();
      final file = ConnectionLogFile(File('${directory.path}${Platform.pathSeparator}$connectionLogName'));
      if (dropped > 0) {
        pending.add('${DateTime.now().toIso8601String()} WARNING [ConnectionLog] $dropped line(s) dropped while the log folder was unavailable');
      }
      for (final line in pending) {
        unawaited(file.append(line));
      }
      pending.clear();
      log = file;
    } catch (error) {
      Logger('ConnectionLog').warning('Connection log folder unavailable, retrying later', error);
    }
  }

  final repeats = RepeatFilter();
  _subscription = Logger.root.onRecord.listen((record) {
    if (!connectionLoggers.contains(record.loggerName) || record.level < Level.INFO) return;
    if (!repeats.allow('${record.loggerName}|${record.level.name}|${record.message}', record.time)) return;
    final line = formatConnectionRecord(record);
    final current = log;
    if (current != null) {
      unawaited(current.append(line));
      return;
    }
    if (pending.length < _maxPendingLines) {
      pending.add(line);
    } else {
      dropped++;
    }
    final last = lastAttempt;
    if (resolving == null && (last == null || DateTime.now().difference(last) >= _resolveRetryInterval)) {
      resolving = resolve().whenComplete(() => resolving = null);
    }
  });

  resolving = resolve().whenComplete(() => resolving = null);
  await resolving;
}
