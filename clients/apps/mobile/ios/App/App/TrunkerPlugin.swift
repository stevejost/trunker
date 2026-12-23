import AuthenticationServices
import Capacitor
import UIKit

/// What the page asks of the device, and hears from it: the native side of native.ts, which documents each method.
@objc(TrunkerPlugin)
final class TrunkerPlugin: CAPPlugin, CAPBridgedPlugin {
    let identifier = "TrunkerPlugin"
    let jsName = "Trunker"
    let pluginMethods: [CAPPluginMethod] = [
        "attach", "startPlayback", "updatePlayback", "stopPlayback", "openSignIn",
        "secretGet", "secretSet", "secretRemove", "secretClear",
        "beat", "readDiagnostics", "clearDiagnostics", "shareDiagnostics", "askBatteryExemption",
    ].map { CAPPluginMethod(name: $0, returnType: CAPPluginReturnPromise) }

    /// The bundle identifier's hyphen becomes a dot, so one redirect URI serves this app and Android's.
    private static let redirectScheme = (Bundle.main.bundleIdentifier ?? "").replacingOccurrences(of: "-", with: ".")

    private let secrets = SecretStore(service: "trunker.secrets.v1")
    private lazy var playback = Playback { [weak self] event in self?.tell(event) }
    /// The provider's page, to close it when another one is asked for.
    private var signIn: ASWebAuthenticationSession?

    override func load() {
        secrets.forgetEarlierInstall()
        let center = NotificationCenter.default
        center.addObserver(self, selector: #selector(shown), name: UIApplication.willEnterForegroundNotification, object: nil)
        center.addObserver(self, selector: #selector(hidden), name: UIApplication.didEnterBackgroundNotification, object: nil)
        center.addObserver(self, selector: #selector(ending), name: UIApplication.willTerminateNotification, object: nil)
    }

    // MARK: - The app

    @objc private func shown() {
        visible(true)
        playback.takeSoundBack()
    }

    @objc private func hidden() {
        visible(false)
    }

    private func visible(_ on: Bool) {
        Diagnostics.shared.log("visible", ["on": on])
        notifyListeners("visible", data: ["on": on])
    }

    @objc private func ending() {
        playback.stop("app closed")
    }

    @objc func attach(_ call: CAPPluginCall) {
        DispatchQueue.main.async { [self] in
            // The page stops playing before it reloads itself, so this one was ended by iOS.
            if playback.isRunning { Diagnostics.shared.log("renderer") }
            playback.stop("page loaded anew")
            // A sign-in answer never opens the app: it comes to `signIn`.
            call.resolve(["launchUrl": NSNull(), "redirectUri": "\(Self.redirectScheme)://signed-in"])
        }
    }

    // MARK: - Playing

    @objc func startPlayback(_ call: CAPPluginCall) {
        let now = Self.nowPlaying(call)
        DispatchQueue.main.async { [self] in
            do {
                try playback.start(now)
                call.resolve()
            } catch {
                call.reject("iOS did not allow playing")
            }
        }
    }

    @objc func updatePlayback(_ call: CAPPluginCall) {
        let now = Self.nowPlaying(call)
        DispatchQueue.main.async { [self] in
            playback.show(now)
            call.resolve()
        }
    }

    @objc func stopPlayback(_ call: CAPPluginCall) {
        let why = call.getString("why", "page")
        DispatchQueue.main.async { [self] in
            playback.stop(why)
            call.resolve()
        }
    }

    private static func nowPlaying(_ call: CAPPluginCall) -> NowPlaying {
        NowPlaying(title: call.getString("title", ""), text: call.getString("text", ""), muted: call.getBool("muted", false))
    }

    private func tell(_ event: Playback.Event) {
        switch event {
        case .control(let play): notifyListeners("control", data: ["action": play ? "play" : "pause"])
        case .interrupted(let on): notifyListeners("interrupted", data: ["on": on])
        case .stopped(let why): notifyListeners("stopped", data: ["why": why])
        case .networkChanged: notifyListeners("network", data: [:])
        }
    }

    // MARK: - Signing in

    @objc func openSignIn(_ call: CAPPluginCall) {
        guard let url = URL(string: call.getString("url", "")), url.scheme == "https" else {
            call.reject("The sign-in page is not an https address")
            return
        }
        DispatchQueue.main.async { [self] in
            signIn?.cancel()
            // Closed by the user, it has no answer: the page still offers to sign in.
            let session = ASWebAuthenticationSession(url: url, callbackURLScheme: Self.redirectScheme) { [weak self] answer, _ in
                guard let answer else { return }
                self?.notifyListeners("signInAnswer", data: ["url": answer.absoluteString], retainUntilConsumed: true)
            }
            session.presentationContextProvider = self
            signIn = session
            if session.start() {
                call.resolve()
            } else {
                call.reject("The sign-in page could not be opened")
            }
        }
    }

    /// Errors name no key and no value: a key holds the server's address.
    private func secret(_ call: CAPPluginCall, _ use: () throws -> PluginCallResultData) {
        do {
            call.resolve(try use())
        } catch {
            call.reject("The device's secure storage failed (\((error as? SecretStore.Failure)?.status ?? 0))")
        }
    }

    @objc func secretGet(_ call: CAPPluginCall) {
        secret(call) { ["value": try secrets.get(call.getString("key", "")) ?? NSNull()] }
    }

    @objc func secretSet(_ call: CAPPluginCall) {
        secret(call) {
            try secrets.set(call.getString("key", ""), to: call.getString("value", ""))
            return [:]
        }
    }

    @objc func secretRemove(_ call: CAPPluginCall) {
        secret(call) {
            try secrets.remove(call.getString("key", ""))
            return [:]
        }
    }

    @objc func secretClear(_ call: CAPPluginCall) {
        secret(call) {
            try secrets.clear()
            return [:]
        }
    }

    // MARK: - Diagnostics

    @objc func beat(_ call: CAPPluginCall) {
        let beat = MinuteReport.Beat(
            lateMs: call.getInt("lateMs", 0), page: call.getString("page", ""), wire: call.getString("wire", ""),
            reconnects: call.getInt("reconnects", 0), audio: call.getString("audio", ""), samples: call.getInt("samples", 0))
        DispatchQueue.main.async { [self] in playback.beat(beat) }
        call.resolve()
    }

    @objc func readDiagnostics(_ call: CAPPluginCall) {
        call.resolve(["log": Diagnostics.shared.read()])
    }

    @objc func clearDiagnostics(_ call: CAPPluginCall) {
        Diagnostics.shared.clear()
        call.resolve()
    }

    @objc func shareDiagnostics(_ call: CAPPluginCall) {
        DispatchQueue.main.async { [self] in
            let sheet = UIActivityViewController(activityItems: [Diagnostics.shared.read()], applicationActivities: nil)
            setCenteredPopover(sheet) // an iPad needs to know where to show it
            bridge?.viewController?.present(sheet, animated: true)
            call.resolve()
        }
    }

    /// Android's; the page does not offer it here.
    @objc func askBatteryExemption(_ call: CAPPluginCall) {
        call.unavailable()
    }
}

extension TrunkerPlugin: ASWebAuthenticationPresentationContextProviding {
    func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        bridge?.viewController?.view.window ?? ASPresentationAnchor()
    }
}
