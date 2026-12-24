import Foundation

/// The log that says afterwards why playing stopped (read by diagnostics.ts): one JSON object a line,
/// with its time `t` and event `e`. It holds states, counts and times only. Never log a server, an
/// address, a network's name, a token, a talkgroup, a unit, or an error's own text.
final class Diagnostics {
    static let shared = Diagnostics()

    /// Hours of playing at a line a minute, and little enough to share as text.
    private static let halfBytes = 32 * 1024

    private let file: BoundedLog

    private init() {
        var directory = URL.applicationSupportDirectory.appendingPathComponent("diagnostics")
        try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        var noBackup = URLResourceValues()
        noBackup.isExcludedFromBackup = true
        try? directory.setResourceValues(noBackup)
        file = BoundedLog(directory: directory, halfBytes: Self.halfBytes)
        let version = ProcessInfo.processInfo.operatingSystemVersion
        log("app", ["ios": "\(version.majorVersion).\(version.minorVersion)"])
    }

    /// `fields` are strings, booleans and whole numbers.
    func log(_ event: String, _ fields: [String: Any] = [:]) {
        let line = fields.merging(["t": Int(Date().timeIntervalSince1970 * 1000), "e": event]) { _, new in new }
        guard let json = try? JSONSerialization.data(withJSONObject: line, options: .sortedKeys) else { return }
        try? file.append(String(decoding: json, as: UTF8.self)) // a full disk must not stop the sound
    }

    func read() -> String {
        file.read()
    }

    func clear() {
        file.clear()
    }
}
