import Foundation

// Keep filenames on one line and make control characters (including bidi overrides)
// distinguishable from literal escape sequences. Never pass this version to tend.
func visible(_ text: String) -> String {
    var result = ""
    for scalar in text.unicodeScalars {
        switch scalar.properties.generalCategory {
        case .control, .format, .lineSeparator, .paragraphSeparator:
            result += "\\u{\(String(scalar.value, radix: 16, uppercase: true))}"
        default:
            if scalar == "\\" { result += "\\" }
            result.unicodeScalars.append(scalar)
        }
    }
    return result
}

// Called off the main thread, only after confirmation. A nil result means success.
func restore(_ path: String, home: URL = FileManager.default.homeDirectoryForCurrentUser) -> String? {
    let task = Process()
    task.executableURL = home.appendingPathComponent(".local/bin/tend")
    task.arguments = ["restore", "--", path]
    task.currentDirectoryURL = home
    var env = ProcessInfo.processInfo.environment
    env["PATH"] = [
        "\(home.path)/.local/bin", "\(home.path)/.nix-profile/bin",
        "/etc/profiles/per-user/\(NSUserName())/bin", "/run/current-system/sw/bin",
        "/nix/var/nix/profiles/default/bin", "/opt/homebrew/bin", "/usr/local/bin",
        "/usr/bin", "/bin", "/usr/sbin", "/sbin",
    ].joined(separator: ":")
    task.environment = env
    task.standardInput = FileHandle.nullDevice
    task.standardOutput = FileHandle.nullDevice
    let errors = Pipe()
    task.standardError = errors
    do {
        try task.run()
    } catch {
        return "Could not start ~/.local/bin/tend: \(visible(error.localizedDescription))"
    }

    // Drain even after the display limit so the child cannot block on a full pipe.
    var data = Data()
    let limit = 8192
    while true {
        let chunk = errors.fileHandleForReading.availableData
        if chunk.isEmpty { break }
        data.append(chunk.prefix(limit + 1 - data.count))
    }
    task.waitUntilExit()
    if task.terminationReason == .exit && task.terminationStatus == 0 { return nil }
    let reason = task.terminationReason == .exit ? "exit code" : "signal"
    let detail = String(decoding: data.prefix(limit), as: UTF8.self)
        .split(separator: "\n").map { visible(String($0)) }.joined(separator: "\n")
    return "tend: \(reason) \(task.terminationStatus)\n\(detail)" + (data.count > limit ? "\n[truncated]" : "")
}
