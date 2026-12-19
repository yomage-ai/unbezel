import SwiftUI

@main
struct UnbezelIOSApp: App {
    @StateObject private var store = UnbezelStore()
    @Environment(\.scenePhase) private var scenePhase

    var body: some Scene {
        WindowGroup {
            ContentView()
                .environmentObject(store)
                .onChange(of: scenePhase) { phase in
                    if phase == .active {
                        store.onAppBecameActive()
                    } else if phase == .background {
                        store.onAppEnteredBackground()
                    }
                }
        }
    }
}
