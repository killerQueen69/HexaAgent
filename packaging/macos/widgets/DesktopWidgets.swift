import AppIntents
import SwiftUI
import WidgetKit

@available(macOS 14.0, *)
struct SingleEntityEntry: TimelineEntry {
    let date: Date
    let enabled: Bool
    let customName: String?
    let item: WidgetStateItem?
}

@available(macOS 14.0, *)
struct SingleEntityProvider: AppIntentTimelineProvider {
    func placeholder(in context: Context) -> SingleEntityEntry {
        SingleEntityEntry(
            date: .now,
            enabled: true,
            customName: nil,
            item: WidgetStateItem(
                id: "sensor.office_temp",
                entityId: "sensor.office_temp",
                label: "Office Temp",
                kind: "sensor",
                icon: "thermometer",
                state: "22.4",
                unit: "°C",
                displayValue: "22.4 °C",
                isOn: nil,
                available: true,
                updatedAt: 0
            )
        )
    }

    func snapshot(for configuration: SingleWidgetConfigurationIntent, in context: Context) async -> SingleEntityEntry {
        let enabled = WidgetBridgeClient.isBridgeAvailable()
        guard let entityId = configuration.selectedEntityId, !entityId.isEmpty else {
            return SingleEntityEntry(date: .now, enabled: enabled, customName: configuration.customName, item: nil)
        }
        let item = WidgetBridgeClient.cachedEntity(entityId: entityId)
        return SingleEntityEntry(date: .now, enabled: enabled, customName: configuration.customName, item: item)
    }

    func timeline(for configuration: SingleWidgetConfigurationIntent, in context: Context) async -> Timeline<SingleEntityEntry> {
        let enabled = WidgetBridgeClient.isBridgeAvailable()
        if !enabled {
            WidgetBridgeClient.scheduleExitIfDisabled()
            let entry = SingleEntityEntry(date: .now, enabled: false, customName: configuration.customName, item: nil)
            return Timeline(entries: [entry], policy: .never)
        }
        let item: WidgetStateItem?
        if let entityId = configuration.selectedEntityId, !entityId.isEmpty {
            item = await WidgetBridgeClient.fetchEntity(entityId: entityId)
        } else {
            item = nil
        }
        let entry = SingleEntityEntry(date: .now, enabled: true, customName: configuration.customName, item: item)
        let next = Calendar.current.date(byAdding: .minute, value: 5, to: .now) ?? .now.addingTimeInterval(300)
        return Timeline(entries: [entry], policy: .after(next))
    }
}

@available(macOS 14.0, *)
struct SingleEntityWidgetView: View {
    let entry: SingleEntityEntry

    var body: some View {
        if let item = entry.item {
            let label = WidgetBridgeClient.displayLabel(customName: entry.customName, fallback: item.label)
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Image(systemName: WidgetBridgeClient.sfSymbol(for: item.icon, kind: item.kind, isOn: item.isOn))
                        .font(.title3)
                        .foregroundStyle(iconColor(item))
                    Spacer()
                    Text(item.kind.capitalized)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }

                Spacer(minLength: 2)

                Text(label)
                    .font(.headline)
                    .lineLimit(2)

                if item.kind == "sensor" {
                    Text(item.displayValue)
                        .font(.title2.bold())
                        .minimumScaleFactor(0.6)
                        .lineLimit(1)
                    Button(intent: RefreshWidgetIntent(entityId: item.entityId)) {
                        Label("Refresh", systemImage: "arrow.clockwise")
                            .font(.caption)
                    }
                    .buttonStyle(.bordered)
                } else if item.kind == "switch" {
                    Button(intent: ToggleWidgetIntent(entityId: item.entityId)) {
                        HStack {
                            Text(item.isOn == true ? "On" : "Off")
                                .font(.subheadline.bold())
                            Spacer()
                            Image(systemName: item.isOn == true ? "checkmark.circle.fill" : "circle")
                        }
                        .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(item.isOn == true ? .blue : .gray)
                } else {
                    Button(intent: TriggerWidgetIntent(entityId: item.entityId)) {
                        Label("Trigger", systemImage: "bolt.fill")
                            .font(.subheadline.bold())
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                }
            }
            .padding(2)
            .containerBackground(.fill.tertiary, for: .widget)
        } else {
            VStack(alignment: .leading, spacing: 6) {
                Image(systemName: entry.enabled ? "square.grid.2x2" : "power")
                    .font(.title2)
                    .foregroundStyle(.secondary)
                Text(WidgetBridgeClient.displayLabel(customName: entry.customName, fallback: "HexaAgent"))
                    .font(.headline)
                Text(entry.enabled
                     ? "Right-click and choose Edit Widget to pick an entity."
                     : "Enable Native widgets in HexaAgent → Settings.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            .containerBackground(.fill.tertiary, for: .widget)
        }
    }

    private func iconColor(_ item: WidgetStateItem) -> Color {
        if !item.available { return .orange }
        if item.isOn == true { return .blue }
        return .primary
    }
}

@available(macOS 14.0, *)
struct HexaSingleEntityWidget: Widget {
    static let kind = "com.hexatech.hexa-agent.widget.single"

    var body: some WidgetConfiguration {
        AppIntentConfiguration(
            kind: Self.kind,
            intent: SingleWidgetConfigurationIntent.self,
            provider: SingleEntityProvider()
        ) { entry in
            SingleEntityWidgetView(entry: entry)
        }
        .configurationDisplayName("Home Assistant Control")
        .description("Control a single Home Assistant button or switch, or monitor a live sensor.")
        .supportedFamilies([.systemSmall])
    }
}

@available(macOS 14.0, *)
struct DashboardEntry: TimelineEntry {
    let date: Date
    let title: String
    let haStatus: String
    let items: [WidgetStateItem]
}

@available(macOS 14.0, *)
struct DashboardProvider: AppIntentTimelineProvider {
    func placeholder(in context: Context) -> DashboardEntry {
        DashboardEntry(date: .now, title: "HexaAgent", haStatus: "connected", items: [])
    }

    func snapshot(for configuration: DashboardWidgetConfigurationIntent, in context: Context) async -> DashboardEntry {
        let title = WidgetBridgeClient.displayLabel(customName: configuration.customTitle, fallback: "HexaAgent")
        let snap = WidgetBridgeClient.loadCachedSnapshot()
        let selected = configuration.selectedEntityIds
        let items: [WidgetStateItem]
        if selected.isEmpty {
            items = snap.items
        } else {
            items = selected.compactMap { id in snap.items.first(where: { $0.entityId == id }) }
        }
        return DashboardEntry(date: .now, title: title, haStatus: snap.haStatus, items: items)
    }

    func timeline(for configuration: DashboardWidgetConfigurationIntent, in context: Context) async -> Timeline<DashboardEntry> {
        let title = WidgetBridgeClient.displayLabel(customName: configuration.customTitle, fallback: "HexaAgent")
        if !WidgetBridgeClient.isBridgeAvailable() {
            WidgetBridgeClient.scheduleExitIfDisabled()
            let entry = DashboardEntry(date: .now, title: title, haStatus: "disabled", items: [])
            return Timeline(entries: [entry], policy: .never)
        }
        let selected = configuration.selectedEntityIds
        var items: [WidgetStateItem] = []
        let status: String
        if !selected.isEmpty {
            for entityId in selected.prefix(8) {
                if let item = await WidgetBridgeClient.fetchEntity(entityId: entityId) {
                    items.append(item)
                }
            }
            status = WidgetBridgeClient.isBridgeAvailable() ? "connected" : "offline"
        } else {
            let snap = await WidgetBridgeClient.fetchSnapshot()
            items = snap.items
            status = snap.haStatus
        }
        let entry = DashboardEntry(date: .now, title: title, haStatus: status, items: items)
        let next = Calendar.current.date(byAdding: .minute, value: 5, to: .now) ?? .now.addingTimeInterval(300)
        return Timeline(entries: [entry], policy: .after(next))
    }
}

@available(macOS 14.0, *)
struct DashboardWidgetView: View {
    @Environment(\.widgetFamily) private var family
    let entry: DashboardEntry

    var body: some View {
        let limit = family == .systemLarge ? 8 : 4
        let items = Array(entry.items.prefix(limit))

        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text(entry.title)
                    .font(.headline)
                Spacer()
                Text(statusLabel(entry.haStatus))
                    .font(.caption2)
                    .foregroundStyle(entry.haStatus == "connected" ? .green : .secondary)
            }

            if items.isEmpty {
                Spacer()
                Text(entry.haStatus == "disabled" || !WidgetBridgeClient.isBridgeAvailable()
                     ? "Enable Native widgets in HexaAgent → Settings."
                     : "Right-click and choose Edit Widget to pick Home Assistant entities.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer()
            } else {
                LazyVGrid(columns: [GridItem(.flexible(), spacing: 8), GridItem(.flexible(), spacing: 8)], spacing: 8) {
                    ForEach(items, id: \.entityId) { item in
                        tileView(item)
                    }
                }
            }
        }
        .padding(2)
        .containerBackground(.fill.tertiary, for: .widget)
    }

    @ViewBuilder
    private func tileView(_ item: WidgetStateItem) -> some View {
        let symbol = WidgetBridgeClient.sfSymbol(for: item.icon, kind: item.kind, isOn: item.isOn)
        if item.kind == "switch" {
            Button(intent: ToggleWidgetIntent(entityId: item.entityId)) {
                tileContent(item: item, symbol: symbol, highlight: item.isOn == true)
            }
            .buttonStyle(.plain)
        } else if item.kind == "button" {
            Button(intent: TriggerWidgetIntent(entityId: item.entityId)) {
                tileContent(item: item, symbol: symbol, highlight: false)
            }
            .buttonStyle(.plain)
        } else {
            Button(intent: RefreshWidgetIntent(entityId: item.entityId)) {
                tileContent(item: item, symbol: symbol, highlight: false)
            }
            .buttonStyle(.plain)
        }
    }

    private func tileContent(item: WidgetStateItem, symbol: String, highlight: Bool) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 4) {
                Image(systemName: symbol)
                    .font(.caption)
                    .foregroundStyle(highlight ? .blue : .secondary)
                Text(item.label)
                    .font(.caption.weight(.medium))
                    .lineLimit(1)
                Spacer(minLength: 0)
            }
            Text(item.displayValue)
                .font(.subheadline.bold())
                .foregroundStyle(highlight ? .blue : .primary)
                .lineLimit(1)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(highlight ? Color.blue.opacity(0.16) : Color.primary.opacity(0.06))
        )
    }

    private func statusLabel(_ status: String) -> String {
        switch status {
        case "connected": return "Connected"
        case "connecting": return "Connecting…"
        case "disabled": return "Off"
        case "offline": return "HA Offline"
        case "auth_error": return "Auth Error"
        default: return "Not Configured"
        }
    }
}

@available(macOS 14.0, *)
struct HexaDashboardWidget: Widget {
    static let kind = "com.hexatech.hexa-agent.widget.dashboard"

    var body: some WidgetConfiguration {
        AppIntentConfiguration(
            kind: Self.kind,
            intent: DashboardWidgetConfigurationIntent.self,
            provider: DashboardProvider()
        ) { entry in
            DashboardWidgetView(entry: entry)
        }
        .configurationDisplayName("Home Assistant Dashboard")
        .description("Quick grid of Home Assistant buttons, switches, and live sensors.")
        .supportedFamilies([.systemMedium, .systemLarge])
    }
}
