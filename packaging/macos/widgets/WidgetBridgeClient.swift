import Foundation

struct WidgetStateItem: Codable, Hashable, Sendable {
    let id: String
    let entityId: String
    let label: String
    let kind: String
    let icon: String
    let state: String
    let unit: String?
    let displayValue: String
    let isOn: Bool?
    let available: Bool
    let updatedAt: UInt64

    enum CodingKeys: String, CodingKey {
        case id
        case entityId = "entity_id"
        case label
        case kind
        case icon
        case state
        case unit
        case displayValue = "display_value"
        case isOn = "is_on"
        case available
        case updatedAt = "updated_at"
    }
}

struct WidgetSnapshotPayload: Codable, Sendable {
    let version: UInt64
    let haStatus: String
    let updatedAt: UInt64
    let items: [WidgetStateItem]

    enum CodingKeys: String, CodingKey {
        case version
        case haStatus = "ha_status"
        case updatedAt = "updated_at"
        case items
    }

    static let empty = WidgetSnapshotPayload(
        version: 0,
        haStatus: "offline",
        updatedAt: 0,
        items: []
    )
}

private struct BridgeDiscovery: Codable {
    let port: UInt16
    let token: String
    let pid: UInt32
}

enum WidgetBridgeClient {
    private static func realHomeURL() -> URL {
        if let pw = getpwuid(getuid()), let dir = pw.pointee.pw_dir {
            return URL(fileURLWithPath: String(cString: dir), isDirectory: true)
        }
        return FileManager.default.homeDirectoryForCurrentUser
    }

    private static func widgetsDir() -> URL {
        realHomeURL()
            .appendingPathComponent("Library", isDirectory: true)
            .appendingPathComponent("Application Support", isDirectory: true)
            .appendingPathComponent("HexaAgent", isDirectory: true)
            .appendingPathComponent("widgets", isDirectory: true)
    }

    static func loadCachedSnapshot() -> WidgetSnapshotPayload {
        let url = widgetsDir().appendingPathComponent("state.json")
        guard let data = try? Data(contentsOf: url),
              let snap = try? JSONDecoder().decode(WidgetSnapshotPayload.self, from: data)
        else {
            return .empty
        }
        return snap
    }

    static func cachedEntity(entityId: String) -> WidgetStateItem? {
        loadCachedSnapshot().items.first { $0.entityId == entityId || $0.id == entityId }
    }

    private static func loadBridge() -> BridgeDiscovery? {
        let url = widgetsDir().appendingPathComponent("bridge.json")
        guard let data = try? Data(contentsOf: url) else { return nil }
        return try? JSONDecoder().decode(BridgeDiscovery.self, from: data)
    }

    private static let exitQueue = DispatchQueue(label: "com.hexatech.hexa-agent.widgets.exit")
    private static var pendingExit: DispatchWorkItem?

    static func isBridgeAvailable() -> Bool {
        guard let bridge = loadBridge(), bridge.pid > 0 else { return false }
        return kill(pid_t(bridge.pid), 0) == 0 || errno == EPERM
    }

    /// When widgets are disabled in HexaAgent (`bridge.json` absent), let any active XPC reply
    /// finish cleanly and then exit before `runningboardd` suspends the idle extension.
    static func scheduleExitIfDisabled(delaySeconds: TimeInterval = 0.15) {
        exitQueue.async {
            pendingExit?.cancel()
            guard !isBridgeAvailable() else {
                pendingExit = nil
                return
            }
            let work = DispatchWorkItem {
                if !isBridgeAvailable() {
                    exit(0)
                }
            }
            pendingExit = work
            exitQueue.asyncAfter(deadline: .now() + delaySeconds, execute: work)
        }
    }

    static func fetchSnapshot() async -> WidgetSnapshotPayload {
        guard let bridge = loadBridge(),
              let url = URL(string: "http://127.0.0.1:\(bridge.port)/v1/state")
        else {
            return loadCachedSnapshot()
        }
        var request = URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 2.5)
        request.httpMethod = "GET"
        request.setValue("Bearer \(bridge.token)", forHTTPHeaderField: "Authorization")
        do {
            let (data, response) = try await URLSession.shared.data(for: request)
            if let http = response as? HTTPURLResponse, http.statusCode == 200,
               let snap = try? JSONDecoder().decode(WidgetSnapshotPayload.self, from: data)
            {
                return snap
            }
        } catch {
            // Fall back to cached snapshot when host is restarting or offline.
        }
        return loadCachedSnapshot()
    }

    static func fetchEntities(kind: String? = nil) async -> [WidgetStateItem] {
        guard let bridge = loadBridge() else {
            return loadCachedSnapshot().items.filter { kind == nil || $0.kind == kind }
        }
        let suffix = kind.map { "?kind=\($0)" } ?? ""
        guard let url = URL(string: "http://127.0.0.1:\(bridge.port)/v1/entities\(suffix)") else {
            return []
        }
        var request = URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 4.0)
        request.httpMethod = "GET"
        request.setValue("Bearer \(bridge.token)", forHTTPHeaderField: "Authorization")
        do {
            let (data, response) = try await URLSession.shared.data(for: request)
            if let http = response as? HTTPURLResponse, http.statusCode == 200,
               let snap = try? JSONDecoder().decode(WidgetSnapshotPayload.self, from: data)
            {
                return snap.items
            }
        } catch {
            // Fall back to cached snapshot if HA request times out.
        }
        return loadCachedSnapshot().items.filter { kind == nil || $0.kind == kind }
    }

    static func fetchEntity(entityId: String) async -> WidgetStateItem? {
        guard !entityId.isEmpty else { return nil }
        guard let bridge = loadBridge(),
              let encoded = entityId.addingPercentEncoding(withAllowedCharacters: .urlQueryAllowed),
              let url = URL(string: "http://127.0.0.1:\(bridge.port)/v1/entity?id=\(encoded)")
        else {
            return cachedEntity(entityId: entityId)
        }
        var request = URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 1.2)
        request.httpMethod = "GET"
        request.setValue("Bearer \(bridge.token)", forHTTPHeaderField: "Authorization")
        do {
            let (data, response) = try await URLSession.shared.data(for: request)
            if let http = response as? HTTPURLResponse, http.statusCode == 200,
               let item = try? JSONDecoder().decode(WidgetStateItem.self, from: data)
            {
                return item
            }
        } catch {
            // Fall back to cached state when host is temporarily unreachable.
        }
        return cachedEntity(entityId: entityId)
    }

    @discardableResult
    static func execute(entityId: String, action: String) async -> WidgetStateItem? {
        guard !entityId.isEmpty,
              let bridge = loadBridge(),
              let url = URL(string: "http://127.0.0.1:\(bridge.port)/v1/execute")
        else {
            return nil
        }
        var request = URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 4.0)
        request.httpMethod = "POST"
        request.setValue("Bearer \(bridge.token)", forHTTPHeaderField: "Authorization")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        let body: [String: String] = ["entity_id": entityId, "action": action]
        request.httpBody = try? JSONSerialization.data(withJSONObject: body)
        do {
            let (data, response) = try await URLSession.shared.data(for: request)
            if let http = response as? HTTPURLResponse, http.statusCode == 200 {
                return try? JSONDecoder().decode(WidgetStateItem.self, from: data)
            }
        } catch {
            return nil
        }
        return nil
    }

    static func displayLabel(customName: String?, fallback: String) -> String {
        let trimmed = customName?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return trimmed.isEmpty ? fallback : trimmed
    }

    static func sfSymbol(for icon: String, kind: String, isOn: Bool? = nil) -> String {
        switch icon {
        case "light":
            return (isOn ?? false) ? "lightbulb.fill" : "lightbulb"
        case "switch":
            return (isOn ?? false) ? "power.circle.fill" : "power.circle"
        case "button":
            return "button.programmable"
        case "scene":
            return "sparkles"
        case "script":
            return "play.circle.fill"
        case "automation":
            return "gearshape.fill"
        case "thermometer":
            return "thermometer.medium"
        case "droplet":
            return "humidity.fill"
        case "battery":
            return "battery.75percent"
        case "door":
            return (isOn ?? false) ? "door.left.hand.open" : "door.left.hand.closed"
        case "window":
            return (isOn ?? false) ? "window.vertical.open" : "window.vertical.closed"
        case "motion":
            return (isOn ?? false) ? "figure.walk.motion" : "figure.stand"
        case "bolt":
            return "bolt.fill"
        case "lock":
            return (isOn ?? false) ? "lock.open.fill" : "lock.fill"
        case "plug":
            return "powerplug.fill"
        case "wifi":
            return "wifi"
        case "sensor_binary":
            return (isOn ?? false) ? "circle.inset.filled" : "circle"
        default:
            switch kind {
            case "switch": return (isOn ?? false) ? "power.circle.fill" : "power.circle"
            case "button": return "bolt.circle.fill"
            default: return "gauge.with.needle"
            }
        }
    }
}
