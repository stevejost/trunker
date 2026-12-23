import Foundation

/// Lines of text in two files of limited size: when the newer is full, the older goes. Survives the process.
final class BoundedLog {
    private let newer: URL
    private let older: URL
    private let halfBytes: Int
    private let lock = NSLock()

    init(directory: URL, halfBytes: Int) {
        newer = directory.appendingPathComponent("diagnostics.1.log")
        older = directory.appendingPathComponent("diagnostics.0.log")
        self.halfBytes = halfBytes
    }

    func append(_ line: String) throws {
        try lock.withLock {
            var kept = (try? Data(contentsOf: newer)) ?? Data()
            let bytes = Data((line + "\n").utf8)
            if !kept.isEmpty && kept.count + bytes.count > halfBytes {
                try kept.write(to: older, options: Self.writing)
                kept = Data()
            }
            try (kept + bytes).write(to: newer, options: Self.writing)
        }
    }

    /// Everything kept, oldest first.
    func read() -> String {
        lock.withLock { [older, newer].map { (try? String(contentsOf: $0, encoding: .utf8)) ?? "" }.joined() }
    }

    func clear() {
        lock.withLock {
            for file in [older, newer] { try? FileManager.default.removeItem(at: file) }
        }
    }

    /// Whole or not at all, and possible while the device is locked.
    private static let writing: Data.WritingOptions = [.atomic, .completeFileProtectionUntilFirstUserAuthentication]
}
