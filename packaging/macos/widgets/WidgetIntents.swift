import AppIntents
import Foundation
import WidgetKit

#if HEXA_APP_ENTITY_PICKER
// Signed builds (Developer ID / Apple Development with TeamIdentifier) use AppEntity +
// EntityStringQuery so macOS Control Center and WidgetKit render the native fixed-size
// scrollable picker with a built-in search bar inside the dialog.
// No defaultResult() is defined so unconfigured controls never silently target entity #1.

@available(macOS 14.0, *)
private func fallbackLabel(for entityId: String) -> String {
    let raw = entityId.split(separator: ".", maxSplits: 1).last.map(String.init) ?? entityId
    let words = raw
        .replacingOccurrences(of: "_", with: " ")
        .split(separator: " ")
        .map { $0.prefix(1).uppercased() + $0.dropFirst() }
    return words.isEmpty ? entityId : words.joined(separator: " ")
}

/// Resolve saved `AppEntity` identifiers immediately from local cache (falling back to a short
/// per-entity bridge fetch and finally a synthesized placeholder) so Control Center never drops
/// or hides configured controls on cold boot/wake while Home Assistant is still connecting.
@available(macOS 14.0, *)
private func resolveEntitiesById(kind: String?, defaultKind: String, identifiers: [String]) async -> [WidgetStateItem] {
    let cached = WidgetBridgeClient.loadCachedSnapshot().items
    let cachedById = Dictionary(uniqueKeysWithValues: cached.map { ($0.entityId, $0) })
    var out: [WidgetStateItem] = []
    out.reserveCapacity(identifiers.count)
    for id in identifiers where !id.isEmpty {
        if let hit = cachedById[id] {
            out.append(hit)
            continue
        }
        if let fetched = await WidgetBridgeClient.fetchEntity(entityId: id) {
            out.append(fetched)
            continue
        }
        let resolvedKind = kind ?? defaultKind
        out.append(WidgetStateItem(
            id: id,
            entityId: id,
            label: fallbackLabel(for: id),
            kind: resolvedKind,
            icon: resolvedKind,
            state: "unknown",
            unit: nil,
            displayValue: "—",
            isOn: nil,
            available: false,
            updatedAt: 0
        ))
    }
    return out
}

@available(macOS 14.0, *)
private func queryEntities(kind: String?, identifiers: [String]? = nil, matching: String? = nil) async -> [WidgetStateItem] {
    if let identifiers {
        return await resolveEntitiesById(kind: kind, defaultKind: kind ?? "switch", identifiers: identifiers)
    }
    let all = await WidgetBridgeClient.fetchEntities(kind: kind)
    if let matching {
        let q = matching.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if !q.isEmpty {
            return all.filter {
                $0.label.lowercased().contains(q) || $0.entityId.lowercased().contains(q)
            }
        }
    }
    return all
}

@available(macOS 14.0, *)
struct HexaWidgetEntity: AppEntity, Hashable, Sendable {
    static var typeDisplayRepresentation: TypeDisplayRepresentation = "Home Assistant Entity"
    static var defaultQuery = HexaWidgetEntityQuery()

    var id: String
    var label: String
    var kind: String
    var icon: String

    var displayRepresentation: DisplayRepresentation {
        DisplayRepresentation(
            title: "\(label)",
            subtitle: "\(id)",
            image: .init(systemName: WidgetBridgeClient.sfSymbol(for: icon, kind: kind))
        )
    }
}

@available(macOS 14.0, *)
struct HexaWidgetEntityQuery: EntityStringQuery {
    func entities(for identifiers: [String]) async throws -> [HexaWidgetEntity] {
        await queryEntities(kind: nil, identifiers: identifiers)
            .map { HexaWidgetEntity(id: $0.entityId, label: $0.label, kind: $0.kind, icon: $0.icon) }
    }

    func entities(matching string: String) async throws -> [HexaWidgetEntity] {
        await queryEntities(kind: nil, matching: string)
            .map { HexaWidgetEntity(id: $0.entityId, label: $0.label, kind: $0.kind, icon: $0.icon) }
    }

    func suggestedEntities() async throws -> [HexaWidgetEntity] {
        await queryEntities(kind: nil)
            .map { HexaWidgetEntity(id: $0.entityId, label: $0.label, kind: $0.kind, icon: $0.icon) }
    }
}

@available(macOS 14.0, *)
struct HexaSwitchEntity: AppEntity, Hashable, Sendable {
    static var typeDisplayRepresentation: TypeDisplayRepresentation = "Home Assistant Switch"
    static var defaultQuery = HexaSwitchEntityQuery()

    var id: String
    var label: String
    var icon: String

    var displayRepresentation: DisplayRepresentation {
        DisplayRepresentation(
            title: "\(label)",
            subtitle: "\(id)",
            image: .init(systemName: WidgetBridgeClient.sfSymbol(for: icon, kind: "switch"))
        )
    }
}

@available(macOS 14.0, *)
struct HexaSwitchEntityQuery: EntityStringQuery {
    func entities(for identifiers: [String]) async throws -> [HexaSwitchEntity] {
        await queryEntities(kind: "switch", identifiers: identifiers)
            .map { HexaSwitchEntity(id: $0.entityId, label: $0.label, icon: $0.icon) }
    }

    func entities(matching string: String) async throws -> [HexaSwitchEntity] {
        await queryEntities(kind: "switch", matching: string)
            .map { HexaSwitchEntity(id: $0.entityId, label: $0.label, icon: $0.icon) }
    }

    func suggestedEntities() async throws -> [HexaSwitchEntity] {
        await queryEntities(kind: "switch")
            .map { HexaSwitchEntity(id: $0.entityId, label: $0.label, icon: $0.icon) }
    }
}

@available(macOS 14.0, *)
struct HexaButtonEntity: AppEntity, Hashable, Sendable {
    static var typeDisplayRepresentation: TypeDisplayRepresentation = "Home Assistant Button"
    static var defaultQuery = HexaButtonEntityQuery()

    var id: String
    var label: String
    var icon: String

    var displayRepresentation: DisplayRepresentation {
        DisplayRepresentation(
            title: "\(label)",
            subtitle: "\(id)",
            image: .init(systemName: WidgetBridgeClient.sfSymbol(for: icon, kind: "button"))
        )
    }
}

@available(macOS 14.0, *)
struct HexaButtonEntityQuery: EntityStringQuery {
    func entities(for identifiers: [String]) async throws -> [HexaButtonEntity] {
        await queryEntities(kind: "button", identifiers: identifiers)
            .map { HexaButtonEntity(id: $0.entityId, label: $0.label, icon: $0.icon) }
    }

    func entities(matching string: String) async throws -> [HexaButtonEntity] {
        await queryEntities(kind: "button", matching: string)
            .map { HexaButtonEntity(id: $0.entityId, label: $0.label, icon: $0.icon) }
    }

    func suggestedEntities() async throws -> [HexaButtonEntity] {
        await queryEntities(kind: "button")
            .map { HexaButtonEntity(id: $0.entityId, label: $0.label, icon: $0.icon) }
    }
}

@available(macOS 14.0, *)
struct HexaSensorEntity: AppEntity, Hashable, Sendable {
    static var typeDisplayRepresentation: TypeDisplayRepresentation = "Home Assistant Sensor"
    static var defaultQuery = HexaSensorEntityQuery()

    var id: String
    var label: String
    var icon: String

    var displayRepresentation: DisplayRepresentation {
        DisplayRepresentation(
            title: "\(label)",
            subtitle: "\(id)",
            image: .init(systemName: WidgetBridgeClient.sfSymbol(for: icon, kind: "sensor"))
        )
    }
}

@available(macOS 14.0, *)
struct HexaSensorEntityQuery: EntityStringQuery {
    func entities(for identifiers: [String]) async throws -> [HexaSensorEntity] {
        await queryEntities(kind: "sensor", identifiers: identifiers)
            .map { HexaSensorEntity(id: $0.entityId, label: $0.label, icon: $0.icon) }
    }

    func entities(matching string: String) async throws -> [HexaSensorEntity] {
        await queryEntities(kind: "sensor", matching: string)
            .map { HexaSensorEntity(id: $0.entityId, label: $0.label, icon: $0.icon) }
    }

    func suggestedEntities() async throws -> [HexaSensorEntity] {
        await queryEntities(kind: "sensor")
            .map { HexaSensorEntity(id: $0.entityId, label: $0.label, icon: $0.icon) }
    }
}

@available(macOS 14.0, *)
struct SingleWidgetConfigurationIntent: WidgetConfigurationIntent {
    static var title: LocalizedStringResource = "Configure Home Assistant Widget"
    static var description = IntentDescription("Choose a Home Assistant button, switch, or sensor and an optional custom name.")

    @Parameter(title: "Entity")
    var entity: HexaWidgetEntity?

    @Parameter(title: "Custom Name")
    var customName: String?

    var selectedEntityId: String? { entity?.id }
}

@available(macOS 14.0, *)
struct DashboardWidgetConfigurationIntent: WidgetConfigurationIntent {
    static var title: LocalizedStringResource = "Configure Dashboard"
    static var description = IntentDescription("Choose Home Assistant entities to show on this dashboard widget.")

    @Parameter(title: "Title")
    var customTitle: String?

    @Parameter(title: "Entities")
    var entities: [HexaWidgetEntity]?

    var selectedEntityIds: [String] { entities?.map(\.id) ?? [] }
}

#if HEXA_CONTROL_WIDGETS
@available(macOS 26.0, *)
struct SwitchControlConfigurationIntent: ControlConfigurationIntent {
    static var title: LocalizedStringResource = "Configure Switch"
    static var description = IntentDescription("Choose a Home Assistant switch, light, or helper.")

    @Parameter(title: "Switch")
    var target: HexaSwitchEntity?

    @Parameter(title: "Custom Name")
    var customName: String?

    var selectedEntityId: String? { target?.id }
}

@available(macOS 26.0, *)
struct ButtonControlConfigurationIntent: ControlConfigurationIntent {
    static var title: LocalizedStringResource = "Configure Button"
    static var description = IntentDescription("Choose a Home Assistant button, scene, script, or automation.")

    @Parameter(title: "Button")
    var target: HexaButtonEntity?

    @Parameter(title: "Custom Name")
    var customName: String?

    var selectedEntityId: String? { target?.id }
}

@available(macOS 26.0, *)
struct SensorControlConfigurationIntent: ControlConfigurationIntent {
    static var title: LocalizedStringResource = "Configure Sensor"
    static var description = IntentDescription("Choose a Home Assistant sensor to monitor in Control Center.")

    @Parameter(title: "Sensor")
    var target: HexaSensorEntity?

    @Parameter(title: "Custom Name")
    var customName: String?

    var selectedEntityId: String? { target?.id }
}
#endif

#else
// Ad-hoc ("-") builds lack a TeamIdentifier for macOS linkd EntityIdentifier registration,
// so fall back to primitive String + DynamicOptionsProvider + Search parameter.

private let maxPickerItems = 25

@available(macOS 14.0, *)
private func makeEntityCollection(
    kind: String?,
    query: String?
) async -> IntentItemCollection<String> {
    let all = await WidgetBridgeClient.fetchEntities(kind: kind)
    let q = query?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? ""
    let filtered = q.isEmpty
        ? all
        : all.filter {
            $0.label.lowercased().contains(q) || $0.entityId.lowercased().contains(q)
        }

    var page = Array(filtered.prefix(maxPickerItems))
    if q.isEmpty {
        let watchedIds = WidgetBridgeClient.loadCachedSnapshot().items
            .filter { kind == nil || $0.kind == kind }
            .map(\.entityId)
        if !watchedIds.isEmpty {
            let existing = Set(page.map(\.entityId))
            var pinned: [WidgetStateItem] = []
            for id in watchedIds where !id.isEmpty && !existing.contains(id) {
                if let match = all.first(where: { $0.entityId == id }) {
                    pinned.append(match)
                }
            }
            if !pinned.isEmpty {
                page = pinned + page.prefix(max(0, maxPickerItems - pinned.count))
            }
        }
    }

    let intentItems: [IntentItem<String>] = page.map { item in
        let symbol = WidgetBridgeClient.sfSymbol(for: item.icon, kind: item.kind, isOn: item.isOn)
        return IntentItem(
            item.entityId,
            title: "\(item.label)",
            subtitle: "\(item.entityId)",
            image: .init(systemName: symbol)
        )
    }

    let section: IntentItemSection<String>
    if filtered.count > maxPickerItems {
        section = IntentItemSection(
            "Showing \(page.count) of \(filtered.count) — use Search to filter",
            items: intentItems
        )
    } else if !q.isEmpty {
        section = IntentItemSection(
            "\(filtered.count) matching \"\(q)\"",
            items: intentItems
        )
    } else {
        section = IntentItemSection(items: intentItems)
    }
    return IntentItemCollection(sections: [section])
}

@available(macOS 14.0, *)
struct SingleEntityOptionsProvider: DynamicOptionsProvider {
    @IntentParameterDependency<SingleWidgetConfigurationIntent>(\.$search)
    var config

    func results() async throws -> IntentItemCollection<String> {
        await makeEntityCollection(kind: nil, query: config?.search)
    }
}

@available(macOS 14.0, *)
struct DashboardEntityOptionsProvider: DynamicOptionsProvider {
    @IntentParameterDependency<DashboardWidgetConfigurationIntent>(\.$search)
    var config

    func results() async throws -> IntentItemCollection<String> {
        await makeEntityCollection(kind: nil, query: config?.search)
    }
}

@available(macOS 14.0, *)
struct SingleWidgetConfigurationIntent: WidgetConfigurationIntent {
    static var title: LocalizedStringResource = "Configure Home Assistant Widget"
    static var description = IntentDescription("Search and pick a Home Assistant button, switch, or sensor and set an optional custom name.")

    @Parameter(title: "Search")
    var search: String?

    @Parameter(title: "Entity", optionsProvider: SingleEntityOptionsProvider())
    var entityId: String?

    @Parameter(title: "Custom Name")
    var customName: String?

    var selectedEntityId: String? { entityId }
}

@available(macOS 14.0, *)
struct DashboardWidgetConfigurationIntent: WidgetConfigurationIntent {
    static var title: LocalizedStringResource = "Configure Dashboard"
    static var description = IntentDescription("Search and pick Home Assistant entities to show on this dashboard widget.")

    @Parameter(title: "Title")
    var customTitle: String?

    @Parameter(title: "Search")
    var search: String?

    @Parameter(title: "Entities", optionsProvider: DashboardEntityOptionsProvider())
    var entityIds: [String]?

    var selectedEntityIds: [String] { entityIds ?? [] }
}

#if HEXA_CONTROL_WIDGETS
@available(macOS 26.0, *)
struct SwitchEntityOptionsProvider: DynamicOptionsProvider {
    @IntentParameterDependency<SwitchControlConfigurationIntent>(\.$search)
    var config

    func results() async throws -> IntentItemCollection<String> {
        await makeEntityCollection(kind: "switch", query: config?.search)
    }
}

@available(macOS 26.0, *)
struct ButtonEntityOptionsProvider: DynamicOptionsProvider {
    @IntentParameterDependency<ButtonControlConfigurationIntent>(\.$search)
    var config

    func results() async throws -> IntentItemCollection<String> {
        await makeEntityCollection(kind: "button", query: config?.search)
    }
}

@available(macOS 26.0, *)
struct SensorEntityOptionsProvider: DynamicOptionsProvider {
    @IntentParameterDependency<SensorControlConfigurationIntent>(\.$search)
    var config

    func results() async throws -> IntentItemCollection<String> {
        await makeEntityCollection(kind: "sensor", query: config?.search)
    }
}

@available(macOS 26.0, *)
struct SwitchControlConfigurationIntent: ControlConfigurationIntent {
    static var title: LocalizedStringResource = "Configure Switch"
    static var description = IntentDescription("Search and pick a Home Assistant switch, light, or helper.")

    @Parameter(title: "Search")
    var search: String?

    @Parameter(title: "Switch", optionsProvider: SwitchEntityOptionsProvider())
    var entityId: String?

    @Parameter(title: "Custom Name")
    var customName: String?

    var selectedEntityId: String? { entityId }
}

@available(macOS 26.0, *)
struct ButtonControlConfigurationIntent: ControlConfigurationIntent {
    static var title: LocalizedStringResource = "Configure Button"
    static var description = IntentDescription("Search and pick a Home Assistant button, scene, script, or automation.")

    @Parameter(title: "Search")
    var search: String?

    @Parameter(title: "Button", optionsProvider: ButtonEntityOptionsProvider())
    var entityId: String?

    @Parameter(title: "Custom Name")
    var customName: String?

    var selectedEntityId: String? { entityId }
}

@available(macOS 26.0, *)
struct SensorControlConfigurationIntent: ControlConfigurationIntent {
    static var title: LocalizedStringResource = "Configure Sensor"
    static var description = IntentDescription("Search and pick a Home Assistant sensor to monitor in Control Center.")

    @Parameter(title: "Search")
    var search: String?

    @Parameter(title: "Sensor", optionsProvider: SensorEntityOptionsProvider())
    var entityId: String?

    @Parameter(title: "Custom Name")
    var customName: String?

    var selectedEntityId: String? { entityId }
}
#endif
#endif

@available(macOS 14.0, *)
struct TriggerWidgetIntent: AppIntent {
    static var title: LocalizedStringResource = "Trigger Home Assistant Button"

    @Parameter(title: "Entity ID")
    var entityId: String

    init() {
        self.entityId = ""
    }

    init(entityId: String) {
        self.entityId = entityId
    }

    func perform() async throws -> some IntentResult {
        guard !entityId.isEmpty else { return .result() }
        _ = await WidgetBridgeClient.execute(entityId: entityId, action: "trigger")
        WidgetCenter.shared.reloadAllTimelines()
        return .result()
    }
}

@available(macOS 14.0, *)
struct ToggleWidgetIntent: AppIntent {
    static var title: LocalizedStringResource = "Toggle Home Assistant Switch"

    @Parameter(title: "Entity ID")
    var entityId: String

    init() {
        self.entityId = ""
    }

    init(entityId: String) {
        self.entityId = entityId
    }

    func perform() async throws -> some IntentResult {
        guard !entityId.isEmpty else { return .result() }
        _ = await WidgetBridgeClient.execute(entityId: entityId, action: "toggle")
        WidgetCenter.shared.reloadAllTimelines()
        #if HEXA_CONTROL_WIDGETS
        if #available(macOS 26.0, *) {
            ControlCenter.shared.reloadAllControls()
        }
        #endif
        return .result()
    }
}

@available(macOS 14.0, *)
struct RefreshWidgetIntent: AppIntent {
    static var title: LocalizedStringResource = "Refresh Home Assistant Sensor"

    @Parameter(title: "Entity ID")
    var entityId: String

    init() {
        self.entityId = ""
    }

    init(entityId: String) {
        self.entityId = entityId
    }

    func perform() async throws -> some IntentResult {
        guard !entityId.isEmpty else { return .result() }
        _ = await WidgetBridgeClient.execute(entityId: entityId, action: "refresh")
        WidgetCenter.shared.reloadAllTimelines()
        #if HEXA_CONTROL_WIDGETS
        if #available(macOS 26.0, *) {
            ControlCenter.shared.reloadAllControls()
        }
        #endif
        return .result()
    }
}

#if HEXA_CONTROL_WIDGETS
@available(macOS 26.0, *)
struct SetSwitchControlIntent: SetValueIntent {
    static var title: LocalizedStringResource = "Set Home Assistant Switch"

    @Parameter(title: "Entity ID")
    var entityId: String

    @Parameter(title: "On")
    var value: Bool

    init() {
        self.entityId = ""
        self.value = false
    }

    init(entityId: String) {
        self.entityId = entityId
        self.value = false
    }

    func perform() async throws -> some IntentResult {
        guard !entityId.isEmpty else { return .result() }
        _ = await WidgetBridgeClient.execute(entityId: entityId, action: value ? "on" : "off")
        WidgetCenter.shared.reloadAllTimelines()
        ControlCenter.shared.reloadAllControls()
        return .result()
    }
}
#endif
