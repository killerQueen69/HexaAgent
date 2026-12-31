import AppKit
import Foundation

@objc(ShareViewController)
final class ShareViewController: NSViewController {
    private var handedOff = false

    override func loadView() {
        self.view = NSView(frame: NSRect(x: 0, y: 0, width: 1, height: 1))
        self.preferredContentSize = NSSize(width: 1, height: 1)
    }

    override func viewDidLoad() {
        super.viewDidLoad()
        forwardSharedItems()
    }

    private func forwardSharedItems() {
        guard !handedOff else { return }
        handedOff = true

        guard let items = extensionContext?.inputItems as? [NSExtensionItem] else {
            finish()
            return
        }

        let fileUrlType = "public.file-url"
        let group = DispatchGroup()
        let lock = NSLock()
        var paths: [String] = []

        for item in items {
            for provider in item.attachments ?? [] {
                guard provider.hasItemConformingToTypeIdentifier(fileUrlType) else { continue }
                group.enter()
                provider.loadItem(forTypeIdentifier: fileUrlType, options: nil) { raw, _ in
                    defer { group.leave() }
                    let resolved: URL?
                    if let url = raw as? URL {
                        resolved = url
                    } else if let data = raw as? Data {
                        resolved = URL(dataRepresentation: data, relativeTo: nil)
                            ?? String(data: data, encoding: .utf8).flatMap { URL(string: $0) }
                    } else if let str = raw as? String {
                        resolved = URL(string: str)
                    } else {
                        resolved = nil
                    }
                    guard let fileUrl = resolved, fileUrl.isFileURL else { return }
                    let path = fileUrl.standardizedFileURL.path
                    guard !path.isEmpty else { return }
                    lock.lock()
                    paths.append(path)
                    lock.unlock()
                }
            }
        }

        group.notify(queue: .main) { [weak self] in
            guard let self else {
                exit(0)
            }
            if !paths.isEmpty {
                var comps = URLComponents()
                comps.scheme = "hexa-agent"
                comps.host = "share"
                comps.queryItems = paths.map { URLQueryItem(name: "p", value: $0) }
                if let targetUrl = comps.url {
                    let cfg = NSWorkspace.OpenConfiguration()
                    cfg.activates = true
                    NSWorkspace.shared.open(targetUrl, configuration: cfg) { _, _ in
                        DispatchQueue.main.async {
                            self.finish()
                        }
                    }
                    return
                }
            }
            self.finish()
        }
    }

    private func finish() {
        // Exit right after XPC delivers `completeRequest` so macOS doesn't keep the ~70 MB
        // Share Extension process parked in memory after the handoff finishes.
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.0) {
            exit(0)
        }
        if let ctx = extensionContext {
            ctx.completeRequest(returningItems: nil) { _ in
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) {
                    exit(0)
                }
            }
        } else {
            exit(0)
        }
    }
}
