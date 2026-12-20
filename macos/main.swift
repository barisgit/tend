import AppKit

@MainActor
final class Handler: NSObject, NSApplicationDelegate {
    private var pending: [URL] = []
    private var busy = false

    func application(_ application: NSApplication, open urls: [URL]) {
        pending.append(contentsOf: urls)
        guard !busy else { return }
        busy = true
        Task { await processDocuments() }
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        // Finder sends the initial open event before launch completes.
        if !busy { NSApp.terminate(nil) }
    }

    private func processDocuments() async {
        while !pending.isEmpty {
            let url = pending.removeFirst()
            let path = url.path
            NSApp.activate(ignoringOtherApps: true)
            guard url.isFileURL, path.hasPrefix("/"), url.pathExtension.lowercased() == "tend" else {
                dialog("Not a .tend marker", path: path).runModal()
                continue
            }
            guard confirmation(path).runModal() == .alertSecondButtonReturn else { continue }

            let progress = progressPanel(path)
            progress.center()
            progress.makeKeyAndOrderFront(nil)
            let error = await Task.detached { restore(path) }.value
            progress.orderOut(nil)
            dialog(error == nil ? "Archive restored" : "Restore failed", path: path, error: error).runModal()
        }
        NSApp.terminate(nil)
    }
}

let app = NSApplication.shared
let handler = Handler()
app.delegate = handler
app.run()
