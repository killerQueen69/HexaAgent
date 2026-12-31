import Foundation
import WidgetKit

@_cdecl("hexa_reload_widgets")
public func hexaReloadWidgets(_ reloadControls: Bool, _ reloadTimelines: Bool) {
    // Hard safety timeout so chronod issues can never hang the short-lived child process.
    DispatchQueue.global().asyncAfter(deadline: .now() + 3.0) {
        exit(0)
    }

    Task {
        if reloadTimelines {
            WidgetCenter.shared.reloadAllTimelines()
            await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
                WidgetCenter.shared.getCurrentConfigurations { _ in
                    cont.resume()
                }
            }
        }
        #if HEXA_CONTROL_WIDGETS
        if reloadControls {
            if #available(macOS 26.0, *) {
                ControlCenter.shared.reloadAllControls()
                _ = try? await ControlCenter.shared.currentControls()
            }
        }
        #endif
        // Allow async XPC reload messages to flush to chronod before exiting.
        try? await Task.sleep(for: .milliseconds(250))
        exit(0)
    }

    dispatchMain()
}
