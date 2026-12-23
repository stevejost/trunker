import Foundation
import Security

/// Strings by key, in the Keychain, never synced and readable on this device only. They can be read
/// while the device is locked, once it was unlocked after starting: the scanner renews its sign-in with
/// the screen off.
struct SecretStore {
    struct Failure: Error {
        let status: OSStatus
    }

    let service: String

    private func item(_ name: String? = nil) -> [CFString: Any] {
        var query: [CFString: Any] = [kSecClass: kSecClassGenericPassword, kSecAttrService: service]
        if let name { query[kSecAttrAccount] = name }
        return query
    }

    /// The secret, or nil when there is none. Throws when the Keychain fails, which may pass.
    func get(_ name: String) throws -> String? {
        var found: CFTypeRef?
        let query = item(name).merging([kSecReturnData: true]) { _, new in new }
        let status = SecItemCopyMatching(query as CFDictionary, &found)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess, let data = found as? Data else { throw Failure(status: status) }
        return String(data: data, encoding: .utf8)
    }

    func set(_ name: String, to value: String) throws {
        let new: [CFString: Any] = [
            kSecValueData: Data(value.utf8),
            kSecAttrAccessible: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
        ]
        var status = SecItemUpdate(item(name) as CFDictionary, new as CFDictionary)
        if status == errSecItemNotFound {
            status = SecItemAdd(item(name).merging(new) { _, new in new } as CFDictionary, nil)
        }
        guard status == errSecSuccess else { throw Failure(status: status) }
    }

    func remove(_ name: String) throws {
        try delete(item(name))
    }

    /// Forget every secret.
    func clear() throws {
        try delete(item())
    }

    /// The Keychain outlives a deleted app, and a sign-in should not: clear it at the first start after installing.
    func forgetEarlierInstall(_ defaults: UserDefaults = .standard) {
        let key = "\(service).installed"
        if defaults.bool(forKey: key) { return }
        if (try? clear()) != nil { defaults.set(true, forKey: key) }
    }

    private func delete(_ query: [CFString: Any]) throws {
        let status = SecItemDelete(query as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else { throw Failure(status: status) }
    }
}
