import AppKit

// A bounded, read-only preview. Never turn document fields into commands or paths.
private struct Preview: Decodable {
    let archived_at: String
    let logical: Int64
    let snapshots: [String: String]

    static func summary(_ path: String) -> String? {
        let fd = open(path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        guard fd >= 0 else { return nil }
        let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        defer { try? file.close() }
        var info = stat()
        guard fstat(fd, &info) == 0, info.st_mode & S_IFMT == S_IFREG,
              let data = try? file.read(upToCount: 65537), data.count <= 65536,
              let value = try? JSONDecoder().decode(Self.self, from: data), value.logical >= 0,
              let date = try? Date(value.archived_at, strategy: Date.ISO8601FormatStyle(
                includingFractionalSeconds: value.archived_at.contains(".")
              ))
        else { return nil }
        let size = ByteCountFormatter.string(fromByteCount: value.logical, countStyle: .binary)
        let names = visible(value.snapshots.keys.sorted().joined(separator: ", "))
        return "Archived \(date.formatted(date: .abbreviated, time: .shortened)) · \(size)\nDestinations: \(names.prefix(120))"
    }
}

@MainActor
func dialog(_ title: String, path: String, error: String? = nil) -> NSAlert {
    let alert = NSAlert()
    alert.messageText = title
    alert.alertStyle = error == nil ? .informational : .warning
    let scroll = NSTextView.scrollableTextView()
    scroll.frame.size = NSSize(width: 440, height: error == nil ? 72 : 180)
    let text = scroll.documentView as! NSTextView
    text.isEditable = false
    text.isRichText = false
    text.font = .monospacedSystemFont(ofSize: 12, weight: .regular)
    text.textContainerInset = NSSize(width: 4, height: 6)
    text.string = visible(path) + (error.map { "\n\n" + $0 } ?? "")
    text.setAccessibilityLabel(error == nil ? "Marker path" : "Marker path and error")
    alert.accessoryView = scroll
    return alert
}

@MainActor
func confirmation(_ path: String) -> NSAlert {
    let alert = dialog("Restore this archive?", path: path)
    let detail = Preview.summary(path).map { $0 + "\n\n" } ?? ""
    alert.informativeText = detail + "Only restore a marker you trust."
    alert.addButton(withTitle: "Cancel").keyEquivalent = "\r"
    alert.addButton(withTitle: "Restore").keyEquivalent = ""
    return alert
}

@MainActor
func progressPanel(_ path: String) -> NSPanel {
    let panel = NSPanel(contentRect: NSRect(x: 0, y: 0, width: 440, height: 80),
                        styleMask: [.titled], backing: .buffered, defer: false)
    panel.title = "Restoring archive…"
    panel.hidesOnDeactivate = false
    let label = NSTextField(labelWithString: visible(path))
    label.lineBreakMode = .byTruncatingMiddle
    label.frame = NSRect(x: 20, y: 42, width: 400, height: 20)
    let bar = NSProgressIndicator(frame: NSRect(x: 20, y: 16, width: 400, height: 16))
    bar.isIndeterminate = true
    panel.contentView?.addSubview(label)
    panel.contentView?.addSubview(bar)
    bar.startAnimation(nil)
    return panel
}
