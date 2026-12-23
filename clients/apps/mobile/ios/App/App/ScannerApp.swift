import Capacitor
import SwiftUI

/// The app's only screen: the web view.
@main
struct ScannerApp: App {
    var body: some Scene {
        WindowGroup {
            // Below the status bar, whose strip has the page's colour (scanner-web/src/styles.css).
            ScannerView()
                .ignoresSafeArea(.container, edges: [.horizontal, .bottom])
                .ignoresSafeArea(.keyboard) // the web view makes room by itself
                .background(Color(red: 9 / 255, green: 9 / 255, blue: 11 / 255).ignoresSafeArea())
        }
    }
}

private struct ScannerView: UIViewControllerRepresentable {
    func makeUIViewController(context: Context) -> ScannerViewController {
        ScannerViewController()
    }

    func updateUIViewController(_ controller: ScannerViewController, context: Context) {}
}

final class ScannerViewController: CAPBridgeViewController {
    override func capacitorDidLoad() {
        bridge?.registerPluginInstance(TrunkerPlugin())
    }
}
