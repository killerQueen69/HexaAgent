import SwiftUI
import WidgetKit

@available(macOS 14.0, *)
@main
struct HexaAgentWidgetBundle: WidgetBundle {
    init() {
        WidgetBridgeClient.scheduleExitIfDisabled(delaySeconds: 0.25)
    }

    var body: some Widget {
        HexaSingleEntityWidget()
        HexaDashboardWidget()
        #if HEXA_CONTROL_WIDGETS
        if #available(macOS 26.0, *) {
            HexaSwitchControl()
            HexaButtonControl()
            HexaSensorControl()
        }
        #endif
    }
}
