import SwiftUI

@main
struct UnbezelIOSApp: App {
    @StateObject private var store = UnbezelStore()
    @Environment(\.scenePhase) private var scenePhase

    var body: some Scene {
        WindowGroup {
            ContentView()
                .environmentObject(store)
                .onOpenURL { url in
                    store.handleDeepLink(url)
                }
                .onChange(of: scenePhase) { phase in
                    if phase == .active {
                        store.onAppBecameActive()
                    } else if phase == .inactive {
                        store.onAppWillResignActive()
                    } else if phase == .background {
                        store.onAppEnteredBackground()
                    }
                }
        }
    }
}
