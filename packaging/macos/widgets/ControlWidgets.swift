#if HEXA_CONTROL_WIDGETS
import AppIntents
import SwiftUI
import WidgetKit

@available(macOS 26.0, *)
struct SwitchControlValue: Sendable {
    let entityId: String
    let label: String
    let icon: String
    let isOn: Bool
    let configured: Bool
}

@available(macOS 26.0, *)
struct SwitchControlProvider: AppIntentControlValueProvider {
    func previewValue(configuration: SwitchControlConfigurationIntent) -> SwitchControlValue {
        guard let entityId = configuration.selectedEntityId, !entityId.isEmpty else {
            return SwitchControlValue(
                entityId: "",
                label: WidgetBridgeClient.displayLabel(customName: configuration.customName, fallback: "Select Switch"),
                icon: "switch",
                isOn: false,
                configured: false
            )
        }
        let item = WidgetBridgeClient.cachedEntity(entityId: entityId)
        return SwitchControlValue(
            entityId: entityId,
            label: WidgetBridgeClient.displayLabel(customName: configuration.customName, fallback: item?.label ?? entityId),
            icon: item?.icon ?? "switch",
            isOn: item?.isOn ?? false,
            configured: true
        )
    }

    func currentValue(configuration: SwitchControlConfigurationIntent) async throws -> SwitchControlValue {
        if !WidgetBridgeClient.isBridgeAvailable() {
            WidgetBridgeClient.scheduleExitIfDisabled()
        }
        guard let entityId = configuration.selectedEntityId, !entityId.isEmpty else {
            return SwitchControlValue(
                entityId: "",
                label: WidgetBridgeClient.displayLabel(customName: configuration.customName, fallback: "Select Switch"),
                icon: "switch",
                isOn: false,
                configured: false
            )
        }
        let item = await WidgetBridgeClient.fetchEntity(entityId: entityId)
        return SwitchControlValue(
            entityId: entityId,
            label: WidgetBridgeClient.displayLabel(customName: configuration.customName, fallback: item?.label ?? entityId),
            icon: item?.icon ?? "switch",
            isOn: item?.isOn ?? false,
            configured: true
        )
    }
}

@available(macOS 26.0, *)
struct HexaSwitchControl: ControlWidget {
    static let kind = "com.hexatech.hexa-agent.control.switch"

    var body: some ControlWidgetConfiguration {
        AppIntentControlConfiguration(kind: Self.kind, provider: SwitchControlProvider()) { value in
            ControlWidgetToggle(
                value.label,
                isOn: value.isOn,
                action: SetSwitchControlIntent(entityId: value.entityId)
            ) { isOn in
                Label(
                    value.configured ? (isOn ? "On" : "Off") : "Edit",
                    systemImage: WidgetBridgeClient.sfSymbol(for: value.icon, kind: "switch", isOn: isOn)
                )
            }
            .tint(.blue)
        }
        .displayName("Home Assistant Switch")
        .description("Toggle a Home Assistant switch, light, or helper from Control Center.")
    }
}

@available(macOS 26.0, *)
struct ButtonControlValue: Sendable {
    let entityId: String
    let label: String
    let icon: String
    let configured: Bool
}

@available(macOS 26.0, *)
struct ButtonControlProvider: AppIntentControlValueProvider {
    func previewValue(configuration: ButtonControlConfigurationIntent) -> ButtonControlValue {
        guard let entityId = configuration.selectedEntityId, !entityId.isEmpty else {
            return ButtonControlValue(
                entityId: "",
                label: WidgetBridgeClient.displayLabel(customName: configuration.customName, fallback: "Select Button"),
                icon: "button",
                configured: false
            )
        }
        let item = WidgetBridgeClient.cachedEntity(entityId: entityId)
        return ButtonControlValue(
            entityId: entityId,
            label: WidgetBridgeClient.displayLabel(customName: configuration.customName, fallback: item?.label ?? entityId),
            icon: item?.icon ?? "button",
            configured: true
        )
    }

    func currentValue(configuration: ButtonControlConfigurationIntent) async throws -> ButtonControlValue {
        if !WidgetBridgeClient.isBridgeAvailable() {
            WidgetBridgeClient.scheduleExitIfDisabled()
        }
        guard let entityId = configuration.selectedEntityId, !entityId.isEmpty else {
            return ButtonControlValue(
                entityId: "",
                label: WidgetBridgeClient.displayLabel(customName: configuration.customName, fallback: "Select Button"),
                icon: "button",
                configured: false
            )
        }
        let item = await WidgetBridgeClient.fetchEntity(entityId: entityId)
        return ButtonControlValue(
            entityId: entityId,
            label: WidgetBridgeClient.displayLabel(customName: configuration.customName, fallback: item?.label ?? entityId),
            icon: item?.icon ?? "button",
            configured: true
        )
    }
}

@available(macOS 26.0, *)
struct HexaButtonControl: ControlWidget {
    static let kind = "com.hexatech.hexa-agent.control.button"

    var body: some ControlWidgetConfiguration {
        AppIntentControlConfiguration(kind: Self.kind, provider: ButtonControlProvider()) { value in
            ControlWidgetButton(action: TriggerWidgetIntent(entityId: value.entityId)) {
                Label(
                    value.label,
                    systemImage: WidgetBridgeClient.sfSymbol(for: value.icon, kind: "button")
                )
            }
        }
        .displayName("Home Assistant Button")
        .description("Trigger a Home Assistant button, scene, script, or automation.")
    }
}

@available(macOS 26.0, *)
struct SensorControlValue: Sendable {
    let entityId: String
    let label: String
    let displayValue: String
    let icon: String
    let isOn: Bool?
}

@available(macOS 26.0, *)
struct SensorControlProvider: AppIntentControlValueProvider {
    func previewValue(configuration: SensorControlConfigurationIntent) -> SensorControlValue {
        guard let entityId = configuration.selectedEntityId, !entityId.isEmpty else {
            return SensorControlValue(
                entityId: "",
                label: WidgetBridgeClient.displayLabel(customName: configuration.customName, fallback: "Select Sensor"),
                displayValue: "Edit",
                icon: "sensor",
                isOn: nil
            )
        }
        let item = WidgetBridgeClient.cachedEntity(entityId: entityId)
        return SensorControlValue(
            entityId: entityId,
            label: WidgetBridgeClient.displayLabel(customName: configuration.customName, fallback: item?.label ?? entityId),
            displayValue: item?.displayValue ?? "—",
            icon: item?.icon ?? "sensor",
            isOn: item?.isOn
        )
    }

    func currentValue(configuration: SensorControlConfigurationIntent) async throws -> SensorControlValue {
        if !WidgetBridgeClient.isBridgeAvailable() {
            WidgetBridgeClient.scheduleExitIfDisabled()
        }
        guard let entityId = configuration.selectedEntityId, !entityId.isEmpty else {
            return SensorControlValue(
                entityId: "",
                label: WidgetBridgeClient.displayLabel(customName: configuration.customName, fallback: "Select Sensor"),
                displayValue: "Edit",
                icon: "sensor",
                isOn: nil
            )
        }
        let item = await WidgetBridgeClient.fetchEntity(entityId: entityId)
        return SensorControlValue(
            entityId: entityId,
            label: WidgetBridgeClient.displayLabel(customName: configuration.customName, fallback: item?.label ?? entityId),
            displayValue: item?.displayValue ?? "—",
            icon: item?.icon ?? "sensor",
            isOn: item?.isOn
        )
    }
}

@available(macOS 26.0, *)
struct HexaSensorControl: ControlWidget {
    static let kind = "com.hexatech.hexa-agent.control.sensor"

    var body: some ControlWidgetConfiguration {
        AppIntentControlConfiguration(kind: Self.kind, provider: SensorControlProvider()) { value in
            ControlWidgetButton(
                value.label,
                action: RefreshWidgetIntent(entityId: value.entityId)
            ) { isPerforming in
                Label(
                    isPerforming ? "Refreshing…" : value.displayValue,
                    systemImage: WidgetBridgeClient.sfSymbol(for: value.icon, kind: "sensor", isOn: value.isOn)
                )
            }
        }
        .displayName("Home Assistant Sensor")
        .description("View a live Home Assistant sensor reading in Control Center or Menu Bar.")
    }
}
#endif
